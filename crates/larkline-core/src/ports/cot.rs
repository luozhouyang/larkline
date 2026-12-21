//! Chain-of-thought process-message publishing port.

use async_trait::async_trait;

use crate::domain::cot::{CotCompleteReason, CotEvent, CotRef};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct CotPortError(pub String);

#[async_trait]
pub trait CotTransportPort: Send + Sync {
    async fn create(
        &self,
        chat_id: &str,
        origin_message_id: Option<&str>,
    ) -> Result<CotRef, CotPortError>;

    async fn update(&self, reference: &CotRef, events: &[CotEvent]) -> Result<(), CotPortError>;

    async fn complete(
        &self,
        reference: &CotRef,
        reason: CotCompleteReason,
    ) -> Result<(), CotPortError>;
}
