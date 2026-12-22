//! Typed remoc RPC contract shared between `ace-engine` and desktop clients.
use crate::schemas::*;
use crate::types::{DebugProPolicy, EngineBackup, SitePackCreationStatus};
use remoc::rtc::CallError;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateCheckIntervalResponse {
    pub interval_seconds: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcError {
    pub status: u16,
    pub code: String,
    pub error: String,
}

pub type RpcResult<T> = Result<T, RpcError>;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcResponse {
    pub status: u16,
    pub body: serde_json::Value,
}

/// Wire-safe result for the unlock flow. The Tauri bridge preserves the
/// existing HTTP-shaped {status, body} UI contract at the presentation edge.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum UnlockConfirmOutcome {
    TooEarly(TooEarlyResponse),
    Unlocked(UnlockChallengeConfirmResponse),
}

/// One remote trait method per original control operation. This is *not*
/// a JSON command router: Remoc generates request enums and dispatch.
#[remoc::rtc::remote]
pub trait EngineControl {
    async fn get_account_info(
        &self,
        capability: Option<String>,
    ) -> Result<RpcResult<AccountInfoResponse>, CallError>;
    async fn refresh_account(
        &self,
        capability: Option<String>,
    ) -> Result<RpcResult<AccountInfoResponse>, CallError>;
    async fn accept_tos(&self, capability: Option<String>) -> Result<RpcResult<()>, CallError>;
    async fn set_api_key(
        &self,
        capability: Option<String>,
        payload: SetApiKeyRequest,
    ) -> Result<RpcResult<()>, CallError>;
    async fn logout(&self, capability: Option<String>) -> Result<RpcResult<()>, CallError>;
    async fn export_backup(
        &self,
        capability: Option<String>,
    ) -> Result<RpcResult<EngineBackup>, CallError>;
    async fn export_backup_to_cloud(
        &self,
        capability: Option<String>,
    ) -> Result<RpcResult<()>, CallError>;
    async fn import_backup_from_cloud(
        &self,
        capability: Option<String>,
    ) -> Result<RpcResult<()>, CallError>;
    async fn import_backup(
        &self,
        capability: Option<String>,
        payload: EngineBackup,
    ) -> Result<RpcResult<()>, CallError>;
    async fn get_dashboard_snapshot(
        &self,
        capability: Option<String>,
    ) -> Result<RpcResult<DashboardSnapshotResponse>, CallError>;
    async fn get_debug_pro_policy(
        &self,
        capability: Option<String>,
    ) -> Result<RpcResult<DebugProPolicy>, CallError>;
    async fn set_debug_pro_policy(
        &self,
        capability: Option<String>,
        policy: DebugProPolicy,
    ) -> Result<RpcResult<()>, CallError>;
    async fn hide_files(&self, capability: Option<String>) -> Result<RpcResult<()>, CallError>;
    async fn show_files(&self, capability: Option<String>) -> Result<RpcResult<()>, CallError>;
    async fn get_update_check_interval(
        &self,
        capability: Option<String>,
    ) -> Result<RpcResult<UpdateCheckIntervalResponse>, CallError>;
    async fn set_update_check_interval(
        &self,
        capability: Option<String>,
        seconds: u64,
    ) -> Result<RpcResult<()>, CallError>;
    async fn reset_tos(&self, capability: Option<String>) -> Result<RpcResult<()>, CallError>;
    async fn get_lock(
        &self,
        capability: Option<String>,
        network_block_id: uuid::Uuid,
    ) -> Result<RpcResult<GetNetworkLockResponse>, CallError>;
    async fn set_lock(
        &self,
        capability: Option<String>,
        network_block_id: uuid::Uuid,
        payload: SetNetworkLockRequest,
    ) -> Result<RpcResult<SetNetworkLockResponse>, CallError>;
    async fn get_net_block_to_site_pack_connections(
        &self,
        capability: Option<String>,
        network_block_id: uuid::Uuid,
    ) -> Result<RpcResult<GetNetListToSitePacksResponse>, CallError>;
    async fn add_net_block_to_site_pack_connection(
        &self,
        capability: Option<String>,
        network_block_id: uuid::Uuid,
        payload: AddNetListToSitePackRequest,
    ) -> Result<RpcResult<AddNetListToSitePackResponse>, CallError>;
    async fn remove_net_block_to_site_pack_connection(
        &self,
        capability: Option<String>,
        network_block_id: uuid::Uuid,
        site_pack_id: String,
    ) -> Result<RpcResult<()>, CallError>;
    async fn rename_network_block(
        &self,
        capability: Option<String>,
        network_block_id: uuid::Uuid,
        payload: RenameNetworkBlockRequest,
    ) -> Result<RpcResult<()>, CallError>;
    async fn get_all_network_blocks(
        &self,
        capability: Option<String>,
    ) -> Result<RpcResult<GetAllNetworkBlocksResponse>, CallError>;
    async fn create_network_block(
        &self,
        capability: Option<String>,
        payload: CreateNetworkBlockRequest,
    ) -> Result<RpcResult<CreateNetworkBlockResponse>, CallError>;
    async fn save_network_block(
        &self,
        capability: Option<String>,
        payload: SaveNetworkBlockRequest,
    ) -> Result<RpcResult<SaveNetworkBlockResponse>, CallError>;
    async fn delete_network_block(
        &self,
        capability: Option<String>,
        network_block_id: uuid::Uuid,
    ) -> Result<RpcResult<()>, CallError>;
    async fn set_network_block_safe_search(
        &self,
        capability: Option<String>,
        network_block_id: uuid::Uuid,
        payload: SetEnabledRequest,
    ) -> Result<RpcResult<()>, CallError>;
    async fn set_network_block_enabled(
        &self,
        capability: Option<String>,
        network_block_id: uuid::Uuid,
        payload: SetEnabledRequest,
    ) -> Result<RpcResult<()>, CallError>;
    async fn set_network_block_icon(
        &self,
        capability: Option<String>,
        network_block_id: uuid::Uuid,
        payload: SetIconRequest,
    ) -> Result<RpcResult<()>, CallError>;
    async fn get_resistance_mode_settings(
        &self,
        capability: Option<String>,
    ) -> Result<RpcResult<ResistanceModeSettings>, CallError>;
    async fn set_resistance_mode_enabled(
        &self,
        capability: Option<String>,
        payload: SetEnabledRequest,
    ) -> Result<RpcResult<()>, CallError>;
    async fn set_resistance_mode_lock(
        &self,
        capability: Option<String>,
        payload: SetNetworkLockRequest,
    ) -> Result<RpcResult<()>, CallError>;
    async fn get_all_scripts(
        &self,
        capability: Option<String>,
    ) -> Result<RpcResult<GetAllScriptsResponse>, CallError>;
    async fn get_script(
        &self,
        capability: Option<String>,
        script_id: String,
    ) -> Result<RpcResult<ScriptInfo>, CallError>;
    async fn set_script_enabled(
        &self,
        capability: Option<String>,
        script_id: String,
        payload: SetEnabledRequest,
    ) -> Result<RpcResult<()>, CallError>;
    async fn download_resistance_scripts(
        &self,
        capability: Option<String>,
    ) -> Result<RpcResult<()>, CallError>;
    async fn get_schedule_entries(
        &self,
        capability: Option<String>,
        network_block_id: uuid::Uuid,
    ) -> Result<RpcResult<GetScheduleEntriesResponse>, CallError>;
    async fn add_schedule_entries(
        &self,
        capability: Option<String>,
        network_block_id: uuid::Uuid,
        payload: AddScheduleEntriesRequest,
    ) -> Result<RpcResult<()>, CallError>;
    async fn edit_schedule_entry(
        &self,
        capability: Option<String>,
        schedule_entry_id: uuid::Uuid,
        entry: BaseScheduleEntrySchema,
    ) -> Result<RpcResult<()>, CallError>;
    async fn delete_schedule_entry(
        &self,
        capability: Option<String>,
        schedule_entry_id: uuid::Uuid,
    ) -> Result<RpcResult<()>, CallError>;
    async fn get_all_site_packs(
        &self,
        capability: Option<String>,
    ) -> Result<RpcResult<GetAllSitePacksResponse>, CallError>;
    async fn create_site_pack(
        &self,
        capability: Option<String>,
        payload: CreateSitePackRequest,
    ) -> Result<RpcResult<remoc::rch::mpsc::Receiver<SitePackCreationStatus>>, CallError>;
    async fn delete_site_pack(
        &self,
        capability: Option<String>,
        site_pack_id: String,
    ) -> Result<RpcResult<()>, CallError>;
    async fn resync_site_pack(
        &self,
        capability: Option<String>,
        site_pack_id: String,
    ) -> Result<RpcResult<remoc::rch::mpsc::Receiver<SitePackCreationStatus>>, CallError>;
    async fn get_site_pack_sources(
        &self,
        capability: Option<String>,
        site_pack_id: String,
    ) -> Result<RpcResult<GetSitePackSourcesResponse>, CallError>;
    async fn add_site_pack_source(
        &self,
        capability: Option<String>,
        site_pack_id: String,
        payload: AddSitePackSourceRequest,
    ) -> Result<RpcResult<AddSitePackSourceResponse>, CallError>;
    async fn delete_site_pack_source(
        &self,
        capability: Option<String>,
        source_id: uuid::Uuid,
    ) -> Result<RpcResult<()>, CallError>;
    async fn re_enable_remote_site_packs(
        &self,
        capability: Option<String>,
    ) -> Result<RpcResult<()>, CallError>;
    async fn ping(&self, capability: Option<String>) -> Result<RpcResult<String>, CallError>;
    async fn get_version(
        &self,
        capability: Option<String>,
    ) -> Result<RpcResult<VersionInfo>, CallError>;
    async fn open_pro_page(
        &self,
        capability: Option<String>,
    ) -> Result<RpcResult<String>, CallError>;
    async fn check_updates(
        &self,
        capability: Option<String>,
    ) -> Result<RpcResult<UpdateCheckResponse>, CallError>;
    async fn trigger_content_update(
        &self,
        capability: Option<String>,
    ) -> Result<RpcResult<()>, CallError>;
    async fn shutdown(
        &self,
        capability: Option<String>,
        reply_ack: remoc::rch::oneshot::Receiver<()>,
    ) -> Result<RpcResult<()>, CallError>;
    async fn initiate_unlock(
        &self,
        capability: Option<String>,
        network_block_id: uuid::Uuid,
    ) -> Result<RpcResult<UnlockChallengeInitiateResponse>, CallError>;
    async fn confirm_unlock(
        &self,
        capability: Option<String>,
        network_block_id: uuid::Uuid,
        payload: UnlockChallengeConfirmRequest,
    ) -> Result<RpcResult<UnlockConfirmOutcome>, CallError>;
    async fn get_user_rules(
        &self,
        capability: Option<String>,
        network_block_id: uuid::Uuid,
    ) -> Result<RpcResult<GetUserDefinedRulesResponse>, CallError>;
    async fn add_user_rules(
        &self,
        capability: Option<String>,
        network_block_id: uuid::Uuid,
        payload: AddUserDefinedRulesRequest,
    ) -> Result<RpcResult<AddUserDefinedRulesResponse>, CallError>;
    async fn delete_user_rule(
        &self,
        capability: Option<String>,
        user_rule_id: uuid::Uuid,
    ) -> Result<RpcResult<()>, CallError>;
}
