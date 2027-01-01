//! Dry-run/atomic cleanup of expired sessions, audit rows, outbox and inbound
//! deduplication records.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use rusqlite::{Connection, TransactionBehavior, params};

use larkline_contract::ports::durable::CleanupReport;
use larkline_contract::ports::repositories::RepositoryError;

use super::codec;

fn count_query(conn: &Connection, sql: &str, value: &str) -> Result<usize, RepositoryError> {
    conn.query_row(sql, params![value], |row| row.get::<_, i64>(0))
        .map(|count| count.max(0) as usize)
        .map_err(|err| RepositoryError::new(format!("cleanup count: {err}")))
}

/// Candidate terminal agent sessions and the logical session they belong to.
struct CandidateSession {
    agent_session_id: String,
    session_id: String,
}

fn candidate_sessions(
    conn: &Connection,
    cutoff: DateTime<Utc>,
) -> Result<Vec<CandidateSession>, RepositoryError> {
    let mut statement = conn
        .prepare(
            "SELECT s.id, s.session_id FROM agent_sessions s \
             WHERE s.updated_at < ?1 \
               AND NOT EXISTS ( \
                   SELECT 1 FROM turns t \
                   WHERE t.agent_session_id = s.id \
                     AND t.status NOT IN ('completed','failed','cancelled','interrupted','unknown') \
               )",
        )
        .map_err(|err| RepositoryError::new(format!("cleanup sessions query: {err}")))?;
    let rows = statement
        .query_map(params![codec::fmt_ts(cutoff)], |row| {
            Ok(CandidateSession {
                agent_session_id: row.get(0)?,
                session_id: row.get(1)?,
            })
        })
        .map_err(|err| RepositoryError::new(format!("cleanup sessions query: {err}")))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|err| RepositoryError::new(format!("cleanup sessions rows: {err}")))
}

/// Logical sessions whose every agent-session child is a cleanup candidate.
fn fully_removed_logical_sessions(
    conn: &Connection,
    candidates: &[CandidateSession],
) -> Result<Vec<String>, RepositoryError> {
    let candidate_ids: HashSet<&str> = candidates
        .iter()
        .map(|candidate| candidate.agent_session_id.as_str())
        .collect();
    let candidate_session_ids: HashSet<&str> = candidates
        .iter()
        .map(|candidate| candidate.session_id.as_str())
        .collect();
    let mut statement = conn
        .prepare("SELECT id, session_id FROM agent_sessions")
        .map_err(|err| RepositoryError::new(format!("cleanup logical sessions query: {err}")))?;
    let rows = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|err| RepositoryError::new(format!("cleanup logical sessions query: {err}")))?;
    let mut has_remaining: HashMap<String, bool> = HashMap::new();
    for row in rows {
        let (id, session_id) =
            row.map_err(|err| RepositoryError::new(format!("cleanup logical sessions: {err}")))?;
        if !candidate_ids.contains(id.as_str())
            && candidate_session_ids.contains(session_id.as_str())
        {
            has_remaining.insert(session_id, true);
        }
    }
    let mut logical: Vec<String> = candidate_session_ids
        .into_iter()
        .filter(|session_id| !has_remaining.contains_key(*session_id))
        .map(str::to_string)
        .collect();
    logical.sort();
    Ok(logical)
}

fn has_any_agent_session(conn: &Connection, session_id: &str) -> Result<bool, RepositoryError> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM agent_sessions WHERE session_id = ?1)",
        params![session_id],
        |row| row.get::<_, i64>(0),
    )
    .map(|exists| exists != 0)
    .map_err(|err| RepositoryError::new(format!("cleanup session existence query: {err}")))
}

fn top_level_session_ids(
    conn: &Connection,
    logical_sessions: &[String],
    cutoff: DateTime<Utc>,
) -> Result<Vec<String>, RepositoryError> {
    let mut eligible = Vec::new();
    let mut seen = HashSet::new();
    for session_id in logical_sessions {
        let updated: Option<String> = conn
            .query_row(
                "SELECT updated_at FROM sessions WHERE id = ?1",
                params![session_id],
                |row| row.get(0),
            )
            .optional_session()
            .map_err(|err| RepositoryError::new(format!("cleanup top session query: {err}")))?;
        if let Some(updated) = updated
            && codec::parse_ts(&updated)? < cutoff
        {
            seen.insert(session_id.clone());
            eligible.push(session_id.clone());
        }
    }
    // Expired top-level sessions that never had an agent session child are
    // still eligible; otherwise they would live forever with no cleanup path.
    let mut stmt = conn
        .prepare("SELECT id, updated_at FROM sessions ORDER BY id ASC")
        .map_err(|err| RepositoryError::new(format!("cleanup orphan top sessions query: {err}")))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|err| RepositoryError::new(format!("cleanup orphan top sessions rows: {err}")))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| RepositoryError::new(format!("cleanup orphan top sessions load: {err}")))?;
    for (session_id, updated) in rows {
        if seen.contains(&session_id) {
            continue;
        }
        if !has_any_agent_session(conn, &session_id)? && codec::parse_ts(&updated)? < cutoff {
            eligible.push(session_id);
        }
    }
    Ok(eligible)
}

trait OptionalRow<T> {
    fn optional_session(self) -> Result<Option<T>, rusqlite::Error>;
}

impl<T> OptionalRow<T> for Result<T, rusqlite::Error> {
    fn optional_session(self) -> Result<Option<T>, rusqlite::Error> {
        match self {
            Ok(value) => Ok(Some(value)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(error) => Err(error),
        }
    }
}

fn audit_counts_for_sessions(
    conn: &Connection,
    sessions: &[CandidateSession],
) -> Result<(usize, usize, usize), RepositoryError> {
    let mut turns = 0;
    let mut events = 0;
    let mut interactions = 0;
    for candidate in sessions {
        turns += count_query(
            conn,
            "SELECT COUNT(*) FROM turns WHERE agent_session_id = ?1",
            &candidate.agent_session_id,
        )?;
        events += count_query(
            conn,
            "SELECT COUNT(*) FROM events WHERE agent_session_id = ?1",
            &candidate.agent_session_id,
        )?;
        interactions += count_query(
            conn,
            "SELECT COUNT(*) FROM pending_interactions WHERE agent_session_id = ?1",
            &candidate.agent_session_id,
        )?;
    }
    Ok((turns, events, interactions))
}

fn turn_child_counts_for_sessions(
    conn: &Connection,
    sessions: &[CandidateSession],
) -> Result<(usize, usize, usize), RepositoryError> {
    let mut origins = 0;
    let mut reconciliations = 0;
    let mut final_replies = 0;
    for candidate in sessions {
        let predicate = "turn_id IN (SELECT id FROM turns WHERE agent_session_id = ?1)";
        origins += count_query(
            conn,
            &format!("SELECT COUNT(*) FROM turn_origins WHERE {predicate}"),
            &candidate.agent_session_id,
        )?;
        reconciliations += count_query(
            conn,
            &format!("SELECT COUNT(*) FROM turn_reconciliations WHERE {predicate}"),
            &candidate.agent_session_id,
        )?;
        final_replies += count_query(
            conn,
            &format!("SELECT COUNT(*) FROM turn_final_replies WHERE {predicate}"),
            &candidate.agent_session_id,
        )?;
    }
    Ok((origins, reconciliations, final_replies))
}

fn messages_count(
    conn: &Connection,
    logical_sessions: &[String],
) -> Result<usize, RepositoryError> {
    let mut total = 0;
    for session_id in logical_sessions {
        total += count_query(
            conn,
            "SELECT COUNT(*) FROM messages WHERE session_id = ?1",
            session_id,
        )?;
    }
    Ok(total)
}

fn settled_outbox_count(
    conn: &Connection,
    cutoff: DateTime<Utc>,
) -> Result<usize, RepositoryError> {
    conn.query_row(
        "SELECT COUNT(*) FROM outbox \
         WHERE status IN ('sent','dead_letter') \
           AND COALESCE(sent_at, created_at) < ?1",
        params![codec::fmt_ts(cutoff)],
        |row| row.get::<_, i64>(0),
    )
    .map(|count| count.max(0) as usize)
    .map_err(|err| RepositoryError::new(format!("cleanup outbox count: {err}")))
}

fn outbox_operations_count(
    conn: &Connection,
    cutoff: DateTime<Utc>,
) -> Result<usize, RepositoryError> {
    conn.query_row(
        "SELECT COUNT(*) FROM outbox_operations WHERE created_at < ?1",
        params![codec::fmt_ts(cutoff)],
        |row| row.get::<_, i64>(0),
    )
    .map(|count| count.max(0) as usize)
    .map_err(|err| RepositoryError::new(format!("cleanup outbox operations count: {err}")))
}

fn interaction_operations_count(
    conn: &Connection,
    cutoff: DateTime<Utc>,
) -> Result<usize, RepositoryError> {
    conn.query_row(
        "SELECT COUNT(*) FROM interaction_operations WHERE created_at < ?1",
        params![codec::fmt_ts(cutoff)],
        |row| row.get::<_, i64>(0),
    )
    .map(|count| count.max(0) as usize)
    .map_err(|err| RepositoryError::new(format!("cleanup interaction operations count: {err}")))
}

fn inbound_count(conn: &Connection, cutoff: DateTime<Utc>) -> Result<usize, RepositoryError> {
    conn.query_row(
        "SELECT COUNT(*) FROM inbound_messages WHERE received_at < ?1",
        params![codec::fmt_ts(cutoff)],
        |row| row.get::<_, i64>(0),
    )
    .map(|count| count.max(0) as usize)
    .map_err(|err| RepositoryError::new(format!("cleanup inbound count: {err}")))
}

fn orphan_counts(conn: &Connection) -> Result<usize, RepositoryError> {
    let mut total = 0usize;
    for sql in [
        "SELECT COUNT(*) FROM events WHERE NOT EXISTS (SELECT 1 FROM agent_sessions a WHERE a.id = events.agent_session_id)",
        "SELECT COUNT(*) FROM turns WHERE NOT EXISTS (SELECT 1 FROM agent_sessions a WHERE a.id = turns.agent_session_id)",
        "SELECT COUNT(*) FROM pending_interactions WHERE NOT EXISTS (SELECT 1 FROM agent_sessions a WHERE a.id = pending_interactions.agent_session_id)",
        "SELECT COUNT(*) FROM messages WHERE NOT EXISTS (SELECT 1 FROM sessions s WHERE s.id = messages.session_id) AND NOT EXISTS (SELECT 1 FROM agent_sessions a WHERE a.session_id = messages.session_id)",
        "SELECT COUNT(*) FROM turn_origins WHERE NOT EXISTS (SELECT 1 FROM turns t WHERE t.id = turn_origins.turn_id)",
        "SELECT COUNT(*) FROM turn_reconciliations WHERE NOT EXISTS (SELECT 1 FROM turns t WHERE t.id = turn_reconciliations.turn_id)",
        "SELECT COUNT(*) FROM turn_final_replies WHERE NOT EXISTS (SELECT 1 FROM turns t WHERE t.id = turn_final_replies.turn_id)",
    ] {
        total += conn
            .query_row(sql, [], |row| row.get::<_, i64>(0))
            .map(|count| count.max(0) as usize)
            .map_err(|err| RepositoryError::new(format!("cleanup orphan count: {err}")))?;
    }
    Ok(total)
}

fn delete_orphan_rows(tx: &rusqlite::Transaction<'_>) -> Result<usize, RepositoryError> {
    let mut total = 0usize;
    for sql in [
        "DELETE FROM events WHERE NOT EXISTS (SELECT 1 FROM agent_sessions a WHERE a.id = events.agent_session_id)",
        "DELETE FROM turns WHERE NOT EXISTS (SELECT 1 FROM agent_sessions a WHERE a.id = turns.agent_session_id)",
        "DELETE FROM pending_interactions WHERE NOT EXISTS (SELECT 1 FROM agent_sessions a WHERE a.id = pending_interactions.agent_session_id)",
        "DELETE FROM messages WHERE NOT EXISTS (SELECT 1 FROM sessions s WHERE s.id = messages.session_id) AND NOT EXISTS (SELECT 1 FROM agent_sessions a WHERE a.session_id = messages.session_id)",
        "DELETE FROM turn_origins WHERE NOT EXISTS (SELECT 1 FROM turns t WHERE t.id = turn_origins.turn_id)",
        "DELETE FROM turn_reconciliations WHERE NOT EXISTS (SELECT 1 FROM turns t WHERE t.id = turn_reconciliations.turn_id)",
        "DELETE FROM turn_final_replies WHERE NOT EXISTS (SELECT 1 FROM turns t WHERE t.id = turn_final_replies.turn_id)",
    ] {
        total += tx
            .execute(sql, [])
            .map_err(|err| RepositoryError::new(format!("cleanup orphan delete: {err}")))?;
    }
    Ok(total)
}

pub(crate) fn cleanup_before(
    conn: &mut Connection,
    session_cutoff: Option<DateTime<Utc>>,
    outbox_cutoff: Option<DateTime<Utc>>,
    inbound_cutoff: Option<DateTime<Utc>>,
    operations_cutoff: Option<DateTime<Utc>>,
    delete_audit: bool,
    dry_run: bool,
) -> Result<CleanupReport, RepositoryError> {
    if dry_run {
        let candidates = match session_cutoff {
            Some(cutoff) => candidate_sessions(conn, cutoff)?,
            None => Vec::new(),
        };
        let logical_sessions = fully_removed_logical_sessions(conn, &candidates)?;
        let top_sessions = match session_cutoff {
            Some(cutoff) => top_level_session_ids(conn, &logical_sessions, cutoff)?,
            None => Vec::new(),
        };
        let skipped_sessions = if delete_audit && session_cutoff.is_some() {
            0
        } else {
            candidates.len() + top_sessions.len()
        };
        let target_sessions: HashSet<String> = logical_sessions
            .iter()
            .chain(top_sessions.iter())
            .cloned()
            .collect();
        let (projected_turns, projected_events, projected_interactions) = if delete_audit {
            audit_counts_for_sessions(conn, &candidates)?
        } else {
            (0, 0, 0)
        };
        let projected_messages = if delete_audit {
            messages_count(conn, &target_sessions.iter().cloned().collect::<Vec<_>>())?
        } else {
            0
        };
        let (projected_turn_origins, projected_turn_reconciliations, projected_turn_final_replies) =
            if delete_audit {
                turn_child_counts_for_sessions(conn, &candidates)?
            } else {
                (0, 0, 0)
            };
        let projected_orphans = if delete_audit {
            orphan_counts(conn)?
        } else {
            0
        };
        let projected_outbox = match outbox_cutoff {
            Some(cutoff) => settled_outbox_count(conn, cutoff)?,
            None => 0,
        };
        let projected_outbox_operations = match operations_cutoff {
            Some(cutoff) => outbox_operations_count(conn, cutoff)?,
            None => 0,
        };
        let projected_interaction_operations = match operations_cutoff {
            Some(cutoff) => interaction_operations_count(conn, cutoff)?,
            None => 0,
        };
        let projected_inbound = match inbound_cutoff {
            Some(cutoff) => inbound_count(conn, cutoff)?,
            None => 0,
        };
        return Ok(CleanupReport {
            dry_run: true,
            audit_deleted: delete_audit,
            sessions: if delete_audit { candidates.len() } else { 0 },
            top_level_sessions: if delete_audit { top_sessions.len() } else { 0 },
            turns: projected_turns,
            events: projected_events,
            messages: projected_messages,
            interactions: projected_interactions,
            inbound_messages: projected_inbound,
            outbox: projected_outbox,
            outbox_operations: projected_outbox_operations,
            interaction_operations: projected_interaction_operations,
            turn_origins: projected_turn_origins,
            turn_reconciliations: projected_turn_reconciliations,
            turn_final_replies: projected_turn_final_replies,
            skipped_sessions,
            orphan_rows_removed: projected_orphans,
        });
    }

    // Acquire write lock upfront (BEGIN IMMEDIATE) before identifying cleanup
    // candidates so no concurrent writer can start a new turn on a candidate
    // session between SELECT and DELETE (eliminates TOCTOU race).
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|err| RepositoryError::new(format!("cleanup transaction: {err}")))?;
    let candidates = match session_cutoff {
        Some(cutoff) => candidate_sessions(&tx, cutoff)?,
        None => Vec::new(),
    };
    let logical_sessions = fully_removed_logical_sessions(&tx, &candidates)?;
    let top_sessions = match session_cutoff {
        Some(cutoff) => top_level_session_ids(&tx, &logical_sessions, cutoff)?,
        None => Vec::new(),
    };
    let skipped_sessions = if delete_audit && session_cutoff.is_some() {
        0
    } else {
        candidates.len() + top_sessions.len()
    };
    let target_sessions: HashSet<String> = logical_sessions
        .iter()
        .chain(top_sessions.iter())
        .cloned()
        .collect();
    let mut deleted_turns = 0;
    let mut deleted_events = 0;
    let mut deleted_messages = 0;
    let mut deleted_interactions = 0;
    let mut deleted_sessions = 0;
    let mut deleted_top_sessions = 0;
    let mut deleted_orphans = 0;
    let mut deleted_turn_origins = 0;
    let mut deleted_turn_reconciliations = 0;
    let mut deleted_turn_final_replies = 0;
    if delete_audit {
        for candidate in &candidates {
            deleted_events += tx
                .execute(
                    "DELETE FROM events WHERE agent_session_id = ?1",
                    params![candidate.agent_session_id],
                )
                .map_err(|err| RepositoryError::new(format!("cleanup events: {err}")))?;
            deleted_interactions += tx
                .execute(
                    "DELETE FROM pending_interactions WHERE agent_session_id = ?1",
                    params![candidate.agent_session_id],
                )
                .map_err(|err| RepositoryError::new(format!("cleanup interactions: {err}")))?;
            deleted_turn_origins += tx
                .execute(
                    "DELETE FROM turn_origins WHERE turn_id IN (SELECT id FROM turns WHERE agent_session_id = ?1)",
                    params![candidate.agent_session_id],
                )
                .map_err(|err| RepositoryError::new(format!("cleanup turn origins: {err}")))?;
            deleted_turn_reconciliations += tx
                .execute(
                    "DELETE FROM turn_reconciliations WHERE turn_id IN (SELECT id FROM turns WHERE agent_session_id = ?1)",
                    params![candidate.agent_session_id],
                )
                .map_err(|err| RepositoryError::new(format!("cleanup turn reconciliations: {err}")))?;
            deleted_turn_final_replies += tx
                .execute(
                    "DELETE FROM turn_final_replies WHERE turn_id IN (SELECT id FROM turns WHERE agent_session_id = ?1)",
                    params![candidate.agent_session_id],
                )
                .map_err(|err| RepositoryError::new(format!("cleanup turn final replies: {err}")))?;
            let _ = tx
                .execute(
                    "DELETE FROM turn_card_bindings WHERE turn_id IN (SELECT id FROM turns WHERE agent_session_id = ?1)",
                    params![candidate.agent_session_id],
                )
                .map_err(|err| RepositoryError::new(format!("cleanup turn card bindings: {err}")))?;
            deleted_turns += tx
                .execute(
                    "DELETE FROM turns WHERE agent_session_id = ?1",
                    params![candidate.agent_session_id],
                )
                .map_err(|err| RepositoryError::new(format!("cleanup turns: {err}")))?;
        }
        for session_id in &target_sessions {
            deleted_messages += tx
                .execute(
                    "DELETE FROM messages WHERE session_id = ?1",
                    params![session_id],
                )
                .map_err(|err| RepositoryError::new(format!("cleanup messages: {err}")))?;
        }
        for candidate in &candidates {
            deleted_sessions += tx
                .execute(
                    "DELETE FROM agent_sessions WHERE id = ?1",
                    params![candidate.agent_session_id],
                )
                .map_err(|err| RepositoryError::new(format!("cleanup sessions: {err}")))?;
        }
        if let Some(cutoff) = session_cutoff {
            for session_id in &top_sessions {
                deleted_top_sessions += tx
                    .execute(
                        "DELETE FROM sessions WHERE id = ?1 AND updated_at < ?2",
                        params![session_id, codec::fmt_ts(cutoff)],
                    )
                    .map_err(|err| RepositoryError::new(format!("cleanup top sessions: {err}")))?;
            }
        }
        // Remove child audit rows that were already orphaned by older builds
        // or manual parent deletion.
        deleted_orphans = delete_orphan_rows(&tx)?;
    }
    let deleted_outbox = match outbox_cutoff {
        Some(cutoff) => tx
            .execute(
                "DELETE FROM outbox \
                 WHERE status IN ('sent','dead_letter') \
                   AND COALESCE(sent_at, created_at) < ?1",
                params![codec::fmt_ts(cutoff)],
            )
            .map_err(|err| RepositoryError::new(format!("cleanup outbox: {err}")))?,
        None => 0,
    };
    let deleted_outbox_operations = match operations_cutoff {
        Some(cutoff) => tx
            .execute(
                "DELETE FROM outbox_operations WHERE created_at < ?1",
                params![codec::fmt_ts(cutoff)],
            )
            .map_err(|err| RepositoryError::new(format!("cleanup outbox operations: {err}")))?,
        None => 0,
    };
    let deleted_interaction_operations = match operations_cutoff {
        Some(cutoff) => {
            tx.execute(
                "DELETE FROM interaction_operations WHERE created_at < ?1",
                params![codec::fmt_ts(cutoff)],
            )
            .map_err(|err| RepositoryError::new(format!("cleanup interaction operations: {err}")))?
        }
        None => 0,
    };
    let deleted_inbound = match inbound_cutoff {
        Some(cutoff) => tx
            .execute(
                "DELETE FROM inbound_messages WHERE received_at < ?1",
                params![codec::fmt_ts(cutoff)],
            )
            .map_err(|err| RepositoryError::new(format!("cleanup inbound: {err}")))?,
        None => 0,
    };
    tx.commit()
        .map_err(|err| RepositoryError::new(format!("cleanup commit: {err}")))?;
    Ok(CleanupReport {
        dry_run: false,
        audit_deleted: delete_audit,
        sessions: deleted_sessions,
        top_level_sessions: deleted_top_sessions,
        turns: deleted_turns,
        events: deleted_events,
        messages: deleted_messages,
        interactions: deleted_interactions,
        inbound_messages: deleted_inbound,
        outbox: deleted_outbox,
        outbox_operations: deleted_outbox_operations,
        interaction_operations: deleted_interaction_operations,
        turn_origins: deleted_turn_origins,
        turn_reconciliations: deleted_turn_reconciliations,
        turn_final_replies: deleted_turn_final_replies,
        skipped_sessions,
        orphan_rows_removed: deleted_orphans,
    })
}

/// Validate schema, SQLite quick_check, and orphan audit references.
pub fn verify_integrity(
    conn: &Connection,
) -> Result<larkline_contract::ports::durable::IntegrityReport, RepositoryError> {
    let validation = super::schema::validate(conn)
        .map_err(|error| RepositoryError::new(format!("schema validation: {error}")))?;
    let quick_check: String = conn
        .query_row("PRAGMA quick_check", [], |row| row.get(0))
        .map_err(sql_err)?;
    let tables_complete = validation.missing_tables.is_empty();
    macro_rules! count_if_complete {
        ($sql:expr) => {
            if tables_complete {
                conn.query_row($sql, [], |row| row.get(0))
                    .map_err(sql_err)?
            } else {
                0i64
            }
        };
    }
    let orphan_events: i64 = count_if_complete!(
        "SELECT COUNT(*) FROM events e \
         LEFT JOIN agent_sessions a ON a.id = e.agent_session_id \
         LEFT JOIN turns t ON t.id = e.turn_id \
         WHERE a.id IS NULL OR (e.turn_id IS NOT NULL AND t.id IS NULL)"
    );
    let orphan_turns: i64 = count_if_complete!(
        "SELECT COUNT(*) FROM turns t \
         LEFT JOIN agent_sessions a ON a.id = t.agent_session_id \
         WHERE a.id IS NULL"
    );
    let orphan_messages: i64 = count_if_complete!(
        "SELECT COUNT(*) FROM messages m \
         LEFT JOIN sessions s ON s.id = m.session_id \
         WHERE s.id IS NULL AND NOT EXISTS (SELECT 1 FROM agent_sessions a WHERE a.session_id = m.session_id)"
    );
    let orphan_interactions: i64 = count_if_complete!(
        "SELECT COUNT(*) FROM pending_interactions i \
         LEFT JOIN turns t ON t.id = i.turn_id \
         LEFT JOIN agent_sessions a ON a.id = i.agent_session_id \
         WHERE t.id IS NULL OR a.id IS NULL"
    );
    let orphan_turn_origins: i64 = count_if_complete!(
        "SELECT COUNT(*) FROM turn_origins o \
         LEFT JOIN turns t ON t.id = o.turn_id WHERE t.id IS NULL"
    );
    let orphan_turn_reconciliations: i64 = count_if_complete!(
        "SELECT COUNT(*) FROM turn_reconciliations r \
         LEFT JOIN turns t ON t.id = r.turn_id WHERE t.id IS NULL"
    );
    let orphan_turn_final_replies: i64 = count_if_complete!(
        "SELECT COUNT(*) FROM turn_final_replies f \
         LEFT JOIN turns t ON t.id = f.turn_id WHERE t.id IS NULL"
    );
    let detached_outbox_operations: i64 = count_if_complete!(
        "SELECT COUNT(*) FROM outbox_operations o \
         LEFT JOIN outbox b ON b.id = o.outbox_id WHERE b.id IS NULL"
    );
    let detached_interaction_operations: i64 = count_if_complete!(
        "SELECT COUNT(*) FROM interaction_operations o \
         LEFT JOIN pending_interactions i ON i.id = o.interaction_id WHERE i.id IS NULL"
    );
    Ok(larkline_contract::ports::durable::IntegrityReport {
        schema_ok: validation.is_ok(),
        schema_version: validation.version,
        expected_schema_version: validation.expected_version,
        missing_tables: validation.missing_tables,
        missing_indexes: validation.missing_indexes,
        quick_check_ok: quick_check == "ok",
        quick_check,
        orphan_events: orphan_events.max(0) as usize,
        orphan_turns: orphan_turns.max(0) as usize,
        orphan_messages: orphan_messages.max(0) as usize,
        orphan_interactions: orphan_interactions.max(0) as usize,
        orphan_turn_origins: orphan_turn_origins.max(0) as usize,
        orphan_turn_reconciliations: orphan_turn_reconciliations.max(0) as usize,
        orphan_turn_final_replies: orphan_turn_final_replies.max(0) as usize,
        detached_outbox_operations: detached_outbox_operations.max(0) as usize,
        detached_interaction_operations: detached_interaction_operations.max(0) as usize,
    })
}

fn sql_err(error: rusqlite::Error) -> RepositoryError {
    RepositoryError::new(error.to_string())
}

/// Result of a targeted orphan repair pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RepairReport {
    pub dry_run: bool,
    pub orphan_rows_removed: usize,
    pub indexes_restored: usize,
    pub analyze_done: bool,
}

const ORPHAN_DELETE_ORDER: [&str; 9] = [
    "DELETE FROM turn_origins WHERE NOT EXISTS (SELECT 1 FROM turns t WHERE t.id = turn_origins.turn_id)",
    "DELETE FROM turn_reconciliations WHERE NOT EXISTS (SELECT 1 FROM turns t WHERE t.id = turn_reconciliations.turn_id)",
    "DELETE FROM turn_final_replies WHERE NOT EXISTS (SELECT 1 FROM turns t WHERE t.id = turn_final_replies.turn_id)",
    "DELETE FROM turn_card_bindings WHERE NOT EXISTS (SELECT 1 FROM turns t WHERE t.id = turn_card_bindings.turn_id)",
    "DELETE FROM pending_interactions WHERE NOT EXISTS (SELECT 1 FROM agent_sessions a WHERE a.id = pending_interactions.agent_session_id) OR NOT EXISTS (SELECT 1 FROM turns t WHERE t.id = pending_interactions.turn_id)",
    "DELETE FROM messages WHERE NOT EXISTS (SELECT 1 FROM sessions s WHERE s.id = messages.session_id) AND NOT EXISTS (SELECT 1 FROM agent_sessions a WHERE a.session_id = messages.session_id)",
    "DELETE FROM events WHERE NOT EXISTS (SELECT 1 FROM agent_sessions a WHERE a.id = events.agent_session_id) OR (turn_id IS NOT NULL AND NOT EXISTS (SELECT 1 FROM turns t WHERE t.id = events.turn_id))",
    "DELETE FROM turns WHERE NOT EXISTS (SELECT 1 FROM agent_sessions a WHERE a.id = turns.agent_session_id)",
    // Only remove orphan agent_sessions that have neither a parent logical
    // session row nor any remaining turn/event children (databases created
    // prior to logical session upserts may still have valid agent_sessions
    // referenced by turns).
    "DELETE FROM agent_sessions WHERE NOT EXISTS (SELECT 1 FROM sessions s WHERE s.id = agent_sessions.session_id) AND NOT EXISTS (SELECT 1 FROM turns t WHERE t.agent_session_id = agent_sessions.id) AND NOT EXISTS (SELECT 1 FROM events e WHERE e.agent_session_id = agent_sessions.id)",
];

fn count_orphan_rows(conn: &Connection) -> Result<usize, RepositoryError> {
    let mut total = 0usize;
    for sql in ORPHAN_DELETE_ORDER {
        let count_sql = sql.replacen("DELETE FROM ", "SELECT COUNT(*) FROM ", 1);
        total += conn
            .query_row(&count_sql, [], |row| row.get::<_, i64>(0))
            .map(|count| count.max(0) as usize)
            .map_err(sql_err)?;
    }
    Ok(total)
}

/// Delete orphan rows referenced nowhere, then refresh query planner stats.
pub fn repair_integrity(
    conn: &mut Connection,
    dry_run: bool,
) -> Result<RepairReport, RepositoryError> {
    let missing_indexes = super::schema::validate(conn)
        .map_err(RepositoryError::new)?
        .missing_indexes
        .len();
    if dry_run {
        return Ok(RepairReport {
            dry_run: true,
            orphan_rows_removed: count_orphan_rows(conn)?,
            indexes_restored: missing_indexes,
            analyze_done: false,
        });
    }
    let indexes_restored = super::schema::ensure_indexes(conn).map_err(RepositoryError::new)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql_err)?;
    let mut removed = 0usize;
    for sql in ORPHAN_DELETE_ORDER {
        removed += tx.execute(sql, []).map_err(sql_err)?;
    }
    tx.commit().map_err(sql_err)?;
    conn.execute_batch("ANALYZE").map_err(sql_err)?;
    Ok(RepairReport {
        dry_run: false,
        orphan_rows_removed: removed,
        indexes_restored,
        analyze_done: true,
    })
}
