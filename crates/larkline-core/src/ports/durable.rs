//! Durable state repository ports (turns, events, interactions, outbox and
//! structured session/workspace/conversation aggregates).

use std::time::Duration;

use async_trait::async_trait;

use larkline_kernel::domain::{
    AgentEventEnvelope, AgentSession, AgentSessionRecordId, Conversation, ConversationScopeId,
    EventId, InteractionId, InteractionResponse, InteractionStatus, PendingInteraction, ProfileId,
    ProviderId, SessionId, Turn, TurnId, TurnStatus, Workspace, WorkspaceId,
};

use crate::domain::durable::{OutboxEntry, RecoverableTurn, StoredEvent};
use crate::ports::repositories::RepositoryError;

#[async_trait]
pub trait TurnRepository: Send + Sync {
    async fn insert(&self, turn: &Turn) -> Result<(), RepositoryError>;
    async fn get(&self, id: &TurnId) -> Result<Option<Turn>, RepositoryError>;
    async fn find_by_idempotency_key(&self, key: &str) -> Result<Option<Turn>, RepositoryError>;
    async fn update_status(
        &self,
        id: &TurnId,
        expected: TurnStatus,
        next: TurnStatus,
        error: Option<&larkline_kernel::domain::AgentError>,
    ) -> Result<bool, RepositoryError>;
    async fn list_by_session(&self, session_id: &SessionId) -> Result<Vec<Turn>, RepositoryError>;
    async fn next_sequence(&self, session_id: &SessionId) -> Result<u64, RepositoryError>;
    async fn list_recoverable(&self) -> Result<Vec<RecoverableTurn>, RepositoryError>;

    /// Count turns explicitly parked in `Unknown` for diagnostics.
    async fn count_unknown(&self) -> Result<usize, RepositoryError> {
        Ok(0)
    }

    /// Most recent unknown turn identifiers (oldest first) for diagnostics.
    async fn unknown_ids(&self, limit: usize) -> Result<Vec<TurnId>, RepositoryError> {
        let _ = limit;
        Ok(Vec::new())
    }

    /// List turns in one status, oldest first, capped by `limit`.
    async fn list_by_status(
        &self,
        status: TurnStatus,
        limit: usize,
    ) -> Result<Vec<Turn>, RepositoryError> {
        let _ = (status, limit);
        Ok(Vec::new())
    }

    /// Operator reconciliation for a turn parked in `Unknown`. This is the only
    /// explicit bypass of normal transition rules and only matches `Unknown`.
    async fn resolve_unknown(
        &self,
        id: &TurnId,
        next: TurnStatus,
        error: Option<&larkline_kernel::domain::AgentError>,
    ) -> Result<bool, RepositoryError> {
        let _ = (id, next, error);
        Ok(false)
    }
}

#[async_trait]
pub trait EventRepository: Send + Sync {
    /// Idempotent append keyed by `(agent_session_id, sequence)`. Returns
    /// `false` when the exact event already existed.
    async fn append(
        &self,
        event: &AgentEventEnvelope,
        persisted_at: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, RepositoryError>;
    async fn list_by_session(
        &self,
        session_id: &SessionId,
    ) -> Result<Vec<StoredEvent>, RepositoryError>;
    async fn list_by_turn(&self, turn_id: &TurnId) -> Result<Vec<StoredEvent>, RepositoryError>;
    async fn get(&self, event_id: &EventId) -> Result<Option<StoredEvent>, RepositoryError>;
    async fn latest_sequence(
        &self,
        agent_session_id: &AgentSessionRecordId,
    ) -> Result<Option<u64>, RepositoryError>;
    async fn prune_before(
        &self,
        cutoff: chrono::DateTime<chrono::Utc>,
        retain_critical: bool,
    ) -> Result<usize, RepositoryError>;
}

#[async_trait]
pub trait InteractionRepository: Send + Sync {
    async fn insert(&self, interaction: &PendingInteraction) -> Result<(), RepositoryError>;
    async fn get(
        &self,
        id: &larkline_kernel::domain::InteractionId,
    ) -> Result<Option<PendingInteraction>, RepositoryError>;
    async fn list_pending(&self) -> Result<Vec<PendingInteraction>, RepositoryError>;
    async fn list_by_turn(
        &self,
        turn_id: &TurnId,
    ) -> Result<Vec<PendingInteraction>, RepositoryError>;
    /// Atomic conditional transition from a non-terminal state.
    async fn resolve(
        &self,
        id: &larkline_kernel::domain::InteractionId,
        status: InteractionStatus,
        responder_user_id: Option<&str>,
        response: Option<&InteractionResponse>,
        responded_at: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, RepositoryError>;
    async fn cancel_for_turn(
        &self,
        turn_id: &TurnId,
        reason: &str,
    ) -> Result<usize, RepositoryError>;
    async fn expire_due(
        &self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<usize, RepositoryError>;
}

#[async_trait]
pub trait OutboxRepository: Send + Sync {
    async fn enqueue(&self, entry: &OutboxEntry) -> Result<bool, RepositoryError>;
    async fn get(&self, id: &str) -> Result<Option<OutboxEntry>, RepositoryError>;
    async fn due(
        &self,
        now: chrono::DateTime<chrono::Utc>,
        limit: usize,
    ) -> Result<Vec<OutboxEntry>, RepositoryError>;
    async fn claim(
        &self,
        id: &str,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Option<OutboxEntry>, RepositoryError>;
    async fn mark_sent(
        &self,
        id: &str,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), RepositoryError>;
    async fn mark_retry(
        &self,
        id: &str,
        attempts: u32,
        next_attempt_at: chrono::DateTime<chrono::Utc>,
        error: &str,
    ) -> Result<(), RepositoryError>;
    async fn mark_dead_letter(&self, id: &str, error: &str) -> Result<(), RepositoryError>;
    async fn pending_count(&self) -> Result<usize, RepositoryError>;

    /// List dead-letter entries, oldest first.
    async fn dead_letters(&self, limit: usize) -> Result<Vec<OutboxEntry>, RepositoryError> {
        let _ = limit;
        Ok(Vec::new())
    }

    /// Count permanent delivery failures parked outside automatic retry.
    async fn dead_letter_count(&self) -> Result<usize, RepositoryError> {
        Ok(self.dead_letters(usize::MAX).await?.len())
    }

    /// Move one dead-letter entry back to pending with a fresh attempt budget.
    async fn requeue_dead_letter(
        &self,
        id: &str,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, RepositoryError> {
        let _ = (id, now);
        Ok(false)
    }

    /// Delete one dead-letter entry (`Some(id)`) or every dead-letter entry.
    async fn purge_dead_letters(&self, id: Option<&str>) -> Result<usize, RepositoryError> {
        let _ = id;
        Ok(0)
    }

    /// Oldest not-yet-settled outbox row creation time for age diagnostics.
    async fn oldest_active_created_at(
        &self,
    ) -> Result<Option<chrono::DateTime<chrono::Utc>>, RepositoryError> {
        Ok(None)
    }
}

#[async_trait]
pub trait ConversationRepository: Send + Sync {
    async fn upsert(&self, conversation: &Conversation) -> Result<(), RepositoryError>;
    async fn get(&self, id: &ConversationScopeId) -> Result<Option<Conversation>, RepositoryError>;
    async fn list_by_profile(
        &self,
        profile_id: &ProfileId,
    ) -> Result<Vec<Conversation>, RepositoryError>;
}

#[async_trait]
pub trait AgentSessionRepository: Send + Sync {
    async fn upsert(&self, session: &AgentSession) -> Result<(), RepositoryError>;
    async fn get(&self, id: &AgentSessionRecordId)
    -> Result<Option<AgentSession>, RepositoryError>;
    async fn list_by_session(
        &self,
        session_id: &SessionId,
    ) -> Result<Vec<AgentSession>, RepositoryError>;
    async fn find_resumable(
        &self,
        session_id: &SessionId,
        provider_id: &ProviderId,
    ) -> Result<Option<AgentSession>, RepositoryError>;
}

#[async_trait]
pub trait WorkspaceRecordRepository: Send + Sync {
    async fn upsert(&self, workspace: &Workspace) -> Result<(), RepositoryError>;
    async fn get(&self, id: &WorkspaceId) -> Result<Option<Workspace>, RepositoryError>;
    async fn list_by_profile(
        &self,
        profile_id: &ProfileId,
    ) -> Result<Vec<Workspace>, RepositoryError>;
}

/// Durable inbound-event deduplication keyed by Feishu message id.
#[async_trait]
pub trait InboundMessageRepository: Send + Sync {
    /// Atomically record a message id. Returns `true` for the first delivery
    /// and `false` when the exact inbound event was already accepted.
    async fn mark_seen(
        &self,
        message_id: &str,
        scope: &str,
        received_at: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, RepositoryError>;
}

/// Extension of the existing pending queue port with retention visibility.
pub trait RetentionPolicy: Send + Sync {
    fn retention(&self) -> Duration;
}

/// Atomic turn transition paired with one event append.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnTransition {
    pub turn_id: TurnId,
    pub expected: TurnStatus,
    pub next: TurnStatus,
    pub error: Option<larkline_kernel::domain::AgentError>,
}

/// Outcome of an atomic event append + optional turn transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EventWriteResult {
    pub appended: bool,
    pub turn_updated: bool,
}

/// Outcome of an atomic interaction write + optional turn transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct InteractionWriteResult {
    pub changed: bool,
    pub turn_updated: bool,
}

/// Outcome of an atomic terminal turn update + final reply outbox enqueue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TurnFinalizeResult {
    pub turn_updated: bool,
    pub outbox_enqueued: bool,
}

/// Transactional subset of durable repositories for composite writes.
///
/// Implementations must execute both writes in one database transaction. When
/// a transition is present and the event append succeeds, the turn status
/// update is committed together with the event.
#[async_trait]
pub trait DurableTransactionPort: Send + Sync {
    async fn append_event_with_turn_transition(
        &self,
        event: &larkline_kernel::domain::AgentEventEnvelope,
        persisted_at: chrono::DateTime<chrono::Utc>,
        transition: Option<&TurnTransition>,
    ) -> Result<EventWriteResult, RepositoryError>;

    async fn insert_interaction_with_turn_transition(
        &self,
        interaction: &PendingInteraction,
        transition: Option<&TurnTransition>,
    ) -> Result<InteractionWriteResult, RepositoryError>;

    async fn resolve_interaction_with_turn_transition(
        &self,
        id: &InteractionId,
        status: InteractionStatus,
        responder_user_id: Option<&str>,
        response: Option<&InteractionResponse>,
        responded_at: chrono::DateTime<chrono::Utc>,
        transition: Option<&TurnTransition>,
    ) -> Result<InteractionWriteResult, RepositoryError>;

    async fn finalize_turn_with_outbox(
        &self,
        transition: &TurnTransition,
        outbox: &OutboxEntry,
    ) -> Result<TurnFinalizeResult, RepositoryError>;
}

/// Result of a durable audit/session cleanup pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CleanupReport {
    pub dry_run: bool,
    pub audit_deleted: bool,
    pub sessions: usize,
    pub top_level_sessions: usize,
    pub turns: usize,
    pub events: usize,
    pub messages: usize,
    pub interactions: usize,
    pub inbound_messages: usize,
    pub outbox: usize,
}

#[async_trait]
pub trait DurableMaintenancePort: Send + Sync {
    /// Delete terminal sessions older than the cutoffs and settled outbox /
    /// inbound-dedup rows. When `delete_audit` is false, session rows are
    /// removed while turn/event/message/interaction audit rows stay.
    /// `dry_run` only computes the projected counts.
    async fn cleanup_before(
        &self,
        session_cutoff: Option<chrono::DateTime<chrono::Utc>>,
        outbox_cutoff: Option<chrono::DateTime<chrono::Utc>>,
        inbound_cutoff: Option<chrono::DateTime<chrono::Utc>>,
        delete_audit: bool,
        dry_run: bool,
    ) -> Result<CleanupReport, RepositoryError>;
}
