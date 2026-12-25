//! Shared Diesel connection pool setup, not a shared persistence model.
//!
//! Main engine and per-site-pack databases keep independent migrations and
//! repository methods. Only the identical pool/initial migration plumbing lives here.

use diesel::connection::{Connection, SimpleConnection};
use diesel::prelude::SqliteConnection;
use diesel::r2d2::{ConnectionManager, CustomizeConnection, Pool};
use diesel_migrations::{EmbeddedMigrations, MigrationHarness};
use scheduled_thread_pool::ScheduledThreadPool;
use std::{
    path::Path,
    sync::{Arc, OnceLock},
    time::Duration,
};

use super::DBError;

static SQLITE_WORKERS: OnceLock<Arc<ScheduledThreadPool>> = OnceLock::new();

#[derive(Debug, Clone, Copy)]
pub enum PoolProfile {
    /// Main engine SQLite database: enforces foreign keys (required for
    /// `ON DELETE CASCADE`), uses WAL + NORMAL sync for concurrent readers and
    /// writers, and waits out transient write contention.
    MainEngine,
    /// Live per-pack writable database (used by tooling/staging/tests): waits
    /// briefly on transient contention and caps page cache memory.
    SitePack,
    /// Live per-pack read-only database: enforces `query_only = ON`, in-memory
    /// temp tables, and bounded page cache memory on every pooled connection.
    SitePackReadOnly,
    /// Disposable single-connection staging database for site-pack builds.
    Staging,
}

#[derive(Debug, Clone, Copy)]
struct SqliteConnectionCustomizer {
    profile: PoolProfile,
}

impl CustomizeConnection<SqliteConnection, diesel::r2d2::Error> for SqliteConnectionCustomizer {
    fn on_acquire(&self, conn: &mut SqliteConnection) -> Result<(), diesel::r2d2::Error> {
        match self.profile {
            PoolProfile::MainEngine => {
                conn.batch_execute(
                    "PRAGMA busy_timeout = 5000; PRAGMA foreign_keys = ON; PRAGMA synchronous = NORMAL;",
                )
                .map_err(diesel::r2d2::Error::QueryError)?;
            }
            PoolProfile::SitePack => {
                conn.batch_execute(
                    "PRAGMA busy_timeout = 2000; PRAGMA temp_store = MEMORY; PRAGMA cache_size = -2000;",
                )
                .map_err(diesel::r2d2::Error::QueryError)?;
            }
            PoolProfile::SitePackReadOnly => {
                conn.batch_execute(
                    "PRAGMA busy_timeout = 2000; PRAGMA query_only = ON; PRAGMA temp_store = MEMORY; PRAGMA cache_size = -2000;",
                )
                .map_err(diesel::r2d2::Error::QueryError)?;
            }
            PoolProfile::Staging => {}
        }
        Ok(())
    }
}

pub(crate) fn open_pool(
    path: &Path,
    migrations: EmbeddedMigrations,
) -> Result<Pool<ConnectionManager<SqliteConnection>>, DBError> {
    open_pool_with_profile(path, migrations, None, PoolProfile::MainEngine)
}

/// Restrict staging pools to one connection so connection-local PRAGMAs persist.
pub fn open_pool_with_profile(
    path: &Path,
    migrations: EmbeddedMigrations,
    max_size: Option<u32>,
    profile: PoolProfile,
) -> Result<Pool<ConnectionManager<SqliteConnection>>, DBError> {
    let database_path = path
        .to_str()
        .ok_or_else(|| DBError::DatabaseConnectionError {
            message: "provided database path is not a valid string".to_string(),
        })?;
    let manager = ConnectionManager::<SqliteConnection>::new(database_path);
    // One maintenance worker group for all pools, rather than three threads per site pack.
    let workers = SQLITE_WORKERS
        .get_or_init(|| {
            Arc::new(
                ScheduledThreadPool::builder()
                    .num_threads(3)
                    .thread_name_pattern("ace-sqlite-{}")
                    .build(),
            )
        })
        .clone();
    let mut builder = Pool::builder()
        .thread_pool(workers)
        .connection_customizer(Box::new(SqliteConnectionCustomizer { profile }));
    if let Some(max_size) = max_size {
        // Site-pack and staging pools need no more than one idle connection.
        builder = builder
            .max_size(max_size)
            .min_idle(Some(1))
            .idle_timeout(Some(Duration::from_secs(120)));
    }
    let is_readonly = matches!(profile, PoolProfile::SitePackReadOnly);
    if is_readonly {
        if !path.is_file() {
            return Err(DBError::DatabaseConnectionError {
                message: format!("read-only database does not exist: {}", path.display()),
            });
        }
        // Run pending migrations (if any) on a transient writable connection
        // before opening the read-only live pool where `PRAGMA query_only = ON`
        // is enforced on every acquired connection.
        let mut migrate_conn =
            SqliteConnection::establish(database_path).map_err(|error| {
                DBError::DatabaseConnectionError {
                    message: format!("failed to open database for migration check: {error}"),
                }
            })?;
        migrate_conn
            .batch_execute("PRAGMA busy_timeout = 2000;")
            .map_err(|error| DBError::DatabaseConnectionError {
                message: format!("failed to configure migration connection: {error}"),
            })?;
        migrate_conn
            .run_pending_migrations(migrations)
            .map_err(|error| DBError::MigrationError {
                message: error.to_string(),
            })?;

        return builder
            .build(manager)
            .map_err(|error| DBError::DatabaseConnectionError {
                message: format!("failed to establish connection pool: {error}"),
            });
    }

    let pool = builder
        .build(manager)
        .map_err(|error| DBError::DatabaseConnectionError {
            message: format!("failed to establish connection pool: {error}"),
        })?;

    {
        let mut connection = pool
            .get()
            .map_err(|error| DBError::DatabaseConnectionError {
                message: format!("failed to get connection from pool: {error}"),
            })?;
        if matches!(profile, PoolProfile::MainEngine) {
            // WAL is database-scoped and persisted in the header; set it once at
            // open rather than taking a write lock on every connection acquire.
            connection
                .batch_execute("PRAGMA journal_mode = WAL;")
                .map_err(|error| DBError::DatabaseConnectionError {
                    message: format!("failed to enable WAL mode: {error}"),
                })?;
        }
        connection
            .run_pending_migrations(migrations)
            .map_err(|error| DBError::MigrationError {
                message: error.to_string(),
            })?;
    }

    Ok(pool)
}
