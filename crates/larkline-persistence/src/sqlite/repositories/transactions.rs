use super::*;

#[async_trait]
impl DurableTransactionPort for SqliteStore {
    async fn begin_turn_atomic(
        &self,
        request: &BeginTurnRequest,
    ) -> Result<BeginTurnResult, RepositoryError> {
        let request = request.clone();
        self.run_blocking(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(repo_err)?;
            if let Some(existing) = find_turn_by_idempotency_key(&tx, &request.idempotency_key)? {
                return Ok(BeginTurnResult::Duplicate(existing));
            }
            let now = codec::fmt_ts(request.started_at);
            // Ensure logical session row exists so referential integrity holds.
            tx.execute(
                "INSERT OR IGNORE INTO sessions \
                 (id, conversation_id, workspace_id, active_provider_id, status, created_at, updated_at) \
                 VALUES (?1, ?2, ?3, ?4, 'active', ?5, ?5)",
                params![
                    request.session_id.as_str(),
                    request.conversation_id.as_str(),
                    request.workspace_id.as_str(),
                    request.agent_session.provider_id.as_str(),
                    now,
                ],
            )
            .map_err(repo_err)?;

            if get_agent_session(&tx, &request.agent_session.id)?.is_none() {
                upsert_agent_session(&tx, &request.agent_session)?;
            }

            let sequence = next_turn_sequence(&tx, &request.session_id)?;
            let turn = Turn {
                id: request.turn_id.clone(),
                session_id: request.session_id.clone(),
                agent_session_id: request.agent_session.id.clone(),
                sequence,
                status: TurnStatus::Running,
                idempotency_key: request.idempotency_key.clone(),
                started_at: Some(request.started_at),
                completed_at: None,
                error: None,
            };
            let inserted = tx
                .execute(
                    "INSERT INTO turns \
                     (id, session_id, agent_session_id, sequence, status, idempotency_key, input_json, error_json, started_at, completed_at, created_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, ?8, NULL, ?8)",
                    params![
                        turn.id.as_str(),
                        turn.session_id.as_str(),
                        turn.agent_session_id.as_str(),
                        turn.sequence as i64,
                        codec::turn_status_str(turn.status),
                        turn.idempotency_key,
                        "{}",
                        now,
                    ],
                )
                .map_err(repo_err)?;
            if inserted != 1 {
                if let Some(existing) =
                    find_turn_by_idempotency_key(&tx, &request.idempotency_key)?
                {
                    return Ok(BeginTurnResult::Duplicate(existing));
                }
                return Err(RepositoryError::new("turn insert affected 0 rows"));
            }
            if let Some(origin) = request.origin.as_ref() {
                tx.execute(
                    "INSERT INTO turn_origins (turn_id, profile_id, scope, chat_id, source_message_id, reply_mode, created_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
                     ON CONFLICT(turn_id) DO UPDATE SET profile_id = excluded.profile_id, \
                         scope = excluded.scope, chat_id = excluded.chat_id, \
                         source_message_id = excluded.source_message_id, reply_mode = excluded.reply_mode",
                    params![
                        turn.id.as_str(),
                        origin.profile_id.as_str(),
                        origin.scope,
                        origin.chat_id,
                        origin.source_message_id,
                        origin.reply_mode,
                        now,
                    ],
                )
                .map_err(repo_err)?;
            }
            tx.commit().map_err(repo_err)?;
            Ok(BeginTurnResult::Created(turn))
        })
        .await
    }

    async fn append_event_with_turn_transition(
        &self,
        event: &AgentEventEnvelope,
        persisted_at: DateTime<Utc>,
        transition: Option<&TurnTransition>,
    ) -> Result<EventWriteResult, RepositoryError> {
        let event = event.clone();
        let transition = transition.cloned();
        self.run_blocking(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(repo_err)?;
            let appended = append_event(&tx, &event, persisted_at)?;
            let mut turn_updated = false;
            if appended && let Some(transition) = transition.as_ref() {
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
        })
        .await
    }

    async fn insert_interaction_with_turn_transition(
        &self,
        interaction: &PendingInteraction,
        transition: Option<&TurnTransition>,
    ) -> Result<InteractionWriteResult, RepositoryError> {
        let interaction = interaction.clone();
        let transition = transition.cloned();
        self.run_blocking(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(repo_err)?;
            insert_interaction(&tx, &interaction)?;
            let mut turn_updated = false;
            if let Some(transition) = transition.as_ref() {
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
        })
        .await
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
        let id = id.clone();
        let responder_user_id = responder_user_id.map(str::to_string);
        let response = response.cloned();
        let transition = transition.cloned();
        self.run_blocking(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(repo_err)?;
            let changed = resolve_interaction(
                &tx,
                &id,
                status,
                responder_user_id.as_deref(),
                response.as_ref(),
                responded_at,
            )?;
            let mut turn_updated = false;
            if changed && let Some(transition) = transition.as_ref() {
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
        })
        .await
    }

    async fn finalize_turn_with_outbox(
        &self,
        transition: &TurnTransition,
        outbox: &OutboxEntry,
    ) -> Result<TurnFinalizeResult, RepositoryError> {
        let transition = transition.clone();
        let outbox = outbox.clone();
        self.run_blocking(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(repo_err)?;
            let turn_updated = update_turn_status(
                &tx,
                &transition.turn_id,
                transition.expected,
                transition.next,
                transition.error.as_ref(),
            )?;
            let outbox_enqueued = if turn_updated {
                enqueue_outbox(&tx, &outbox)?
            } else {
                false
            };
            tx.commit().map_err(repo_err)?;
            Ok(TurnFinalizeResult {
                turn_updated,
                outbox_enqueued,
            })
        })
        .await
    }
}
