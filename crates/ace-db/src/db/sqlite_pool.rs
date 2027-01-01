//! Main engine Diesel SQLite connection pool setup.

use diesel::connection::SimpleConnection;
use diesel::prelude::SqliteConnection;
use diesel::r2d2::{ConnectionManager, CustomizeConnection, Pool};
use diesel_migrations::{EmbeddedMigrations, MigrationHarness};
use scheduled_thread_pool::ScheduledThreadPool;
use std::{
    path::Path,
    sync::{Arc, OnceLock},
};

use super::DBError;

static SQLITE_WORKERS: OnceLock<Arc<ScheduledThreadPool>> = OnceLock::new();

#[derive(Debug, Clone, Copy)]
struct MainEngineConnectionCustomizer;

impl CustomizeConnection<SqliteConnection, diesel::r2d2::Error> for MainEngineConnectionCustomizer {
    fn on_acquire(&self, conn: &mut SqliteConnection) -> Result<(), diesel::r2d2::Error> {
        conn.batch_execute(
            "PRAGMA busy_timeout = 5000; PRAGMA foreign_keys = ON; PRAGMA synchronous = NORMAL;",
        )
        .map_err(diesel::r2d2::Error::QueryError)
    }
}

pub(crate) fn open_pool(
    path: &Path,
    migrations: EmbeddedMigrations,
) -> Result<Pool<ConnectionManager<SqliteConnection>>, DBError> {
    let database_path = path
        .to_str()
        .ok_or_else(|| DBError::DatabaseConnectionError {
            message: "provided database path is not a valid string".to_string(),
        })?;
    let manager = ConnectionManager::<SqliteConnection>::new(database_path);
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

    let pool = Pool::builder()
        .thread_pool(workers)
        .connection_customizer(Box::new(MainEngineConnectionCustomizer))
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
        // WAL is database-scoped and persisted in the header; set it once at
        // open rather than taking a write lock on every connection acquire.
        connection
            .batch_execute("PRAGMA journal_mode = WAL;")
            .map_err(|error| DBError::DatabaseConnectionError {
                message: format!("failed to enable WAL mode: {error}"),
            })?;
        connection
            .run_pending_migrations(migrations)
            .map_err(|error| DBError::MigrationError {
                message: error.to_string(),
            })?;
    }

    Ok(pool)
}
