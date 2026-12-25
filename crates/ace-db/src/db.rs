pub mod account_repo;
pub mod backup_restore_repo;
pub mod blocked_attempts_repo;
pub mod exceptions_repo;
pub mod lock_repo;
pub mod models;
pub mod network_block_repo;
pub mod network_block_snapshot_repo;
pub mod network_block_to_site_pack_repo;
pub mod proxy_exclusion_repo;
pub mod resistance_mode_repo;
pub mod safe_search_repo;
pub mod schedule_repo;
pub mod script_state_repo;
pub mod settings_repo;
pub mod site_pack_repo;
pub mod site_pack_source_repo;
pub mod error { pub use ace_core::db_error::DBError; }
pub mod sqlite_pool;
pub mod user_defined_rule_repo;

use crate::schema_main_db::network_block_to_site_pack;
use diesel::prelude::*;
use diesel::r2d2::ConnectionManager;
use diesel::r2d2::Pool;
use diesel::r2d2::PooledConnection;
use diesel_migrations::{EmbeddedMigrations, embed_migrations};
use models::*;
use std::{collections::HashMap, path::Path};
// migrations is simply the ace-engine/migrations/ folder from the perspective of cargo
pub const MIGRATIONS: EmbeddedMigrations = embed_migrations!("migrations");

/// Legacy naive timestamps were local wall times. Resolve the civil instant
/// in the policy's initial pinned zone, choosing the *later* instant for a
/// repeated DST hour. A nonexistent local hour conservatively advances to a
/// representable local time (rather than shortening the lock).
fn legacy_deadline_as_absolute(
    raw: &str,
    timezone: chrono_tz::Tz,
) -> Result<Option<String>, DBError> {
    use chrono::{LocalResult, TimeZone};
    if chrono::DateTime::parse_from_rfc3339(raw).is_ok() {
        return Ok(None);
    }
    let civil =
        chrono::NaiveDateTime::parse_from_str(raw, ace_core::common::constants::DATETIME_FORMAT)
            .map_err(|error| DBError::MigrationError {
                message: format!("Invalid legacy lock date {raw:?}: {error}"),
            })?;
    let choose_latest = |date| match timezone.from_local_datetime(&date) {
        LocalResult::Single(instant) => Some(instant),
        LocalResult::Ambiguous(first, second) => Some(first.max(second)),
        LocalResult::None => None,
    };
    let instant = choose_latest(civil)
        .or_else(|| choose_latest(civil + chrono::Duration::hours(3)))
        .or_else(|| choose_latest(civil + chrono::Duration::days(2)))
        .ok_or_else(|| DBError::MigrationError {
            message: format!("Unrepresentable legacy lock deadline {raw:?} in {timezone}"),
        })?;
    Ok(Some(instant.to_rfc3339()))
}

pub struct EngineDB {
    db_pool: Pool<ConnectionManager<SqliteConnection>>,
}

pub use error::DBError;

impl EngineDB {
    /// Executes a synchronous SQLite closure on Tokio's blocking thread pool so
    /// async API/manager paths do not stall network I/O worker threads.
    pub async fn run<F, T>(self: &std::sync::Arc<Self>, operation: F) -> Result<T, DBError>
    where
        F: FnOnce(&EngineDB) -> Result<T, DBError> + Send + 'static,
        T: Send + 'static,
    {
        let db = std::sync::Arc::clone(self);
        tokio::task::spawn_blocking(move || operation(&db))
            .await
            .map_err(|error| DBError::DatabaseConnectionError {
                message: format!("database worker task failed: {error}"),
            })?
    }

    pub fn from(db_path: &Path) -> Result<EngineDB, DBError> {
        let pool = sqlite_pool::open_pool(db_path, MIGRATIONS)?;
        let db = EngineDB { db_pool: pool };
        let system_zone = ace_core::common::schedule::system_timezone();
        db.pin_legacy_schedule_timezone(system_zone.name())?;
        db.pin_legacy_timed_lock_deadlines(system_zone)?;
        Ok(db)
    }

    /// Capture the install-time IANA zone for policies written before the
    /// timezone column existed, before a manager can load those rows.
    /// Conditional UPDATE makes the migration idempotent and leaves existing
    /// pinned zones unchanged on later reboots / Windows timezone changes.
    #[doc(hidden)]
    pub fn pin_legacy_schedule_timezone(&self, tz: &str) -> Result<(), DBError> {
        use crate::schema_main_db::network_blocks::dsl::{network_blocks, schedule_timezone};
        let mut connection = self.get_db_connection()?;
        diesel::update(network_blocks.filter(schedule_timezone.eq("__legacy_system_timezone__")))
            .set(schedule_timezone.eq(tz))
            .execute(&mut connection)
            .map_err(|error| DBError::MigrationError {
                message: format!("Could not pin legacy schedule IANA timezone: {error}"),
            })?;
        Ok(())
    }

    /// Normalize older timezone-less lock timestamps exactly once, while
    /// preserving the original civil zone captured during this upgrade.
    /// All subsequent loads use RFC3339 absolute deadlines, so a Windows
    /// timezone change cannot make an existing legacy lock expire earlier.
    #[doc(hidden)]
    pub fn pin_legacy_timed_lock_deadlines(&self, fallback_zone: chrono_tz::Tz) -> Result<(), DBError> {
        use crate::schema_main_db::{
            network_block_locks as locks, network_blocks as blocks,
            resistance_mode_settings as resistance,
        };
        let mut connection = self.get_db_connection()?;
        let rows: Vec<(String, Option<String>, String)> = locks::table
            .inner_join(blocks::table)
            .select((
                locks::network_block_id,
                locks::lock_end,
                blocks::schedule_timezone,
            ))
            .load(&mut connection)
            .map_err(|error| DBError::MigrationError {
                message: format!("Could not read legacy lock dates: {error}"),
            })?;
        for (id, raw, name) in rows {
            let Some(raw) = raw else {
                continue;
            };
            let zone = name
                .parse::<chrono_tz::Tz>()
                .map_err(|error| DBError::MigrationError {
                    message: format!("Invalid pinned timezone {name}: {error}"),
                })?;
            if let Some(absolute) = legacy_deadline_as_absolute(&raw, zone)? {
                diesel::update(locks::table.find(&id))
                    .set(locks::lock_end.eq(absolute))
                    .execute(&mut connection)
                    .map_err(|error| DBError::MigrationError {
                        message: format!("Could not normalize legacy network lock {id}: {error}"),
                    })?;
            }
        }

        let mode = resistance::table
            .select(resistance::lock_end)
            .first::<Option<String>>(&mut connection)
            .optional()
            .map_err(|error| DBError::MigrationError {
                message: format!("Could not read legacy Resistance Mode lock: {error}"),
            })?;
        if let Some(Some(raw)) = mode {
            if let Some(absolute) = legacy_deadline_as_absolute(&raw, fallback_zone)? {
                diesel::update(resistance::table)
                    .set(resistance::lock_end.eq(absolute))
                    .execute(&mut connection)
                    .map_err(|error| DBError::MigrationError {
                        message: format!(
                            "Could not normalize legacy Resistance Mode lock: {error}"
                        ),
                    })?;
            }
        }
        Ok(())
    }

    pub fn get_db_connection(
        &self,
    ) -> Result<PooledConnection<ConnectionManager<SqliteConnection>>, DBError> {
        let conn = self
            .db_pool
            .get()
            .map_err(|error| DBError::DatabaseConnectionError {
                message: format!("failed to get connection from pool: {}", error),
            })?;

        Ok(conn)
    }

    pub fn get_network_blocks_to_site_packs(
        &self,
    ) -> Result<HashMap<String, Vec<String>>, DBError> {
        let mut conn = self.get_db_connection()?;

        let join_pairs: Vec<NetworkBlockToSitePackModel> = network_block_to_site_pack::table
            .select((
                network_block_to_site_pack::network_block_id,
                network_block_to_site_pack::site_pack_id,
            ))
            .load::<NetworkBlockToSitePackModel>(&mut conn)
            .map_err(|error| DBError::DataFetchError {
                table: "network_block_to_site_pack".to_string(),
                message: format!(
                    "Failed to load network blocks connections to site packs: {}",
                    error
                ),
            })?;

        let mut mapping = HashMap::<String, Vec<String>>::new();
        for pair in join_pairs {
            mapping
                .entry(pair.network_block_id)
                .or_default()
                .push(pair.site_pack_id);
        }

        Ok(mapping)
    }
}

