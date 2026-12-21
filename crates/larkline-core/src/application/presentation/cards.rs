//! Presentation/card input models supplied by application services to the
//! platform card renderer port. These contain no CardKit JSON.

use serde_json::Value;

use larkline_kernel::domain::elicitation::ElicitationForm;
use larkline_kernel::domain::event::UserQuestion;
use larkline_kernel::domain::permission::PermissionOptionKind;

use crate::application::presentation::CARD_MAX_BYTES;

/// Options for [`render_card`].
#[derive(Debug, Clone)]
pub struct CardRenderOptions {
    /// Render the aggregated reasoning panel (profile `reasoningDisplay` is
    /// `auto` or `inline`). Defaults to `true`, like the TS `reasoning !== false`.
    pub reasoning: bool,
    /// Render tool panels (profile `showToolCalls`).
    pub tool_panels: bool,
    /// Render the live footer status phrase. Paused frames turn this off.
    pub running_footer: bool,
    /// Bridge-only metadata note (`Claude Code · 运行中 · 1.2s · 1 tool call(s)`).
    pub metadata_note: Option<String>,
    /// Signed stop-button callback value, rendered last on live frames.
    pub stop_value: Option<Value>,
    /// `element_id` for CardKit to stream into (the first answer block only).
    pub answer_element_id: Option<String>,
    /// Serialized-card byte cap. `0` means [`CARD_MAX_BYTES`].
    pub max_bytes: usize,
    /// Override the card header summary (used for paused/rollover frames).
    pub summary_override: Option<String>,
    /// Optional trailing notation note appended after size degradation.
    pub trailing_note: Option<String>,
}
/// One ACP permission option turned into a signed button.
#[derive(Debug, Clone)]
pub struct AcpPermissionCardOption {
    /// Index in the original server-side ACP option list.
    pub option_index: usize,
    pub name: String,
    pub kind: PermissionOptionKind,
    /// Signed callback action string (binds run/request/option/operator).
    pub action: String,
    /// Callback token for the action.
    pub token: String,
}
/// Everything needed to render one ACP permission approval card.
pub struct AcpPermissionCardInput<'a> {
    pub scope: &'a str,
    pub operator: &'a str,
    pub run_id: u64,
    pub request_id: &'a str,
    pub tool_title: &'a str,
    pub tool_kind: Option<&'a str>,
    /// Command/path/diff preview (masked and truncated by the renderer).
    pub preview: &'a str,
    /// Short run context (`OpenCode · /work/repo`).
    pub context: Option<&'a str>,
    pub options: &'a [AcpPermissionCardOption],
    pub timeout_minutes: u64,
}
/// Everything needed to render one ACP elicitation form card.
pub struct AcpElicitationCardInput<'a> {
    pub scope: &'a str,
    pub operator: &'a str,
    pub run_id: u64,
    pub request_id: &'a str,
    /// Agent-provided prompt shown above the form.
    pub message: &'a str,
    /// Short source context (agent · cwd · tool call).
    pub context: Option<&'a str>,
    /// Parsed flat elicitation schema fields.
    pub form: &'a ElicitationForm,
    pub submit_action: &'a str,
    pub submit_token: &'a str,
    pub decline_action: &'a str,
    pub decline_token: &'a str,
    pub cancel_action: &'a str,
    pub cancel_token: &'a str,
    pub timeout_minutes: u64,
    /// Validation feedback from a rejected submission, if any.
    pub error: Option<&'a str>,
}
/// Everything needed to render one permission-approval card.
pub struct ApprovalCardInput<'a> {
    pub scope: &'a str,
    pub operator: &'a str,
    /// Unique id of the run that raised this request. Binding it into the
    /// signed action prevents an old card from being replayed against a later
    /// run that happens to reuse the same request id.
    pub run_id: u64,
    pub request_id: &'a str,
    pub tool_name: &'a str,
    /// Short run context (`Claude Code · /work/repo`).
    pub context: Option<&'a str>,
    pub description: Option<&'a str>,
    /// One-line command/path preview shown above the full input.
    pub input_preview: &'a str,
    /// Pretty-printed tool input, already bounded by the caller.
    pub input_json: &'a str,
    /// True when the caller had to cut the input for Feishu's card limit.
    pub input_truncated: bool,
    /// Signed action string for the allow button (also what the token binds).
    pub allow_action: &'a str,
    /// Signed callback token for the allow button.
    pub allow_token: &'a str,
    /// Signed action string for the deny button.
    pub deny_action: &'a str,
    /// Signed callback token for the deny button.
    pub deny_token: &'a str,
    /// Optional "allow for this session" button. Only offered when the
    /// provider gave a usable session suggestion (Claude) or supports
    /// `acceptForSession` (Codex).
    pub session_action: Option<&'a str>,
    pub session_token: Option<&'a str>,
    pub timeout_minutes: u64,
}
/// One option button on a user-question card.
#[derive(Debug, Clone)]
pub struct QuestionOptionButton {
    pub label: String,
    pub description: String,
    /// Signed action string; the bridge rebuilds and verifies it on click.
    pub action: String,
    pub token: String,
}
/// One question rendered on a user-question card.
#[derive(Debug, Clone)]
pub struct QuestionCardQuestion {
    pub header: String,
    pub question: String,
    pub options: Vec<QuestionOptionButton>,
    /// Indices of options currently selected.
    pub selected: Vec<usize>,
    pub multi_select: bool,
    /// True once a single-select question has been answered (hide its buttons).
    pub locked: bool,
}
/// A card that collects answers to one or more `AskUserQuestion` /
/// `request_user_input` questions.
pub struct QuestionCardInput<'a> {
    pub scope: &'a str,
    pub operator: &'a str,
    pub run_id: u64,
    pub request_id: &'a str,
    pub questions: &'a [QuestionCardQuestion],
    /// Submit button for multi-select questions, when every question has at
    /// least one selection. The action/token are signed by the caller.
    pub submit_action: Option<(&'a str, &'a str)>,
    pub timeout_minutes: u64,
}
/// A hybrid card: option buttons plus text inputs, used when a question set
/// mixes choices and free text (including `isOther`).
pub struct QuestionHybridCardInput<'a> {
    pub scope: &'a str,
    pub operator: &'a str,
    pub run_id: u64,
    pub request_id: &'a str,
    pub questions: &'a [UserQuestion],
    pub selected: &'a [Vec<usize>],
    pub option_actions: &'a [Vec<(String, String)>],
    pub submit_action: &'a str,
    pub submit_token: &'a str,
    pub timeout_minutes: u64,
}
/// A form card for questions that need free-text answers (Codex
/// `request_user_input` without options, or any question with no options).
pub struct QuestionTextCardInput<'a> {
    pub scope: &'a str,
    pub operator: &'a str,
    pub run_id: u64,
    pub request_id: &'a str,
    pub questions: &'a [UserQuestion],
    pub submit_action: &'a str,
    pub submit_token: &'a str,
    pub timeout_minutes: u64,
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
            reasoning: true,
            tool_panels: true,
            running_footer: true,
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
