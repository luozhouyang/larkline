//! SQLite adapter tests: schema migrations, idempotency, conditional updates,
//! outbox scheduling, interaction expiry, reopen persistence, recovery and
//! legacy import.

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Duration, TimeZone, Utc};
use serde_json::json;

use larkline_contract::model::durable::{OUTBOX_SENDING_TIMEOUT_SECS, OutboxEntry, OutboxStatus};
use larkline_core::application::recovery::{
    ProviderTurnInspector, ProviderTurnState, RecoveryManager,
};
use larkline_kernel::domain::agent_event::{AgentEvent, AgentEventEnvelope};
use larkline_kernel::domain::ids::{
    AgentSessionRecordId, ConversationScopeId, EventId, InteractionId, ProfileId, ProviderId,
    SessionId, TurnId, WorkspaceId,
};
use larkline_kernel::domain::{
    AgentError, AgentSession, AgentSessionStatus, AgentTransport, Conversation, InteractionPayload,
    InteractionResponse, InteractionStatus, PendingInteraction, QuestionRequest, Resumability,
    Turn, TurnStatus, Workspace,
};

use super::SqliteStore;
use super::legacy::{import_legacy_state, plan_legacy_import, validate_legacy_import};

fn ts(seconds: i64) -> DateTime<Utc> {
    Utc.timestamp_opt(1_700_000_000 + seconds, 0).unwrap()
}

fn turn(id: &str, key: &str, sequence: u64, status: TurnStatus) -> Turn {
    Turn {
        id: TurnId::new(id),
        session_id: SessionId::new("session-1"),
        agent_session_id: AgentSessionRecordId::new("agent-1"),
        sequence,
        status,
        idempotency_key: key.to_string(),
        started_at: None,
        completed_at: None,
        error: None,
    }
}

fn agent_session(id: &str, status: AgentSessionStatus) -> AgentSession {
    AgentSession {
        id: AgentSessionRecordId::new(id),
        session_id: SessionId::new("session-1"),
        provider_id: ProviderId::new("claude"),
        transport: AgentTransport::NativeStdio,
        native_session_id: Some("native-1".to_string()),
        runtime_id: None,
        cwd_at_creation: "/work".into(),
        resumability: Resumability::Resumable,
        status,
        metadata: json!({"source": "test"}),
    }
}

fn event_envelope(event_id: &str, sequence: u64, text: &str) -> AgentEventEnvelope {
    AgentEventEnvelope {
        event_id: EventId::new(event_id),
        session_id: SessionId::new("session-1"),
        agent_session_id: AgentSessionRecordId::new("agent-1"),
        turn_id: Some(TurnId::new("turn-1")),
        provider_id: ProviderId::new("claude"),
        sequence,
        occurred_at: ts(sequence as i64),
        event: AgentEvent::TextDelta {
            message_id: None,
            text: text.to_string(),
        },
        native: None,
    }
}

fn interaction(id: &str, turn_id: &str, expires_at: Option<DateTime<Utc>>) -> PendingInteraction {
    PendingInteraction {
        id: InteractionId::new(id),
        session_id: SessionId::new("session-1"),
        agent_session_id: AgentSessionRecordId::new("agent-1"),
        turn_id: TurnId::new(turn_id),
        provider_id: ProviderId::new("claude"),
        payload: InteractionPayload::Question(QuestionRequest {
            id: InteractionId::new(id),
            session_id: SessionId::new("session-1"),
            agent_session_id: AgentSessionRecordId::new("agent-1"),
            turn_id: TurnId::new(turn_id),
            provider_id: ProviderId::new("claude"),
            title: "Question".to_string(),
            questions: Vec::new(),
            expires_at,
        }),
        status: InteractionStatus::Pending,
        requested_at: ts(0),
        expires_at,
        responded_at: None,
        responder_user_id: None,
        response: None,
    }
}

fn outbox_entry(
    id: &str,
    destination: &str,
    aggregate_id: &str,
    version: u64,
    status: OutboxStatus,
    next_attempt_at: Option<DateTime<Utc>>,
) -> OutboxEntry {
    OutboxEntry {
        id: id.to_string(),
        profile_id: ProfileId::new("bot"),
        conversation_id: Some(ConversationScopeId::new("conversation-1")),
        aggregate_id: aggregate_id.to_string(),
        aggregate_version: version,
        destination: destination.to_string(),
        payload: json!({"card": "update"}),
        status,
        attempts: 0,
        next_attempt_at,
        last_error: None,
        created_at: ts(0),
        sent_at: None,
    }
}

fn conversation(id: &str, chat_id: &str, thread_id: Option<&str>) -> Conversation {
    Conversation {
        id: ConversationScopeId::new(id),
        profile_id: ProfileId::new("bot"),
        chat_id: chat_id.to_string(),
        thread_id: thread_id.map(str::to_string),
        owner_user_id: Some("ou_1".to_string()),
        created_at: ts(0),
        updated_at: ts(1),
    }
}

fn workspace(id: &str, name: &str, path: &str) -> Workspace {
    Workspace {
        id: WorkspaceId::new(id),
        profile_id: ProfileId::new("bot"),
        name: name.to_string(),
        canonical_path: path.into(),
        created_at: ts(0),
        updated_at: ts(1),
    }
}

mod cleanup;
mod core_queries;
mod events_turns;
mod integrity_maintenance;
mod legacy_import;
mod payload_bridge;
mod reconciliation;
mod records;
mod recovery;
mod snapshots;
mod tasks;

struct MapInspector {
    states: HashMap<TurnId, ProviderTurnState>,
}

#[async_trait]
impl ProviderTurnInspector for MapInspector {
    async fn inspect(
        &self,
        turn: &larkline_contract::model::durable::RecoverableTurn,
    ) -> ProviderTurnState {
        self.states
            .get(&turn.turn.id)
            .copied()
            .unwrap_or(ProviderTurnState::Unknown)
    }
}

struct FixedClock(i64);

impl larkline_contract::ports::time::Clock for FixedClock {
    fn now_ms(&self) -> i64 {
        self.0
    }
}

struct ReconstructFinalReply;

#[async_trait]
impl larkline_core::application::recovery::RecoveryFinalReplyReconstructor
    for ReconstructFinalReply
{
    async fn reconstruct(
        &self,
        turn: &larkline_contract::model::RecoverableTurn,
        _events: &[larkline_contract::model::StoredEvent],
        terminal: &larkline_core::application::recovery::PersistedTerminalEvent,
    ) -> Option<larkline_contract::model::OutboxEntry> {
        if !matches!(
            terminal,
            larkline_core::application::recovery::PersistedTerminalEvent::Completed
        ) {
            return None;
        }
        Some(larkline_contract::model::OutboxEntry {
            id: format!("outbox-final-{}", turn.turn.id.as_str()),
            profile_id: ProfileId::new("test"),
            conversation_id: None,
            aggregate_id: format!("{}:final", turn.turn.id.as_str()),
            aggregate_version: 1,
            destination: "chat-reconstruct".to_string(),
            payload: json!({"kind": "text", "text": "reconstructed reply"}),
            status: OutboxStatus::Pending,
            attempts: 0,
            next_attempt_at: None,
            last_error: None,
            created_at: Utc::now(),
            sent_at: None,
        })
    }
}
