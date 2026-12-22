use crate::core::SitePackId;
use crate::manager::network::backup::EngineBackup;

const MAX_BACKUP_BYTES: usize = 2 * 1024 * 1024;
use crate::service::{
    api::{AppState, error::ApiError},
    clients::AceServerClient,
};

/// A restored block can reference a remote pack whose data is not present.
/// Recover it promptly without holding the policy lock or blocking the API.
/// The release-only guard matches the normal background update loop.
#[cfg(not(debug_assertions))]
fn schedule_restored_site_pack_recovery(state: &AppState) {
    let content_service = state.content_update_service.clone();
    let network_manager = state.network_manager.clone();
    let account_manager = state.account_manager.clone();
    tokio::spawn(async move {
        if let Err(error) = crate::service::content_updater::run_update_pass(
            &content_service,
            &network_manager,
            &account_manager,
        )
        .await
        {
            tracing::warn!(%error, "Content recovery after backup import failed");
        }
    });
}

pub(super) async fn export_backup(
    state: AppState,
) -> Result<crate::manager::network::backup::EngineBackup, ApiError> {
    let manager = state.network_manager.read().await;
    let backup = manager.export_backup()?;
    Ok(backup)
}

/// Cloud backups are encrypted at rest by the authenticated server.
fn cloud_backup_url() -> String {
    format!("{}/api/v1/backups", AceServerClient::base_url())
}

fn cloud_http_client() -> Result<reqwest::Client, ApiError> {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(35))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| ApiError::Internal("Could not initialize cloud backup transport".into()))
}

fn cloud_http_status(status: reqwest::StatusCode) -> ApiError {
    match status.as_u16() {
        401 => ApiError::Unauthorized("Please reconnect your Ace Blocker account".into()),
        403 => ApiError::Forbidden("Cloud backup requires an active Pro subscription".into()),
        404 => ApiError::NotFound("No cloud backup found".into()),
        413 => ApiError::BadRequest("Cloud backup is too large".into()),
        _ => ApiError::Internal(format!(
            "Cloud backup service returned HTTP {}",
            status.as_u16()
        )),
    }
}

/// Download the backup over authenticated HTTPS, with a bounded body.
async fn download_cloud_backup(
    api_key: &crate::core::ApiKey,
) -> Result<Option<EngineBackup>, ApiError> {
    let mut response = cloud_http_client()?
        .get(cloud_backup_url())
        .header("x-api-key", api_key.as_ref())
        .send()
        .await
        .map_err(|_| ApiError::Internal("Could not connect to cloud backup service".into()))?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !response.status().is_success() {
        return Err(cloud_http_status(response.status()));
    }
    if response
        .content_length()
        .is_some_and(|size| size > 2 * 1024 * 1024)
    {
        return Err(ApiError::BadRequest("Cloud backup is too large".into()));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| ApiError::Internal("Could not download cloud backup".into()))?
    {
        if chunk.len() > MAX_BACKUP_BYTES.saturating_sub(bytes.len()) {
            return Err(ApiError::BadRequest("Cloud backup is too large".into()));
        }
        bytes.extend_from_slice(&chunk);
    }
    let backup = serde_json::from_slice(&bytes)
        .map_err(|_| ApiError::BadRequest("Invalid cloud backup".into()))?;
    Ok(Some(backup))
}

async fn upload_cloud_backup(
    api_key: &crate::core::ApiKey,
    backup: &EngineBackup,
) -> Result<(), ApiError> {
    let body = serde_json::to_vec(backup)
        .map_err(|_| ApiError::Internal("Could not serialize backup".into()))?;
    if body.len() > MAX_BACKUP_BYTES {
        return Err(ApiError::BadRequest("Cloud backup is too large".into()));
    }
    let response = cloud_http_client()?
        .post(cloud_backup_url())
        .header("x-api-key", api_key.as_ref())
        .header("content-type", "application/json")
        .body(body)
        .send()
        .await
        .map_err(|_| ApiError::Internal("Could not connect to cloud backup service".into()))?;
    if !response.status().is_success() {
        return Err(cloud_http_status(response.status()));
    }
    Ok(())
}

pub(super) async fn export_backup_to_cloud(state: AppState) -> Result<(), ApiError> {
    if !state.is_pro_account_entitled().await {
        return Err(ApiError::Forbidden("Cloud backup is a Pro feature".into()));
    }
    let api_key = state
        .account_manager
        .get_api_key()
        .await
        .map_err(|error| ApiError::Internal(error.to_string()))?
        .ok_or_else(|| ApiError::Unauthorized("Not logged in".into()))?;
    let backup = {
        let manager = state.network_manager.read().await;
        manager.export_backup()?
    };
    upload_cloud_backup(&api_key, &backup).await
}

pub(super) async fn import_backup_from_cloud(state: AppState) -> Result<(), ApiError> {
    if !state.is_pro_account_entitled().await {
        return Err(ApiError::Forbidden("Cloud restore is a Pro feature".into()));
    }
    let api_key = state
        .account_manager
        .get_api_key()
        .await
        .map_err(|error| ApiError::Internal(error.to_string()))?
        .ok_or_else(|| ApiError::Unauthorized("Not logged in".into()))?;
    let backup = download_cloud_backup(&api_key)
        .await?
        .ok_or_else(|| ApiError::NotFound("No cloud backup found".into()))?;

    let mut manager = state.policy_write().await?;
    manager.import_backup(backup).await?;
    drop(manager);

    #[cfg(not(debug_assertions))]
    schedule_restored_site_pack_recovery(&state);
    Ok(())
}

pub(super) async fn import_backup(
    state: AppState,
    payload: crate::manager::network::backup::EngineBackup,
) -> Result<(), ApiError> {
    // Local backups are untrusted: `remote_id` and `requires_pro` come from
    // user-controlled JSON, so neither field proves an official Free catalog
    // entry. Only the *already loaded, canonical* Free remote packs are safe
    // to restore without Pro. Unknown IDs and premium references are gated,
    // including references embedded in the restored network blocks.
    let needs_pro = {
        let manager = state.network_manager.read().await;
        let is_known_free_pack = |raw_id: &str| -> bool {
            SitePackId::try_new(raw_id.to_owned())
                .ok()
                .and_then(|id| manager.get_site_pack(&id).ok())
                .is_some_and(|pack| pack.is_remote() && !pack.requires_pro())
        };
        payload
            .custom_site_packs
            .iter()
            .any(|pack| !is_known_free_pack(&pack.id))
            || payload
                .network_blocks
                .iter()
                .flat_map(|block| &block.connected_site_packs)
                .any(|pack_id| !is_known_free_pack(pack_id))
    };
    if needs_pro && !state.is_pro_account_entitled().await {
        return Err(ApiError::Forbidden(
            "Pro required to restore or connect custom or premium site lists".into(),
        ));
    }
    let mut manager = state.policy_write().await?;
    manager.import_backup(payload).await?;
    drop(manager);

    #[cfg(not(debug_assertions))]
    schedule_restored_site_pack_recovery(&state);
    Ok(())
}
