//! Presentation/card input models supplied by application services to the
//! platform card renderer port. These contain no CardKit JSON.

use serde_json::Value;

use larkline_i18n::Localizer;
use larkline_kernel::domain::permission::PermissionOptionKind;

use crate::presentation::CARD_MAX_BYTES;

/// Options for rendering a unified [`ConversationView`](crate::model::view_model::ConversationView) card.
#[derive(Debug, Clone)]
pub struct CardRenderOptions {
    pub show_reasoning: bool,
    pub show_tools: bool,
    /// Display language for static labels inside the card.
    pub locale: Localizer,
    pub metadata_note: Option<String>,
    /// Signed stop-button callback value, rendered last on live frames.
    pub stop_value: Option<Value>,
    /// `element_id` for CardKit streaming updates.
    pub answer_element_id: Option<String>,
    /// Serialized-card byte cap. `0` means [`CARD_MAX_BYTES`].
    pub max_bytes: usize,
    pub summary_override: Option<String>,
    pub trailing_note: Option<String>,
}

/// One unified permission option turned into a signed button.
#[derive(Debug, Clone)]
pub struct PermissionCardOption {
    /// Index in the unified request option list.
    pub option_index: usize,
    pub label: String,
    pub kind: PermissionOptionKind,
    /// Signed callback action string (binds run/request/option/operator).
    pub action: String,
    /// Callback token for the action.
    pub token: String,
}

/// Everything needed to render one unified permission approval card.
pub struct PermissionCardInput<'a> {
    pub locale: Localizer,
    pub scope: &'a str,
    pub operator: &'a str,
    pub run_id: u64,
    pub request_id: &'a str,
    pub tool_title: &'a str,
    pub tool_kind: Option<&'a str>,
    /// Command/path/diff preview (masked and truncated by the renderer).
    pub preview: &'a str,
    pub context: Option<&'a str>,
    pub options: &'a [PermissionCardOption],
    pub timeout_minutes: u64,
}

/// A unified question card: option buttons plus free-text inputs.
///
/// Works for choice questions, text-only questions and mixed "other" input.
pub struct QuestionCardInput<'a> {
    pub locale: Localizer,
    pub scope: &'a str,
    pub operator: &'a str,
    pub run_id: u64,
    pub request_id: &'a str,
    pub title: &'a str,
    pub questions: &'a [larkline_kernel::domain::interaction::UserQuestion],
    pub selected: &'a [Vec<usize>],
    pub option_actions: &'a [Vec<(String, String)>],
    pub submit_action: &'a str,
    pub submit_token: &'a str,
    pub timeout_minutes: u64,
}
/// One callback button on a generic panel card.
#[derive(Debug, Clone)]
pub struct PanelCardButton {
    pub label: String,
    /// Callback value including `__bridge_cb`, action, scope and token.
    pub value: serde_json::Value,
    /// `primary`, `danger`, `default`.
    pub kind: String,
    pub disabled: bool,
}

impl PanelCardButton {
    pub fn new(
        label: impl Into<String>,
        value: serde_json::Value,
        kind: impl Into<String>,
    ) -> Self {
        Self {
            label: label.into(),
            value,
            kind: kind.into(),
            disabled: false,
        }
    }
}

/// One command entry shown in the `/help` card.
#[derive(Debug, Clone, Default)]
pub struct HelpCardEntry {
    pub command: String,
    /// Optional usage suffix, already formatted without surrounding backticks.
    pub usage: String,
    pub description: String,
}

/// One collapsible category in the `/help` card.
#[derive(Debug, Clone, Default)]
pub struct HelpCardSection {
    pub title: String,
    /// Feishu standard_icon token shown before the category title.
    pub icon: String,
    pub expanded: bool,
    pub entries: Vec<HelpCardEntry>,
}

/// One ordinary command reply rendered as a consistent CardKit result card.
pub struct CommandCardInput<'a> {
    /// Canonical slash command, e.g. `/status`.
    pub command: &'a str,
    /// Card summary/title (used in notification previews and fallbacks).
    pub title: &'a str,
    /// Command reply text, possibly already containing Markdown.
    pub body: &'a str,
    /// Display language for static card labels.
    pub locale: Localizer,
    /// Feishu standard-icon token for the card header. Empty falls back to
    /// `command_outlined` in the card renderer.
    pub icon_token: &'a str,
}

/// Structured data for the `/help` command card.
#[derive(Debug, Clone, Default)]
pub struct HelpCardInput {
    pub title: String,
    pub subtitle: String,
    pub sections: Vec<HelpCardSection>,
    /// Footnotes/configuration notes rendered below the sections.
    pub notes: Vec<String>,
    /// Display language for static labels inside the help card.
    pub locale: Localizer,
}

/// Generic read-only/coding panel card (task list, diff summary, project context).
pub struct PanelCardInput<'a> {
    pub locale: Localizer,
    pub title: &'a str,
    pub markdown: &'a str,
    pub buttons: &'a [PanelCardButton],
}

/// One selectable option/button on a [/new] wizard card.
///
/// The caller supplies the already-signed action name and callback token;
/// every button embeds the full callback contract (`__bridge_cb`, action,
/// scope, operator, request id and token).
#[derive(Debug, Clone)]
pub struct NewSessionCardButton {
    pub label: String,
    pub action: String,
    pub token: String,
    pub selected: bool,
    pub disabled: bool,
    /// Optional explanation shown under an unavailable option.
    pub note: Option<String>,
}
/// Input for step 1 of the creation wizard (group name, project, agent).
pub struct NewSessionStep1CardInput<'a> {
    pub locale: Localizer,
    pub scope: &'a str,
    pub operator: &'a str,
    pub request_id: &'a str,
    /// Current custom group name (empty means use the placeholder/default).
    pub group_name: &'a str,
    pub group_name_placeholder: &'a str,
    /// Currently selected project label and resolved directory, if any.
    pub selected_project: Option<&'a str>,
    pub selected_cwd: Option<&'a str>,
    pub projects: &'a [NewSessionCardButton],
    pub agents: &'a [NewSessionCardButton],
    pub next_action: &'a str,
    pub next_token: &'a str,
    pub cancel_action: &'a str,
    pub cancel_token: &'a str,
    pub error: Option<&'a str>,
}
/// Input for step 2 of the creation wizard (model/effort + confirm/back/cancel).
pub struct NewSessionStep2CardInput<'a> {
    pub locale: Localizer,
    pub scope: &'a str,
    pub operator: &'a str,
    pub request_id: &'a str,
    pub summary: &'a str,
    pub models: &'a [NewSessionCardButton],
    pub efforts: &'a [NewSessionCardButton],
    pub confirm_action: &'a str,
    pub confirm_token: &'a str,
    pub back_action: &'a str,
    pub back_token: &'a str,
    pub cancel_action: &'a str,
    pub cancel_token: &'a str,
    pub error: Option<&'a str>,
}
/// Input for the retryable creation-failure card.
pub struct NewSessionErrorCardInput<'a> {
    pub locale: Localizer,
    pub scope: &'a str,
    pub operator: &'a str,
    pub request_id: &'a str,
    pub error: &'a str,
    pub retry_action: &'a str,
    pub retry_token: &'a str,
    pub back_action: &'a str,
    pub back_token: &'a str,
    pub cancel_action: &'a str,
    pub cancel_token: &'a str,
}
/// Fields shared by the created / welcome result cards.
pub struct NewSessionSummaryCardInput<'a> {
    pub locale: Localizer,
    pub group_name: &'a str,
    pub chat_id: &'a str,
    pub project: &'a str,
    pub cwd: &'a str,
    pub agent: &'a str,
    pub model: &'a str,
    pub effort: &'a str,
}
impl Default for CardRenderOptions {
    fn default() -> Self {
        Self {
            show_reasoning: true,
            show_tools: true,
            locale: Localizer::default(),
            metadata_note: None,
            stop_value: None,
            answer_element_id: None,
            max_bytes: CARD_MAX_BYTES,
            summary_override: None,
            trailing_note: None,
        }
    }
}

impl NewSessionCardButton {
    pub fn new(
        label: impl Into<String>,
        action: impl Into<String>,
        token: impl Into<String>,
    ) -> Self {
        Self {
            label: label.into(),
            action: action.into(),
            token: token.into(),
            selected: false,
            disabled: false,
            note: None,
        }
    }

    pub fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    pub fn disabled(mut self, disabled: bool, note: Option<String>) -> Self {
        self.disabled = disabled;
        self.note = note;
        self
    }
}
