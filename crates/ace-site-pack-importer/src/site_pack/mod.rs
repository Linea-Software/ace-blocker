pub mod importer;
pub use ace_site_packs::site_pack_db;

use ace_core::common::domain_types::{RemoteSitePackId, SitePackVersion};
use ace_core::{BlockingResult, CacheCounters, CacheMetricsSnapshot, UriHash};
use ace_db::error::DBError;
use crate::site_pack::site_pack_db::SitePackDB;
pub use importer::{
    Importer, SitePackCreationStatus, SitePackFormat, SitePackId, SitePackImportError,
    SitePackImportStream, SitePackSource,
};

use std::{
    fs::File,
    path::{Path, PathBuf},
    sync::Mutex,
};
use tracing::warn;
use zip::ZipArchive;

/// Name of the SQLite database file inside a site pack's directory.
const PACK_DB_FILE: &str = "pack.db";
/// Marker file placed next to `pack.db` when a site pack was seeded from an installer bundle.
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
    db_path: PathBuf,
    // None when the pack has never been downloaded/created yet (remote packs).
    // A synchronized pack may release idle SQLite connections without losing
    // its on-disk availability or the decisions already cached in memory.
    db: Mutex<Option<SitePackDB>>,
    db_available: bool,
    // Pack metadata is stable until close/reload; listing must not re-open idle pools.
    cached_entry_count: Mutex<Option<u64>>,
    // Bounded, lazy cache shared by request and tunnel policy lookups.
    // It exists because calling the DB for each request may be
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

    pub fn get_db_path(&self) -> &PathBuf {
        &self.db_path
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

    // Constructor with explicit fields; a builder would add boilerplate for
    // no current benefit.
    #[expect(clippy::too_many_arguments)]
    pub fn from(
        id: SitePackId,
        remote_id: Option<RemoteSitePackId>,
        name: String,
        description: Option<String>,
        requires_pro: bool,
        version: Option<SitePackVersion>,
        icon: Option<String>,
        db_path: &Path,
        sources: Vec<SitePackSource>,
        last_updated_at: Option<chrono::DateTime<chrono::Local>>,
    ) -> Result<SitePack, DBError> {
        // Local packs created via `from` get an empty database created eagerly
        // and then reopened read-only for live enforcement. Existing databases
        // always open read-only. Remote packs only get one once downloaded.
        let file_path = db_path.join(PACK_DB_FILE);
        let db = if file_path.is_file() {
            Some(SitePackDB::from_readonly(&file_path)?)
        } else if remote_id.is_none() {
            // Initialize schema on a writable handle, then switch to read-only.
            drop(SitePackDB::from(&file_path)?);
            Some(SitePackDB::from_readonly(&file_path)?)
        } else {
            None
        };

        let cached_entry_count = db
            .as_ref()
            .and_then(|opened| opened.get_entry_count().ok())
            .and_then(|count| u64::try_from(count).ok());

        Ok(SitePack {
            id,
            remote_id,
            name,
            description,
            requires_pro,
            version,
            icon,
            db_path: db_path.to_path_buf(),
            db_available: db.is_some(),
            db: Mutex::new(db),
            cached_entry_count: Mutex::new(cached_entry_count),
            membership_cache: moka::sync::Cache::builder()
                .max_capacity(ace_core::constants::SITE_PACK_MEMBERSHIP_CACHE_MAX_SIZE)
                .build(),
            cache_counters: CacheCounters::default(),
            sources,
            last_updated_at,
        })
    }

    /// Reopens a persisted site pack without ever creating an empty `pack.db`.
    ///
    /// If a persisted local pack's `pack.db` is missing on restart, it logs an
    /// explicit error and stays unsynced (`db_available = false`) rather than
    /// silently fabricating an empty database.
    #[expect(clippy::too_many_arguments)]
    pub fn from_existing(
        id: SitePackId,
        remote_id: Option<RemoteSitePackId>,
        name: String,
        description: Option<String>,
        requires_pro: bool,
        version: Option<SitePackVersion>,
        icon: Option<String>,
        db_path: &Path,
        sources: Vec<SitePackSource>,
        last_updated_at: Option<chrono::DateTime<chrono::Local>>,
    ) -> Result<SitePack, DBError> {
        let file_path = db_path.join(PACK_DB_FILE);
        let db = if file_path.is_file() {
            Some(SitePackDB::from_readonly(&file_path)?)
        } else {
            if remote_id.is_none() {
                tracing::error!(
                    site_pack_id = %id,
                    path = %file_path.display(),
                    "Persisted local site-pack database is missing; keeping pack unsynced without creating an empty database"
                );
            }
            None
        };

        let cached_entry_count = db
            .as_ref()
            .and_then(|opened| opened.get_entry_count().ok())
            .and_then(|count| u64::try_from(count).ok());

        Ok(SitePack {
            id,
            remote_id,
            name,
            description,
            requires_pro,
            version,
            icon,
            db_path: db_path.to_path_buf(),
            db_available: db.is_some(),
            db: Mutex::new(db),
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
    /// `pack.db` file on disk. Used for newly created local packs whose first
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
        db_path: &Path,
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
            db_path: db_path.to_path_buf(),
            db_available: false,
            db: Mutex::new(None),
            cached_entry_count: Mutex::new(None),
            membership_cache: moka::sync::Cache::builder()
                .max_capacity(ace_core::constants::SITE_PACK_MEMBERSHIP_CACHE_MAX_SIZE)
                .build(),
            cache_counters: CacheCounters::default(),
            sources,
            last_updated_at,
        }
    }

    fn pack_db_path(&self) -> PathBuf {
        self.db_path.join(PACK_DB_FILE)
    }

    fn opened_db(&self) -> Result<Option<SitePackDB>, DBError> {
        if !self.db_available {
            return Ok(None);
        }
        let mut guard = self
            .db
            .lock()
            .map_err(|error| DBError::DatabaseConnectionError {
                message: format!("site pack database lock poisoned: {error}"),
            })?;
        if guard.is_none() {
            let path = self.pack_db_path();
            if !path.is_file() {
                return Err(DBError::DatabaseConnectionError {
                    message: format!("site pack database disappeared: {}", path.display()),
                });
            }
            *guard = Some(SitePackDB::from_readonly(&path)?);
        }
        Ok(guard.clone())
    }

    /// Release connections, not persisted coverage or cached decisions.
    pub fn release_idle_db(&self) -> Result<(), DBError> {
        let mut guard = self
            .db
            .lock()
            .map_err(|error| DBError::DatabaseConnectionError {
                message: format!("site pack database lock poisoned: {error}"),
            })?;
        *guard = None;
        Ok(())
    }

    /// Validate that an existing pack opens before attaching it to live policy.
    pub fn ensure_db_open(&self) -> Result<(), DBError> {
        self.opened_db().map(|_| ())
    }

    /// Returns a cached membership decision without touching SQLite or opening
    /// an idle pool. Returns `None` on a cache miss when `db_available` is true.
    pub fn peek_blocking_result(&self, host: &str) -> Option<BlockingResult> {
        if !self.db_available {
            return Some(BlockingResult::NotBlocked);
        }
        let uri_hash = site_pack_db::hash_host(host);
        self.membership_cache.get(&uri_hash)
    }

    /// Returns a real database error rather than conflating it with a rule miss.
    /// Callers can decide the appropriate enforcement/error policy.
    pub fn try_blocking_result(&self, host: &str) -> Result<BlockingResult, DBError> {
        if !self.db_available {
            // A never-downloaded pack has no policy entries yet.
            return Ok(BlockingResult::NotBlocked);
        }
        let uri_hash = site_pack_db::hash_host(host);
        let mut executed = false;
        // Single moka lookup: cache successful hits and misses only, never transient DB failures.
        let result = self.membership_cache.try_get_with(uri_hash, || {
            executed = true;
            let Some(db) = self.opened_db()? else {
                return Ok(BlockingResult::NotBlocked);
            };
            db.blocking_result(&uri_hash)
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

    /// Approved AE-04 fail-open policy: a DB error is observable but does not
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
        let Some(db) = self.opened_db()? else {
            // A never-downloaded pack has zero entries, not a failed lookup.
            return Ok(0);
        };
        let count =
            u64::try_from(db.get_entry_count()?).map_err(|error| DBError::DataFetchError {
                table: "pack_meta".to_string(),
                message: format!("negative site-pack entry count: {error}"),
            })?;
        *count_guard = Some(count);
        Ok(count)
    }

    /// Synced indicates available on-disk rules, even when idle connections
    /// have been released. An undownloaded remote pack remains unsynced.
    pub fn is_synced(&self) -> bool {
        self.db_available
    }

    pub fn close_db(&mut self) {
        self.db_available = false;
        *self
            .cached_entry_count
            .get_mut()
            .unwrap_or_else(|poison| poison.into_inner()) = None;
        *self
            .db
            .get_mut()
            .unwrap_or_else(|poison| poison.into_inner()) = None;
        self.membership_cache.invalidate_all();
    }

    /// Reopens the database from disk.
    pub fn reload_db(&mut self) -> Result<(), String> {
        let db = SitePackDB::from_readonly(&self.pack_db_path()).map_err(|error| error.to_string())?;
        let entry_count = db
            .get_entry_count()
            .ok()
            .and_then(|count| u64::try_from(count).ok());
        *self
            .cached_entry_count
            .get_mut()
            .unwrap_or_else(|poison| poison.into_inner()) = entry_count;
        *self
            .db
            .get_mut()
            .unwrap_or_else(|poison| poison.into_inner()) = Some(db);
        self.db_available = true;
        self.membership_cache.invalidate_all();
        Ok(())
    }

    /// Restores the pack from a zip archive containing the SQLite database
    /// file (error.g. the archives produced by the `gen-site-packs` tool).
    ///
    /// The archive is first staged into a sibling directory and validated;
    /// only then is the live directory swapped atomically. A failed,
    /// cancelled, or malicious restore can never truncate or empty the live
    /// pack database — the previous pack stays in place (and stays usable:
    /// the live DB is only closed immediately before the swap and re-opened
    /// on every failure path).
    /// Extracts and validates a backup archive into a sibling staging directory
    /// beside `live_db_path` without touching the live pack or holding any lock.
    ///
    /// On failure, the staging directory is cleaned up before returning `Err`.
    /// On success, the caller owns the returned staging directory and should
    /// activate it via [`Self::install_staged_db`].
    pub fn stage_and_validate_backup(
        archive_path: &Path,
        live_db_path: &Path,
        pack_id: &SitePackId,
    ) -> Result<PathBuf, SitePackImportError> {
        let parent = live_db_path
            .parent()
            .ok_or_else(|| SitePackImportError::BackupFailure {
                message: "site pack has no parent directory".to_string(),
            })?
            .to_path_buf();

        let unique = uuid::Uuid::new_v4();
        let staging_dir = parent.join(format!(".{pack_id}.staging-{unique}"));

        // Stage + validate while the live DB is still open, so a rejected
        // archive never disturbs the running pack. `SitePackDB::from` alone
        // is not enough — it would create a fresh empty schema for a
        // missing/corrupt file.
        let staged_db_path = match stage_backup_archive(archive_path, &staging_dir) {
            Ok(path) => path,
            Err(error) => {
                let _ = std::fs::remove_dir_all(&staging_dir);
                return Err(error);
            }
        };
        let staged_db = match SitePackDB::from(&staged_db_path) {
            Ok(db) => db,
            Err(error) => {
                let _ = std::fs::remove_dir_all(&staging_dir);
                return Err(backup_error(error));
            }
        };
        let entry_count = staged_db
            .get_entry_count()
            .map(i64::from)
            .or_else(|_| staged_db.count_entries());
        drop(staged_db);
        match entry_count {
            Ok(count) if count <= 0 => {
                let _ = std::fs::remove_dir_all(&staging_dir);
                return Err(SitePackImportError::BackupFailure {
                    message: "backup archive contains an empty site list database".to_string(),
                });
            }
            Ok(_) => Ok(staging_dir),
            Err(error) => {
                let _ = std::fs::remove_dir_all(&staging_dir);
                Err(backup_error(error))
            }
        }
    }

    pub fn restore_from_backup(
        &mut self,
        archive_path: PathBuf,
    ) -> Result<(), SitePackImportError> {
        let staging_dir = Self::stage_and_validate_backup(&archive_path, &self.db_path, &self.id)?;
        let result = self.install_staged_db(&staging_dir);
        if result.is_err() {
            let _ = std::fs::remove_dir_all(&staging_dir);
        }
        result
    }

    /// Activates a completed database built beside the live pack.
    /// The caller removes the staging directory on failure or cancellation.
    pub fn install_staged_db(
        &mut self,
        staging_dir: &Path,
    ) -> Result<(), SitePackImportError> {
        let parent = self
            .db_path
            .parent()
            .ok_or_else(|| backup_error("missing pack parent"))?;
        let old_dir = parent.join(format!(".{}.old-{}", self.id, uuid::Uuid::new_v4()));
        let live_dir = self.db_path.clone();

        // Rollback-capable swap: live dir -> old dir, staging dir -> live dir. On any
        // failure the old dir is renamed back so the previous pack survives.
        self.close_db();
        if let Err(error) = swap_pack_directory(&live_dir, staging_dir, &old_dir, || {
            self.reload_db()
        }) {
            // Only reopen a previous live database if one still exists on disk;
            // an unsynced pack whose initial activation failed must stay unsynced
            // rather than having `reload_db()` create an empty `pack.db`.
            if self.pack_db_path().is_file() {
                let _ = self.reload_db();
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
        self.sources.retain(|s| s.id != *source_id);
    }

    pub fn set_last_updated_at(&mut self, last_updated_at: chrono::DateTime<chrono::Local>) {
        self.last_updated_at = Some(last_updated_at);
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
        return Err(format!("failed to activate the staged pack directory: {error}"));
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
            "failed to delete superseded site list database at {}: {}",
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
const MAX_BACKUP_ARCHIVE_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Validates the entries of a site-pack backup archive and extracts the
/// SQLite database file (a single `*.db` file at the archive root) into
/// `staging_dir` as `pack.db`.
///
/// Entries with absolute paths, `..` segments, drive prefixes, or
/// backslashes are rejected outright (defense in depth against malicious
/// archives — see also `file_download::extract_zip_safely`), and the
/// extracted size is capped. Returns the path of the staged database file.
pub fn stage_backup_archive(
    archive_path: &Path,
    staging_dir: &Path,
) -> Result<PathBuf, SitePackImportError> {
    let archive_file = File::open(archive_path).map_err(backup_error)?;
    let mut archive = ZipArchive::new(archive_file).map_err(backup_error)?;

    std::fs::create_dir_all(staging_dir).map_err(backup_error)?;

    let mut staged_db_path: Option<PathBuf> = None;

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

        // Only a single `*.db` file at the archive root is consumed; anything
        // else (READMEs, `__MACOSX` junk) is ignored.
        if !raw_name.contains('/') && raw_name.ends_with(".db") {
            if staged_db_path.is_some() {
                return Err(SitePackImportError::BackupFailure {
                    message: "backup archive contains multiple database files".to_string(),
                });
            }
            if entry.size() > MAX_BACKUP_ARCHIVE_BYTES {
                return Err(SitePackImportError::BackupFailure {
                    message: format!(
                        "backup archive database exceeds the {MAX_BACKUP_ARCHIVE_BYTES}-byte limit"
                    ),
                });
            }

            let target = staging_dir.join(PACK_DB_FILE);
            let mut db_file = File::create(&target).map_err(backup_error)?;
            std::io::copy(&mut entry, &mut db_file).map_err(backup_error)?;
            staged_db_path = Some(target);
        }
    }

    staged_db_path.ok_or_else(|| SitePackImportError::BackupFailure {
        message: "no database file found in the backup archive".to_string(),
    })
}

impl TryFrom<&SitePack> for ace_engine_protocol::schemas::SitePackSchema {
    type Error = DBError;

    fn try_from(pack: &SitePack) -> Result<Self, Self::Error> {
        let is_bundled = pack.get_db_path().join(BUNDLED_MARKER_FILE).is_file();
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
            version: pack.get_version().map(|v| v.to_string()),
            is_locked: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::site_pack::site_pack_db::{NewPackMetaModel, hash_host};
    use chrono::Utc;

    fn make_valid_pack_db(db_path: &Path, hosts: &[&str]) {
        let db = SitePackDB::from(db_path).expect("create pack db");
        let hashes: Vec<UriHash> = hosts.iter().map(|host| hash_host(host)).collect();
        db.insert_entries(&hashes).unwrap();
        db.insert_pack_meta(NewPackMetaModel {
            id: "test".to_string(),
            format_version: "1.0".to_string(),
            name: None,
            entry_count: hosts.len() as i32,
            built_at: Utc::now().to_rfc3339(),
        })
        .unwrap();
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
                    .compression_method(zip::CompressionMethod::Stored),
            )
            .unwrap();
        writer.write_all(contents).unwrap();
        writer.finish().unwrap().into_inner()
    }

    fn test_pack(db_path: &Path) -> SitePack {
        SitePack::from(
            SitePackId::try_new("test-pack").unwrap(),
            None,
            "Test".to_string(),
            None,
            false,
            None,
            None,
            db_path,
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
        assert!(!dir.path().join("pack.db").exists());
    }

    #[test]
    fn existing_corrupt_site_pack_database_fails_to_load_explicitly() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("pack.db"), b"not a SQLite database").unwrap();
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
        make_valid_pack_db(&temp.path().join("pack.db"), &["known.example"]);
        let pack = test_pack(temp.path());

        assert!(pack.is_synced());
        assert!(pack.blocking_result("known.example").is_blocked());
        pack.membership_cache.run_pending_tasks();
        assert_eq!(pack.membership_cache.entry_count(), 1);

        pack.release_idle_db().unwrap();
        assert!(pack.is_synced());
        assert!(pack.db.lock().unwrap().is_none());

        // Listing and schema serialization read metadata without reopening a pool.
        for _ in 0..3 {
            assert_eq!(pack.get_entry_count().unwrap(), 1);
            assert!(pack.db.lock().unwrap().is_none());
        }

        assert!(pack.blocking_result("known.example").is_blocked());
        assert!(
            pack.db.lock().unwrap().is_none(),
            "cache hit must not reopen SQLite"
        );

        assert!(!pack.blocking_result("other.example").is_blocked());
        assert!(
            pack.db.lock().unwrap().is_some(),
            "cache miss must reopen SQLite"
        );
        let metrics = pack.cache_metrics();
        assert_eq!(metrics.hits, 1);
        assert_eq!(metrics.misses, 2);
    }

    #[test]
    #[ignore = "manual microbenchmark; not a CI timing assertion"]
    fn benchmark_site_pack_membership_cache() {
        use std::time::Instant;

        let temp = tempfile::tempdir().unwrap();
        let db = SitePackDB::from(&temp.path().join("pack.db")).unwrap();
        const LOOKUPS: usize = 1_024;
        let hashes: Vec<_> = (0..LOOKUPS)
            .map(|index| site_pack_db::hash_host(&format!("site-{index}.example")))
            .collect();
        db.insert_entries(&hashes).unwrap();
        drop(db);

        let pack = test_pack(temp.path());
        let started = Instant::now();
        for index in 0..LOOKUPS {
            assert!(
                pack.blocking_result(&format!("site-{index}.example"))
                    .is_blocked()
            );
        }
        let uncached = started.elapsed();
        let started = Instant::now();
        for index in 0..LOOKUPS {
            assert!(
                pack.blocking_result(&format!("site-{index}.example"))
                    .is_blocked()
            );
        }
        let cached = started.elapsed();
        let metrics = pack.cache_metrics();
        assert_eq!(
            (metrics.hits, metrics.misses),
            (LOOKUPS as u64, LOOKUPS as u64)
        );
        eprintln!(
            "site-pack membership: {LOOKUPS} SQLite misses in {uncached:?}; {LOOKUPS} cache hits in {cached:?}"
        );
    }

    #[test]
    fn parallel_cold_site_pack_lookups_reuse_one_lazy_pool() {
        let temp = tempfile::tempdir().unwrap();
        make_valid_pack_db(&temp.path().join("pack.db"), &["known.example"]);
        let pack = std::sync::Arc::new(test_pack(temp.path()));
        pack.release_idle_db().unwrap();

        let ready = std::sync::Arc::new(std::sync::Barrier::new(16));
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
        assert!(pack.db.lock().unwrap().is_some());
    }

    fn remove_file_waiting_for_pool_release(path: &Path) {
        // `r2d2` executes `add_connection` and `reap_connections` on the shared
        // `ScheduledThreadPool` (`ace-sqlite-*`). Those workers hold an upgraded
        // `Arc<SharedPool>` and can keep the SQLite handle open briefly after
        // `wait_for_initialization()` returns or `release_idle_db()` drops the
        // pool. On Windows that surfaces as `ERROR_SHARING_VIOLATION` (os error 32).
        const ERROR_SHARING_VIOLATION: i32 = 32;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match std::fs::remove_file(path) {
                Ok(()) => return,
                Err(error)
                    if cfg!(windows)
                        && error.raw_os_error() == Some(ERROR_SHARING_VIOLATION)
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(error) => panic!("failed to remove {}: {error}", path.display()),
            }
        }
    }

    #[test]
    fn missing_idle_database_is_an_error_and_is_never_recreated() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("pack.db");
        make_valid_pack_db(&path, &["known.example"]);
        let pack = test_pack(temp.path());
        pack.release_idle_db().unwrap();

        remove_file_waiting_for_pool_release(&path);
        assert!(pack.try_blocking_result("uncached.example").is_err());
        assert!(!path.exists());
    }

    #[test]
    fn membership_lookup_preserves_database_errors_until_enforcement_boundary() {
        use diesel::RunQueryDsl;

        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("pack.db");
        make_valid_pack_db(&db_path, &["known.example"]);
        let pack = test_pack(temp.path());

        // Invalidate the content schema via a separate writable handle since live
        // site-pack pools enforce `PRAGMA query_only = ON`.
        let writer = SitePackDB::from(&db_path).unwrap();
        let mut conn = writer.get_db_connection().unwrap();
        diesel::sql_query("DROP TABLE entries")
            .execute(&mut conn)
            .unwrap();
        drop(conn);
        drop(writer);

        assert!(pack.try_blocking_result("known.example").is_err());
        assert!(!pack.blocking_result("known.example").is_blocked());
    }

    #[test]
    fn persisted_local_pack_with_missing_db_stays_unsynced_and_is_not_recreated() {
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
        assert!(!temp.path().join("pack.db").exists());
        assert!(!pack.blocking_result("example.com").is_blocked());
    }

    #[test]
    fn new_local_pack_from_creates_initialized_readonly_db() {
        let temp = tempfile::tempdir().unwrap();
        let pack = test_pack(temp.path());

        assert!(pack.is_synced());
        assert!(temp.path().join("pack.db").is_file());
        assert!(
            pack.opened_db()
                .unwrap()
                .unwrap()
                .insert_entries(&[hash_host("blocked.example")])
                .is_err(),
            "live handle for a newly created local pack must enforce query_only"
        );
    }

    #[test]
    fn membership_is_lazy_and_invalidated_on_reload_and_close() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("pack.db");
        make_valid_pack_db(&db_path, &["old.example"]);
        let mut pack = test_pack(temp.path());
        let db = SitePackDB::from(&db_path).unwrap();
        assert!(!pack_contains(&pack, "new.example"));
        db.insert_entries(&[hash_host("new.example")]).unwrap();
        db.insert_entries(&[hash_host("uncached.example")]).unwrap();
        assert!(pack_contains(&pack, "old.example"));
        assert!(
            pack_contains(&pack, "uncached.example"),
            "uncached membership must query SQLite lazily"
        );
        assert!(
            !pack_contains(&pack, "new.example"),
            "negative results must be cached until reload"
        );
        pack.reload_db().unwrap();
        assert!(pack_contains(&pack, "new.example"));

        pack.close_db();
        assert!(!pack_contains(&pack, "old.example"));
        pack.membership_cache.run_pending_tasks();
        assert_eq!(pack.membership_cache.entry_count(), 0);
        pack.reload_db().unwrap();
        assert!(pack_contains(&pack, "old.example"));
        assert!(pack_contains(&pack, "new.example"));
    }

    #[test]
    fn stage_backup_archive_extracts_a_root_db_entry() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("pack.db");
        make_valid_pack_db(&db_path, &["example.com"]);
        let db_bytes = std::fs::read(&db_path).unwrap();
        let archive = temp.path().join("backup.zip");
        std::fs::write(&archive, zip_file_bytes("pack.db", &db_bytes)).unwrap();

        let staging = temp.path().join("staging");
        let staged = stage_backup_archive(&archive, &staging).unwrap();
        assert_eq!(staged, staging.join("pack.db"));

        // The staged database must be openable and non-empty.
        let db = SitePackDB::from(&staged).unwrap();
        assert_eq!(db.count_entries().unwrap(), 1);
        assert!(
            db.blocking_result(&hash_host("example.com"))
                .unwrap()
                .is_blocked()
        );
    }

    #[test]
    fn stage_backup_archive_rejects_traversal_entries() {
        let temp = tempfile::tempdir().unwrap();
        for evil_name in ["../evil.db", "sub/../../evil.db", "C:/evil.db", "\\evil.db"] {
            let archive = temp.path().join("evil.zip");
            std::fs::write(&archive, zip_file_bytes(evil_name, b"x")).unwrap();
            let staging = temp.path().join("staging");
            let result = stage_backup_archive(&archive, &staging);
            assert!(result.is_err(), "entry {evil_name:?} must be rejected");
            assert!(
                !temp.path().parent().unwrap().join("evil.db").exists(),
                "no file may escape the staging root"
            );
        }
    }

    #[test]
    fn stage_backup_archive_rejects_multiple_db_entries() {
        use std::io::Write;
        let temp = tempfile::tempdir().unwrap();
        let archive = temp.path().join("multi.zip");
        let cursor = std::io::Cursor::new(Vec::new());
        let mut writer = zip::ZipWriter::new(cursor);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        for name in ["a.db", "b.db"] {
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
        let db_path = pack_dir.join("pack.db");
        make_valid_pack_db(&db_path, &["old.example.com"]);

        let mut pack = test_pack(&pack_dir);
        assert!(pack_contains(&pack, "old.example.com"));

        // (a) An archive with no database entry must fail cleanly.
        let no_db = temp.path().join("no-db.zip");
        std::fs::write(&no_db, zip_file_bytes("readme.txt", b"not a db")).unwrap();
        assert!(pack.restore_from_backup(no_db).is_err());
        assert!(
            pack_contains(&pack, "old.example.com"),
            "previous pack must survive a missing-db archive"
        );

        // (b) An archive whose database is corrupt must fail cleanly.
        let corrupt = temp.path().join("corrupt.zip");
        std::fs::write(&corrupt, zip_file_bytes("pack.db", b"not a sqlite file")).unwrap();
        assert!(pack.restore_from_backup(corrupt).is_err());
        assert!(
            pack_contains(&pack, "old.example.com"),
            "previous pack must survive a corrupt archive"
        );

        // (c) An archive with an empty database must fail cleanly.
        let empty_db = temp.path().join("empty.db");
        SitePackDB::from(&empty_db).expect("create empty db");
        let empty = temp.path().join("empty.zip");
        std::fs::write(
            &empty,
            zip_file_bytes("pack.db", &std::fs::read(&empty_db).unwrap()),
        )
        .unwrap();
        assert!(pack.restore_from_backup(empty).is_err());
        assert!(
            pack_contains(&pack, "old.example.com"),
            "previous pack must survive an empty archive"
        );
    }

    #[test]
    fn restore_from_backup_swaps_in_the_new_database() {
        let temp = tempfile::tempdir().unwrap();
        let pack_dir = temp.path().join("pack");
        let db_path = pack_dir.join("pack.db");
        make_valid_pack_db(&db_path, &["old.example.com"]);

        let mut pack = test_pack(&pack_dir);
        assert!(pack_contains(&pack, "old.example.com"));

        let new_db = temp.path().join("new.db");
        make_valid_pack_db(&new_db, &["new.example.com"]);
        let archive = temp.path().join("new.zip");
        std::fs::write(
            &archive,
            zip_file_bytes("pack.db", &std::fs::read(&new_db).unwrap()),
        )
        .unwrap();

        pack.restore_from_backup(archive).unwrap();
        assert!(pack_contains(&pack, "new.example.com"));
        assert!(!pack_contains(&pack, "old.example.com"));

        // No staging/old litter may remain.
        let leftovers: Vec<String> = std::fs::read_dir(temp.path())
            .unwrap()
            .filter_map(|error| error.ok())
            .map(|error| error.file_name().to_string_lossy().to_string())
            .filter(|name| name.contains("staging") || name.contains(".old-"))
            .collect();
        assert!(leftovers.is_empty(), "staging/old dirs must be cleaned up");
    }

    #[test]
    fn failed_initial_install_staged_db_leaves_unsynced_pack_unsynced() {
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

        // Staging dir contains a corrupt `pack.db` so `verify_live` / `reload_db` fails.
        let corrupt_stage = temp.path().join(".fresh-pack.staging-corrupt");
        std::fs::create_dir_all(&corrupt_stage).unwrap();
        std::fs::write(corrupt_stage.join("pack.db"), b"not a valid sqlite database").unwrap();

        assert!(pack.install_staged_db(&corrupt_stage).is_err());
        assert!(
            !pack.is_synced(),
            "failed initial activation must keep the pack unsynced"
        );
        assert!(
            !pack_dir.join("pack.db").exists(),
            "failed initial activation must not create an empty pack.db"
        );
    }
}
