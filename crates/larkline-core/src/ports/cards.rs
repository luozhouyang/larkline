//! Semantic card renderer port implemented by platform adapters.

use larkline_i18n::DisplayLocale;
use larkline_kernel::domain::card::RenderedCard;

use crate::application::presentation::cards::{
    CardRenderOptions, CommandCardInput, HelpCardInput, NewSessionErrorCardInput,
    NewSessionStep1CardInput, NewSessionStep2CardInput, NewSessionSummaryCardInput, PanelCardInput,
    PermissionCardInput, QuestionCardInput,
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
    fn permission_decided_card(
        &self,
        locale: DisplayLocale,
        title: &str,
        status: &str,
    ) -> RenderedCard;
    fn question_card(&self, input: &QuestionCardInput<'_>) -> RenderedCard;
    fn question_decided_card(
        &self,
        locale: DisplayLocale,
        status: &str,
        answers: &[(String, String)],
    ) -> RenderedCard;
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
    fn new_session_cancelled_card(&self, locale: DisplayLocale, message: &str) -> RenderedCard;
    fn panel_card(&self, input: &PanelCardInput<'_>) -> RenderedCard;

    /// Render an ordinary command reply as a consistent result card.
    fn command_card(&self, input: &CommandCardInput<'_>) -> RenderedCard {
        let title = if input.title.trim().is_empty() {
            format!("Larkline · {}", input.command)
        } else {
            input.title.to_string()
        };
        let markdown = format!("**`{}`**\n\n{}", input.command, input.body);
        let _ = input.locale;
        self.panel_card(&PanelCardInput {
            locale: input.locale,
            title: &title,
            markdown: &markdown,
            buttons: &[],
        })
    }

    /// Render the `/help` card. The default keeps the port usable by simple
    /// test doubles by flattening the structured command catalog into a
    /// panel card; platform adapters can override it with richer layout.
    fn help_card(&self, input: &HelpCardInput) -> RenderedCard {
        let mut markdown = format!("**{}**\n{}\n", input.title, input.subtitle);
        for section in &input.sections {
            markdown.push_str(&format!("\n**{} {}**\n", section.icon, section.title));
            for entry in &section.entries {
                let usage = if entry.usage.trim().is_empty() {
                    String::new()
                } else {
                    format!(" `{}`", entry.usage)
                };
                markdown.push_str(&format!(
                    "- `{}`{} — {}\n",
                    entry.command, usage, entry.description
                ));
            }
        }
        if !input.notes.is_empty() {
            markdown.push('\n');
            for note in &input.notes {
                markdown.push_str(&format!("- {note}\n"));
            }
        }
        self.panel_card(&PanelCardInput {
            locale: input.locale,
            title: &input.title,
            markdown: &markdown,
            buttons: &[],
        })
    }
}
