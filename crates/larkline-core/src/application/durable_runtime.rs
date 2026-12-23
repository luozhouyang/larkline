//! Live bridge between the run orchestrator and durable runtime ports.
//!
//! The legacy run loop still consumes its historical `AgentEvent` stream.
//! [`DurableRuntime`] translates that stream into unified events, validates
//! ownership, appends to the durable Event Store, folds a
//! [`ConversationView`](crate::domain::view_model::ConversationView), and
//! persists turns and pending interactions. This keeps SQLite live state and
//! recovery semantics independent from Feishu rendering.

use std::path::PathBuf;
use std::sync::Arc;

use chrono::{Duration, Utc};
use serde_json::json;

use larkline_kernel::config::AgentKind;
use larkline_kernel::domain::agent_event::AgentEvent as UnifiedEvent;
use larkline_kernel::domain::interaction::{
    InteractionPayload, InteractionResponse, InteractionStatus, PendingInteraction,
    PermissionDecision, QuestionAnswer, QuestionResponse,
};
use larkline_kernel::domain::{
    AgentError, AgentSession, AgentSessionRecordId, AgentSessionStatus, AgentTransport,
    InteractionId, ProfileId, ProviderId, Resumability, SessionId, Turn, TurnId, TurnStatus,
};

use crate::application::events::{
    dispatcher::EventDispatcher,
    ingestor::{BackpressureStatus, EventIngestor},
    legacy::{EventMapContext, EventMapper},
    ownership::EventOwnership,
};
use crate::domain::durable::OutboxEntry;
use crate::domain::event::AgentEvent as LegacyEvent;
use crate::ports::durable::{
    AgentSessionRepository, EventRepository, InboundMessageRepository, InteractionRepository,
    OutboxRepository, TurnRepository,
};
use crate::ports::repositories::RepositoryError;

/// Shared durable runtime services injected into [`crate::application::run::CoreRuntime`].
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

    /// Record an inbound platform message id. Returns `true` on first
    /// delivery and `false` for a redelivered Feishu event.
    pub async fn mark_inbound_seen(
        &self,
        message_id: &str,
        scope: &str,
    ) -> Result<bool, RepositoryError> {
        self.inbound.mark_seen(message_id, scope, Utc::now()).await
    }

    pub fn backpressure_status(&self) -> BackpressureStatus {
        self.ingestor.backpressure_status()
    }

    /// Persist one platform effect for at-least-once delivery by the outbox
    /// dispatcher. The payload is a transport-neutral JSON operation understood
    /// by the CLI's `PlatformOutboxTransport`.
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

    /// Begin a durable turn for one run. The caller-provided idempotency key
    /// (normally the triggering Feishu message id) prevents duplicate turns
    /// from redelivered inbound events.
    pub async fn start_run(
        &self,
        scope: &str,
        provider: AgentKind,
        cwd: PathBuf,
        idempotency_key: &str,
        interaction_timeout: std::time::Duration,
    ) -> Result<DurableRun, RepositoryError> {
        let provider_id = ProviderId::from_agent_kind(provider);
        let session_id = SessionId::new(format!("session:{scope}"));
        let agent_session_id =
            AgentSessionRecordId::new(format!("agent-session:{scope}:{}", provider_id));
        let turn_id = TurnId::new(format!("turn:{}", uuid::Uuid::new_v4()));

        let existing = self.agent_sessions.get(&agent_session_id).await?;
        if existing.is_none() {
            let session = AgentSession {
                id: agent_session_id.clone(),
                session_id: session_id.clone(),
                provider_id: provider_id.clone(),
                transport: AgentTransport::NativeStdio,
                native_session_id: None,
                runtime_id: None,
                cwd_at_creation: cwd.clone(),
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

        Ok(DurableRun {
            runtime: self.clone(),
            session_id: session_id.clone(),
            agent_session_id: agent_session_id.clone(),
            turn_id: turn_id.clone(),
            provider_id: provider_id.clone(),
            mapper: EventMapper::new(EventMapContext {
                session_id,
                agent_session_id,
                turn_id,
                provider_id,
            }),
            timeout: chrono::Duration::from_std(interaction_timeout)
                .unwrap_or_else(|_| Duration::seconds(300)),
            status: TurnStatus::Running,
            idempotency_key: idempotency_key.to_string(),
        })
    }
}

/// One live durable turn bound to the run's legacy event stream.
pub struct DurableRun {
    runtime: DurableRuntime,
    session_id: SessionId,
    agent_session_id: AgentSessionRecordId,
    turn_id: TurnId,
    provider_id: ProviderId,
    mapper: EventMapper,
    timeout: chrono::Duration,
    status: TurnStatus,
    idempotency_key: String,
}

impl DurableRun {
    /// Persist the initial SessionStarted/TurnStarted lifecycle pair.
    pub async fn start(&mut self) -> Result<(), EventPipelineError> {
        let envelopes = self.mapper.begin();
        self.ingest_envelopes(envelopes).await
    }

    pub fn turn_id(&self) -> &TurnId {
        &self.turn_id
    }

    /// Latest folded conversation view for this run's agent session.
    pub fn conversation_view(&self) -> Option<Arc<crate::domain::view_model::ConversationView>> {
        self.runtime.dispatcher.view(&self.agent_session_id)
    }

    pub fn session_id(&self) -> &SessionId {
        &self.session_id
    }

    pub fn agent_session_id(&self) -> &AgentSessionRecordId {
        &self.agent_session_id
    }

    /// Translate, validate, persist and fold one batch of historical events.
    ///
    /// Critical pipeline failures are returned to the caller, which usually
    /// logs them; the legacy response path is never suppressed by durability.
    pub async fn record_legacy(
        &mut self,
        events: &[LegacyEvent],
    ) -> Result<(), EventPipelineError> {
        for event in events {
            let mapped = self.mapper.map(event.clone());
            self.ingest_envelopes(mapped).await?;
        }
        Ok(())
    }

    async fn ingest_envelopes(
        &mut self,
        envelopes: Vec<larkline_kernel::domain::agent_event::AgentEventEnvelope>,
    ) -> Result<(), EventPipelineError> {
        for envelope in envelopes {
            if let UnifiedEvent::PermissionRequested { request } = &envelope.event {
                self.insert_interaction(
                    request.id.clone(),
                    InteractionPayload::Permission(request.clone()),
                )
                .await?;
            } else if let UnifiedEvent::QuestionRequested { request } = &envelope.event {
                self.insert_interaction(
                    request.id.clone(),
                    InteractionPayload::Question(request.clone()),
                )
                .await?;
            }
            let terminal = match &envelope.event {
                UnifiedEvent::TurnCompleted => Some((TurnStatus::Completed, None)),
                UnifiedEvent::TurnFailed { error } => {
                    Some((TurnStatus::Failed, Some(error.clone())))
                }
                UnifiedEvent::TurnCancelled => Some((TurnStatus::Cancelled, None)),
                _ => None,
            };
            self.runtime.ingestor.ingest(envelope.clone()).await?;
            let _ = self.runtime.dispatcher.dispatch(&envelope).await;
            if let Some((next, error)) = terminal {
                self.transition_turn(next, error.as_ref()).await;
            }
        }
        Ok(())
    }

    async fn transition_turn(&mut self, next: TurnStatus, error: Option<&AgentError>) {
        if self.status.is_terminal() {
            return;
        }
        if !self.status.can_transition_to(next) {
            // Cancellation is a two-step state-machine edge from an active
            // turn: Running/Waiting* -> Cancelling -> Cancelled.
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
            if next.is_terminal() {
                self.runtime.ownership.remove_turn(&self.turn_id);
            }
        }
    }

    async fn insert_interaction(
        &self,
        id: InteractionId,
        payload: InteractionPayload,
    ) -> Result<(), EventPipelineError> {
        if self
            .runtime
            .interactions
            .get(&id)
            .await
            .map_err(EventPipelineError::Repository)?
            .is_some()
        {
            return Ok(());
        }
        let now = Utc::now();
        let interaction = PendingInteraction {
            id,
            session_id: self.session_id.clone(),
            agent_session_id: self.agent_session_id.clone(),
            turn_id: self.turn_id.clone(),
            provider_id: self.provider_id.clone(),
            payload,
            status: InteractionStatus::Pending,
            requested_at: now,
            expires_at: Some(now + self.timeout),
            responded_at: None,
            responder_user_id: None,
            response: None,
        };
        match self.runtime.interactions.insert(&interaction).await {
            Ok(()) => Ok(()),
            Err(error) if error.to_string().contains("already exists") => Ok(()),
            Err(error) => Err(EventPipelineError::Repository(error)),
        }
    }

    pub async fn resolve_permission(
        &self,
        request_id: &str,
        decision: PermissionDecision,
        responder: Option<&str>,
    ) -> Result<(), RepositoryError> {
        let response = InteractionResponse::Permission {
            provider_option_id: None,
            decision,
        };
        self.runtime
            .interactions
            .resolve(
                &InteractionId::new(request_id),
                InteractionStatus::Responded,
                responder,
                Some(&response),
                Utc::now(),
            )
            .await?;
        Ok(())
    }

    pub async fn resolve_question(
        &self,
        request_id: &str,
        answers: Vec<(String, String)>,
        responder: Option<&str>,
    ) -> Result<(), RepositoryError> {
        let response = InteractionResponse::Question(QuestionResponse {
            id: InteractionId::new(request_id),
            answers: answers
                .into_iter()
                .map(|(question_id, answer)| QuestionAnswer {
                    question_id,
                    answers: vec![answer],
                })
                .collect(),
        });
        self.runtime
            .interactions
            .resolve(
                &InteractionId::new(request_id),
                InteractionStatus::Responded,
                responder,
                Some(&response),
                Utc::now(),
            )
            .await?;
        Ok(())
    }

    pub async fn expire_interaction(&self, request_id: &str) {
        let id = InteractionId::new(request_id);
        let response = match self.runtime.interactions.get(&id).await.ok().flatten() {
            Some(interaction) => match interaction.payload {
                InteractionPayload::Permission(_) => InteractionResponse::Permission {
                    decision: PermissionDecision::DenyOnce,
                    provider_option_id: None,
                },
                InteractionPayload::Question(request) => {
                    InteractionResponse::Question(QuestionResponse {
                        id: request.id,
                        answers: Vec::new(),
                    })
                }
            },
            None => InteractionResponse::Cancelled {
                reason: "interaction expired".to_string(),
            },
        };
        let _ = self
            .runtime
            .interactions
            .resolve(
                &id,
                InteractionStatus::Expired,
                None,
                Some(&response),
                Utc::now(),
            )
            .await;
    }

    /// Persist the terminal turn state exactly once. Any remaining pending
    /// interaction for the turn is cancelled atomically.
    pub async fn finish(&mut self, status: TurnStatus, error: Option<&AgentError>) {
        let _ = self
            .runtime
            .interactions
            .cancel_for_turn(
                &self.turn_id,
                "turn ended before the interaction was answered",
            )
            .await;
        if self.status.is_terminal() {
            if !status.is_terminal() {
                self.runtime.ownership.remove_turn(&self.turn_id);
            }
            return;
        }
        let next = if status.is_terminal() {
            status
        } else {
            TurnStatus::Cancelled
        };
        self.transition_turn(next, error).await;
    }

    pub fn idempotency_key(&self) -> &str {
        &self.idempotency_key
    }
}

#[derive(Debug, thiserror::Error)]
pub enum EventPipelineError {
    #[error(transparent)]
    Repository(#[from] RepositoryError),
    #[error(transparent)]
    Ingest(#[from] crate::application::events::ingestor::EventPipelineError),
}

impl super::run::CoreRuntime {
    /// Start durable tracking for a run when SQLite is configured. Failures
    /// are logged and degrade to legacy-only operation instead of preventing
    /// the user's task from running, except that a duplicate idempotency key
    /// is reported back to the caller.
    pub(super) async fn durable_begin_run(
        &self,
        scope: &str,
        provider: AgentKind,
        cwd: PathBuf,
        idempotency_key: &str,
    ) -> DurableStart {
        let Some(durable) = self.durable.clone() else {
            return DurableStart::Disabled;
        };
        if let Ok(Some(existing)) = durable.turns.find_by_idempotency_key(idempotency_key).await {
            return DurableStart::Duplicate(existing);
        }
        match durable
            .start_run(scope, provider, cwd, idempotency_key, self.approval_timeout)
            .await
        {
            Ok(mut run) => {
                self.metrics.run_started();
                if let Err(error) = run.start().await {
                    self.metrics.durable_event_failure();
                    tracing::warn!(%error, scope, "durable run start event failed; continuing");
                }
                DurableStart::Active(Box::new(run))
            }
            Err(error) => {
                tracing::warn!(%error, scope, "cannot start durable run tracking");
                DurableStart::Disabled
            }
        }
    }

    pub(super) async fn durable_record_events(
        &self,
        run: &mut Option<Box<DurableRun>>,
        events: &[LegacyEvent],
    ) {
        let Some(run) = run.as_mut() else {
            return;
        };
        if let Err(error) = run.record_legacy(events).await {
            self.metrics.durable_event_failure();
            tracing::warn!(%error, "durable event pipeline failed");
        }
    }

    pub(super) async fn durable_finish_run(
        &self,
        run: &mut Option<Box<DurableRun>>,
        status: TurnStatus,
        error: Option<&AgentError>,
    ) {
        if let Some(run) = run.as_mut() {
            self.metrics.run_finished(status);
            run.finish(status, error).await;
        }
    }

    pub(super) async fn durable_resolve_permission(
        &self,
        run: Option<&DurableRun>,
        request_id: &str,
        decision: PermissionDecision,
        responder: Option<&str>,
    ) {
        if let Some(run) = run {
            match run
                .resolve_permission(request_id, decision, responder)
                .await
            {
                Ok(()) => self.metrics.interaction_resolved(),
                Err(error) => {
                    tracing::warn!(%error, request_id, "cannot persist permission resolution")
                }
            }
        }
    }

    pub(super) async fn durable_resolve_question(
        &self,
        run: Option<&DurableRun>,
        request_id: &str,
        answers: Vec<(String, String)>,
        responder: Option<&str>,
    ) {
        if let Some(run) = run {
            match run.resolve_question(request_id, answers, responder).await {
                Ok(()) => self.metrics.interaction_resolved(),
                Err(error) => {
                    tracing::warn!(%error, request_id, "cannot persist question resolution")
                }
            }
        }
    }

    pub(super) async fn durable_expire_interaction(
        &self,
        run: Option<&DurableRun>,
        request_id: &str,
    ) {
        if let Some(run) = run {
            run.expire_interaction(request_id).await;
        }
    }

    pub fn runtime_metrics(&self) -> crate::application::metrics::RuntimeMetricsSnapshot {
        self.metrics.snapshot()
    }

    pub fn durable_backpressure_status(
        &self,
    ) -> Option<crate::application::events::ingestor::BackpressureStatus> {
        self.durable
            .as_ref()
            .map(DurableRuntime::backpressure_status)
    }

    pub(super) async fn durable_enqueue_platform_effect(
        &self,
        destination: &str,
        payload: serde_json::Value,
    ) -> bool {
        let Some(durable) = self.durable.as_ref() else {
            return false;
        };
        match durable
            .enqueue_platform_effect(
                &self.profile_name,
                &format!("run-{}", uuid::Uuid::new_v4()),
                destination,
                payload,
            )
            .await
        {
            Ok(_) => {
                self.metrics.outbox_enqueued();
                true
            }
            Err(error) => {
                tracing::warn!(%error, destination, "cannot enqueue durable outbox effect");
                false
            }
        }
    }
}

/// Result of attempting to begin durable run tracking.
pub enum DurableStart {
    Disabled,
    Duplicate(Turn),
    Active(Box<DurableRun>),
}
