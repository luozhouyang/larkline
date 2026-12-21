//! Platform event and card action boundary types.

use super::ids::{ChatId, MessageId, OpenId};
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlatformRawEvent {
    pub event_type: String,
    pub payload: Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardActionEvent {
    pub action: String,
    pub value: Value,
    pub form_value: Option<Value>,
    pub operator: OpenId,
    pub message_id: Option<MessageId>,
    pub chat_id: Option<ChatId>,
    pub callback_verified: bool,
    pub raw: Value,
}

impl CardActionEvent {
    pub fn action(&self) -> &str {
        &self.action
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CallbackError {
    #[error("callback signature is missing or invalid")]
    InvalidSignature,
    #[error("callback is expired or replayed")]
    ExpiredOrReplayed,
    #[error("callback chat does not match the expected scope")]
    ChatMismatch,
    #[error("callback payload is malformed: {0}")]
    Malformed(String),
}
