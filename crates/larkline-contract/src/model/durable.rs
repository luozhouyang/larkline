//! Durable runtime records shared by persistence adapters and application
//! services.

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use larkline_kernel::domain::{
    AgentSession, AgentSessionRecordId, AgentSessionStatus, Conversation, ConversationScopeId,
    EventId, InteractionResponse, InteractionStatus, PendingInteraction, ProfileId, ProviderId,
    SessionId, Turn, TurnId, TurnStatus, Workspace, WorkspaceId,
};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoredEvent {
    pub envelope: larkline_kernel::domain::agent_event::AgentEventEnvelope,
    pub persisted_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutboxStatus {
    Pending,
    Sending,
    Retry,
    Sent,
    DeadLetter,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OutboxEntry {
    pub id: String,
    pub profile_id: ProfileId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<ConversationScopeId>,
    pub aggregate_id: String,
    pub aggregate_version: u64,
    pub destination: String,
    pub payload: Value,
    pub status: OutboxStatus,
    pub attempts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_attempt_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    pub created_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sent_at: Option<DateTime<Utc>>,
}

/// How long a row may remain in `sending` before another dispatcher may
/// reclaim it. A process crash between claim and mark_sent/mark_retry leaves
/// rows in `sending`; reclaiming after this timeout preserves at-least-once
/// delivery without letting rows stay stuck forever.
pub const OUTBOX_SENDING_TIMEOUT_SECS: i64 = 60;

impl OutboxEntry {
    pub fn is_due(&self, now: DateTime<Utc>) -> bool {
        match self.status {
            OutboxStatus::Pending | OutboxStatus::Retry => {
                self.next_attempt_at.is_none_or(|due| due <= now)
            }
            OutboxStatus::Sending => {
                // `next_attempt_at` records the claim time for sending rows.
                // Legacy rows without a claim timestamp are reclaimable
                // immediately so they can never remain stuck forever.
                self.next_attempt_at.is_none_or(|claimed_at| {
                    now.signed_duration_since(claimed_at)
                        >= Duration::seconds(OUTBOX_SENDING_TIMEOUT_SECS)
                })
            }
            OutboxStatus::Sent | OutboxStatus::DeadLetter => false,
        }
    }
}

/// Classification for a turn parked in `Unknown`, derived from its recovery
/// error message so diagnostics do not require a separate reason column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnknownTurnReason {
    ProviderUnconfirmed,
    TerminalEventBlocked,
    MissingOrigin,
    ReconstructorUnavailable,
    ReplyNotReconstructable,
    Other,
}

impl UnknownTurnReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ProviderUnconfirmed => "provider_unconfirmed",
            Self::TerminalEventBlocked => "terminal_event_blocked",
            Self::MissingOrigin => "missing_origin",
            Self::ReconstructorUnavailable => "reconstructor_unavailable",
            Self::ReplyNotReconstructable => "reply_not_reconstructable",
            Self::Other => "other",
        }
    }
}

pub fn classify_unknown_turn(turn: &Turn) -> UnknownTurnReason {
    let Some(error) = turn.error.as_ref() else {
        return UnknownTurnReason::Other;
    };
    classify_unknown_reason(&error.message)
}

pub fn parse_unknown_reason(value: &str) -> Option<UnknownTurnReason> {
    Some(match value {
        "provider_unconfirmed" => UnknownTurnReason::ProviderUnconfirmed,
        "terminal_event_blocked" => UnknownTurnReason::TerminalEventBlocked,
        "missing_origin" => UnknownTurnReason::MissingOrigin,
        "reconstructor_unavailable" => UnknownTurnReason::ReconstructorUnavailable,
        "reply_not_reconstructable" => UnknownTurnReason::ReplyNotReconstructable,
        "other" => UnknownTurnReason::Other,
        _ => return None,
    })
}

pub fn classify_unknown_reason(message: &str) -> UnknownTurnReason {
    let message = message.to_ascii_lowercase();
    if message.contains("reply could not be reconstructed") {
        return UnknownTurnReason::ReplyNotReconstructable;
    }
    if message.contains("reconstructor unavailable") {
        UnknownTurnReason::ReconstructorUnavailable
    } else if message.contains("missing turn origin") || message.contains("missing origin") {
        UnknownTurnReason::MissingOrigin
    } else if message.contains("terminal event") || message.contains("replay blocked") {
        UnknownTurnReason::TerminalEventBlocked
    } else if message.contains("could not be confirmed") || message.contains("provider") {
        UnknownTurnReason::ProviderUnconfirmed
    } else {
        UnknownTurnReason::Other
    }
}

/// Recovery summary emitted at startup so operators can diagnose how many
/// runs require manual attention.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryReport {
    pub recovered_turns: usize,
    pub interrupted_turns: usize,
    pub unknown_turns: usize,
    /// Active turns that already had a persisted terminal event before a
    /// crash. They are either reconstructed/reconciled or parked in Unknown;
    /// prompts are never replayed.
    pub terminal_event_turns: usize,
    /// Completed crash-window turns whose deterministic final outbox entry was
    /// reconstructed and committed atomically.
    pub reconstructed_turns: usize,
    pub closed_interactions: usize,
    pub due_outbox: usize,
}

/// Origin metadata captured when a turn is created so a crash window after a
/// persisted terminal event can rebuild the deterministic final reply target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnOrigin {
    pub profile_id: ProfileId,
    pub scope: String,
    pub chat_id: String,
    pub source_message_id: String,
    pub reply_mode: String,
}

/// Persisted correlation between one durable turn and the live Feishu card
/// messages created while that turn streamed.
///
/// Storing this mapping lets crash recovery reuse or retire pre-crash
/// continuation cards instead of leaving orphaned streaming cards in chat.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardDeckBinding {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary_message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub continuation_message_ids: Vec<String>,
    #[serde(default)]
    pub paused: bool,
}

impl CardDeckBinding {
    pub fn is_empty(&self) -> bool {
        self.primary_message_id.is_none() && self.continuation_message_ids.is_empty()
    }
}

/// A turn row plus the provider/session metadata needed to check whether a
/// recovered run is still alive.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecoverableTurn {
    pub turn: Turn,
    pub provider_id: ProviderId,
    pub native_session_id: Option<String>,
    pub runtime_id: Option<larkline_kernel::domain::RuntimeId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<TurnOrigin>,
    /// Exact final reply payload snapshot persisted before the deferred
    /// terminal event, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_reply: Option<Value>,
    /// Persisted primary and continuation card message ids for this turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card_binding: Option<CardDeckBinding>,
}

/// Persisted session aggregate used by session/agent-session repositories.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionBundle {
    pub session: larkline_kernel::domain::Session,
    pub agent_sessions: Vec<AgentSession>,
    pub turns: Vec<Turn>,
}

pub type ConversationRecord = Conversation;
pub type WorkspaceRecord = Workspace;
pub type AgentSessionRecord = AgentSession;
pub type InteractionRecord = PendingInteraction;

// Keep imports used by generated serde schemas and downstream adapters visible.
const _: () = {
    let _ = std::mem::size_of::<
        Option<(
            TurnStatus,
            InteractionStatus,
            EventId,
            InteractionResponse,
            AgentSessionStatus,
            TurnId,
            SessionId,
            AgentSessionRecordId,
            WorkspaceId,
        )>,
    >();
};
