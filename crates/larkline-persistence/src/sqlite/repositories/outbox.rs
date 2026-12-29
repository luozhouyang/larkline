use super::*;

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
    status: Option<larkline_contract::model::durable::OutboxStatus>,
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

#[async_trait]
impl OutboxRepository for SqliteStore {
    async fn enqueue(&self, entry: &OutboxEntry) -> Result<bool, RepositoryError> {
        let conn = self.lock_conn();
        enqueue_outbox(&conn, entry)
    }

    async fn recent(
        &self,
        status: Option<larkline_contract::model::durable::OutboxStatus>,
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
