use super::*;

#[derive(Default)]
struct TestDurableData {
    turns: Vec<Turn>,
    turn_origins: HashMap<TurnId, TurnOrigin>,
    final_replies: HashMap<TurnId, serde_json::Value>,
    card_bindings: HashMap<TurnId, larkline_contract::model::durable::CardDeckBinding>,
    unknown_reasons: HashMap<TurnId, String>,
    events: Vec<StoredEvent>,
    interactions: HashMap<InteractionId, PendingInteraction>,
    outbox: Vec<OutboxEntry>,
    agent_sessions: HashMap<AgentSessionRecordId, AgentSession>,
    inbound: HashSet<String>,
    chat_task_groups: HashMap<String, larkline_contract::model::ChatTaskGroup>,
    chat_task_states: HashMap<String, Vec<larkline_contract::ports::task::AgentTaskState>>,
}

#[derive(Default)]
pub struct TestDurableStore {
    data: StdMutex<TestDurableData>,
}

impl TestDurableStore {
    fn lock(&self) -> std::sync::MutexGuard<'_, TestDurableData> {
        self.data.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub fn turn_count(&self) -> usize {
        self.lock().turns.len()
    }

    pub fn event_count(&self) -> usize {
        self.lock().events.len()
    }

    pub fn turn_statuses(&self) -> Vec<TurnStatus> {
        self.lock().turns.iter().map(|turn| turn.status).collect()
    }

    pub fn agent_session(&self, id: &AgentSessionRecordId) -> Option<AgentSession> {
        self.lock().agent_sessions.get(id).cloned()
    }

    pub fn final_replies(&self) -> Vec<(TurnId, serde_json::Value)> {
        self.lock()
            .final_replies
            .iter()
            .map(|(id, payload)| (id.clone(), payload.clone()))
            .collect()
    }

    pub fn card_bindings(
        &self,
    ) -> Vec<(TurnId, larkline_contract::model::durable::CardDeckBinding)> {
        self.lock()
            .card_bindings
            .iter()
            .map(|(id, binding)| (id.clone(), binding.clone()))
            .collect()
    }
}

#[async_trait]
impl TurnRepository for TestDurableStore {
    async fn insert(&self, turn: &Turn) -> Result<(), RepositoryError> {
        let mut data = self.lock();
        if data.turns.iter().any(|existing| {
            existing.id == turn.id || existing.idempotency_key == turn.idempotency_key
        }) {
            return Err(RepositoryError::new("duplicate turn"));
        }
        data.turns.push(turn.clone());
        Ok(())
    }
    async fn get(&self, id: &TurnId) -> Result<Option<Turn>, RepositoryError> {
        Ok(self
            .lock()
            .turns
            .iter()
            .find(|turn| &turn.id == id)
            .cloned())
    }
    async fn find_by_idempotency_key(&self, key: &str) -> Result<Option<Turn>, RepositoryError> {
        Ok(self
            .lock()
            .turns
            .iter()
            .find(|turn| turn.idempotency_key == key)
            .cloned())
    }
    async fn update_status(
        &self,
        id: &TurnId,
        expected: TurnStatus,
        next: TurnStatus,
        error: Option<&KernelAgentError>,
    ) -> Result<bool, RepositoryError> {
        let mut data = self.lock();
        let Some(turn) = data.turns.iter_mut().find(|turn| &turn.id == id) else {
            return Ok(false);
        };
        if turn.status != expected {
            return Ok(false);
        }
        turn.status = next;
        turn.error = error.cloned();
        if next.is_terminal() {
            turn.completed_at = Some(chrono::Utc::now());
        }
        Ok(true)
    }
    async fn list_by_session(&self, session_id: &SessionId) -> Result<Vec<Turn>, RepositoryError> {
        Ok(self
            .lock()
            .turns
            .iter()
            .filter(|turn| &turn.session_id == session_id)
            .cloned()
            .collect())
    }
    async fn next_sequence(&self, session_id: &SessionId) -> Result<u64, RepositoryError> {
        Ok(self
            .lock()
            .turns
            .iter()
            .filter(|turn| &turn.session_id == session_id)
            .map(|turn| turn.sequence)
            .max()
            .unwrap_or(0)
            + 1)
    }
    async fn list_recoverable(&self) -> Result<Vec<RecoverableTurn>, RepositoryError> {
        let data = self.lock();
        Ok(data
            .turns
            .iter()
            .filter(|turn| !turn.status.is_terminal())
            .map(|turn| RecoverableTurn {
                turn: turn.clone(),
                provider_id: data
                    .agent_sessions
                    .get(&turn.agent_session_id)
                    .map(|session| session.provider_id)
                    .unwrap_or_else(|| ProviderId::new("unknown")),
                native_session_id: data
                    .agent_sessions
                    .get(&turn.agent_session_id)
                    .and_then(|session| session.native_session_id.clone()),
                runtime_id: None,
                origin: data.turn_origins.get(&turn.id).cloned(),
                final_reply: data.final_replies.get(&turn.id).cloned(),
                card_binding: data.card_bindings.get(&turn.id).cloned(),
            })
            .collect())
    }
    async fn update_status_with_reason(
        &self,
        id: &TurnId,
        expected: TurnStatus,
        next: TurnStatus,
        error: Option<&KernelAgentError>,
        unknown_reason: Option<&str>,
    ) -> Result<bool, RepositoryError> {
        let changed = self.update_status(id, expected, next, error).await?;
        if changed {
            let mut data = self.lock();
            if next == TurnStatus::Unknown {
                if let Some(reason) = unknown_reason {
                    data.unknown_reasons.insert(id.clone(), reason.to_string());
                }
            } else {
                data.unknown_reasons.remove(id);
            }
        }
        Ok(changed)
    }
    async fn save_final_reply(
        &self,
        id: &TurnId,
        payload: &serde_json::Value,
    ) -> Result<(), RepositoryError> {
        self.lock()
            .final_replies
            .insert(id.clone(), payload.clone());
        Ok(())
    }
    async fn save_card_binding(
        &self,
        id: &TurnId,
        binding: &larkline_contract::model::durable::CardDeckBinding,
    ) -> Result<(), RepositoryError> {
        self.lock()
            .card_bindings
            .insert(id.clone(), binding.clone());
        Ok(())
    }
    async fn card_binding(
        &self,
        id: &TurnId,
    ) -> Result<Option<larkline_contract::model::durable::CardDeckBinding>, RepositoryError> {
        Ok(self.lock().card_bindings.get(id).cloned())
    }
    async fn final_reply(&self, id: &TurnId) -> Result<Option<serde_json::Value>, RepositoryError> {
        Ok(self.lock().final_replies.get(id).cloned())
    }
    async fn unknown_reasons(
        &self,
        limit: usize,
    ) -> Result<Vec<(TurnId, String)>, RepositoryError> {
        Ok(self
            .lock()
            .unknown_reasons
            .iter()
            .take(limit)
            .map(|(id, reason)| (id.clone(), reason.clone()))
            .collect())
    }
    async fn save_origin(&self, id: &TurnId, origin: &TurnOrigin) -> Result<(), RepositoryError> {
        self.lock().turn_origins.insert(id.clone(), origin.clone());
        Ok(())
    }

    async fn origin(&self, id: &TurnId) -> Result<Option<TurnOrigin>, RepositoryError> {
        Ok(self.lock().turn_origins.get(id).cloned())
    }

    async fn count_unknown(&self) -> Result<usize, RepositoryError> {
        Ok(self
            .lock()
            .turns
            .iter()
            .filter(|turn| turn.status == TurnStatus::Unknown)
            .count())
    }

    async fn unknown_ids(&self, limit: usize) -> Result<Vec<TurnId>, RepositoryError> {
        Ok(self
            .lock()
            .turns
            .iter()
            .filter(|turn| turn.status == TurnStatus::Unknown)
            .take(limit)
            .map(|turn| turn.id.clone())
            .collect())
    }
}

#[async_trait]
impl EventRepository for TestDurableStore {
    async fn append(
        &self,
        event: &AgentEventEnvelope,
        persisted_at: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, RepositoryError> {
        let mut data = self.lock();
        if data
            .events
            .iter()
            .any(|existing| existing.envelope.event_id == event.event_id)
        {
            return Ok(false);
        }
        if data.events.iter().any(|existing| {
            existing.envelope.agent_session_id == event.agent_session_id
                && existing.envelope.sequence == event.sequence
        }) {
            return Err(RepositoryError::new("event sequence conflict"));
        }
        data.events.push(StoredEvent {
            envelope: event.clone(),
            persisted_at,
        });
        Ok(true)
    }
    async fn list_by_session(
        &self,
        session_id: &SessionId,
    ) -> Result<Vec<StoredEvent>, RepositoryError> {
        let mut events: Vec<_> = self
            .lock()
            .events
            .iter()
            .filter(|event| &event.envelope.session_id == session_id)
            .cloned()
            .collect();
        events.sort_by_key(|event| event.envelope.sequence);
        Ok(events)
    }
    async fn list_by_turn(&self, turn_id: &TurnId) -> Result<Vec<StoredEvent>, RepositoryError> {
        let mut events: Vec<_> = self
            .lock()
            .events
            .iter()
            .filter(|event| event.envelope.turn_id.as_ref() == Some(turn_id))
            .cloned()
            .collect();
        events.sort_by_key(|event| event.envelope.sequence);
        Ok(events)
    }
    async fn get(&self, event_id: &EventId) -> Result<Option<StoredEvent>, RepositoryError> {
        Ok(self
            .lock()
            .events
            .iter()
            .find(|event| &event.envelope.event_id == event_id)
            .cloned())
    }
    async fn latest_sequence(
        &self,
        agent_session_id: &AgentSessionRecordId,
    ) -> Result<Option<u64>, RepositoryError> {
        Ok(self
            .lock()
            .events
            .iter()
            .filter(|event| &event.envelope.agent_session_id == agent_session_id)
            .map(|event| event.envelope.sequence)
            .max())
    }
    async fn prune_before(
        &self,
        cutoff: chrono::DateTime<chrono::Utc>,
        retain_critical: bool,
    ) -> Result<usize, RepositoryError> {
        let mut data = self.lock();
        let before = data.events.len();
        data.events.retain(|event| {
            event.persisted_at >= cutoff
                || (retain_critical
                    && crate::durable::events::ingestor::is_critical_event(&event.envelope.event))
        });
        Ok(before - data.events.len())
    }
}

#[async_trait]
impl InteractionRepository for TestDurableStore {
    async fn insert(&self, interaction: &PendingInteraction) -> Result<(), RepositoryError> {
        let mut data = self.lock();
        if data.interactions.contains_key(&interaction.id) {
            return Err(RepositoryError::new("interaction already exists"));
        }
        data.interactions
            .insert(interaction.id.clone(), interaction.clone());
        Ok(())
    }
    async fn get(&self, id: &InteractionId) -> Result<Option<PendingInteraction>, RepositoryError> {
        Ok(self.lock().interactions.get(id).cloned())
    }
    async fn list_pending(&self) -> Result<Vec<PendingInteraction>, RepositoryError> {
        Ok(self
            .lock()
            .interactions
            .values()
            .filter(|interaction| !interaction.status.is_terminal())
            .cloned()
            .collect())
    }
    async fn list_by_turn(
        &self,
        turn_id: &TurnId,
    ) -> Result<Vec<PendingInteraction>, RepositoryError> {
        Ok(self
            .lock()
            .interactions
            .values()
            .filter(|interaction| &interaction.turn_id == turn_id)
            .cloned()
            .collect())
    }
    async fn resolve(
        &self,
        id: &InteractionId,
        status: InteractionStatus,
        responder_user_id: Option<&str>,
        response: Option<&InteractionResponse>,
        responded_at: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, RepositoryError> {
        let mut data = self.lock();
        let Some(interaction) = data.interactions.get_mut(id) else {
            return Ok(false);
        };
        if interaction.status.is_terminal() {
            return Ok(false);
        }
        interaction.status = status;
        interaction.responder_user_id = responder_user_id.map(str::to_string);
        interaction.response = response.cloned();
        interaction.responded_at = Some(responded_at);
        Ok(true)
    }
    async fn cancel_for_turn(
        &self,
        turn_id: &TurnId,
        reason: &str,
    ) -> Result<usize, RepositoryError> {
        let mut data = self.lock();
        let now = chrono::Utc::now();
        let mut count = 0;
        for interaction in data.interactions.values_mut() {
            if &interaction.turn_id == turn_id && !interaction.status.is_terminal() {
                interaction.status = InteractionStatus::Cancelled;
                interaction.response = Some(InteractionResponse::Cancelled {
                    reason: reason.to_string(),
                });
                interaction.responded_at = Some(now);
                count += 1;
            }
        }
        Ok(count)
    }
    async fn expire_due(
        &self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<usize, RepositoryError> {
        let mut data = self.lock();
        let mut count = 0;
        for interaction in data.interactions.values_mut() {
            if !interaction.status.is_terminal()
                && interaction.expires_at.is_some_and(|expires| expires <= now)
            {
                interaction.status = InteractionStatus::Expired;
                interaction.responded_at = Some(now);
                count += 1;
            }
        }
        Ok(count)
    }
}

#[async_trait]
impl OutboxRepository for TestDurableStore {
    async fn enqueue(&self, entry: &OutboxEntry) -> Result<bool, RepositoryError> {
        let mut data = self.lock();
        if data.outbox.iter().any(|existing| {
            existing.destination == entry.destination
                && existing.aggregate_id == entry.aggregate_id
                && existing.aggregate_version == entry.aggregate_version
        }) {
            return Ok(false);
        }
        data.outbox.push(entry.clone());
        Ok(true)
    }
    async fn oldest_active_created_at(
        &self,
    ) -> Result<Option<chrono::DateTime<chrono::Utc>>, RepositoryError> {
        Ok(self
            .lock()
            .outbox
            .iter()
            .filter(|entry| entry.status != OutboxStatus::Sent)
            .map(|entry| entry.created_at)
            .min())
    }

    async fn get(&self, id: &str) -> Result<Option<OutboxEntry>, RepositoryError> {
        Ok(self
            .lock()
            .outbox
            .iter()
            .find(|entry| entry.id == id)
            .cloned())
    }
    async fn due(
        &self,
        now: chrono::DateTime<chrono::Utc>,
        limit: usize,
    ) -> Result<Vec<OutboxEntry>, RepositoryError> {
        Ok(self
            .lock()
            .outbox
            .iter()
            .filter(|entry| entry.is_due(now))
            .take(limit)
            .cloned()
            .collect())
    }
    async fn claim(
        &self,
        id: &str,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Option<OutboxEntry>, RepositoryError> {
        let mut data = self.lock();
        let Some(entry) = data.outbox.iter_mut().find(|entry| entry.id == id) else {
            return Ok(None);
        };
        if !entry.is_due(now) {
            return Ok(None);
        }
        entry.status = OutboxStatus::Sending;
        entry.next_attempt_at = Some(now);
        Ok(Some(entry.clone()))
    }
    async fn mark_sent(
        &self,
        id: &str,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), RepositoryError> {
        if let Some(entry) = self.lock().outbox.iter_mut().find(|entry| entry.id == id) {
            entry.status = OutboxStatus::Sent;
            entry.sent_at = Some(now);
        }
        Ok(())
    }
    async fn mark_retry(
        &self,
        id: &str,
        attempts: u32,
        next: chrono::DateTime<chrono::Utc>,
        error: &str,
    ) -> Result<(), RepositoryError> {
        if let Some(entry) = self.lock().outbox.iter_mut().find(|entry| entry.id == id) {
            entry.status = OutboxStatus::Retry;
            entry.attempts = attempts;
            entry.next_attempt_at = Some(next);
            entry.last_error = Some(error.to_string());
        }
        Ok(())
    }
    async fn mark_dead_letter(&self, id: &str, error: &str) -> Result<(), RepositoryError> {
        if let Some(entry) = self.lock().outbox.iter_mut().find(|entry| entry.id == id) {
            entry.status = OutboxStatus::DeadLetter;
            entry.last_error = Some(error.to_string());
        }
        Ok(())
    }
    async fn mark_sent_if_claimed(
        &self,
        id: &str,
        claimed_at: Option<chrono::DateTime<chrono::Utc>>,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, RepositoryError> {
        let mut data = self.lock();
        let Some(entry) = data.outbox.iter_mut().find(|entry| entry.id == id) else {
            return Ok(false);
        };
        if entry.status != OutboxStatus::Sending
            || claimed_at.is_some_and(|ts| entry.next_attempt_at != Some(ts))
        {
            return Ok(false);
        }
        entry.status = OutboxStatus::Sent;
        entry.sent_at = Some(now);
        entry.last_error = None;
        Ok(true)
    }
    async fn mark_retry_if_claimed(
        &self,
        id: &str,
        claimed_at: Option<chrono::DateTime<chrono::Utc>>,
        attempts: u32,
        next: chrono::DateTime<chrono::Utc>,
        error: &str,
    ) -> Result<bool, RepositoryError> {
        let mut data = self.lock();
        let Some(entry) = data.outbox.iter_mut().find(|entry| entry.id == id) else {
            return Ok(false);
        };
        if entry.status != OutboxStatus::Sending
            || claimed_at.is_some_and(|ts| entry.next_attempt_at != Some(ts))
        {
            return Ok(false);
        }
        entry.status = OutboxStatus::Retry;
        entry.attempts = attempts;
        entry.next_attempt_at = Some(next);
        entry.last_error = Some(error.to_string());
        Ok(true)
    }
    async fn mark_dead_letter_if_claimed(
        &self,
        id: &str,
        claimed_at: Option<chrono::DateTime<chrono::Utc>>,
        error: &str,
    ) -> Result<bool, RepositoryError> {
        let mut data = self.lock();
        let Some(entry) = data.outbox.iter_mut().find(|entry| entry.id == id) else {
            return Ok(false);
        };
        if entry.status != OutboxStatus::Sending
            || claimed_at.is_some_and(|ts| entry.next_attempt_at != Some(ts))
        {
            return Ok(false);
        }
        entry.status = OutboxStatus::DeadLetter;
        entry.last_error = Some(error.to_string());
        Ok(true)
    }
    async fn pending_count(&self) -> Result<usize, RepositoryError> {
        Ok(self
            .lock()
            .outbox
            .iter()
            .filter(|entry| !matches!(entry.status, OutboxStatus::Sent | OutboxStatus::DeadLetter))
            .count())
    }

    async fn dead_letters(&self, limit: usize) -> Result<Vec<OutboxEntry>, RepositoryError> {
        Ok(self
            .lock()
            .outbox
            .iter()
            .filter(|entry| entry.status == OutboxStatus::DeadLetter)
            .take(limit)
            .cloned()
            .collect())
    }

    async fn dead_letter_count(&self) -> Result<usize, RepositoryError> {
        Ok(self
            .lock()
            .outbox
            .iter()
            .filter(|entry| entry.status == OutboxStatus::DeadLetter)
            .count())
    }

    async fn requeue_dead_letter(
        &self,
        id: &str,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, RepositoryError> {
        let mut data = self.lock();
        let Some(entry) = data
            .outbox
            .iter_mut()
            .find(|entry| entry.id == id && entry.status == OutboxStatus::DeadLetter)
        else {
            return Ok(false);
        };
        entry.status = OutboxStatus::Pending;
        entry.attempts = 0;
        entry.next_attempt_at = Some(now);
        entry.last_error = None;
        entry.sent_at = None;
        Ok(true)
    }

    async fn purge_dead_letters(&self, id: Option<&str>) -> Result<usize, RepositoryError> {
        let mut data = self.lock();
        let before = data.outbox.len();
        data.outbox.retain(|entry| {
            entry.status != OutboxStatus::DeadLetter || id.is_some_and(|target| entry.id != target)
        });
        Ok(before - data.outbox.len())
    }
}

#[async_trait]
impl AgentSessionRepository for TestDurableStore {
    async fn upsert(&self, session: &AgentSession) -> Result<(), RepositoryError> {
        self.lock()
            .agent_sessions
            .insert(session.id.clone(), session.clone());
        Ok(())
    }
    async fn get(
        &self,
        id: &AgentSessionRecordId,
    ) -> Result<Option<AgentSession>, RepositoryError> {
        Ok(self.lock().agent_sessions.get(id).cloned())
    }
    async fn list_by_session(
        &self,
        session_id: &SessionId,
    ) -> Result<Vec<AgentSession>, RepositoryError> {
        Ok(self
            .lock()
            .agent_sessions
            .values()
            .filter(|session| &session.session_id == session_id)
            .cloned()
            .collect())
    }
    async fn find_resumable(
        &self,
        session_id: &SessionId,
        provider_id: &ProviderId,
    ) -> Result<Option<AgentSession>, RepositoryError> {
        Ok(self
            .lock()
            .agent_sessions
            .values()
            .filter(|session| {
                &session.session_id == session_id
                    && &session.provider_id == provider_id
                    && session.native_session_id.is_some()
            })
            .max_by_key(|session| session.id.0.clone())
            .cloned())
    }
}

#[async_trait]
impl DurableTransactionPort for TestDurableStore {
    async fn begin_turn_atomic(
        &self,
        request: &larkline_contract::ports::durable::BeginTurnRequest,
    ) -> Result<larkline_contract::ports::durable::BeginTurnResult, RepositoryError> {
        let mut data = self.lock();
        if let Some(existing) = data
            .turns
            .iter()
            .find(|turn| turn.idempotency_key == request.idempotency_key)
            .cloned()
        {
            return Ok(larkline_contract::ports::durable::BeginTurnResult::Duplicate(existing));
        }
        data.agent_sessions
            .entry(request.agent_session.id.clone())
            .or_insert_with(|| request.agent_session.clone());
        let sequence = data
            .turns
            .iter()
            .filter(|turn| turn.session_id == request.session_id)
            .map(|turn| turn.sequence)
            .max()
            .unwrap_or(0)
            + 1;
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
        data.turns.push(turn.clone());
        if let Some(origin) = request.origin.as_ref() {
            data.turn_origins.insert(turn.id.clone(), origin.clone());
        }
        Ok(larkline_contract::ports::durable::BeginTurnResult::Created(
            turn,
        ))
    }

    async fn append_event_with_turn_transition(
        &self,
        event: &AgentEventEnvelope,
        persisted_at: chrono::DateTime<chrono::Utc>,
        transition: Option<&TurnTransition>,
    ) -> Result<EventWriteResult, RepositoryError> {
        let mut data = self.lock();
        if data.events.iter().any(|stored| {
            stored.envelope.event_id == event.event_id
                || (stored.envelope.agent_session_id == event.agent_session_id
                    && stored.envelope.sequence == event.sequence)
        }) {
            return Ok(EventWriteResult::default());
        }
        data.events.push(StoredEvent {
            envelope: event.clone(),
            persisted_at,
        });
        let mut turn_updated = false;
        if let Some(transition) = transition
            && transition.expected.can_transition_to(transition.next)
            && let Some(turn) = data
                .turns
                .iter_mut()
                .find(|turn| turn.id == transition.turn_id && turn.status == transition.expected)
        {
            turn.status = transition.next;
            turn.error = transition.error.clone();
            if transition.next.is_terminal() {
                turn.completed_at = Some(chrono::Utc::now());
            }
            turn_updated = true;
        }
        Ok(EventWriteResult {
            appended: true,
            turn_updated,
        })
    }

    async fn insert_interaction_with_turn_transition(
        &self,
        interaction: &PendingInteraction,
        transition: Option<&TurnTransition>,
    ) -> Result<InteractionWriteResult, RepositoryError> {
        let mut data = self.lock();
        if data.interactions.contains_key(&interaction.id) {
            return Err(RepositoryError::new("duplicate interaction"));
        }
        data.interactions
            .insert(interaction.id.clone(), interaction.clone());
        let mut turn_updated = false;
        if let Some(transition) = transition
            && transition.expected.can_transition_to(transition.next)
            && let Some(turn) = data
                .turns
                .iter_mut()
                .find(|turn| turn.id == transition.turn_id && turn.status == transition.expected)
        {
            turn.status = transition.next;
            turn.error = transition.error.clone();
            turn_updated = true;
        }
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
        responded_at: chrono::DateTime<chrono::Utc>,
        transition: Option<&TurnTransition>,
    ) -> Result<InteractionWriteResult, RepositoryError> {
        let mut data = self.lock();
        let Some(interaction) = data.interactions.get_mut(id) else {
            return Ok(InteractionWriteResult::default());
        };
        if interaction.status.is_terminal() {
            return Ok(InteractionWriteResult::default());
        }
        interaction.status = status;
        interaction.responder_user_id = responder_user_id.map(str::to_string);
        interaction.response = response.cloned();
        interaction.responded_at = Some(responded_at);
        let mut turn_updated = false;
        if let Some(transition) = transition
            && transition.expected.can_transition_to(transition.next)
            && let Some(turn) = data
                .turns
                .iter_mut()
                .find(|turn| turn.id == transition.turn_id && turn.status == transition.expected)
        {
            turn.status = transition.next;
            turn.error = transition.error.clone();
            turn_updated = true;
        }
        Ok(InteractionWriteResult {
            changed: true,
            turn_updated,
        })
    }

    async fn finalize_turn_with_outbox(
        &self,
        transition: &TurnTransition,
        outbox: &OutboxEntry,
    ) -> Result<TurnFinalizeResult, RepositoryError> {
        let mut data = self.lock();
        let Some(turn) = data
            .turns
            .iter_mut()
            .find(|turn| turn.id == transition.turn_id)
        else {
            return Ok(TurnFinalizeResult::default());
        };
        let allowed = transition.expected.can_transition_to(transition.next)
            || (transition.next == TurnStatus::Cancelled
                && transition
                    .expected
                    .can_transition_to(TurnStatus::Cancelling));
        if turn.status != transition.expected || !allowed {
            return Ok(TurnFinalizeResult::default());
        }
        turn.status = transition.next;
        turn.error = transition.error.clone();
        if transition.next.is_terminal() {
            turn.completed_at = Some(chrono::Utc::now());
        }
        let duplicate = data.outbox.iter().any(|existing| {
            existing.destination == outbox.destination
                && existing.aggregate_id == outbox.aggregate_id
                && existing.aggregate_version == outbox.aggregate_version
        });
        let outbox_enqueued = if duplicate {
            false
        } else {
            data.outbox.push(outbox.clone());
            true
        };
        Ok(TurnFinalizeResult {
            turn_updated: true,
            outbox_enqueued,
        })
    }
}

#[async_trait]
impl InboundMessageRepository for TestDurableStore {
    async fn mark_seen(
        &self,
        message_id: &str,
        _scope: &str,
        _received_at: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, RepositoryError> {
        Ok(self.lock().inbound.insert(message_id.to_string()))
    }
}

#[derive(Default)]
pub struct TestOutboxTransport {
    pub(super) deliveries: StdMutex<Vec<OutboxEntry>>,
    failures: std::sync::atomic::AtomicUsize,
}

impl TestOutboxTransport {
    pub fn fail_next(&self, count: usize) {
        self.failures
            .store(count, std::sync::atomic::Ordering::SeqCst);
    }
}

#[async_trait]
impl OutboxTransport for TestOutboxTransport {
    async fn deliver(&self, entry: &OutboxEntry, _key: &str) -> Result<(), OutboxTransportError> {
        let failures = self
            .failures
            .fetch_update(
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
                |remaining| remaining.checked_sub(1),
            )
            .is_ok();
        if failures {
            return Err(OutboxTransportError::retryable(
                "injected outbox transport failure",
            ));
        }
        self.deliveries
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(entry.clone());
        Ok(())
    }
}
#[async_trait]
impl DurableMaintenancePort for TestDurableStore {
    async fn cleanup_before(
        &self,
        _session_cutoff: Option<chrono::DateTime<chrono::Utc>>,
        outbox_cutoff: Option<chrono::DateTime<chrono::Utc>>,
        _inbound_cutoff: Option<chrono::DateTime<chrono::Utc>>,
        _operations_cutoff: Option<chrono::DateTime<chrono::Utc>>,
        delete_audit: bool,
        dry_run: bool,
    ) -> Result<CleanupReport, RepositoryError> {
        let mut data = self.lock();
        let is_old_settled = |entry: &OutboxEntry| {
            matches!(
                entry.status,
                larkline_contract::model::durable::OutboxStatus::Sent
                    | larkline_contract::model::durable::OutboxStatus::DeadLetter
            ) && outbox_cutoff.is_some_and(|cutoff| entry.created_at < cutoff)
        };
        let outbox_candidates = data
            .outbox
            .iter()
            .filter(|entry| is_old_settled(entry))
            .count();
        if !dry_run && outbox_candidates > 0 {
            data.outbox.retain(|entry| !is_old_settled(entry));
        }
        Ok(CleanupReport {
            dry_run,
            audit_deleted: delete_audit,
            outbox: outbox_candidates,
            ..CleanupReport::default()
        })
    }
}
impl larkline_contract::ports::task::ChatTaskRepository for TestDurableStore {
    fn save_group(
        &self,
        group: &larkline_contract::model::ChatTaskGroup,
    ) -> Result<(), RepositoryError> {
        self.lock()
            .chat_task_groups
            .insert(group.id.clone(), group.clone());
        Ok(())
    }

    fn load_groups(&self) -> Result<Vec<larkline_contract::model::ChatTaskGroup>, RepositoryError> {
        Ok(self.lock().chat_task_groups.values().cloned().collect())
    }

    fn save_states(
        &self,
        group_id: &str,
        states: &[larkline_contract::ports::task::AgentTaskState],
    ) -> Result<(), RepositoryError> {
        self.lock()
            .chat_task_states
            .insert(group_id.to_string(), states.to_vec());
        Ok(())
    }

    fn load_states(
        &self,
        group_id: &str,
    ) -> Result<Vec<larkline_contract::ports::task::AgentTaskState>, RepositoryError> {
        Ok(self
            .lock()
            .chat_task_states
            .get(group_id)
            .cloned()
            .unwrap_or_default())
    }
}
