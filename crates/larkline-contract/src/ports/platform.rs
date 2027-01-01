//! Outbound platform transport port.

use async_trait::async_trait;

use larkline_kernel::domain::card::RenderedCard;
use larkline_kernel::domain::ids::MessageId;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PlatformError {
    #[error("platform resource not found: {0}")]
    NotFound(String),
    #[error("platform permission denied: {0}")]
    PermissionDenied(String),
    #[error("platform rate limited: {0}")]
    RateLimited(String),
    #[error("platform bad request: {0}")]
    BadRequest(String),
    #[error("platform error: {0}")]
    Other(String),
}

impl PlatformError {
    pub fn other(error: impl std::fmt::Display) -> Self {
        Self::Other(error.to_string())
    }

    /// Errors that will not succeed on blind retry (missing resource, revoked
    /// permissions, invalid/oversized payload).
    pub fn is_permanent(&self) -> bool {
        matches!(
            self,
            Self::NotFound(_) | Self::PermissionDenied(_) | Self::BadRequest(_)
        )
    }

    /// Whether the platform rejected the call due to rate limiting / QPS quota.
    pub fn is_rate_limited(&self) -> bool {
        matches!(self, Self::RateLimited(_))
    }

    /// Errors indicating that a specific parent message or editable card target
    /// is gone, withdrawn, or past its edit window (safe to fall back to a
    /// fresh message instead of failing).
    pub fn is_target_unavailable(&self) -> bool {
        match self {
            Self::NotFound(_) => true,
            Self::BadRequest(msg) | Self::Other(msg) => {
                let lower = msg.to_ascii_lowercase();
                lower.contains("withdrawn")
                    || lower.contains("recalled")
                    || lower.contains("deleted")
                    || lower.contains("not found")
                    || lower.contains("230011")
                    || lower.contains("230002")
                    || lower.contains("230072")
                    || lower.contains("231003")
                    || lower.contains("cannot be updated")
                    || lower.contains("expired")
            }
            Self::PermissionDenied(_) | Self::RateLimited(_) => false,
        }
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

    /// Send a text message with a caller-provided idempotency key so retries
    /// do not duplicate the message.
    async fn send_text_keyed(
        &self,
        chat_id: &str,
        text: String,
        _idempotency_key: &str,
    ) -> Result<MessageId, PlatformError> {
        self.send_text(chat_id, text).await
    }

    async fn send_dm_text(&self, open_id: &str, text: String) -> Result<MessageId, PlatformError>;

    async fn send_markdown(
        &self,
        chat_id: &str,
        markdown: String,
    ) -> Result<MessageId, PlatformError>;

    /// Send a markdown (post) message with a caller-provided idempotency key.
    async fn send_markdown_keyed(
        &self,
        chat_id: &str,
        markdown: String,
        _idempotency_key: &str,
    ) -> Result<MessageId, PlatformError> {
        self.send_markdown(chat_id, markdown).await
    }

    async fn send_card(
        &self,
        chat_id: &str,
        card: &RenderedCard,
    ) -> Result<MessageId, PlatformError>;

    /// Send a card with a caller-provided idempotency key so delivery retries
    /// do not duplicate the message. Adapters without server-side dedup fall
    /// back to a plain send.
    async fn send_card_keyed(
        &self,
        chat_id: &str,
        card: &RenderedCard,
        _idempotency_key: &str,
    ) -> Result<MessageId, PlatformError> {
        self.send_card(chat_id, card).await
    }

    async fn reply_text(
        &self,
        parent: &MessageId,
        text: String,
    ) -> Result<MessageId, PlatformError>;

    /// Reply with a text message using a caller-provided idempotency key.
    async fn reply_text_keyed(
        &self,
        parent: &MessageId,
        text: String,
        _idempotency_key: &str,
    ) -> Result<MessageId, PlatformError> {
        self.reply_text(parent, text).await
    }

    async fn reply_markdown(
        &self,
        parent: &MessageId,
        markdown: String,
    ) -> Result<MessageId, PlatformError>;

    /// Reply with a markdown (post) message using a caller-provided idempotency key.
    async fn reply_markdown_keyed(
        &self,
        parent: &MessageId,
        markdown: String,
        _idempotency_key: &str,
    ) -> Result<MessageId, PlatformError> {
        self.reply_markdown(parent, markdown).await
    }

    async fn reply_card(
        &self,
        parent: &MessageId,
        card: &RenderedCard,
    ) -> Result<MessageId, PlatformError>;

    /// Reply with a card using a caller-provided idempotency key.
    async fn reply_card_keyed(
        &self,
        parent: &MessageId,
        card: &RenderedCard,
        _idempotency_key: &str,
    ) -> Result<MessageId, PlatformError> {
        self.reply_card(parent, card).await
    }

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

    /// Upload and send a file attachment (logs, diffs). Adapters that do not
    /// support outbound files keep the default error.
    async fn send_file(
        &self,
        _chat_id: &str,
        _file_name: String,
        _bytes: Vec<u8>,
    ) -> Result<MessageId, PlatformError> {
        Err(PlatformError::Other(
            "outbound file upload unsupported".to_string(),
        ))
    }
}

/// Reaction operations performed while a run is live.
#[async_trait]
pub trait ReactionPort: Send + Sync {
    async fn add(&self, message_id: &str, emoji_type: &str) -> Result<String, PlatformError>;
    async fn remove(&self, message_id: &str, reaction_id: &str) -> Result<(), PlatformError>;
}
