pub use crate::types::{ScheduleMode, SitePackFormat, SitePackSourceType, UserDefinedRule, UserDefinedRuleType};
use serde::{Deserialize, Serialize};

// --- network_list.rs ---

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct NetworkBlockSchema {
    pub id: uuid::Uuid,
    pub name: String,
    pub enabled: bool,
    pub schedule_mode: ScheduleMode,
    pub is_active: bool,
    pub is_locked: bool,
    pub lock_state: LockState,
    pub safe_search: bool,
    pub icon: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GetAllNetworkBlocksResponse {
    pub network_blocks: Vec<NetworkBlockSchema>,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CreateNetworkBlockRequest {
    pub block_name: String,
    pub icon: Option<String>,
}

/// Entire editor draft, persisted in one SQLite transaction.
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SaveNetworkBlockRequest {
    /// Omit the ID when creating a new block.
    pub id: Option<uuid::Uuid>,
    pub name: String,
    pub icon: Option<String>,
    pub safe_search: bool,
    pub rules: Vec<UserDefinedRule>,
    pub schedule_entries: Vec<BaseScheduleEntrySchema>,
    pub schedule_mode: ScheduleMode,
    pub site_pack_ids: Vec<String>,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SaveNetworkBlockResponse {
    pub network_block: NetworkBlockSchema,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SetIconRequest {
    pub icon: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CreateNetworkBlockResponse {
    pub network_block: NetworkBlockSchema,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RenameNetworkBlockRequest {
    pub new_name: String,
}

// --- sites_list.rs ---

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SitePackSchema {
    pub id: String,
    pub name: String,
    pub description: String,
    pub icon: Option<String>,
    pub is_synced: bool,
    /// True when the local data was installed from the installer's offline
    /// bundle (a `.bundled` marker next to `pack.acep`). Cleared automatically
    /// whenever the engine swaps the pack directory with downloaded data.
    pub is_bundled: bool,
    pub entries_count: u64,
    pub requires_pro: bool,
    /// Whether Ace's release catalogue owns this pack (as opposed to a user import).
    pub is_remote: bool,
    pub last_updated_at: Option<String>,
    /// Content version of the local pack data (`site_packs.version`): the
    /// server release version when downloaded/updated, or the bundle content
    /// version (`YYYY.MM.DD`) when installed from the installer.
    pub version: Option<String>,
    /// Lock-state exposure (canonical invariant): true when the pack is
    /// synchronized AND at least one currently-locked network block
    /// references it. Locked packs must not be deleted or resynced; the
    /// engine enforces this server-side regardless of the UI state.
    pub is_locked: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GetAllSitePacksResponse {
    pub site_packs: Vec<SitePackSchema>,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct BaseSitePackSourceSchema {
    pub source: String,
    pub source_type: SitePackSourceType,
    pub format: SitePackFormat,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CreateSitePackRequest {
    pub name: String,
    pub description: Option<String>,
    pub icon: Option<String>,
    pub custom_folder: Option<String>,
    pub sources: Vec<BaseSitePackSourceSchema>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SitePackSourceSchema {
    pub id: String,
    pub site_pack_id: String,
    pub source: String,
    pub source_type: SitePackSourceType,
    pub format: SitePackFormat,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GetSitePackSourcesResponse {
    pub sources: Vec<SitePackSourceSchema>,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AddSitePackSourceRequest {
    pub source: String,
    pub source_type: SitePackSourceType,
    pub format: SitePackFormat,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AddSitePackSourceResponse {
    pub source: SitePackSourceSchema,
}

// --- user_rules.rs ---

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct UserDefinedRuleSchema {
    pub id: uuid::Uuid,
    pub network_block_id: uuid::Uuid,
    pub rule: String,
    pub rule_type: UserDefinedRuleType,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GetUserDefinedRulesResponse {
    pub user_defined_rules: Vec<UserDefinedRuleSchema>,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AddUserDefinedRulesRequest {
    pub rules: Vec<UserDefinedRule>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AddUserDefinedRulesResponse {
    pub user_defined_rules: Vec<UserDefinedRuleSchema>,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DeleteUserRuleRequest {
    pub rule_id: uuid::Uuid,
}

// --- exceptions.rs ---

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Exception {
    pub id: uuid::Uuid,
    pub rule: String,
    pub network_block_id: uuid::Uuid,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GetExceptionsResponse {
    pub exceptions: Vec<Exception>,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AddExceptionsRequest {
    pub exceptions: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AddExceptionsResponse {
    pub exceptions: Vec<Exception>,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DeleteExceptionRequest {
    pub exception_id: uuid::Uuid,
}

// --- schedule.rs ---

/// Represents the data of a ScheduleEntry without the ID
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct BaseScheduleEntrySchema {
    pub start_time: chrono::NaiveTime,
    pub end_time: chrono::NaiveTime,
    pub monday: bool,
    pub tuesday: bool,
    pub wednesday: bool,
    pub thursday: bool,
    pub friday: bool,
    pub saturday: bool,
    pub sunday: bool,
}

impl BaseScheduleEntrySchema {
    pub fn to_weekday_set(&self) -> chrono::WeekdaySet {
        use chrono::{Weekday, WeekdaySet};
        let mut set = WeekdaySet::EMPTY;
        for (present, day) in [
            (self.monday, Weekday::Mon),
            (self.tuesday, Weekday::Tue),
            (self.wednesday, Weekday::Wed),
            (self.thursday, Weekday::Thu),
            (self.friday, Weekday::Fri),
            (self.saturday, Weekday::Sat),
            (self.sunday, Weekday::Sun),
        ] {
            if present {
                set.insert(day);
            }
        }
        set
    }

}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleEntrySchema {
    pub id: uuid::Uuid,
    pub network_block_id: uuid::Uuid,
    pub start_time: chrono::NaiveTime,
    pub end_time: chrono::NaiveTime,
    pub monday: bool,
    pub tuesday: bool,
    pub wednesday: bool,
    pub thursday: bool,
    pub friday: bool,
    pub saturday: bool,
    pub sunday: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GetScheduleEntriesResponse {
    pub schedule_entries: Vec<ScheduleEntrySchema>,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AddScheduleEntriesRequest {
    pub schedule_entries: Vec<BaseScheduleEntrySchema>,
}

// --- lock.rs ---

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct NetworkListLockSchema {
    pub network_block_id: uuid::Uuid,
    pub is_active: bool,
    pub lock_state: LockState,
    pub lock_end: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GetNetworkLockResponse {
    pub lock: NetworkListLockSchema,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SetNetworkLockRequest {
    pub lock_state: String,
    pub lock_end: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SetNetworkLockResponse {
    pub lock: NetworkListLockSchema,
}

// --- connection.rs ---

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct NetworkBlockToSitePackConnection {
    pub network_block_id: uuid::Uuid,
    pub site_pack_id: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GetNetListToSitePacksResponse {
    pub connections: Vec<NetworkBlockToSitePackConnection>,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AddNetListToSitePackRequest {
    pub sites_list_id: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AddNetListToSitePackResponse {
    pub connection: NetworkBlockToSitePackConnection,
}

// --- route_resistance_mode.rs ---

/// Machine-readable enforcement status for Resistance Mode.
///
/// The engine never reports `operational` merely because the master setting
/// is enabled: scripts must be loaded, eligible for injection, and have at least one enabled intervention.
pub use crate::types::EnforcementStatus;

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ResistanceModeSettings {
    pub enabled: bool,
    pub is_locked: bool,
    pub lock_state: LockState,
    pub lock_end: Option<String>,
    /// Installed scripts version (from the last successful download).
    pub scripts_version: Option<String>,
    /// True when a valid script catalog/tree is loaded in memory.
    pub scripts_loaded: bool,
    /// Total number of loaded scripts (all domains, including generic).
    pub scripts_total: u32,
    /// Number of loaded scripts that are enabled.
    pub scripts_enabled: u32,
    /// Whether the user is currently eligible under the Pro state (cached).
    pub pro_eligible: bool,
    /// Whether enforcement is operational right now, plus a stable reason.
    pub enforcement_status: EnforcementStatus,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ScriptInfo {
    pub id: String,
    pub domain: String,
    pub name: String,
    pub description: String,
    pub is_enabled: bool,
    pub requires_pro: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SetEnabledRequest {
    pub enabled: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GetAllScriptsResponse {
    pub scripts: Vec<ScriptInfo>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiDocError {
    pub error: String,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountInfoResponse {
    pub is_connected: bool,
    pub is_pro: bool,
    pub tos_accepted: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetApiKeyRequest {
    pub api_key: String,
}

// --- route_backup.rs ---
pub use crate::types::{
    BackupNetworkBlock, BackupScheduleEntry, BackupSitePack, BackupSitePackSource, EngineBackup,
};
pub type EngineBackupSchema = EngineBackup;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LockState {
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end: Option<String>,
}

// --- System / Update routes ---

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub enum BinaryUpdateStatus {
    /// A signed release check is currently in progress.
    Checking,
    /// No signing trust and/or signed feed has been provisioned.
    Disabled,
    /// Valid signed feed but no newer compatible stable release.
    UpToDate,
    /// Authenticated newer stable release (not yet downloaded or installed).
    Available,
    /// A signed MSI is being downloaded without stopping protection.
    Downloading,
    /// The downloaded MSI is undergoing Authenticode/integrity checks.
    Verifying,
    /// MSI downloaded, hashed and verified with Windows Authenticode.
    Downloaded,
    /// A network error, malformed manifest or bad signature.
    Error,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct BinaryUpdateInfo {
    pub current_version: String,
    pub latest_version: Option<String>,
    pub available: bool,
    pub status: BinaryUpdateStatus,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SitePackUpdateEntry {
    pub id: String,
    pub name: String,
    pub current_version: String,
    pub latest_version: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ContentUpdateInfo {
    pub site_packs_needing_update: Vec<SitePackUpdateEntry>,
    pub resistance_scripts_need_update: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct UpdateCheckResponse {
    pub engine: BinaryUpdateInfo,
    pub content: ContentUpdateInfo,
}

// --- route_system.rs (version) ---

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct VersionInfo {
    /// Semantic version of the engine (from Cargo.toml)
    pub version: String,
    /// Build profile: "debug" or "release"
    pub build: String,
}

// --- route_unlock.rs ---

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct UnlockChallengeInitiateResponse {
    pub challenge_id: uuid::Uuid,
    pub reflection_prompt: String,
    pub min_words: u32,
    pub cooldown_seconds: i64,
    pub initiated_at: String,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct UnlockChallengeConfirmRequest {
    pub challenge_id: uuid::Uuid,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct UnlockChallengeConfirmResponse {
    pub network_block: NetworkBlockSchema,
}

// --- route_dashboard.rs ---

/// A flattened snapshot of a single network block with all nested data included.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct NetworkBlockSnapshot {
    pub block: NetworkBlockSchema,
    pub lock: Option<NetworkListLockSchema>,
    pub schedule_entries: Vec<ScheduleEntrySchema>,
    pub site_pack_connection_count: usize,
    pub user_rules_count: usize,
}

/// A single local calendar day metric data point (`YYYY-MM-DD`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DailyMetricPoint {
    pub date: String,
    pub count: u64,
}

/// Aggregate blocked-attempts count attributed to a single Network Block.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BlockMetricSummary {
    pub network_block_id: uuid::Uuid,
    pub attempts_last_7_days: u64,
}

/// Privacy-safe aggregate local metrics returned inside [`DashboardSnapshotResponse`].
/// Never contains URLs, domains, or browsing history.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DashboardMetrics {
    /// Daily blocked-attempts counts for the last 14 local days (oldest to newest).
    pub blocked_attempts_daily: Vec<DailyMetricPoint>,
    /// Daily Resistance Mode intervention counts for the last 14 local days (oldest to newest).
    pub resistance_interventions_daily: Vec<DailyMetricPoint>,
    /// Today's aggregate Resistance Mode interventions.
    pub resistance_interventions_today: u64,
    /// Blocked-attempts totals per Network Block over the last 7 local days (descending).
    pub blocked_by_block: Vec<BlockMetricSummary>,
    /// 24-element array (local hours 0..23) summing blocked attempts over the last 7 days.
    pub blocked_by_hour: Vec<u64>,
}

/// Single-call response that returns all data the dashboard needs.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct DashboardSnapshotResponse {
    pub blocks: Vec<NetworkBlockSnapshot>,
    /// Today's aggregate blocked-attempts count.
    pub blocked_attempts: u64,
    pub resistance_mode_settings: Option<ResistanceModeSettings>,
    #[serde(default)]
    pub metrics: DashboardMetrics,
}

/// Body for the 425 Too Early response — includes how many seconds to wait.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TooEarlyResponse {
    pub error: String,
    pub retry_after_seconds: i64,
}
