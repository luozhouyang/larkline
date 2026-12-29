use super::*;

/// Row returned by profile reads. `config` has already had literal secrets
/// removed before storage.
#[derive(Debug, Clone, PartialEq)]
pub struct ProfileRecord {
    pub id: String,
    pub name: String,
    pub config: Value,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Read-only snapshot of durable runtime state for `larkline doctor`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreDiagnostics {
    pub schema_version: i64,
    pub expected_schema_version: i64,
    pub last_migration_version: Option<i64>,
    pub last_migration_description: Option<String>,
    pub outbox_pending: usize,
    pub outbox_retry: usize,
    pub outbox_sending: usize,
    pub outbox_dead_letter: usize,
    pub interactions_pending: usize,
    pub turns_unknown: usize,
    pub oldest_outbox_age_secs: Option<i64>,
    pub oldest_interaction_age_secs: Option<i64>,
    pub unknown_turn_ids: Vec<String>,
    pub unknown_turn_reasons: Vec<String>,
    pub dead_letter_recent: Vec<String>,
    pub database_bytes: u64,
    pub wal_bytes: u64,
    pub page_count: i64,
    pub page_size: i64,
    pub freelist_count: i64,
    pub journal_mode: String,
    pub maintenance_last_at: Option<String>,
    pub maintenance_last_success: Option<bool>,
    pub maintenance_last_summary: Option<String>,
    pub maintenance_lease_owner: Option<String>,
    pub maintenance_lease_until: Option<String>,
    pub maintenance_tasks: Vec<larkline_contract::ports::durable::MaintenanceTaskDiagnostics>,
}

/// One operator action recorded against an outbox entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboxOperation {
    pub action: String,
    pub operator: String,
    pub reason: String,
    pub created_at: DateTime<Utc>,
}

/// One operator action recorded against an interaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InteractionOperation {
    pub action: String,
    pub operator: String,
    pub reason: String,
    pub old_status: Option<String>,
    pub new_status: Option<String>,
    pub created_at: DateTime<Utc>,
}

fn load_maintenance_tasks(
    conn: &Connection,
) -> Result<Vec<larkline_contract::ports::durable::MaintenanceTaskDiagnostics>, RepositoryError> {
    let mut stmt = conn
        .prepare(
            "SELECT id, last_run_at, last_success, last_summary, last_duration_ms \
             FROM maintenance_state ORDER BY id ASC",
        )
        .map_err(repo_err)?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<i64>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<i64>>(4)?,
            ))
        })
        .map_err(repo_err)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(repo_err)?;
    Ok(rows
        .into_iter()
        .map(|(task, last_run_at, success, summary, duration_ms)| {
            larkline_contract::ports::durable::MaintenanceTaskDiagnostics {
                task,
                last_run_at,
                last_success: success.map(|value| value != 0),
                last_summary: summary,
                duration_ms: duration_ms.map(|value| value.max(0) as u64),
            }
        })
        .collect())
}

/// Collect synchronous diagnostics without taking async repository locks.
pub(crate) fn store_diagnostics(conn: &Connection) -> Result<StoreDiagnostics, RepositoryError> {
    let schema_version = super::super::schema::version(conn).map_err(RepositoryError::new)?;
    let last_migration: Option<(i64, String)> = conn
        .query_row(
            "SELECT version, description FROM schema_migrations \
             ORDER BY version DESC LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(repo_err)?;

    let mut outbox_pending = 0usize;
    let mut outbox_retry = 0usize;
    let mut outbox_sending = 0usize;
    let mut outbox_dead_letter = 0usize;
    {
        let mut stmt = conn
            .prepare("SELECT status, COUNT(*) FROM outbox GROUP BY status")
            .map_err(repo_err)?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })
            .map_err(repo_err)?;
        for row in rows {
            let (status, count) = row.map_err(repo_err)?;
            let count = count.max(0) as usize;
            match status.as_str() {
                "pending" => outbox_pending = count,
                "retry" => outbox_retry = count,
                "sending" => outbox_sending = count,
                "dead_letter" => outbox_dead_letter = count,
                _ => {}
            }
        }
    }

    let interactions_pending: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM pending_interactions \
             WHERE status IN ('pending','resolving')",
            [],
            |row| row.get(0),
        )
        .map_err(repo_err)?;
    let turns_unknown: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM turns WHERE status = 'unknown'",
            [],
            |row| row.get(0),
        )
        .map_err(repo_err)?;
    let now = chrono::Utc::now();
    let oldest_outbox_age_secs = conn
        .query_row(
            "SELECT MIN(created_at) FROM outbox              WHERE status IN ('pending','retry','sending','dead_letter')",
            [],
            |row| row.get::<_, Option<String>>(0),
        )
        .map_err(repo_err)?
        .map(|raw| codec::parse_ts(&raw))
        .transpose()?
        .map(|created| (now - created).num_seconds().max(0));
    let oldest_interaction_age_secs = conn
        .query_row(
            "SELECT MIN(requested_at) FROM pending_interactions              WHERE status IN ('pending','resolving')",
            [],
            |row| row.get::<_, Option<String>>(0),
        )
        .map_err(repo_err)?
        .map(|raw| codec::parse_ts(&raw))
        .transpose()?
        .map(|requested| (now - requested).num_seconds().max(0));
    let unknown_rows = {
        let mut stmt = conn
            .prepare(
                "SELECT id, error_json, unknown_reason FROM turns WHERE status = 'unknown' ORDER BY created_at ASC LIMIT 5",
            )
            .map_err(repo_err)?;
        stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })
        .map_err(repo_err)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(repo_err)?
    };
    let unknown_turn_ids: Vec<String> = unknown_rows.iter().map(|(id, _, _)| id.clone()).collect();
    let unknown_turn_reasons: Vec<String> = unknown_rows
        .iter()
        .map(|(id, error_json, stored_reason)| {
            let reason = stored_reason
                .as_deref()
                .and_then(larkline_contract::model::durable::parse_unknown_reason)
                .map(|reason| reason.as_str().to_string())
                .or_else(|| {
                    error_json
                        .as_deref()
                        .and_then(|raw| serde_json::from_str::<AgentError>(raw).ok())
                        .map(|error| {
                            larkline_contract::model::durable::classify_unknown_reason(
                                &error.message,
                            )
                            .as_str()
                            .to_string()
                        })
                })
                .unwrap_or_else(|| "other".to_string());
            format!("{id}:{reason}")
        })
        .collect();
    let dead_letter_recent = {
        let mut stmt = conn
            .prepare(
                "SELECT id, COALESCE(last_error, '-') FROM outbox WHERE status = 'dead_letter' ORDER BY created_at DESC LIMIT 5",
            )
            .map_err(repo_err)?;
        stmt.query_map([], |row| {
            let id: String = row.get(0)?;
            let error: String = row.get(1)?;
            Ok(format!("{id}: {error}"))
        })
        .map_err(repo_err)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(repo_err)?
    };

    let page_count: i64 = conn
        .query_row("PRAGMA page_count", [], |row| row.get(0))
        .map_err(repo_err)?;
    let page_size: i64 = conn
        .query_row("PRAGMA page_size", [], |row| row.get(0))
        .map_err(repo_err)?;
    let freelist_count: i64 = conn
        .query_row("PRAGMA freelist_count", [], |row| row.get(0))
        .map_err(repo_err)?;
    let journal_mode: String = conn
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .map_err(repo_err)?;
    let database_path: Option<String> = conn
        .query_row(
            "SELECT file FROM pragma_database_list WHERE name = 'main'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(repo_err)?;
    let (database_bytes, wal_bytes) = database_path
        .as_deref()
        .filter(|path| !path.is_empty() && *path != ":memory:")
        .map(|path| {
            let db = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
            let wal = std::fs::metadata(format!("{path}-wal"))
                .map(|m| m.len())
                .unwrap_or(0);
            (db, wal)
        })
        .unwrap_or((0, 0));
    let maintenance_tasks = load_maintenance_tasks(conn)?;
    let cleanup_task = maintenance_tasks.iter().find(|task| task.task == "cleanup");
    let maintenance_last_at = cleanup_task.and_then(|task| task.last_run_at.clone());
    let maintenance_last_success = cleanup_task.and_then(|task| task.last_success);
    let maintenance_last_summary = cleanup_task.and_then(|task| task.last_summary.clone());
    let lease = conn
        .query_row(
            "SELECT lease_owner, lease_until FROM maintenance_state WHERE id = 'cleanup'",
            [],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                ))
            },
        )
        .optional()
        .map_err(repo_err)?
        .unwrap_or((None, None));
    let (maintenance_lease_owner, maintenance_lease_until) = lease;
    Ok(StoreDiagnostics {
        schema_version,
        expected_schema_version: super::super::schema::CURRENT_SCHEMA_VERSION,
        last_migration_version: last_migration.as_ref().map(|(version, _)| *version),
        last_migration_description: last_migration.map(|(_, description)| description),
        outbox_pending,
        outbox_retry,
        outbox_sending,
        outbox_dead_letter,
        interactions_pending: interactions_pending.max(0) as usize,
        turns_unknown: turns_unknown.max(0) as usize,
        oldest_outbox_age_secs,
        oldest_interaction_age_secs,
        unknown_turn_ids,
        unknown_turn_reasons,
        dead_letter_recent,
        database_bytes,
        wal_bytes,
        page_count,
        page_size,
        freelist_count,
        journal_mode,
        maintenance_last_at,
        maintenance_last_success,
        maintenance_last_summary,
        maintenance_lease_owner,
        maintenance_lease_until,
        maintenance_tasks,
    })
}

/// Storage-level maintenance diagnostics for in-chat doctor.
pub(crate) fn maintenance_diagnostics(
    conn: &Connection,
) -> Result<larkline_contract::ports::durable::MaintenanceDiagnostics, RepositoryError> {
    let journal_mode: String = conn
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .map_err(repo_err)?;
    let page_count: i64 = conn
        .query_row("PRAGMA page_count", [], |row| row.get(0))
        .map_err(repo_err)?;
    let page_size: i64 = conn
        .query_row("PRAGMA page_size", [], |row| row.get(0))
        .map_err(repo_err)?;
    let freelist_count: i64 = conn
        .query_row("PRAGMA freelist_count", [], |row| row.get(0))
        .map_err(repo_err)?;
    let database_path: Option<String> = conn
        .query_row(
            "SELECT file FROM pragma_database_list WHERE name = 'main'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(repo_err)?;
    let (database_bytes, wal_bytes) = database_path
        .as_deref()
        .filter(|path| !path.is_empty() && *path != ":memory:")
        .map(|path| {
            let db = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
            let wal = std::fs::metadata(format!("{path}-wal"))
                .map(|m| m.len())
                .unwrap_or(0);
            (db, wal)
        })
        .unwrap_or((0, 0));
    let tasks = load_maintenance_tasks(conn)?;
    let cleanup_task = tasks.iter().find(|task| task.task == "cleanup");
    let lease = conn
        .query_row(
            "SELECT lease_owner, lease_until FROM maintenance_state WHERE id = 'cleanup'",
            [],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                ))
            },
        )
        .optional()
        .map_err(repo_err)?
        .unwrap_or((None, None));
    Ok(larkline_contract::ports::durable::MaintenanceDiagnostics {
        database_bytes,
        wal_bytes,
        page_count,
        page_size,
        freelist_count,
        journal_mode,
        lease_owner: lease.0,
        lease_until: lease.1,
        last_run_at: cleanup_task.and_then(|task| task.last_run_at.clone()),
        last_success: cleanup_task.and_then(|task| task.last_success),
        last_summary: cleanup_task.and_then(|task| task.last_summary.clone()),
        tasks,
    })
}
