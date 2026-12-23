//! Live durable runtime coordinator for unified AgentDriver runs.
//!
//! Core allocates stable Session / AgentSession / Turn identifiers, records
//! every unified event through ownership validation, sequence assignment and
//! SQLite persistence, and exposes the folded [`ConversationView`] for
//! rendering.

use std::path::PathBuf;
use std::sync::Arc;

use chrono::{Duration, Utc};
use serde_json::json;

use larkline_kernel::config::AgentKind;
use larkline_kernel::domain::agent_event::{AgentEvent, AgentEventEnvelope};
use larkline_kernel::domain::{
    AgentError, AgentSession, AgentSessionRecordId, AgentSessionStatus, AgentTransport, ProfileId,
    ProviderId, Resumability, SessionId, Turn, TurnId, TurnStatus,
};

use crate::application::events::{
    dispatcher::EventDispatcher,
    ingestor::{BackpressureStatus, EventIngestor},
    ownership::EventOwnership,
};
use crate::domain::durable::OutboxEntry;
use crate::domain::view_model::ConversationView;
use crate::ports::durable::{
    AgentSessionRepository, EventRepository, InboundMessageRepository, InteractionRepository,
    OutboxRepository, TurnRepository,
};
use crate::ports::repositories::RepositoryError;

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
}

/// Result of beginning one durable run.
pub enum BeginRun {
    Active(Box<DurableRun>),
    /// The exact inbound/run idempotency key already created a turn; callers
    /// must not execute the prompt again.
    Duplicate(Turn),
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
        let ownership = EventOwnership::new();
        let ingestor = Arc::new(EventIngestor::new(Arc::clone(&events), ownership.clone()));
        Self {
            turns,
            events,
            interactions,
            outbox,
            agent_sessions,
            inbound,
            ownership,
            ingestor,
            dispatcher: Arc::new(EventDispatcher::new()),
        }
    }

    pub fn backpressure_status(&self) -> BackpressureStatus {
        self.ingestor.backpressure_status()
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
            status: crate::domain::durable::OutboxStatus::Pending,
            attempts: 0,
            next_attempt_at: None,
            last_error: None,
            created_at: now,
            sent_at: None,
        };
        self.outbox.enqueue(&entry).await
    }

    /// Allocate run identifiers and durably create the session/turn records.
    #[allow(clippy::too_many_arguments)]
    pub async fn begin_run(
        &self,
        scope: &str,
        provider: AgentKind,
        transport: AgentTransport,
        cwd: PathBuf,
        idempotency_key: &str,
        interaction_timeout: std::time::Duration,
    ) -> Result<BeginRun, RepositoryError> {
        if let Some(existing) = self.turns.find_by_idempotency_key(idempotency_key).await? {
            return Ok(BeginRun::Duplicate(existing));
        }
        let provider_id = ProviderId::from_agent_kind(provider);
        let session_id = SessionId::new(format!("session:{scope}"));
        let agent_session_id =
            AgentSessionRecordId::new(format!("agent-session:{scope}:{}", provider_id));
        let turn_id = TurnId::new(format!("turn:{}", uuid::Uuid::new_v4()));

        if self.agent_sessions.get(&agent_session_id).await?.is_none() {
            let session = AgentSession {
                id: agent_session_id.clone(),
                session_id: session_id.clone(),
                provider_id: provider_id.clone(),
                transport,
                native_session_id: None,
                runtime_id: None,
                cwd_at_creation: cwd,
                resumability: Resumability::Unknown,
                status: AgentSessionStatus::Active,
                metadata: json!({}),
            };
            self.agent_sessions.upsert(&session).await?;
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

        let sequence = self.turns.next_sequence(&session_id).await?;
        let turn = Turn {
            id: turn_id.clone(),
            session_id: session_id.clone(),
            agent_session_id: agent_session_id.clone(),
            sequence,
            status: TurnStatus::Running,
            idempotency_key: idempotency_key.to_string(),
            started_at: Some(Utc::now()),
            completed_at: None,
            error: None,
        };
        self.turns.insert(&turn).await?;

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

pub struct DurableRun {
    runtime: DurableRuntime,
    session_id: SessionId,
    agent_session_id: AgentSessionRecordId,
    turn_id: TurnId,
    provider_id: ProviderId,
    interaction_timeout: Duration,
    status: TurnStatus,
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

    pub fn conversation_view(&self) -> Option<Arc<ConversationView>> {
        self.runtime.dispatcher.view(&self.agent_session_id)
    }

    /// Validate, sequence, persist and fold one unified event envelope.
    pub async fn record(
        &mut self,
        mut envelope: AgentEventEnvelope,
    ) -> Result<(), EventPipelineError> {
        let outcome = self.runtime.ingestor.ingest(envelope.clone()).await?;
        envelope.sequence = outcome.sequence();
        let terminal = match &envelope.event {
            AgentEvent::TurnCompleted => Some((TurnStatus::Completed, None)),
            AgentEvent::TurnFailed { error } => Some((TurnStatus::Failed, Some(error.clone()))),
            AgentEvent::TurnCancelled => Some((TurnStatus::Cancelled, None)),
            _ => None,
        };
        // Read back assigned sequence is done by ingestor; dispatch the same
        // envelope so the folded view sees the event under the per-session
        // lock held by ingestion ordering.
        let _ = self.runtime.dispatcher.dispatch(&envelope).await;
        if let Some((next, error)) = terminal {
            self.transition_turn(next, error.as_ref()).await;
        }
        Ok(())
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
            provider_id: self.provider_id.clone(),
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
            provider_id: self.provider_id.clone(),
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
    Ingest(#[from] crate::application::events::ingestor::EventPipelineError),
}
