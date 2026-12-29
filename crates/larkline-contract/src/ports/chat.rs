//! Chat/group provisioning port.

use async_trait::async_trait;
use larkline_i18n::Localizer;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatInfo {
    pub chat_id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ChatProvisionError {
    #[error("{0}")]
    Failed(String),
    #[error("{0}")]
    PermissionDenied(String),
}

#[async_trait]
pub trait ChatProvisioner: Send + Sync {
    async fn create_group(
        &self,
        name: &str,
        member_open_ids: &[String],
        locale: Localizer,
    ) -> Result<ChatInfo, ChatProvisionError>;
}
