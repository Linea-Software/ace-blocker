//! In-memory enforcement state and persistence-backed mutation operations.
//!
//! Request evaluation consults loaded rules and lazy site-pack membership;
//! it must not query the main database for each URL.

pub mod backup;
pub mod error;
pub mod exceptions;
pub mod lock;
pub mod network_blocks;
pub mod network_blocks_to_site_pack;
pub mod proxy_exclusions;
pub mod resistance_mode;
pub mod save_network_block;
pub mod schedule;
mod script_activation_recovery;
pub mod site_pack;
pub mod user_defined;

use crate::core::SafeSearchEnforcement;
use crate::core::common::injectable_scripts::InjectableScriptTree;
use crate::manager::resistance::ResistanceModeManager;
use http;
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, RwLock},
};

use crate::core::{
    NetworkBlock, NetworkBlockId, RemoteSitePackId, Schedule, SitePack, SitePackId,
    SitePackVersion,
    importer::{SitePackFormat, SitePackSource, SitePackSourceId, SitePackSourceType},
};
use crate::settings::Settings;
use crate::{
    db::{EngineDB, models},
    manager::AccountManager,
};

use error::NetworkManagerOpErr;
use tracing::warn;

#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub enum DebugProPolicy {
    Pro,
    Free,
    Default,
}

/// Owns the live policy shared by the local API and proxy.
///
/// Site-pack handles can be shared between blocks. The service protects this
/// manager with an async read/write lock.
pub struct NetworkManager {
    network_blocks: HashMap<NetworkBlockId, NetworkBlock>,
    site_packs: HashMap<SitePackId, Arc<RwLock<SitePack>>>,
    db: Arc<EngineDB>,

    /// Site packs with an import/resync stream currently in flight. Guarded by
    /// its own mutex because streams outlive the manager write lock (they run
    /// on the import stream lifecycle); the set is what prevents concurrent or
    /// replayed resyncs of the same pack from running duplicates.
    in_flight_site_pack_syncs: Arc<Mutex<HashSet<SitePackId>>>,

    /// Manages resistance mode including scripts, settings, and lock
    resistance_mode: ResistanceModeManager,

    account_manager: AccountManager,
    safe_search_enforcements: Arc<HashMap<String, SafeSearchEnforcement>>,
    policy_snapshot: Arc<crate::manager::PolicySnapshotCell>,
    #[cfg(debug_assertions)]
    debug_pro_policy: DebugProPolicy,
}

impl NetworkManager {
    fn build_policy_snapshot(&self) -> crate::manager::PolicySnapshot {
        crate::manager::PolicySnapshot::new(
            self.network_blocks.values().cloned().collect(),
            self.safe_search_enforcements.clone(),
            self.resistance_mode.enabled,
            Arc::new(self.resistance_mode.script_tree.clone()),
            self.account_manager.clone(),
            #[cfg(debug_assertions)]
            self.debug_pro_policy,
        )
    }

    /// Publishes an immutable proxy-ready snapshot of the current policy.
    /// Must be called after every in-memory policy mutation so the proxy hot
    /// path observes changes immediately without acquiring `NetworkManager`.
    pub(crate) fn publish_snapshot(&self) {
        self.policy_snapshot.store(self.build_policy_snapshot());
    }

    /// Returns a shareable handle to the lock-free proxy policy snapshot cell.
    pub fn policy_snapshot(&self) -> Arc<crate::manager::PolicySnapshotCell> {
        self.policy_snapshot.clone()
    }

    /// Re-publishes the live policy snapshot after direct test-only mutations
    /// via [`Self::get_resistance_mode_mut`].
    #[cfg(test)]
    pub fn sync_policy_snapshot(&self) {
        self.publish_snapshot();
    }

    pub fn from(
        db: Arc<EngineDB>,
        account_manager: AccountManager,
    ) -> Result<NetworkManager, NetworkManagerOpErr> {
        let site_packs = Self::load_site_packs(&db)?;

        let network_blocks = Self::load_net_lists(&db, &site_packs)?;

        // Reconcile a script directory swap interrupted by a prior engine crash.
        // Do this before reading the tree, or live rules could mismatch SQLite.
        script_activation_recovery::recover_pending(&db)?;
        let mut resistance_mode = Self::load_resistance_manager(&db)?;

        // Load the script tree into the resistance mode manager
        let script_tree = Self::try_load_resistance_mode(&db).unwrap_or_else(|error| {
            warn!(
                "Initial resistance engine load failed: {}. Using default.",
                error
            );
            resistance_mode.scripts_load_error = Some(error.to_string());
            InjectableScriptTree::default()
        });
        resistance_mode.script_tree = script_tree;

        // Read/validate all persisted resistance settings in the fallible loader.
        // An invalid lock must never be silently replaced with an inactive one.

        let safe_search_enforcements = Arc::new(Self::load_safe_search_enforcements(&db)?);
        let initial_snapshot = crate::manager::PolicySnapshot::new(
            network_blocks.values().cloned().collect(),
            safe_search_enforcements.clone(),
            resistance_mode.enabled,
            Arc::new(resistance_mode.script_tree.clone()),
            account_manager.clone(),
            #[cfg(debug_assertions)]
            DebugProPolicy::Default,
        );

        let manager = NetworkManager {
            network_blocks,
            site_packs,
            db: db.clone(),
            in_flight_site_pack_syncs: Arc::new(Mutex::new(HashSet::new())),
            resistance_mode,
            account_manager,
            safe_search_enforcements,
            policy_snapshot: Arc::new(crate::manager::PolicySnapshotCell::new(initial_snapshot)),
            #[cfg(debug_assertions)]
            debug_pro_policy: DebugProPolicy::Default,
        };

        // Keep pack metadata registered, but release SQLite pools for packs
        // that cannot participate in any currently configured block.
        manager.release_unused_site_pack_pools();
        Ok(manager)
    }

    fn release_unused_site_pack_pools(&self) {
        let referenced: HashSet<_> = self
            .network_blocks
            .values()
            .flat_map(|block| block.get_site_packs().keys().cloned())
            .collect();
        for (id, pack) in &self.site_packs {
            if !referenced.contains(id) {
                if let Err(error) = pack.read().unwrap().release_idle_db() {
                    warn!(site_pack_id = %id, %error, "Could not release idle site-pack database");
                }
            }
        }
    }

    pub fn new_empty(db: Arc<EngineDB>, account_manager: AccountManager) -> NetworkManager {
        let safe_search_enforcements = Arc::new(HashMap::new());
        let resistance_mode = ResistanceModeManager::default();
        let initial_snapshot = crate::manager::PolicySnapshot::new(
            Vec::new(),
            safe_search_enforcements.clone(),
            resistance_mode.enabled,
            Arc::new(resistance_mode.script_tree.clone()),
            account_manager.clone(),
            #[cfg(debug_assertions)]
            DebugProPolicy::Default,
        );
        NetworkManager {
            network_blocks: HashMap::new(),
            site_packs: HashMap::new(),
            db: db.clone(),
            in_flight_site_pack_syncs: Arc::new(Mutex::new(HashSet::new())),
            resistance_mode,
            account_manager,
            safe_search_enforcements,
            policy_snapshot: Arc::new(crate::manager::PolicySnapshotCell::new(initial_snapshot)),
            #[cfg(debug_assertions)]
            debug_pro_policy: DebugProPolicy::Default,
        }
    }

    pub fn get_db(&self) -> Arc<EngineDB> {
        self.db.clone()
    }

    #[cfg(test)]
    pub fn insert_safe_search_enforcement(
        &mut self,
        host: String,
        enforcement: SafeSearchEnforcement,
    ) {
        Arc::make_mut(&mut self.safe_search_enforcements).insert(host, enforcement);
        self.publish_snapshot();
    }

    pub fn get_account_manager(&self) -> &AccountManager {
        &self.account_manager
    }

    pub fn get_resistance_mode(&self) -> &ResistanceModeManager {
        &self.resistance_mode
    }

    pub fn get_resistance_mode_mut(&mut self) -> &mut ResistanceModeManager {
        &mut self.resistance_mode
    }

    #[cfg(debug_assertions)]
    pub fn set_debug_pro_policy(&mut self, policy: DebugProPolicy) {
        self.debug_pro_policy = policy;
        self.publish_snapshot();
    }

    #[cfg(debug_assertions)]
    pub fn get_debug_pro_policy(&self) -> DebugProPolicy {
        self.debug_pro_policy
    }

    /// Debug Free must behave as a signed-out client for outbound content
    /// requests, even when a genuine Pro API key is saved locally. Never
    /// modify or remove the saved credential for a simulation.
    pub(crate) fn sends_registered_credentials(&self) -> bool {
        #[cfg(debug_assertions)]
        {
            !matches!(self.debug_pro_policy, DebugProPolicy::Free)
        }
        #[cfg(not(debug_assertions))]
        {
            true
        }
    }

    pub fn is_pro_user_cached(&self) -> bool {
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

    pub async fn is_pro_user(&self) -> bool {
        if cfg!(feature = "no-license") {
            return true;
        }
        #[cfg(debug_assertions)]
        match self.debug_pro_policy {
            DebugProPolicy::Pro => return true,
            DebugProPolicy::Free => return false,
            DebugProPolicy::Default => {}
        }
        self.account_manager.is_pro().await
    }

    pub async fn set_api_key(&self, key: crate::core::ApiKey) -> Result<(), NetworkManagerOpErr> {
        self.account_manager
            .update_account(Some(key), None)
            .await
            .map_err(|error| NetworkManagerOpErr::InternalError {
                message: error.to_string(),
            })
    }

    /// Evaluates every enabled and scheduled block; any positive match wins.
    /// A lock affects edit permissions, not this enforcement decision.
    pub fn is_uri_blocked(&self, uri: &http::uri::Uri) -> crate::core::BlockingResult {
        let now = chrono::Local::now();

        for block in self.network_blocks.values() {
            if !block.is_active(&now) {
                continue;
            }
            match block.is_content_blocked(uri) {
                crate::core::BlockingResult::NotBlocked => continue,
                result => return result,
            }
        }
        crate::core::BlockingResult::NotBlocked
    }

    /// Evaluate one CONNECT against the active policy with a single schedule
    /// timestamp and one pass over the block map. Used by both new tunnels and
    /// established-tunnel policy checks.
    pub fn connect_host_policy(&self, host: &str) -> (crate::core::BlockingResult, bool) {
        let now = chrono::Local::now();
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        let is_ip = host
            .trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_ok();
        let mut blocked = false;
        let mut inspect_request = is_ip;
        let mut safe_search_active = false;

        for block in self.network_blocks.values() {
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
                crate::core::BlockingResult::Blocked
            } else {
                crate::core::BlockingResult::NotBlocked
            },
            inspect_request || needs_safe_search || needs_scripts,
        )
    }

    /// Host-level policy excludes URL exceptions and path/regex rules.
    pub fn is_host_blocked_at_connect(&self, host: &str) -> crate::core::BlockingResult {
        self.connect_host_policy(host).0
    }

    /// Whether decrypted HTTP is needed for a policy feature.
    pub fn requires_tls_interception(&self, host: &str) -> bool {
        self.connect_host_policy(host).1
    }

    pub fn get_safe_search_enforcement(
        &self,
        uri: &http::uri::Uri,
    ) -> Option<SafeSearchEnforcement> {
        let now = chrono::Local::now();
        let mut is_safe_search_enabled = false;

        for block in self.network_blocks.values() {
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

    fn load_site_packs(
        db: &Arc<EngineDB>,
    ) -> Result<HashMap<SitePackId, Arc<RwLock<SitePack>>>, NetworkManagerOpErr> {
        let mut site_packs: HashMap<SitePackId, Arc<RwLock<SitePack>>> = HashMap::new();

        let hl_models =
            db.get_all_site_packs()
                .map_err(|error| NetworkManagerOpErr::InternalError {
                    message: format!("DB Error fetching site packs: {:?}", error),
                })?;
        let mut all_sources =
            db.get_all_site_pack_sources()
                .map_err(|error| NetworkManagerOpErr::DatabaseError {
                    message: format!("Cannot load site-pack sources: {error}"),
                })?;

        tracing::info!("Loading {} site packs from database", hl_models.len());

        for model in hl_models {
            let site_pack_id = SitePackId::try_new(model.id.clone()).map_err(|error| {
                NetworkManagerOpErr::InternalError {
                    message: format!("Invalid persisted site-pack ID: {error}"),
                }
            })?;

            let source_models = all_sources.remove(&model.id).unwrap_or_default();

            tracing::info!(
                "Loading site pack: {} ({}) with {} sources",
                model.name,
                site_pack_id,
                source_models.len()
            );

            let sources = source_models
                .into_iter()
                .map(|source_model| {
                    let format = SitePackFormat::try_from(source_model.format.as_str()).map_err(
                        |error| NetworkManagerOpErr::InternalError {
                            message: format!("Invalid persisted site-pack format: {error}"),
                        },
                    )?;
                    let source_type = SitePackSourceType::try_from(
                        source_model.source_type.as_str(),
                    )
                    .map_err(|error| NetworkManagerOpErr::InternalError {
                        message: format!("Invalid persisted site-pack source type: {error}"),
                    })?;
                    let source_id = uuid::Uuid::parse_str(&source_model.id).map_err(|error| {
                        NetworkManagerOpErr::InternalError {
                            message: format!(
                                "Invalid source UUID '{}' in database: {error}",
                                source_model.id
                            ),
                        }
                    })?;

                    Ok(SitePackSource {
                        id: SitePackSourceId::from(source_id),
                        site_pack_id: SitePackId::try_new(source_model.site_pack_id).map_err(
                            |error| NetworkManagerOpErr::InternalError {
                                message: format!("Invalid persisted site-pack ID: {error}"),
                            },
                        )?,
                        source: source_model.source,
                        source_type,
                        format,
                    })
                })
                .collect::<Result<Vec<_>, NetworkManagerOpErr>>()?;

            let remote_id = model
                .remote_id
                .map(RemoteSitePackId::try_new)
                .transpose()
                .map_err(|error| NetworkManagerOpErr::InternalError {
                    message: format!("Invalid remote site-pack ID in database: {error}"),
                })?;
            let version = model
                .version
                .map(SitePackVersion::try_new)
                .transpose()
                .map_err(|error| NetworkManagerOpErr::InternalError {
                    message: format!("Invalid site-pack version in database: {error}"),
                })?;
            let last_updated_at = model.last_updated_at.and_then(|s| {
                chrono::DateTime::parse_from_rfc3339(&s)
                    .ok()
                    .map(|dt| dt.with_timezone(&chrono::Local))
            });

            let site_pack = SitePack::from(
                site_pack_id.clone(),
                remote_id,
                model.name,
                model.description,
                model.requires_pro,
                version,
                model.icon,
                &Settings::get_site_pack_path(&site_pack_id),
                sources,
                last_updated_at,
            )?;

            site_packs.insert(site_pack_id, Arc::new(RwLock::new(site_pack)));
        }

        Ok(site_packs)
    }

    /// Helper: Loads all NetLists and splits them into White/Block lists
    fn load_net_lists(
        db: &Arc<EngineDB>,
        site_packs: &HashMap<SitePackId, Arc<RwLock<SitePack>>>,
    ) -> Result<HashMap<NetworkBlockId, NetworkBlock>, NetworkManagerOpErr> {
        let mut block_lists = HashMap::new();

        // Fetch basic models and the many-to-many relationship map
        let net_list_models =
            db.get_all_network_blocks()
                .map_err(|error| NetworkManagerOpErr::InternalError {
                    message: format!("DB Error fetching net lists: {:?}", error),
                })?;

        let net_list_to_site_pack_assignments = db
            .get_network_blocks_to_site_packs()
            .map_err(|error| NetworkManagerOpErr::InternalError {
                message: format!("DB Error fetching assignments: {:?}", error),
            })?
            .into_iter()
            .map(|(net_list_id, site_packs)| {
                let net_list_uuid = uuid::Uuid::parse_str(&net_list_id).map_err(|error| {
                    NetworkManagerOpErr::InternalError {
                        message: format!(
                            "Invalid network-block UUID '{}' in assignment table: {error}",
                            net_list_id
                        ),
                    }
                })?;
                Ok((
                    NetworkBlockId::from(net_list_uuid),
                    site_packs
                        .into_iter()
                        .map(|id| {
                            SitePackId::try_new(id).map_err(|error| {
                                NetworkManagerOpErr::InternalError {
                                    message: format!("Invalid site-pack association ID: {error}"),
                                }
                            })
                        })
                        .collect::<Result<Vec<_>, _>>()?,
                ))
            })
            .collect::<Result<HashMap<_, _>, NetworkManagerOpErr>>()?;

        let mut all_schedules =
            db.get_all_schedule_entry_models()
                .map_err(|error| NetworkManagerOpErr::InternalError {
                    message: format!("Failed to load schedules: {:?}", error),
                })?;
        let mut all_user_rules =
            db.get_all_user_defined_rules()
                .map_err(|error| NetworkManagerOpErr::InternalError {
                    message: format!("Failed to load user rules: {:?}", error),
                })?;
        let mut all_locks = db
            .get_all_locks()
            .map_err(|error| NetworkManagerOpErr::InternalError {
                message: format!("Failed to load locks: {:?}", error),
            })?;
        let mut all_exceptions =
            db.get_all_exceptions()
                .map_err(|error| NetworkManagerOpErr::InternalError {
                    message: format!("Failed to load exceptions: {:?}", error),
                })?;

        for model in net_list_models {
            let schedule_models = all_schedules.remove(&model.id).unwrap_or_default();
            let user_rule_models = all_user_rules.remove(&model.id).unwrap_or_default();
            let lock_model = all_locks.remove(&model.id);
            let exception_models = all_exceptions.remove(&model.id).unwrap_or_default();
            // Delegate the complexity of building a single list to another function
            let net_list = Self::build_single_net_list(
                model,
                schedule_models,
                user_rule_models,
                lock_model,
                exception_models,
                &net_list_to_site_pack_assignments,
                site_packs,
            )?;

            block_lists.insert(net_list.get_id(), net_list);
        }

        Ok(block_lists)
    }

    fn build_single_net_list(
        model: models::NetworkBlockModel,
        schedule_models: Vec<models::NetworkBlockScheduleEntryModel>,
        user_rule_models: Vec<models::UserDefinedRuleModel>,
        lock_model: Option<models::NetworkBlockLockModel>,
        exception_models: Vec<models::ExceptionModel>,
        assignments: &HashMap<NetworkBlockId, Vec<SitePackId>>,
        loaded_site_packs: &HashMap<SitePackId, Arc<RwLock<SitePack>>>,
    ) -> Result<NetworkBlock, NetworkManagerOpErr> {
        let block_id = uuid::Uuid::parse_str(&model.id).map_err(|error| {
            NetworkManagerOpErr::InternalError {
                message: format!("Invalid UUID in DB for network block: {}", error),
            }
        })?;

        let schedule_entries = schedule_models
            .into_iter()
            .map(|entry| {
                crate::core::ScheduleEntry::from_raw(
                    entry.id,
                    entry.network_block_id,
                    &entry.start_time,
                    &entry.end_time,
                    entry.schedule_days_bitmask,
                )
                .map_err(|error| NetworkManagerOpErr::InternalError {
                    message: format!("Failed to load schedule: {error}"),
                })
            })
            .collect::<Result<Vec<_>, _>>()?;

        let parsed_rules = user_rule_models
            .into_iter()
            .map(|entry| {
                let rule_type = entry
                    .rule_type
                    .parse::<crate::core::UserDefinedRuleType>()
                    .map_err(|error| NetworkManagerOpErr::InternalError {
                        message: format!("Failed to load rules: {error}"),
                    })?;
                Ok(crate::core::UserDefinedRule::new(entry.rule, rule_type))
            })
            .collect::<Result<Vec<_>, NetworkManagerOpErr>>()?;
        let user_def_entries =
            crate::core::UserDefinedRules::new(parsed_rules).map_err(|error| {
                NetworkManagerOpErr::InternalError {
                    message: format!("Failed to load rules: {error}"),
                }
            })?;

        let lock_model = lock_model.ok_or_else(|| NetworkManagerOpErr::InternalError {
            message: format!("Failed to load lock: missing lock row for {}", model.id),
        })?;
        let lock = crate::core::Lock::from_raw(lock_model.lock_state, lock_model.lock_end)
            .map_err(|error| NetworkManagerOpErr::InternalError {
                message: format!("Failed to load lock: {error}"),
            })?;

        // Resolve the assigned SitePacks. A dangling reference (pack row
        // deleted/never downloaded while the join row survived) must NOT fail
        // the whole manager — skip it with a warning instead of dropping the
        // engine into Safe Mode (MGR-01 defense in depth).
        let assigned_site_packs: HashMap<SitePackId, Arc<RwLock<SitePack>>> = assignments
            .get(&NetworkBlockId::from(block_id))
            .map(|ids| {
                ids.iter()
                    .filter_map(|hl_id| {
                        loaded_site_packs
                            .get(hl_id)
                            .map(|pack| (hl_id.clone(), pack.clone()))
                            .or_else(|| {
                                warn!(
                                    "NetBlock {} references missing SitePack {} — skipping the dangling reference",
                                    model.id, hl_id
                                );
                                None
                            })
                    })
                    .collect()
            })
            .unwrap_or_default();

        let exception_patterns = exception_models.into_iter().map(|entry| entry.rule).collect();
        let exceptions = crate::core::RegexRules::new(exception_patterns).map_err(|error| {
            NetworkManagerOpErr::InternalError {
                message: format!("Failed to load exceptions: {error}"),
            }
        })?;

        let mut block = NetworkBlock::from_with_icon(
            NetworkBlockId::from(block_id),
            model.name,
            model.enabled,
            Schedule::from_in_zone(
                schedule_entries,
                model.schedule_timezone.parse().map_err(|_| {
                    NetworkManagerOpErr::InternalError {
                        message: format!(
                            "Invalid persisted schedule timezone: {}",
                            model.schedule_timezone
                        ),
                    }
                })?,
            ),
            lock,
            assigned_site_packs,
            user_def_entries,
            exceptions,
            model.safe_search,
            model.icon,
        );
        block.set_schedule_mode(
            crate::core::ScheduleMode::parse_persisted(&model.schedule_mode).ok_or_else(|| {
                NetworkManagerOpErr::InternalError {
                    message: format!("Invalid persisted schedule mode: {}", model.schedule_mode),
                }
            })?,
        );
        Ok(block)
    }

    /// Loads the resistance master switch and its lock. Script settings live
    /// independently in script_states and are loaded separately.
    fn load_resistance_manager(
        db: &Arc<EngineDB>,
    ) -> Result<ResistanceModeManager, NetworkManagerOpErr> {
        let mut resistance_manager = ResistanceModeManager::default();
        let settings = db.get_resistance_mode_settings()?;
        resistance_manager.scripts_version = settings.scripts_version;
        resistance_manager.enabled = settings.enabled;
        resistance_manager.lock =
            crate::core::Lock::from_raw(settings.lock_state, settings.lock_end).map_err(
                |error| NetworkManagerOpErr::InternalError {
                    message: format!("Invalid persisted resistance lock: {error}"),
                },
            )?;
        Ok(resistance_manager)
    }

    /// Increments the aggregate blocked-attempts counter for today (UTC).
    ///
    /// The proxy calls this on every block decision. The counter is a single
    /// per-day aggregate row in `blocked_attempts` — no per-site history.
    pub fn increment_blocked_attempt(&mut self) -> Result<(), NetworkManagerOpErr> {
        let today = chrono::Utc::now().date_naive();
        self.db.increment_blocked_attempts(today)?;
        Ok(())
    }

    /// Returns today's aggregate blocked-attempts count.
    pub fn get_blocked_attempts_today(&self) -> u64 {
        let today = chrono::Utc::now().date_naive();
        self.db.get_blocked_attempts_for_date(today).unwrap_or(0)
    }

    fn load_safe_search_enforcements(
        db: &Arc<EngineDB>,
    ) -> Result<HashMap<String, SafeSearchEnforcement>, NetworkManagerOpErr> {
        let mut enforcements = HashMap::new();

        let models = db.get_all_safe_search_enforcements().map_err(|error| {
            NetworkManagerOpErr::InternalError {
                message: format!("DB Error fetching safe search enforcements: {:?}", error),
            }
        })?;

        for model in models {
            let enforcement = match model.enforcement_type.as_str() {
                "domain_redirection" => {
                    if let Some(target) = model.target_host {
                        SafeSearchEnforcement::DomainRedirection {
                            target_host: target,
                        }
                    } else {
                        tracing::error!(
                            "Invalid domain_redirection enforcement for domain {}: target_host is missing",
                            model.domain
                        );
                        continue;
                    }
                }
                "query_parameter" => {
                    if let (Some(key), Some(value)) =
                        (model.query_param_key, model.query_param_value)
                    {
                        SafeSearchEnforcement::QueryParameter { key, value }
                    } else {
                        tracing::error!(
                            "Invalid query_parameter enforcement for domain {}: key or value is missing",
                            model.domain
                        );
                        continue;
                    }
                }
                _ => {
                    tracing::error!(
                        "Unknown enforcement type for domain {}: {}",
                        model.domain,
                        model.enforcement_type
                    );
                    continue;
                }
            };
            enforcements.insert(model.domain, enforcement);
        }

        Ok(enforcements)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{Lock, LockState, UserDefinedRule, UserDefinedRuleType};
    use crate::db::EngineDB;
    use crate::settings::Settings;
    use chrono::Local;
    use std::sync::Arc;
    use tempfile::tempdir;

    struct TestContext {
        manager: NetworkManager,
        _temp_dir: tempfile::TempDir,
    }

    fn setup_test_manager() -> TestContext {
        let temp_dir = tempdir().unwrap();
        let db_path = temp_dir.path().join("test_db.sqlite");

        // One shared process-wide sites dir for all unit tests (TESTINFRA-01).
        Settings::set_test_sites_dir(Settings::shared_test_sites_dir());

        let db = EngineDB::from(&db_path).unwrap();
        let db_lock = Arc::new(db);
        let account_manager = crate::manager::AccountManager::from(db_lock.clone()).unwrap();
        let manager = NetworkManager::from(db_lock, account_manager).unwrap();

        TestContext {
            manager,
            _temp_dir: temp_dir,
        }
    }
    #[test]
    fn debug_free_suppresses_saved_credentials_but_default_restores_them() {
        let mut ctx = setup_test_manager();

        assert!(ctx.manager.sends_registered_credentials());
        ctx.manager.set_debug_pro_policy(DebugProPolicy::Free);
        assert!(!ctx.manager.sends_registered_credentials());
        ctx.manager.set_debug_pro_policy(DebugProPolicy::Pro);
        assert!(ctx.manager.sends_registered_credentials());
        ctx.manager.set_debug_pro_policy(DebugProPolicy::Default);
        assert!(ctx.manager.sends_registered_credentials());
    }

    #[test]
    fn persisted_resistance_errors_are_not_silently_replaced_by_inactive_settings() {
        use diesel::connection::SimpleConnection;

        let temp = tempdir().unwrap();
        let db = Arc::new(EngineDB::from(&temp.path().join("invalid-resistance.sqlite")).unwrap());
        let mut connection = db.get_db_connection().unwrap();
        connection.batch_execute(
            "PRAGMA ignore_check_constraints = ON; UPDATE resistance_mode_settings SET lock_state = 'bogus'; PRAGMA ignore_check_constraints = OFF;"
        ).unwrap();
        drop(connection);
        assert!(NetworkManager::load_resistance_manager(&db).is_err());
    }

    #[test]
    fn test_network_manager_from_db() {
        let mut ctx = setup_test_manager();

        // Create some initial data in DB directly or via manager
        let list_id = ctx
            .manager
            .create_network_block("Test List".into())
            .unwrap();

        // Re-create manager from DB to test loading
        let db = ctx.manager.db.clone();
        let account_manager = AccountManager::from(db.clone()).unwrap();
        let new_manager = NetworkManager::from(db, account_manager).unwrap();

        assert!(new_manager.network_blocks.contains_key(&list_id));
    }

    #[test]
    fn test_lock_persists_across_manager_reload() {
        // Spec §3.3/§5: a time-lock must survive an engine restart — otherwise
        // restarting the engine would defeat the lock. Rebuilding the manager
        // from the same DB simulates a restart; the reloaded lock must still
        // be active, keep its end time, and still constrain the block.
        let mut ctx = setup_test_manager();

        let list_id = ctx
            .manager
            .create_network_block("Persistent Lock List".into())
            .unwrap();

        // Lock until a defined end time (second precision, like the DB stores it).
        let lock_end = (Local::now() + chrono::Duration::hours(1))
            .format(crate::core::constants::DATETIME_FORMAT)
            .to_string();
        let lock_end_time = chrono::NaiveDateTime::parse_from_str(
            &lock_end,
            crate::core::constants::DATETIME_FORMAT,
        )
        .unwrap()
        .and_local_timezone(Local)
        .unwrap();
        ctx.manager
            .set_lock(
                &list_id,
                Lock::from(LockState::ActiveUntilLockEnd { end: lock_end_time }),
            )
            .unwrap();

        // Simulate a restart: reload the manager from the same database.
        let db = ctx.manager.db.clone();
        let account_manager = AccountManager::from(db.clone()).unwrap();
        let new_manager = NetworkManager::from(db, account_manager).unwrap();

        // The lock is still loaded, active, and carries the same end time.
        let reloaded_lock = new_manager.get_lock_of(&list_id).unwrap();
        assert!(matches!(
            reloaded_lock.get_state(),
            LockState::ActiveUntilLockEnd { .. }
        ));
        assert_eq!(
            reloaded_lock.get_end_time().map(|end| end
                .format(crate::core::constants::DATETIME_FORMAT)
                .to_string()),
            Some(lock_end.clone()),
            "the lock's end time must survive a reload"
        );
        assert!(
            reloaded_lock.is_active(
                new_manager
                    .get_network_block_from(&list_id)
                    .unwrap()
                    .get_schedule(),
                &Local::now()
            )
        );

        // Enforcement must survive too: deletion, exception-add, and lock
        // removal/downgrade are all refused after the reload.
        let mut reloaded = new_manager;
        assert!(reloaded.delete_network_block(&list_id).is_err());
        assert!(
            reloaded
                .add_exceptions(&list_id, vec!["allowed.example.com".into()])
                .is_err()
        );
        assert!(
            reloaded
                .set_lock(&list_id, Lock::from(LockState::Inactive))
                .is_err()
        );
        assert!(
            reloaded
                .set_lock(&list_id, Lock::from(LockState::ActiveDuringSchedule))
                .is_err()
        );
    }

    #[test]
    fn test_get_mut_net_list_from() {
        let mut ctx = setup_test_manager();

        let list_id = ctx
            .manager
            .create_network_block("Mutable List".into())
            .unwrap();

        let list = ctx.manager.get_mut_network_block_from(&list_id);
        assert!(list.is_some());

        let list = ctx
            .manager
            .get_mut_network_block_from(&NetworkBlockId::from(uuid::Uuid::nil()));
        assert!(list.is_none());
    }

    #[tokio::test]
    async fn test_is_host_blocked() {
        let mut ctx = setup_test_manager();

        let list_id = ctx
            .manager
            .create_network_block("Block List".into())
            .unwrap();

        // A block is only active while its schedule matches (a block with no
        // schedule never matches). Activate it with an all-day entry.
        ctx.manager
            .add_schedule_entries(
                &list_id,
                vec![
                    crate::core::ScheduleEntry::from(
                        crate::core::ScheduleEntryId::from(uuid::Uuid::now_v7()),
                        list_id.clone(),
                        chrono::NaiveTime::from_hms_opt(0, 0, 0).unwrap(),
                        chrono::NaiveTime::from_hms_opt(0, 0, 0).unwrap(),
                        chrono::WeekdaySet::ALL,
                    )
                    .unwrap(),
                ],
            )
            .unwrap();

        // Add a user defined entry to block "example.com"
        ctx.manager
            .add_user_defined_entries(
                &list_id,
                vec![UserDefinedRule::new(
                    "example.com".into(),
                    UserDefinedRuleType::Domain,
                )],
            )
            .unwrap();

        // Lock the list to make it active
        let lock_end_time = Local::now() + chrono::Duration::hours(1);
        let lock = Lock::from(LockState::ActiveUntilLockEnd { end: lock_end_time });
        ctx.manager.set_lock(&list_id, lock).unwrap();
        let uri = "http://example.com".parse::<http::Uri>().unwrap();
        assert!(!matches!(
            ctx.manager.is_uri_blocked(&uri),
            crate::core::BlockingResult::NotBlocked
        ));
        assert!(!matches!(
            ctx.manager.is_host_blocked_at_connect("example.com"),
            crate::core::BlockingResult::NotBlocked
        ));
        assert!(
            !ctx.manager.requires_tls_interception("example.com"),
            "a pure domain block must be enforceable before TLS"
        );

        let uri_safe = "http://google.com".parse::<http::Uri>().unwrap();
        assert!(matches!(
            ctx.manager.is_uri_blocked(&uri_safe),
            crate::core::BlockingResult::NotBlocked
        ));
    }

    #[tokio::test]
    async fn test_exceptions_override_blocklist() {
        let mut ctx = setup_test_manager();

        // Block List blocking example.com and other-blocked.com
        let list_id = ctx
            .manager
            .create_network_block("Block List".into())
            .unwrap();
        ctx.manager
            .add_user_defined_entries(
                &list_id,
                vec![
                    UserDefinedRule::new("example.com".into(), UserDefinedRuleType::Domain),
                    UserDefinedRule::new("other-blocked.com".into(), UserDefinedRuleType::Domain),
                ],
            )
            .unwrap();

        // Exception allowing example.com only
        ctx.manager
            .add_exceptions(&list_id, vec!["example.com".into()])
            .unwrap();

        // Activate the block (all-day schedule + lock) so the exception is
        // really exercised — an inactive block would pass for the wrong
        // reason.
        ctx.manager
            .add_schedule_entries(
                &list_id,
                vec![
                    crate::core::ScheduleEntry::from(
                        crate::core::ScheduleEntryId::from(uuid::Uuid::now_v7()),
                        list_id.clone(),
                        chrono::NaiveTime::from_hms_opt(0, 0, 0).unwrap(),
                        chrono::NaiveTime::from_hms_opt(0, 0, 0).unwrap(),
                        chrono::WeekdaySet::ALL,
                    )
                    .unwrap(),
                ],
            )
            .unwrap();

        let lock_end_time = Local::now() + chrono::Duration::hours(1);
        let lock_block = Lock::from(LockState::ActiveUntilLockEnd { end: lock_end_time });
        ctx.manager.set_lock(&list_id, lock_block).unwrap();

        let uri = "http://example.com".parse::<http::Uri>().unwrap();
        // Should NOT be blocked because it's in the whitelist/exceptions
        assert!(matches!(
            ctx.manager.is_uri_blocked(&uri),
            crate::core::BlockingResult::NotBlocked
        ));

        // A non-excepted host on the same active block IS blocked — proves
        // the block is genuinely active and the exception is what allows
        // example.com through.
        let other = "http://other-blocked.com".parse::<http::Uri>().unwrap();
        assert!(!matches!(
            ctx.manager.is_uri_blocked(&other),
            crate::core::BlockingResult::NotBlocked
        ));

        // CONNECT cannot see URL exceptions, so hostname blocking is deferred
        // to the decrypted request path for hosts covered by this block.
        assert!(matches!(
            ctx.manager.is_host_blocked_at_connect("example.com"),
            crate::core::BlockingResult::NotBlocked
        ));
        assert!(ctx.manager.requires_tls_interception("example.com"));
        assert!(ctx.manager.requires_tls_interception("other-blocked.com"));
    }

    #[test]
    fn test_blocked_attempts_aggregate_increments() {
        // The aggregate blocked-attempts counter is a single per-day row in
        // `blocked_attempts`, derived only from block decisions.
        let mut ctx = setup_test_manager();
        assert_eq!(ctx.manager.get_blocked_attempts_today(), 0);

        ctx.manager.increment_blocked_attempt().unwrap();
        ctx.manager.increment_blocked_attempt().unwrap();
        ctx.manager.increment_blocked_attempt().unwrap();

        assert_eq!(ctx.manager.get_blocked_attempts_today(), 3);
    }
}
