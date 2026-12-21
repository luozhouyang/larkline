//! Owner/admin directory port and pure admin policy interface.

use async_trait::async_trait;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerInfo {
    pub open_id: String,
}

#[async_trait]
pub trait OwnerDirectory: Send + Sync {
    async fn fetch_owner(&self, app_id: &str) -> Result<Option<OwnerInfo>, String>;
}

pub trait AdminPolicy: Send + Sync {
    fn is_admin(&self, sender_open_id: &str, owner_open_id: Option<&str>) -> bool;
}
