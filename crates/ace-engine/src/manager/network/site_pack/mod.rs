mod remote;

use async_stream::stream;
use std::{
    collections::HashSet,
    env::temp_dir,
    fs,
    path::PathBuf,
    sync::{Arc, Mutex, RwLock, RwLockReadGuard},
};

use super::{NetworkManager, error::NetworkManagerOpErr};
use remote::{TempFileCleanup, sync_remote_pack_version};
use crate::core::{
    SitePack, SitePackId, SitePackImportError,
    common::percentage::Percentage,
    importer::{
        SitePackFormat, SitePackImportStream, SitePackSource, SitePackSourceId, SitePackSourceType,
    },
    network_block::site_pack::{
        SitePackCreationStatus, importer::stream::SitePackImportPhase, site_pack_db::SitePackDB,
    },
    utils::file_download,
};
use crate::{service::clients::AceServerClient, settings::Settings};
use chrono::Local;

use tracing::{error, warn};
use uuid::Uuid;

/// RAII token that marks a site pack as "sync in progress" in the manager's
/// shared set. Dropping the token (normal stream end, stream failure, or the
/// remoc import stream being dropped on client disconnect) releases the slot, so
/// a cancelled or replayed sync can never leave the pack permanently busy.
struct SitePackSyncGuard {
    in_flight: Arc<Mutex<HashSet<SitePackId>>>,
    site_pack_id: SitePackId,
}

impl Drop for SitePackSyncGuard {
    fn drop(&mut self) {
        if let Ok(mut set) = self.in_flight.lock() {
            set.remove(&self.site_pack_id);
        }
    }
}

/// Delete unfinished staging output on import failure, cancellation or disconnect.
struct StagedPackCleanup(PathBuf);

impl Drop for StagedPackCleanup {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.0)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            warn!(
                "failed to clean staged site pack {}: {error}",
                self.0.display()
            );
        }
    }
}

/// The sole local-import coordinator. Keep the live pack in service while its
/// replacement is parsed, then emit COMPLETED only after the database swap.
fn run_local_import(
    site_pack: Arc<RwLock<SitePack>>,
    sources: Vec<SitePackSource>,
    site_pack_id: SitePackId,
    main_db: Arc<crate::db::EngineDB>,
    sync_guard: SitePackSyncGuard,
    policy_snapshot: Arc<crate::manager::PolicySnapshotCell>,
) -> SitePackImportStream<'static> {
    Box::pin(stream! {
        let _sync_guard = sync_guard;
        let live_dir = site_pack.read().unwrap().get_db_path().clone();
        let stage_dir = live_dir.with_file_name(format!(
            ".{}.staging-{}", site_pack_id, Uuid::new_v4()
        ));
        let _stage_cleanup = StagedPackCleanup(stage_dir.clone());

        let staged_db_path = stage_dir.join("pack.db");
        let staged_db = match tokio::task::spawn_blocking(move || {
            SitePackDB::from_staging(&staged_db_path)
        })
        .await
        {
            Ok(Ok(db)) => db,
            Ok(Err(error)) => {
                yield SitePackCreationStatus::Failed {
                    error: error.to_string(),
                    phase: Some(SitePackImportPhase::Initializing),
                };
                return;
            }
            Err(error) => {
                yield SitePackCreationStatus::Failed {
                    error: format!("failed to initialize staging database: {error}"),
                    phase: Some(SitePackImportPhase::Initializing),
                };
                return;
            }
        };

        let mut completed = false;
        for await status in crate::core::network_block::site_pack::Importer::import_sources(
            &staged_db,
            sources,
            stage_dir.clone(),
            site_pack_id.clone(),
        ) {
            match status {
                SitePackCreationStatus::Completed { .. } => completed = true,
                SitePackCreationStatus::Failed { .. } => {
                    yield status;
                    return;
                }
                other => yield other,
            }
        }

        if !completed {
            yield SitePackCreationStatus::Failed {
                error: "Import ended without a terminal event".to_string(),
                phase: Some(SitePackImportPhase::Finalizing),
            };
            return;
        }

        // The importer writes pack_meta last. Validate it and close every
        // staging connection off the async executor before renaming the file.
        let stage_db_for_finish = stage_dir.join("pack.db");
        let validation = tokio::task::spawn_blocking(move || {
            let result = staged_db
                .get_entry_count()
                .and_then(|_| staged_db.finish_staging(&stage_db_for_finish));
            drop(staged_db);
            result
        })
        .await;
        match validation {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                yield SitePackCreationStatus::Failed {
                    error: error.to_string(),
                    phase: Some(SitePackImportPhase::Finalizing),
                };
                return;
            }
            Err(error) => {
                yield SitePackCreationStatus::Failed {
                    error: format!("failed to finalize staging database: {error}"),
                    phase: Some(SitePackImportPhase::Finalizing),
                };
                return;
            }
        }

        let activation = {
            let site_pack = site_pack.clone();
            let stage_dir = stage_dir.clone();
            let main_db = main_db.clone();
            let site_pack_id = site_pack_id.clone();
            tokio::task::spawn_blocking(move || match site_pack.write() {
                Ok(mut pack) => pack.install_staged_db(&stage_dir).map(|()| {
                    let now = Local::now();
                    pack.set_last_updated_at(now);
                    if let Err(error) = main_db.update_site_pack_last_updated(&site_pack_id, &now) {
                        warn!("failed to persist site pack update timestamp: {error}");
                    }
                }),
                Err(_) => Err(SitePackImportError::DatabaseFailure {
                    message: "failed to lock the site pack during activation".to_string(),
                }),
            })
            .await
            .unwrap_or_else(|error| {
                Err(SitePackImportError::DatabaseFailure {
                    message: format!("site pack activation task failed: {error}"),
                })
            })
        };

        match activation {
            Ok(()) => {
                policy_snapshot
                    .load()
                    .invalidate_caches_for_site_pack(&site_pack_id);
                yield SitePackCreationStatus::Completed {
                    site_pack_id,
                    progress: Percentage::new(100.0),
                    phase: SitePackImportPhase::Completed,
                };
            }
            Err(error) => yield SitePackCreationStatus::Failed {
                error: format!("Could not activate imported site list: {error}"),
                phase: Some(SitePackImportPhase::Finalizing),
            },
        }
    })
}

impl NetworkManager {
    fn invalidate_pack_decisions(&self, id: &SitePackId) {
        self.policy_snapshot
            .load()
            .invalidate_caches_for_site_pack(id);
        for block in self
            .network_blocks
            .values()
            .filter(|block| block.has_site_pack(id))
        {
            block.invalidate_results_cache();
        }
    }

    /// Marks a site pack as syncing. Returns the RAII guard that releases the
    /// slot on drop, or [`NetworkManagerOpErr::SitePackBusy`] when a sync for
    /// the same pack is already in flight (concurrent requests, stream reconnects,
    /// or replayed retries must never start a duplicate import/resync).
    fn begin_site_pack_sync(
        &self,
        site_pack_id: &SitePackId,
    ) -> Result<SitePackSyncGuard, NetworkManagerOpErr> {
        let mut set = self
            .in_flight_site_pack_syncs
            .lock()
            .map_err(|_| NetworkManagerOpErr::RwLockPoison)?;
        if !set.insert(site_pack_id.clone()) {
            return Err(NetworkManagerOpErr::SitePackBusy {
                id: site_pack_id.clone(),
            });
        }
        Ok(SitePackSyncGuard {
            in_flight: self.in_flight_site_pack_syncs.clone(),
            site_pack_id: site_pack_id.clone(),
        })
    }

    pub fn is_site_pack_syncing(&self, site_pack_id: &SitePackId) -> bool {
        self.in_flight_site_pack_syncs
            .lock()
            .map(|set| set.contains(site_pack_id))
            .unwrap_or(false)
    }

    pub fn is_site_pack_being_used(&self, site_pack_id: &SitePackId) -> bool {
        self.network_blocks
            .iter()
            .any(|(_, block)| block.has_site_pack(site_pack_id))
    }

    /// Lock-state rule for site packs (canonical invariant — see
    /// `docs/site-pack-lock-invariant.md`):
    ///
    /// A site pack is **locked** at a moment in time iff
    /// 1. it exists locally,
    /// 2. it is *synchronized* (its data is loaded — an unsynced metadata row
    ///    enforces nothing, so locking it would make no sense), and
    /// 3. at least one *currently locked* network block references it.
    ///
    /// Everything else (missing, unsynced, or only referenced by unlocked
    /// blocks) is treated as unlocked. This is the single source of truth for
    /// deletion/resync/source-deletion guards; callers must not inline their
    /// own copy of the predicate.
    pub fn is_site_pack_locked(&self, site_pack_id: &SitePackId) -> bool {
        let Ok(site_pack) = self.get_site_pack(site_pack_id) else {
            return false;
        };

        // An unsynced pack has no data to protect; it must stay deletable and
        // resyncable so a locked block can still acquire its data.
        if !site_pack.is_synced() {
            return false;
        }

        let now = crate::trusted_time::locking_now();

        self.network_blocks
            .iter()
            .any(|(_, block)| block.has_site_pack(site_pack_id) && block.is_locked(&now))
    }

    pub fn get_site_pack_path(site_pack_id: &SitePackId) -> PathBuf {
        let db_path = Settings::get_site_packs_temp_dir();
        db_path.join((*site_pack_id).to_string())
    }

    pub fn get_site_pack(
        &self,
        site_pack_id: &SitePackId,
    ) -> Result<RwLockReadGuard<'_, SitePack>, NetworkManagerOpErr> {
        let result = self.site_packs.get(site_pack_id);

        if let Some(site_pack) = result {
            if site_pack.is_poisoned() {
                return Err(NetworkManagerOpErr::RwLockPoison);
            }

            return Ok(site_pack.read().unwrap());
        }

        Err(NetworkManagerOpErr::SitePackNotFound {
            id: site_pack_id.clone(),
        })
    }

    pub fn get_all_site_packs(
        &self,
    ) -> Result<Vec<RwLockReadGuard<'_, SitePack>>, NetworkManagerOpErr> {
        self.site_packs
            .values()
            .map(|arc| {
                if arc.is_poisoned() {
                    return Err(NetworkManagerOpErr::RwLockPoison);
                }
                Ok(arc.read().unwrap())
            })
            .collect()
    }

    pub async fn add_local_site_pack(
        &mut self,
        pack_name: &str,
        description: Option<String>,
        icon: Option<String>,
    ) -> Result<Arc<RwLock<SitePack>>, NetworkManagerOpErr> {
        if !self.is_pro_user().await {
            return Err(NetworkManagerOpErr::ProPlanRequired);
        }

        let site_pack_id = SitePackId::try_new(Uuid::now_v7().to_string())
            .expect("generated UUID must be a safe site pack ID");

        let db_path = Settings::get_site_pack_path(&site_pack_id);

        self.db
            .add_site_pack(
                &site_pack_id,
                pack_name,
                description.clone(),
                true, // Default requires_pro to true
                icon.clone(),
            )
            .map_err(|error| {
                error!("Failed to add site list: {}", error);
                NetworkManagerOpErr::InternalError {
                    message: "Failed to add site list".to_string(),
                }
            })?;

        let site_pack = SitePack::from(
            site_pack_id.clone(),
            None,
            pack_name.to_string(),
            description,
            true,
            None,
            icon,
            &db_path,
            Vec::new(),
            None,
        )?;
        let site_pack_arc = Arc::new(RwLock::new(site_pack));
        self.site_packs.insert(site_pack_id, site_pack_arc.clone());
        Ok(site_pack_arc)
    }

    pub async fn import_site_pack(
        &mut self,
        pack_name: &str,
        description: Option<String>,
        icon: Option<String>,
        sources: Vec<SitePackSource>,
    ) -> Result<SitePackImportStream<'static>, NetworkManagerOpErr> {
        if !self.is_pro_user().await {
            return Err(NetworkManagerOpErr::ProPlanRequired);
        }

        self.import_site_pack_for_verified_pro(pack_name, description, icon, sources)
    }

    /// Entry point for RPC after checking Pro status without holding the
    /// network-policy lock during a possible remote entitlement verification.
    /// Callers must verify the effective Pro policy before taking the write lock.
    pub(crate) fn import_site_pack_for_verified_pro(
        &mut self,
        pack_name: &str,
        description: Option<String>,
        icon: Option<String>,
        sources: Vec<SitePackSource>,
    ) -> Result<SitePackImportStream<'static>, NetworkManagerOpErr> {
        let site_pack_id = SitePackId::try_new(Uuid::now_v7().to_string())
            .expect("generated UUID must be a safe site pack ID");
        // Persist generated source IDs (as in add_site_pack_source), but retain
        // the incoming source values for the import progress stream.
        let stored_sources: Vec<SitePackSource> = sources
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
            .add_local_site_pack_with_sources(
                &site_pack_id,
                pack_name,
                description.clone(),
                icon.clone(),
                &stored_sources,
            )
            .map_err(|error| {
                error!("Failed to persist site list and sources: {}", error);
                NetworkManagerOpErr::DatabaseError {
                    message: format!("Failed to add site list sources: {error}"),
                }
            })?;

        // Start unsynced without creating an empty `pack.db` on disk: only a
        // completed staged import marks the new local pack as synced.
        let db_path = Settings::get_site_pack_path(&site_pack_id);
        let site_pack_arc = Arc::new(RwLock::new(SitePack::from_unsynced(
            site_pack_id.clone(),
            None,
            pack_name.to_string(),
            description,
            true,
            None,
            icon,
            &db_path,
            stored_sources.clone(),
            None,
        )));
        self.site_packs
            .insert(site_pack_id.clone(), site_pack_arc.clone());

        // The long-running import owns its sync slot, but never closes the live DB
        // until a validated replacement is ready.
        let guard = self.begin_site_pack_sync(&site_pack_id)?;
        let policy_snapshot = self.policy_snapshot();
        Ok(run_local_import(
            site_pack_arc,
            stored_sources,
            site_pack_id,
            self.db.clone(),
            guard,
            policy_snapshot,
        ))
    }

    pub fn delete_site_pack(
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

        let db_path = self
            .site_packs
            .get(site_pack_id)
            .ok_or_else(|| NetworkManagerOpErr::SitePackNotFound {
                id: site_pack_id.clone(),
            })?
            .read()
            .map_err(|_| NetworkManagerOpErr::RwLockPoison)?
            .get_db_path()
            .clone();

        self.db.delete_site_pack(site_pack_id).map_err(|error| {
            NetworkManagerOpErr::DatabaseError {
                message: format!("failed to delete site list {}: {}", site_pack_id, error),
            }
        })?;

        self.site_packs.remove(site_pack_id);

        self.network_blocks
            .iter_mut()
            .for_each(|(_, content_list)| {
                content_list.remove_site_pack(site_pack_id);
            });
        self.publish_snapshot();

        if let Err(error) = fs::remove_dir_all(db_path.as_path()) {
            error!(
                "Failed to delete sites list database at {}: {}",
                db_path.as_path().to_str().unwrap_or_default(),
                error
            );
            return Err(NetworkManagerOpErr::InternalError {
                message: format!(
                    "failed to delete sites list database directory {}: {}",
                    db_path.as_path().to_str().unwrap_or_default(),
                    error
                ),
            });
        }

        Ok(())
    }

    pub async fn resync_site_pack(
        &mut self,
        site_pack_id: &SitePackId,
    ) -> Result<SitePackImportStream<'static>, NetworkManagerOpErr> {
        if self.is_site_pack_locked(site_pack_id) {
            return Err(NetworkManagerOpErr::SitePackIsLocked {
                id: site_pack_id.clone(),
            });
        }

        // Reject concurrent/replayed syncs of the same pack. The returned
        // stream runs outside the manager write lock (the import stream lives on
        // after the route returns), so the slot is only freed when the stream
        // ends — completion, failure, or client disconnect dropping the body.
        let guard = self.begin_site_pack_sync(site_pack_id)?;

        let site_pack_arc = self
            .site_packs
            .get(site_pack_id)
            .ok_or_else(|| NetworkManagerOpErr::SitePackNotFound {
                id: site_pack_id.clone(),
            })?
            .clone();

        if site_pack_arc.is_poisoned() {
            return Err(NetworkManagerOpErr::RwLockPoison);
        }

        let site_pack_id = site_pack_id.clone();
        let remote_id = {
            let guard = site_pack_arc.read().unwrap();
            guard.get_remote_id().cloned()
        };

        if let Some(remote_id) = remote_id {
            // A debug Free override must never attach a saved Pro credential
            // when resolving a remote site list's download URL.
            let api_key = if self.sends_registered_credentials() {
                self.account_manager
                    .get_api_key()
                    .await
                    .map_err(|error| NetworkManagerOpErr::InternalError {
                        message: error.to_string(),
                    })?
            } else {
                None
            };

            // Unique temp file per attempt: two sequential resyncs of the same
            // pack (or a retry while a previous attempt still cleans up) must
            // never clobber each other's archive.
            let zip_path =
                temp_dir().join(format!("{}_backup_{}.zip", site_pack_id, Uuid::new_v4()));

            let site_pack_arc_clone = site_pack_arc.clone();
            let db_clone = self.db.clone();
            let policy_snapshot = self.policy_snapshot();

            let import_stream = Box::pin(stream! {
                let _guard = guard;
                let _zip_cleanup = TempFileCleanup(zip_path.clone());

                yield SitePackCreationStatus::Started {
                    site_pack_id: site_pack_id.clone(),
                    progress: Percentage::new(0.0),
                    phase: SitePackImportPhase::Initializing,
                };

                // Phase 0: resolve the backup URL. This is network I/O that
                // must not run under the manager write lock, and its failure
                // (e.g. the Ace server answering 404 "Site pack not found")
                // must reach the client as a terminal FAILED event over the RPC stream.
                let client = AceServerClient::new_http_client(api_key.as_ref());
                let url = match client.get_site_pack_backup(&remote_id).await {
                    Ok(response) => response.url,
                    Err(error) => {
                        yield SitePackCreationStatus::Failed {
                            error: format!("failed to get site list backup: {}", error),
                            phase: Some(SitePackImportPhase::Downloading),
                        };
                        return;
                    }
                };

                // Phase 1: Download (0-40%), throttled to whole percentage points.
                let dl = file_download::download_file(url.as_str(), zip_path.clone());
                let mut last_download_percent = 0_u32;
                for await status in dl {
                    match status {
                        Ok(percentage) => {
                            let scaled = (percentage * Percentage::new(40.0)).into_inner().floor() as u32;
                            if scaled > last_download_percent {
                                last_download_percent = scaled;
                                yield SitePackCreationStatus::InProgress {
                                    site_pack_id: site_pack_id.clone(),
                                    progress: Percentage::new(f64::from(scaled)),
                                    phase: SitePackImportPhase::Downloading,
                                };
                            }
                        }
                        Err(error) => {
                            yield SitePackCreationStatus::Failed {
                                error: format!("Failed to download site list backup: {}", error),
                                phase: Some(SitePackImportPhase::Downloading),
                            };
                            return;
                        }
                    }
                }

                // Phase 2: Stage and validate off the async executor and WITHOUT
                // holding the SitePack write lock so live lookups stay responsive.
                yield SitePackCreationStatus::InProgress {
                    site_pack_id: site_pack_id.clone(),
                    progress: Percentage::new(40.0),
                    phase: SitePackImportPhase::Restoring,
                };

                let live_db_path = site_pack_arc_clone
                    .read()
                    .ok()
                    .map(|pack| pack.get_db_path().clone());
                let Some(live_db_path) = live_db_path else {
                    yield SitePackCreationStatus::Failed {
                        error: "Failed to restore site list from backup: failed to lock the site pack".to_string(),
                        phase: Some(SitePackImportPhase::Restoring),
                    };
                    return;
                };

                let stage_result = {
                    let zip_path = zip_path.clone();
                    let pack_id = site_pack_id.clone();
                    tokio::task::spawn_blocking(move || {
                        SitePack::stage_and_validate_backup(&zip_path, &live_db_path, &pack_id)
                    })
                    .await
                    .unwrap_or_else(|error| {
                        Err(SitePackImportError::BackupFailure {
                            message: format!("backup staging task failed: {error}"),
                        })
                    })
                };

                let staging_dir = match stage_result {
                    Ok(dir) => dir,
                    Err(error) => {
                        yield SitePackCreationStatus::Failed {
                            error: format!("Failed to restore site list from backup: {}", error),
                            phase: Some(SitePackImportPhase::Restoring),
                        };
                        return;
                    }
                };
                let _stage_cleanup = StagedPackCleanup(staging_dir.clone());

                // Hold the site-pack write lock ONLY for the atomic directory swap.
                let restore_result = {
                    let site_pack_arc = site_pack_arc_clone.clone();
                    let db = db_clone.clone();
                    let pack_id = site_pack_id.clone();
                    tokio::task::spawn_blocking(move || {
                        if let Ok(mut list) = site_pack_arc.write() {
                            let result = list.install_staged_db(&staging_dir);
                            if result.is_ok() {
                                let now = Local::now();
                                let _ = db.update_site_pack_last_updated(&pack_id, &now);
                                list.set_last_updated_at(now);
                            }
                            result
                        } else {
                            Err(SitePackImportError::IoFailure {
                                message: "failed to lock the site pack".to_string(),
                            })
                        }
                    })
                    .await
                    .unwrap_or_else(|error| {
                        Err(SitePackImportError::BackupFailure {
                            message: format!("backup activation task failed: {error}"),
                        })
                    })
                };

                if restore_result.is_ok() {
                    policy_snapshot
                        .load()
                        .invalidate_caches_for_site_pack(&site_pack_id);
                }
                if let Err(error) = restore_result {
                    yield SitePackCreationStatus::Failed {
                        error: format!("Failed to restore site list from backup: {}", error),
                        phase: Some(SitePackImportPhase::Restoring),
                    };
                    return;
                }

                // A manual remote resync restored the *latest* server content,
                // so the local version bookkeeping must follow — otherwise the
                // background updater sees an "older" version and re-downloads
                // the identical archive on its next pass (duplicate download).
                // Best effort: if the releases list cannot be read, the row
                // keeps its previous version and the next background pass
                // reconciles it.
                if let Err(error) = sync_remote_pack_version(
                    &db_clone,
                    &client,
                    &remote_id,
                    &site_pack_arc_clone,
                )
                .await
                {
                    warn!(
                        "Failed to sync version of site list {} after manual resync: {}",
                        remote_id, error
                    );
                }

                yield SitePackCreationStatus::Completed {
                    site_pack_id: site_pack_id.clone(),
                    progress: Percentage::new(100.0),
                    phase: SitePackImportPhase::Completed,
                };
            });

            return Ok(import_stream);
        }

        let sources = site_pack_arc.read().unwrap().get_sources().clone();
        let policy_snapshot = self.policy_snapshot();
        Ok(run_local_import(
            site_pack_arc,
            sources,
            site_pack_id,
            self.db.clone(),
            guard,
            policy_snapshot,
        ))
    }

    // --- Site List Sources ---

    pub fn get_site_pack_sources(
        &self,
        site_pack_id: &SitePackId,
    ) -> Result<Vec<SitePackSource>, NetworkManagerOpErr> {
        Ok(self
            .get_site_pack(site_pack_id)
            .map_err(|_| NetworkManagerOpErr::SitePackNotFound {
                id: site_pack_id.clone(),
            })?
            .get_sources()
            .clone())
    }

    pub fn add_site_pack_source(
        &mut self,
        site_pack_id: &SitePackId,
        source: &str,
        source_type: SitePackSourceType,
        source_format: SitePackFormat,
    ) -> Result<SitePackSource, NetworkManagerOpErr> {
        let source_id = SitePackSourceId::from(Uuid::now_v7());

        self.db
            .add_site_pack_source(
                &source_id,
                site_pack_id,
                source,
                &source_type.to_string(),
                &source_format.to_string(),
            )
            .map_err(|error| NetworkManagerOpErr::DatabaseError {
                message: format!(
                    "failed to add site list source to {}: {}",
                    site_pack_id, error
                ),
            })?;

        let source = SitePackSource {
            id: source_id,
            site_pack_id: site_pack_id.clone(),
            source: source.to_string(),
            source_type,
            format: source_format,
        };

        // Update in-memory state
        if let Some(site_pack_arc) = self.site_packs.get(site_pack_id) {
            let mut site_pack = site_pack_arc.write().unwrap();
            site_pack.add_source(source.clone());
        }

        Ok(source)
    }

    pub fn delete_site_pack_source(
        &mut self,
        source_id: uuid::Uuid,
    ) -> Result<(), NetworkManagerOpErr> {
        // 1. Get the source to find the site_pack_id
        let source_model = self
            .db
            .get_site_pack_source_by_id(&source_id)
            .map_err(|error| NetworkManagerOpErr::DatabaseError {
                message: format!("failed to get site list source {}: {}", source_id, error),
            })?;

        let site_pack_id =
            SitePackId::try_new(source_model.site_pack_id.clone()).map_err(|error| {
                NetworkManagerOpErr::InternalError {
                    message: format!("Invalid persisted site-pack ID: {error}"),
                }
            })?;

        // Refuse when the pack is locked (single source of truth: the same
        // predicate as delete_site_pack / resync_site_pack). Deleting a source
        // weakens the pack's blocking, which a locked referencing block must
        // never allow.
        if self.is_site_pack_locked(&site_pack_id) {
            return Err(NetworkManagerOpErr::SitePackIsLocked { id: site_pack_id });
        }

        // 3. Delete from DB
        self.db
            .delete_site_pack_source(&source_id)
            .map_err(|error| NetworkManagerOpErr::DatabaseError {
                message: format!("failed to delete site list source {}: {}", source_id, error),
            })?;

        // 4. Update in-memory state
        if let Some(site_pack_arc) = self.site_packs.get(&site_pack_id) {
            let mut site_pack = site_pack_arc.write().unwrap();
            site_pack.remove_source(&SitePackSourceId::from(source_id));
        }

        Ok(())
    }

}

#[cfg(test)]
mod tests;
