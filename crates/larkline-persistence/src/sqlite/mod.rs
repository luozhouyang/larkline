//! SQLite persistence adapter for durable runtime state.
//!
//! Phase 8 introduces SQLite for turns, events, pending interactions, outbox
//! entries and structured session/workspace/conversation aggregates while
//! keeping the existing file-backed stores untouched and usable.
//!
//! ## Schema and migrations
//!
//! Tables match plan section 15.2. [`SqliteStore::open`] applies pending
//! migrations recorded in `schema_migrations` and enables WAL + foreign keys.
//! [`SqliteStore::open_in_memory`] creates a migrated in-memory database for
//! tests.
//!
//! ## Legacy migration and rollback
//!
//! [`legacy`] provides a dry-run + transactional import helper for legacy
//! file-backed state (profiles, workspaces, sessions, agent sessions). It only
//! *reads* the legacy files:
//!
//! * **Rollback**: because legacy `config.json`, `sessions.json` and
//!   `workspaces.json` are never modified or deleted, rolling back means
//!   pointing Larkline at the file-backed stores again (or discarding the new
//!   SQLite database file). No restore step is required.
//! * **Secrets**: profile `config_json` is scrubbed before storage. Literal
//!   secret values are never written to SQLite; the encrypted keystore remains
//!   the source of truth. Keystore references (`SecretRef`) are preserved.

use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use rusqlite::Connection;

use crate::error::{CoreError, Result};

mod codec;
mod repositories;
mod schema;

pub mod legacy;
mod maintenance;

#[cfg(test)]
mod tests;

pub use legacy::{
    LegacyImportPlan, LegacyImportReport, LegacyImportValidation, import_legacy_state,
    plan_legacy_import, validate_legacy_import,
};
pub use repositories::{
    AuditedInteractionResolution, InteractionOperation, OutboxOperation, ProfileRecord,
    StoreDiagnostics,
};
pub use schema::{
    CURRENT_SCHEMA_VERSION, REQUIRED_TABLES, SchemaValidation, validate as validate_connection,
};

/// Thread-safe handle to a migrated SQLite database.
///
/// The underlying `rusqlite::Connection` is guarded by a mutex: repository
/// methods are async but run the short synchronous query under the lock and
/// never hold it across an `.await`.
#[derive(Clone)]
pub struct SqliteStore {
    conn: Arc<Mutex<Connection>>,
}

impl SqliteStore {
    /// Open (creating parent directories and database if needed) and migrate a
    /// file-backed database. Enables WAL, foreign keys and a busy timeout.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|err| CoreError::io(parent, err))?;
        }
        let conn = Connection::open(path)
            .map_err(|err| CoreError::Message(format!("sqlite open {}: {err}", path.display())))?;
        Self::from_connection(conn)
    }

    /// Create and migrate an in-memory database for tests.
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()
            .map_err(|err| CoreError::Message(format!("sqlite open in memory: {err}")))?;
        Self::from_connection(conn)
    }

    fn from_connection(conn: Connection) -> Result<Self> {
        configure_connection(&conn)?;
        let store = Self {
            conn: Arc::new(Mutex::new(conn)),
        };
        store.migrate()?;
        Ok(store)
    }

    /// Synchronous dry-run preview for CLI doctor checks.
    pub fn cleanup_preview(
        &self,
        session_cutoff: Option<chrono::DateTime<chrono::Utc>>,
        outbox_cutoff: Option<chrono::DateTime<chrono::Utc>>,
        inbound_cutoff: Option<chrono::DateTime<chrono::Utc>>,
        operations_cutoff: Option<chrono::DateTime<chrono::Utc>>,
        delete_audit: bool,
    ) -> std::result::Result<
        larkline_contract::ports::durable::CleanupReport,
        larkline_contract::ports::repositories::RepositoryError,
    > {
        let mut conn = self.lock_conn();
        maintenance::cleanup_before(
            &mut conn,
            session_cutoff,
            outbox_cutoff,
            inbound_cutoff,
            operations_cutoff,
            delete_audit,
            true,
        )
    }

    /// Apply any pending schema migrations. Safe to call repeatedly.
    pub fn migrate(&self) -> Result<()> {
        let mut conn = self.lock_conn();
        schema::migrate(&mut conn).map_err(sqlite_core_err)?;
        Ok(())
    }

    /// Highest applied migration version (0 for an unmigrated database).
    pub fn schema_version(&self) -> Result<i64> {
        let conn = self.lock_conn();
        schema::version(&conn).map_err(sqlite_core_err)
    }

    /// The schema version this build targets.
    pub fn current_schema_version() -> i64 {
        schema::CURRENT_SCHEMA_VERSION
    }

    /// Verify schema version and required tables.
    pub fn validate_schema(&self) -> Result<SchemaValidation> {
        let conn = self.lock_conn();
        schema::validate(&conn).map_err(sqlite_core_err)
    }

    /// Verify schema version and required tables, returning an error when the
    /// database is not at the expected version or misses a table.
    pub fn require_valid_schema(&self) -> Result<()> {
        let validation = self.validate_schema()?;
        if validation.is_ok() {
            return Ok(());
        }
        Err(CoreError::Message(format!(
            "sqlite schema validation failed: version {}/{}, missing tables: {:?}, missing indexes: {:?}",
            validation.version,
            validation.expected_version,
            validation.missing_tables,
            validation.missing_indexes
        )))
    }

    /// Read-only synchronous diagnostics for `larkline doctor`: schema
    /// version/last migration plus pending/retry/sending outbox counts,
    /// non-terminal interactions and unknown turns.
    pub fn diagnostics(&self) -> Result<StoreDiagnostics> {
        let conn = self.lock_conn();
        repositories::store_diagnostics(&conn).map_err(sqlite_core_err)
    }

    pub(crate) fn lock_conn(&self) -> MutexGuard<'_, Connection> {
        self.conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Execute a blocking SQLite operation on Tokio's blocking thread pool so
    /// async worker threads never stall on `std::sync::Mutex` contention,
    /// `busy_timeout`, disk I/O, or maintenance scans.
    pub(crate) async fn run_blocking<T, F>(
        &self,
        op: F,
    ) -> std::result::Result<T, larkline_contract::ports::repositories::RepositoryError>
    where
        T: Send + 'static,
        F: FnOnce(
                &mut Connection,
            ) -> std::result::Result<
                T,
                larkline_contract::ports::repositories::RepositoryError,
            > + Send
            + 'static,
    {
        let conn = Arc::clone(&self.conn);
        tokio::task::spawn_blocking(move || {
            let mut guard = conn.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            op(&mut guard)
        })
        .await
        .map_err(|err| {
            larkline_contract::ports::repositories::RepositoryError::new(format!(
                "sqlite blocking task failed: {err}"
            ))
        })?
    }
}

fn configure_connection(conn: &Connection) -> Result<()> {
    conn.busy_timeout(Duration::from_secs(5))
        .map_err(sqlite_core_err)?;
    // `journal_mode` returns a row; in-memory databases report "memory" but
    // still succeed. Foreign keys are per-connection.
    let _mode: String = conn
        .query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))
        .map_err(sqlite_core_err)?;
    conn.execute_batch("PRAGMA foreign_keys = ON; PRAGMA synchronous = NORMAL;")
        .map_err(sqlite_core_err)?;
    Ok(())
}

fn sqlite_core_err(error: impl std::fmt::Display) -> CoreError {
    CoreError::Message(format!("sqlite: {error}"))
}
