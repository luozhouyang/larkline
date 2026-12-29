//! Provider- and platform-neutral conversation view model.
//!
//! The view model is folded from the unified [`AgentEvent`] stream and is the
//! only state the rendering layer consumes. It deliberately contains no
//! Feishu card types, ACP protocol types, or provider-native payloads: those
//! stay in the adapters. Every accepted event advances a monotonically
//! increasing `version` so downstream card scheduling can reject stale
//! snapshots.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use larkline_kernel::domain::agent_event::{
    AgentDiff, AgentEvent, AgentEventEnvelope, AgentPlan, ConfigOption, ContentBlock, MessageRole,
    SubagentInfo, UsageInfo,
};
use larkline_kernel::domain::error::AgentError;
use larkline_kernel::domain::ids::{
    AgentSessionRecordId, InteractionId, ProviderId, SessionId, TurnId,
};
use larkline_kernel::domain::interaction::{
    InteractionPayload, InteractionStatus, PermissionRequest, QuestionRequest,
};

/// High-level state of one conversation (one Larkline session).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConversationStatus {
    /// No turn is active.
    Idle,
    /// A turn is actively running.
    Running,
    /// The agent is blocked on a permission or question interaction.
    WaitingForInteraction,
    /// The last turn completed normally.
    Completed,
    /// The last turn failed.
    Failed,
    /// The last turn was cancelled.
    Cancelled,
}

impl ConversationStatus {
    /// Whether no further content is expected for the current turn.
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }

    /// Whether a turn is currently in progress.
    pub fn is_active(self) -> bool {
        matches!(self, Self::Running | Self::WaitingForInteraction)
    }
}

/// Lifecycle of one rendered message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageStatus {
    Streaming,
    Completed,
    Failed,
}

/// One ordered part inside a message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MessagePart {
    Text { text: String },
    Thinking { text: String },
    Content { block: ContentBlock },
}

/// One conversation message folded from message lifecycle events.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MessageView {
    pub id: String,
    pub role: MessageRole,
    pub parts: Vec<MessagePart>,
    pub status: MessageStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<DateTime<Utc>>,
}

impl MessageView {
    /// Concatenated text content of this message.
    pub fn text(&self) -> String {
        let mut out = String::new();
        for part in &self.parts {
            if let MessagePart::Text { text } = part {
                out.push_str(text);
            }
        }
        out
    }

    /// Concatenated reasoning/thinking content of this message.
    pub fn thinking(&self) -> String {
        let mut out = String::new();
        for part in &self.parts {
            if let MessagePart::Thinking { text } = part {
                out.push_str(text);
            }
        }
        out
    }

    fn push_text(&mut self, delta: &str) {
        match self.parts.last_mut() {
            Some(MessagePart::Text { text }) => text.push_str(delta),
            _ => self.parts.push(MessagePart::Text {
                text: delta.to_string(),
            }),
        }
    }

    fn push_thinking(&mut self, delta: &str) {
        match self.parts.last_mut() {
            Some(MessagePart::Thinking { text }) => text.push_str(delta),
            _ => self.parts.push(MessagePart::Thinking {
                text: delta.to_string(),
            }),
        }
    }
}

/// Lifecycle of a tool call in the view model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolViewStatus {
    Running,
    Completed,
    Error,
}

/// One folded tool call, independent of the provider that emitted it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolView {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default)]
    pub input: Value,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub locations: Vec<String>,
    pub status: ToolViewStatus,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub output: Vec<ContentBlock>,
    #[serde(default)]
    pub is_error: bool,
    pub started_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<DateTime<Utc>>,
}

impl ToolView {
    /// Human-facing name: title when supplied, otherwise the protocol name.
    pub fn display_name(&self) -> &str {
        self.title.as_deref().unwrap_or(&self.name)
    }
}

/// One permission/question interaction attached to the conversation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InteractionView {
    pub id: InteractionId,
    pub provider_id: ProviderId,
    pub turn_id: TurnId,
    pub status: InteractionStatus,
    pub payload: InteractionPayload,
    pub requested_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_at: Option<DateTime<Utc>>,
}

impl InteractionView {
    /// Whether the interaction still waits for a user decision.
    pub fn is_pending(&self) -> bool {
        !self.status.is_terminal()
    }
}

/// Aggregated token usage for a conversation.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageView {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
}

impl UsageView {
    /// Applies the latest usage snapshot. `None` fields keep the previous
    /// value because providers often report partial counters.
    pub fn apply(&mut self, usage: &UsageInfo) {
        if let Some(value) = usage.input_tokens {
            self.input_tokens = Some(value);
        }
        if let Some(value) = usage.output_tokens {
            self.output_tokens = Some(value);
        }
        if let Some(value) = usage.cached_input_tokens {
            self.cached_input_tokens = Some(value);
        }
        if let Some(value) = usage.reasoning_output_tokens {
            self.reasoning_output_tokens = Some(value);
        }
        if let Some(value) = usage.cost_usd {
            self.cost_usd = Some(value);
        }
    }

    /// Whether any usage field was reported.
    pub fn has_data(&self) -> bool {
        self.input_tokens.is_some()
            || self.output_tokens.is_some()
            || self.cached_input_tokens.is_some()
            || self.reasoning_output_tokens.is_some()
            || self.cost_usd.is_some()
    }

    /// Total input + output tokens reported so far (missing values are zero).
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens
            .unwrap_or(0)
            .saturating_add(self.output_tokens.unwrap_or(0))
    }
}

/// Result of folding one envelope into a [`ConversationView`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FoldOutcome {
    /// The event changed the view; `version` advanced.
    Applied,
    /// A native/unknown event was accepted for ordering but hidden from the
    /// rendered view; `version` did not advance.
    Hidden,
    /// The sequence was equal to the last applied sequence.
    Duplicate,
    /// The sequence was older than the last applied sequence.
    Stale,
}

/// Errors returned while folding events into a view.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ViewModelError {
    #[error(
        "event ownership mismatch: event ({session_id}/{agent_session_id}) does not match view ({view_session_id}/{view_agent_session_id})"
    )]
    OwnershipMismatch {
        session_id: SessionId,
        agent_session_id: AgentSessionRecordId,
        view_session_id: SessionId,
        view_agent_session_id: AgentSessionRecordId,
    },
}

/// Canonical, renderable state of one conversation.
///
/// The view is a pure fold over the unified event stream. It never stores the
/// provider-native payload carried alongside an event envelope.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConversationView {
    pub session_id: SessionId,
    pub agent_session_id: AgentSessionRecordId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<ProviderId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<TurnId>,
    /// Monotonic view version bumped every time visible content changes.
    pub version: u64,
    /// Last event sequence accepted for this agent session.
    pub last_sequence: u64,
    pub status: ConversationStatus,
    #[serde(default)]
    pub messages: Vec<MessageView>,
    #[serde(default)]
    pub tools: Vec<ToolView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<AgentPlan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff: Option<AgentDiff>,
    pub usage: UsageView,
    #[serde(default)]
    pub interactions: Vec<InteractionView>,
    #[serde(default)]
    pub notices: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<AgentError>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub config_options: Vec<ConfigOption>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subagents: Vec<SubagentInfo>,
    /// Explicit model selected for this run, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Explicit effort selected for this run, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<DateTime<Utc>>,
}

impl ConversationView {
    /// Creates an empty idle view for one agent session.
    pub fn new(session_id: SessionId, agent_session_id: AgentSessionRecordId) -> Self {
        Self {
            session_id,
            agent_session_id,
            provider_id: None,
            turn_id: None,
            version: 0,
            last_sequence: 0,
            status: ConversationStatus::Idle,
            messages: Vec::new(),
            tools: Vec::new(),
            plan: None,
            diff: None,
            usage: UsageView::default(),
            interactions: Vec::new(),
            notices: Vec::new(),
            error: None,
            config_options: Vec::new(),
            subagents: Vec::new(),
            model: None,
            effort: None,
            created_at: None,
            updated_at: None,
        }
    }

    /// Whether the conversation has no renderable content yet.
    /// Latest non-empty assistant answer text.
    pub fn best_answer(&self) -> String {
        self.messages
            .iter()
            .rev()
            .filter(|message| message.role == MessageRole::Assistant)
            .map(MessageView::text)
            .find(|text| !text.trim().is_empty())
            .unwrap_or_default()
    }

    /// Latest reasoning/thinking text across messages.
    pub fn reasoning_text(&self) -> String {
        self.messages
            .iter()
            .map(MessageView::thinking)
            .filter(|text| !text.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    pub fn is_empty(&self) -> bool {
        self.messages.iter().all(|message| message.parts.is_empty())
            && self.tools.is_empty()
            && self.plan.is_none()
            && self.diff.is_none()
            && self.interactions.is_empty()
            && self.notices.is_empty()
            && self.error.is_none()
    }

    /// Whether the current turn reached a terminal state.
    pub fn is_terminal(&self) -> bool {
        self.status.is_terminal()
    }

    /// Whether the conversation is currently producing content.
    pub fn is_streaming(&self) -> bool {
        self.status.is_active()
    }

    /// Pending interactions that still need a user decision.
    pub fn pending_interactions(&self) -> impl Iterator<Item = &InteractionView> {
        self.interactions
            .iter()
            .filter(|interaction| interaction.is_pending())
    }

    /// Whether any interaction is waiting on the user.
    pub fn has_pending_interactions(&self) -> bool {
        self.interactions.iter().any(InteractionView::is_pending)
    }

    /// Resolves a pending interaction out of band (the interaction broker
    /// calls this after the user answers or the request expires).
    pub fn resolve_interaction(
        &mut self,
        id: &InteractionId,
        status: InteractionStatus,
        resolved_at: DateTime<Utc>,
    ) -> bool {
        let Some(interaction) = self
            .interactions
            .iter_mut()
            .find(|interaction| &interaction.id == id)
        else {
            return false;
        };
        if interaction.status == status {
            return false;
        }
        interaction.status = status;
        if status.is_terminal() {
            interaction.resolved_at = Some(resolved_at);
        }
        if self.status == ConversationStatus::WaitingForInteraction
            && !self.interactions.iter().any(InteractionView::is_pending)
        {
            self.status = ConversationStatus::Running;
        }
        self.version = self.version.saturating_add(1);
        true
    }

    /// Folds one persisted event envelope into this view.
    ///
    /// Ownership is validated first. Duplicate and stale sequences are
    /// rejected without changing state; native events advance the sequence
    /// cursor but stay hidden from the rendered view.
    pub fn apply(&mut self, envelope: &AgentEventEnvelope) -> Result<FoldOutcome, ViewModelError> {
        if envelope.session_id != self.session_id
            || envelope.agent_session_id != self.agent_session_id
        {
            return Err(ViewModelError::OwnershipMismatch {
                session_id: envelope.session_id.clone(),
                agent_session_id: envelope.agent_session_id.clone(),
                view_session_id: self.session_id.clone(),
                view_agent_session_id: self.agent_session_id.clone(),
            });
        }

        if envelope.sequence <= self.last_sequence {
            return Ok(if envelope.sequence == self.last_sequence {
                FoldOutcome::Duplicate
            } else {
                FoldOutcome::Stale
            });
        }

        let occurred_at = envelope.occurred_at;
        self.last_sequence = envelope.sequence;
        self.updated_at = Some(occurred_at);
        if self.created_at.is_none() {
            self.created_at = Some(occurred_at);
        }
        if self.provider_id.is_none() {
            self.provider_id = Some(envelope.provider_id.clone());
        }

        if matches!(envelope.event, AgentEvent::Native) {
            // Unknown/native events are retained for ordering/diagnostics by
            // the event store, but never surface in the view.
            return Ok(FoldOutcome::Hidden);
        }

        self.apply_event(&envelope.event, envelope.turn_id.as_ref(), occurred_at);
        self.version = self.version.saturating_add(1);
        Ok(FoldOutcome::Applied)
    }

    fn apply_event(&mut self, event: &AgentEvent, turn_id: Option<&TurnId>, now: DateTime<Utc>) {
        match event {
            AgentEvent::SessionStarted | AgentEvent::SessionResumed => {
                if !self.status.is_terminal() {
                    self.status = ConversationStatus::Idle;
                }
            }
            AgentEvent::SessionEnded => {
                if self.status.is_active() {
                    self.status = ConversationStatus::Idle;
                }
            }
            AgentEvent::TurnStarted => {
                if let Some(turn_id) = turn_id {
                    self.turn_id = Some(turn_id.clone());
                }
                self.status = ConversationStatus::Running;
                self.error = None;
            }
            AgentEvent::TurnCompleted => {
                self.cancel_pending_interactions(now);
                self.status = ConversationStatus::Completed;
            }
            AgentEvent::TurnFailed { error } => {
                self.cancel_pending_interactions(now);
                self.error = Some(error.clone());
                self.status = ConversationStatus::Failed;
            }
            AgentEvent::TurnCancelled => {
                self.cancel_pending_interactions(now);
                self.status = ConversationStatus::Cancelled;
            }
            AgentEvent::MessageStarted { message_id, role } => {
                self.start_message(message_id.as_deref(), *role, now);
            }
            AgentEvent::TextDelta { message_id, text } => {
                let index = self.message_index_for_delta(message_id.as_deref(), now);
                self.messages[index].push_text(text);
            }
            AgentEvent::ThinkingDelta { message_id, text } => {
                let index = self.message_index_for_delta(message_id.as_deref(), now);
                self.messages[index].push_thinking(text);
            }
            AgentEvent::MessageCompleted { message_id } => {
                self.complete_message(message_id.as_deref(), now);
            }
            AgentEvent::ToolStarted { tool } => {
                self.upsert_started_tool(tool, now);
            }
            AgentEvent::ToolOutput {
                tool_call_id,
                output,
            } => {
                let index = self.tool_index_or_create(tool_call_id, now);
                self.tools[index].output.push(output.clone());
            }
            AgentEvent::ToolCompleted {
                tool_call_id,
                result,
            } => {
                let index = self.tool_index_or_create(tool_call_id, now);
                let tool = &mut self.tools[index];
                tool.output = result.content.clone();
                tool.is_error = result.is_error;
                tool.status = if result.is_error {
                    ToolViewStatus::Error
                } else {
                    ToolViewStatus::Completed
                };
                tool.completed_at = Some(now);
            }
            AgentEvent::PermissionRequested { request } => {
                self.record_permission(request, now);
            }
            AgentEvent::QuestionRequested { request } => {
                self.record_question(request, now);
            }
            AgentEvent::PlanUpdated { plan } => {
                self.plan = Some(plan.clone());
            }
            AgentEvent::DiffUpdated { diff } => {
                self.diff = Some(diff.clone());
            }
            AgentEvent::ConfigOptionsUpdated { options } => {
                self.config_options = options.clone();
            }
            AgentEvent::UsageUpdated { usage } => {
                self.usage.apply(usage);
            }
            AgentEvent::Notice { message } => {
                let message = message.trim();
                if !message.is_empty() {
                    self.notices.push(message.to_string());
                }
            }
            AgentEvent::SubagentUpdated { subagent } => {
                match self
                    .subagents
                    .iter_mut()
                    .find(|existing| existing.id == subagent.id)
                {
                    Some(existing) => *existing = subagent.clone(),
                    None => self.subagents.push(subagent.clone()),
                }
            }
            AgentEvent::Native => {}
        }
    }

    fn next_message_id(&self) -> String {
        let mut index = self.messages.len() + 1;
        loop {
            let candidate = format!("message-{index}");
            if !self.messages.iter().any(|message| message.id == candidate) {
                return candidate;
            }
            index += 1;
        }
    }

    fn start_message(
        &mut self,
        message_id: Option<&str>,
        role: MessageRole,
        now: DateTime<Utc>,
    ) -> usize {
        if let Some(id) = message_id {
            if let Some(index) = self.messages.iter().position(|message| message.id == id) {
                let message = &mut self.messages[index];
                message.role = role;
                message.status = MessageStatus::Streaming;
                message.completed_at = None;
                return index;
            }
            let index = self.messages.len();
            self.messages.push(MessageView {
                id: id.to_string(),
                role,
                parts: Vec::new(),
                status: MessageStatus::Streaming,
                created_at: Some(now),
                completed_at: None,
            });
            return index;
        }

        let id = self.next_message_id();
        let index = self.messages.len();
        self.messages.push(MessageView {
            id,
            role,
            parts: Vec::new(),
            status: MessageStatus::Streaming,
            created_at: Some(now),
            completed_at: None,
        });
        index
    }

    fn message_index_for_delta(&mut self, message_id: Option<&str>, now: DateTime<Utc>) -> usize {
        if let Some(id) = message_id {
            if let Some(index) = self.messages.iter().position(|message| message.id == id) {
                return index;
            }
            return self.start_message(Some(id), MessageRole::Assistant, now);
        }
        if let Some(index) = self
            .messages
            .iter()
            .rposition(|message| message.status == MessageStatus::Streaming)
        {
            return index;
        }
        self.start_message(None, MessageRole::Assistant, now)
    }

    fn complete_message(&mut self, message_id: Option<&str>, now: DateTime<Utc>) {
        let target = match message_id {
            Some(id) => self.messages.iter_mut().find(|message| message.id == id),
            None => self
                .messages
                .iter_mut()
                .rev()
                .find(|message| message.status == MessageStatus::Streaming),
        };
        if let Some(message) = target {
            message.status = MessageStatus::Completed;
            message.completed_at = Some(now);
        }
    }

    fn upsert_started_tool(
        &mut self,
        tool: &larkline_kernel::domain::agent_event::ToolInfo,
        now: DateTime<Utc>,
    ) {
        let view = ToolView {
            id: tool.tool_call_id.clone(),
            name: tool.name.clone(),
            title: tool.title.clone(),
            kind: tool.kind.clone(),
            input: tool.input.clone(),
            locations: tool.locations.clone(),
            status: ToolViewStatus::Running,
            output: Vec::new(),
            is_error: false,
            started_at: now,
            completed_at: None,
        };
        if let Some(index) = self
            .tools
            .iter()
            .position(|existing| existing.id == tool.tool_call_id)
        {
            let started_at = self.tools[index].started_at;
            self.tools[index] = ToolView { started_at, ..view };
        } else {
            self.tools.push(view);
        }
    }

    fn tool_index_or_create(&mut self, tool_call_id: &str, now: DateTime<Utc>) -> usize {
        if let Some(index) = self.tools.iter().position(|tool| tool.id == tool_call_id) {
            return index;
        }
        let index = self.tools.len();
        self.tools.push(ToolView {
            id: tool_call_id.to_string(),
            name: tool_call_id.to_string(),
            title: None,
            kind: None,
            input: Value::Null,
            locations: Vec::new(),
            status: ToolViewStatus::Running,
            output: Vec::new(),
            is_error: false,
            started_at: now,
            completed_at: None,
        });
        index
    }

    fn record_permission(&mut self, request: &PermissionRequest, now: DateTime<Utc>) {
        let inserted = if self
            .interactions
            .iter()
            .any(|interaction| interaction.id == request.id)
        {
            false
        } else {
            self.interactions.push(InteractionView {
                id: request.id.clone(),
                provider_id: request.provider_id.clone(),
                turn_id: request.turn_id.clone(),
                status: InteractionStatus::Pending,
                payload: InteractionPayload::Permission(request.clone()),
                requested_at: now,
                resolved_at: None,
            });
            true
        };
        // Only a newly inserted pending interaction blocks the turn; a
        // duplicate or already-resolved request must not leave the view
        // stuck in WaitingForInteraction.
        if inserted && !self.status.is_terminal() {
            self.status = ConversationStatus::WaitingForInteraction;
        }
    }

    fn record_question(&mut self, request: &QuestionRequest, now: DateTime<Utc>) {
        let inserted = if self
            .interactions
            .iter()
            .any(|interaction| interaction.id == request.id)
        {
            false
        } else {
            self.interactions.push(InteractionView {
                id: request.id.clone(),
                provider_id: request.provider_id.clone(),
                turn_id: request.turn_id.clone(),
                status: InteractionStatus::Pending,
                payload: InteractionPayload::Question(request.clone()),
                requested_at: now,
                resolved_at: None,
            });
            true
        };
        if inserted && !self.status.is_terminal() {
            self.status = ConversationStatus::WaitingForInteraction;
        }
    }

    /// Mark a unified interaction resolved in the local view and resume the
    /// turn when no pending interaction remains.
    pub fn push_notice(&mut self, message: impl Into<String>) {
        let message = message.into();
        let message = message.trim();
        if !message.is_empty() {
            self.notices.push(message.to_string());
        }
    }

    fn cancel_pending_interactions(&mut self, now: DateTime<Utc>) {
        for interaction in &mut self.interactions {
            if interaction.is_pending() {
                interaction.status = InteractionStatus::Cancelled;
                interaction.resolved_at = Some(now);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use larkline_kernel::domain::agent_event::{PlanStep, ToolInfo};
    use larkline_kernel::domain::ids::EventId;
    use larkline_kernel::domain::interaction::PermissionKind;
    use serde_json::json;

    fn envelope(
        sequence: u64,
        event: AgentEvent,
        turn_id: Option<TurnId>,
        occurred_at: DateTime<Utc>,
    ) -> AgentEventEnvelope {
        AgentEventEnvelope {
            event_id: EventId::new(format!("evt-{sequence}")),
            session_id: SessionId::new("sess-1"),
            agent_session_id: AgentSessionRecordId::new("agent-sess-1"),
            turn_id,
            provider_id: ProviderId::new("pi"),
            sequence,
            occurred_at,
            event,
            native: None,
        }
    }

    fn view() -> ConversationView {
        ConversationView::new(
            SessionId::new("sess-1"),
            AgentSessionRecordId::new("agent-sess-1"),
        )
    }

    fn now() -> DateTime<Utc> {
        DateTime::from_timestamp(1_700_000_000, 0).unwrap()
    }

    #[test]
    fn streams_text_and_thinking_deltas_into_messages() {
        let now = now();
        let mut view = view();
        assert_eq!(
            view.apply(&envelope(
                1,
                AgentEvent::MessageStarted {
                    message_id: Some("m1".into()),
                    role: MessageRole::Assistant,
                },
                Some(TurnId::new("turn-1")),
                now,
            ))
            .unwrap(),
            FoldOutcome::Applied
        );
        view.apply(&envelope(
            2,
            AgentEvent::TextDelta {
                message_id: Some("m1".into()),
                text: "hel".into(),
            },
            Some(TurnId::new("turn-1")),
            now,
        ))
        .unwrap();
        view.apply(&envelope(
            3,
            AgentEvent::TextDelta {
                message_id: Some("m1".into()),
                text: "lo".into(),
            },
            None,
            now,
        ))
        .unwrap();
        view.apply(&envelope(
            4,
            AgentEvent::ThinkingDelta {
                message_id: Some("m1".into()),
                text: "think".into(),
            },
            None,
            now,
        ))
        .unwrap();
        assert_eq!(view.messages.len(), 1);
        assert_eq!(view.messages[0].text(), "hello");
        assert_eq!(view.messages[0].thinking(), "think");
        assert_eq!(view.messages[0].status, MessageStatus::Streaming);

        view.apply(&envelope(
            5,
            AgentEvent::MessageCompleted {
                message_id: Some("m1".into()),
            },
            None,
            now,
        ))
        .unwrap();
        assert_eq!(view.messages[0].status, MessageStatus::Completed);
        assert_eq!(view.version, 5);
        assert_eq!(view.last_sequence, 5);
    }

    #[test]
    fn folds_tools_plan_diff_usage_and_interactions() {
        let now = now();
        let mut view = view();
        let turn = TurnId::new("turn-1");
        view.apply(&envelope(
            1,
            AgentEvent::TurnStarted,
            Some(turn.clone()),
            now,
        ))
        .unwrap();
        assert_eq!(view.status, ConversationStatus::Running);

        view.apply(&envelope(
            2,
            AgentEvent::ToolStarted {
                tool: ToolInfo {
                    tool_call_id: "tool-1".into(),
                    name: "bash".into(),
                    title: Some("Run tests".into()),
                    kind: Some("command".into()),
                    input: json!({"command": "cargo test"}),
                    locations: vec![],
                },
            },
            Some(turn.clone()),
            now,
        ))
        .unwrap();
        view.apply(&envelope(
            3,
            AgentEvent::ToolCompleted {
                tool_call_id: "tool-1".into(),
                result: larkline_kernel::domain::agent_event::ToolResult::text("ok", false),
            },
            Some(turn.clone()),
            now,
        ))
        .unwrap();
        assert_eq!(view.tools[0].status, ToolViewStatus::Completed);

        view.apply(&envelope(
            4,
            AgentEvent::PlanUpdated {
                plan: AgentPlan {
                    steps: vec![PlanStep {
                        title: "Step 1".into(),
                        status: "completed".into(),
                    }],
                },
            },
            Some(turn.clone()),
            now,
        ))
        .unwrap();
        assert!(view.plan.is_some());

        view.apply(&envelope(
            5,
            AgentEvent::DiffUpdated {
                diff: AgentDiff {
                    files: vec![larkline_kernel::domain::agent_event::DiffFile {
                        path: "src/lib.rs".into(),
                        old_text: Some("old".into()),
                        new_text: "new".into(),
                    }],
                },
            },
            Some(turn.clone()),
            now,
        ))
        .unwrap();
        assert_eq!(view.diff.as_ref().unwrap().files.len(), 1);

        view.apply(&envelope(
            6,
            AgentEvent::UsageUpdated {
                usage: UsageInfo {
                    input_tokens: Some(10),
                    output_tokens: Some(20),
                    cached_input_tokens: Some(3),
                    reasoning_output_tokens: None,
                    cost_usd: Some(0.01),
                },
            },
            Some(turn.clone()),
            now,
        ))
        .unwrap();
        assert_eq!(view.usage.total_tokens(), 30);

        let permission = PermissionRequest {
            id: InteractionId::new("perm-1"),
            session_id: SessionId::new("sess-1"),
            agent_session_id: AgentSessionRecordId::new("agent-sess-1"),
            turn_id: turn.clone(),
            provider_id: ProviderId::new("pi"),
            kind: PermissionKind::Tool,
            title: "Run command".into(),
            description: None,
            resource: None,
            command: Some("cargo test".into()),
            options: vec![],
            expires_at: None,
        };
        view.apply(&envelope(
            7,
            AgentEvent::PermissionRequested {
                request: permission,
            },
            Some(turn.clone()),
            now,
        ))
        .unwrap();
        assert_eq!(view.status, ConversationStatus::WaitingForInteraction);
        assert_eq!(view.pending_interactions().count(), 1);

        let resolved = view.resolve_interaction(
            &InteractionId::new("perm-1"),
            InteractionStatus::Responded,
            now,
        );
        assert!(resolved);
        assert_eq!(view.status, ConversationStatus::Running);
        assert!(!view.has_pending_interactions());
    }

    #[test]
    fn rejects_out_of_order_and_duplicate_sequences_without_mutating() {
        let now = now();
        let mut view = view();
        let turn = TurnId::new("turn-1");
        view.apply(&envelope(
            2,
            AgentEvent::TurnStarted,
            Some(turn.clone()),
            now,
        ))
        .unwrap();
        let version = view.version;
        let duplicate = view
            .apply(&envelope(
                2,
                AgentEvent::TurnCancelled,
                Some(turn.clone()),
                now,
            ))
            .unwrap();
        assert_eq!(duplicate, FoldOutcome::Duplicate);
        let stale = view
            .apply(&envelope(1, AgentEvent::TurnCancelled, Some(turn), now))
            .unwrap();
        assert_eq!(stale, FoldOutcome::Stale);
        assert_eq!(view.version, version);
        assert_eq!(view.status, ConversationStatus::Running);
    }

    #[test]
    fn hides_native_events_but_tracks_sequence() {
        let now = now();
        let mut view = view();
        let version = view.version;
        let outcome = view
            .apply(&envelope(1, AgentEvent::Native, None, now))
            .unwrap();
        assert_eq!(outcome, FoldOutcome::Hidden);
        assert_eq!(view.version, version);
        assert_eq!(view.last_sequence, 1);
        assert!(view.is_empty());
    }

    #[test]
    fn transitions_turn_status_and_cancels_pending_interactions() {
        let now = now();
        let turn = TurnId::new("turn-1");
        let mut view = view();
        view.apply(&envelope(
            1,
            AgentEvent::TurnStarted,
            Some(turn.clone()),
            now,
        ))
        .unwrap();
        assert_eq!(view.status, ConversationStatus::Running);
        view.apply(&envelope(
            2,
            AgentEvent::TurnFailed {
                error: AgentError::new("boom"),
            },
            Some(turn.clone()),
            now,
        ))
        .unwrap();
        assert_eq!(view.status, ConversationStatus::Failed);
        assert_eq!(view.error.as_ref().unwrap().message, "boom");

        let question = QuestionRequest {
            id: InteractionId::new("q-1"),
            session_id: SessionId::new("sess-1"),
            agent_session_id: AgentSessionRecordId::new("agent-sess-1"),
            turn_id: turn.clone(),
            provider_id: ProviderId::new("pi"),
            title: "Pick one".into(),
            questions: vec![],
            expires_at: None,
        };
        view.apply(&envelope(
            3,
            AgentEvent::QuestionRequested { request: question },
            Some(turn.clone()),
            now,
        ))
        .unwrap();
        // A terminal turn cannot re-open to waiting after a late event.
        assert_eq!(view.status, ConversationStatus::Failed);
        view.apply(&envelope(
            4,
            AgentEvent::TurnCancelled,
            Some(turn.clone()),
            now,
        ))
        .unwrap();
        assert_eq!(view.status, ConversationStatus::Cancelled);
        assert!(
            view.interactions
                .iter()
                .all(|interaction| interaction.status.is_terminal())
        );
    }

    #[test]
    fn duplicate_resolved_interactions_do_not_reenter_waiting() {
        let now = now();
        let turn = TurnId::new("turn-1");
        let mut view = view();
        view.apply(&envelope(
            1,
            AgentEvent::TurnStarted,
            Some(turn.clone()),
            now,
        ))
        .unwrap();

        let permission = PermissionRequest {
            id: InteractionId::new("perm-dup"),
            session_id: SessionId::new("sess-1"),
            agent_session_id: AgentSessionRecordId::new("agent-sess-1"),
            turn_id: turn.clone(),
            provider_id: ProviderId::new("pi"),
            kind: PermissionKind::Tool,
            title: "Run".into(),
            description: None,
            resource: None,
            command: None,
            options: vec![],
            expires_at: None,
        };
        view.apply(&envelope(
            2,
            AgentEvent::PermissionRequested {
                request: permission.clone(),
            },
            Some(turn.clone()),
            now,
        ))
        .unwrap();
        assert_eq!(view.status, ConversationStatus::WaitingForInteraction);
        assert!(view.resolve_interaction(&permission.id, InteractionStatus::Responded, now));
        assert_eq!(view.status, ConversationStatus::Running);

        // A duplicate event for the already-resolved interaction must not
        // leave the view stuck waiting again.
        view.apply(&envelope(
            3,
            AgentEvent::PermissionRequested {
                request: permission,
            },
            Some(turn.clone()),
            now,
        ))
        .unwrap();
        assert_eq!(view.status, ConversationStatus::Running);
        assert!(!view.has_pending_interactions());
        assert_eq!(view.interactions.len(), 1);

        let question = QuestionRequest {
            id: InteractionId::new("q-dup"),
            session_id: SessionId::new("sess-1"),
            agent_session_id: AgentSessionRecordId::new("agent-sess-1"),
            turn_id: turn.clone(),
            provider_id: ProviderId::new("pi"),
            title: "Pick".into(),
            questions: vec![],
            expires_at: None,
        };
        view.apply(&envelope(
            4,
            AgentEvent::QuestionRequested {
                request: question.clone(),
            },
            Some(turn.clone()),
            now,
        ))
        .unwrap();
        assert_eq!(view.status, ConversationStatus::WaitingForInteraction);
        assert!(view.resolve_interaction(&question.id, InteractionStatus::Cancelled, now));
        assert_eq!(view.status, ConversationStatus::Running);
        view.apply(&envelope(
            5,
            AgentEvent::QuestionRequested { request: question },
            Some(turn),
            now,
        ))
        .unwrap();
        assert_eq!(view.status, ConversationStatus::Running);
        assert!(!view.has_pending_interactions());
    }

    #[test]
    fn rejects_envelopes_for_another_session() {
        let mut view = view();
        let mut env = envelope(1, AgentEvent::TurnStarted, None, now());
        env.session_id = SessionId::new("other");
        let error = view.apply(&env).unwrap_err();
        assert!(matches!(error, ViewModelError::OwnershipMismatch { .. }));
    }

    #[test]
    fn view_round_trips_serde() {
        let now = now();
        let mut view = view();
        view.apply(&envelope(
            1,
            AgentEvent::TextDelta {
                message_id: Some("m1".into()),
                text: "hi".into(),
            },
            Some(TurnId::new("turn-1")),
            now,
        ))
        .unwrap();
        let json = serde_json::to_string(&view).unwrap();
        let back: ConversationView = serde_json::from_str(&json).unwrap();
        assert_eq!(back.version, view.version);
        assert_eq!(back.messages[0].text(), "hi");
    }
}
