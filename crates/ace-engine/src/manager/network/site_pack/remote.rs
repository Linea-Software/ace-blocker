//! Remote site-pack lifecycle, version reconciliation, and content-updater commits.

use std::{fs, path::PathBuf, sync::{Arc, RwLock}};

use chrono::Local;
use tracing::{error, info, warn};
use uuid::Uuid;

use super::super::{NetworkManager, error::NetworkManagerOpErr};
use crate::core::{
    RemoteSitePackId, SitePack, SitePackId, SitePackVersion,
    importer::{SitePackSource, SitePackSourceId},
    network_block::site_pack::site_pack_db::SitePackDB,
};
use crate::settings::Settings;

/// After a successful **manual** remote resync, reconciles the persisted
/// `version` with the server's current release version for `remote_id`.
///
/// Manual resyncs restore the latest backup without learning its version from
/// the backup endpoint, so without this step the content updater would see an
/// "older" local version and re-download the identical archive on its next
/// background pass (duplicate download). Best effort: when the releases list
/// cannot be fetched the previous version is kept — the next background pass
/// reconciles it anyway.
pub(super) async fn sync_remote_pack_version(
    db: &crate::db::EngineDB,
    client: &crate::ace_server_api::HttpClient,
    remote_id: &RemoteSitePackId,
    site_pack_arc: &Arc<RwLock<SitePack>>,
) -> Result<(), String> {
    let releases = client
        .get_latest_releases_version_data()
        .await
        .map_err(|error| error.to_string())?;

    let Some(remote_entry) = releases
        .site_packs
        .iter()
        .find(|entry| entry.id == remote_id.as_ref())
    else {
        return Ok(());
    };

    let local_row = db
        .get_site_pack_by_remote_id(remote_id)
        .map_err(|error| error.to_string())?;
    let current_version = local_row
        .version
        .map(SitePackVersion::try_new)
        .transpose()
        .map_err(|error| format!("invalid local site-pack version: {error}"))?;
    let remote_version = SitePackVersion::try_new(remote_entry.version.clone())
        .map_err(|error| format!("invalid remote site-pack version: {error}"))?;

    if current_version
        .as_ref()
        .is_some_and(|current| !remote_version.is_newer_than(current))
    {
        return Ok(());
    }

    db.update_site_pack_version(&local_row.id, &remote_version)
        .map_err(|error| error.to_string())?;

    if let Ok(mut site_pack) = site_pack_arc.write() {
        site_pack.set_version(remote_version.clone());
    }

    info!(
        "Manual resync of site list {} bumped version {} -> {}",
        remote_id,
        current_version
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_else(|| "<none>".to_string()),
        remote_version
    );

    Ok(())
}

/// Delete downloaded temporary archive files on success, failure, or cancellation.
pub(super) struct TempFileCleanup(pub(super) PathBuf);

impl Drop for TempFileCleanup {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_file(&self.0)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            warn!(
                "failed to remove temporary site pack archive {}: {error}",
                self.0.display()
            );
        }
    }
}

impl NetworkManager {
    /// Adds a new remote site list with version tracking.
    /// Remote site lists are managed by the Ace server and can be updated automatically.
    pub async fn add_remote_site_pack(
        &mut self,
        remote_id: &RemoteSitePackId,
        name: &str,
        description: Option<String>,
        requires_pro: bool,
        version: &SitePackVersion,
        sources: Vec<SitePackSource>,
    ) -> Result<Arc<RwLock<SitePack>>, NetworkManagerOpErr> {
        if !self.is_pro_user().await {
            return Err(NetworkManagerOpErr::ProPlanRequired);
        }

        // Check if a site list with this remote_id already exists
        if let Ok(existing_model) = self.db.get_site_pack_by_remote_id(remote_id) {
            return Err(NetworkManagerOpErr::InternalError {
                message: format!(
                    "Remote site list {} already exists with id {}",
                    remote_id, existing_model.id
                ),
            });
        }

        let site_pack_id = SitePackId::try_new(Uuid::now_v7().to_string())
            .expect("generated UUID must be a safe site pack ID");
        let db_path = Settings::get_site_pack_path(&site_pack_id);

        // Derive the canonical icon slug once so the in-memory pack and the
        // DB row agree immediately (the API serves pack icons from memory).
        let icon = crate::db::site_pack_repo::derive_icon_from_name(name);

        // Persist to database BEFORE publishing into memory so a DB failure
        // never leaves ghost state in `self.site_packs`.
        let persisted_sources: Vec<SitePackSource> = sources
            .iter()
            .map(|source| SitePackSource {
                id: SitePackSourceId::from(Uuid::now_v7()),
                site_pack_id: site_pack_id.clone(),
                source: source.source.clone(),
                source_type: source.source_type,
                format: source.format,
            })
            .collect();

        self.db
            .add_remote_site_pack(
                &site_pack_id,
                remote_id,
                name,
                description.clone(),
                requires_pro,
                version,
            )
            .map_err(|error| {
                error!("Failed to add remote site list: {}", error);
                NetworkManagerOpErr::InternalError {
                    message: "Failed to add remote site list".to_string(),
                }
            })?;

        for source in &persisted_sources {
            self.db
                .add_site_pack_source(
                    &source.id,
                    &site_pack_id,
                    &source.source,
                    &source.source_type.to_string(),
                    &source.format.to_string(),
                )
                .map_err(|error| {
                    error!("Failed to add site list source: {}", error);
                    let _ = self.db.delete_site_pack(&site_pack_id);
                    NetworkManagerOpErr::InternalError {
                        message: "Failed to add site list source".to_string(),
                    }
                })?;
        }

        let site_pack = match SitePack::from(
            site_pack_id.clone(),
            Some(remote_id.clone()),
            name.to_string(),
            description,
            requires_pro,
            Some(version.clone()),
            icon,
            &db_path,
            persisted_sources,
            None,
        ) {
            Ok(pack) => pack,
            Err(error) => {
                let _ = self.db.delete_site_pack(&site_pack_id);
                return Err(error.into());
            }
        };
        let site_pack_arc = Arc::new(RwLock::new(site_pack));
        self.site_packs.insert(site_pack_id, site_pack_arc.clone());

        Ok(site_pack_arc)
    }

    /// Commits a staged remote site-pack update **in place** (same site pack
    /// UUID), under the manager write lock.
    ///
    /// The caller ([`ContentUpdateService::stage_pending_updates`]) has
    /// already downloaded, extracted, and validated the new database into
    /// `staged.staging_dir` outside the lock. This method only:
    ///
    /// 1. re-checks that the update is still needed (concurrent callers have
    ///    defined behavior: the second one sees the version already applied
    ///    and skips);
    /// 2. validates the staged database once more;
    /// 3. swaps the pack directory atomically (live → old, staged → live,
    ///    with rollback on failure), so the previous valid pack survives any
    ///    failure;
    /// 4. persists the new version on the **same** DB row and updates
    ///    memory.
    ///
    /// Keeping the pack UUID means `network_block_to_site_pack` join rows and
    /// every `NetworkBlock` reference stay valid — no re-pointing, no orphaned
    /// rows, and no Safe-Mode-on-restart (MGR-01).
    pub fn commit_site_pack_update(
        &mut self,
        staged: crate::service::content_updater::StagedSitePack,
    ) -> Result<(), NetworkManagerOpErr> {
        // 1. Re-check under the lock.
        let existing_model = match self.db.get_site_pack_by_remote_id(&staged.remote_id) {
            Ok(model) => model,
            Err(_) => {
                // The pack no longer exists locally; nothing to update.
                return Ok(());
            }
        };
        let current_version = existing_model
            .version
            .map(SitePackVersion::try_new)
            .transpose()
            .map_err(|error| NetworkManagerOpErr::InternalError {
                message: format!("invalid persisted site-pack version: {error}"),
            })?;
        let site_pack_id = SitePackId::try_new(existing_model.id.clone()).map_err(|error| {
            NetworkManagerOpErr::InternalError {
                message: format!("Invalid persisted site-pack ID: {error}"),
            }
        })?;
        let site_pack_arc = match self.site_packs.get(&site_pack_id) {
            Some(arc) => arc.clone(),
            None => {
                warn!(
                    "Site list {} not loaded in memory; skipping update",
                    site_pack_id
                );
                return Ok(());
            }
        };

        // A persisted version can match the latest release even if the pack
        // was never downloaded (e.g. following backup restore). Only a pack
        // with actual local data can skip a same-version update.
        let has_local_data = {
            let pack = site_pack_arc
                .read()
                .map_err(|_| NetworkManagerOpErr::RwLockPoison)?;
            pack.is_synced() && pack.get_db_path().join("pack.db").is_file()
        };
        if has_local_data
            && current_version
                .as_ref()
                .is_some_and(|current| !staged.new_version.is_newer_than(current))
        {
            tracing::info!(
                "Site list {} is up to date (current: {:?}, latest: {})",
                staged.remote_id,
                current_version,
                staged.new_version
            );
            return Ok(());
        }

        // 2. Validate the staged database once more in O(1) via pack_meta.
        {
            let staged_db_path = staged.staging_dir.join("pack.db");
            let staged_db = SitePackDB::from(&staged_db_path).map_err(|error| {
                NetworkManagerOpErr::InternalError {
                    message: format!("staged site list database failed to open: {}", error),
                }
            })?;
            let count = staged_db
                .get_entry_count()
                .map(i64::from)
                .or_else(|_| staged_db.count_entries())
                .map_err(|error| NetworkManagerOpErr::InternalError {
                    message: format!("staged site list database is unreadable: {}", error),
                })?;
            if count <= 0 {
                return Err(NetworkManagerOpErr::InternalError {
                    message: "staged site list database is empty".to_string(),
                });
            }
        }

        // 3. Atomic directory swap with rollback via the canonical SitePack helper.
        {
            let mut site_pack = site_pack_arc
                .write()
                .map_err(|_| NetworkManagerOpErr::RwLockPoison)?;
            site_pack
                .install_staged_db(&staged.staging_dir)
                .map_err(|error| NetworkManagerOpErr::InternalError {
                    message: format!("failed to activate the updated site list: {error}"),
                })?;
        }
        self.invalidate_pack_decisions(&site_pack_id);

        // 4. Persist version + timestamp on the SAME row, then update memory.
        let now = Local::now();
        self.db
            .update_site_pack_version(&site_pack_id, &staged.new_version)
            .map_err(|error| NetworkManagerOpErr::DatabaseError {
                message: format!(
                    "failed to persist site list {} version {}: {}",
                    site_pack_id, staged.new_version, error
                ),
            })?;
        self.db
            .update_site_pack_last_updated(&site_pack_id, &now)
            .map_err(|error| NetworkManagerOpErr::DatabaseError {
                message: format!(
                    "failed to persist site list {} update time: {}",
                    site_pack_id, error
                ),
            })?;

        let mut site_pack = site_pack_arc.write().unwrap();
        site_pack.set_version(staged.new_version.clone());
        site_pack.set_last_updated_at(now);
        drop(site_pack);

        tracing::info!(
            "Successfully updated site list {} to version {} (in place)",
            staged.remote_id,
            staged.new_version
        );

        Ok(())
    }

    /// Commits a fully-staged content update under the manager write lock.
    ///
    /// All network I/O (metadata fetches, downloads, hash verification,
    /// extraction) happened in
    /// [`ContentUpdateService::stage_pending_updates`] **outside** this lock
    /// (SVC-02): a hung server can never stall the proxy or the API. This
    /// method only validates, swaps directories atomically, and transitions
    /// DB/memory state.
    ///
    /// Returns an error when anything failed — including per-item staging
    /// failures carried in `staged.staging_errors` — so callers (error.g. the
    /// `POST /system/update/content` route) can surface a partial failure
    /// instead of claiming success (API-02). Every item is still attempted.
    pub async fn apply_staged_content_updates(
        &mut self,
        staged: crate::service::content_updater::StagedContentUpdate,
    ) -> Result<(), crate::service::content_updater::SitePackUpdateError> {
        use crate::service::content_updater::SitePackUpdateError;

        let mut first_error: Option<String> = None;

        // ── Resistance scripts (Pro only; already gated at staging) ──
        if let Some(bundle) = staged.resistance_scripts
            && let Err(error) = self.commit_resistance_scripts(bundle)
        {
            warn!("Failed to commit resistance scripts: {}", error);
            if first_error.is_none() {
                first_error = Some(format!("resistance scripts: {error}"));
            }
        }

        // ── Site packs (in-place atomic swap per pack) ────────────────
        for site_pack in staged.site_packs {
            if let Err(error) = self.commit_site_pack_update(site_pack) {
                warn!("Failed to commit site list update: {}", error);
                if first_error.is_none() {
                    first_error = Some(format!("site list update: {error}"));
                }
            }
        }

        // ── Staging-phase failures are reported to the caller too ─────
        if let Some(error) = staged.staging_errors.first()
            && first_error.is_none()
        {
            first_error = Some(error.clone());
        }

        match first_error {
            Some(error) => Err(SitePackUpdateError::UpdateError(format!(
                "content update completed with errors: {error}"
            ))),
            None => {
                info!("All staged content updates committed successfully.");
                Ok(())
            }
        }
    }

    /// Adds a remote site list without sources (called from Updater on first startup).
    /// The actual site list data will be downloaded later through the API.
    pub async fn add_remote_site_pack_from_updater(
        &mut self,
        remote_id: &RemoteSitePackId,
        name: &str,
        description: Option<String>,
        requires_pro: bool,
        version: &SitePackVersion,
    ) -> Result<(), NetworkManagerOpErr> {
        // Check if already exists
        if self.db.get_site_pack_by_remote_id(remote_id).is_ok() {
            return Ok(());
        }

        let site_pack_id = SitePackId::try_new(Uuid::now_v7().to_string())
            .expect("generated UUID must be a safe site pack ID");
        let db_path = Settings::get_site_pack_path(&site_pack_id);

        // Derive the canonical icon slug once so the in-memory pack and the
        // DB row agree immediately (the API serves pack icons from memory).
        let icon = crate::db::site_pack_repo::derive_icon_from_name(name);

        // Persist to database BEFORE publishing into memory.
        self.db
            .add_remote_site_pack(
                &site_pack_id,
                remote_id,
                name,
                description.clone(),
                requires_pro,
                version,
            )
            .map_err(|error| {
                error!("Failed to add remote site list: {}", error);
                NetworkManagerOpErr::InternalError {
                    message: "Failed to add remote site list".to_string(),
                }
            })?;

        let site_pack = match SitePack::from(
            site_pack_id.clone(),
            Some(remote_id.clone()),
            name.to_string(),
            description,
            requires_pro,
            Some(version.clone()),
            icon,
            &db_path,
            Vec::new(), // No sources yet
            None,
        ) {
            Ok(pack) => pack,
            Err(error) => {
                let _ = self.db.delete_site_pack(&site_pack_id);
                return Err(error.into());
            }
        };

        self.site_packs
            .insert(site_pack_id, Arc::new(RwLock::new(site_pack)));

        info!("Registered remote site list: {} ({})", name, remote_id);
        Ok(())
    }

    /// Marks a remote site list as ignored, so it won't be re-registered on next fetch.
    ///
    /// This is the "delete" operation for remote packs (rows are kept so the
    /// pack can be re-enabled later). It is refused while the pack is locked —
    /// hiding an ignored pack makes the engine drop it from memory, which would
    /// silently strip a locked referencing block of its rules.
    pub fn mark_remote_site_pack_as_ignored(
        &mut self,
        site_pack_id: &SitePackId,
    ) -> Result<(), NetworkManagerOpErr> {
        if self.is_site_pack_locked(site_pack_id) {
            return Err(NetworkManagerOpErr::SitePackIsLocked {
                id: site_pack_id.clone(),
            });
        }
        if self.is_site_pack_syncing(site_pack_id) {
            return Err(NetworkManagerOpErr::SitePackBusy {
                id: site_pack_id.clone(),
            });
        }

        // Set is_ignored in DB
        self.db
            .set_site_pack_ignored(site_pack_id, true)
            .map_err(|error| NetworkManagerOpErr::DatabaseError {
                message: format!("Failed to mark site list as ignored: {}", error),
            })?;

        // Remove from memory
        self.site_packs.remove(site_pack_id);

        info!("Marked remote site list {} as ignored", site_pack_id);
        Ok(())
    }

    /// Re-enables all ignored remote site lists locally (DB + memory) without
    /// performing any network I/O under the manager write lock.
    pub fn re_enable_ignored_remote_site_packs_local(
        &mut self,
        allow_pro: bool,
    ) -> Result<(), NetworkManagerOpErr> {
        info!("Re-enabling all ignored remote site lists locally...");

        let ignored_lists = self.db.get_ignored_remote_site_packs().map_err(|error| {
            NetworkManagerOpErr::DatabaseError {
                message: format!("Failed to get ignored site lists: {}", error),
            }
        })?;

        for model in &ignored_lists {
            if model.requires_pro && !allow_pro {
                continue;
            }
            let site_pack_id = SitePackId::try_new(model.id.clone()).map_err(|error| {
                NetworkManagerOpErr::InternalError {
                    message: format!("Invalid persisted site-pack ID: {error}"),
                }
            })?;

            self.db
                .set_site_pack_ignored(&site_pack_id, false)
                .map_err(|error| NetworkManagerOpErr::DatabaseError {
                    message: format!("Failed to re-enable site list: {}", error),
                })?;

            if !self.site_packs.contains_key(&site_pack_id) {
                let source_models =
                    self.db
                        .get_site_pack_sources(&site_pack_id)
                        .map_err(|error| NetworkManagerOpErr::DatabaseError {
                            message: format!("Failed to load site-list sources: {error}"),
                        })?;

                let sources: Vec<crate::core::importer::SitePackSource> = source_models
                    .into_iter()
                    .map(|source_model| {
                        let format = crate::core::importer::SitePackFormat::try_from(
                            source_model.format.as_str(),
                        )
                        .map_err(|error| {
                            NetworkManagerOpErr::InternalError {
                                message: format!("Invalid persisted site-pack format: {error}"),
                            }
                        })?;
                        let source_type = crate::core::importer::SitePackSourceType::try_from(
                            source_model.source_type.as_str(),
                        )
                        .map_err(|error| {
                            NetworkManagerOpErr::InternalError {
                                message: format!(
                                    "Invalid persisted site-pack source type: {error}"
                                ),
                            }
                        })?;
                        let source_id =
                            uuid::Uuid::parse_str(&source_model.id).map_err(|error| {
                                NetworkManagerOpErr::InternalError {
                                    message: format!(
                                        "Invalid source UUID '{}' in database: {error}",
                                        source_model.id
                                    ),
                                }
                            })?;
                        Ok(crate::core::importer::SitePackSource {
                            id: crate::core::importer::SitePackSourceId::from(source_id),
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
                    .clone()
                    .map(RemoteSitePackId::try_new)
                    .transpose()
                    .map_err(|error| NetworkManagerOpErr::InternalError {
                        message: format!("Invalid remote site-pack ID in database: {error}"),
                    })?;
                let version = model
                    .version
                    .clone()
                    .map(SitePackVersion::try_new)
                    .transpose()
                    .map_err(|error| NetworkManagerOpErr::InternalError {
                        message: format!("Invalid site-pack version in database: {error}"),
                    })?;

                let last_updated_at = model.last_updated_at.as_ref().and_then(|s| {
                    chrono::DateTime::parse_from_rfc3339(s)
                        .ok()
                        .map(|dt| dt.with_timezone(&chrono::Local))
                });

                let site_pack = crate::core::SitePack::from(
                    site_pack_id.clone(),
                    remote_id,
                    model.name.clone(),
                    model.description.clone(),
                    model.requires_pro,
                    version,
                    model.icon.clone(),
                    &crate::settings::Settings::get_site_pack_path(&site_pack_id),
                    sources,
                    last_updated_at,
                )?;

                self.site_packs
                    .insert(site_pack_id.clone(), Arc::new(RwLock::new(site_pack)));

                info!(
                    "Loaded re-enabled site list into memory: {} ({})",
                    model.name, site_pack_id
                );
            } else {
                info!("Re-enabled site list: {} ({})", model.name, site_pack_id);
            }
        }

        Ok(())
    }
}

