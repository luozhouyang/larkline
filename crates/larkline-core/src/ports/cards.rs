//! Semantic card renderer port implemented by the lark adapter.

use crate::domain::presentation::RunView;
use crate::domain::view_model::ConversationView;
use larkline_kernel::domain::card::RenderedCard;

use crate::application::presentation::cards::{
    AcpElicitationCardInput, AcpPermissionCardInput, ApprovalCardInput, CardRenderOptions,
    NewSessionErrorCardInput, NewSessionStep1CardInput, NewSessionStep2CardInput,
    NewSessionSummaryCardInput, QuestionCardInput, QuestionHybridCardInput, QuestionTextCardInput,
};

/// Renders application card models into adapter-owned CardKit payloads.
pub trait CardRenderer: Send + Sync {
    fn render_run_card(&self, view: &RunView, options: &CardRenderOptions) -> RenderedCard;
    /// Render the platform-neutral unified conversation view. New event
    /// pipeline paths use this method instead of the legacy RunView shape.
    fn render_conversation_card(&self, view: &ConversationView) -> RenderedCard;
    fn acp_permission_card(&self, input: &AcpPermissionCardInput<'_>) -> RenderedCard;
    fn acp_permission_decided_card(&self, tool_title: &str, status: &str) -> RenderedCard;
    fn acp_elicitation_card(&self, input: &AcpElicitationCardInput<'_>) -> RenderedCard;
    fn acp_elicitation_decided_card(&self, message: &str, status: &str) -> RenderedCard;
    fn approval_card(&self, input: &ApprovalCardInput<'_>) -> RenderedCard;
    fn approval_decided_card(&self, tool_name: &str, status: &str) -> RenderedCard;
    fn question_card(&self, input: &QuestionCardInput<'_>) -> RenderedCard;
    fn question_hybrid_card(&self, input: &QuestionHybridCardInput<'_>) -> RenderedCard;
    fn question_text_card(&self, input: &QuestionTextCardInput<'_>) -> RenderedCard;
    fn question_decided_card(&self, status: &str, answers: &[(String, String)]) -> RenderedCard;
    fn new_session_step1_card(&self, input: &NewSessionStep1CardInput<'_>) -> RenderedCard;
    fn new_session_step2_card(&self, input: &NewSessionStep2CardInput<'_>) -> RenderedCard;
    fn new_session_error_card(&self, input: &NewSessionErrorCardInput<'_>) -> RenderedCard;
    fn new_session_created_card(&self, input: &NewSessionSummaryCardInput<'_>) -> RenderedCard;
    fn new_session_committed_error_card(
        &self,
        input: &NewSessionSummaryCardInput<'_>,
        error: &str,
    ) -> RenderedCard;
    fn new_session_welcome_card(&self, input: &NewSessionSummaryCardInput<'_>) -> RenderedCard;
    fn new_session_cancelled_card(&self, message: &str) -> RenderedCard;
}
