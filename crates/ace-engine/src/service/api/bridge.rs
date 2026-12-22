//! Generated explicit Tauri-boundary dispatch to the typed remoc RTC methods.
//! This is not an IPC protocol or a string-based wire router.
use super::rpc::{EngineControl, EngineControlClient, RpcError, RpcResponse, UnlockConfirmOutcome};
use super::schemas::*;
use crate::core::network_block::site_pack::SitePackCreationStatus;
use remoc::rtc::Client as _;
use serde_json::Value;
use std::future::Future;
use std::sync::OnceLock;

struct PooledSlot {
    next_generation: u64,
    active: Option<(u64, EngineControlClient)>,
}

/// Process-wide persistent Remoc client pool.
///
/// Remoc multiplexes concurrent RPCs and streams over a single underlying OS
/// pipe/socket connection, so reusing the client eliminates per-call socket
/// handshakes while automatically reconnecting if the engine restarts.
/// A generation counter prevents a stale caller's invalidation from evicting a
/// newer healthy connection established concurrently.
struct ClientPool {
    slot: tokio::sync::Mutex<PooledSlot>,
}

impl ClientPool {
    fn new() -> Self {
        Self {
            slot: tokio::sync::Mutex::new(PooledSlot {
                next_generation: 1,
                active: None,
            }),
        }
    }

    async fn get_or_connect<F, Fut>(&self, connect: F) -> Result<(u64, EngineControlClient), RpcError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = eyre::Result<EngineControlClient>>,
    {
        let mut slot = self.slot.lock().await;
        if let Some((generation, existing)) = slot.active.as_ref()
            && !existing.is_closed()
        {
            return Ok((*generation, existing.clone()));
        }
        // Clear any closed client before opening a fresh connection.
        slot.active = None;
        let fresh = connect().await.map_err(transport_error)?;
        let generation = slot.next_generation;
        slot.next_generation = slot.next_generation.wrapping_add(1);
        slot.active = Some((generation, fresh.clone()));
        Ok((generation, fresh))
    }

    async fn invalidate(&self, generation: u64) {
        let mut slot = self.slot.lock().await;
        if matches!(slot.active, Some((active_generation, _)) if active_generation == generation) {
            slot.active = None;
        }
    }
}

static POOLED_CLIENT: OnceLock<ClientPool> = OnceLock::new();

fn shared_pool() -> &'static ClientPool {
    POOLED_CLIENT.get_or_init(ClientPool::new)
}

const READ_ONLY_OPS: &[&str] = &[
    "ping",
    "getVersion",
    "getAccountInfo",
    "exportBackup",
    "getDashboardSnapshot",
    "getDebugProPolicy",
    "getUpdateCheckInterval",
    "getLock",
    "getNetBlockToSitePackConnections",
    "getAllNetworkBlocks",
    "getResistanceModeSettings",
    "getAllScripts",
    "getScript",
    "getScheduleEntries",
    "getAllSitePacks",
    "getSitePackSources",
    "openProPage",
    "checkUpdates",
    "getUserRules",
];

fn is_read_only_op(op: &str) -> bool {
    READ_ONLY_OPS.contains(&op)
}

fn transport_error(error: impl std::fmt::Display) -> RpcError {
    RpcError {
        status: 503,
        code: "transport_unavailable".into(),
        error: error.to_string(),
    }
}
fn serialization_error(error: impl std::fmt::Display) -> RpcError {
    RpcError {
        status: 500,
        code: "serialization_error".into(),
        error: error.to_string(),
    }
}
fn bad_args(error: impl std::fmt::Display) -> RpcError {
    RpcError {
        status: 400,
        code: "invalid_request_body".into(),
        error: error.to_string(),
    }
}

// One typed remoc call + standard JSON serialization. Only argument-free
// bridge arms use this; complex responses and streaming remain explicit.
macro_rules! no_arg_call {
    ($call:expr) => {{
        let result = ($call).await.map_err(transport_error)??;
        serde_json::to_value(result).map_err(serialization_error)
    }};
}

pub async fn call(op: &str, args: Value, capability: Option<String>) -> Result<Value, RpcError> {
    pooled_call(shared_pool(), super::transport::connect, op, args, capability).await
}

async fn pooled_call<F, Fut>(
    pool: &ClientPool,
    mut connect: F,
    op: &str,
    args: Value,
    capability: Option<String>,
) -> Result<Value, RpcError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = eyre::Result<EngineControlClient>>,
{
    let (generation, client) = pool.get_or_connect(&mut connect).await?;
    let outcome = call_with_client(&client, op, &args, capability.clone()).await;

    if op == "shutdown" {
        pool.invalidate(generation).await;
        return outcome;
    }

    match outcome {
        Err(ref error) if error.code == "transport_unavailable" => {
            pool.invalidate(generation).await;
            if is_read_only_op(op) {
                let (_, fresh_client) = pool.get_or_connect(&mut connect).await?;
                call_with_client(&fresh_client, op, &args, capability).await
            } else {
                outcome
            }
        }
        other => other,
    }
}

async fn call_with_client(
    client: &EngineControlClient,
    op: &str,
    args: &Value,
    capability: Option<String>,
) -> Result<Value, RpcError> {
    match op {
        "getAccountInfo" => no_arg_call!(client.get_account_info(capability)),
        "refreshAccount" => no_arg_call!(client.refresh_account(capability)),
        "acceptTos" => no_arg_call!(client.accept_tos(capability)),
        "setApiKey" => {
            let payload: SetApiKeyRequest =
                serde_json::from_value(args.get("payload").cloned().unwrap_or(Value::Null))
                    .map_err(bad_args)?;
            let result = client
                .set_api_key(capability, payload)
                .await
                .map_err(transport_error)??;
            serde_json::to_value(result).map_err(serialization_error)
        }
        "logout" => no_arg_call!(client.logout(capability)),
        "exportBackup" => no_arg_call!(client.export_backup(capability)),
        "exportBackupToCloud" => no_arg_call!(client.export_backup_to_cloud(capability)),
        "importBackupFromCloud" => no_arg_call!(client.import_backup_from_cloud(capability)),
        "importBackup" => {
            let payload: crate::manager::network::backup::EngineBackup =
                serde_json::from_value(args.get("payload").cloned().unwrap_or(Value::Null))
                    .map_err(bad_args)?;
            let result = client
                .import_backup(capability, payload)
                .await
                .map_err(transport_error)??;
            serde_json::to_value(result).map_err(serialization_error)
        }
        "getDashboardSnapshot" => no_arg_call!(client.get_dashboard_snapshot(capability)),
        "getDebugProPolicy" => no_arg_call!(client.get_debug_pro_policy(capability)),
        "setDebugProPolicy" => {
            let policy: crate::manager::network::DebugProPolicy =
                serde_json::from_value(args.get("policy").cloned().unwrap_or(Value::Null))
                    .map_err(bad_args)?;
            let result = client
                .set_debug_pro_policy(capability, policy)
                .await
                .map_err(transport_error)??;
            serde_json::to_value(result).map_err(serialization_error)
        }
        "hideFiles" => no_arg_call!(client.hide_files(capability)),
        "showFiles" => no_arg_call!(client.show_files(capability)),
        "getUpdateCheckInterval" => no_arg_call!(client.get_update_check_interval(capability)),
        "setUpdateCheckInterval" => {
            let seconds: u64 =
                serde_json::from_value(args.get("seconds").cloned().unwrap_or(Value::Null))
                    .map_err(bad_args)?;
            let result = client
                .set_update_check_interval(capability, seconds)
                .await
                .map_err(transport_error)??;
            serde_json::to_value(result).map_err(serialization_error)
        }
        "resetTos" => no_arg_call!(client.reset_tos(capability)),
        "getLock" => {
            let network_block_id: uuid::Uuid = serde_json::from_value(
                args.get("network_block_id").cloned().unwrap_or(Value::Null),
            )
            .map_err(bad_args)?;
            let result = client
                .get_lock(capability, network_block_id)
                .await
                .map_err(transport_error)??;
            serde_json::to_value(result).map_err(serialization_error)
        }
        "setLock" => {
            let network_block_id: uuid::Uuid = serde_json::from_value(
                args.get("network_block_id").cloned().unwrap_or(Value::Null),
            )
            .map_err(bad_args)?;
            let payload: SetNetworkLockRequest =
                serde_json::from_value(args.get("payload").cloned().unwrap_or(Value::Null))
                    .map_err(bad_args)?;
            let result = client
                .set_lock(capability, network_block_id, payload)
                .await
                .map_err(transport_error)??;
            serde_json::to_value(result).map_err(serialization_error)
        }
        "getNetBlockToSitePackConnections" => {
            let network_block_id: uuid::Uuid = serde_json::from_value(
                args.get("network_block_id").cloned().unwrap_or(Value::Null),
            )
            .map_err(bad_args)?;
            let result = client
                .get_net_block_to_site_pack_connections(capability, network_block_id)
                .await
                .map_err(transport_error)??;
            serde_json::to_value(result).map_err(serialization_error)
        }
        "addNetBlockToSitePackConnection" => {
            let network_block_id: uuid::Uuid = serde_json::from_value(
                args.get("network_block_id").cloned().unwrap_or(Value::Null),
            )
            .map_err(bad_args)?;
            let payload: AddNetListToSitePackRequest =
                serde_json::from_value(args.get("payload").cloned().unwrap_or(Value::Null))
                    .map_err(bad_args)?;
            let result = client
                .add_net_block_to_site_pack_connection(capability, network_block_id, payload)
                .await
                .map_err(transport_error)??;
            serde_json::to_value(result).map_err(serialization_error)
        }
        "removeNetBlockToSitePackConnection" => {
            let network_block_id: uuid::Uuid = serde_json::from_value(
                args.get("network_block_id").cloned().unwrap_or(Value::Null),
            )
            .map_err(bad_args)?;
            let site_pack_id: String =
                serde_json::from_value(args.get("site_pack_id").cloned().unwrap_or(Value::Null))
                    .map_err(bad_args)?;
            let result = client
                .remove_net_block_to_site_pack_connection(
                    capability,
                    network_block_id,
                    site_pack_id,
                )
                .await
                .map_err(transport_error)??;
            serde_json::to_value(result).map_err(serialization_error)
        }
        "renameNetworkBlock" => {
            let network_block_id: uuid::Uuid = serde_json::from_value(
                args.get("network_block_id").cloned().unwrap_or(Value::Null),
            )
            .map_err(bad_args)?;
            let payload: RenameNetworkBlockRequest =
                serde_json::from_value(args.get("payload").cloned().unwrap_or(Value::Null))
                    .map_err(bad_args)?;
            let result = client
                .rename_network_block(capability, network_block_id, payload)
                .await
                .map_err(transport_error)??;
            serde_json::to_value(result).map_err(serialization_error)
        }
        "getAllNetworkBlocks" => no_arg_call!(client.get_all_network_blocks(capability)),
        "createNetworkBlock" => {
            let payload: CreateNetworkBlockRequest =
                serde_json::from_value(args.get("payload").cloned().unwrap_or(Value::Null))
                    .map_err(bad_args)?;
            let result = client
                .create_network_block(capability, payload)
                .await
                .map_err(transport_error)??;
            serde_json::to_value(result).map_err(serialization_error)
        }
        "saveNetworkBlock" => {
            let payload: SaveNetworkBlockRequest =
                serde_json::from_value(args.get("payload").cloned().unwrap_or(Value::Null))
                    .map_err(bad_args)?;
            let result = client
                .save_network_block(capability, payload)
                .await
                .map_err(transport_error)??;
            serde_json::to_value(result).map_err(serialization_error)
        }
        "deleteNetworkBlock" => {
            let network_block_id: uuid::Uuid = serde_json::from_value(
                args.get("network_block_id").cloned().unwrap_or(Value::Null),
            )
            .map_err(bad_args)?;
            let result = client
                .delete_network_block(capability, network_block_id)
                .await
                .map_err(transport_error)??;
            serde_json::to_value(result).map_err(serialization_error)
        }
        "setNetworkBlockSafeSearch" => {
            let network_block_id: uuid::Uuid = serde_json::from_value(
                args.get("network_block_id").cloned().unwrap_or(Value::Null),
            )
            .map_err(bad_args)?;
            let payload: SetEnabledRequest =
                serde_json::from_value(args.get("payload").cloned().unwrap_or(Value::Null))
                    .map_err(bad_args)?;
            let result = client
                .set_network_block_safe_search(capability, network_block_id, payload)
                .await
                .map_err(transport_error)??;
            serde_json::to_value(result).map_err(serialization_error)
        }
        "setNetworkBlockEnabled" => {
            let network_block_id: uuid::Uuid = serde_json::from_value(
                args.get("network_block_id").cloned().unwrap_or(Value::Null),
            )
            .map_err(bad_args)?;
            let payload: SetEnabledRequest =
                serde_json::from_value(args.get("payload").cloned().unwrap_or(Value::Null))
                    .map_err(bad_args)?;
            let result = client
                .set_network_block_enabled(capability, network_block_id, payload)
                .await
                .map_err(transport_error)??;
            serde_json::to_value(result).map_err(serialization_error)
        }
        "setNetworkBlockIcon" => {
            let network_block_id: uuid::Uuid = serde_json::from_value(
                args.get("network_block_id").cloned().unwrap_or(Value::Null),
            )
            .map_err(bad_args)?;
            let payload: SetIconRequest =
                serde_json::from_value(args.get("payload").cloned().unwrap_or(Value::Null))
                    .map_err(bad_args)?;
            let result = client
                .set_network_block_icon(capability, network_block_id, payload)
                .await
                .map_err(transport_error)??;
            serde_json::to_value(result).map_err(serialization_error)
        }
        "getResistanceModeSettings" => {
            no_arg_call!(client.get_resistance_mode_settings(capability))
        }
        "setResistanceModeEnabled" => {
            let payload: SetEnabledRequest =
                serde_json::from_value(args.get("payload").cloned().unwrap_or(Value::Null))
                    .map_err(bad_args)?;
            let result = client
                .set_resistance_mode_enabled(capability, payload)
                .await
                .map_err(transport_error)??;
            serde_json::to_value(result).map_err(serialization_error)
        }
        "setResistanceModeLock" => {
            let payload: SetNetworkLockRequest =
                serde_json::from_value(args.get("payload").cloned().unwrap_or(Value::Null))
                    .map_err(bad_args)?;
            let result = client
                .set_resistance_mode_lock(capability, payload)
                .await
                .map_err(transport_error)??;
            serde_json::to_value(result).map_err(serialization_error)
        }
        "getAllScripts" => no_arg_call!(client.get_all_scripts(capability)),
        "getScript" => {
            let script_id: String =
                serde_json::from_value(args.get("script_id").cloned().unwrap_or(Value::Null))
                    .map_err(bad_args)?;
            let result = client
                .get_script(capability, script_id)
                .await
                .map_err(transport_error)??;
            serde_json::to_value(result).map_err(serialization_error)
        }
        "setScriptEnabled" => {
            let script_id: String =
                serde_json::from_value(args.get("script_id").cloned().unwrap_or(Value::Null))
                    .map_err(bad_args)?;
            let payload: SetEnabledRequest =
                serde_json::from_value(args.get("payload").cloned().unwrap_or(Value::Null))
                    .map_err(bad_args)?;
            let result = client
                .set_script_enabled(capability, script_id, payload)
                .await
                .map_err(transport_error)??;
            serde_json::to_value(result).map_err(serialization_error)
        }
        "downloadResistanceScripts" => no_arg_call!(client.download_resistance_scripts(capability)),
        "getScheduleEntries" => {
            let network_block_id: uuid::Uuid = serde_json::from_value(
                args.get("network_block_id").cloned().unwrap_or(Value::Null),
            )
            .map_err(bad_args)?;
            let result = client
                .get_schedule_entries(capability, network_block_id)
                .await
                .map_err(transport_error)??;
            serde_json::to_value(result).map_err(serialization_error)
        }
        "addScheduleEntries" => {
            let network_block_id: uuid::Uuid = serde_json::from_value(
                args.get("network_block_id").cloned().unwrap_or(Value::Null),
            )
            .map_err(bad_args)?;
            let payload: AddScheduleEntriesRequest =
                serde_json::from_value(args.get("payload").cloned().unwrap_or(Value::Null))
                    .map_err(bad_args)?;
            let result = client
                .add_schedule_entries(capability, network_block_id, payload)
                .await
                .map_err(transport_error)??;
            serde_json::to_value(result).map_err(serialization_error)
        }
        "editScheduleEntry" => {
            let schedule_entry_id: uuid::Uuid = serde_json::from_value(
                args.get("schedule_entry_id")
                    .cloned()
                    .unwrap_or(Value::Null),
            )
            .map_err(bad_args)?;
            let entry: BaseScheduleEntrySchema =
                serde_json::from_value(args.get("entry").cloned().unwrap_or(Value::Null))
                    .map_err(bad_args)?;
            let result = client
                .edit_schedule_entry(capability, schedule_entry_id, entry)
                .await
                .map_err(transport_error)??;
            serde_json::to_value(result).map_err(serialization_error)
        }
        "deleteScheduleEntry" => {
            let schedule_entry_id: uuid::Uuid = serde_json::from_value(
                args.get("schedule_entry_id")
                    .cloned()
                    .unwrap_or(Value::Null),
            )
            .map_err(bad_args)?;
            let result = client
                .delete_schedule_entry(capability, schedule_entry_id)
                .await
                .map_err(transport_error)??;
            serde_json::to_value(result).map_err(serialization_error)
        }
        "getAllSitePacks" => no_arg_call!(client.get_all_site_packs(capability)),
        "createSitePack" => Err(RpcError {
            status: 400,
            code: "stream_operation".into(),
            error: "Use engine_stream for this operation".into(),
        }),
        "deleteSitePack" => {
            let site_pack_id: String =
                serde_json::from_value(args.get("site_pack_id").cloned().unwrap_or(Value::Null))
                    .map_err(bad_args)?;
            let result = client
                .delete_site_pack(capability, site_pack_id)
                .await
                .map_err(transport_error)??;
            serde_json::to_value(result).map_err(serialization_error)
        }
        "resyncSitePack" => Err(RpcError {
            status: 400,
            code: "stream_operation".into(),
            error: "Use engine_stream for this operation".into(),
        }),
        "getSitePackSources" => {
            let site_pack_id: String =
                serde_json::from_value(args.get("site_pack_id").cloned().unwrap_or(Value::Null))
                    .map_err(bad_args)?;
            let result = client
                .get_site_pack_sources(capability, site_pack_id)
                .await
                .map_err(transport_error)??;
            serde_json::to_value(result).map_err(serialization_error)
        }
        "addSitePackSource" => {
            let site_pack_id: String =
                serde_json::from_value(args.get("site_pack_id").cloned().unwrap_or(Value::Null))
                    .map_err(bad_args)?;
            let payload: AddSitePackSourceRequest =
                serde_json::from_value(args.get("payload").cloned().unwrap_or(Value::Null))
                    .map_err(bad_args)?;
            let result = client
                .add_site_pack_source(capability, site_pack_id, payload)
                .await
                .map_err(transport_error)??;
            serde_json::to_value(result).map_err(serialization_error)
        }
        "deleteSitePackSource" => {
            let source_id: uuid::Uuid =
                serde_json::from_value(args.get("source_id").cloned().unwrap_or(Value::Null))
                    .map_err(bad_args)?;
            let result = client
                .delete_site_pack_source(capability, source_id)
                .await
                .map_err(transport_error)??;
            serde_json::to_value(result).map_err(serialization_error)
        }
        "reEnableRemoteSitePacks" => no_arg_call!(client.re_enable_remote_site_packs(capability)),
        "ping" => no_arg_call!(client.ping(capability)),
        "getVersion" => no_arg_call!(client.get_version(capability)),
        "openProPage" => no_arg_call!(client.open_pro_page(capability)),
        "checkUpdates" => no_arg_call!(client.check_updates(capability)),
        "triggerContentUpdate" => no_arg_call!(client.trigger_content_update(capability)),
        "shutdown" => {
            let (ack, reply_ack) = remoc::rch::oneshot::channel();
            client
                .shutdown(capability, reply_ack)
                .await
                .map_err(transport_error)??;
            // Authorization has been received. A disconnect while acknowledging
            // does not undo the committed shutdown; the installer independently
            // checks that both services actually stop.
            if let Ok(sending) = ack.send(()) {
                let _ = tokio::time::timeout(std::time::Duration::from_secs(5), sending).await;
            }
            Ok(Value::Null)
        }
        "initiateUnlock" => {
            let network_block_id: uuid::Uuid = serde_json::from_value(
                args.get("network_block_id").cloned().unwrap_or(Value::Null),
            )
            .map_err(bad_args)?;
            let result = client
                .initiate_unlock(capability, network_block_id)
                .await
                .map_err(transport_error)??;
            serde_json::to_value(result).map_err(serialization_error)
        }
        "confirmUnlock" => {
            let network_block_id: uuid::Uuid = serde_json::from_value(
                args.get("network_block_id").cloned().unwrap_or(Value::Null),
            )
            .map_err(bad_args)?;
            let payload: UnlockChallengeConfirmRequest =
                serde_json::from_value(args.get("payload").cloned().unwrap_or(Value::Null))
                    .map_err(bad_args)?;
            let result = client
                .confirm_unlock(capability, network_block_id, payload)
                .await
                .map_err(transport_error)??;
            // JSON response shape remains unchanged for the existing UI.
            // serde_json::Value must not be sent over remoc's binary codec.
            let result = match result {
                UnlockConfirmOutcome::TooEarly(body) => RpcResponse {
                    status: 425,
                    body: serde_json::to_value(body).map_err(serialization_error)?,
                },
                UnlockConfirmOutcome::Unlocked(body) => RpcResponse {
                    status: 200,
                    body: serde_json::to_value(body).map_err(serialization_error)?,
                },
            };
            serde_json::to_value(result).map_err(serialization_error)
        }
        "getUserRules" => {
            let network_block_id: uuid::Uuid = serde_json::from_value(
                args.get("network_block_id").cloned().unwrap_or(Value::Null),
            )
            .map_err(bad_args)?;
            let result = client
                .get_user_rules(capability, network_block_id)
                .await
                .map_err(transport_error)??;
            serde_json::to_value(result).map_err(serialization_error)
        }
        "addUserRules" => {
            let network_block_id: uuid::Uuid = serde_json::from_value(
                args.get("network_block_id").cloned().unwrap_or(Value::Null),
            )
            .map_err(bad_args)?;
            let payload: AddUserDefinedRulesRequest =
                serde_json::from_value(args.get("payload").cloned().unwrap_or(Value::Null))
                    .map_err(bad_args)?;
            let result = client
                .add_user_rules(capability, network_block_id, payload)
                .await
                .map_err(transport_error)??;
            serde_json::to_value(result).map_err(serialization_error)
        }
        "deleteUserRule" => {
            let user_rule_id: uuid::Uuid =
                serde_json::from_value(args.get("user_rule_id").cloned().unwrap_or(Value::Null))
                    .map_err(bad_args)?;
            let result = client
                .delete_user_rule(capability, user_rule_id)
                .await
                .map_err(transport_error)??;
            serde_json::to_value(result).map_err(serialization_error)
        }
        _ => Err(RpcError {
            status: 404,
            code: "unknown_operation".into(),
            error: format!("Unknown engine operation: {op}"),
        }),
    }
}

pub type SitePackStatusReceiver = remoc::rch::mpsc::Receiver<SitePackCreationStatus>;

pub async fn stream(
    op: &str,
    args: Value,
    capability: Option<String>,
) -> Result<SitePackStatusReceiver, RpcError> {
    let pool = shared_pool();
    let (generation, client) = pool.get_or_connect(super::transport::connect).await?;
    let outcome = stream_with_client(&client, op, &args, capability).await;
    if matches!(outcome, Err(ref error) if error.code == "transport_unavailable") {
        pool.invalidate(generation).await;
    }
    outcome
}

async fn stream_with_client(
    client: &EngineControlClient,
    op: &str,
    args: &Value,
    capability: Option<String>,
) -> Result<remoc::rch::mpsc::Receiver<SitePackCreationStatus>, RpcError> {
    match op {
        "createSitePack" => {
            let payload: CreateSitePackRequest =
                serde_json::from_value(args.get("payload").cloned().unwrap_or(Value::Null))
                    .map_err(bad_args)?;
            client
                .create_site_pack(capability, payload)
                .await
                .map_err(transport_error)?
        }
        "resyncSitePack" => {
            let site_pack_id: String =
                serde_json::from_value(args.get("site_pack_id").cloned().unwrap_or(Value::Null))
                    .map_err(bad_args)?;
            client
                .resync_site_pack(capability, site_pack_id)
                .await
                .map_err(transport_error)?
        }
        _ => Err(RpcError {
            status: 404,
            code: "unknown_operation".into(),
            error: format!("Unknown streaming operation: {op}"),
        }),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    #[test]
    fn tauri_bridge_covers_every_typed_remoc_operation() {
        let rpc = include_str!("rpc.rs");
        let bridge = include_str!("bridge.rs");
        let trait_body = rpc
            .split_once("pub trait EngineControl {")
            .expect("typed remoc trait exists")
            .1
            .split_once("\n}")
            .expect("typed remoc trait closes")
            .0;
        let mut expected = HashSet::new();
        for line in trait_body.lines() {
            let Some(method) = line.trim().strip_prefix("async fn ") else {
                continue;
            };
            let method = method.split('(').next().unwrap();
            let mut operation = String::new();
            let mut uppercase_next = false;
            for ch in method.chars() {
                if ch == '_' {
                    uppercase_next = true;
                } else if uppercase_next {
                    operation.push(ch.to_ascii_uppercase());
                    uppercase_next = false;
                } else {
                    operation.push(ch);
                }
            }
            expected.insert(operation);
        }

        let declared: HashSet<_> = bridge
            .lines()
            .filter_map(|line| {
                line.trim_start()
                    .strip_prefix('"')?
                    .split_once("\" =>")
                    .map(|(operation, _)| operation.to_string())
            })
            .collect();
        assert_eq!(expected.len(), 60, "remoc operation inventory changed");
        assert_eq!(
            expected, declared,
            "bridge operation inventory drifted from the typed remoc trait"
        );
        for &read_only_op in super::READ_ONLY_OPS {
            assert!(
                declared.contains(read_only_op),
                "READ_ONLY_OPS entry {read_only_op:?} is not a declared bridge operation"
            );
        }
    }

    #[tokio::test]
    async fn pooled_client_reuses_connection_and_reconnects_after_server_restart() {
        use super::super::AppState;
        use super::super::rpc::{EngineControlServerShared, EngineRpc};
        use crate::db::EngineDB;
        use crate::manager::{AccountManager, NetworkManager};
        use crate::service::content_updater::ContentUpdateService;
        use remoc::{ConnectExt, rtc::ServerShared};
        use std::collections::HashMap;
        use std::sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        };
        use tokio::sync::{Mutex, RwLock, watch};

        let temp_dir = tempfile::tempdir().unwrap();
        let db = Arc::new(EngineDB::from(&temp_dir.path().join("pool.sqlite")).unwrap());
        let account_manager = AccountManager::from(db.clone()).unwrap();
        let network_manager = NetworkManager::from(db.clone(), account_manager.clone()).unwrap();
        let (shutdown_tx, _shutdown_rx) = watch::channel(false);
        let state = AppState {
            network_manager: Arc::new(RwLock::new(network_manager)),
            account_manager,
            content_update_service: Arc::new(Mutex::new(ContentUpdateService::from(db))),
            update_check_interval: Arc::new(RwLock::new(std::time::Duration::from_secs(3600))),
            shutdown_tx,
            shutdown_committed: Arc::new(AtomicBool::new(false)),
            require_watchdog_maintenance: false,
            unlock_challenges: Arc::new(Mutex::new(HashMap::new())),
            capability_token: None,
            enforce_capability: false,
        };

        let connect_count = Arc::new(AtomicUsize::new(0));
        let server_handles: Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>> =
            Arc::new(Mutex::new(Vec::new()));
        let pool = super::ClientPool::new();

        let make_connector = || {
            let state = state.clone();
            let connect_count = connect_count.clone();
            let server_handles = server_handles.clone();
            move || {
                let state = state.clone();
                let connect_count = connect_count.clone();
                let server_handles = server_handles.clone();
                async move {
                    connect_count.fetch_add(1, Ordering::SeqCst);
                    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
                    let (server_rx, server_tx) = tokio::io::split(server_io);
                    let (server, client_proxy) =
                        EngineControlServerShared::<_, remoc::codec::Default>::new(Arc::new(
                            EngineRpc { state },
                        ));
                    let handle = tokio::spawn(async move {
                        if remoc::Connect::io(remoc::Cfg::default(), server_rx, server_tx)
                            .provide(client_proxy)
                            .await
                            .is_ok()
                        {
                            let _ = server.serve().await;
                        }
                    });
                    server_handles.lock().await.push(handle);

                    let (client_rx, client_tx) = tokio::io::split(client_io);
                    let client: super::EngineControlClient =
                        remoc::Connect::io(remoc::Cfg::default(), client_rx, client_tx)
                            .consume()
                            .await?;
                    Ok(client)
                }
            }
        };

        // 5 consecutive calls reuse the single persistent connection.
        for _ in 0..5 {
            let value = super::pooled_call(
                &pool,
                make_connector(),
                "ping",
                serde_json::Value::Null,
                None,
            )
            .await
            .unwrap();
            assert_eq!(value, serde_json::json!("pong"));
        }
        assert_eq!(
            connect_count.load(Ordering::SeqCst),
            1,
            "consecutive RPCs must reuse the pooled Remoc client"
        );

        // Simulate engine restart by aborting the first server task.
        for handle in server_handles.lock().await.drain(..) {
            handle.abort();
            let _ = handle.await;
        }
        tokio::task::yield_now().await;

        // Next read-only call transparently reconnects and succeeds.
        let value = super::pooled_call(
            &pool,
            make_connector(),
            "ping",
            serde_json::Value::Null,
            None,
        )
        .await
        .unwrap();
        assert_eq!(value, serde_json::json!("pong"));
        assert_eq!(
            connect_count.load(Ordering::SeqCst),
            2,
            "client pool must reconnect once after server restart"
        );

        for handle in server_handles.lock().await.drain(..) {
            handle.abort();
        }
    }
}
