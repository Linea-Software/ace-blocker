use std::collections::HashMap;
use std::sync::{Arc, RwLock as StdRwLock};

use tokio::sync::watch;

use crate::core::common::injectable_scripts::InjectableScriptTree;
use crate::core::{BlockingResult, NetworkBlock, SafeSearchEnforcement, SitePackId};
use crate::manager::AccountManager;

/// Immutable, proxy-ready snapshot of all live enforcement policy.
///
/// Rebuilt and swapped atomically by [`crate::manager::NetworkManager`]
/// whenever any block, rule, schedule, site-pack link, or Resistance Mode
/// setting changes.
///
/// Hot-path proxy hooks (CONNECT, HTTP request/response inspection,
/// `ProxyInterceptDecider`, and QUIC/HTTP3 SNI admission) load an
/// `Arc<PolicySnapshot>` via [`PolicySnapshotCell::load`], which only clones an
/// `Arc` under a short uncontended `std::sync::RwLock` (~15 ns) and never
/// blocks on `NetworkManager` write locks, SQLite I/O, or outbound HTTP.
pub struct PolicySnapshot {
    network_blocks: Vec<NetworkBlock>,
    safe_search_enforcements: Arc<HashMap<String, SafeSearchEnforcement>>,
    resistance_enabled: bool,
    script_tree: Arc<InjectableScriptTree>,
    account_manager: AccountManager,
}

impl std::fmt::Debug for PolicySnapshot {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PolicySnapshot")
            .field("network_blocks_len", &self.network_blocks.len())
            .field("resistance_enabled", &self.resistance_enabled)
            .finish_non_exhaustive()
    }
}

impl PolicySnapshot {
    pub(crate) fn new(
        network_blocks: Vec<NetworkBlock>,
        safe_search_enforcements: Arc<HashMap<String, SafeSearchEnforcement>>,
        resistance_enabled: bool,
        script_tree: Arc<InjectableScriptTree>,
        account_manager: AccountManager,
    ) -> Self {
        Self {
            network_blocks,
            safe_search_enforcements,
            resistance_enabled,
            script_tree,
            account_manager,
        }
    }

    pub fn is_pro_cached(&self) -> bool {
        self.account_manager.get_cached_pro_status()
    }

    pub fn has_scripts_of(&self, host: &str) -> bool {
        self.resistance_enabled
            && self
                .script_tree
                .has_scripts_of(host, self.is_pro_cached())
    }

    pub fn get_resistance_scripts_of(&self, host: &str) -> Vec<String> {
        if !self.resistance_enabled {
            return Vec::new();
        }
        self.script_tree
            .get_scripts(host, self.is_pro_cached())
    }

    /// Evaluates every enabled and scheduled block; any positive match wins.
    pub fn is_uri_blocked(&self, uri: &http::uri::Uri) -> BlockingResult {
        let interval = crate::trusted_time::current_interval();
        #[cfg(test)]
        let now = chrono::Local::now();
        for block in &self.network_blocks {
            if !block.is_active_at(
                interval,
                #[cfg(test)]
                &now,
            ) {
                continue;
            }
            match block.is_content_blocked(uri) {
                BlockingResult::NotBlocked => continue,
                result => return result,
            }
        }
        BlockingResult::NotBlocked
    }

    /// Evaluates a request URI for blocking and (optionally) Safe Search in a
    /// single pass over active network blocks and a single trusted-time lookup.
    pub fn evaluate_request_head(
        &self,
        uri: &http::uri::Uri,
        include_safe_search: bool,
    ) -> (BlockingResult, Option<SafeSearchEnforcement>) {
        let (result, safe_search, _) =
            self.evaluate_request_head_with_block(uri, include_safe_search);
        (result, safe_search)
    }

    pub fn evaluate_request_head_with_block(
        &self,
        uri: &http::uri::Uri,
        include_safe_search: bool,
    ) -> (BlockingResult, Option<SafeSearchEnforcement>, Option<uuid::Uuid>) {
        let interval = crate::trusted_time::current_interval();
        #[cfg(test)]
        let now = chrono::Local::now();
        let mut safe_search_active = false;

        for block in &self.network_blocks {
            if !block.is_active_at(
                interval,
                #[cfg(test)]
                &now,
            ) {
                continue;
            }
            match block.is_content_blocked(uri) {
                BlockingResult::NotBlocked => {}
                result => return (result, None, Some(*block.get_id().as_ref())),
            }
            if include_safe_search {
                safe_search_active |= block.is_safe_search_enabled();
            }
        }

        let safe_search = if include_safe_search && safe_search_active {
            uri.host().and_then(|host| {
                let normalized = host.trim_end_matches('.').to_ascii_lowercase();
                self.safe_search_enforcements.get(&normalized).cloned()
            })
        } else {
            None
        };

        (BlockingResult::NotBlocked, safe_search, None)
    }

    /// Attempts to answer [`Self::evaluate_request_head`] strictly from memory.
    /// Returns `None` if any active block requires a cold site-pack disk lookup.
    pub(crate) fn evaluate_request_head_if_cached(
        &self,
        uri: &http::uri::Uri,
        include_safe_search: bool,
    ) -> Option<(BlockingResult, Option<SafeSearchEnforcement>)> {
        let (result, safe_search, _) =
            self.evaluate_request_head_with_block_if_cached(uri, include_safe_search)?;
        Some((result, safe_search))
    }

    pub(crate) fn evaluate_request_head_with_block_if_cached(
        &self,
        uri: &http::uri::Uri,
        include_safe_search: bool,
    ) -> Option<(BlockingResult, Option<SafeSearchEnforcement>, Option<uuid::Uuid>)> {
        let interval = crate::trusted_time::current_interval();
        #[cfg(test)]
        let now = chrono::Local::now();
        let mut safe_search_active = false;

        for block in &self.network_blocks {
            if !block.is_active_at(
                interval,
                #[cfg(test)]
                &now,
            ) {
                continue;
            }
            match block.is_content_blocked_if_cached(uri)? {
                BlockingResult::NotBlocked => {}
                result => return Some((result, None, Some(*block.get_id().as_ref()))),
            }
            if include_safe_search {
                safe_search_active |= block.is_safe_search_enabled();
            }
        }

        let safe_search = if include_safe_search && safe_search_active {
            uri.host().and_then(|host| {
                let normalized = host.trim_end_matches('.').to_ascii_lowercase();
                self.safe_search_enforcements.get(&normalized).cloned()
            })
        } else {
            None
        };

        Some((BlockingResult::NotBlocked, safe_search, None))
    }

    /// Attempts to answer [`Self::connect_host_policy`] strictly from memory.
    /// Returns `None` if any active block requires a cold site-pack disk lookup.
    pub(crate) fn connect_host_policy_if_cached(&self, host: &str) -> Option<(BlockingResult, bool)> {
        let (result, inspect, _) = self.connect_host_policy_with_block_if_cached(host)?;
        Some((result, inspect))
    }

    pub(crate) fn connect_host_policy_with_block_if_cached(
        &self,
        host: &str,
    ) -> Option<(BlockingResult, bool, Option<uuid::Uuid>)> {
        let interval = crate::trusted_time::current_interval();
        #[cfg(test)]
        let now = chrono::Local::now();
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        let is_non_loopback_ip = host
            .trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| !ip.is_loopback());
        let mut matched_block: Option<uuid::Uuid> = None;
        let mut inspect_request = is_non_loopback_ip;
        let mut safe_search_active = false;

        for block in &self.network_blocks {
            if !block.is_active_at(
                interval,
                #[cfg(test)]
                &now,
            ) {
                continue;
            }
            let needs_connect_block_check =
                matched_block.is_none() && block.get_exceptions().is_empty();
            let needs_exception_inspect_check =
                !inspect_request && !block.get_exceptions().is_empty();
            if needs_connect_block_check || needs_exception_inspect_check {
                let host_blocked = block.blocks_host_if_cached(&host)?;
                if needs_connect_block_check && host_blocked {
                    matched_block = Some(*block.get_id().as_ref());
                }
                if needs_exception_inspect_check && host_blocked {
                    inspect_request = true;
                }
            }
            if !inspect_request {
                inspect_request = block
                    .get_user_defined_rules()
                    .has_regex_rules_for_host(&host);
            }
            safe_search_active |= block.is_safe_search_enabled();
            if matched_block.is_some() && inspect_request && safe_search_active {
                break;
            }
        }

        let needs_safe_search =
            safe_search_active && self.safe_search_enforcements.contains_key(&host);
        let needs_scripts = !inspect_request && !needs_safe_search && self.has_scripts_of(&host);

        Some((
            if matched_block.is_some() {
                BlockingResult::Blocked
            } else {
                BlockingResult::NotBlocked
            },
            inspect_request || needs_safe_search || needs_scripts,
            matched_block,
        ))
    }

    /// Evaluates one CONNECT target against the active policy with a single
    /// trusted-time lookup and one pass over the compiled blocks.
    pub fn connect_host_policy(&self, host: &str) -> (BlockingResult, bool) {
        let (result, inspect, _) = self.connect_host_policy_with_block(host);
        (result, inspect)
    }

    pub fn connect_host_policy_with_block(
        &self,
        host: &str,
    ) -> (BlockingResult, bool, Option<uuid::Uuid>) {
        let interval = crate::trusted_time::current_interval();
        #[cfg(test)]
        let now = chrono::Local::now();
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        let is_non_loopback_ip = host
            .trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| !ip.is_loopback());
        let mut matched_block: Option<uuid::Uuid> = None;
        let mut inspect_request = is_non_loopback_ip;
        let mut safe_search_active = false;

        for block in &self.network_blocks {
            if !block.is_active_at(
                interval,
                #[cfg(test)]
                &now,
            ) {
                continue;
            }
            if matched_block.is_none() && block.blocks_connect_host(&host) {
                matched_block = Some(*block.get_id().as_ref());
            }
            if !inspect_request {
                inspect_request = block.requires_request_inspection_for_host(&host);
            }
            safe_search_active |= block.is_safe_search_enabled();
            if matched_block.is_some() && inspect_request && safe_search_active {
                break;
            }
        }

        let needs_safe_search =
            safe_search_active && self.safe_search_enforcements.contains_key(&host);
        let needs_scripts = !inspect_request && !needs_safe_search && self.has_scripts_of(&host);

        (
            if matched_block.is_some() {
                BlockingResult::Blocked
            } else {
                BlockingResult::NotBlocked
            },
            inspect_request || needs_safe_search || needs_scripts,
            matched_block,
        )
    }

    pub fn get_safe_search_enforcement(&self, uri: &http::uri::Uri) -> Option<SafeSearchEnforcement> {
        let interval = crate::trusted_time::current_interval();
        #[cfg(test)]
        let now = chrono::Local::now();
        let mut is_safe_search_enabled = false;

        for block in &self.network_blocks {
            if block.is_active_at(
                interval,
                #[cfg(test)]
                &now,
            ) && block.is_safe_search_enabled()
            {
                is_safe_search_enabled = true;
                break;
            }
        }

        if !is_safe_search_enabled {
            return None;
        }

        let host = uri.host()?.trim_end_matches('.').to_ascii_lowercase();
        self.safe_search_enforcements.get(&host).cloned()
    }

    /// Invalidates cached URI decisions for every block currently linked to
    /// `site_pack_id` (including blocks linked after an async import began).
    pub fn invalidate_caches_for_site_pack(&self, site_pack_id: &SitePackId) {
        for block in &self.network_blocks {
            if block.has_site_pack(site_pack_id) {
                block.invalidate_results_cache();
            }
        }
    }
}

/// Atomic pointer cell holding the latest published [`PolicySnapshot`].
#[derive(Debug)]
pub struct PolicySnapshotCell {
    inner: StdRwLock<Arc<PolicySnapshot>>,
    generation_tx: watch::Sender<u64>,
}

impl PolicySnapshotCell {
    pub fn new(initial: PolicySnapshot) -> Self {
        let (generation_tx, _initial_rx) = watch::channel(0_u64);
        Self {
            inner: StdRwLock::new(Arc::new(initial)),
            generation_tx,
        }
    }

    /// Loads the latest published snapshot without contending with async
    /// `NetworkManager` write locks or blocking I/O.
    #[inline]
    pub fn load(&self) -> Arc<PolicySnapshot> {
        self.inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Subscribes to monotonically increasing snapshot publication generations.
    pub fn subscribe_generation(&self) -> watch::Receiver<u64> {
        self.generation_tx.subscribe()
    }

    pub fn store(&self, next: PolicySnapshot) {
        let mut guard = self
            .inner
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = Arc::new(next);
        let next_generation = self.generation_tx.borrow().wrapping_add(1);
        self.generation_tx.send_replace(next_generation);
    }
}
