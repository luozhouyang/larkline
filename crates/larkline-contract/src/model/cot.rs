//! Chain-of-thought event wire model shared with transport adapters.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One live COT bubble: the ids `create` returned.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CotRef {
    /// Server id used by `update`/`complete`.
    pub cot_id: String,
    /// Message id of the rendered bubble.
    pub message_id: String,
}

impl CotRef {
    /// A bubble reference.
    pub fn new(cot_id: impl Into<String>, message_id: impl Into<String>) -> Self {
        Self {
            cot_id: cot_id.into(),
            message_id: message_id.into(),
        }
    }
}

/// Event types the COT bubble understands (TS string literals).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CotEventType {
    RunStarted,
    StepStarted,
    StepFinished,
    ReasoningStart,
    ReasoningMessageStart,
    ReasoningMessageContent,
    ReasoningMessageEnd,
    ReasoningEnd,
    ToolCallStart,
    ToolCallArgs,
    ToolCallEnd,
    ToolCallResult,
    TextMessageStart,
    TextMessageContent,
    TextMessageEnd,
    RunFinished,
    RunError,
}

impl CotEventType {
    /// The wire string (`event_type`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RunStarted => "RUN_STARTED",
            Self::StepStarted => "STEP_STARTED",
            Self::StepFinished => "STEP_FINISHED",
            Self::ReasoningStart => "REASONING_START",
            Self::ReasoningMessageStart => "REASONING_MESSAGE_START",
            Self::ReasoningMessageContent => "REASONING_MESSAGE_CONTENT",
            Self::ReasoningMessageEnd => "REASONING_MESSAGE_END",
            Self::ReasoningEnd => "REASONING_END",
            Self::ToolCallStart => "TOOL_CALL_START",
            Self::ToolCallArgs => "TOOL_CALL_ARGS",
            Self::ToolCallEnd => "TOOL_CALL_END",
            Self::ToolCallResult => "TOOL_CALL_RESULT",
            Self::TextMessageStart => "TEXT_MESSAGE_START",
            Self::TextMessageContent => "TEXT_MESSAGE_CONTENT",
            Self::TextMessageEnd => "TEXT_MESSAGE_END",
            Self::RunFinished => "RUN_FINISHED",
            Self::RunError => "RUN_ERROR",
        }
    }
}

/// One COT event as the endpoint expects it.
///
/// TypeScript sends `content` as `JSON.stringify(value)`; the JSON text is the
/// wire shape, so it is kept as a string here instead of a `Value`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CotEvent {
    pub event_type: String,
    pub content: String,
    /// Milliseconds since the Unix epoch (TS `Date.now()`).
    pub timestamp: i64,
}

impl CotEvent {
    /// Build an event with an explicit JSON content string.
    pub fn new(event_type: CotEventType, content: impl Into<String>, timestamp: i64) -> Self {
        Self {
            event_type: event_type.as_str().to_string(),
            content: content.into(),
            timestamp,
        }
    }

    /// Build an event whose content is `content` serialized as JSON.
    ///
    /// Serialization cannot fail for the JSON values the publisher builds; a
    /// failure falls back to `null` so a COT event never panics a run.
    pub fn json(event_type: CotEventType, content: impl Serialize, timestamp: i64) -> Self {
        Self::new(
            event_type,
            serde_json::to_string(&content).unwrap_or_else(|_| "null".to_string()),
            timestamp,
        )
    }

    /// Like [`CotEvent::json`] with `Date.now()` as the timestamp.
    pub fn now(event_type: CotEventType, content: impl Serialize) -> Self {
        Self::json(event_type, content, now_ms())
    }

    /// The parsed `content` object (for tests and the fake transport).
    pub fn content_value(&self) -> Value {
        serde_json::from_str(&self.content).unwrap_or(Value::Null)
    }
}

/// How a COT bubble is completed.
///
/// The endpoint takes a free-form `reason` query parameter; the TypeScript
/// bridge only produces these two values (`finish('done' | 'error')`), so
/// cancellation and interruption are reported as [`CotCompleteReason::Error`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CotCompleteReason {
    /// The run finished normally.
    Done,
    /// The run failed, was stopped, or timed out.
    Error,
}

impl CotCompleteReason {
    /// The `reason` query value.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Error => "error",
        }
    }
}

/// `true` -> [`CotCompleteReason::Done`], `false` -> [`CotCompleteReason::Error`].
impl From<bool> for CotCompleteReason {
    /// `true` -> done, `false` -> error.
    fn from(done: bool) -> Self {
        if done { Self::Done } else { Self::Error }
    }
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}
