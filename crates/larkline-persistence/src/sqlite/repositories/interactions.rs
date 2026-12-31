use super::*;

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

#[async_trait]
impl InteractionRepository for SqliteStore {
    async fn insert(&self, interaction: &PendingInteraction) -> Result<(), RepositoryError> {
        let interaction = interaction.clone();
        self.run_blocking(move |conn| insert_interaction(conn, &interaction))
            .await
    }

    async fn get(&self, id: &InteractionId) -> Result<Option<PendingInteraction>, RepositoryError> {
        let id = id.clone();
        self.run_blocking(move |conn| get_interaction(conn, &id))
            .await
    }

    async fn list_pending(&self) -> Result<Vec<PendingInteraction>, RepositoryError> {
        self.run_blocking(|conn| list_pending_interactions(conn))
            .await
    }

    async fn list_filtered(
        &self,
        status: Option<InteractionStatus>,
        since: Option<DateTime<Utc>>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<PendingInteraction>, RepositoryError> {
        self.run_blocking(move |conn| {
            let mut sql =
                format!("SELECT {INTERACTION_COLUMNS} FROM pending_interactions WHERE 1=1");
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
            let refs: Vec<&dyn rusqlite::ToSql> =
                values.iter().map(|value| value.as_ref()).collect();
            let mut stmt = conn.prepare(&sql).map_err(repo_err)?;
            let rows = stmt
                .query_map(refs.as_slice(), interaction_row_from_query)
                .map_err(repo_err)?
                .collect::<Result<Vec<InteractionRow>, _>>()
                .map_err(repo_err)?;
            rows.into_iter().map(parse_interaction).collect()
        })
        .await
    }

    async fn list_by_turn(
        &self,
        turn_id: &TurnId,
    ) -> Result<Vec<PendingInteraction>, RepositoryError> {
        let turn_id = turn_id.clone();
        self.run_blocking(move |conn| list_interactions_by_turn(conn, &turn_id))
            .await
    }

    async fn resolve(
        &self,
        id: &InteractionId,
        status: InteractionStatus,
        responder_user_id: Option<&str>,
        response: Option<&InteractionResponse>,
        responded_at: DateTime<Utc>,
    ) -> Result<bool, RepositoryError> {
        let id = id.clone();
        let responder_user_id = responder_user_id.map(str::to_string);
        let response = response.cloned();
        self.run_blocking(move |conn| {
            resolve_interaction(
                conn,
                &id,
                status,
                responder_user_id.as_deref(),
                response.as_ref(),
                responded_at,
            )
        })
        .await
    }

    async fn cancel_for_turn(
        &self,
        turn_id: &TurnId,
        reason: &str,
    ) -> Result<usize, RepositoryError> {
        let turn_id = turn_id.clone();
        let reason = reason.to_string();
        self.run_blocking(move |conn| cancel_interactions_for_turn(conn, &turn_id, &reason))
            .await
    }

    async fn expire_due(&self, now: DateTime<Utc>) -> Result<usize, RepositoryError> {
        self.run_blocking(move |conn| expire_due_interactions(conn, now))
            .await
    }
}
