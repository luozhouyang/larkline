//! Inbound and outbound message domain types.

use super::ids::{ChatId, MessageId, OpenId, ScopeKey};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ChatType {
    #[default]
    P2p,
    Group,
    Topic,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct DeliveryTarget {
    pub chat_id: Option<ChatId>,
    pub reply_to: Option<MessageId>,
    pub reply_in_thread: bool,
}

impl DeliveryTarget {
    pub fn top_level(chat_id: impl Into<ChatId>) -> Self {
        Self {
            chat_id: Some(chat_id.into()),
            reply_to: None,
            reply_in_thread: false,
        }
    }

    pub fn chat(chat_id: impl Into<ChatId>) -> Self {
        Self::top_level(chat_id)
    }

    pub fn thread_reply(chat_id: impl Into<ChatId>, message_id: impl Into<MessageId>) -> Self {
        Self {
            chat_id: Some(chat_id.into()),
            reply_to: Some(message_id.into()),
            reply_in_thread: true,
        }
    }

    pub fn reply(parent: impl Into<MessageId>) -> Self {
        Self {
            chat_id: None,
            reply_to: Some(parent.into()),
            reply_in_thread: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentKind {
    Image,
    File,
    Audio,
    Video,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentRequiredness {
    #[default]
    Optional,
    Required,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentRef {
    pub message_id: MessageId,
    pub kind: AttachmentKind,
    pub key: Option<String>,
    pub file_name: Option<String>,
    pub duration_ms: Option<u64>,
    pub requiredness: AttachmentRequiredness,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboundMessage {
    pub message_id: MessageId,
    pub chat_id: ChatId,
    pub scope: ScopeKey,
    pub sender: OpenId,
    pub chat_type: ChatType,
    pub text: String,
    pub mentions: Vec<OpenId>,
    pub attachments: Vec<AttachmentRef>,
    pub reply_to: Option<MessageId>,
    pub thread_id: Option<String>,
}

impl InboundMessage {
    pub fn is_group(&self) -> bool {
        matches!(self.chat_type, ChatType::Group | ChatType::Topic)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptAttachment {
    pub path: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requiredness: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rejection_reason: Option<String>,
}
