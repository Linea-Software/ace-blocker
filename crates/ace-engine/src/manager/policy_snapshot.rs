use std::collections::HashMap;
use std::sync::{Arc, RwLock as StdRwLock};

use crate::core::common::injectable_scripts::InjectableScriptTree;
use crate::core::{BlockingResult, NetworkBlock, SafeSearchEnforcement, SitePackId};
use crate::manager::AccountManager;
#[cfg(debug_assertions)]
use crate::manager::network::DebugProPolicy;

/// Immutable, proxy-ready snapshot of all live enforcement policy.
///
/// Rebuilt and swapped atomically by [`crate::manager::NetworkManager`]
/// whenever any block, rule, schedule, site-pack link, Resistance Mode state,
/// or debug Pro override changes.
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
    #[cfg(debug_assertions)]
    debug_pro_policy: DebugProPolicy,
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
        #[cfg(debug_assertions)] debug_pro_policy: DebugProPolicy,
    ) -> Self {
        Self {
            network_blocks,
            safe_search_enforcements,
            resistance_enabled,
            script_tree,
            account_manager,
            #[cfg(debug_assertions)]
            debug_pro_policy,
        }
    }

    pub fn is_pro_cached(&self) -> bool {
        if cfg!(feature = "no-license") {
            return true;
        }
        #[cfg(debug_assertions)]
        match self.debug_pro_policy {
            DebugProPolicy::Pro => return true,
            DebugProPolicy::Free => return false,
            DebugProPolicy::Default => {}
        }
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
        let now = chrono::Local::now();
        for block in &self.network_blocks {
            if !block.is_active(&now) {
                continue;
            }
            match block.is_content_blocked(uri) {
                BlockingResult::NotBlocked => continue,
                result => return result,
            }
        }
        BlockingResult::NotBlocked
    }

    /// Evaluates one CONNECT target against the active policy with a single
    /// schedule timestamp and one pass over the compiled blocks.
    pub fn connect_host_policy(&self, host: &str) -> (BlockingResult, bool) {
        let now = chrono::Local::now();
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        let is_non_loopback_ip = host
            .trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| !ip.is_loopback());
        let mut blocked = false;
        let mut inspect_request = is_non_loopback_ip;
        let mut safe_search_active = false;

        for block in &self.network_blocks {
            if !block.is_active(&now) {
                continue;
            }
            if !blocked {
                blocked = block.blocks_connect_host(&host);
            }
            if !inspect_request {
                inspect_request = block.requires_request_inspection_for_host(&host);
            }
            safe_search_active |= block.is_safe_search_enabled();
            if blocked && inspect_request && safe_search_active {
                break;
            }
        }

        let needs_safe_search =
            safe_search_active && self.safe_search_enforcements.contains_key(&host);
        let needs_scripts = !inspect_request && !needs_safe_search && self.has_scripts_of(&host);

        (
            if blocked {
                BlockingResult::Blocked
            } else {
                BlockingResult::NotBlocked
            },
            inspect_request || needs_safe_search || needs_scripts,
        )
    }

    pub fn get_safe_search_enforcement(&self, uri: &http::uri::Uri) -> Option<SafeSearchEnforcement> {
        let now = chrono::Local::now();
        let mut is_safe_search_enabled = false;

        for block in &self.network_blocks {
            if block.is_active(&now) && block.is_safe_search_enabled() {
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
}

impl PolicySnapshotCell {
    pub fn new(initial: PolicySnapshot) -> Self {
        Self {
            inner: StdRwLock::new(Arc::new(initial)),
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

    pub fn store(&self, next: PolicySnapshot) {
        let mut guard = self
            .inner
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = Arc::new(next);
    }
}
