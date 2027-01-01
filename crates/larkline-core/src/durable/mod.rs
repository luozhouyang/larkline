//! Live durable runtime coordinator for unified AgentDriver runs.
//!
//! Core allocates stable Session / AgentSession / Turn identifiers, records
//! every unified event through ownership validation, sequence assignment and
//! SQLite persistence, and exposes the folded [`ConversationView`] for
//! rendering.

pub mod events;
pub mod outbox;
pub mod recovery;
pub mod retention;

use std::path::PathBuf;
use std::sync::Arc;

use chrono::{Duration, Utc};
use serde_json::json;

use larkline_kernel::domain::agent_event::{AgentEvent, AgentEventEnvelope};
use larkline_kernel::domain::{
    AgentError, AgentErrorKind, AgentSession, AgentSessionRecordId, AgentSessionStatus,
    AgentTransport, EventId, ProfileId, ProviderId, Resumability, SessionId, Turn, TurnId,
    TurnStatus,
};

use crate::durable::events::{
    dispatcher::EventDispatcher,
    ingestor::{BackpressureStatus, EventIngestor},
    ownership::EventOwnership,
};
use larkline_contract::model::durable::OutboxEntry;
use larkline_contract::model::view_model::ConversationView;
use larkline_contract::ports::durable::{
    AgentSessionRepository, BeginTurnRequest, BeginTurnResult, DurableMaintenancePort,
    DurableTransactionPort, EventRepository, InboundMessageRepository, InteractionRepository,
    OutboxRepository, TurnRepository, TurnTransition,
};
use larkline_contract::ports::repositories::RepositoryError;

/// Map a provider failure to its durable terminal status. A confirmed process
/// exit is an unconfirmable/crashed turn (`Unknown`, replay-blocked) rather
/// than an ordinary completed failure.
pub fn failure_turn_status(error: &AgentError) -> TurnStatus {
    if error.kind == Some(AgentErrorKind::ProcessExited) {
        TurnStatus::Unknown
    } else {
        TurnStatus::Failed
    }
}

#[derive(Clone)]
pub struct DurableRuntime {
    pub turns: Arc<dyn TurnRepository>,
    pub events: Arc<dyn EventRepository>,
    pub interactions: Arc<dyn InteractionRepository>,
    pub outbox: Arc<dyn OutboxRepository>,
    pub agent_sessions: Arc<dyn AgentSessionRepository>,
    pub inbound: Arc<dyn InboundMessageRepository>,
    pub ownership: EventOwnership,
    pub ingestor: Arc<EventIngestor>,
    pub dispatcher: Arc<EventDispatcher>,
    transactions: Option<Arc<dyn DurableTransactionPort>>,
    maintenance: Option<Arc<dyn DurableMaintenancePort>>,
}

/// Result of beginning one durable run.
pub enum BeginRun {
    Active(Box<DurableRun>),
    /// The exact inbound/run idempotency key already created a turn; callers
    /// must not execute the prompt again.
    Duplicate(Turn),
}

/// Read-only durable counts surfaced by in-chat `/doctor`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DurableDiagnostics {
    pub outbox_pending: usize,
    pub outbox_dead_letters: usize,
    pub interactions_pending: usize,
    pub turns_unknown: usize,
    pub oldest_outbox_age_secs: Option<i64>,
    pub oldest_interaction_age_secs: Option<i64>,
    pub unknown_turn_ids: Vec<String>,
    pub unknown_turn_reasons: Vec<String>,
    pub dead_letter_recent: Vec<String>,
    pub maintenance: larkline_contract::ports::durable::MaintenanceDiagnostics,
}

/// Input for starting a durable run, including optional crash-recovery origin.
pub struct BeginRunRequest<'a> {
    pub scope: &'a str,
    pub provider: ProviderId,
    pub transport: AgentTransport,
    pub cwd: PathBuf,
    pub idempotency_key: &'a str,
    pub interaction_timeout: std::time::Duration,
    pub origin: Option<larkline_contract::model::durable::TurnOrigin>,
}

impl DurableRuntime {
    pub fn new(
        turns: Arc<dyn TurnRepository>,
        events: Arc<dyn EventRepository>,
        interactions: Arc<dyn InteractionRepository>,
        outbox: Arc<dyn OutboxRepository>,
        agent_sessions: Arc<dyn AgentSessionRepository>,
        inbound: Arc<dyn InboundMessageRepository>,
    ) -> Self {
        Self::build(
            turns,
            events,
            interactions,
            outbox,
            agent_sessions,
            inbound,
            None,
        )
    }

    /// Build a durable runtime whose event ingestion can atomically pair
    /// terminal event appends with turn status transitions.
    pub fn with_transactions(
        turns: Arc<dyn TurnRepository>,
        events: Arc<dyn EventRepository>,
        interactions: Arc<dyn InteractionRepository>,
        outbox: Arc<dyn OutboxRepository>,
        agent_sessions: Arc<dyn AgentSessionRepository>,
        inbound: Arc<dyn InboundMessageRepository>,
        transactions: Arc<dyn DurableTransactionPort>,
    ) -> Self {
        Self::build(
            turns,
            events,
            interactions,
            outbox,
            agent_sessions,
            inbound,
            Some(transactions),
        )
    }

    fn build(
        turns: Arc<dyn TurnRepository>,
        events: Arc<dyn EventRepository>,
        interactions: Arc<dyn InteractionRepository>,
        outbox: Arc<dyn OutboxRepository>,
        agent_sessions: Arc<dyn AgentSessionRepository>,
        inbound: Arc<dyn InboundMessageRepository>,
        transactions: Option<Arc<dyn DurableTransactionPort>>,
    ) -> Self {
        let ownership = EventOwnership::new();
        let mut ingestor = EventIngestor::new(Arc::clone(&events), ownership.clone());
        if let Some(transactions) = transactions.as_ref() {
            ingestor = ingestor.with_transactions(Arc::clone(transactions));
        }
        Self {
            turns,
            events,
            interactions,
            outbox,
            agent_sessions,
            inbound,
            ownership,
            ingestor: Arc::new(ingestor),
            dispatcher: Arc::new(EventDispatcher::new()),
            transactions,
            maintenance: None,
        }
    }

    pub fn transactions(&self) -> Option<Arc<dyn DurableTransactionPort>> {
        self.transactions.clone()
    }

    /// Attach durable maintenance cleanup for scheduled retention passes.
    pub fn with_maintenance(mut self, maintenance: Arc<dyn DurableMaintenancePort>) -> Self {
        self.maintenance = Some(maintenance);
        self
    }

    pub fn maintenance(&self) -> Option<Arc<dyn DurableMaintenancePort>> {
        self.maintenance.clone()
    }

    pub fn backpressure_status(&self) -> BackpressureStatus {
        self.ingestor.backpressure_status()
    }

    /// Aggregate pending outbox/interactions and unknown turns for diagnostics.
    pub async fn diagnostics(&self) -> Result<DurableDiagnostics, RepositoryError> {
        let now = Utc::now();
        let outbox_pending = self.outbox.pending_count().await?;
        let outbox_dead_letters = self.outbox.dead_letter_count().await?;
        let pending_interactions = self.interactions.list_pending().await?;
        let interactions_pending = pending_interactions.len();
        let oldest_interaction_age_secs = pending_interactions
            .iter()
            .map(|interaction| interaction.requested_at)
            .min()
            .map(|requested_at| (now - requested_at).num_seconds().max(0));
        let oldest_outbox_age_secs = self
            .outbox
            .oldest_active_created_at()
            .await?
            .map(|created_at| (now - created_at).num_seconds().max(0));
        let turns_unknown = self.turns.count_unknown().await?;
        let unknown_turn_id_values = self.turns.unknown_ids(5).await?;
        let structured_reasons: std::collections::HashMap<_, _> = self
            .turns
            .unknown_reasons(usize::MAX)
            .await?
            .into_iter()
            .collect();
        let unknown_turn_reasons = {
            let mut reasons = Vec::with_capacity(unknown_turn_id_values.len());
            for id in &unknown_turn_id_values {
                let reason = match structured_reasons.get(id) {
                    Some(reason) => reason.clone(),
                    None => match self.turns.get(id).await? {
                        Some(turn) => {
                            larkline_contract::model::durable::classify_unknown_turn(&turn)
                                .as_str()
                                .to_string()
                        }
                        None => "missing_turn".to_string(),
                    },
                };
                reasons.push(format!("{}:{reason}", id.as_str()));
            }
            reasons
        };
        let unknown_turn_ids = unknown_turn_id_values
            .into_iter()
            .map(|id| id.as_str().to_string())
            .collect();
        let dead_letter_recent = self
            .outbox
            .dead_letters(5)
            .await?
            .into_iter()
            .map(|entry| {
                format!(
                    "{}: {}",
                    entry.id,
                    entry.last_error.as_deref().unwrap_or("-")
                )
            })
            .collect();
        let maintenance = match self.maintenance.as_ref() {
            Some(maintenance) => maintenance.diagnostics().await?,
            None => larkline_contract::ports::durable::MaintenanceDiagnostics::default(),
        };
        Ok(DurableDiagnostics {
            outbox_pending,
            outbox_dead_letters,
            interactions_pending,
            turns_unknown,
            oldest_outbox_age_secs,
            oldest_interaction_age_secs,
            unknown_turn_ids,
            unknown_turn_reasons,
            dead_letter_recent,
            maintenance,
        })
    }

    pub async fn mark_inbound_seen(
        &self,
        message_id: &str,
        scope: &str,
    ) -> Result<bool, RepositoryError> {
        self.inbound.mark_seen(message_id, scope, Utc::now()).await
    }

    /// Persist one platform effect for at-least-once delivery by the outbox
    /// dispatcher. The payload is understood by the CLI transport adapter.
    pub async fn enqueue_platform_effect(
        &self,
        profile_id: &str,
        turn_id: &str,
        destination: &str,
        payload: serde_json::Value,
    ) -> Result<bool, RepositoryError> {
        let now = Utc::now();
        let entry = OutboxEntry {
            id: format!("outbox-{}", uuid::Uuid::new_v4()),
            profile_id: ProfileId::new(profile_id),
            conversation_id: None,
            aggregate_id: format!("{turn_id}:{}", uuid::Uuid::new_v4()),
            aggregate_version: 1,
            destination: destination.to_string(),
            payload,
            status: larkline_contract::model::durable::OutboxStatus::Pending,
            attempts: 0,
            next_attempt_at: None,
            last_error: None,
            created_at: now,
            sent_at: None,
        };
        self.outbox.enqueue(&entry).await
    }

    /// Build the deterministic final-reply outbox entry for a turn. The
    /// aggregate key and id are derived from the turn id so retries cannot
    /// enqueue a second final reply.
    pub fn final_platform_effect_entry(
        &self,
        profile_id: &str,
        turn_id: &str,
        destination: &str,
        payload: serde_json::Value,
    ) -> OutboxEntry {
        let now = Utc::now();
        OutboxEntry {
            id: format!("outbox-final-{turn_id}"),
            profile_id: ProfileId::new(profile_id),
            conversation_id: None,
            aggregate_id: format!("{turn_id}:final"),
            aggregate_version: 1,
            destination: destination.to_string(),
            payload,
            status: larkline_contract::model::durable::OutboxStatus::Pending,
            attempts: 0,
            next_attempt_at: None,
            last_error: None,
            created_at: now,
            sent_at: None,
        }
    }

    /// Allocate run identifiers and durably create the session/turn records.
    pub async fn begin_run(
        &self,
        scope: &str,
        provider: ProviderId,
        transport: AgentTransport,
        cwd: PathBuf,
        idempotency_key: &str,
        interaction_timeout: std::time::Duration,
    ) -> Result<BeginRun, RepositoryError> {
        self.begin_run_with_origin(BeginRunRequest {
            scope,
            provider,
            transport,
            cwd,
            idempotency_key,
            interaction_timeout,
            origin: None,
        })
        .await
    }

    /// Like [`Self::begin_run`] but records origin metadata used by crash
    /// recovery to rebuild the deterministic final reply destination.
    pub async fn begin_run_with_origin(
        &self,
        request: BeginRunRequest<'_>,
    ) -> Result<BeginRun, RepositoryError> {
        let BeginRunRequest {
            scope,
            provider,
            transport,
            cwd,
            idempotency_key,
            interaction_timeout,
            origin,
        } = request;
        let provider_id = provider;
        let session_id = SessionId::new(format!("session:{scope}"));
        let agent_session_id =
            AgentSessionRecordId::new(format!("agent-session:{scope}:{}", provider_id));
        let turn_id = TurnId::new(format!("turn:{}", uuid::Uuid::new_v4()));
        let started_at = Utc::now();
        let agent_session = AgentSession {
            id: agent_session_id.clone(),
            session_id: session_id.clone(),
            provider_id,
            transport,
            native_session_id: None,
            runtime_id: None,
            cwd_at_creation: cwd.clone(),
            resumability: Resumability::Unknown,
            status: AgentSessionStatus::Active,
            metadata: json!({}),
        };

        if let Some(transactions) = self.transactions.as_ref() {
            let tx_req = BeginTurnRequest {
                session_id: session_id.clone(),
                conversation_id: larkline_kernel::domain::ConversationScopeId::new(scope),
                workspace_id: larkline_kernel::domain::WorkspaceId::new(format!(
                    "workspace:{}",
                    cwd.display()
                )),
                agent_session,
                turn_id: turn_id.clone(),
                idempotency_key: idempotency_key.to_string(),
                started_at,
                origin,
            };
            match transactions.begin_turn_atomic(&tx_req).await? {
                BeginTurnResult::Duplicate(existing) => return Ok(BeginRun::Duplicate(existing)),
                BeginTurnResult::Created(_) => {}
            }
        } else {
            if let Some(existing) = self.turns.find_by_idempotency_key(idempotency_key).await? {
                return Ok(BeginRun::Duplicate(existing));
            }
            if self.agent_sessions.get(&agent_session_id).await?.is_none() {
                self.agent_sessions.upsert(&agent_session).await?;
            }
            let sequence = self.turns.next_sequence(&session_id).await?;
            let turn = Turn {
                id: turn_id.clone(),
                session_id: session_id.clone(),
                agent_session_id: agent_session_id.clone(),
                sequence,
                status: TurnStatus::Running,
                idempotency_key: idempotency_key.to_string(),
                started_at: Some(started_at),
                completed_at: None,
                error: None,
            };
            self.turns.insert(&turn).await?;
            // Verify we actually own the persisted turn for this idempotency key
            // in case a concurrent writer won a non-transactional race.
            if let Some(persisted) = self.turns.find_by_idempotency_key(idempotency_key).await?
                && persisted.id != turn_id
            {
                return Ok(BeginRun::Duplicate(persisted));
            }
            if let Some(origin) = origin.as_ref() {
                self.turns.save_origin(&turn_id, origin).await?;
            }
        }

        self.ownership
            .register_session(session_id.clone(), agent_session_id.clone());
        self.ownership
            .register_turn(
                turn_id.clone(),
                session_id.clone(),
                agent_session_id.clone(),
            )
            .map_err(|error| RepositoryError::new(error.to_string()))?;

        Ok(BeginRun::Active(Box::new(DurableRun {
            runtime: self.clone(),
            session_id,
            agent_session_id,
            turn_id,
            provider_id,
            interaction_timeout: Duration::from_std(interaction_timeout)
                .unwrap_or_else(|_| Duration::seconds(300)),
            status: TurnStatus::Running,
        })))
    }
}

/// Result of persisting a terminal turn and its final reply outbox entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TurnFinalization {
    pub turn_updated: bool,
    pub outbox_enqueued: bool,
}

pub struct DurableRun {
    runtime: DurableRuntime,
    session_id: SessionId,
    agent_session_id: AgentSessionRecordId,
    turn_id: TurnId,
    provider_id: ProviderId,
    interaction_timeout: Duration,
    status: TurnStatus,
}

impl Drop for DurableRun {
    fn drop(&mut self) {
        // Ensure early returns, panics or task aborts never leak turn
        // ownership entries in memory.
        self.runtime.ownership.remove_turn(&self.turn_id);
    }
}

impl DurableRun {
    pub fn session_id(&self) -> &SessionId {
        &self.session_id
    }

    pub fn agent_session_id(&self) -> &AgentSessionRecordId {
        &self.agent_session_id
    }

    pub fn turn_id(&self) -> &TurnId {
        &self.turn_id
    }

    pub fn provider_id(&self) -> &ProviderId {
        &self.provider_id
    }

    pub fn interaction_timeout(&self) -> Duration {
        self.interaction_timeout
    }

    /// Persist the exact final reply payload before a deferred terminal event
    /// so crash recovery can enqueue the identical platform effect.
    pub async fn save_final_reply(
        &self,
        payload: &serde_json::Value,
    ) -> Result<(), RepositoryError> {
        self.runtime
            .turns
            .save_final_reply(&self.turn_id, payload)
            .await
    }

    /// Synchronize the in-memory turn status after a transaction port updated
    /// the durable row (for example waiting-for-permission transitions).
    pub(crate) fn set_tracked_status(&mut self, next: TurnStatus) {
        if self.status.is_terminal() {
            return;
        }
        if self.status == next || self.status.can_transition_to(next) {
            self.status = next;
        }
    }

    pub fn conversation_view(&self) -> Option<Arc<ConversationView>> {
        self.runtime.dispatcher.view(&self.agent_session_id)
    }

    /// Validate, sequence, persist and fold one unified event envelope.
    pub async fn record(
        &mut self,
        mut envelope: AgentEventEnvelope,
    ) -> Result<(), EventPipelineError> {
        let terminal = match &envelope.event {
            AgentEvent::TurnCompleted => Some((TurnStatus::Completed, None)),
            AgentEvent::TurnFailed { error } => {
                Some((failure_turn_status(error), Some(error.clone())))
            }
            AgentEvent::TurnCancelled => Some((TurnStatus::Cancelled, None)),
            _ => None,
        };
        let transition = terminal.as_ref().map(|(next, error)| TurnTransition {
            turn_id: self.turn_id.clone(),
            expected: self.status,
            next: *next,
            error: error.clone(),
        });
        let (outcome, turn_updated) = self
            .runtime
            .ingestor
            .ingest_with_turn_transition(envelope.clone(), transition)
            .await?;
        envelope.sequence = outcome.sequence();
        // Read back assigned sequence is done by ingestor; dispatch the same
        // envelope so the folded view sees the event under the per-session
        // lock held by ingestion ordering.
        let _ = self.runtime.dispatcher.dispatch(&envelope).await;
        if let Some((next, error)) = terminal {
            if turn_updated {
                self.status = next;
            } else {
                self.transition_turn(next, error.as_ref()).await;
            }
        }
        Ok(())
    }

    /// Append a terminal event without changing the durable turn status yet.
    /// The caller must finalize the turn with [`Self::finalize_with_outbox`]
    /// (or [`Self::finish`]) so the terminal status and final reply outbox
    /// entry can commit atomically.
    pub async fn record_deferred_terminal(
        &mut self,
        mut envelope: AgentEventEnvelope,
    ) -> Result<(), EventPipelineError> {
        let (outcome, _) = self
            .runtime
            .ingestor
            .ingest_with_turn_transition(envelope.clone(), None)
            .await?;
        envelope.sequence = outcome.sequence();
        let _ = self.runtime.dispatcher.dispatch(&envelope).await;
        Ok(())
    }

    /// Build and append a deferred terminal event produced by Core itself.
    pub async fn record_deferred_terminal_event(
        &mut self,
        event: AgentEvent,
        native: Option<larkline_kernel::domain::NativeEventPayload>,
    ) -> Result<(), EventPipelineError> {
        let envelope = AgentEventEnvelope {
            event_id: EventId::new(format!("evt-{}", uuid::Uuid::new_v4())),
            session_id: self.session_id.clone(),
            agent_session_id: self.agent_session_id.clone(),
            turn_id: Some(self.turn_id.clone()),
            provider_id: self.provider_id,
            sequence: 0,
            occurred_at: Utc::now(),
            event,
            native,
        };
        self.record_deferred_terminal(envelope).await
    }

    /// Atomically transition the turn to its terminal state and enqueue the
    /// deterministic final-reply outbox entry. Without a transaction port this
    /// falls back to separate turn and outbox writes.
    pub async fn finalize_with_outbox(
        &mut self,
        profile_id: &str,
        destination: &str,
        payload: serde_json::Value,
        status: TurnStatus,
        error: Option<&AgentError>,
    ) -> Result<TurnFinalization, RepositoryError> {
        if !status.is_terminal() {
            return Err(RepositoryError::new(
                "finalize_with_outbox requires a terminal status",
            ));
        }
        let entry = self.runtime.final_platform_effect_entry(
            profile_id,
            self.turn_id.as_str(),
            destination,
            payload,
        );
        let transition = TurnTransition {
            turn_id: self.turn_id.clone(),
            expected: self.status,
            next: status,
            error: error.cloned(),
        };
        if let Some(transactions) = self.runtime.transactions() {
            let result = transactions
                .finalize_turn_with_outbox(&transition, &entry)
                .await?;
            if result.turn_updated {
                self.status = status;
                self.runtime.ownership.remove_turn(&self.turn_id);
            }
            Ok(TurnFinalization {
                turn_updated: result.turn_updated,
                outbox_enqueued: result.outbox_enqueued,
            })
        } else {
            self.transition_turn(status, error).await;
            let turn_updated = self.status == status;
            let outbox_enqueued = self.runtime.outbox.enqueue(&entry).await?;
            if turn_updated {
                self.runtime.ownership.remove_turn(&self.turn_id);
            }
            Ok(TurnFinalization {
                turn_updated,
                outbox_enqueued,
            })
        }
    }

    /// Record an event produced by Core itself (timeout/cancel/failure).
    pub async fn record_event(
        &mut self,
        event: AgentEvent,
        native: Option<larkline_kernel::domain::NativeEventPayload>,
    ) -> Result<(), EventPipelineError> {
        let envelope = AgentEventEnvelope {
            event_id: larkline_kernel::domain::EventId::new(format!(
                "evt-{}",
                uuid::Uuid::new_v4()
            )),
            session_id: self.session_id.clone(),
            agent_session_id: self.agent_session_id.clone(),
            turn_id: Some(self.turn_id.clone()),
            provider_id: self.provider_id,
            sequence: 0,
            occurred_at: Utc::now(),
            event,
            native,
        };
        self.record(envelope).await
    }

    async fn transition_turn(&mut self, next: TurnStatus, error: Option<&AgentError>) {
        if self.status.is_terminal() {
            return;
        }
        if !self.status.can_transition_to(next) {
            if next == TurnStatus::Cancelled
                && self.status.can_transition_to(TurnStatus::Cancelling)
            {
                if self
                    .runtime
                    .turns
                    .update_status(&self.turn_id, self.status, TurnStatus::Cancelling, None)
                    .await
                    .unwrap_or(false)
                {
                    self.status = TurnStatus::Cancelling;
                }
            } else {
                return;
            }
        }
        if self
            .runtime
            .turns
            .update_status(&self.turn_id, self.status, next, error)
            .await
            .unwrap_or(false)
        {
            self.status = next;
        }
    }

    /// Persist the live card deck binding (primary + continuation message ids)
    /// so crash recovery can reuse or retire pre-crash continuation cards.
    pub async fn save_card_binding(
        &self,
        binding: &larkline_contract::model::durable::CardDeckBinding,
    ) -> Result<(), RepositoryError> {
        self.runtime
            .turns
            .save_card_binding(&self.turn_id, binding)
            .await
    }

    /// Persist the terminal state and release ownership.
    pub async fn finish(&mut self, status: TurnStatus, error: Option<&AgentError>) {
        if !status.is_terminal() {
            return;
        }
        self.transition_turn(status, error).await;
        self.runtime.ownership.remove_turn(&self.turn_id);
    }

    /// Persist the latest native provider session id and status.
    pub async fn record_native_session(
        &self,
        native_session_id: Option<&str>,
        status: AgentSessionStatus,
    ) {
        let existing = self
            .runtime
            .agent_sessions
            .get(&self.agent_session_id)
            .await
            .ok()
            .flatten();
        let mut record = existing.unwrap_or_else(|| AgentSession {
            id: self.agent_session_id.clone(),
            session_id: self.session_id.clone(),
            provider_id: self.provider_id,
            transport: AgentTransport::NativeStdio,
            native_session_id: None,
            runtime_id: None,
            cwd_at_creation: PathBuf::new(),
            resumability: Resumability::Unknown,
            status,
            metadata: json!({}),
        });
        if let Some(native) = native_session_id.filter(|value| !value.trim().is_empty()) {
            record.native_session_id = Some(native.to_string());
            record.resumability = Resumability::Resumable;
        }
        record.status = status;
        if let Err(error) = self.runtime.agent_sessions.upsert(&record).await {
            tracing::warn!(%error, "cannot persist agent session state");
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum EventPipelineError {
    #[error(transparent)]
    Repository(#[from] RepositoryError),
    #[error(transparent)]
    Ingest(#[from] crate::durable::events::ingestor::EventPipelineError),
}

#[cfg(test)]
mod diagnostics {
    use super::*;
    use crate::test_support::TestDurableStore;
    use larkline_contract::model::durable::{OutboxEntry, OutboxStatus};
    use larkline_contract::ports::durable::{
        InteractionRepository, OutboxRepository, TurnRepository,
    };
    use larkline_kernel::domain::interaction::{
        InteractionPayload, PermissionKind, PermissionRequest,
    };
    use larkline_kernel::domain::{InteractionId, InteractionStatus, PendingInteraction};

    #[tokio::test]
    async fn durable_diagnostics_counts_outbox_interactions_and_unknown_turns() {
        let store = Arc::new(TestDurableStore::default());
        let durable = DurableRuntime::new(
            store.clone(),
            store.clone(),
            store.clone(),
            store.clone(),
            store.clone(),
            store.clone(),
        );
        let now = Utc::now();
        OutboxRepository::enqueue(
            store.as_ref(),
            &OutboxEntry {
                id: "outbox-diag".into(),
                profile_id: ProfileId::new("p"),
                conversation_id: None,
                aggregate_id: "turn:1".into(),
                aggregate_version: 1,
                destination: "chat:oc".into(),
                payload: json!({"text": "x"}),
                status: OutboxStatus::Pending,
                attempts: 0,
                next_attempt_at: None,
                last_error: None,
                created_at: now,
                sent_at: None,
            },
        )
        .await
        .unwrap();
        OutboxRepository::enqueue(
            store.as_ref(),
            &OutboxEntry {
                id: "outbox-dead".into(),
                profile_id: ProfileId::new("p"),
                conversation_id: None,
                aggregate_id: "turn:1".into(),
                aggregate_version: 2,
                destination: "chat:oc".into(),
                payload: json!({"text": "x"}),
                status: OutboxStatus::Pending,
                attempts: 3,
                next_attempt_at: None,
                last_error: None,
                created_at: now,
                sent_at: None,
            },
        )
        .await
        .unwrap();
        OutboxRepository::mark_dead_letter(store.as_ref(), "outbox-dead", "gave up")
            .await
            .unwrap();
        TurnRepository::insert(
            store.as_ref(),
            &Turn {
                id: TurnId::new("turn-unknown"),
                session_id: SessionId::new("session-1"),
                agent_session_id: AgentSessionRecordId::new("agent-1"),
                sequence: 1,
                status: TurnStatus::Unknown,
                idempotency_key: "key-1".into(),
                started_at: Some(now),
                completed_at: Some(now),
                error: Some(larkline_kernel::domain::AgentError::new(
                    "turn state could not be confirmed during recovery",
                )),
            },
        )
        .await
        .unwrap();
        InteractionRepository::insert(
            store.as_ref(),
            &PendingInteraction {
                id: InteractionId::new("interaction-1"),
                session_id: SessionId::new("session-1"),
                agent_session_id: AgentSessionRecordId::new("agent-1"),
                turn_id: TurnId::new("turn-unknown"),
                provider_id: ProviderId::new(ProviderId::CLAUDE),
                payload: InteractionPayload::Permission(PermissionRequest {
                    id: InteractionId::new("interaction-1"),
                    session_id: SessionId::new("session-1"),
                    agent_session_id: AgentSessionRecordId::new("agent-1"),
                    turn_id: TurnId::new("turn-unknown"),
                    provider_id: ProviderId::new(ProviderId::CLAUDE),
                    kind: PermissionKind::Tool,
                    title: "Run tool".into(),
                    description: None,
                    resource: None,
                    command: None,
                    options: Vec::new(),
                    expires_at: None,
                }),
                status: InteractionStatus::Pending,
                requested_at: now,
                expires_at: None,
                responded_at: None,
                responder_user_id: None,
                response: None,
            },
        )
        .await
        .unwrap();

        let diagnostics = durable.diagnostics().await.unwrap();
        assert_eq!(diagnostics.outbox_pending, 1);
        assert_eq!(diagnostics.outbox_dead_letters, 1);
        assert_eq!(diagnostics.interactions_pending, 1);
        assert_eq!(diagnostics.turns_unknown, 1);
        assert_eq!(diagnostics.unknown_turn_ids, vec!["turn-unknown"]);
        assert_eq!(
            diagnostics.unknown_turn_reasons,
            vec!["turn-unknown:provider_unconfirmed"]
        );
        assert!(diagnostics.oldest_outbox_age_secs.is_some());
        assert!(diagnostics.oldest_interaction_age_secs.is_some());
    }
    #[tokio::test]
    async fn process_exit_maps_to_unknown_and_final_failed_does_not_overwrite() {
        use crate::durable::{BeginRun, DurableRuntime};
        use larkline_contract::ports::durable::TurnRepository;
        use larkline_kernel::domain::agent_event::AgentEvent;
        use larkline_kernel::domain::{AgentError, AgentErrorKind, AgentTransport, TurnId};

        let store = Arc::new(TestDurableStore::default());
        let durable = DurableRuntime::new(
            store.clone(),
            store.clone(),
            store.clone(),
            store.clone(),
            store.clone(),
            store.clone(),
        );
        let BeginRun::Active(mut run) = durable
            .begin_run(
                "scope-crash",
                ProviderId::new("claude"),
                AgentTransport::NativeStdio,
                PathBuf::new(),
                "key-crash",
                std::time::Duration::from_secs(60),
            )
            .await
            .unwrap()
        else {
            panic!("expected active run");
        };
        let error = AgentError::with_kind(AgentErrorKind::ProcessExited, "provider crashed");
        run.record_event(
            AgentEvent::TurnFailed {
                error: error.clone(),
            },
            None,
        )
        .await
        .unwrap();
        let turn_id = TurnId::new(run.turn_id().as_str());
        assert_eq!(
            TurnRepository::get(store.as_ref(), &turn_id)
                .await
                .unwrap()
                .unwrap()
                .status,
            TurnStatus::Unknown
        );
        run.finish(TurnStatus::Failed, Some(&error)).await;
        assert_eq!(
            TurnRepository::get(store.as_ref(), &turn_id)
                .await
                .unwrap()
                .unwrap()
                .status,
            TurnStatus::Unknown,
            "terminal Unknown must not be overwritten by final Failed"
        );
    }
}
