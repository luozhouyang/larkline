//! Unified, provider-independent agent event model.
//!
//! Adapters translate ACP notifications and native CLI/JSONL messages into
//! these events. Provider-private data is retained in
//! [`AgentEventEnvelope::native`] instead of leaking into top-level fields.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::domain::error::AgentError;
use crate::domain::ids::{AgentSessionRecordId, EventId, ProviderId, SessionId, TurnId};
use crate::domain::interaction::{PermissionRequest, QuestionRequest};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageRole {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ImageSource {
    Base64 {
        media_type: String,
        data: String,
    },
    Url {
        url: String,
    },
    File {
        path: String,
        media_type: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    Text {
        text: String,
    },
    Image {
        source: ImageSource,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        alt: Option<String>,
    },
    Resource {
        uri: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mime_type: Option<String>,
    },
    File {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mime_type: Option<String>,
    },
    Json {
        value: Value,
    },
}

impl ContentBlock {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text { text: text.into() }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolInfo {
    pub tool_call_id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default)]
    pub input: Value,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub locations: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolResult {
    pub content: Vec<ContentBlock>,
    #[serde(default)]
    pub is_error: bool,
}

impl ToolResult {
    pub fn text(output: impl Into<String>, is_error: bool) -> Self {
        Self {
            content: vec![ContentBlock::text(output)],
            is_error,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanStep {
    pub title: String,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentPlan {
    pub steps: Vec<PlanStep>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffFile {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_text: Option<String>,
    pub new_text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentDiff {
    pub files: Vec<DiffFile>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigOptionChoice {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigOption {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<ConfigOptionChoice>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageInfo {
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentInfo {
    pub id: String,
    pub name: String,
    pub status: String,
}

/// Provider-specific event payload kept for diagnostics and extensions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NativeEventPayload {
    pub protocol: String,
    pub event_type: String,
    pub payload: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    SessionStarted,
    SessionResumed,
    SessionEnded,

    TurnStarted,
    TurnCompleted,
    TurnFailed {
        error: AgentError,
    },
    TurnCancelled,

    MessageStarted {
        message_id: Option<String>,
        role: MessageRole,
    },
    TextDelta {
        message_id: Option<String>,
        text: String,
    },
    ThinkingDelta {
        message_id: Option<String>,
        text: String,
    },
    MessageCompleted {
        message_id: Option<String>,
    },

    ToolStarted {
        tool: ToolInfo,
    },
    ToolOutput {
        tool_call_id: String,
        output: ContentBlock,
    },
    ToolCompleted {
        tool_call_id: String,
        result: ToolResult,
    },

    PermissionRequested {
        request: PermissionRequest,
    },
    QuestionRequested {
        request: QuestionRequest,
    },

    PlanUpdated {
        plan: AgentPlan,
    },
    DiffUpdated {
        diff: AgentDiff,
    },
    ConfigOptionsUpdated {
        options: Vec<ConfigOption>,
    },
    UsageUpdated {
        usage: UsageInfo,
    },
    /// Non-terminal user-visible warning/notice (retry, resume fallback).
    Notice {
        message: String,
    },

    SubagentUpdated {
        subagent: SubagentInfo,
    },

    Native,
}

/// Persisted event envelope. `sequence` is monotonic per Agent Session and is
/// assigned by Larkline, not by the provider.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentEventEnvelope {
    pub event_id: EventId,
    pub session_id: SessionId,
    pub agent_session_id: AgentSessionRecordId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<TurnId>,
    pub provider_id: ProviderId,
    pub sequence: u64,
    pub occurred_at: DateTime<Utc>,
    pub event: AgentEvent,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native: Option<NativeEventPayload>,
}
