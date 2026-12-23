//! Dry-run/atomic cleanup of terminal agent sessions and settled outbox rows.

use chrono::{DateTime, Utc};
use rusqlite::{Connection, params};

use larkline_core::ports::durable::CleanupReport;
use larkline_core::ports::repositories::RepositoryError;

use super::codec;

fn count_query(conn: &Connection, sql: &str, value: &str) -> Result<usize, RepositoryError> {
    conn.query_row(sql, params![value], |row| row.get::<_, i64>(0))
        .map(|count| count.max(0) as usize)
        .map_err(|err| RepositoryError::new(format!("cleanup count: {err}")))
}

fn candidate_sessions(
    conn: &Connection,
    cutoff: DateTime<Utc>,
) -> Result<Vec<String>, RepositoryError> {
    let mut statement = conn
        .prepare(
            "SELECT s.id FROM agent_sessions s \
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
            row.get::<_, String>(0)
        })
        .map_err(|err| RepositoryError::new(format!("cleanup sessions query: {err}")))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|err| RepositoryError::new(format!("cleanup sessions rows: {err}")))
}

fn audit_counts_for_sessions(
    conn: &Connection,
    sessions: &[String],
) -> Result<(usize, usize, usize), RepositoryError> {
    let mut turns = 0;
    let mut events = 0;
    let mut interactions = 0;
    for id in sessions {
        turns += count_query(
            conn,
            "SELECT COUNT(*) FROM turns WHERE agent_session_id = ?1",
            id,
        )?;
        events += count_query(
            conn,
            "SELECT COUNT(*) FROM events WHERE agent_session_id = ?1",
            id,
        )?;
        interactions += count_query(
            conn,
            "SELECT COUNT(*) FROM pending_interactions WHERE agent_session_id = ?1",
            id,
        )?;
    }
    Ok((turns, events, interactions))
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

pub(crate) fn cleanup_before(
    conn: &Connection,
    session_cutoff: Option<DateTime<Utc>>,
    outbox_cutoff: Option<DateTime<Utc>>,
    delete_audit: bool,
    dry_run: bool,
) -> Result<CleanupReport, RepositoryError> {
    let sessions = match session_cutoff {
        Some(cutoff) => candidate_sessions(conn, cutoff)?,
        None => Vec::new(),
    };
    let (projected_turns, projected_events, projected_interactions) = if delete_audit {
        audit_counts_for_sessions(conn, &sessions)?
    } else {
        (0, 0, 0)
    };
    let projected_outbox = match outbox_cutoff {
        Some(cutoff) => settled_outbox_count(conn, cutoff)?,
        None => 0,
    };
    if dry_run {
        return Ok(CleanupReport {
            dry_run: true,
            audit_deleted: delete_audit,
            sessions: sessions.len(),
            turns: projected_turns,
            events: projected_events,
            interactions: projected_interactions,
            outbox: projected_outbox,
        });
    }

    let tx = conn
        .unchecked_transaction()
        .map_err(|err| RepositoryError::new(format!("cleanup transaction: {err}")))?;
    let mut deleted_turns = 0;
    let mut deleted_events = 0;
    let mut deleted_interactions = 0;
    if delete_audit {
        for id in &sessions {
            deleted_events += tx
                .execute(
                    "DELETE FROM events WHERE agent_session_id = ?1",
                    params![id],
                )
                .map_err(|err| RepositoryError::new(format!("cleanup events: {err}")))?;
            deleted_interactions += tx
                .execute(
                    "DELETE FROM pending_interactions WHERE agent_session_id = ?1",
                    params![id],
                )
                .map_err(|err| RepositoryError::new(format!("cleanup interactions: {err}")))?;
            deleted_turns += tx
                .execute("DELETE FROM turns WHERE agent_session_id = ?1", params![id])
                .map_err(|err| RepositoryError::new(format!("cleanup turns: {err}")))?;
        }
    }
    let mut deleted_sessions = 0;
    for id in &sessions {
        deleted_sessions += tx
            .execute("DELETE FROM agent_sessions WHERE id = ?1", params![id])
            .map_err(|err| RepositoryError::new(format!("cleanup sessions: {err}")))?;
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
    tx.commit()
        .map_err(|err| RepositoryError::new(format!("cleanup commit: {err}")))?;
    Ok(CleanupReport {
        dry_run: false,
        audit_deleted: delete_audit,
        sessions: deleted_sessions,
        turns: deleted_turns,
        events: deleted_events,
        interactions: deleted_interactions,
        outbox: deleted_outbox,
    })
}
