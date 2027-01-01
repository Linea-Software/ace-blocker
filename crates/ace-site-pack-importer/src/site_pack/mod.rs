pub mod importer;
pub use ace_site_packs as pack_storage;

use ace_core::common::domain_types::{RemoteSitePackId, SitePackVersion};
use ace_core::{BlockingResult, CacheCounters, CacheMetricsSnapshot, DBError, UriHash};
use ace_site_packs::{AcepMeta, AcepPack, PACK_FILE_NAME, hash_host, write_acep_from_hashes};
pub use importer::{
    Importer, SitePackCreationStatus, SitePackFormat, SitePackId, SitePackImportError,
    SitePackImportStream, SitePackSource,
};

use std::{
    fs::File,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use tracing::warn;
use zip::ZipArchive;

/// Marker file placed next to `pack.acep` when a site pack was seeded from an installer bundle.
pub const BUNDLED_MARKER_FILE: &str = ".bundled";

/// Canonical editions whose Extended release includes the Basic category.
pub fn extended_category_remote_id(id: &str) -> Option<&'static str> {
    match id {
        "pack-adult-free" => Some("pack-adult-pro"),
        "pack-gambling-free" => Some("pack-gambling-pro"),
        "pack-streaming-free" => Some("pack-streaming-pro"),
        _ => None,
    }
}

#[derive(Debug)]
pub struct SitePack {
    id: SitePackId,
    remote_id: Option<RemoteSitePackId>,
    name: String,
    description: Option<String>,
    requires_pro: bool,
    version: Option<SitePackVersion>,
    icon: Option<String>,
    pack_dir: PathBuf,
    // None when the pack has never been downloaded/created yet (remote packs),
    // or when idle handles have been released.
    pack: Mutex<Option<Arc<AcepPack>>>,
    pack_available: bool,
    // Pack metadata is stable until close/reload; listing must not reopen idle handles.
    cached_entry_count: Mutex<Option<u64>>,
    // Bounded, lazy cache shared by request and tunnel policy lookups.
    membership_cache: moka::sync::Cache<UriHash, BlockingResult>,
    cache_counters: CacheCounters,
    sources: Vec<SitePackSource>,
    last_updated_at: Option<chrono::DateTime<chrono::Local>>,
}

impl SitePack {
    pub fn get_id(&self) -> &SitePackId {
        &self.id
    }

    pub fn get_name(&self) -> &str {
        &self.name
    }

    pub fn get_description(&self) -> Option<&str> {
        self.description.as_deref()
    }

    pub fn requires_pro(&self) -> bool {
        self.requires_pro
    }

    pub fn is_remote(&self) -> bool {
        self.remote_id.is_some()
    }

    pub fn get_remote_id(&self) -> Option<&RemoteSitePackId> {
        self.remote_id.as_ref()
    }

    pub fn get_pack_dir(&self) -> &PathBuf {
        &self.pack_dir
    }

    pub fn get_sources(&self) -> &Vec<SitePackSource> {
        &self.sources
    }

    pub fn get_last_updated_at(&self) -> Option<chrono::DateTime<chrono::Local>> {
        self.last_updated_at
    }

    pub fn get_version(&self) -> Option<&SitePackVersion> {
        self.version.as_ref()
    }

    pub fn get_icon(&self) -> Option<&str> {
        self.icon.as_deref()
    }

    pub fn set_version(&mut self, version: SitePackVersion) {
        self.version = Some(version);
    }

    #[expect(clippy::too_many_arguments)]
    pub fn from(
        id: SitePackId,
        remote_id: Option<RemoteSitePackId>,
        name: String,
        description: Option<String>,
        requires_pro: bool,
        version: Option<SitePackVersion>,
        icon: Option<String>,
        pack_dir: &Path,
        sources: Vec<SitePackSource>,
        last_updated_at: Option<chrono::DateTime<chrono::Local>>,
    ) -> Result<SitePack, DBError> {
        // Local packs created via `from` get an empty valid `pack.acep` eagerly.
        // Remote packs stay unsynced until downloaded.
        let file_path = pack_dir.join(PACK_FILE_NAME);
        let pack = if file_path.is_file() {
            Some(Arc::new(open_live_pack(&file_path)?))
        } else if remote_id.is_none() {
            let meta = AcepMeta {
                id: id.to_string(),
                name: Some(name.clone()),
            };
            write_acep_from_hashes(&file_path, &[], Some(&meta), chrono::Utc::now().timestamp())
                .map_err(pack_io_error)?;
            Some(Arc::new(open_live_pack(&file_path)?))
        } else {
            None
        };

        let cached_entry_count = pack.as_ref().map(|opened| opened.entry_count());

        Ok(SitePack {
            id,
            remote_id,
            name,
            description,
            requires_pro,
            version,
            icon,
            pack_dir: pack_dir.to_path_buf(),
            pack_available: pack.is_some(),
            pack: Mutex::new(pack),
            cached_entry_count: Mutex::new(cached_entry_count),
            membership_cache: moka::sync::Cache::builder()
                .max_capacity(ace_core::constants::SITE_PACK_MEMBERSHIP_CACHE_MAX_SIZE)
                .build(),
            cache_counters: CacheCounters::default(),
            sources,
            last_updated_at,
        })
    }

    /// Reopens a persisted site pack without ever creating an empty `pack.acep`.
    ///
    /// If a persisted local pack's `pack.acep` is missing on restart, it logs an
    /// explicit error and stays unsynced (`pack_available = false`) rather than
    /// silently fabricating an empty pack.
    #[expect(clippy::too_many_arguments)]
    pub fn from_existing(
        id: SitePackId,
        remote_id: Option<RemoteSitePackId>,
        name: String,
        description: Option<String>,
        requires_pro: bool,
        version: Option<SitePackVersion>,
        icon: Option<String>,
        pack_dir: &Path,
        sources: Vec<SitePackSource>,
        last_updated_at: Option<chrono::DateTime<chrono::Local>>,
    ) -> Result<SitePack, DBError> {
        let file_path = pack_dir.join(PACK_FILE_NAME);
        let pack = if file_path.is_file() {
            Some(Arc::new(open_live_pack(&file_path)?))
        } else {
            if remote_id.is_none() {
                tracing::error!(
                    site_pack_id = %id,
                    path = %file_path.display(),
                    "Persisted local site-pack file is missing; keeping pack unsynced without creating an empty file"
                );
            }
            None
        };

        let cached_entry_count = pack.as_ref().map(|opened| opened.entry_count());

        Ok(SitePack {
            id,
            remote_id,
            name,
            description,
            requires_pro,
            version,
            icon,
            pack_dir: pack_dir.to_path_buf(),
            pack_available: pack.is_some(),
            pack: Mutex::new(pack),
            cached_entry_count: Mutex::new(cached_entry_count),
            membership_cache: moka::sync::Cache::builder()
                .max_capacity(ace_core::constants::SITE_PACK_MEMBERSHIP_CACHE_MAX_SIZE)
                .build(),
            cache_counters: CacheCounters::default(),
            sources,
            last_updated_at,
        })
    }

    /// Constructs a metadata-only site pack without creating or opening a
    /// `pack.acep` file on disk. Used for newly created local packs whose first
    /// staged import has not completed yet so a failed or cancelled import
    /// never marks an empty pack as synced.
    #[expect(clippy::too_many_arguments)]
    pub fn from_unsynced(
        id: SitePackId,
        remote_id: Option<RemoteSitePackId>,
        name: String,
        description: Option<String>,
        requires_pro: bool,
        version: Option<SitePackVersion>,
        icon: Option<String>,
        pack_dir: &Path,
        sources: Vec<SitePackSource>,
        last_updated_at: Option<chrono::DateTime<chrono::Local>>,
    ) -> SitePack {
        SitePack {
            id,
            remote_id,
            name,
            description,
            requires_pro,
            version,
            icon,
            pack_dir: pack_dir.to_path_buf(),
            pack_available: false,
            pack: Mutex::new(None),
            cached_entry_count: Mutex::new(None),
            membership_cache: moka::sync::Cache::builder()
                .max_capacity(ace_core::constants::SITE_PACK_MEMBERSHIP_CACHE_MAX_SIZE)
                .build(),
            cache_counters: CacheCounters::default(),
            sources,
            last_updated_at,
        }
    }

    fn pack_file_path(&self) -> PathBuf {
        self.pack_dir.join(PACK_FILE_NAME)
    }

    fn opened_pack(&self) -> Result<Option<Arc<AcepPack>>, DBError> {
        if !self.pack_available {
            return Ok(None);
        }
        let mut guard = self
            .pack
            .lock()
            .map_err(|error| DBError::DatabaseConnectionError {
                message: format!("site pack handle lock poisoned: {error}"),
            })?;
        if guard.is_none() {
            let path = self.pack_file_path();
            if !path.is_file() {
                return Err(DBError::DatabaseConnectionError {
                    message: format!("site pack file disappeared: {}", path.display()),
                });
            }
            *guard = Some(Arc::new(open_live_pack(&path)?));
        }
        Ok(guard.clone())
    }

    /// Releases the open pack handle and in-memory prefilter without losing
    /// persisted coverage or cached decisions.
    pub fn release_idle_pack(&self) -> Result<(), DBError> {
        let mut guard = self
            .pack
            .lock()
            .map_err(|error| DBError::DatabaseConnectionError {
                message: format!("site pack handle lock poisoned: {error}"),
            })?;
        *guard = None;
        Ok(())
    }

    /// Validate that an existing pack opens before attaching it to live policy.
    pub fn ensure_pack_open(&self) -> Result<(), DBError> {
        self.opened_pack().map(|_| ())
    }

    /// Returns an instant in-memory membership decision without performing disk
    /// I/O or reopening an idle pack handle:
    /// - Hits in `membership_cache` resolve immediately.
    /// - Open `Flat64` packs resolve 100% of lookups in RAM (~30 ns).
    /// - Open `Bucketed16x48` packs with a `BinaryFuse8` prefilter resolve
    ///   ~99.6% of absent hosts in RAM (~20 ns).
    ///
    /// Returns `None` only when a disk read or lazy reopen is required.
    pub fn peek_blocking_result(&self, host: &str) -> Option<BlockingResult> {
        if !self.pack_available {
            return Some(BlockingResult::NotBlocked);
        }
        let uri_hash = hash_host(host);
        if let Some(cached) = self.membership_cache.get(&uri_hash) {
            return Some(cached);
        }
        let loaded = self.pack.lock().ok().and_then(|guard| guard.clone());
        loaded.and_then(|pack| pack.peek_blocking_result(&uri_hash))
    }

    /// Returns a real storage error rather than conflating it with a rule miss.
    /// Callers can decide the appropriate enforcement/error policy.
    pub fn try_blocking_result(&self, host: &str) -> Result<BlockingResult, DBError> {
        if !self.pack_available {
            // A never-downloaded pack has no policy entries yet.
            return Ok(BlockingResult::NotBlocked);
        }
        let uri_hash = hash_host(host);
        let mut executed = false;
        // Single moka lookup: cache successful hits and misses only, never transient I/O errors.
        let result = self.membership_cache.try_get_with(uri_hash, || {
            executed = true;
            let Some(pack) = self.opened_pack()? else {
                return Ok(BlockingResult::NotBlocked);
            };
            pack.blocking_result(&uri_hash).map_err(|error| {
                DBError::DataFetchError {
                    table: "entries".to_string(),
                    message: error.to_string(),
                }
            })
        });
        if executed {
            self.cache_counters.record_miss();
        } else {
            self.cache_counters.record_hit();
        }
        result.map_err(|error| DBError::DataFetchError {
            table: "entries".to_string(),
            message: error.to_string(),
        })
    }

    /// Approved AE-04 fail-open policy: a storage error is observable but does not
    /// turn an unknown host into a block. Never cache the error as a rule miss.
    pub fn blocking_result(&self, host: &str) -> BlockingResult {
        self.try_blocking_result(host).unwrap_or_else(|error| {
            warn!(site_pack_id = %self.id, %error,
                "Site-pack membership query failed; enforcing approved fail-open policy");
            BlockingResult::NotBlocked
        })
    }

    pub fn cache_metrics(&self) -> CacheMetricsSnapshot {
        self.cache_counters
            .snapshot(self.membership_cache.entry_count())
    }

    pub fn get_entry_count(&self) -> Result<u64, DBError> {
        let mut count_guard =
            self.cached_entry_count
                .lock()
                .map_err(|error| DBError::DatabaseConnectionError {
                    message: format!("site pack entry-count lock poisoned: {error}"),
                })?;
        if let Some(count) = *count_guard {
            return Ok(count);
        }
        if !self.pack_available {
            return Ok(0);
        }
        // Inspect the 64-byte header directly without reopening a live prefilter
        // when the pack handle is currently idle.
        let summary = AcepPack::inspect(&self.pack_file_path()).map_err(pack_io_error)?;
        let count = summary.header.entry_count;
        *count_guard = Some(count);
        Ok(count)
    }

    /// Synced indicates available on-disk rules, even when idle handles have
    /// been released. An undownloaded remote pack remains unsynced.
    pub fn is_synced(&self) -> bool {
        self.pack_available
    }

    pub fn close_pack(&mut self) {
        self.pack_available = false;
        *self
            .cached_entry_count
            .get_mut()
            .unwrap_or_else(|poison| poison.into_inner()) = None;
        *self
            .pack
            .get_mut()
            .unwrap_or_else(|poison| poison.into_inner()) = None;
        self.membership_cache.invalidate_all();
    }

    /// Reopens `pack.acep` from disk and rebuilds its in-memory index/prefilter.
    pub fn reload_pack(&mut self) -> Result<(), String> {
        let pack = Arc::new(
            open_live_pack(&self.pack_file_path()).map_err(|error| error.to_string())?,
        );
        let entry_count = pack.entry_count();
        *self
            .cached_entry_count
            .get_mut()
            .unwrap_or_else(|poison| poison.into_inner()) = Some(entry_count);
        *self
            .pack
            .get_mut()
            .unwrap_or_else(|poison| poison.into_inner()) = Some(pack);
        self.pack_available = true;
        self.membership_cache.invalidate_all();
        Ok(())
    }

    /// Extracts and fully verifies a backup archive into a sibling staging
    /// directory beside `live_pack_dir` without touching the live pack or
    /// holding any lock.
    ///
    /// On failure, the staging directory is cleaned up before returning `Err`.
    /// On success, the caller owns the returned staging directory and should
    /// activate it via [`Self::install_staged_pack`].
    pub fn stage_and_validate_backup(
        archive_path: &Path,
        live_pack_dir: &Path,
        pack_id: &SitePackId,
    ) -> Result<PathBuf, SitePackImportError> {
        let parent = live_pack_dir
            .parent()
            .ok_or_else(|| SitePackImportError::BackupFailure {
                message: "site pack has no parent directory".to_string(),
            })?
            .to_path_buf();

        let unique = uuid::Uuid::new_v4();
        let staging_dir = parent.join(format!(".{pack_id}.staging-{unique}"));

        let staged_pack_path = match stage_backup_archive(archive_path, &staging_dir) {
            Ok(path) => path,
            Err(error) => {
                let _ = std::fs::remove_dir_all(&staging_dir);
                return Err(error);
            }
        };
        let summary = match AcepPack::verify(&staged_pack_path) {
            Ok(summary) => summary,
            Err(error) => {
                let _ = std::fs::remove_dir_all(&staging_dir);
                return Err(backup_error(error));
            }
        };
        if summary.header.entry_count == 0 {
            let _ = std::fs::remove_dir_all(&staging_dir);
            return Err(SitePackImportError::BackupFailure {
                message: "backup archive contains an empty site list pack".to_string(),
            });
        }
        Ok(staging_dir)
    }

    pub fn restore_from_backup(
        &mut self,
        archive_path: PathBuf,
    ) -> Result<(), SitePackImportError> {
        let staging_dir =
            Self::stage_and_validate_backup(&archive_path, &self.pack_dir, &self.id)?;
        let result = self.install_staged_pack(&staging_dir);
        if result.is_err() {
            let _ = std::fs::remove_dir_all(&staging_dir);
        }
        result
    }

    /// Activates a completed pack built beside the live pack.
    /// The caller removes the staging directory on failure or cancellation.
    pub fn install_staged_pack(
        &mut self,
        staging_dir: &Path,
    ) -> Result<(), SitePackImportError> {
        let parent = self
            .pack_dir
            .parent()
            .ok_or_else(|| backup_error("missing pack parent"))?;
        let old_dir = parent.join(format!(".{}.old-{}", self.id, uuid::Uuid::new_v4()));
        let live_dir = self.pack_dir.clone();

        // Rollback-capable swap: live dir -> old dir, staging dir -> live dir.
        // On Windows, dropping our file handle first ensures rename succeeds.
        self.close_pack();
        if let Err(error) = swap_pack_directory(&live_dir, staging_dir, &old_dir, || {
            self.reload_pack()
        }) {
            if self.pack_file_path().is_file() {
                let _ = self.reload_pack();
            }
            return Err(SitePackImportError::BackupFailure { message: error });
        }

        self.set_last_updated_at(chrono::Local::now());

        Ok(())
    }

    pub fn add_source(&mut self, source: SitePackSource) {
        self.sources.push(source);
    }

    pub fn remove_source(&mut self, source_id: &importer::SitePackSourceId) {
        self.sources.retain(|source| source.id != *source_id);
    }

    pub fn set_last_updated_at(&mut self, last_updated_at: chrono::DateTime<chrono::Local>) {
        self.last_updated_at = Some(last_updated_at);
    }
}

fn open_live_pack(path: &Path) -> Result<AcepPack, DBError> {
    AcepPack::open(path, true).map_err(pack_io_error)
}

fn pack_io_error(error: ace_site_packs::AcepError) -> DBError {
    DBError::DatabaseConnectionError {
        message: format!("site pack error: {error}"),
    }
}

/// Atomically replaces `live_dir` with `staging_dir` using `old_dir` as a
/// rollback backup, then validates the activated directory via `verify_live`.
///
/// On any failure after moving `live_dir` aside, `old_dir` is restored back to
/// `live_dir`. On success, `old_dir` is removed on a best-effort basis.
pub fn swap_pack_directory<F>(
    live_dir: &Path,
    staging_dir: &Path,
    old_dir: &Path,
    verify_live: F,
) -> Result<(), String>
where
    F: FnOnce() -> Result<(), String>,
{
    let live_exists = live_dir.exists();
    if live_exists {
        std::fs::rename(live_dir, old_dir)
            .map_err(|error| format!("failed to move the current pack directory aside: {error}"))?;
    }
    if let Err(error) = std::fs::rename(staging_dir, live_dir) {
        if live_exists {
            let _ = std::fs::rename(old_dir, live_dir);
        }
        return Err(format!(
            "failed to activate the staged pack directory: {error}"
        ));
    }
    if let Err(error) = verify_live() {
        let _ = std::fs::remove_dir_all(live_dir);
        if live_exists {
            let _ = std::fs::rename(old_dir, live_dir);
        }
        return Err(error);
    }
    if let Err(error) = crate::remove_superseded_dir(old_dir) {
        warn!(
            "failed to delete superseded site list directory at {}: {}",
            old_dir.display(),
            error
        );
    }
    Ok(())
}

fn backup_error(error: impl std::fmt::Display) -> SitePackImportError {
    SitePackImportError::BackupFailure {
        message: error.to_string(),
    }
}

/// Cap on a single site-pack backup archive.
const MAX_BACKUP_ARCHIVE_BYTES: u64 = ace_site_packs::acep::MAX_PACK_FILE_BYTES;

/// Validates the entries of a site-pack backup archive and extracts the
/// `ACEP` v1 pack file (a single `*.acep` file at the archive root) into
/// `staging_dir` as `pack.acep`.
///
/// Entries with absolute paths, `..` segments, drive prefixes, or
/// backslashes are rejected outright, and the extracted size is capped.
pub fn stage_backup_archive(
    archive_path: &Path,
    staging_dir: &Path,
) -> Result<PathBuf, SitePackImportError> {
    let archive_file = File::open(archive_path).map_err(backup_error)?;
    let mut archive = ZipArchive::new(archive_file).map_err(backup_error)?;

    std::fs::create_dir_all(staging_dir).map_err(backup_error)?;

    let mut staged_pack_path: Option<PathBuf> = None;

    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).map_err(backup_error)?;
        let raw_name = entry.name().map_err(backup_error)?.to_string();

        // Strict raw-name validation. The zip crate's own sanitizer
        // *normalizes* absolute paths and `..` segments instead of rejecting
        // them, so check the raw name first.
        if raw_name.contains('\0')
            || raw_name.starts_with('/')
            || raw_name.starts_with('\\')
            || raw_name.contains(':')
            || raw_name.contains('\\')
            || raw_name.split('/').any(|segment| segment == "..")
        {
            return Err(SitePackImportError::BackupFailure {
                message: format!("backup archive contains an unsafe entry: {raw_name:?}"),
            });
        }

        // Only a single `*.acep` file at the archive root is consumed; anything
        // else (READMEs, `__MACOSX` junk) is ignored.
        if !raw_name.contains('/') && raw_name.ends_with(".acep") {
            if staged_pack_path.is_some() {
                return Err(SitePackImportError::BackupFailure {
                    message: "backup archive contains multiple site pack files".to_string(),
                });
            }
            if entry.size() > MAX_BACKUP_ARCHIVE_BYTES {
                return Err(SitePackImportError::BackupFailure {
                    message: format!(
                        "backup archive pack exceeds the {MAX_BACKUP_ARCHIVE_BYTES}-byte limit"
                    ),
                });
            }

            let target = staging_dir.join(PACK_FILE_NAME);
            let mut out_file = File::create(&target).map_err(backup_error)?;
            // Bound actual decompressed bytes independently of untrusted ZIP header metadata.
            let mut limited = std::io::Read::take(&mut entry, MAX_BACKUP_ARCHIVE_BYTES + 1);
            let copied = std::io::copy(&mut limited, &mut out_file).map_err(backup_error)?;
            if copied > MAX_BACKUP_ARCHIVE_BYTES {
                drop(out_file);
                let _ = std::fs::remove_file(&target);
                return Err(SitePackImportError::BackupFailure {
                    message: format!(
                        "backup archive pack exceeds the {MAX_BACKUP_ARCHIVE_BYTES}-byte limit"
                    ),
                });
            }
            out_file.sync_all().map_err(backup_error)?;
            staged_pack_path = Some(target);
        }
    }

    staged_pack_path.ok_or_else(|| SitePackImportError::BackupFailure {
        message: "no ACEP site pack file found in the backup archive".to_string(),
    })
}

impl TryFrom<&SitePack> for ace_engine_protocol::schemas::SitePackSchema {
    type Error = DBError;

    fn try_from(pack: &SitePack) -> Result<Self, Self::Error> {
        let is_bundled = pack.get_pack_dir().join(BUNDLED_MARKER_FILE).is_file();
        Ok(Self {
            id: pack.get_id().to_string(),
            name: pack.get_name().to_string(),
            description: pack.get_description().unwrap_or_default().to_string(),
            icon: pack.get_icon().map(str::to_string).or_else(|| {
                pack.is_remote()
                    .then(|| ace_db::site_pack_repo::derive_icon_from_name(pack.get_name()))
                    .flatten()
            }),
            is_synced: pack.is_synced(),
            is_bundled,
            entries_count: pack.get_entry_count()?,
            requires_pro: pack.requires_pro(),
            is_remote: pack.is_remote(),
            last_updated_at: pack.get_last_updated_at().map(|dt| dt.to_rfc3339()),
            version: pack.get_version().map(|version| version.to_string()),
            is_locked: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ace_site_packs::hash_host_u64;

    fn make_valid_pack_file(pack_path: &Path, hosts: &[&str]) {
        if let Some(parent) = pack_path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let hashes: Vec<u64> = hosts.iter().map(|host| hash_host_u64(host)).collect();
        let meta = AcepMeta {
            id: "test".to_string(),
            name: None,
        };
        write_acep_from_hashes(pack_path, &hashes, Some(&meta), 1_788_307_200).unwrap();
    }

    fn pack_contains(pack: &SitePack, host: &str) -> bool {
        pack.blocking_result(host).is_blocked()
    }

    fn zip_file_bytes(name: &str, contents: &[u8]) -> Vec<u8> {
        use std::io::Write;
        let cursor = std::io::Cursor::new(Vec::new());
        let mut writer = zip::ZipWriter::new(cursor);
        writer
            .start_file(
                name,
                zip::write::SimpleFileOptions::default()
                    .compression_method(zip::CompressionMethod::Deflated),
            )
            .unwrap();
        writer.write_all(contents).unwrap();
        writer.finish().unwrap().into_inner()
    }

    fn test_pack(pack_dir: &Path) -> SitePack {
        SitePack::from(
            SitePackId::try_new("test-pack").unwrap(),
            None,
            "Test".to_string(),
            None,
            false,
            None,
            None,
            pack_dir,
            vec![],
            None,
        )
        .unwrap()
    }

    #[test]
    fn remote_pack_with_leftover_directory_is_not_considered_downloaded() {
        let dir = tempfile::tempdir().unwrap();
        let pack = SitePack::from(
            SitePackId::try_new("remote-missing").unwrap(),
            Some(RemoteSitePackId::try_new("remote-missing").unwrap()),
            "Remote".to_string(),
            None,
            false,
            None,
            None,
            dir.path(),
            vec![],
            None,
        )
        .unwrap();

        assert!(!pack.is_synced());
        assert!(!dir.path().join(PACK_FILE_NAME).exists());
    }

    #[test]
    fn existing_corrupt_site_pack_file_fails_to_load_explicitly() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(PACK_FILE_NAME), b"not an ACEP file").unwrap();
        let result = SitePack::from(
            SitePackId::try_new("corrupt-pack").unwrap(),
            None,
            "Corrupted".to_string(),
            None,
            false,
            None,
            None,
            dir.path(),
            vec![],
            None,
        );
        assert!(
            result.is_err(),
            "corrupt existing data must not become silent unsynced state"
        );
    }

    #[test]
    fn idle_site_pack_reopens_on_cache_miss_without_losing_coverage() {
        let temp = tempfile::tempdir().unwrap();
        make_valid_pack_file(&temp.path().join(PACK_FILE_NAME), &["known.example"]);
        let pack = test_pack(temp.path());

        assert!(pack.is_synced());
        assert!(pack.blocking_result("known.example").is_blocked());
        pack.membership_cache.run_pending_tasks();
        assert_eq!(pack.membership_cache.entry_count(), 1);

        pack.release_idle_pack().unwrap();
        assert!(pack.is_synced());
        assert!(pack.pack.lock().unwrap().is_none());

        // Listing reads metadata without reopening a live pack handle.
        for _ in 0..3 {
            assert_eq!(pack.get_entry_count().unwrap(), 1);
            assert!(pack.pack.lock().unwrap().is_none());
        }

        assert!(pack.blocking_result("known.example").is_blocked());
        assert!(
            pack.pack.lock().unwrap().is_none(),
            "cache hit must not reopen pack file"
        );

        assert!(!pack.blocking_result("other.example").is_blocked());
        assert!(
            pack.pack.lock().unwrap().is_some(),
            "cache miss must reopen pack file"
        );
        let metrics = pack.cache_metrics();
        assert_eq!(metrics.hits, 1);
        assert_eq!(metrics.misses, 2);
    }

    #[test]
    fn parallel_cold_site_pack_lookups_reuse_one_lazy_handle() {
        let temp = tempfile::tempdir().unwrap();
        make_valid_pack_file(&temp.path().join(PACK_FILE_NAME), &["known.example"]);
        let pack = Arc::new(test_pack(temp.path()));
        pack.release_idle_pack().unwrap();

        let ready = Arc::new(std::sync::Barrier::new(16));
        let threads: Vec<_> = (0..16)
            .map(|_| {
                let pack = pack.clone();
                let ready = ready.clone();
                std::thread::spawn(move || {
                    ready.wait();
                    for _ in 0..100 {
                        assert!(
                            pack.try_blocking_result("known.example")
                                .unwrap()
                                .is_blocked()
                        );
                        assert!(
                            !pack
                                .try_blocking_result("unknown.example")
                                .unwrap()
                                .is_blocked()
                        );
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert!(pack.pack.lock().unwrap().is_some());
    }

    #[test]
    fn missing_idle_pack_file_is_an_error_and_is_never_recreated() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(PACK_FILE_NAME);
        make_valid_pack_file(&path, &["known.example"]);
        let pack = test_pack(temp.path());
        pack.release_idle_pack().unwrap();

        std::fs::remove_file(&path).unwrap();
        assert!(pack.try_blocking_result("uncached.example").is_err());
        assert!(!path.exists());
    }

    #[test]
    fn persisted_local_pack_with_missing_file_stays_unsynced_and_is_not_recreated() {
        let temp = tempfile::tempdir().unwrap();
        let pack = SitePack::from_existing(
            SitePackId::try_new("local-missing").unwrap(),
            None,
            "Local Missing".to_string(),
            None,
            true,
            None,
            None,
            temp.path(),
            vec![],
            None,
        )
        .unwrap();

        assert!(!pack.is_synced());
        assert!(!temp.path().join(PACK_FILE_NAME).exists());
        assert!(!pack.blocking_result("example.com").is_blocked());
    }

    #[test]
    fn new_local_pack_from_creates_missing_parent_directory_and_empty_acep_file() {
        let temp = tempfile::tempdir().unwrap();
        let nested_dir = temp.path().join("does-not-exist-yet").join("pack");
        let pack = test_pack(&nested_dir);

        assert!(pack.is_synced());
        assert!(nested_dir.join(PACK_FILE_NAME).is_file());
        assert_eq!(pack.get_entry_count().unwrap(), 0);
        AcepPack::verify(&nested_dir.join(PACK_FILE_NAME)).unwrap();
    }

    #[test]
    fn membership_is_invalidated_on_reload_and_close() {
        let temp = tempfile::tempdir().unwrap();
        let pack_path = temp.path().join(PACK_FILE_NAME);
        make_valid_pack_file(&pack_path, &["old.example"]);
        let mut pack = test_pack(temp.path());
        assert!(pack_contains(&pack, "old.example"));
        assert!(!pack_contains(&pack, "new.example"));

        // Overwrite file on disk and reload.
        make_valid_pack_file(&pack_path, &["old.example", "new.example"]);
        pack.reload_pack().unwrap();
        assert!(pack_contains(&pack, "new.example"));

        pack.close_pack();
        assert!(!pack_contains(&pack, "old.example"));
        pack.membership_cache.run_pending_tasks();
        assert_eq!(pack.membership_cache.entry_count(), 0);
        pack.reload_pack().unwrap();
        assert!(pack_contains(&pack, "old.example"));
        assert!(pack_contains(&pack, "new.example"));
    }

    #[test]
    fn stage_backup_archive_extracts_a_root_acep_entry() {
        let temp = tempfile::tempdir().unwrap();
        let pack_path = temp.path().join(PACK_FILE_NAME);
        make_valid_pack_file(&pack_path, &["example.com"]);
        let pack_bytes = std::fs::read(&pack_path).unwrap();
        let archive = temp.path().join("backup.zip");
        std::fs::write(&archive, zip_file_bytes(PACK_FILE_NAME, &pack_bytes)).unwrap();

        let staging = temp.path().join("staging");
        let staged = stage_backup_archive(&archive, &staging).unwrap();
        assert_eq!(staged, staging.join(PACK_FILE_NAME));

        let verified = AcepPack::verify(&staged).unwrap();
        assert_eq!(verified.header.entry_count, 1);
        let opened = AcepPack::open(&staged, true).unwrap();
        assert!(
            opened
                .blocking_result(&hash_host("example.com"))
                .unwrap()
                .is_blocked()
        );
    }

    #[test]
    fn stage_backup_archive_rejects_traversal_entries() {
        let temp = tempfile::tempdir().unwrap();
        for evil_name in [
            "../evil.acep",
            "sub/../../evil.acep",
            "C:/evil.acep",
            "\\evil.acep",
        ] {
            let archive = temp.path().join("evil.zip");
            std::fs::write(&archive, zip_file_bytes(evil_name, b"x")).unwrap();
            let staging = temp.path().join("staging");
            let result = stage_backup_archive(&archive, &staging);
            assert!(result.is_err(), "entry {evil_name:?} must be rejected");
            assert!(
                !temp.path().parent().unwrap().join("evil.acep").exists(),
                "no file may escape the staging root"
            );
        }
    }

    #[test]
    fn stage_backup_archive_rejects_multiple_acep_entries() {
        use std::io::Write;
        let temp = tempfile::tempdir().unwrap();
        let archive = temp.path().join("multi.zip");
        let cursor = std::io::Cursor::new(Vec::new());
        let mut writer = zip::ZipWriter::new(cursor);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for name in ["a.acep", "b.acep"] {
            writer.start_file(name, options).unwrap();
            writer.write_all(b"x").unwrap();
        }
        std::fs::write(&archive, writer.finish().unwrap().into_inner()).unwrap();

        let staging = temp.path().join("staging");
        assert!(stage_backup_archive(&archive, &staging).is_err());
    }

    #[test]
    fn restore_from_backup_failure_preserves_the_previous_pack() {
        let temp = tempfile::tempdir().unwrap();
        let pack_dir = temp.path().join("pack");
        let pack_path = pack_dir.join(PACK_FILE_NAME);
        make_valid_pack_file(&pack_path, &["old.example.com"]);

        let mut pack = test_pack(&pack_dir);
        assert!(pack_contains(&pack, "old.example.com"));

        // (a) An archive with no pack entry must fail cleanly.
        let no_pack = temp.path().join("no-pack.zip");
        std::fs::write(&no_pack, zip_file_bytes("readme.txt", b"not a pack")).unwrap();
        assert!(pack.restore_from_backup(no_pack).is_err());
        assert!(
            pack_contains(&pack, "old.example.com"),
            "previous pack must survive a missing-pack archive"
        );

        // (b) An archive whose pack file is corrupt must fail cleanly.
        let corrupt = temp.path().join("corrupt.zip");
        std::fs::write(&corrupt, zip_file_bytes(PACK_FILE_NAME, b"not an acep file")).unwrap();
        assert!(pack.restore_from_backup(corrupt).is_err());
        assert!(
            pack_contains(&pack, "old.example.com"),
            "previous pack must survive a corrupt archive"
        );

        // (c) An archive with an empty pack must fail cleanly.
        let empty_pack = temp.path().join("empty.acep");
        make_valid_pack_file(&empty_pack, &[]);
        let empty = temp.path().join("empty.zip");
        std::fs::write(
            &empty,
            zip_file_bytes(PACK_FILE_NAME, &std::fs::read(&empty_pack).unwrap()),
        )
        .unwrap();
        assert!(pack.restore_from_backup(empty).is_err());
        assert!(
            pack_contains(&pack, "old.example.com"),
            "previous pack must survive an empty archive"
        );
    }

    #[test]
    fn restore_from_backup_swaps_in_the_new_pack() {
        let temp = tempfile::tempdir().unwrap();
        let pack_dir = temp.path().join("pack");
        let pack_path = pack_dir.join(PACK_FILE_NAME);
        make_valid_pack_file(&pack_path, &["old.example.com"]);

        let mut pack = test_pack(&pack_dir);
        assert!(pack_contains(&pack, "old.example.com"));

        let new_pack = temp.path().join("new.acep");
        make_valid_pack_file(&new_pack, &["new.example.com"]);
        let archive = temp.path().join("new.zip");
        std::fs::write(
            &archive,
            zip_file_bytes(PACK_FILE_NAME, &std::fs::read(&new_pack).unwrap()),
        )
        .unwrap();

        pack.restore_from_backup(archive).unwrap();
        assert!(pack_contains(&pack, "new.example.com"));
        assert!(!pack_contains(&pack, "old.example.com"));

        let leftovers: Vec<String> = std::fs::read_dir(temp.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .filter(|name| name.contains("staging") || name.contains(".old-"))
            .collect();
        assert!(leftovers.is_empty(), "staging/old dirs must be cleaned up");
    }

    #[test]
    fn failed_initial_install_staged_pack_leaves_unsynced_pack_unsynced() {
        let temp = tempfile::tempdir().unwrap();
        let pack_dir = temp.path().join("fresh-pack");
        let id = SitePackId::try_new("fresh-pack").unwrap();
        let mut pack = SitePack::from_unsynced(
            id,
            None,
            "Fresh Pack".to_string(),
            None,
            true,
            None,
            None,
            &pack_dir,
            Vec::new(),
            None,
        );
        assert!(!pack.is_synced());

        // Staging dir contains a corrupt `pack.acep` so `verify_live` / `reload_pack` fails.
        let corrupt_stage = temp.path().join(".fresh-pack.staging-corrupt");
        std::fs::create_dir_all(&corrupt_stage).unwrap();
        std::fs::write(corrupt_stage.join(PACK_FILE_NAME), b"not a valid acep file").unwrap();

        assert!(pack.install_staged_pack(&corrupt_stage).is_err());
        assert!(
            !pack.is_synced(),
            "failed initial activation must keep the pack unsynced"
        );
        assert!(
            !pack_dir.join(PACK_FILE_NAME).exists(),
            "failed initial activation must not create an empty pack.acep"
        );
    }
}
