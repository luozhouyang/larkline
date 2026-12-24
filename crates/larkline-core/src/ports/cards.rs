//! Semantic card renderer port implemented by platform adapters.

use larkline_kernel::domain::card::RenderedCard;

use crate::application::presentation::cards::{
    CardRenderOptions, NewSessionErrorCardInput, NewSessionStep1CardInput,
    NewSessionStep2CardInput, NewSessionSummaryCardInput, PanelCardInput, PermissionCardInput,
    QuestionCardInput,
};
use crate::domain::view_model::ConversationView;

/// Renders application models into adapter-owned CardKit payloads.
pub trait CardRenderer: Send + Sync {
    fn render_conversation_card(
        &self,
        view: &ConversationView,
        options: &CardRenderOptions,
    ) -> RenderedCard;
    fn render_markdown_card(
        &self,
        view: &ConversationView,
        options: &CardRenderOptions,
    ) -> RenderedCard;
    fn permission_card(&self, input: &PermissionCardInput<'_>) -> RenderedCard;
    fn permission_decided_card(&self, title: &str, status: &str) -> RenderedCard;
    fn question_card(&self, input: &QuestionCardInput<'_>) -> RenderedCard;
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
    fn panel_card(&self, input: &PanelCardInput<'_>) -> RenderedCard;
}
