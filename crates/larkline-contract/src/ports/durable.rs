//! Durable state repository ports (turns, events, interactions, outbox and
//! structured session/workspace/conversation aggregates).

use std::time::Duration;

use async_trait::async_trait;

use larkline_kernel::domain::{
    AgentEventEnvelope, AgentSession, AgentSessionRecordId, Conversation, ConversationScopeId,
    EventId, InteractionId, InteractionResponse, InteractionStatus, PendingInteraction, ProfileId,
    ProviderId, SessionId, Turn, TurnId, TurnStatus, Workspace, WorkspaceId,
};

use crate::model::durable::{OutboxEntry, RecoverableTurn, StoredEvent};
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
    /// Implementations must write the audit row and synchronize the agent
    /// session status in the same transaction. `Completed` is only allowed
    /// when a final-reply outbox entry already exists for the turn.
    async fn resolve_unknown(
        &self,
        id: &TurnId,
        next: TurnStatus,
        error: Option<&larkline_kernel::domain::AgentError>,
        operator: &str,
        reason: &str,
    ) -> Result<bool, RepositoryError> {
        let _ = (id, next, error, operator, reason);
        Ok(false)
    }

    /// Reconciliation audit rows for one turn, oldest first.
    async fn reconciliations(
        &self,
        id: &TurnId,
    ) -> Result<Vec<TurnReconciliation>, RepositoryError> {
        let _ = id;
        Ok(Vec::new())
    }

    /// Persist origin metadata for deterministic recovery reconstruction.
    async fn save_origin(
        &self,
        id: &TurnId,
        origin: &crate::model::durable::TurnOrigin,
    ) -> Result<(), RepositoryError> {
        let _ = (id, origin);
        Ok(())
    }

    /// Load persisted origin metadata for one turn.
    async fn origin(
        &self,
        id: &TurnId,
    ) -> Result<Option<crate::model::durable::TurnOrigin>, RepositoryError> {
        let _ = id;
        Ok(None)
    }

    /// Persist the exact final reply payload snapshot for crash-window
    /// reconstruction. Must be written before the deferred terminal event.
    async fn save_final_reply(
        &self,
        id: &TurnId,
        payload: &serde_json::Value,
    ) -> Result<(), RepositoryError> {
        let _ = (id, payload);
        Ok(())
    }

    /// Load a persisted final reply snapshot.
    async fn final_reply(&self, id: &TurnId) -> Result<Option<serde_json::Value>, RepositoryError> {
        let _ = id;
        Ok(None)
    }

    /// Persist the live card deck binding (primary + continuation message ids)
    /// for crash-recovery reuse and orphan retirement.
    async fn save_card_binding(
        &self,
        id: &TurnId,
        binding: &crate::model::durable::CardDeckBinding,
    ) -> Result<(), RepositoryError> {
        let _ = (id, binding);
        Ok(())
    }

    /// Load a persisted card deck binding for one turn.
    async fn card_binding(
        &self,
        id: &TurnId,
    ) -> Result<Option<crate::model::durable::CardDeckBinding>, RepositoryError> {
        let _ = id;
        Ok(None)
    }

    /// Update status and persist a structured reason when moving to Unknown.
    async fn update_status_with_reason(
        &self,
        id: &TurnId,
        expected: TurnStatus,
        next: TurnStatus,
        error: Option<&larkline_kernel::domain::AgentError>,
        unknown_reason: Option<&str>,
    ) -> Result<bool, RepositoryError> {
        let _ = unknown_reason;
        self.update_status(id, expected, next, error).await
    }

    /// Structured reasons for turns parked in Unknown, oldest first.
    async fn unknown_reasons(
        &self,
        limit: usize,
    ) -> Result<Vec<(TurnId, String)>, RepositoryError> {
        let _ = limit;
        Ok(Vec::new())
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

    /// Interaction history filtered by status/since with offset pagination,
    /// newest request first.
    async fn list_filtered(
        &self,
        status: Option<larkline_kernel::domain::InteractionStatus>,
        since: Option<chrono::DateTime<chrono::Utc>>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<PendingInteraction>, RepositoryError> {
        let _ = (since, offset);
        let all = self.list_pending().await?;
        Ok(all
            .into_iter()
            .filter(|interaction| status.is_none_or(|status| interaction.status == status))
            .take(limit)
            .collect())
    }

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

    /// Lease-guarded completion: only marks `sent` when the row is still in
    /// `sending` with the matching claim timestamp. Returns `false` if another
    /// worker reclaimed or settled the entry first.
    async fn mark_sent_if_claimed(
        &self,
        id: &str,
        claimed_at: Option<chrono::DateTime<chrono::Utc>>,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, RepositoryError> {
        let _ = claimed_at;
        self.mark_sent(id, now).await?;
        Ok(true)
    }

    /// Lease-guarded retry: only transitions to `retry` when the row is still
    /// in `sending` with the matching claim timestamp.
    async fn mark_retry_if_claimed(
        &self,
        id: &str,
        claimed_at: Option<chrono::DateTime<chrono::Utc>>,
        attempts: u32,
        next_attempt_at: chrono::DateTime<chrono::Utc>,
        error: &str,
    ) -> Result<bool, RepositoryError> {
        let _ = claimed_at;
        self.mark_retry(id, attempts, next_attempt_at, error)
            .await?;
        Ok(true)
    }

    /// Lease-guarded dead-letter: only transitions to `dead_letter` when the
    /// row is still in `sending` with the matching claim timestamp.
    async fn mark_dead_letter_if_claimed(
        &self,
        id: &str,
        claimed_at: Option<chrono::DateTime<chrono::Utc>>,
        error: &str,
    ) -> Result<bool, RepositoryError> {
        let _ = claimed_at;
        self.mark_dead_letter(id, error).await?;
        Ok(true)
    }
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

    /// List outbox rows newest first, optionally filtered by status.
    async fn recent(
        &self,
        status: Option<crate::model::durable::OutboxStatus>,
        limit: usize,
    ) -> Result<Vec<OutboxEntry>, RepositoryError> {
        let _ = (status, limit);
        Ok(Vec::new())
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

/// Request to atomically create a turn (plus logical session / agent session /
/// optional origin) if no turn with the same `idempotency_key` already exists.
#[derive(Debug, Clone)]
pub struct BeginTurnRequest {
    pub session_id: SessionId,
    pub conversation_id: ConversationScopeId,
    pub workspace_id: WorkspaceId,
    pub agent_session: AgentSession,
    pub turn_id: TurnId,
    pub idempotency_key: String,
    pub started_at: chrono::DateTime<chrono::Utc>,
    pub origin: Option<crate::model::durable::TurnOrigin>,
}

/// Outcome of [`DurableTransactionPort::begin_turn_atomic`].
#[derive(Debug, Clone)]
pub enum BeginTurnResult {
    Created(Turn),
    Duplicate(Turn),
}

/// Transactional subset of durable repositories for composite writes.
///
/// Implementations must execute both writes in one database transaction. When
/// a transition is present and the event append succeeds, the turn status
/// update is committed together with the event.
#[async_trait]
pub trait DurableTransactionPort: Send + Sync {
    async fn begin_turn_atomic(
        &self,
        request: &BeginTurnRequest,
    ) -> Result<BeginTurnResult, RepositoryError> {
        let _ = request;
        Err(RepositoryError::new(
            "begin_turn_atomic is not implemented by this transaction port",
        ))
    }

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

/// One explicit operator reconciliation of a turn parked in `Unknown`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnReconciliation {
    pub turn_id: TurnId,
    pub old_status: TurnStatus,
    pub new_status: TurnStatus,
    pub operator: String,
    pub reason: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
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
    pub outbox_operations: usize,
    pub interaction_operations: usize,
    pub turn_origins: usize,
    pub turn_reconciliations: usize,
    pub turn_final_replies: usize,
    /// Session rows left intact because audit retention was requested.
    pub skipped_sessions: usize,
    /// Child audit rows referencing already-missing parent sessions that were
    /// removed during an audit-deleting cleanup pass.
    pub orphan_rows_removed: usize,
}

/// Structural and referential integrity snapshot for durable storage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntegrityReport {
    pub schema_ok: bool,
    pub schema_version: i64,
    pub expected_schema_version: i64,
    pub missing_tables: Vec<String>,
    pub missing_indexes: Vec<String>,
    pub quick_check_ok: bool,
    pub quick_check: String,
    pub orphan_events: usize,
    pub orphan_turns: usize,
    pub orphan_messages: usize,
    pub orphan_interactions: usize,
    pub orphan_turn_origins: usize,
    pub orphan_turn_reconciliations: usize,
    pub orphan_turn_final_replies: usize,
    /// Operator audit rows retained after their parent was purged or pruned.
    /// These are valid historical audit, not structural corruption.
    pub detached_outbox_operations: usize,
    pub detached_interaction_operations: usize,
}

impl Default for IntegrityReport {
    fn default() -> Self {
        Self {
            schema_ok: true,
            schema_version: 0,
            expected_schema_version: 0,
            missing_tables: Vec::new(),
            missing_indexes: Vec::new(),
            quick_check_ok: true,
            quick_check: "not checked".to_string(),
            orphan_events: 0,
            orphan_turns: 0,
            orphan_messages: 0,
            orphan_interactions: 0,
            orphan_turn_origins: 0,
            orphan_turn_reconciliations: 0,
            orphan_turn_final_replies: 0,
            detached_outbox_operations: 0,
            detached_interaction_operations: 0,
        }
    }
}

impl IntegrityReport {
    pub fn is_ok(&self) -> bool {
        self.schema_ok
            && self.missing_indexes.is_empty()
            && self.quick_check_ok
            && self.orphan_events == 0
            && self.orphan_turns == 0
            && self.orphan_messages == 0
            && self.orphan_interactions == 0
            && self.orphan_turn_origins == 0
            && self.orphan_turn_reconciliations == 0
            && self.orphan_turn_final_replies == 0
    }

    pub fn orphan_total(&self) -> usize {
        self.orphan_events
            + self.orphan_turns
            + self.orphan_messages
            + self.orphan_interactions
            + self.orphan_turn_origins
            + self.orphan_turn_reconciliations
            + self.orphan_turn_final_replies
    }
}

/// One maintenance task's most recent outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaintenanceTaskDiagnostics {
    pub task: String,
    pub last_run_at: Option<String>,
    pub last_success: Option<bool>,
    pub last_summary: Option<String>,
    pub duration_ms: Option<u64>,
}

/// Read-only storage-level maintenance diagnostics surfaced by in-chat doctor.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MaintenanceDiagnostics {
    pub database_bytes: u64,
    pub wal_bytes: u64,
    pub page_count: i64,
    pub page_size: i64,
    pub freelist_count: i64,
    pub journal_mode: String,
    pub lease_owner: Option<String>,
    pub lease_until: Option<String>,
    pub last_run_at: Option<String>,
    pub last_success: Option<bool>,
    pub last_summary: Option<String>,
    /// Recent outcomes for every recorded maintenance task (`cleanup`,
    /// `repair`, `checkpoint`).
    pub tasks: Vec<MaintenanceTaskDiagnostics>,
}

#[async_trait]
pub trait DurableMaintenancePort: Send + Sync {
    /// Delete terminal sessions older than the cutoffs and settled outbox /
    /// inbound-dedup rows. When `delete_audit` is false, session parents and
    /// their turn/event/message/interaction audit rows are all retained; only
    /// parentless outbox and inbound-dedup rows are pruned. When `delete_audit`
    /// is true, fully expired sessions and their audit children are removed
    /// atomically. `dry_run` only computes the projected counts.
    async fn cleanup_before(
        &self,
        session_cutoff: Option<chrono::DateTime<chrono::Utc>>,
        outbox_cutoff: Option<chrono::DateTime<chrono::Utc>>,
        inbound_cutoff: Option<chrono::DateTime<chrono::Utc>>,
        operations_cutoff: Option<chrono::DateTime<chrono::Utc>>,
        delete_audit: bool,
        dry_run: bool,
    ) -> Result<CleanupReport, RepositoryError>;

    /// Validate schema, SQLite quick_check and orphan audit references.
    async fn verify_integrity(&self) -> Result<IntegrityReport, RepositoryError> {
        Ok(IntegrityReport::default())
    }

    /// Storage/maintenance diagnostics. Implementations without a backing
    /// store return defaults.
    async fn diagnostics(&self) -> Result<MaintenanceDiagnostics, RepositoryError> {
        Ok(MaintenanceDiagnostics::default())
    }

    /// Best-effort periodic WAL checkpoint; non-blocking relative to readers.
    async fn checkpoint_wal_passive(&self) -> Result<(), RepositoryError> {
        Ok(())
    }

    /// Best-effort maintenance lease so concurrent runtimes/CLI do not clean
    /// the same store at once. Implementations without support allow the run.
    async fn acquire_maintenance_lease(
        &self,
        owner: &str,
        ttl_secs: u64,
    ) -> Result<bool, RepositoryError> {
        let _ = (owner, ttl_secs);
        Ok(true)
    }

    async fn renew_maintenance_lease(
        &self,
        owner: &str,
        ttl_secs: u64,
    ) -> Result<bool, RepositoryError> {
        let _ = (owner, ttl_secs);
        Ok(true)
    }

    async fn release_maintenance_lease(&self, owner: &str) -> Result<(), RepositoryError> {
        let _ = owner;
        Ok(())
    }

    async fn record_maintenance_result(
        &self,
        success: bool,
        summary: &str,
    ) -> Result<(), RepositoryError> {
        self.record_maintenance_task("cleanup", success, summary, None)
            .await
    }

    /// Record the outcome of one named maintenance task.
    async fn record_maintenance_task(
        &self,
        task: &str,
        success: bool,
        summary: &str,
        duration_ms: Option<u64>,
    ) -> Result<(), RepositoryError> {
        let _ = (task, success, summary, duration_ms);
        Ok(())
    }
}
