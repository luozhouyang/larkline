//! Repository operations and `larkline_core::ports::durable` implementations
//! backed by SQLite.
//!
//! Free functions take `&Connection` so callers can compose multiple writes in
//! one transaction (for example the legacy import helper). The async trait
//! implementations on [`super::SqliteStore`] lock the shared connection and
//! call those functions.

use std::path::PathBuf;

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;

use larkline_core::domain::durable::{
    OUTBOX_SENDING_TIMEOUT_SECS, OutboxEntry, RecoverableTurn, StoredEvent,
};
use larkline_core::ports::durable::{
    AgentSessionRepository, ConversationRepository, DurableTransactionPort, EventRepository,
    EventWriteResult, InteractionRepository, InteractionWriteResult, OutboxRepository,
    TurnFinalizeResult, TurnReconciliation, TurnRepository, TurnTransition,
    WorkspaceRecordRepository,
};
use larkline_core::ports::repositories::RepositoryError;

use larkline_kernel::domain::agent_event::{AgentEvent, AgentEventEnvelope, NativeEventPayload};
use larkline_kernel::domain::ids::{
    AgentSessionRecordId, ConversationScopeId, EventId, InteractionId, ProfileId, ProviderId,
    RuntimeId, SessionId, TurnId, WorkspaceId,
};
use larkline_kernel::domain::{
    AgentError, AgentSession, AgentSessionStatus, Conversation, InteractionPayload,
    InteractionResponse, InteractionStatus, PendingInteraction, Session, Turn, TurnStatus,
    Workspace,
};

use super::SqliteStore;
use super::codec;

fn repo_err(error: impl std::fmt::Display) -> RepositoryError {
    RepositoryError::new(format!("sqlite: {error}"))
}

fn is_constraint_violation(error: &rusqlite::Error) -> bool {
    error.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation)
}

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
    pub journal_mode: String,
    pub maintenance_last_at: Option<String>,
    pub maintenance_last_success: Option<bool>,
    pub maintenance_last_summary: Option<String>,
    pub maintenance_lease_owner: Option<String>,
    pub maintenance_lease_until: Option<String>,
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

/// Collect synchronous diagnostics without taking async repository locks.
pub(crate) fn store_diagnostics(conn: &Connection) -> Result<StoreDiagnostics, RepositoryError> {
    let schema_version = super::schema::version(conn).map_err(RepositoryError::new)?;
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
                .and_then(larkline_core::domain::durable::parse_unknown_reason)
                .map(|reason| reason.as_str().to_string())
                .or_else(|| {
                    error_json
                        .as_deref()
                        .and_then(|raw| serde_json::from_str::<AgentError>(raw).ok())
                        .map(|error| {
                            larkline_core::domain::durable::classify_unknown_reason(&error.message)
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
    let maintenance = conn
        .query_row(
            "SELECT last_run_at, last_success, last_summary, lease_owner, lease_until \
             FROM maintenance_state WHERE id = 'cleanup'",
            [],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<i64>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                ))
            },
        )
        .optional()
        .map_err(repo_err)?;
    let (
        maintenance_last_at,
        maintenance_last_success,
        maintenance_last_summary,
        maintenance_lease_owner,
        maintenance_lease_until,
    ) = match maintenance {
        Some((last_run_at, success, summary, lease_owner, lease_until)) => (
            last_run_at,
            success.map(|value| value != 0),
            summary,
            lease_owner,
            lease_until,
        ),
        None => (None, None, None, None, None),
    };
    Ok(StoreDiagnostics {
        schema_version,
        expected_schema_version: super::schema::CURRENT_SCHEMA_VERSION,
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
        journal_mode,
        maintenance_last_at,
        maintenance_last_success,
        maintenance_last_summary,
        maintenance_lease_owner,
        maintenance_lease_until,
    })
}

/// Storage-level maintenance diagnostics for in-chat doctor.
pub(crate) fn maintenance_diagnostics(
    conn: &Connection,
) -> Result<larkline_core::ports::durable::MaintenanceDiagnostics, RepositoryError> {
    let journal_mode: String = conn
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .map_err(repo_err)?;
    let page_count: i64 = conn
        .query_row("PRAGMA page_count", [], |row| row.get(0))
        .map_err(repo_err)?;
    let page_size: i64 = conn
        .query_row("PRAGMA page_size", [], |row| row.get(0))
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
    let row = conn
        .query_row(
            "SELECT lease_owner, lease_until, last_run_at, last_success, last_summary \
             FROM maintenance_state WHERE id = 'cleanup'",
            [],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<i64>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                ))
            },
        )
        .optional()
        .map_err(repo_err)?
        .unwrap_or((None, None, None, None, None));
    Ok(larkline_core::ports::durable::MaintenanceDiagnostics {
        database_bytes,
        wal_bytes,
        page_count,
        page_size,
        journal_mode,
        lease_owner: row.0,
        lease_until: row.1,
        last_run_at: row.2,
        last_success: row.3.map(|value| value != 0),
        last_summary: row.4,
    })
}

// ---------------------------------------------------------------------------
// Turns
// ---------------------------------------------------------------------------

type TurnRow = (
    String,
    String,
    String,
    i64,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
);

const TURN_COLUMNS: &str = "id, session_id, agent_session_id, sequence, status, idempotency_key, started_at, completed_at, error_json";

fn parse_turn(row: TurnRow) -> Result<Turn, RepositoryError> {
    let (
        id,
        session_id,
        agent_session_id,
        sequence,
        status,
        idempotency_key,
        started_at,
        completed_at,
        error_json,
    ) = row;
    let error = error_json
        .map(|raw| {
            serde_json::from_str::<AgentError>(&raw)
                .map_err(|err| RepositoryError::new(format!("decode turn error: {err}")))
        })
        .transpose()?;
    Ok(Turn {
        id: TurnId::new(id),
        session_id: SessionId::new(session_id),
        agent_session_id: AgentSessionRecordId::new(agent_session_id),
        sequence: sequence.max(0) as u64,
        status: codec::parse_turn_status(&status)?,
        idempotency_key,
        started_at: codec::parse_opt_ts(started_at.as_deref())?,
        completed_at: codec::parse_opt_ts(completed_at.as_deref())?,
        error,
    })
}

pub(crate) fn get_turn(conn: &Connection, id: &TurnId) -> Result<Option<Turn>, RepositoryError> {
    let row: Option<TurnRow> = conn
        .query_row(
            &format!("SELECT {TURN_COLUMNS} FROM turns WHERE id = ?1"),
            params![id.as_str()],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                    row.get(8)?,
                ))
            },
        )
        .optional()
        .map_err(repo_err)?;
    row.map(parse_turn).transpose()
}

pub(crate) fn find_turn_by_idempotency_key(
    conn: &Connection,
    key: &str,
) -> Result<Option<Turn>, RepositoryError> {
    let row: Option<TurnRow> = conn
        .query_row(
            &format!("SELECT {TURN_COLUMNS} FROM turns WHERE idempotency_key = ?1"),
            params![key],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                    row.get(8)?,
                ))
            },
        )
        .optional()
        .map_err(repo_err)?;
    row.map(parse_turn).transpose()
}

pub(crate) fn insert_turn(conn: &Connection, turn: &Turn) -> Result<(), RepositoryError> {
    // Idempotent by idempotency key: an already-recorded inbound message must
    // not create a second turn.
    if find_turn_by_idempotency_key(conn, &turn.idempotency_key)?.is_some() {
        return Ok(());
    }
    let error_json = codec::error_json(turn.error.as_ref())?;
    let result = conn.execute(
        "INSERT INTO turns \
         (id, session_id, agent_session_id, sequence, status, idempotency_key, input_json, error_json, started_at, completed_at, created_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            turn.id.as_str(),
            turn.session_id.as_str(),
            turn.agent_session_id.as_str(),
            turn.sequence as i64,
            codec::turn_status_str(turn.status),
            turn.idempotency_key,
            "{}",
            error_json,
            codec::opt_ts(turn.started_at),
            codec::opt_ts(turn.completed_at),
            codec::fmt_ts(Utc::now()),
        ],
    );
    match result {
        Ok(_) => Ok(()),
        Err(error) if is_constraint_violation(&error) => {
            // Concurrent writer inserted the same idempotency key first.
            if find_turn_by_idempotency_key(conn, &turn.idempotency_key)?.is_some() {
                Ok(())
            } else {
                Err(repo_err(error))
            }
        }
        Err(error) => Err(repo_err(error)),
    }
}

pub(crate) fn update_turn_status(
    conn: &Connection,
    id: &TurnId,
    expected: TurnStatus,
    next: TurnStatus,
    error: Option<&AgentError>,
) -> Result<bool, RepositoryError> {
    if !expected.can_transition_to(next) {
        if next == TurnStatus::Cancelled && expected.can_transition_to(TurnStatus::Cancelling) {
            if !update_turn_status(conn, id, expected, TurnStatus::Cancelling, error)? {
                return Ok(false);
            }
            return update_turn_status(conn, id, TurnStatus::Cancelling, next, error);
        }
        return Ok(false);
    }
    let error_json = codec::error_json(error)?;
    let now = codec::fmt_ts(Utc::now());
    let mark_started = i64::from(matches!(next, TurnStatus::Starting | TurnStatus::Running));
    let mark_completed = i64::from(next.is_terminal());
    let changed = conn
        .execute(
            "UPDATE turns SET \
                status = ?1, \
                error_json = ?2, \
                started_at = CASE WHEN ?3 = 1 THEN COALESCE(started_at, ?4) ELSE started_at END, \
                completed_at = CASE WHEN ?5 = 1 THEN COALESCE(completed_at, ?4) ELSE completed_at END \
             WHERE id = ?6 AND status = ?7",
            params![
                codec::turn_status_str(next),
                error_json,
                mark_started,
                now,
                mark_completed,
                id.as_str(),
                codec::turn_status_str(expected),
            ],
        )
        .map_err(repo_err)?;
    Ok(changed == 1)
}

pub(crate) fn list_turns_by_session(
    conn: &Connection,
    session_id: &SessionId,
) -> Result<Vec<Turn>, RepositoryError> {
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {TURN_COLUMNS} FROM turns WHERE session_id = ?1 ORDER BY sequence ASC, created_at ASC"
        ))
        .map_err(repo_err)?;
    let rows = stmt
        .query_map(params![session_id.as_str()], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
                row.get(7)?,
                row.get(8)?,
            ))
        })
        .map_err(repo_err)?
        .collect::<Result<Vec<TurnRow>, _>>()
        .map_err(repo_err)?;
    rows.into_iter().map(parse_turn).collect()
}

pub(crate) fn next_turn_sequence(
    conn: &Connection,
    session_id: &SessionId,
) -> Result<u64, RepositoryError> {
    let next: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(sequence), 0) + 1 FROM turns WHERE session_id = ?1",
            params![session_id.as_str()],
            |row| row.get(0),
        )
        .map_err(repo_err)?;
    Ok(next.max(0) as u64)
}

pub(crate) fn list_recoverable_turns(
    conn: &Connection,
) -> Result<Vec<RecoverableTurn>, RepositoryError> {
    let mut stmt = conn
        .prepare(
            "SELECT t.id, t.session_id, t.agent_session_id, t.sequence, t.status, \
                    t.idempotency_key, t.started_at, t.completed_at, t.error_json, \
                    COALESCE(a.provider_id, 'unknown'), a.native_session_id, a.runtime_id, \
                    o.profile_id, o.scope, o.chat_id, o.source_message_id, o.reply_mode, \
                    f.payload_json \
             FROM turns t \
             LEFT JOIN agent_sessions a ON a.id = t.agent_session_id \
             LEFT JOIN turn_origins o ON o.turn_id = t.id \
             LEFT JOIN turn_final_replies f ON f.turn_id = t.id \
             WHERE t.status IN ('created','queued','starting','running', \
                                'waiting_for_permission','waiting_for_user_input','cancelling') \
             ORDER BY t.created_at ASC, t.sequence ASC, t.id ASC",
        )
        .map_err(repo_err)?;
    type Row = (
        String,
        String,
        String,
        i64,
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
                row.get(7)?,
                row.get(8)?,
                row.get(9)?,
                row.get(10)?,
                row.get(11)?,
                row.get(12)?,
                row.get(13)?,
                row.get(14)?,
                row.get(15)?,
                row.get(16)?,
                row.get(17)?,
            ))
        })
        .map_err(repo_err)?
        .collect::<Result<Vec<Row>, _>>()
        .map_err(repo_err)?;

    let mut result = Vec::with_capacity(rows.len());
    for row in rows {
        let (
            id,
            session_id,
            agent_session_id,
            sequence,
            status,
            idempotency_key,
            started_at,
            completed_at,
            error_json,
            provider_id,
            native_session_id,
            runtime_id,
            origin_profile_id,
            origin_scope,
            origin_chat_id,
            origin_source_message_id,
            origin_reply_mode,
            final_reply_json,
        ) = row;
        let turn = parse_turn((
            id,
            session_id,
            agent_session_id,
            sequence,
            status,
            idempotency_key,
            started_at,
            completed_at,
            error_json,
        ))?;
        let origin = match (
            origin_profile_id,
            origin_scope,
            origin_chat_id,
            origin_source_message_id,
            origin_reply_mode,
        ) {
            (
                Some(profile_id),
                Some(scope),
                Some(chat_id),
                Some(source_message_id),
                Some(reply_mode),
            ) => Some(larkline_core::domain::durable::TurnOrigin {
                profile_id: ProfileId::new(profile_id),
                scope,
                chat_id,
                source_message_id,
                reply_mode,
            }),
            _ => None,
        };
        let final_reply = final_reply_json
            .as_deref()
            .and_then(|raw| serde_json::from_str(raw).ok());
        result.push(RecoverableTurn {
            turn,
            provider_id: ProviderId::new(provider_id),
            native_session_id,
            runtime_id: runtime_id.map(RuntimeId::new),
            origin,
            final_reply,
        });
    }
    Ok(result)
}

// ---------------------------------------------------------------------------
// Events
// ---------------------------------------------------------------------------

type EventRow = (
    String,
    String,
    String,
    Option<String>,
    String,
    i64,
    String,
    String,
    Option<String>,
    String,
    String,
);

const EVENT_COLUMNS: &str = "event_id, session_id, agent_session_id, turn_id, provider_id, \
    sequence, event_type, payload_json, native_json, occurred_at, persisted_at";

fn parse_event(row: EventRow) -> Result<StoredEvent, RepositoryError> {
    let (
        event_id,
        session_id,
        agent_session_id,
        turn_id,
        provider_id,
        sequence,
        _event_type,
        payload_json,
        native_json,
        occurred_at,
        persisted_at,
    ) = row;
    let event: AgentEvent = serde_json::from_str(&payload_json)
        .map_err(|err| RepositoryError::new(format!("decode agent event: {err}")))?;
    let native = native_json
        .as_deref()
        .map(|raw| {
            serde_json::from_str::<NativeEventPayload>(raw)
                .map_err(|err| RepositoryError::new(format!("decode native event: {err}")))
        })
        .transpose()?;
    Ok(StoredEvent {
        envelope: AgentEventEnvelope {
            event_id: EventId::new(event_id),
            session_id: SessionId::new(session_id),
            agent_session_id: AgentSessionRecordId::new(agent_session_id),
            turn_id: turn_id.map(TurnId::new),
            provider_id: ProviderId::new(provider_id),
            sequence: sequence.max(0) as u64,
            occurred_at: codec::parse_ts(&occurred_at)?,
            event,
            native,
        },
        persisted_at: codec::parse_ts(&persisted_at)?,
    })
}

fn event_row_from_query(row: &rusqlite::Row<'_>) -> rusqlite::Result<EventRow> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
        row.get(8)?,
        row.get(9)?,
        row.get(10)?,
    ))
}

fn find_event_by_sequence(
    conn: &Connection,
    agent_session_id: &AgentSessionRecordId,
    sequence: u64,
) -> Result<Option<StoredEvent>, RepositoryError> {
    let row: Option<EventRow> = conn
        .query_row(
            &format!(
                "SELECT {EVENT_COLUMNS} FROM events WHERE agent_session_id = ?1 AND sequence = ?2"
            ),
            params![agent_session_id.as_str(), sequence as i64],
            event_row_from_query,
        )
        .optional()
        .map_err(repo_err)?;
    row.map(parse_event).transpose()
}

pub(crate) fn get_event(
    conn: &Connection,
    event_id: &EventId,
) -> Result<Option<StoredEvent>, RepositoryError> {
    let row: Option<EventRow> = conn
        .query_row(
            &format!("SELECT {EVENT_COLUMNS} FROM events WHERE event_id = ?1"),
            params![event_id.as_str()],
            event_row_from_query,
        )
        .optional()
        .map_err(repo_err)?;
    row.map(parse_event).transpose()
}

fn sanitize_event(event: &AgentEventEnvelope) -> Result<AgentEventEnvelope, RepositoryError> {
    let mut event_value = serde_json::to_value(&event.event)
        .map_err(|err| RepositoryError::new(format!("encode agent event: {err}")))?;
    codec::scrub_payload(&mut event_value);
    let sanitized_event: AgentEvent = serde_json::from_value(event_value)
        .map_err(|err| RepositoryError::new(format!("decode scrubbed agent event: {err}")))?;
    let sanitized_native = event
        .native
        .as_ref()
        .map(|native| {
            let mut value = serde_json::to_value(native)
                .map_err(|err| RepositoryError::new(format!("encode native event: {err}")))?;
            codec::scrub_payload(&mut value);
            serde_json::from_value::<NativeEventPayload>(value)
                .map_err(|err| RepositoryError::new(format!("decode scrubbed native event: {err}")))
        })
        .transpose()?;
    let mut sanitized = event.clone();
    sanitized.event = sanitized_event;
    sanitized.native = sanitized_native;
    Ok(sanitized)
}

pub(crate) fn append_event(
    conn: &Connection,
    event: &AgentEventEnvelope,
    persisted_at: DateTime<Utc>,
) -> Result<bool, RepositoryError> {
    let sanitized = sanitize_event(event)?;
    if let Some(existing) = find_event_by_sequence(conn, &event.agent_session_id, event.sequence)? {
        if existing.envelope == sanitized {
            return Ok(false);
        }
        return Err(RepositoryError::new(format!(
            "event sequence conflict for agent session `{}` at sequence {}",
            event.agent_session_id, event.sequence
        )));
    }

    let payload_json = serde_json::to_string(&sanitized.event)
        .map_err(|err| RepositoryError::new(format!("encode agent event: {err}")))?;
    let native_json = sanitized
        .native
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(|err| RepositoryError::new(format!("encode native event: {err}")))?;

    let result = conn.execute(
        "INSERT INTO events \
         (event_id, session_id, agent_session_id, turn_id, provider_id, sequence, \
          event_type, payload_json, native_json, occurred_at, persisted_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            event.event_id.as_str(),
            event.session_id.as_str(),
            event.agent_session_id.as_str(),
            event.turn_id.as_ref().map(|id| id.as_str()),
            event.provider_id.as_str(),
            event.sequence as i64,
            codec::event_type(&event.event),
            payload_json,
            native_json,
            codec::fmt_ts(event.occurred_at),
            codec::fmt_ts(persisted_at),
        ],
    );
    match result {
        Ok(_) => Ok(true),
        Err(error) if is_constraint_violation(&error) => {
            if let Some(existing) =
                find_event_by_sequence(conn, &event.agent_session_id, event.sequence)?
            {
                if existing.envelope == sanitized {
                    Ok(false)
                } else {
                    Err(RepositoryError::new(format!(
                        "event sequence conflict for agent session `{}` at sequence {}",
                        event.agent_session_id, event.sequence
                    )))
                }
            } else {
                Err(repo_err(error))
            }
        }
        Err(error) => Err(repo_err(error)),
    }
}

pub(crate) fn list_events_by_session(
    conn: &Connection,
    session_id: &SessionId,
) -> Result<Vec<StoredEvent>, RepositoryError> {
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {EVENT_COLUMNS} FROM events WHERE session_id = ?1 \
             ORDER BY occurred_at ASC, persisted_at ASC, agent_session_id ASC, sequence ASC, event_id ASC"
        ))
        .map_err(repo_err)?;
    let rows = stmt
        .query_map(params![session_id.as_str()], event_row_from_query)
        .map_err(repo_err)?
        .collect::<Result<Vec<EventRow>, _>>()
        .map_err(repo_err)?;
    rows.into_iter().map(parse_event).collect()
}

pub(crate) fn list_events_by_turn(
    conn: &Connection,
    turn_id: &TurnId,
) -> Result<Vec<StoredEvent>, RepositoryError> {
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {EVENT_COLUMNS} FROM events WHERE turn_id = ?1 ORDER BY sequence ASC, occurred_at ASC, event_id ASC"
        ))
        .map_err(repo_err)?;
    let rows = stmt
        .query_map(params![turn_id.as_str()], event_row_from_query)
        .map_err(repo_err)?
        .collect::<Result<Vec<EventRow>, _>>()
        .map_err(repo_err)?;
    rows.into_iter().map(parse_event).collect()
}

pub(crate) fn latest_event_sequence(
    conn: &Connection,
    agent_session_id: &AgentSessionRecordId,
) -> Result<Option<u64>, RepositoryError> {
    let max: Option<i64> = conn
        .query_row(
            "SELECT MAX(sequence) FROM events WHERE agent_session_id = ?1",
            params![agent_session_id.as_str()],
            |row| row.get(0),
        )
        .map_err(repo_err)?;
    Ok(max.map(|value| value.max(0) as u64))
}

pub(crate) fn prune_events_before(
    conn: &Connection,
    cutoff: DateTime<Utc>,
    retain_critical: bool,
) -> Result<usize, RepositoryError> {
    let sql = if retain_critical {
        "DELETE FROM events WHERE persisted_at < ?1 AND event_type NOT IN \
         ('session_started','session_resumed','session_ended','turn_started', \
          'turn_completed','turn_failed','turn_cancelled','permission_requested', \
          'question_requested','tool_started','tool_completed','message_completed')"
    } else {
        "DELETE FROM events WHERE persisted_at < ?1"
    };
    conn.execute(sql, params![codec::fmt_ts(cutoff)])
        .map_err(repo_err)
}

// ---------------------------------------------------------------------------
// Interactions
// ---------------------------------------------------------------------------

type InteractionRow = (
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

const INTERACTION_COLUMNS: &str = "id, session_id, agent_session_id, turn_id, provider_id, \
    kind, request_json, status, requested_at, expires_at, responded_at, responder_user_id, response_json";

fn parse_interaction(row: InteractionRow) -> Result<PendingInteraction, RepositoryError> {
    let (
        id,
        session_id,
        agent_session_id,
        turn_id,
        provider_id,
        _kind,
        request_json,
        status,
        requested_at,
        expires_at,
        responded_at,
        responder_user_id,
        response_json,
    ) = row;
    let payload: InteractionPayload = serde_json::from_str(&request_json)
        .map_err(|err| RepositoryError::new(format!("decode interaction payload: {err}")))?;
    let response = response_json
        .map(|raw| {
            serde_json::from_str::<InteractionResponse>(&raw)
                .map_err(|err| RepositoryError::new(format!("decode interaction response: {err}")))
        })
        .transpose()?;
    Ok(PendingInteraction {
        id: InteractionId::new(id),
        session_id: SessionId::new(session_id),
        agent_session_id: AgentSessionRecordId::new(agent_session_id),
        turn_id: TurnId::new(turn_id),
        provider_id: ProviderId::new(provider_id),
        payload,
        status: codec::parse_interaction_status(&status)?,
        requested_at: codec::parse_ts(&requested_at)?,
        expires_at: codec::parse_opt_ts(expires_at.as_deref())?,
        responded_at: codec::parse_opt_ts(responded_at.as_deref())?,
        responder_user_id,
        response,
    })
}

fn interaction_row_from_query(row: &rusqlite::Row<'_>) -> rusqlite::Result<InteractionRow> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
        row.get(8)?,
        row.get(9)?,
        row.get(10)?,
        row.get(11)?,
        row.get(12)?,
    ))
}

fn interaction_kind(payload: &InteractionPayload) -> &'static str {
    match payload {
        InteractionPayload::Permission(_) => "permission",
        InteractionPayload::Question(_) => "question",
    }
}

pub(crate) fn insert_interaction(
    conn: &Connection,
    interaction: &PendingInteraction,
) -> Result<(), RepositoryError> {
    let request_json = serde_json::to_string(&interaction.payload)
        .map_err(|err| RepositoryError::new(format!("encode interaction payload: {err}")))?;
    let response_json = interaction
        .response
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(|err| RepositoryError::new(format!("encode interaction response: {err}")))?;
    conn.execute(
        "INSERT INTO pending_interactions \
         (id, session_id, agent_session_id, turn_id, provider_id, kind, request_json, \
          status, requested_at, expires_at, responded_at, responder_user_id, response_json) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
        params![
            interaction.id.as_str(),
            interaction.session_id.as_str(),
            interaction.agent_session_id.as_str(),
            interaction.turn_id.as_str(),
            interaction.provider_id.as_str(),
            interaction_kind(&interaction.payload),
            request_json,
            codec::interaction_status_str(interaction.status),
            codec::fmt_ts(interaction.requested_at),
            codec::opt_ts(interaction.expires_at),
            codec::opt_ts(interaction.responded_at),
            interaction.responder_user_id.as_deref(),
            response_json,
        ],
    )
    .map_err(repo_err)?;
    Ok(())
}

pub(crate) fn get_interaction(
    conn: &Connection,
    id: &InteractionId,
) -> Result<Option<PendingInteraction>, RepositoryError> {
    let row: Option<InteractionRow> = conn
        .query_row(
            &format!("SELECT {INTERACTION_COLUMNS} FROM pending_interactions WHERE id = ?1"),
            params![id.as_str()],
            interaction_row_from_query,
        )
        .optional()
        .map_err(repo_err)?;
    row.map(parse_interaction).transpose()
}

pub(crate) fn list_pending_interactions(
    conn: &Connection,
) -> Result<Vec<PendingInteraction>, RepositoryError> {
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {INTERACTION_COLUMNS} FROM pending_interactions \
             WHERE status IN ('pending','resolving') ORDER BY requested_at ASC, id ASC"
        ))
        .map_err(repo_err)?;
    let rows = stmt
        .query_map([], interaction_row_from_query)
        .map_err(repo_err)?
        .collect::<Result<Vec<InteractionRow>, _>>()
        .map_err(repo_err)?;
    rows.into_iter().map(parse_interaction).collect()
}

pub(crate) fn list_interactions_by_turn(
    conn: &Connection,
    turn_id: &TurnId,
) -> Result<Vec<PendingInteraction>, RepositoryError> {
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {INTERACTION_COLUMNS} FROM pending_interactions \
             WHERE turn_id = ?1 ORDER BY requested_at ASC, id ASC"
        ))
        .map_err(repo_err)?;
    let rows = stmt
        .query_map(params![turn_id.as_str()], interaction_row_from_query)
        .map_err(repo_err)?
        .collect::<Result<Vec<InteractionRow>, _>>()
        .map_err(repo_err)?;
    rows.into_iter().map(parse_interaction).collect()
}

pub(crate) fn resolve_interaction(
    conn: &Connection,
    id: &InteractionId,
    status: InteractionStatus,
    responder_user_id: Option<&str>,
    response: Option<&InteractionResponse>,
    responded_at: DateTime<Utc>,
) -> Result<bool, RepositoryError> {
    if !status.is_terminal() {
        return Ok(false);
    }
    let response_json = response
        .map(serde_json::to_string)
        .transpose()
        .map_err(|err| RepositoryError::new(format!("encode interaction response: {err}")))?;
    let changed = conn
        .execute(
            "UPDATE pending_interactions \
             SET status = ?1, responder_user_id = ?2, response_json = ?3, responded_at = ?4 \
             WHERE id = ?5 AND status IN ('pending','resolving')",
            params![
                codec::interaction_status_str(status),
                responder_user_id,
                response_json,
                codec::fmt_ts(responded_at),
                id.as_str(),
            ],
        )
        .map_err(repo_err)?;
    Ok(changed == 1)
}

pub(crate) fn cancel_interactions_for_turn(
    conn: &Connection,
    turn_id: &TurnId,
    reason: &str,
) -> Result<usize, RepositoryError> {
    let response = InteractionResponse::Cancelled {
        reason: reason.to_string(),
    };
    let response_json = serde_json::to_string(&response)
        .map_err(|err| RepositoryError::new(format!("encode interaction response: {err}")))?;
    conn.execute(
        "UPDATE pending_interactions \
         SET status = 'cancelled', response_json = ?1, responded_at = ?2 \
         WHERE turn_id = ?3 AND status IN ('pending','resolving')",
        params![response_json, codec::fmt_ts(Utc::now()), turn_id.as_str()],
    )
    .map_err(repo_err)
}

pub(crate) fn expire_due_interactions(
    conn: &Connection,
    now: DateTime<Utc>,
) -> Result<usize, RepositoryError> {
    let now = codec::fmt_ts(now);
    conn.execute(
        "UPDATE pending_interactions \
         SET status = 'expired', responded_at = ?1 \
         WHERE status IN ('pending','resolving') \
           AND expires_at IS NOT NULL AND expires_at <= ?1",
        params![now],
    )
    .map_err(repo_err)
}

// ---------------------------------------------------------------------------
// Outbox
// ---------------------------------------------------------------------------

type OutboxRow = (
    String,
    String,
    Option<String>,
    String,
    i64,
    String,
    String,
    String,
    i64,
    Option<String>,
    Option<String>,
    String,
    Option<String>,
);

const OUTBOX_COLUMNS: &str = "id, profile_id, conversation_id, aggregate_id, aggregate_version, \
    destination, payload_json, status, attempts, next_attempt_at, last_error, created_at, sent_at";

fn parse_outbox(row: OutboxRow) -> Result<OutboxEntry, RepositoryError> {
    let (
        id,
        profile_id,
        conversation_id,
        aggregate_id,
        aggregate_version,
        destination,
        payload_json,
        status,
        attempts,
        next_attempt_at,
        last_error,
        created_at,
        sent_at,
    ) = row;
    let payload: Value = serde_json::from_str(&payload_json)
        .map_err(|err| RepositoryError::new(format!("decode outbox payload: {err}")))?;
    Ok(OutboxEntry {
        id,
        profile_id: ProfileId::new(profile_id),
        conversation_id: conversation_id.map(ConversationScopeId::new),
        aggregate_id,
        aggregate_version: aggregate_version.max(0) as u64,
        destination,
        payload,
        status: codec::parse_outbox_status(&status)?,
        attempts: attempts.max(0) as u32,
        next_attempt_at: codec::parse_opt_ts(next_attempt_at.as_deref())?,
        last_error,
        created_at: codec::parse_ts(&created_at)?,
        sent_at: codec::parse_opt_ts(sent_at.as_deref())?,
    })
}

fn outbox_row_from_query(row: &rusqlite::Row<'_>) -> rusqlite::Result<OutboxRow> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
        row.get(8)?,
        row.get(9)?,
        row.get(10)?,
        row.get(11)?,
        row.get(12)?,
    ))
}

pub(crate) fn enqueue_outbox(
    conn: &Connection,
    entry: &OutboxEntry,
) -> Result<bool, RepositoryError> {
    let mut payload = entry.payload.clone();
    codec::scrub_payload(&mut payload);
    let payload_json = serde_json::to_string(&payload)
        .map_err(|err| RepositoryError::new(format!("encode outbox payload: {err}")))?;
    let changed = conn
        .execute(
            "INSERT INTO outbox \
             (id, profile_id, conversation_id, aggregate_id, aggregate_version, destination, \
              payload_json, status, attempts, next_attempt_at, last_error, created_at, sent_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13) \
             ON CONFLICT DO NOTHING",
            params![
                entry.id,
                entry.profile_id.as_str(),
                entry.conversation_id.as_ref().map(|id| id.as_str()),
                entry.aggregate_id,
                entry.aggregate_version as i64,
                entry.destination,
                payload_json,
                codec::outbox_status_str(entry.status),
                entry.attempts as i64,
                codec::opt_ts(entry.next_attempt_at),
                entry.last_error.as_deref(),
                codec::fmt_ts(entry.created_at),
                codec::opt_ts(entry.sent_at),
            ],
        )
        .map_err(repo_err)?;
    Ok(changed == 1)
}

pub(crate) fn get_outbox(
    conn: &Connection,
    id: &str,
) -> Result<Option<OutboxEntry>, RepositoryError> {
    let row: Option<OutboxRow> = conn
        .query_row(
            &format!("SELECT {OUTBOX_COLUMNS} FROM outbox WHERE id = ?1"),
            params![id],
            outbox_row_from_query,
        )
        .optional()
        .map_err(repo_err)?;
    row.map(parse_outbox).transpose()
}

pub(crate) fn recent_outbox(
    conn: &Connection,
    status: Option<larkline_core::domain::durable::OutboxStatus>,
    limit: usize,
) -> Result<Vec<OutboxEntry>, RepositoryError> {
    let limit = limit.min(i64::MAX as usize) as i64;
    let rows = match status {
        Some(status) => {
            let mut stmt = conn
                .prepare(&format!(
                    "SELECT {OUTBOX_COLUMNS} FROM outbox WHERE status = ?1 ORDER BY created_at DESC, id DESC LIMIT ?2"
                ))
                .map_err(repo_err)?;
            stmt.query_map(
                params![codec::outbox_status_str(status), limit],
                outbox_row_from_query,
            )
            .map_err(repo_err)?
            .collect::<Result<Vec<OutboxRow>, _>>()
            .map_err(repo_err)?
        }
        None => {
            let mut stmt = conn
                .prepare(&format!(
                    "SELECT {OUTBOX_COLUMNS} FROM outbox ORDER BY created_at DESC, id DESC LIMIT ?1"
                ))
                .map_err(repo_err)?;
            stmt.query_map(params![limit], outbox_row_from_query)
                .map_err(repo_err)?
                .collect::<Result<Vec<OutboxRow>, _>>()
                .map_err(repo_err)?
        }
    };
    rows.into_iter().map(parse_outbox).collect()
}

pub(crate) fn due_outbox(
    conn: &Connection,
    now: DateTime<Utc>,
    limit: usize,
) -> Result<Vec<OutboxEntry>, RepositoryError> {
    let limit = limit.min(i64::MAX as usize) as i64;
    let stale_cutoff = now - Duration::seconds(OUTBOX_SENDING_TIMEOUT_SECS);
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {OUTBOX_COLUMNS} FROM outbox \
             WHERE (status IN ('pending','retry') \
                    AND (next_attempt_at IS NULL OR next_attempt_at <= ?1)) \
                OR (status = 'sending' \
                    AND (next_attempt_at IS NULL OR next_attempt_at <= ?2)) \
             ORDER BY COALESCE(next_attempt_at, created_at) ASC, created_at ASC, id ASC \
             LIMIT ?3"
        ))
        .map_err(repo_err)?;
    let rows = stmt
        .query_map(
            params![codec::fmt_ts(now), codec::fmt_ts(stale_cutoff), limit],
            outbox_row_from_query,
        )
        .map_err(repo_err)?
        .collect::<Result<Vec<OutboxRow>, _>>()
        .map_err(repo_err)?;
    rows.into_iter().map(parse_outbox).collect()
}

pub(crate) fn claim_outbox(
    conn: &Connection,
    id: &str,
    now: DateTime<Utc>,
) -> Result<Option<OutboxEntry>, RepositoryError> {
    let stale_cutoff = now - Duration::seconds(OUTBOX_SENDING_TIMEOUT_SECS);
    // Atomically claim a due pending/retry row or reclaim a stale sending row
    // left behind by a crashed worker. Setting `next_attempt_at = now` records
    // the claim time so a concurrent claim cannot win the same row.
    let changed = conn
        .execute(
            "UPDATE outbox SET status = 'sending', next_attempt_at = ?1 \
             WHERE id = ?2 AND ( \
                (status IN ('pending','retry') \
                 AND (next_attempt_at IS NULL OR next_attempt_at <= ?1)) \
                OR (status = 'sending' \
                 AND (next_attempt_at IS NULL OR next_attempt_at <= ?3)) \
             )",
            params![codec::fmt_ts(now), id, codec::fmt_ts(stale_cutoff)],
        )
        .map_err(repo_err)?;
    if changed == 0 {
        return Ok(None);
    }
    get_outbox(conn, id)
}

pub(crate) fn mark_outbox_sent(
    conn: &Connection,
    id: &str,
    now: DateTime<Utc>,
) -> Result<(), RepositoryError> {
    let changed = conn
        .execute(
            "UPDATE outbox SET status = 'sent', sent_at = ?1, last_error = NULL WHERE id = ?2",
            params![codec::fmt_ts(now), id],
        )
        .map_err(repo_err)?;
    if changed == 0 {
        return Err(RepositoryError::new(format!(
            "outbox entry `{id}` not found"
        )));
    }
    Ok(())
}

pub(crate) fn mark_outbox_retry(
    conn: &Connection,
    id: &str,
    attempts: u32,
    next_attempt_at: DateTime<Utc>,
    error: &str,
) -> Result<(), RepositoryError> {
    let changed = conn
        .execute(
            "UPDATE outbox \
             SET status = 'retry', attempts = ?1, next_attempt_at = ?2, last_error = ?3 \
             WHERE id = ?4",
            params![attempts as i64, codec::fmt_ts(next_attempt_at), error, id],
        )
        .map_err(repo_err)?;
    if changed == 0 {
        return Err(RepositoryError::new(format!(
            "outbox entry `{id}` not found"
        )));
    }
    Ok(())
}

pub(crate) fn mark_outbox_dead_letter(
    conn: &Connection,
    id: &str,
    error: &str,
) -> Result<(), RepositoryError> {
    let changed = conn
        .execute(
            "UPDATE outbox SET status = 'dead_letter', last_error = ?1 WHERE id = ?2",
            params![error, id],
        )
        .map_err(repo_err)?;
    if changed == 0 {
        return Err(RepositoryError::new(format!(
            "outbox entry `{id}` not found"
        )));
    }
    Ok(())
}

pub(crate) fn outbox_pending_count(conn: &Connection) -> Result<usize, RepositoryError> {
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM outbox WHERE status IN ('pending','retry','sending')",
            [],
            |row| row.get(0),
        )
        .map_err(repo_err)?;
    Ok(count.max(0) as usize)
}

pub(crate) fn dead_letter_outbox(
    conn: &Connection,
    limit: usize,
) -> Result<Vec<OutboxEntry>, RepositoryError> {
    let limit = limit.min(i64::MAX as usize) as i64;
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {OUTBOX_COLUMNS} FROM outbox WHERE status = 'dead_letter' \
             ORDER BY created_at ASC, id ASC LIMIT ?1"
        ))
        .map_err(repo_err)?;
    let rows = stmt
        .query_map(params![limit], outbox_row_from_query)
        .map_err(repo_err)?
        .collect::<Result<Vec<OutboxRow>, _>>()
        .map_err(repo_err)?;
    rows.into_iter().map(parse_outbox).collect()
}

pub(crate) fn outbox_dead_letter_count(conn: &Connection) -> Result<usize, RepositoryError> {
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM outbox WHERE status = 'dead_letter'",
            [],
            |row| row.get(0),
        )
        .map_err(repo_err)?;
    Ok(count.max(0) as usize)
}

pub(crate) fn requeue_dead_letter_outbox(
    conn: &Connection,
    id: &str,
    now: DateTime<Utc>,
) -> Result<bool, RepositoryError> {
    let changed = conn
        .execute(
            "UPDATE outbox SET status = 'pending', attempts = 0, next_attempt_at = ?1, \
             last_error = NULL, sent_at = NULL WHERE id = ?2 AND status = 'dead_letter'",
            params![codec::fmt_ts(now), id],
        )
        .map_err(repo_err)?;
    Ok(changed == 1)
}

pub(crate) fn purge_dead_letters_outbox(
    conn: &Connection,
    id: Option<&str>,
) -> Result<usize, RepositoryError> {
    let changed = match id {
        Some(id) => conn
            .execute(
                "DELETE FROM outbox WHERE id = ?1 AND status = 'dead_letter'",
                params![id],
            )
            .map_err(repo_err)?,
        None => conn
            .execute("DELETE FROM outbox WHERE status = 'dead_letter'", [])
            .map_err(repo_err)?,
    };
    Ok(changed)
}

// ---------------------------------------------------------------------------
// Conversations / workspaces / agent sessions / profiles / sessions
// ---------------------------------------------------------------------------

type ConversationRow = (
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    String,
    String,
);

fn parse_conversation(row: ConversationRow) -> Result<Conversation, RepositoryError> {
    let (id, profile_id, chat_id, thread_id, owner_user_id, created_at, updated_at) = row;
    Ok(Conversation {
        id: ConversationScopeId::new(id),
        profile_id: ProfileId::new(profile_id),
        chat_id,
        thread_id,
        owner_user_id,
        created_at: codec::parse_ts(&created_at)?,
        updated_at: codec::parse_ts(&updated_at)?,
    })
}

pub(crate) fn upsert_conversation(
    conn: &Connection,
    conversation: &Conversation,
) -> Result<(), RepositoryError> {
    conn.execute(
        "INSERT INTO conversations \
         (id, profile_id, chat_id, thread_id, owner_user_id, created_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
         ON CONFLICT(id) DO UPDATE SET \
            profile_id = excluded.profile_id, \
            chat_id = excluded.chat_id, \
            thread_id = excluded.thread_id, \
            owner_user_id = excluded.owner_user_id, \
            updated_at = excluded.updated_at",
        params![
            conversation.id.as_str(),
            conversation.profile_id.as_str(),
            conversation.chat_id,
            conversation.thread_id.as_deref(),
            conversation.owner_user_id.as_deref(),
            codec::fmt_ts(conversation.created_at),
            codec::fmt_ts(conversation.updated_at),
        ],
    )
    .map_err(repo_err)?;
    Ok(())
}

pub(crate) fn get_conversation(
    conn: &Connection,
    id: &ConversationScopeId,
) -> Result<Option<Conversation>, RepositoryError> {
    let row: Option<ConversationRow> = conn
        .query_row(
            "SELECT id, profile_id, chat_id, thread_id, owner_user_id, created_at, updated_at \
             FROM conversations WHERE id = ?1",
            params![id.as_str()],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            },
        )
        .optional()
        .map_err(repo_err)?;
    row.map(parse_conversation).transpose()
}

pub(crate) fn list_conversations_by_profile(
    conn: &Connection,
    profile_id: &ProfileId,
) -> Result<Vec<Conversation>, RepositoryError> {
    let mut stmt = conn
        .prepare(
            "SELECT id, profile_id, chat_id, thread_id, owner_user_id, created_at, updated_at \
             FROM conversations WHERE profile_id = ?1 ORDER BY created_at ASC, id ASC",
        )
        .map_err(repo_err)?;
    let rows = stmt
        .query_map(params![profile_id.as_str()], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
            ))
        })
        .map_err(repo_err)?
        .collect::<Result<Vec<ConversationRow>, _>>()
        .map_err(repo_err)?;
    rows.into_iter().map(parse_conversation).collect()
}

type WorkspaceRow = (String, String, String, String, String, String);

fn parse_workspace(row: WorkspaceRow) -> Result<Workspace, RepositoryError> {
    let (id, profile_id, name, canonical_path, created_at, updated_at) = row;
    Ok(Workspace {
        id: WorkspaceId::new(id),
        profile_id: ProfileId::new(profile_id),
        name,
        canonical_path: PathBuf::from(canonical_path),
        created_at: codec::parse_ts(&created_at)?,
        updated_at: codec::parse_ts(&updated_at)?,
    })
}

pub(crate) fn upsert_workspace(
    conn: &Connection,
    workspace: &Workspace,
) -> Result<(), RepositoryError> {
    conn.execute(
        "INSERT INTO workspaces \
         (id, profile_id, name, canonical_path, created_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
         ON CONFLICT(id) DO UPDATE SET \
            profile_id = excluded.profile_id, \
            name = excluded.name, \
            canonical_path = excluded.canonical_path, \
            updated_at = excluded.updated_at",
        params![
            workspace.id.as_str(),
            workspace.profile_id.as_str(),
            workspace.name,
            workspace.canonical_path.to_string_lossy(),
            codec::fmt_ts(workspace.created_at),
            codec::fmt_ts(workspace.updated_at),
        ],
    )
    .map_err(repo_err)?;
    Ok(())
}

pub(crate) fn get_workspace(
    conn: &Connection,
    id: &WorkspaceId,
) -> Result<Option<Workspace>, RepositoryError> {
    let row: Option<WorkspaceRow> = conn
        .query_row(
            "SELECT id, profile_id, name, canonical_path, created_at, updated_at \
             FROM workspaces WHERE id = ?1",
            params![id.as_str()],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .optional()
        .map_err(repo_err)?;
    row.map(parse_workspace).transpose()
}

pub(crate) fn list_workspaces_by_profile(
    conn: &Connection,
    profile_id: &ProfileId,
) -> Result<Vec<Workspace>, RepositoryError> {
    let mut stmt = conn
        .prepare(
            "SELECT id, profile_id, name, canonical_path, created_at, updated_at \
             FROM workspaces WHERE profile_id = ?1 ORDER BY name ASC, id ASC",
        )
        .map_err(repo_err)?;
    let rows = stmt
        .query_map(params![profile_id.as_str()], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        })
        .map_err(repo_err)?
        .collect::<Result<Vec<WorkspaceRow>, _>>()
        .map_err(repo_err)?;
    rows.into_iter().map(parse_workspace).collect()
}

type AgentSessionRow = (
    String,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    String,
    String,
    String,
    String,
);

const AGENT_SESSION_COLUMNS: &str = "id, session_id, provider_id, transport, native_session_id, \
    runtime_id, cwd_at_creation, resumability, status, metadata_json";

fn parse_agent_session(row: AgentSessionRow) -> Result<AgentSession, RepositoryError> {
    let (
        id,
        session_id,
        provider_id,
        transport,
        native_session_id,
        runtime_id,
        cwd_at_creation,
        resumability,
        status,
        metadata_json,
    ) = row;
    let metadata = if metadata_json.trim().is_empty() {
        Value::Object(Default::default())
    } else {
        serde_json::from_str(&metadata_json)
            .map_err(|err| RepositoryError::new(format!("decode agent session metadata: {err}")))?
    };
    Ok(AgentSession {
        id: AgentSessionRecordId::new(id),
        session_id: SessionId::new(session_id),
        provider_id: ProviderId::new(provider_id),
        transport: codec::parse_agent_transport(&transport)?,
        native_session_id,
        runtime_id: runtime_id.map(RuntimeId::new),
        cwd_at_creation: PathBuf::from(cwd_at_creation),
        resumability: codec::parse_resumability(&resumability)?,
        status: codec::parse_agent_session_status(&status)?,
        metadata,
    })
}

fn agent_session_row_from_query(row: &rusqlite::Row<'_>) -> rusqlite::Result<AgentSessionRow> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
        row.get(8)?,
        row.get(9)?,
    ))
}

pub(crate) fn upsert_agent_session(
    conn: &Connection,
    session: &AgentSession,
) -> Result<(), RepositoryError> {
    let metadata_json = serde_json::to_string(&session.metadata)
        .map_err(|err| RepositoryError::new(format!("encode agent session metadata: {err}")))?;
    let now = codec::fmt_ts(Utc::now());
    conn.execute(
        "INSERT INTO agent_sessions \
         (id, session_id, provider_id, transport, native_session_id, runtime_id, \
          cwd_at_creation, resumability, status, metadata_json, created_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?11) \
         ON CONFLICT(id) DO UPDATE SET \
            session_id = excluded.session_id, \
            provider_id = excluded.provider_id, \
            transport = excluded.transport, \
            native_session_id = excluded.native_session_id, \
            runtime_id = excluded.runtime_id, \
            cwd_at_creation = excluded.cwd_at_creation, \
            resumability = excluded.resumability, \
            status = excluded.status, \
            metadata_json = excluded.metadata_json, \
            updated_at = excluded.updated_at",
        params![
            session.id.as_str(),
            session.session_id.as_str(),
            session.provider_id.as_str(),
            codec::agent_transport_str(session.transport),
            session.native_session_id.as_deref(),
            session.runtime_id.as_ref().map(|id| id.as_str()),
            session.cwd_at_creation.to_string_lossy(),
            codec::resumability_str(session.resumability),
            codec::agent_session_status_str(session.status),
            metadata_json,
            now,
        ],
    )
    .map_err(repo_err)?;
    Ok(())
}

pub(crate) fn get_agent_session(
    conn: &Connection,
    id: &AgentSessionRecordId,
) -> Result<Option<AgentSession>, RepositoryError> {
    let row: Option<AgentSessionRow> = conn
        .query_row(
            &format!("SELECT {AGENT_SESSION_COLUMNS} FROM agent_sessions WHERE id = ?1"),
            params![id.as_str()],
            agent_session_row_from_query,
        )
        .optional()
        .map_err(repo_err)?;
    row.map(parse_agent_session).transpose()
}

pub(crate) fn list_agent_sessions_by_session(
    conn: &Connection,
    session_id: &SessionId,
) -> Result<Vec<AgentSession>, RepositoryError> {
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {AGENT_SESSION_COLUMNS} FROM agent_sessions \
             WHERE session_id = ?1 ORDER BY created_at ASC, id ASC"
        ))
        .map_err(repo_err)?;
    let rows = stmt
        .query_map(params![session_id.as_str()], agent_session_row_from_query)
        .map_err(repo_err)?
        .collect::<Result<Vec<AgentSessionRow>, _>>()
        .map_err(repo_err)?;
    rows.into_iter().map(parse_agent_session).collect()
}

pub(crate) fn find_resumable_agent_session(
    conn: &Connection,
    session_id: &SessionId,
    provider_id: &ProviderId,
) -> Result<Option<AgentSession>, RepositoryError> {
    let row: Option<AgentSessionRow> = conn
        .query_row(
            &format!(
                "SELECT {AGENT_SESSION_COLUMNS} FROM agent_sessions \
                 WHERE session_id = ?1 AND provider_id = ?2 AND resumability = 'resumable' \
                 ORDER BY updated_at DESC, created_at DESC, id DESC LIMIT 1"
            ),
            params![session_id.as_str(), provider_id.as_str()],
            agent_session_row_from_query,
        )
        .optional()
        .map_err(repo_err)?;
    row.map(parse_agent_session).transpose()
}

type ProfileRow = (String, String, String, String, String);

fn parse_profile(row: ProfileRow) -> Result<ProfileRecord, RepositoryError> {
    let (id, name, config_json, created_at, updated_at) = row;
    let config: Value = serde_json::from_str(&config_json)
        .map_err(|err| RepositoryError::new(format!("decode profile config: {err}")))?;
    Ok(ProfileRecord {
        id,
        name,
        config,
        created_at: codec::parse_ts(&created_at)?,
        updated_at: codec::parse_ts(&updated_at)?,
    })
}

pub(crate) fn upsert_profile(
    conn: &Connection,
    id: &str,
    name: &str,
    config: &Value,
) -> Result<(), RepositoryError> {
    let mut sanitized = config.clone();
    codec::scrub_secrets(&mut sanitized);
    let config_json = serde_json::to_string(&sanitized)
        .map_err(|err| RepositoryError::new(format!("encode profile config: {err}")))?;
    let now = codec::fmt_ts(Utc::now());
    conn.execute(
        "INSERT INTO profiles (id, name, config_json, created_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?4) \
         ON CONFLICT(id) DO UPDATE SET \
            name = excluded.name, \
            config_json = excluded.config_json, \
            updated_at = excluded.updated_at",
        params![id, name, config_json, now],
    )
    .map_err(repo_err)?;
    Ok(())
}

pub(crate) fn get_profile(
    conn: &Connection,
    id: &str,
) -> Result<Option<ProfileRecord>, RepositoryError> {
    let row: Option<ProfileRow> = conn
        .query_row(
            "SELECT id, name, config_json, created_at, updated_at FROM profiles WHERE id = ?1",
            params![id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .optional()
        .map_err(repo_err)?;
    row.map(parse_profile).transpose()
}

pub(crate) fn list_profiles(conn: &Connection) -> Result<Vec<ProfileRecord>, RepositoryError> {
    let mut stmt = conn
        .prepare(
            "SELECT id, name, config_json, created_at, updated_at FROM profiles ORDER BY id ASC",
        )
        .map_err(repo_err)?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })
        .map_err(repo_err)?
        .collect::<Result<Vec<ProfileRow>, _>>()
        .map_err(repo_err)?;
    rows.into_iter().map(parse_profile).collect()
}

type SessionRow = (String, String, String, String, String, String, String);

fn parse_session(row: SessionRow) -> Result<Session, RepositoryError> {
    let (id, conversation_id, workspace_id, active_provider_id, status, created_at, updated_at) =
        row;
    Ok(Session {
        id: SessionId::new(id),
        conversation_id: ConversationScopeId::new(conversation_id),
        workspace_id: WorkspaceId::new(workspace_id),
        active_provider: ProviderId::new(active_provider_id),
        status: codec::parse_session_status(&status)?,
        created_at: codec::parse_ts(&created_at)?,
        updated_at: codec::parse_ts(&updated_at)?,
    })
}

pub(crate) fn upsert_session(conn: &Connection, session: &Session) -> Result<(), RepositoryError> {
    conn.execute(
        "INSERT INTO sessions \
         (id, conversation_id, workspace_id, active_provider_id, status, created_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
         ON CONFLICT(id) DO UPDATE SET \
            conversation_id = excluded.conversation_id, \
            workspace_id = excluded.workspace_id, \
            active_provider_id = excluded.active_provider_id, \
            status = excluded.status, \
            updated_at = excluded.updated_at",
        params![
            session.id.as_str(),
            session.conversation_id.as_str(),
            session.workspace_id.as_str(),
            session.active_provider.as_str(),
            codec::session_status_str(session.status),
            codec::fmt_ts(session.created_at),
            codec::fmt_ts(session.updated_at),
        ],
    )
    .map_err(repo_err)?;
    Ok(())
}

pub(crate) fn get_session(
    conn: &Connection,
    id: &SessionId,
) -> Result<Option<Session>, RepositoryError> {
    let row: Option<SessionRow> = conn
        .query_row(
            "SELECT id, conversation_id, workspace_id, active_provider_id, status, created_at, updated_at \
             FROM sessions WHERE id = ?1",
            params![id.as_str()],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            },
        )
        .optional()
        .map_err(repo_err)?;
    row.map(parse_session).transpose()
}

// ---------------------------------------------------------------------------
// Async repository port implementations
// ---------------------------------------------------------------------------

#[async_trait]
impl TurnRepository for SqliteStore {
    async fn insert(&self, turn: &Turn) -> Result<(), RepositoryError> {
        let conn = self.lock_conn();
        insert_turn(&conn, turn)
    }

    async fn get(&self, id: &TurnId) -> Result<Option<Turn>, RepositoryError> {
        let conn = self.lock_conn();
        get_turn(&conn, id)
    }

    async fn find_by_idempotency_key(&self, key: &str) -> Result<Option<Turn>, RepositoryError> {
        let conn = self.lock_conn();
        find_turn_by_idempotency_key(&conn, key)
    }

    async fn update_status(
        &self,
        id: &TurnId,
        expected: TurnStatus,
        next: TurnStatus,
        error: Option<&AgentError>,
    ) -> Result<bool, RepositoryError> {
        let conn = self.lock_conn();
        update_turn_status(&conn, id, expected, next, error)
    }

    async fn list_by_session(&self, session_id: &SessionId) -> Result<Vec<Turn>, RepositoryError> {
        let conn = self.lock_conn();
        list_turns_by_session(&conn, session_id)
    }

    async fn next_sequence(&self, session_id: &SessionId) -> Result<u64, RepositoryError> {
        let conn = self.lock_conn();
        next_turn_sequence(&conn, session_id)
    }

    async fn list_recoverable(&self) -> Result<Vec<RecoverableTurn>, RepositoryError> {
        let conn = self.lock_conn();
        list_recoverable_turns(&conn)
    }

    async fn count_unknown(&self) -> Result<usize, RepositoryError> {
        let conn = self.lock_conn();
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM turns WHERE status = 'unknown'",
                [],
                |row| row.get(0),
            )
            .map_err(repo_err)?;
        Ok(count.max(0) as usize)
    }

    async fn unknown_ids(&self, limit: usize) -> Result<Vec<TurnId>, RepositoryError> {
        let conn = self.lock_conn();
        let mut stmt = conn
            .prepare(
                "SELECT id FROM turns WHERE status = 'unknown' ORDER BY created_at ASC LIMIT ?1",
            )
            .map_err(repo_err)?;
        let rows = stmt
            .query_map(params![limit as i64], |row| row.get::<_, String>(0))
            .map_err(repo_err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(repo_err)?;
        Ok(rows.into_iter().map(TurnId::new).collect())
    }

    async fn unknown_reasons(
        &self,
        limit: usize,
    ) -> Result<Vec<(TurnId, String)>, RepositoryError> {
        let conn = self.lock_conn();
        let mut stmt = conn
            .prepare(
                "SELECT id, unknown_reason FROM turns \
                 WHERE status = 'unknown' AND unknown_reason IS NOT NULL \
                 ORDER BY created_at ASC LIMIT ?1",
            )
            .map_err(repo_err)?;
        let rows = stmt
            .query_map(params![limit as i64], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(repo_err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(repo_err)?;
        Ok(rows
            .into_iter()
            .map(|(id, reason)| (TurnId::new(id), reason))
            .collect())
    }

    async fn update_status_with_reason(
        &self,
        id: &TurnId,
        expected: TurnStatus,
        next: TurnStatus,
        error: Option<&AgentError>,
        unknown_reason: Option<&str>,
    ) -> Result<bool, RepositoryError> {
        let conn = self.lock_conn();
        let tx = conn.unchecked_transaction().map_err(repo_err)?;
        let changed = update_turn_status(&tx, id, expected, next, error)?;
        if changed {
            tx.execute(
                "UPDATE turns SET unknown_reason = ?1 WHERE id = ?2",
                params![
                    if next == TurnStatus::Unknown {
                        unknown_reason
                    } else {
                        None
                    },
                    id.as_str()
                ],
            )
            .map_err(repo_err)?;
        }
        tx.commit().map_err(repo_err)?;
        Ok(changed)
    }

    async fn save_final_reply(
        &self,
        id: &TurnId,
        payload: &serde_json::Value,
    ) -> Result<(), RepositoryError> {
        let conn = self.lock_conn();
        let raw = serde_json::to_string(payload)
            .map_err(|err| RepositoryError::new(format!("encode final reply: {err}")))?;
        conn.execute(
            "INSERT INTO turn_final_replies (turn_id, payload_json, created_at) \
             VALUES (?1, ?2, ?3) \
             ON CONFLICT(turn_id) DO UPDATE SET payload_json = excluded.payload_json, \
                 created_at = excluded.created_at",
            params![id.as_str(), raw, codec::fmt_ts(Utc::now())],
        )
        .map_err(repo_err)?;
        Ok(())
    }

    async fn final_reply(&self, id: &TurnId) -> Result<Option<serde_json::Value>, RepositoryError> {
        let conn = self.lock_conn();
        let raw: Option<String> = conn
            .query_row(
                "SELECT payload_json FROM turn_final_replies WHERE turn_id = ?1",
                params![id.as_str()],
                |row| row.get(0),
            )
            .optional()
            .map_err(repo_err)?;
        raw.as_deref()
            .map(|value| {
                serde_json::from_str(value)
                    .map_err(|err| RepositoryError::new(format!("decode final reply: {err}")))
            })
            .transpose()
    }

    async fn list_by_status(
        &self,
        status: TurnStatus,
        limit: usize,
    ) -> Result<Vec<Turn>, RepositoryError> {
        let conn = self.lock_conn();
        let mut stmt = conn
            .prepare(&format!(
                "SELECT {TURN_COLUMNS} FROM turns WHERE status = ?1 ORDER BY created_at ASC LIMIT ?2"
            ))
            .map_err(repo_err)?;
        let rows = stmt
            .query_map(
                params![codec::turn_status_str(status), limit as i64],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                        row.get(7)?,
                        row.get(8)?,
                    ))
                },
            )
            .map_err(repo_err)?
            .collect::<Result<Vec<TurnRow>, _>>()
            .map_err(repo_err)?;
        rows.into_iter().map(parse_turn).collect()
    }

    async fn resolve_unknown(
        &self,
        id: &TurnId,
        next: TurnStatus,
        error: Option<&AgentError>,
        operator: &str,
        reason: &str,
    ) -> Result<bool, RepositoryError> {
        if !matches!(
            next,
            TurnStatus::Failed | TurnStatus::Cancelled | TurnStatus::Completed
        ) {
            return Ok(false);
        }
        if operator.trim().is_empty() || reason.trim().is_empty() {
            return Err(RepositoryError::new(
                "turn reconciliation requires non-empty operator and reason",
            ));
        }
        let conn = self.lock_conn();
        let tx = conn.unchecked_transaction().map_err(repo_err)?;
        let row: Option<(String, String)> = tx
            .query_row(
                "SELECT agent_session_id, status FROM turns WHERE id = ?1",
                params![id.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(repo_err)?;
        let Some((agent_session_id, current_status)) = row else {
            return Ok(false);
        };
        if current_status != "unknown" {
            return Ok(false);
        }
        if next == TurnStatus::Completed {
            let final_id = format!("outbox-final-{}", id.as_str());
            let aggregate_id = format!("{}:final", id.as_str());
            let has_final_reply: i64 = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM outbox WHERE id = ?1 OR aggregate_id = ?2)",
                    params![final_id, aggregate_id],
                    |row| row.get(0),
                )
                .map_err(repo_err)?;
            if has_final_reply == 0 {
                return Err(RepositoryError::new(
                    "cannot reconcile Unknown turn as Completed without a final reply outbox entry",
                ));
            }
        }
        let error_json = codec::error_json(error)?;
        let now = codec::fmt_ts(Utc::now());
        let changed = tx
            .execute(
                "UPDATE turns SET status = ?1, error_json = ?2, completed_at = COALESCE(completed_at, ?3), unknown_reason = NULL WHERE id = ?4 AND status = 'unknown'",
                params![codec::turn_status_str(next), error_json, now, id.as_str()],
            )
            .map_err(repo_err)?;
        if changed != 1 {
            return Ok(false);
        }
        let session_status = match next {
            TurnStatus::Failed => AgentSessionStatus::Failed,
            TurnStatus::Cancelled | TurnStatus::Completed => AgentSessionStatus::Closed,
            _ => unreachable!("validated terminal target"),
        };
        tx.execute(
            "UPDATE agent_sessions SET status = ?1, updated_at = ?2 WHERE id = ?3",
            params![
                codec::agent_session_status_str(session_status),
                now,
                agent_session_id
            ],
        )
        .map_err(repo_err)?;
        tx.execute(
            "INSERT INTO turn_reconciliations (turn_id, old_status, new_status, operator, reason, created_at)              VALUES (?1, 'unknown', ?2, ?3, ?4, ?5)",
            params![
                id.as_str(),
                codec::turn_status_str(next),
                operator.trim(),
                reason.trim(),
                now
            ],
        )
        .map_err(repo_err)?;
        tx.commit().map_err(repo_err)?;
        Ok(true)
    }

    async fn reconciliations(
        &self,
        id: &TurnId,
    ) -> Result<Vec<TurnReconciliation>, RepositoryError> {
        let conn = self.lock_conn();
        let mut stmt = conn
            .prepare(
                "SELECT turn_id, old_status, new_status, operator, reason, created_at \
                 FROM turn_reconciliations WHERE turn_id = ?1 ORDER BY id ASC",
            )
            .map_err(repo_err)?;
        let rows = stmt
            .query_map(params![id.as_str()], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                ))
            })
            .map_err(repo_err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(repo_err)?;
        rows.into_iter()
            .map(
                |(turn_id, old_status, new_status, operator, reason, created_at)| {
                    Ok(TurnReconciliation {
                        turn_id: TurnId::new(turn_id),
                        old_status: codec::parse_turn_status(&old_status)?,
                        new_status: codec::parse_turn_status(&new_status)?,
                        operator,
                        reason,
                        created_at: codec::parse_ts(&created_at)?,
                    })
                },
            )
            .collect()
    }

    async fn save_origin(
        &self,
        id: &TurnId,
        origin: &larkline_core::domain::durable::TurnOrigin,
    ) -> Result<(), RepositoryError> {
        let conn = self.lock_conn();
        conn.execute(
            "INSERT INTO turn_origins (turn_id, profile_id, scope, chat_id, source_message_id, reply_mode, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
             ON CONFLICT(turn_id) DO UPDATE SET profile_id = excluded.profile_id, \
                 scope = excluded.scope, chat_id = excluded.chat_id, \
                 source_message_id = excluded.source_message_id, reply_mode = excluded.reply_mode",
            params![
                id.as_str(),
                origin.profile_id.as_str(),
                origin.scope,
                origin.chat_id,
                origin.source_message_id,
                origin.reply_mode,
                codec::fmt_ts(Utc::now())
            ],
        )
        .map_err(repo_err)?;
        Ok(())
    }

    async fn origin(
        &self,
        id: &TurnId,
    ) -> Result<Option<larkline_core::domain::durable::TurnOrigin>, RepositoryError> {
        let conn = self.lock_conn();
        let row: Option<(String, String, String, String, String)> = conn
            .query_row(
                "SELECT profile_id, scope, chat_id, source_message_id, reply_mode \
                 FROM turn_origins WHERE turn_id = ?1",
                params![id.as_str()],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .optional()
            .map_err(repo_err)?;
        Ok(row.map(
            |(profile_id, scope, chat_id, source_message_id, reply_mode)| {
                larkline_core::domain::durable::TurnOrigin {
                    profile_id: ProfileId::new(profile_id),
                    scope,
                    chat_id,
                    source_message_id,
                    reply_mode,
                }
            },
        ))
    }
}

#[async_trait]
impl EventRepository for SqliteStore {
    async fn append(
        &self,
        event: &AgentEventEnvelope,
        persisted_at: DateTime<Utc>,
    ) -> Result<bool, RepositoryError> {
        let conn = self.lock_conn();
        append_event(&conn, event, persisted_at)
    }

    async fn list_by_session(
        &self,
        session_id: &SessionId,
    ) -> Result<Vec<StoredEvent>, RepositoryError> {
        let conn = self.lock_conn();
        list_events_by_session(&conn, session_id)
    }

    async fn list_by_turn(&self, turn_id: &TurnId) -> Result<Vec<StoredEvent>, RepositoryError> {
        let conn = self.lock_conn();
        list_events_by_turn(&conn, turn_id)
    }

    async fn get(&self, event_id: &EventId) -> Result<Option<StoredEvent>, RepositoryError> {
        let conn = self.lock_conn();
        get_event(&conn, event_id)
    }

    async fn latest_sequence(
        &self,
        agent_session_id: &AgentSessionRecordId,
    ) -> Result<Option<u64>, RepositoryError> {
        let conn = self.lock_conn();
        latest_event_sequence(&conn, agent_session_id)
    }

    async fn prune_before(
        &self,
        cutoff: DateTime<Utc>,
        retain_critical: bool,
    ) -> Result<usize, RepositoryError> {
        let conn = self.lock_conn();
        prune_events_before(&conn, cutoff, retain_critical)
    }
}

#[async_trait]
impl InteractionRepository for SqliteStore {
    async fn insert(&self, interaction: &PendingInteraction) -> Result<(), RepositoryError> {
        let conn = self.lock_conn();
        insert_interaction(&conn, interaction)
    }

    async fn get(&self, id: &InteractionId) -> Result<Option<PendingInteraction>, RepositoryError> {
        let conn = self.lock_conn();
        get_interaction(&conn, id)
    }

    async fn list_pending(&self) -> Result<Vec<PendingInteraction>, RepositoryError> {
        let conn = self.lock_conn();
        list_pending_interactions(&conn)
    }

    async fn list_filtered(
        &self,
        status: Option<InteractionStatus>,
        since: Option<DateTime<Utc>>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<PendingInteraction>, RepositoryError> {
        let conn = self.lock_conn();
        let mut sql = format!("SELECT {INTERACTION_COLUMNS} FROM pending_interactions WHERE 1=1");
        let mut values: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
        if let Some(status) = status {
            values.push(Box::new(codec::interaction_status_str(status).to_string()));
            sql.push_str(&format!(" AND status = ?{}", values.len()));
        }
        if let Some(since) = since {
            values.push(Box::new(codec::fmt_ts(since)));
            sql.push_str(&format!(" AND requested_at >= ?{}", values.len()));
        }
        values.push(Box::new(limit.min(i64::MAX as usize) as i64));
        let limit_index = values.len();
        values.push(Box::new(offset.min(i64::MAX as usize) as i64));
        let offset_index = values.len();
        sql.push_str(&format!(
            " ORDER BY requested_at DESC, id DESC LIMIT ?{limit_index} OFFSET ?{offset_index}"
        ));
        let refs: Vec<&dyn rusqlite::ToSql> = values.iter().map(|value| value.as_ref()).collect();
        let mut stmt = conn.prepare(&sql).map_err(repo_err)?;
        let rows = stmt
            .query_map(refs.as_slice(), interaction_row_from_query)
            .map_err(repo_err)?
            .collect::<Result<Vec<InteractionRow>, _>>()
            .map_err(repo_err)?;
        rows.into_iter().map(parse_interaction).collect()
    }

    async fn list_by_turn(
        &self,
        turn_id: &TurnId,
    ) -> Result<Vec<PendingInteraction>, RepositoryError> {
        let conn = self.lock_conn();
        list_interactions_by_turn(&conn, turn_id)
    }

    async fn resolve(
        &self,
        id: &InteractionId,
        status: InteractionStatus,
        responder_user_id: Option<&str>,
        response: Option<&InteractionResponse>,
        responded_at: DateTime<Utc>,
    ) -> Result<bool, RepositoryError> {
        let conn = self.lock_conn();
        resolve_interaction(&conn, id, status, responder_user_id, response, responded_at)
    }

    async fn cancel_for_turn(
        &self,
        turn_id: &TurnId,
        reason: &str,
    ) -> Result<usize, RepositoryError> {
        let conn = self.lock_conn();
        cancel_interactions_for_turn(&conn, turn_id, reason)
    }

    async fn expire_due(&self, now: DateTime<Utc>) -> Result<usize, RepositoryError> {
        let conn = self.lock_conn();
        expire_due_interactions(&conn, now)
    }
}

#[async_trait]
impl OutboxRepository for SqliteStore {
    async fn enqueue(&self, entry: &OutboxEntry) -> Result<bool, RepositoryError> {
        let conn = self.lock_conn();
        enqueue_outbox(&conn, entry)
    }

    async fn recent(
        &self,
        status: Option<larkline_core::domain::durable::OutboxStatus>,
        limit: usize,
    ) -> Result<Vec<OutboxEntry>, RepositoryError> {
        let conn = self.lock_conn();
        recent_outbox(&conn, status, limit)
    }

    async fn oldest_active_created_at(&self) -> Result<Option<DateTime<Utc>>, RepositoryError> {
        let conn = self.lock_conn();
        let raw: Option<String> = conn
            .query_row(
                "SELECT MIN(created_at) FROM outbox                  WHERE status IN ('pending','retry','sending','dead_letter')",
                [],
                |row| row.get(0),
            )
            .map_err(repo_err)?;
        raw.as_deref().map(codec::parse_ts).transpose()
    }

    async fn get(&self, id: &str) -> Result<Option<OutboxEntry>, RepositoryError> {
        let conn = self.lock_conn();
        get_outbox(&conn, id)
    }

    async fn due(
        &self,
        now: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<OutboxEntry>, RepositoryError> {
        let conn = self.lock_conn();
        due_outbox(&conn, now, limit)
    }

    async fn claim(
        &self,
        id: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<OutboxEntry>, RepositoryError> {
        let conn = self.lock_conn();
        claim_outbox(&conn, id, now)
    }

    async fn mark_sent(&self, id: &str, now: DateTime<Utc>) -> Result<(), RepositoryError> {
        let conn = self.lock_conn();
        mark_outbox_sent(&conn, id, now)
    }

    async fn mark_retry(
        &self,
        id: &str,
        attempts: u32,
        next_attempt_at: DateTime<Utc>,
        error: &str,
    ) -> Result<(), RepositoryError> {
        let conn = self.lock_conn();
        mark_outbox_retry(&conn, id, attempts, next_attempt_at, error)
    }

    async fn mark_dead_letter(&self, id: &str, error: &str) -> Result<(), RepositoryError> {
        let conn = self.lock_conn();
        mark_outbox_dead_letter(&conn, id, error)
    }

    async fn pending_count(&self) -> Result<usize, RepositoryError> {
        let conn = self.lock_conn();
        outbox_pending_count(&conn)
    }

    async fn dead_letters(&self, limit: usize) -> Result<Vec<OutboxEntry>, RepositoryError> {
        let conn = self.lock_conn();
        dead_letter_outbox(&conn, limit)
    }

    async fn dead_letter_count(&self) -> Result<usize, RepositoryError> {
        let conn = self.lock_conn();
        outbox_dead_letter_count(&conn)
    }

    async fn requeue_dead_letter(
        &self,
        id: &str,
        now: DateTime<Utc>,
    ) -> Result<bool, RepositoryError> {
        let conn = self.lock_conn();
        requeue_dead_letter_outbox(&conn, id, now)
    }

    async fn purge_dead_letters(&self, id: Option<&str>) -> Result<usize, RepositoryError> {
        let conn = self.lock_conn();
        purge_dead_letters_outbox(&conn, id)
    }
}

#[async_trait]
impl DurableTransactionPort for SqliteStore {
    async fn append_event_with_turn_transition(
        &self,
        event: &AgentEventEnvelope,
        persisted_at: DateTime<Utc>,
        transition: Option<&TurnTransition>,
    ) -> Result<EventWriteResult, RepositoryError> {
        let conn = self.lock_conn();
        let tx = conn.unchecked_transaction().map_err(repo_err)?;
        let appended = append_event(&tx, event, persisted_at)?;
        let mut turn_updated = false;
        if appended && let Some(transition) = transition {
            turn_updated = update_turn_status(
                &tx,
                &transition.turn_id,
                transition.expected,
                transition.next,
                transition.error.as_ref(),
            )?;
        }
        tx.commit().map_err(repo_err)?;
        Ok(EventWriteResult {
            appended,
            turn_updated,
        })
    }

    async fn insert_interaction_with_turn_transition(
        &self,
        interaction: &PendingInteraction,
        transition: Option<&TurnTransition>,
    ) -> Result<InteractionWriteResult, RepositoryError> {
        let conn = self.lock_conn();
        let tx = conn.unchecked_transaction().map_err(repo_err)?;
        insert_interaction(&tx, interaction)?;
        let mut turn_updated = false;
        if let Some(transition) = transition {
            turn_updated = update_turn_status(
                &tx,
                &transition.turn_id,
                transition.expected,
                transition.next,
                transition.error.as_ref(),
            )?;
        }
        tx.commit().map_err(repo_err)?;
        Ok(InteractionWriteResult {
            changed: true,
            turn_updated,
        })
    }

    async fn resolve_interaction_with_turn_transition(
        &self,
        id: &InteractionId,
        status: InteractionStatus,
        responder_user_id: Option<&str>,
        response: Option<&InteractionResponse>,
        responded_at: DateTime<Utc>,
        transition: Option<&TurnTransition>,
    ) -> Result<InteractionWriteResult, RepositoryError> {
        let conn = self.lock_conn();
        let tx = conn.unchecked_transaction().map_err(repo_err)?;
        let changed =
            resolve_interaction(&tx, id, status, responder_user_id, response, responded_at)?;
        let mut turn_updated = false;
        if changed && let Some(transition) = transition {
            turn_updated = update_turn_status(
                &tx,
                &transition.turn_id,
                transition.expected,
                transition.next,
                transition.error.as_ref(),
            )?;
        }
        tx.commit().map_err(repo_err)?;
        Ok(InteractionWriteResult {
            changed,
            turn_updated,
        })
    }

    async fn finalize_turn_with_outbox(
        &self,
        transition: &TurnTransition,
        outbox: &OutboxEntry,
    ) -> Result<TurnFinalizeResult, RepositoryError> {
        let conn = self.lock_conn();
        let tx = conn.unchecked_transaction().map_err(repo_err)?;
        let turn_updated = update_turn_status(
            &tx,
            &transition.turn_id,
            transition.expected,
            transition.next,
            transition.error.as_ref(),
        )?;
        let outbox_enqueued = if turn_updated {
            enqueue_outbox(&tx, outbox)?
        } else {
            false
        };
        tx.commit().map_err(repo_err)?;
        Ok(TurnFinalizeResult {
            turn_updated,
            outbox_enqueued,
        })
    }
}

#[async_trait]
impl ConversationRepository for SqliteStore {
    async fn upsert(&self, conversation: &Conversation) -> Result<(), RepositoryError> {
        let conn = self.lock_conn();
        upsert_conversation(&conn, conversation)
    }

    async fn get(&self, id: &ConversationScopeId) -> Result<Option<Conversation>, RepositoryError> {
        let conn = self.lock_conn();
        get_conversation(&conn, id)
    }

    async fn list_by_profile(
        &self,
        profile_id: &ProfileId,
    ) -> Result<Vec<Conversation>, RepositoryError> {
        let conn = self.lock_conn();
        list_conversations_by_profile(&conn, profile_id)
    }
}

#[async_trait]
impl AgentSessionRepository for SqliteStore {
    async fn upsert(&self, session: &AgentSession) -> Result<(), RepositoryError> {
        let conn = self.lock_conn();
        upsert_agent_session(&conn, session)
    }

    async fn get(
        &self,
        id: &AgentSessionRecordId,
    ) -> Result<Option<AgentSession>, RepositoryError> {
        let conn = self.lock_conn();
        get_agent_session(&conn, id)
    }

    async fn list_by_session(
        &self,
        session_id: &SessionId,
    ) -> Result<Vec<AgentSession>, RepositoryError> {
        let conn = self.lock_conn();
        list_agent_sessions_by_session(&conn, session_id)
    }

    async fn find_resumable(
        &self,
        session_id: &SessionId,
        provider_id: &ProviderId,
    ) -> Result<Option<AgentSession>, RepositoryError> {
        let conn = self.lock_conn();
        find_resumable_agent_session(&conn, session_id, provider_id)
    }
}

#[async_trait]
impl larkline_core::ports::durable::InboundMessageRepository for SqliteStore {
    async fn mark_seen(
        &self,
        message_id: &str,
        scope: &str,
        received_at: DateTime<Utc>,
    ) -> Result<bool, RepositoryError> {
        let conn = self.lock_conn();
        let inserted = conn
            .execute(
                "INSERT OR IGNORE INTO inbound_messages(message_id, scope, received_at) \
                 VALUES (?1, ?2, ?3)",
                rusqlite::params![message_id, scope, codec::fmt_ts(received_at)],
            )
            .map_err(|error| RepositoryError::new(error.to_string()))?;
        Ok(inserted > 0)
    }
}

#[async_trait]
impl WorkspaceRecordRepository for SqliteStore {
    async fn upsert(&self, workspace: &Workspace) -> Result<(), RepositoryError> {
        let conn = self.lock_conn();
        upsert_workspace(&conn, workspace)
    }

    async fn get(&self, id: &WorkspaceId) -> Result<Option<Workspace>, RepositoryError> {
        let conn = self.lock_conn();
        get_workspace(&conn, id)
    }

    async fn list_by_profile(
        &self,
        profile_id: &ProfileId,
    ) -> Result<Vec<Workspace>, RepositoryError> {
        let conn = self.lock_conn();
        list_workspaces_by_profile(&conn, profile_id)
    }
}

impl SqliteStore {
    /// Upsert a profile row, stripping literal secrets from `config_json`.
    pub fn upsert_profile_config(
        &self,
        id: &str,
        name: &str,
        config: &Value,
    ) -> Result<(), RepositoryError> {
        let conn = self.lock_conn();
        upsert_profile(&conn, id, name, config)
    }

    pub fn get_profile_config(&self, id: &str) -> Result<Option<ProfileRecord>, RepositoryError> {
        let conn = self.lock_conn();
        get_profile(&conn, id)
    }

    pub fn list_profile_configs(&self) -> Result<Vec<ProfileRecord>, RepositoryError> {
        let conn = self.lock_conn();
        list_profiles(&conn)
    }

    pub fn upsert_session_record(&self, session: &Session) -> Result<(), RepositoryError> {
        let conn = self.lock_conn();
        upsert_session(&conn, session)
    }

    pub fn get_session_record(&self, id: &SessionId) -> Result<Option<Session>, RepositoryError> {
        let conn = self.lock_conn();
        get_session(&conn, id)
    }
}

impl SqliteStore {
    /// Synchronous integrity check used by CLI doctor and `db verify`.
    pub fn verify_integrity_sync(
        &self,
    ) -> Result<larkline_core::ports::durable::IntegrityReport, RepositoryError> {
        let conn = self.lock_conn();
        super::maintenance::verify_integrity(&conn)
    }

    /// Apply repaired cleanup of orphan rows (`dry_run` only counts).
    pub fn repair_integrity_sync(
        &self,
        dry_run: bool,
    ) -> Result<super::maintenance::RepairReport, RepositoryError> {
        let conn = self.lock_conn();
        super::maintenance::repair_integrity(&conn, dry_run)
    }

    /// Checkpoint the WAL after a repair/cleanup pass. Best-effort.
    pub fn wal_checkpoint_sync(&self) -> Result<(), RepositoryError> {
        let conn = self.lock_conn();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .map_err(|error| RepositoryError::new(format!("wal checkpoint: {error}")))
    }

    /// Non-blocking periodic WAL checkpoint.
    pub fn wal_checkpoint_passive_sync(&self) -> Result<(), RepositoryError> {
        let conn = self.lock_conn();
        conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);")
            .map_err(|error| RepositoryError::new(format!("wal passive checkpoint: {error}")))
    }

    /// Reclaim free pages when explicitly requested by an operator.
    pub fn vacuum_sync(&self) -> Result<(), RepositoryError> {
        let conn = self.lock_conn();
        conn.execute_batch("VACUUM;")
            .map_err(|error| RepositoryError::new(format!("sqlite vacuum: {error}")))
    }

    pub fn record_outbox_operation(
        &self,
        outbox_id: &str,
        action: &str,
        operator: &str,
        reason: &str,
    ) -> Result<(), RepositoryError> {
        if operator.trim().is_empty() || reason.trim().is_empty() {
            return Err(RepositoryError::new(
                "outbox operation requires non-empty operator and reason",
            ));
        }
        let conn = self.lock_conn();
        conn.execute(
            "INSERT INTO outbox_operations (outbox_id, action, operator, reason, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                outbox_id,
                action,
                operator,
                reason,
                codec::fmt_ts(Utc::now())
            ],
        )
        .map_err(repo_err)?;
        Ok(())
    }

    pub fn record_interaction_operation(
        &self,
        interaction_id: &str,
        action: &str,
        operator: &str,
        reason: &str,
        old_status: Option<&str>,
        new_status: Option<&str>,
    ) -> Result<(), RepositoryError> {
        if operator.trim().is_empty() || reason.trim().is_empty() {
            return Err(RepositoryError::new(
                "interaction operation requires non-empty operator and reason",
            ));
        }
        let conn = self.lock_conn();
        conn.execute(
            "INSERT INTO interaction_operations \
             (interaction_id, action, operator, reason, old_status, new_status, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                interaction_id,
                action,
                operator.trim(),
                reason.trim(),
                old_status,
                new_status,
                codec::fmt_ts(Utc::now())
            ],
        )
        .map_err(repo_err)?;
        Ok(())
    }

    pub fn interaction_operations(
        &self,
        interaction_id: &str,
    ) -> Result<Vec<InteractionOperation>, RepositoryError> {
        let conn = self.lock_conn();
        let mut stmt = conn
            .prepare(
                "SELECT action, operator, reason, old_status, new_status, created_at \
                 FROM interaction_operations WHERE interaction_id = ?1 ORDER BY id ASC",
            )
            .map_err(repo_err)?;
        let rows = stmt
            .query_map(params![interaction_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, String>(5)?,
                ))
            })
            .map_err(repo_err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(repo_err)?;
        rows.into_iter()
            .map(
                |(action, operator, reason, old_status, new_status, created_at)| {
                    Ok(InteractionOperation {
                        action,
                        operator,
                        reason,
                        old_status,
                        new_status,
                        created_at: codec::parse_ts(&created_at)?,
                    })
                },
            )
            .collect()
    }

    pub fn outbox_operations(
        &self,
        outbox_id: &str,
    ) -> Result<Vec<OutboxOperation>, RepositoryError> {
        let conn = self.lock_conn();
        let mut stmt = conn
            .prepare(
                "SELECT action, operator, reason, created_at FROM outbox_operations \
                 WHERE outbox_id = ?1 ORDER BY id ASC",
            )
            .map_err(repo_err)?;
        let rows = stmt
            .query_map(params![outbox_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })
            .map_err(repo_err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(repo_err)?;
        rows.into_iter()
            .map(|(action, operator, reason, created_at)| {
                Ok(OutboxOperation {
                    action,
                    operator,
                    reason,
                    created_at: codec::parse_ts(&created_at)?,
                })
            })
            .collect()
    }
}

#[async_trait]
impl larkline_core::ports::durable::DurableMaintenancePort for SqliteStore {
    async fn cleanup_before(
        &self,
        session_cutoff: Option<DateTime<Utc>>,
        outbox_cutoff: Option<DateTime<Utc>>,
        inbound_cutoff: Option<DateTime<Utc>>,
        delete_audit: bool,
        dry_run: bool,
    ) -> Result<larkline_core::ports::durable::CleanupReport, RepositoryError> {
        let conn = self.lock_conn();
        super::maintenance::cleanup_before(
            &conn,
            session_cutoff,
            outbox_cutoff,
            inbound_cutoff,
            delete_audit,
            dry_run,
        )
    }

    async fn verify_integrity(
        &self,
    ) -> Result<larkline_core::ports::durable::IntegrityReport, RepositoryError> {
        self.verify_integrity_sync()
    }

    async fn diagnostics(
        &self,
    ) -> Result<larkline_core::ports::durable::MaintenanceDiagnostics, RepositoryError> {
        let conn = self.lock_conn();
        maintenance_diagnostics(&conn)
    }

    async fn checkpoint_wal_passive(&self) -> Result<(), RepositoryError> {
        self.wal_checkpoint_passive_sync()
    }

    async fn acquire_maintenance_lease(
        &self,
        owner: &str,
        ttl_secs: u64,
    ) -> Result<bool, RepositoryError> {
        let conn = self.lock_conn();
        let now = Utc::now();
        let until = now + chrono::Duration::seconds(ttl_secs.min(i64::MAX as u64) as i64);
        conn.execute(
            "INSERT OR IGNORE INTO maintenance_state (id, updated_at) VALUES ('cleanup', ?1)",
            params![codec::fmt_ts(now)],
        )
        .map_err(repo_err)?;
        let changed = conn
            .execute(
                "UPDATE maintenance_state SET lease_owner = ?1, lease_until = ?2, updated_at = ?3 \
                 WHERE id = 'cleanup' \
                   AND (lease_owner IS NULL OR lease_owner = ?1 OR lease_until IS NULL OR lease_until < ?3)",
                params![owner, codec::fmt_ts(until), codec::fmt_ts(now)],
            )
            .map_err(repo_err)?;
        Ok(changed == 1)
    }

    async fn release_maintenance_lease(&self, owner: &str) -> Result<(), RepositoryError> {
        let conn = self.lock_conn();
        conn.execute(
            "UPDATE maintenance_state SET lease_owner = NULL, lease_until = NULL, updated_at = ?1 \
             WHERE id = 'cleanup' AND lease_owner = ?2",
            params![codec::fmt_ts(Utc::now()), owner],
        )
        .map_err(repo_err)?;
        Ok(())
    }

    async fn record_maintenance_result(
        &self,
        success: bool,
        summary: &str,
    ) -> Result<(), RepositoryError> {
        let conn = self.lock_conn();
        let now = codec::fmt_ts(Utc::now());
        conn.execute(
            "INSERT INTO maintenance_state (id, last_run_at, last_success, last_summary, updated_at) \
             VALUES ('cleanup', ?1, ?2, ?3, ?1) \
             ON CONFLICT(id) DO UPDATE SET last_run_at = excluded.last_run_at, \
                 last_success = excluded.last_success, last_summary = excluded.last_summary, \
                 updated_at = excluded.updated_at",
            params![now, i64::from(success), summary],
        )
        .map_err(repo_err)?;
        Ok(())
    }
}
