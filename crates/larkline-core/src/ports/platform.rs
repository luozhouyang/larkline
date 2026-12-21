//! Outbound platform port.

use async_trait::async_trait;

use crate::domain::{CardSpec, DeliveryTarget, MessageId};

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamUpdate {
    pub message_id: Option<MessageId>,
    pub content: String,
    pub finished: bool,
}

#[async_trait]
pub trait PlatformStream: Send + Sync {
    async fn update_card(&self, card: &CardSpec) -> Result<(), PlatformError>;
    async fn update_text(&self, update: StreamUpdate) -> Result<(), PlatformError>;
    async fn finish(&self) -> Result<(), PlatformError>;
}

#[async_trait]
pub trait PlatformPort: Send + Sync {
    async fn send_text(
        &self,
        target: &DeliveryTarget,
        text: &str,
    ) -> Result<MessageId, PlatformError>;

    async fn reply_text(
        &self,
        target: &DeliveryTarget,
        text: &str,
    ) -> Result<MessageId, PlatformError>;

    async fn send_card(
        &self,
        target: &DeliveryTarget,
        card: &CardSpec,
    ) -> Result<MessageId, PlatformError>;

    async fn update_card(
        &self,
        message_id: &MessageId,
        card: &CardSpec,
    ) -> Result<(), PlatformError>;

    async fn start_stream(
        &self,
        target: &DeliveryTarget,
        card: &CardSpec,
    ) -> Result<Box<dyn PlatformStream>, PlatformError>;
}
