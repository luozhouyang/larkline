//! Outbound platform transport port.

use async_trait::async_trait;

use crate::domain::card::{CardSpec, RenderedCard};
use crate::domain::ids::MessageId;
use crate::domain::message::DeliveryTarget;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PlatformError {
    #[error("platform resource not found: {0}")]
    NotFound(String),
    #[error("platform permission denied: {0}")]
    PermissionDenied(String),
    #[error("platform rate limited: {0}")]
    RateLimited(String),
    #[error("platform error: {0}")]
    Other(String),
}

impl PlatformError {
    pub fn other(error: impl std::fmt::Display) -> Self {
        Self::Other(error.to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamUpdate {
    pub message_id: Option<MessageId>,
    pub content: String,
    pub finished: bool,
}

/// Where a streaming card's reference message is delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamTarget<'a> {
    Chat(&'a str),
    Thread(&'a str),
}

/// A live streaming card handle.
#[async_trait]
pub trait PlatformStream: Send {
    fn message_id(&self) -> &str;
    fn is_live(&self) -> bool;
    async fn set_content(&mut self, content: &str) -> Result<bool, PlatformError>;
    async fn set_card(&mut self, card: &RenderedCard) -> Result<bool, PlatformError>;

    /// Update the live streaming card. Adapters that need to mark the card as
    /// streaming enable that mode here; final, paused, and rollover frames use
    /// [`Self::set_card`] so they are written verbatim.
    async fn set_live_card(&mut self, card: &RenderedCard) -> Result<bool, PlatformError> {
        self.set_card(card).await
    }

    async fn finish(&mut self, content: &str) -> Result<bool, PlatformError>;
}

/// Outbound message/card operations used by application services.
#[async_trait]
pub trait PlatformPort: Send + Sync {
    async fn send_text(&self, chat_id: &str, text: String) -> Result<MessageId, PlatformError>;

    async fn send_dm_text(&self, open_id: &str, text: String) -> Result<MessageId, PlatformError>;

    async fn send_markdown(
        &self,
        chat_id: &str,
        markdown: String,
    ) -> Result<MessageId, PlatformError>;

    async fn send_card(
        &self,
        chat_id: &str,
        card: &RenderedCard,
    ) -> Result<MessageId, PlatformError>;

    async fn reply_text(
        &self,
        parent: &MessageId,
        text: String,
    ) -> Result<MessageId, PlatformError>;

    async fn reply_markdown(
        &self,
        parent: &MessageId,
        markdown: String,
    ) -> Result<MessageId, PlatformError>;

    async fn reply_card(
        &self,
        parent: &MessageId,
        card: &RenderedCard,
    ) -> Result<MessageId, PlatformError>;

    async fn send_card_reference(
        &self,
        chat_id: &str,
        card_id: &str,
    ) -> Result<MessageId, PlatformError>;

    async fn reply_card_reference(
        &self,
        parent: &MessageId,
        card_id: &str,
    ) -> Result<MessageId, PlatformError>;

    async fn update_card_message(
        &self,
        message_id: &str,
        card: &RenderedCard,
    ) -> Result<(), PlatformError>;

    async fn create_card_entity(&self, card: &RenderedCard) -> Result<String, PlatformError>;

    async fn start_stream(
        &self,
        target: StreamTarget<'_>,
        card: RenderedCard,
        element_id: &str,
    ) -> Result<Box<dyn PlatformStream>, PlatformError>;

    // Structured-card convenience methods used by code that deals in `CardSpec`.
    async fn send_structured_text(
        &self,
        target: &DeliveryTarget,
        text: &str,
    ) -> Result<MessageId, PlatformError> {
        let chat_id = target
            .chat_id
            .as_ref()
            .map(|id| id.0.as_str())
            .ok_or_else(|| PlatformError::Other("missing chat id".to_string()))?;
        self.send_text(chat_id, text.to_string()).await
    }

    async fn send_structured_card(
        &self,
        _target: &DeliveryTarget,
        _card: &CardSpec,
    ) -> Result<MessageId, PlatformError> {
        Err(PlatformError::Other(
            "structured card send is not implemented by this adapter".to_string(),
        ))
    }
}

/// Reaction operations performed while a run is live.
#[async_trait]
pub trait ReactionPort: Send + Sync {
    async fn add(&self, message_id: &str, emoji_type: &str) -> Result<String, PlatformError>;
    async fn remove(&self, message_id: &str, reaction_id: &str) -> Result<(), PlatformError>;
}
