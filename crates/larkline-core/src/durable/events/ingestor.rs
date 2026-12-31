//! Event ingestion: ownership validation, monotonic sequence allocation,
//! durable append and bounded dispatch with explicit backpressure status.
//!
//! Critical events (permission/question requests, turn lifecycle, tool state
//! and message lifecycle) fail closed: persistence errors are returned to the
//! caller and a full dispatch channel applies backpressure instead of
//! silently dropping the event. High-frequency streaming deltas may be
//! coalesced away under backpressure and are counted in
//! [`BackpressureStatus`].

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, mpsc};

use larkline_kernel::domain::agent_event::{AgentEvent, AgentEventEnvelope};
use larkline_kernel::domain::error::AgentError;
use larkline_kernel::domain::ids::{AgentSessionRecordId, EventId};

use larkline_contract::ports::agent_driver::AgentEventSink;
use larkline_contract::ports::durable::{DurableTransactionPort, EventRepository, TurnTransition};

use super::ownership::{EventOwnership, OwnershipViolation};

/// Whether an event must never be silently dropped.
pub fn is_critical_event(event: &AgentEvent) -> bool {
    matches!(
        event,
        AgentEvent::SessionStarted
            | AgentEvent::SessionResumed
            | AgentEvent::SessionEnded
            | AgentEvent::TurnStarted
            | AgentEvent::TurnCompleted
            | AgentEvent::TurnFailed { .. }
            | AgentEvent::TurnCancelled
            | AgentEvent::MessageStarted { .. }
            | AgentEvent::MessageCompleted { .. }
            | AgentEvent::ToolStarted { .. }
            | AgentEvent::ToolCompleted { .. }
            | AgentEvent::PermissionRequested { .. }
            | AgentEvent::QuestionRequested { .. }
            | AgentEvent::PlanUpdated { .. }
            | AgentEvent::DiffUpdated { .. }
            | AgentEvent::Notice { .. }
    )
}

/// Outcome of ingesting one event envelope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IngestOutcome {
    /// Event was validated, assigned the next sequence and persisted.
    Persisted { sequence: u64, critical: bool },
    /// The exact event id was already persisted; nothing was appended.
    Duplicate { sequence: u64, critical: bool },
    /// Non-critical streaming/telemetry event was persisted but the bounded
    /// dispatch queue was full, so dispatch was skipped.
    DroppedUnderBackpressure { sequence: u64 },
}

impl IngestOutcome {
    pub fn sequence(&self) -> u64 {
        match self {
            Self::Persisted { sequence, .. }
            | Self::Duplicate { sequence, .. }
            | Self::DroppedUnderBackpressure { sequence } => *sequence,
        }
    }
}

/// Errors returned by the ingestor. Critical persistence and channel failures
/// are surfaced instead of being swallowed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EventPipelineError {
    #[error(transparent)]
    Ownership(#[from] OwnershipViolation),
    #[error("failed to persist event {event_id} (critical={critical}): {message}")]
    Persistence {
        event_id: EventId,
        critical: bool,
        message: String,
    },
    #[error("event channel closed while dispatching {event_id} (critical={critical})")]
    ChannelClosed { event_id: EventId, critical: bool },
}

/// Snapshot of ingestor queue pressure and counters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackpressureStatus {
    pub capacity: usize,
    pub buffered: usize,
    pub persisted: u64,
    pub duplicates: u64,
    pub dropped_non_critical: u64,
    pub critical_blocked: u64,
    pub persistence_failures: u64,
    pub critical_failures: u64,
    pub ownership_rejections: u64,
    pub channel_closed: u64,
}

impl BackpressureStatus {
    /// Whether the bounded dispatch queue is currently full.
    pub fn is_backpressured(&self) -> bool {
        self.capacity > 0 && self.buffered >= self.capacity
    }
}

#[derive(Debug, Default)]
struct BackpressureMetrics {
    persisted: AtomicU64,
    duplicates: AtomicU64,
    dropped_non_critical: AtomicU64,
    critical_blocked: AtomicU64,
    persistence_failures: AtomicU64,
    critical_failures: AtomicU64,
    ownership_rejections: AtomicU64,
    channel_closed: AtomicU64,
}

impl BackpressureMetrics {
    fn get(counter: &AtomicU64) -> u64 {
        counter.load(Ordering::Relaxed)
    }

    fn inc(counter: &AtomicU64) {
        counter.fetch_add(1, Ordering::Relaxed);
    }
}

#[derive(Debug, Default)]
struct SequenceCursor {
    next: Option<u64>,
}

/// Validates, sequences, persists and optionally dispatches agent events.
pub struct EventIngestor {
    repository: Arc<dyn EventRepository>,
    ownership: EventOwnership,
    cursors: Mutex<HashMap<AgentSessionRecordId, Arc<Mutex<SequenceCursor>>>>,
    dispatch: Option<mpsc::Sender<AgentEventEnvelope>>,
    capacity: usize,
    metrics: Arc<BackpressureMetrics>,
    transactions: Option<Arc<dyn DurableTransactionPort>>,
}

impl EventIngestor {
    /// Creates an ingestor without an internal dispatch channel. Callers can
    /// feed its persisted events to an aggregator/dispatcher themselves.
    pub fn new(repository: Arc<dyn EventRepository>, ownership: EventOwnership) -> Self {
        Self {
            repository,
            ownership,
            cursors: Mutex::new(HashMap::new()),
            dispatch: None,
            capacity: 0,
            metrics: Arc::new(BackpressureMetrics::default()),
            transactions: None,
        }
    }

    /// Creates an ingestor attached to a bounded dispatch channel.
    ///
    /// Returns the ingestor and the receiving end of the channel. Critical
    /// events await capacity on the channel; non-critical events use
    /// `try_send` and are counted as dropped when the channel is full.
    pub fn with_bounded_channel(
        repository: Arc<dyn EventRepository>,
        ownership: EventOwnership,
        capacity: usize,
    ) -> (Self, mpsc::Receiver<AgentEventEnvelope>) {
        let capacity = capacity.max(1);
        let (tx, rx) = mpsc::channel(capacity);
        (
            Self {
                repository,
                ownership,
                cursors: Mutex::new(HashMap::new()),
                dispatch: Some(tx),
                capacity,
                metrics: Arc::new(BackpressureMetrics::default()),
                transactions: None,
            },
            rx,
        )
    }

    /// Attach a transactional port used for atomic event+turn writes.
    pub fn with_transactions(mut self, transactions: Arc<dyn DurableTransactionPort>) -> Self {
        self.transactions = Some(transactions);
        self
    }

    /// Current queue/backpressure snapshot.
    pub fn backpressure_status(&self) -> BackpressureStatus {
        let buffered = self
            .dispatch
            .as_ref()
            .map_or(0, |tx| self.capacity.saturating_sub(tx.capacity()));
        BackpressureStatus {
            capacity: self.capacity,
            buffered,
            persisted: BackpressureMetrics::get(&self.metrics.persisted),
            duplicates: BackpressureMetrics::get(&self.metrics.duplicates),
            dropped_non_critical: BackpressureMetrics::get(&self.metrics.dropped_non_critical),
            critical_blocked: BackpressureMetrics::get(&self.metrics.critical_blocked),
            persistence_failures: BackpressureMetrics::get(&self.metrics.persistence_failures),
            critical_failures: BackpressureMetrics::get(&self.metrics.critical_failures),
            ownership_rejections: BackpressureMetrics::get(&self.metrics.ownership_rejections),
            channel_closed: BackpressureMetrics::get(&self.metrics.channel_closed),
        }
    }

    /// Validates, sequences and durably appends one event.
    pub async fn ingest(
        &self,
        envelope: AgentEventEnvelope,
    ) -> Result<IngestOutcome, EventPipelineError> {
        self.ingest_with_turn_transition(envelope, None)
            .await
            .map(|(outcome, _)| outcome)
    }

    /// Validate, sequence, append and optionally update turn status in one
    /// transaction. Returns `(outcome, turn_transition_persisted)`.
    pub async fn ingest_with_turn_transition(
        &self,
        mut envelope: AgentEventEnvelope,
        transition: Option<TurnTransition>,
    ) -> Result<(IngestOutcome, bool), EventPipelineError> {
        if let Err(violation) = self.ownership.validate(&envelope) {
            BackpressureMetrics::inc(&self.metrics.ownership_rejections);
            return Err(EventPipelineError::Ownership(violation));
        }

        let critical = is_critical_event(&envelope.event);
        let event_id = envelope.event_id.clone();
        let cursor = self.cursor_for(&envelope.agent_session_id).await;
        let mut cursor = cursor.lock().await;

        let existing = match self.repository.get(&event_id).await {
            Ok(existing) => existing,
            Err(error) => return Err(self.persistence_error(&event_id, critical, error)),
        };
        if let Some(existing) = existing {
            BackpressureMetrics::inc(&self.metrics.duplicates);
            return Ok((
                IngestOutcome::Duplicate {
                    sequence: existing.envelope.sequence,
                    critical,
                },
                false,
            ));
        }

        if cursor.next.is_none() {
            let latest = match self
                .repository
                .latest_sequence(&envelope.agent_session_id)
                .await
            {
                Ok(latest) => latest,
                Err(error) => return Err(self.persistence_error(&event_id, critical, error)),
            };
            cursor.next = Some(latest.unwrap_or(0).saturating_add(1));
        }

        let sequence = cursor.next.unwrap_or(1);
        envelope.sequence = sequence;
        let mut turn_updated = false;
        let appended = if let (Some(transactions), Some(transition)) =
            (&self.transactions, transition.as_ref())
        {
            match transactions
                .append_event_with_turn_transition(&envelope, Utc::now(), Some(transition))
                .await
            {
                Ok(result) => {
                    turn_updated = result.turn_updated;
                    result.appended
                }
                Err(error) => return Err(self.persistence_error(&event_id, critical, error)),
            }
        } else {
            match self.repository.append(&envelope, Utc::now()).await {
                Ok(appended) => appended,
                Err(error) => return Err(self.persistence_error(&event_id, critical, error)),
            }
        };
        if !appended {
            // Confirm whether the exact event already existed (idempotent
            // append) vs an external sequence collision. Never silently drop a
            // brand-new event.
            match self.repository.get(&event_id).await {
                Ok(Some(existing)) => {
                    cursor.next = Some(
                        cursor
                            .next
                            .unwrap_or(sequence)
                            .max(existing.envelope.sequence.saturating_add(1)),
                    );
                    BackpressureMetrics::inc(&self.metrics.duplicates);
                    return Ok((
                        IngestOutcome::Duplicate {
                            sequence: existing.envelope.sequence,
                            critical,
                        },
                        false,
                    ));
                }
                Ok(None) => {
                    // Refresh sequence cursor from storage and surface the
                    // conflict so the caller knows this event was not persisted.
                    cursor.next = None;
                    return Err(self.persistence_error(
                        &event_id,
                        critical,
                        format!(
                            "event append returned false for unpersisted event {} at sequence {sequence}",
                            event_id
                        ),
                    ));
                }
                Err(error) => return Err(self.persistence_error(&event_id, critical, error)),
            }
        }
        cursor.next = Some(sequence.saturating_add(1));
        BackpressureMetrics::inc(&self.metrics.persisted);

        // Keep the per-session cursor lock across dispatch so subscribers see
        // strictly increasing sequence order even under backpressure.
        if let Some(tx) = &self.dispatch {
            if critical {
                if tx.capacity() == 0 {
                    BackpressureMetrics::inc(&self.metrics.critical_blocked);
                }
                if tx.send(envelope).await.is_err() {
                    BackpressureMetrics::inc(&self.metrics.channel_closed);
                    return Err(EventPipelineError::ChannelClosed { event_id, critical });
                }
            } else {
                match tx.try_send(envelope) {
                    Ok(()) => {}
                    Err(mpsc::error::TrySendError::Full(_)) => {
                        BackpressureMetrics::inc(&self.metrics.dropped_non_critical);
                        return Ok((
                            IngestOutcome::DroppedUnderBackpressure { sequence },
                            turn_updated,
                        ));
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => {
                        BackpressureMetrics::inc(&self.metrics.channel_closed);
                        return Err(EventPipelineError::ChannelClosed { event_id, critical });
                    }
                }
            }
        }

        Ok((
            IngestOutcome::Persisted { sequence, critical },
            turn_updated,
        ))
    }

    /// Drop a cached sequence cursor (for example when an agent session closes).
    pub async fn remove_cursor(&self, agent_session_id: &AgentSessionRecordId) {
        self.cursors.lock().await.remove(agent_session_id);
    }

    async fn cursor_for(
        &self,
        agent_session_id: &AgentSessionRecordId,
    ) -> Arc<Mutex<SequenceCursor>> {
        const MAX_CURSORS: usize = 512;
        let mut cursors = self.cursors.lock().await;
        if let Some(existing) = cursors.get(agent_session_id) {
            return Arc::clone(existing);
        }
        if cursors.len() >= MAX_CURSORS {
            // Evict cursors that are not currently locked by an active ingest.
            cursors.retain(|_, cursor| Arc::strong_count(cursor) > 1);
            if cursors.len() >= MAX_CURSORS
                && let Some(key) = cursors.keys().next().cloned()
            {
                cursors.remove(&key);
            }
        }
        cursors
            .entry(agent_session_id.clone())
            .or_insert_with(|| Arc::new(Mutex::new(SequenceCursor::default())))
            .clone()
    }

    fn persistence_error(
        &self,
        event_id: &EventId,
        critical: bool,
        error: impl ToString,
    ) -> EventPipelineError {
        BackpressureMetrics::inc(&self.metrics.persistence_failures);
        if critical {
            BackpressureMetrics::inc(&self.metrics.critical_failures);
        }
        EventPipelineError::Persistence {
            event_id: event_id.clone(),
            critical,
            message: error.to_string(),
        }
    }
}

#[async_trait]
impl AgentEventSink for EventIngestor {
    async fn publish(&self, event: AgentEventEnvelope) -> Result<(), AgentError> {
        self.ingest(event)
            .await
            .map(|_| ())
            .map_err(|error| AgentError::new(error.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    use chrono::{DateTime, Utc};
    use larkline_kernel::domain::agent_event::{MessageRole, ToolInfo, ToolResult};
    use larkline_kernel::domain::ids::{InteractionId, ProviderId, SessionId, TurnId};
    use larkline_kernel::domain::interaction::{PermissionKind, PermissionRequest};
    use serde_json::json;

    use larkline_contract::model::durable::StoredEvent;
    use larkline_contract::ports::repositories::RepositoryError;

    #[derive(Debug, Default)]
    struct FakeRepoState {
        events: Vec<StoredEvent>,
    }

    #[derive(Debug, Default)]
    struct FakeEventRepo {
        state: std::sync::Mutex<FakeRepoState>,
        fail_appends: AtomicBool,
    }

    impl FakeEventRepo {
        fn set_fail_appends(&self, fail: bool) {
            self.fail_appends.store(fail, Ordering::SeqCst);
        }

        fn events(&self) -> Vec<StoredEvent> {
            self.state.lock().unwrap().events.clone()
        }
    }

    #[async_trait]
    impl EventRepository for FakeEventRepo {
        async fn append(
            &self,
            event: &AgentEventEnvelope,
            persisted_at: DateTime<Utc>,
        ) -> Result<bool, RepositoryError> {
            if self.fail_appends.load(Ordering::SeqCst) {
                return Err(RepositoryError::new("injected append failure"));
            }
            let mut state = self.state.lock().unwrap();
            if let Some(existing) = state.events.iter().find(|stored| {
                stored.envelope.event_id == event.event_id
                    || (stored.envelope.agent_session_id == event.agent_session_id
                        && stored.envelope.sequence == event.sequence)
            }) {
                let _ = existing;
                return Ok(false);
            }
            state.events.push(StoredEvent {
                envelope: event.clone(),
                persisted_at,
            });
            Ok(true)
        }

        async fn list_by_session(
            &self,
            session_id: &SessionId,
        ) -> Result<Vec<StoredEvent>, RepositoryError> {
            Ok(self
                .state
                .lock()
                .unwrap()
                .events
                .iter()
                .filter(|stored| &stored.envelope.session_id == session_id)
                .cloned()
                .collect())
        }

        async fn list_by_turn(
            &self,
            turn_id: &TurnId,
        ) -> Result<Vec<StoredEvent>, RepositoryError> {
            Ok(self
                .state
                .lock()
                .unwrap()
                .events
                .iter()
                .filter(|stored| stored.envelope.turn_id.as_ref() == Some(turn_id))
                .cloned()
                .collect())
        }

        async fn get(&self, event_id: &EventId) -> Result<Option<StoredEvent>, RepositoryError> {
            Ok(self
                .state
                .lock()
                .unwrap()
                .events
                .iter()
                .find(|stored| &stored.envelope.event_id == event_id)
                .cloned())
        }

        async fn latest_sequence(
            &self,
            agent_session_id: &AgentSessionRecordId,
        ) -> Result<Option<u64>, RepositoryError> {
            Ok(self
                .state
                .lock()
                .unwrap()
                .events
                .iter()
                .filter(|stored| &stored.envelope.agent_session_id == agent_session_id)
                .map(|stored| stored.envelope.sequence)
                .max())
        }

        async fn prune_before(
            &self,
            _cutoff: DateTime<Utc>,
            _retain_critical: bool,
        ) -> Result<usize, RepositoryError> {
            Ok(0)
        }
    }

    fn ownership_with_turn() -> (EventOwnership, SessionId, AgentSessionRecordId, TurnId) {
        let ownership = EventOwnership::new();
        let session_id = SessionId::new("sess-1");
        let agent_id = AgentSessionRecordId::new("agent-1");
        let turn_id = TurnId::new("turn-1");
        ownership.register_session(session_id.clone(), agent_id.clone());
        ownership
            .register_turn(turn_id.clone(), session_id.clone(), agent_id.clone())
            .unwrap();
        (ownership, session_id, agent_id, turn_id)
    }

    fn envelope(
        event_id: &str,
        session_id: &SessionId,
        agent_id: &AgentSessionRecordId,
        turn_id: Option<&TurnId>,
        event: AgentEvent,
    ) -> AgentEventEnvelope {
        AgentEventEnvelope {
            event_id: EventId::new(event_id),
            session_id: session_id.clone(),
            agent_session_id: agent_id.clone(),
            turn_id: turn_id.cloned(),
            provider_id: ProviderId::new("pi"),
            sequence: 0,
            occurred_at: DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
            event,
            native: None,
        }
    }

    fn permission_request(
        session: &SessionId,
        agent: &AgentSessionRecordId,
        turn: &TurnId,
    ) -> PermissionRequest {
        PermissionRequest {
            id: InteractionId::new("perm-1"),
            session_id: session.clone(),
            agent_session_id: agent.clone(),
            turn_id: turn.clone(),
            provider_id: ProviderId::new("pi"),
            kind: PermissionKind::Tool,
            title: "Run tool".into(),
            description: None,
            resource: None,
            command: None,
            options: vec![],
            expires_at: None,
        }
    }

    #[tokio::test]
    async fn allocates_monotonic_sequences_and_is_idempotent_by_event_id() {
        let (ownership, session, agent, turn) = ownership_with_turn();
        let repo = Arc::new(FakeEventRepo::default());
        let ingestor = EventIngestor::new(repo.clone(), ownership);

        let first = ingestor
            .ingest(envelope(
                "e1",
                &session,
                &agent,
                None,
                AgentEvent::SessionStarted,
            ))
            .await
            .unwrap();
        assert_eq!(
            first,
            IngestOutcome::Persisted {
                sequence: 1,
                critical: true
            }
        );

        let second = ingestor
            .ingest(envelope(
                "e2",
                &session,
                &agent,
                Some(&turn),
                AgentEvent::TurnStarted,
            ))
            .await
            .unwrap();
        assert_eq!(second.sequence(), 2);

        let third = ingestor
            .ingest(envelope(
                "e3",
                &session,
                &agent,
                Some(&turn),
                AgentEvent::TextDelta {
                    message_id: None,
                    text: "hi".into(),
                },
            ))
            .await
            .unwrap();
        assert_eq!(
            third,
            IngestOutcome::Persisted {
                sequence: 3,
                critical: false
            }
        );

        let duplicate = ingestor
            .ingest(envelope(
                "e3",
                &session,
                &agent,
                Some(&turn),
                AgentEvent::TextDelta {
                    message_id: None,
                    text: "hi".into(),
                },
            ))
            .await
            .unwrap();
        assert_eq!(
            duplicate,
            IngestOutcome::Duplicate {
                sequence: 3,
                critical: false
            }
        );
        assert_eq!(repo.events().len(), 3);
        let sequences: Vec<u64> = repo.events().iter().map(|e| e.envelope.sequence).collect();
        assert_eq!(sequences, vec![1, 2, 3]);
    }

    #[tokio::test]
    async fn rejects_events_with_wrong_ownership_before_persistence() {
        let (ownership, session, agent, turn) = ownership_with_turn();
        let other_turn = TurnId::new("turn-foreign");
        let repo = Arc::new(FakeEventRepo::default());
        let ingestor = EventIngestor::new(repo.clone(), ownership);

        let error = ingestor
            .ingest(envelope(
                "e1",
                &session,
                &agent,
                Some(&other_turn),
                AgentEvent::TurnStarted,
            ))
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            EventPipelineError::Ownership(OwnershipViolation::UnknownTurn(_))
        ));

        let wrong_session = SessionId::new("sess-other");
        let error = ingestor
            .ingest(envelope(
                "e2",
                &wrong_session,
                &agent,
                None,
                AgentEvent::SessionStarted,
            ))
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            EventPipelineError::Ownership(OwnershipViolation::SessionMismatch { .. })
        ));

        // A permission request whose nested turn belongs to another turn is
        // rejected even if the envelope's turn field is absent.
        let mut request = permission_request(&session, &agent, &turn);
        request.turn_id = TurnId::new("turn-foreign");
        let error = ingestor
            .ingest(envelope(
                "e3",
                &session,
                &agent,
                None,
                AgentEvent::PermissionRequested { request },
            ))
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            EventPipelineError::Ownership(OwnershipViolation::UnknownTurn(_))
        ));

        assert!(repo.events().is_empty());
        assert_eq!(ingestor.backpressure_status().ownership_rejections, 3);
    }

    #[tokio::test]
    async fn critical_persistence_failure_fails_closed_without_advancing_sequence() {
        let (ownership, session, agent, turn) = ownership_with_turn();
        let repo = Arc::new(FakeEventRepo::default());
        let ingestor = EventIngestor::new(repo.clone(), ownership);
        let permission = permission_request(&session, &agent, &turn);
        let event = envelope(
            "e-critical",
            &session,
            &agent,
            Some(&turn),
            AgentEvent::PermissionRequested {
                request: permission,
            },
        );

        repo.set_fail_appends(true);
        let error = ingestor.ingest(event.clone()).await.unwrap_err();
        assert!(matches!(
            error,
            EventPipelineError::Persistence { critical: true, .. }
        ));
        assert!(repo.events().is_empty());
        let status = ingestor.backpressure_status();
        assert_eq!(status.persistence_failures, 1);
        assert_eq!(status.critical_failures, 1);

        repo.set_fail_appends(false);
        let retry = ingestor.ingest(event).await.unwrap();
        assert_eq!(
            retry,
            IngestOutcome::Persisted {
                sequence: 1,
                critical: true
            }
        );
        assert_eq!(repo.events()[0].envelope.sequence, 1);
    }

    #[tokio::test]
    async fn bounded_channel_drops_only_non_critical_under_backpressure() {
        let (ownership, session, agent, turn) = ownership_with_turn();
        let repo = Arc::new(FakeEventRepo::default());
        let (ingestor, mut rx) = EventIngestor::with_bounded_channel(repo.clone(), ownership, 1);

        let turn_started = ingestor
            .ingest(envelope(
                "e1",
                &session,
                &agent,
                Some(&turn),
                AgentEvent::TurnStarted,
            ))
            .await
            .unwrap();
        assert_eq!(turn_started.sequence(), 1);
        let status = ingestor.backpressure_status();
        assert_eq!(status.capacity, 1);
        assert_eq!(status.buffered, 1);
        assert!(status.is_backpressured());

        // Channel is full: a non-critical delta is coalesced away.
        let dropped = ingestor
            .ingest(envelope(
                "e2",
                &session,
                &agent,
                Some(&turn),
                AgentEvent::TextDelta {
                    message_id: None,
                    text: "chunk".into(),
                },
            ))
            .await
            .unwrap();
        assert_eq!(
            dropped,
            IngestOutcome::DroppedUnderBackpressure { sequence: 2 }
        );
        assert_eq!(ingestor.backpressure_status().dropped_non_critical, 1);

        // Draining makes room for the next non-critical event.
        let received = rx.recv().await.unwrap();
        assert_eq!(received.sequence, 1);
        let queued = ingestor
            .ingest(envelope(
                "e3",
                &session,
                &agent,
                Some(&turn),
                AgentEvent::TextDelta {
                    message_id: None,
                    text: "more".into(),
                },
            ))
            .await
            .unwrap();
        assert_eq!(queued.sequence(), 3);
        assert_eq!(ingestor.backpressure_status().buffered, 1);
        // The dropped event was still durably persisted.
        assert_eq!(repo.events().len(), 3);
    }

    #[tokio::test]
    async fn critical_events_carry_tool_and_message_lifecycle() {
        let (ownership, session, agent, turn) = ownership_with_turn();
        let repo = Arc::new(FakeEventRepo::default());
        let ingestor = EventIngestor::new(repo, ownership);

        let started = ingestor
            .ingest(envelope(
                "e1",
                &session,
                &agent,
                Some(&turn),
                AgentEvent::MessageStarted {
                    message_id: Some("m1".into()),
                    role: MessageRole::Assistant,
                },
            ))
            .await
            .unwrap();
        assert!(matches!(
            started,
            IngestOutcome::Persisted { critical: true, .. }
        ));

        let completed = ingestor
            .ingest(envelope(
                "e2",
                &session,
                &agent,
                Some(&turn),
                AgentEvent::ToolCompleted {
                    tool_call_id: "t1".into(),
                    result: ToolResult::text("boom", true),
                },
            ))
            .await
            .unwrap();
        assert!(matches!(
            completed,
            IngestOutcome::Persisted { critical: true, .. }
        ));

        let tool_started = ingestor
            .ingest(envelope(
                "e3",
                &session,
                &agent,
                Some(&turn),
                AgentEvent::ToolStarted {
                    tool: ToolInfo {
                        tool_call_id: "t1".into(),
                        name: "bash".into(),
                        title: None,
                        kind: None,
                        input: json!({"command": "ls"}),
                        locations: vec![],
                    },
                },
            ))
            .await
            .unwrap();
        assert!(matches!(
            tool_started,
            IngestOutcome::Persisted { critical: true, .. }
        ));
    }
}
