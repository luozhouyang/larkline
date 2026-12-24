use super::*;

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
