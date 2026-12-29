//! Platform event and card action boundary types.

use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlatformRawEvent {
    pub event_type: String,
    pub payload: Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardActionEvent {
    pub operator: CardActionOperator,
    pub action: CardActionPayload,
    pub card_context: Option<CardActionContext>,
    pub raw: Value,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CardActionOperator {
    pub tenant_key: Option<String>,
    pub user_id: Option<String>,
    pub open_id: Option<String>,
    pub union_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardActionPayload {
    pub value: Value,
    pub form_value: Option<Value>,
    pub raw: Value,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CardActionContext {
    pub url: Option<String>,
    pub preview_token: Option<String>,
    pub open_message_id: Option<String>,
    pub open_chat_id: Option<String>,
    pub raw: Value,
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
