use crate::core::common::injectable_scripts::ScriptId;
use crate::service::api::{AppState, error::ApiError, schemas::*};

pub(super) async fn get_resistance_mode_settings(state: AppState) -> ResistanceModeSettings {
    let manager = state.network_manager.read().await;
    manager.resistance_mode_settings_schema()
}

pub(super) async fn set_resistance_mode_enabled(
    state: AppState,
    payload: SetEnabledRequest,
) -> Result<(), ApiError> {
    let mut manager = state.policy_write().await?;
    manager.set_resistance_mode_enabled(payload.enabled)?;
    Ok(())
}

pub(super) async fn set_resistance_mode_lock(
    state: AppState,
    payload: SetNetworkLockRequest,
) -> Result<(), ApiError> {
    let mut manager = state.policy_write().await?;
    let lock = crate::core::Lock::from_user_raw(payload.lock_state, payload.lock_end)
        .map_err(|error| ApiError::BadRequest(error.to_string()))?;
    manager.set_resistance_mode_lock(lock)?;
    Ok(())
}

pub(super) async fn get_all_scripts(state: AppState) -> GetAllScriptsResponse {
    let manager = state.network_manager.read().await;

    let entries = manager
        .get_resistance_mode()
        .script_tree
        .get_all_script_entries();

    let scripts = entries.into_iter().map(ScriptInfo::from).collect();

    GetAllScriptsResponse { scripts }
}

pub(super) async fn get_script(state: AppState, script_id: String) -> Result<ScriptInfo, ApiError> {
    let manager = state.network_manager.read().await;
    let engine = manager.get_resistance_mode();

    let script_id = ScriptId::try_new(script_id)
        .map_err(|error| ApiError::BadRequest(format!("Invalid script ID: {error}")))?;

    if let Some(entry) = engine.script_tree.get_script_by_id(&script_id) {
        Ok(ScriptInfo {
            id: (*entry.id).to_string(),
            domain: entry.domain,
            name: entry.name,
            description: entry.description,
            is_enabled: entry.enabled,
            requires_pro: entry.requires_pro,
        })
    } else {
        Err(ApiError::NotFound(format!(
            "Script with ID {} not found",
            *script_id
        )))
    }
}

pub(super) async fn set_script_enabled(
    state: AppState,
    script_id: String,
    payload: SetEnabledRequest,
) -> Result<(), ApiError> {
    let mut manager = state.policy_write().await?;
    let script_id = ScriptId::try_new(script_id)
        .map_err(|error| ApiError::BadRequest(format!("Invalid script ID: {error}")))?;

    match manager.set_script_enabled(&script_id, payload.enabled) {
        Ok(true) => Ok(()),
        Ok(false) => Err(ApiError::NotFound(format!(
            "Script with ID {} not found",
            *script_id
        ))),
        Err(error) => Err(ApiError::from(error)),
    }
}

pub(super) async fn download_resistance_scripts(state: AppState) -> Result<(), ApiError> {
    // Download, verify, and extract OUTSIDE the manager write lock (SVC-02);
    // only the commit — local disk swap + reload + version persist — happens
    // under it.
    let (content_service, gate) = state.content_update_service.lock().await.detached();
    let _single_flight = gate.lock().await;
    let staged = content_service
        .stage_resistance_scripts()
        .await
        .map_err(ApiError::from)?;
    drop(content_service);

    let mut manager = state.policy_write().await?;
    manager
        .commit_resistance_scripts(staged)
        .map_err(ApiError::from)?;
    Ok(())
}
