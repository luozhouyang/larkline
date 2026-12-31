use super::*;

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

fn encode_sanitized_event(
    event: &AgentEventEnvelope,
) -> Result<(String, Option<String>), RepositoryError> {
    let mut event_value = serde_json::to_value(&event.event)
        .map_err(|err| RepositoryError::new(format!("encode agent event: {err}")))?;
    codec::scrub_payload(&mut event_value);
    let payload_json = serde_json::to_string(&event_value)
        .map_err(|err| RepositoryError::new(format!("encode agent event: {err}")))?;
    let native_json = event
        .native
        .as_ref()
        .map(|native| {
            let mut value = serde_json::to_value(native)
                .map_err(|err| RepositoryError::new(format!("encode native event: {err}")))?;
            codec::scrub_payload(&mut value);
            serde_json::to_string(&value)
                .map_err(|err| RepositoryError::new(format!("encode native event: {err}")))
        })
        .transpose()?;
    Ok((payload_json, native_json))
}

fn sanitize_event_for_compare(
    event: &AgentEventEnvelope,
    payload_json: &str,
    native_json: Option<&str>,
) -> Result<AgentEventEnvelope, RepositoryError> {
    let sanitized_event: AgentEvent = serde_json::from_str(payload_json)
        .map_err(|err| RepositoryError::new(format!("decode scrubbed agent event: {err}")))?;
    let sanitized_native = native_json
        .map(|raw| {
            serde_json::from_str::<NativeEventPayload>(raw)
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
    let (payload_json, native_json) = encode_sanitized_event(event)?;

    // Attempt INSERT directly without a redundant pre-SELECT on the hot path.
    // Only inspect existing rows when a PRIMARY KEY (event_id) or UNIQUE
    // (agent_session_id, sequence) constraint triggers.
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
                let sanitized =
                    sanitize_event_for_compare(event, &payload_json, native_json.as_deref())?;
                if existing.envelope == sanitized {
                    return Ok(false);
                }
                return Err(RepositoryError::new(format!(
                    "event sequence conflict for agent session `{}` at sequence {}",
                    event.agent_session_id, event.sequence
                )));
            }
            if get_event(conn, &event.event_id)?.is_some() {
                return Ok(false);
            }
            Err(repo_err(error))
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
        // Must match `larkline_core::durable::events::ingestor::is_critical_event`.
        "DELETE FROM events WHERE persisted_at < ?1 AND event_type NOT IN \
         ('session_started','session_resumed','session_ended','turn_started', \
          'turn_completed','turn_failed','turn_cancelled','message_started', \
          'message_completed','tool_started','tool_completed','permission_requested', \
          'question_requested','plan_updated','diff_updated','notice')"
    } else {
        "DELETE FROM events WHERE persisted_at < ?1"
    };
    conn.execute(sql, params![codec::fmt_ts(cutoff)])
        .map_err(repo_err)
}

#[async_trait]
impl EventRepository for SqliteStore {
    async fn append(
        &self,
        event: &AgentEventEnvelope,
        persisted_at: DateTime<Utc>,
    ) -> Result<bool, RepositoryError> {
        let event = event.clone();
        self.run_blocking(move |conn| append_event(conn, &event, persisted_at))
            .await
    }

    async fn list_by_session(
        &self,
        session_id: &SessionId,
    ) -> Result<Vec<StoredEvent>, RepositoryError> {
        let session_id = session_id.clone();
        self.run_blocking(move |conn| list_events_by_session(conn, &session_id))
            .await
    }

    async fn list_by_turn(&self, turn_id: &TurnId) -> Result<Vec<StoredEvent>, RepositoryError> {
        let turn_id = turn_id.clone();
        self.run_blocking(move |conn| list_events_by_turn(conn, &turn_id))
            .await
    }

    async fn get(&self, event_id: &EventId) -> Result<Option<StoredEvent>, RepositoryError> {
        let event_id = event_id.clone();
        self.run_blocking(move |conn| get_event(conn, &event_id))
            .await
    }

    async fn latest_sequence(
        &self,
        agent_session_id: &AgentSessionRecordId,
    ) -> Result<Option<u64>, RepositoryError> {
        let agent_session_id = agent_session_id.clone();
        self.run_blocking(move |conn| latest_event_sequence(conn, &agent_session_id))
            .await
    }

    async fn prune_before(
        &self,
        cutoff: DateTime<Utc>,
        retain_critical: bool,
    ) -> Result<usize, RepositoryError> {
        self.run_blocking(move |conn| prune_events_before(conn, cutoff, retain_critical))
            .await
    }
}
