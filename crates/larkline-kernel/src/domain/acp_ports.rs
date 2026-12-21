//! Synchronous/async interaction handler contract shared between core and the
//! agent adapter without bringing protocol SDK types into either side.

use async_trait::async_trait;

use crate::domain::acp::{
    AcpRunContext, ElicitationOutcome, ElicitationRequest, PermissionOutcome, PermissionRequest,
};

#[async_trait]
pub trait AcpInteractionHandler: Send + Sync {
    async fn request_permission(
        &self,
        ctx: &AcpRunContext,
        request: PermissionRequest,
    ) -> PermissionOutcome;

    async fn create_elicitation(
        &self,
        _ctx: &AcpRunContext,
        _request: ElicitationRequest,
    ) -> ElicitationOutcome {
        ElicitationOutcome::Cancel
    }

    async fn cancel_run(&self, _ctx: &AcpRunContext);
}
