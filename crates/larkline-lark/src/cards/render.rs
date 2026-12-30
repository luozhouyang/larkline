//! CardKit 2.0 builders for the unified interaction and `/new` cards.
//!
//! The run card renderer lives in [`crate::view_model`]; this module owns the
//! remaining semantic cards required by the core `CardRenderer` port:
//! unified permission/question prompts and the `/new` session wizard/result
//! cards.

use larkline_contract::model::view_model::ConversationView;
use larkline_contract::presentation::CARD_MAX_BYTES;
use larkline_contract::presentation::cards::{
    CardRenderOptions, CommandCardInput, HelpCardInput, NewSessionCardButton,
    NewSessionErrorCardInput, NewSessionStep1CardInput, NewSessionStep2CardInput,
    NewSessionSummaryCardInput, PanelCardInput, PermissionCardInput, PermissionCardOption,
    QuestionCardInput,
};
use larkline_contract::presentation::permission_option_label;
use larkline_i18n::Localizer;
use larkline_kernel::domain::card::RenderedCard;
use larkline_kernel::domain::permission::PermissionOptionKind;
use serde_json::{Value, json};

use crate::view_model::{into_rendered_card, mask_sensitive};

/// Maximum preview characters shown on a unified permission card.
pub const PERMISSION_PREVIEW_MAX_CHARS: usize = 600;

fn truncate_chars(value: &str, max: usize) -> String {
    if value.chars().count() <= max {
        value.to_string()
    } else {
        let mut out: String = value.chars().take(max).collect();
        out.push('…');
        out
    }
}

fn truncate_with_flag(value: &str, max: usize) -> (String, bool) {
    if value.chars().count() <= max {
        (value.to_string(), false)
    } else {
        (truncate_chars(value, max), true)
    }
}

fn card_value(summary: impl Into<String>, elements: Vec<Value>) -> Value {
    json!({
        "schema": "2.0",
        "config": {
            "update_multi": true,
            "streaming_mode": false,
            "summary": { "content": summary.into() }
        },
        "body": { "elements": elements }
    })
}

fn card_with_header(summary: impl Into<String>, header: Value, elements: Vec<Value>) -> Value {
    let mut card = card_value(summary, elements);
    card["header"] = header;
    card
}

fn notation(content: impl Into<String>) -> Value {
    json!({
        "tag": "markdown",
        "content": content.into(),
        "text_size": "notation"
    })
}

// ---------------------------------------------------------------------------
// Unified permission cards
// ---------------------------------------------------------------------------

fn permission_button_type(kind: PermissionOptionKind) -> &'static str {
    match kind {
        PermissionOptionKind::AllowOnce | PermissionOptionKind::AllowAlways => "primary",
        PermissionOptionKind::RejectOnce | PermissionOptionKind::RejectAlways => "danger",
        PermissionOptionKind::Other => "default",
    }
}

fn permission_option_button(
    input: &PermissionCardInput<'_>,
    option: &PermissionCardOption,
) -> Option<Value> {
    let label = permission_option_label(option.kind, &option.label, input.locale)?;
    let mut button = json!({
        "tag": "button",
        "text": {
            "tag": "plain_text",
            "content": mask_sensitive(&label),
        },
        "type": permission_button_type(option.kind),
        "behaviors": [{
            "type": "callback",
            "value": {
                "__bridge_cb": true,
                "action": option.action,
                "scope": input.scope,
                "operator": input.operator,
                "run_id": input.run_id,
                "request_id": input.request_id,
                "option_index": option.option_index,
                "token": option.token,
            }
        }]
    });
    let icon = match option.kind {
        PermissionOptionKind::AllowOnce | PermissionOptionKind::AllowAlways => {
            Some(crate::icons::standard_icon("check_outlined", "white"))
        }
        PermissionOptionKind::RejectOnce | PermissionOptionKind::RejectAlways => {
            Some(crate::icons::standard_icon("close_outlined", "white"))
        }
        PermissionOptionKind::Other => None,
    };
    if let Some(icon) = icon {
        button["icon"] = icon;
    }
    Some(button)
}

/// A unified permission request as an interactive card.
pub fn permission_card(input: &PermissionCardInput<'_>) -> Value {
    let locale = input.locale;
    let title = truncate_chars(&mask_sensitive(input.tool_title.trim()), 200);
    let mut elements = vec![json!({
        "tag": "markdown",
        "content": larkline_i18n::tr!(locale, "cards.permission.title", title = title),
    })];
    if let Some(kind) = input
        .tool_kind
        .map(str::trim)
        .filter(|kind| !kind.is_empty())
    {
        elements.push(notation(larkline_i18n::tr!(
            locale,
            "cards.permission.tool_kind",
            kind = mask_sensitive(kind)
        )));
    }
    if let Some(context) = input.context.map(str::trim).filter(|text| !text.is_empty()) {
        elements.push(notation(mask_sensitive(context)));
    }

    let masked_preview = mask_sensitive(input.preview.trim());
    let (preview, preview_truncated) =
        truncate_with_flag(&masked_preview, PERMISSION_PREVIEW_MAX_CHARS);
    let preview = preview.replace("```", "``\u{200B}`");
    if !preview.trim().is_empty() {
        elements.push(json!({
            "tag": "markdown",
            "content": format!("```\n{preview}\n```"),
        }));
    }
    if preview_truncated {
        elements.push(notation(larkline_i18n::tr!(
            locale,
            "cards.permission.truncated",
            max = PERMISSION_PREVIEW_MAX_CHARS
        )));
    }

    for option in input.options {
        if let Some(button) = permission_option_button(input, option) {
            elements.push(button);
        }
    }

    elements.push(notation(larkline_i18n::tr!(
        locale,
        "cards.permission.footer",
        minutes = input.timeout_minutes
    )));
    let summary = larkline_i18n::tr!(locale, "cards.permission.waiting", title = title);
    let header = crate::icons::header(
        locale.t("cards.permission.header", &[]),
        "lock_outlined",
        "orange",
        "orange",
    );
    card_with_header(summary, header, elements)
}

/// The unified permission card after a decision: result and actor, no buttons.
pub fn permission_decided_card(locale: Localizer, tool_title: &str, status: &str) -> Value {
    let title = truncate_chars(&mask_sensitive(tool_title.trim()), 200);
    let summary = locale.t("cards.permission.resolved", &[]);
    let header = crate::icons::header(summary.clone(), "lock_outlined", "green", "green");
    card_with_header(
        summary,
        header,
        vec![
            json!({
                "tag": "markdown",
                "content": format!("**{title}**"),
            }),
            json!({
                "tag": "markdown",
                "content": mask_sensitive(status),
            }),
        ],
    )
}

// ---------------------------------------------------------------------------
// Unified question cards
// ---------------------------------------------------------------------------

fn question_submit_button(input: &QuestionCardInput<'_>, in_form: bool) -> Value {
    let mut button = json!({
        "tag": "button",
        "text": { "tag": "plain_text", "content": input.locale.t("cards.question.submit", &[]) },
        "type": "primary",
        "icon": crate::icons::standard_icon("send_outlined", "white"),
        "behaviors": [{
            "type": "callback",
            "value": {
                "__bridge_cb": true,
                "action": input.submit_action,
                "scope": input.scope,
                "operator": input.operator,
                "run_id": input.run_id,
                "request_id": input.request_id,
                "question_count": input.questions.len(),
                "question_index": 0,
                "option_index": 0,
                "submit": true,
                "token": input.submit_token,
            }
        }]
    });
    if in_form {
        button["name"] = json!("submit");
        button["form_action_type"] = json!("submit");
    }
    button
}

/// A unified question card: option buttons plus free-text inputs.
///
/// Questions with options render option buttons and a submit action.
/// Questions with no options, or with `is_other`, add form inputs named
/// `q_{index}`; when any text input exists the submit button lives inside the
/// form so CardKit returns the form values with the callback.
pub fn question_card(input: &QuestionCardInput<'_>) -> Value {
    let locale = input.locale;
    let heading = if input.title.trim().is_empty() {
        locale.t("cards.question.default_title", &[])
    } else {
        mask_sensitive(input.title.trim())
    };
    let mut elements = Vec::new();
    let mut form_elements = Vec::new();
    let mut has_form_inputs = false;
    let mut has_text_question = false;

    for (question_index, question) in input.questions.iter().enumerate() {
        if let Some(header) = question
            .header
            .as_deref()
            .map(str::trim)
            .filter(|header| !header.is_empty())
        {
            elements.push(notation(format!("**{}**", mask_sensitive(header))));
        }
        elements.push(json!({
            "tag": "markdown",
            "content": format!(
                "{}. {}",
                question_index + 1,
                mask_sensitive(question.question.trim())
            ),
        }));

        let selected = input
            .selected
            .get(question_index)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let actions = input.option_actions.get(question_index);
        for (option_index, option) in question.options.iter().enumerate() {
            let is_selected = selected.contains(&option_index);
            let (action, token) = actions
                .and_then(|row| row.get(option_index))
                .cloned()
                .unwrap_or_default();
            let mut button = json!({
                "tag": "button",
                "text": {
                    "tag": "plain_text",
                    "content": mask_sensitive(option.label.trim())
                },
                "type": if is_selected { "primary" } else { "default" },
                "behaviors": [{
                    "type": "callback",
                    "value": {
                        "__bridge_cb": true,
                        "action": action,
                        "scope": input.scope,
                        "operator": input.operator,
                        "run_id": input.run_id,
                        "request_id": input.request_id,
                        "question_index": question_index,
                        "option_index": option_index,
                        "submit": false,
                        "token": token,
                    }
                }]
            });
            if is_selected {
                button["icon"] = crate::icons::standard_icon("check_outlined", "white");
            } else if question.multi_select {
                button["icon"] = crate::icons::standard_icon("select_outlined", "blue");
            }
            elements.push(button);
            if let Some(description) = option
                .description
                .as_deref()
                .map(str::trim)
                .filter(|description| !description.is_empty())
            {
                elements.push(notation(mask_sensitive(description)));
            }
        }

        let needs_text = question.options.is_empty() || question.is_other;
        if needs_text {
            has_form_inputs = true;
            if question.options.is_empty() {
                has_text_question = true;
            }
            let header = question
                .header
                .as_deref()
                .map(str::trim)
                .filter(|header| !header.is_empty())
                .map(mask_sensitive);
            let label = if question.options.is_empty() {
                header.unwrap_or_else(|| {
                    larkline_i18n::tr!(
                        locale,
                        "cards.question.answer_label",
                        index = question_index + 1
                    )
                })
            } else {
                let header = header.unwrap_or_else(|| {
                    larkline_i18n::tr!(
                        locale,
                        "cards.question.question_label",
                        index = question_index + 1
                    )
                });
                larkline_i18n::tr!(locale, "cards.question.other_label", header = header)
            };
            let placeholder = locale.t(
                if question.options.is_empty() {
                    if question.is_secret {
                        "cards.question.placeholder_secret"
                    } else {
                        "cards.question.placeholder"
                    }
                } else {
                    "cards.question.placeholder_other"
                },
                &[],
            );
            form_elements.push(json!({
                "tag": "input",
                "name": format!("q_{question_index}"),
                "label": { "tag": "plain_text", "content": label },
                "placeholder": { "tag": "plain_text", "content": placeholder },
                "max_length": 1_000,
                "required": question.options.is_empty(),
            }));
        }
    }

    if has_form_inputs {
        form_elements.push(question_submit_button(input, true));
        elements.push(json!({
            "tag": "form",
            "name": "question_form",
            "elements": form_elements,
        }));
    } else {
        elements.push(question_submit_button(input, false));
    }

    elements.push(notation(larkline_i18n::tr!(
        locale,
        "cards.question.footer",
        minutes = input.timeout_minutes
    )));
    let summary = locale.t(
        if has_text_question {
            "cards.question.waiting_answer"
        } else {
            "cards.question.waiting_choice"
        },
        &[],
    );
    let header = crate::icons::header(heading, "helpdesk_outlined", "blue", "wathet");
    card_with_header(summary, header, elements)
}

/// The question card after an answer/timeout: status plus a compact Q/A log.
pub fn question_decided_card(
    locale: Localizer,
    status: &str,
    answers: &[(String, String)],
) -> Value {
    let status = mask_sensitive(status.trim());
    let header = crate::icons::header(status.clone(), "chat-done_outlined", "green", "green");
    let mut elements = Vec::new();
    for (question, answer) in answers {
        elements.push(notation(format!(
            "**{}**\n{}",
            mask_sensitive(question),
            mask_sensitive(answer)
        )));
    }
    let _ = locale;
    card_with_header(status, header, elements)
}

// ---------------------------------------------------------------------------
// /new session creation wizard cards
// ---------------------------------------------------------------------------

fn new_session_callback_value(
    action: &str,
    token: &str,
    scope: &str,
    operator: &str,
    request_id: &str,
) -> Value {
    json!({
        "__bridge_cb": true,
        "action": action,
        "scope": scope,
        "operator": operator,
        "request_id": request_id,
        "token": token,
    })
}

fn new_session_button(
    button: &NewSessionCardButton,
    scope: &str,
    operator: &str,
    request_id: &str,
) -> Value {
    let mut value = json!({
        "tag": "button",
        "text": { "tag": "plain_text", "content": mask_sensitive(&button.label) },
        "type": if button.selected { "primary" } else { "default" },
        "behaviors": [{
            "type": "callback",
            "value": new_session_callback_value(
                &button.action,
                &button.token,
                scope,
                operator,
                request_id,
            ),
        }],
    });
    if button.selected {
        value["icon"] = crate::icons::standard_icon("check_outlined", "white");
    }
    if button.disabled {
        value["disabled"] = json!(true);
    }
    value
}

fn new_session_button_column(
    button: &NewSessionCardButton,
    scope: &str,
    operator: &str,
    request_id: &str,
) -> Value {
    let mut elements = vec![new_session_button(button, scope, operator, request_id)];
    if let Some(note) = button
        .note
        .as_deref()
        .map(str::trim)
        .filter(|note| !note.is_empty())
    {
        elements.push(notation(mask_sensitive(note)));
    }
    json!({
        "tag": "column",
        "width": "weighted",
        "weight": 1,
        "vertical_align": "top",
        "elements": elements,
    })
}

fn push_new_session_buttons(
    elements: &mut Vec<Value>,
    buttons: &[NewSessionCardButton],
    scope: &str,
    operator: &str,
    request_id: &str,
) {
    for button in buttons {
        elements.push(new_session_button(button, scope, operator, request_id));
        if let Some(note) = button
            .note
            .as_deref()
            .map(str::trim)
            .filter(|note| !note.is_empty())
        {
            elements.push(notation(mask_sensitive(note)));
        }
    }
}

/// Lay out buttons in equal-width columns so long option lists stay compact.
/// Each row is its own `column_set`; the final odd button keeps its column
/// width instead of stretching across the full card.
fn push_new_session_button_grid(
    elements: &mut Vec<Value>,
    buttons: &[NewSessionCardButton],
    columns: usize,
    scope: &str,
    operator: &str,
    request_id: &str,
) {
    let columns = columns.max(1);
    for row in buttons.chunks(columns) {
        let columns: Vec<Value> = row
            .iter()
            .map(|button| new_session_button_column(button, scope, operator, request_id))
            .collect();
        elements.push(json!({
            "tag": "column_set",
            "flex_mode": "none",
            "columns": columns,
        }));
    }
}

fn new_session_card(summary: &str, header: Value, elements: Vec<Value>) -> Value {
    let mut card = json!({
        "schema": "2.0",
        "config": {
            "update_multi": true,
            "streaming_mode": false,
            "summary": { "content": summary }
        },
        "body": { "elements": elements }
    });
    card["header"] = header;
    card
}

/// Step 1 wizard card: group name, project selection/input and agent choice.
pub fn new_session_step1_card(input: &NewSessionStep1CardInput<'_>) -> Value {
    let locale = input.locale;
    let t = |key: &str| locale.t(key, &[]);
    let mut elements = Vec::new();
    if let Some(error) = input.error.map(str::trim).filter(|error| !error.is_empty()) {
        elements.push(json!({
            "tag": "markdown",
            "content": format!("<font color='red'>{}</font>", mask_sensitive(error)),
        }));
    }
    let mut current = t("cards.new_session.current_selection");
    match (
        input
            .selected_project
            .map(str::trim)
            .filter(|value| !value.is_empty()),
        input
            .selected_cwd
            .map(str::trim)
            .filter(|value| !value.is_empty()),
    ) {
        (Some(project), Some(cwd)) => {
            current.push_str(&format!(
                "{} `{project}` (`{cwd}`)",
                t("cards.field.project")
            ));
        }
        (Some(project), None) => {
            current.push_str(&format!("{} `{project}`", t("cards.field.project")));
        }
        (None, Some(cwd)) => current.push_str(&format!("{} `{cwd}`", t("cards.field.cwd"))),
        (None, None) => current.push_str(&t("cards.new_session.no_project_selected")),
    }
    if !input.group_name.trim().is_empty() {
        current.push_str(&format!(
            "{} `{}`",
            t("cards.new_session.current_group_name"),
            input.group_name.trim()
        ));
    }
    current.push_str(&format!(
        "{} `{}`。",
        t("cards.new_session.default_group_name"),
        input.group_name_placeholder
    ));
    elements.push(notation(mask_sensitive(&current)));
    if !input.projects.is_empty() {
        elements.push(json!({
            "tag": "markdown",
            "content": t("cards.new_session.saved_projects"),
        }));
        push_new_session_buttons(
            &mut elements,
            input.projects,
            input.scope,
            input.operator,
            input.request_id,
        );
    }
    elements.push(json!({
        "tag": "markdown",
        "content": "**Agent**",
    }));
    push_new_session_button_grid(
        &mut elements,
        input.agents,
        2,
        input.scope,
        input.operator,
        input.request_id,
    );
    let mut group_name_input = json!({
        "tag": "input",
        "name": "group_name",
        "label": { "tag": "plain_text", "content": t("cards.new_session.group_name_label") },
        "placeholder": { "tag": "plain_text", "content": input.group_name_placeholder },
        "max_length": 64,
        "required": false,
    });
    if !input.group_name.trim().is_empty() {
        group_name_input["default_value"] = json!(mask_sensitive(input.group_name.trim()));
    }
    let form_elements = vec![
        group_name_input,
        json!({
            "tag": "input",
            "name": "project",
            "label": { "tag": "plain_text", "content": t("cards.new_session.project_label") },
            "placeholder": { "tag": "plain_text", "content": t("cards.new_session.project_placeholder") },
            "max_length": 500,
            "required": false,
        }),
        json!({
            "tag": "input",
            "name": "project_name",
            "label": { "tag": "plain_text", "content": t("cards.new_session.project_name_label") },
            "placeholder": { "tag": "plain_text", "content": t("cards.new_session.project_name_placeholder") },
            "max_length": 64,
            "required": false,
        }),
        json!({
            "tag": "button",
            "name": larkline_contract::presentation::NEW_SESSION_FORM_NEXT_BUTTON,
            "text": { "tag": "plain_text", "content": t("cards.new_session.next") },
            "type": "primary",
            "icon": crate::icons::standard_icon("right_outlined", "white"),
            "form_action_type": "submit",
        }),
    ];
    elements.push(json!({
        "tag": "form",
        "name": "new_session_step1_form",
        "elements": form_elements,
    }));
    elements.push(json!({
        "tag": "button",
        "text": { "tag": "plain_text", "content": t("common.cancel") },
        "type": "danger",
        "icon": crate::icons::standard_icon("close_outlined", "white"),
        "behaviors": [{
            "type": "callback",
            "value": new_session_callback_value(
                input.cancel_action,
                input.cancel_token,
                input.scope,
                input.operator,
                input.request_id,
            ),
        }],
    }));
    elements.push(notation(t("cards.new_session.step1_footer")));
    let header = crate::icons::header(
        t("cards.new_session.step1_title"),
        "folder_outlined",
        "blue",
        "blue",
    );
    new_session_card(&t("cards.new_session.step1_summary"), header, elements)
}

/// Step 2 wizard card: capability options for the chosen agent/project plus a
/// summary and confirm/back/cancel actions.
pub fn new_session_step2_card(input: &NewSessionStep2CardInput<'_>) -> Value {
    let locale = input.locale;
    let t = |key: &str| locale.t(key, &[]);
    let mut elements = Vec::new();
    if let Some(error) = input.error.map(str::trim).filter(|error| !error.is_empty()) {
        elements.push(json!({
            "tag": "markdown",
            "content": format!("<font color='red'>{}</font>", mask_sensitive(error)),
        }));
    }
    elements.push(json!({
        "tag": "markdown",
        "content": mask_sensitive(input.summary),
    }));
    elements.push(json!({
        "tag": "markdown",
        "content": t("cards.new_session.models_heading"),
    }));
    push_new_session_buttons(
        &mut elements,
        input.models,
        input.scope,
        input.operator,
        input.request_id,
    );
    elements.push(json!({
        "tag": "markdown",
        "content": t("cards.new_session.efforts_heading"),
    }));
    if input.efforts.is_empty() {
        elements.push(notation(t("cards.new_session.no_efforts")));
    } else {
        push_new_session_buttons(
            &mut elements,
            input.efforts,
            input.scope,
            input.operator,
            input.request_id,
        );
    }
    elements.push(json!({
        "tag": "button",
        "text": { "tag": "plain_text", "content": t("cards.new_session.confirm") },
        "type": "primary",
        "icon": crate::icons::standard_icon("check_outlined", "white"),
        "behaviors": [{
            "type": "callback",
            "value": new_session_callback_value(
                input.confirm_action,
                input.confirm_token,
                input.scope,
                input.operator,
                input.request_id,
            ),
        }],
    }));
    elements.push(json!({
        "tag": "button",
        "text": { "tag": "plain_text", "content": t("cards.new_session.back") },
        "type": "default",
        "icon": crate::icons::standard_icon("left_outlined", "blue"),
        "behaviors": [{
            "type": "callback",
            "value": new_session_callback_value(
                input.back_action,
                input.back_token,
                input.scope,
                input.operator,
                input.request_id,
            ),
        }],
    }));
    elements.push(json!({
        "tag": "button",
        "text": { "tag": "plain_text", "content": t("common.cancel") },
        "type": "danger",
        "icon": crate::icons::standard_icon("close_outlined", "white"),
        "behaviors": [{
            "type": "callback",
            "value": new_session_callback_value(
                input.cancel_action,
                input.cancel_token,
                input.scope,
                input.operator,
                input.request_id,
            ),
        }],
    }));
    elements.push(notation(t("cards.new_session.step2_footer")));
    let header = crate::icons::header(
        t("cards.new_session.step2_title"),
        "setting_outlined",
        "blue",
        "blue",
    );
    new_session_card(&t("cards.new_session.step2_summary"), header, elements)
}

/// Creation failure card: no state was written, user can retry, go back or
/// cancel.
pub fn new_session_error_card(input: &NewSessionErrorCardInput<'_>) -> Value {
    let locale = input.locale;
    let t = |key: &str| locale.t(key, &[]);
    let mut elements = vec![
        json!({
            "tag": "markdown",
            "content": mask_sensitive(input.error.trim()),
        }),
        json!({
            "tag": "markdown",
            "content": t("cards.new_session.error_footer"),
            "text_size": "notation",
        }),
    ];
    let buttons = [
        (
            t("cards.new_session.retry"),
            "primary",
            input.retry_action,
            input.retry_token,
            "refresh_outlined",
            "white",
        ),
        (
            t("cards.new_session.back_to_edit"),
            "default",
            input.back_action,
            input.back_token,
            "left_outlined",
            "blue",
        ),
        (
            t("common.cancel"),
            "danger",
            input.cancel_action,
            input.cancel_token,
            "close_outlined",
            "white",
        ),
    ];
    for (label, button_type, action, token, icon_token, icon_color) in buttons {
        let label = label.as_str();
        elements.push(json!({
            "tag": "button",
            "text": { "tag": "plain_text", "content": label },
            "type": button_type,
            "icon": crate::icons::standard_icon(icon_token, icon_color),
            "behaviors": [{
                "type": "callback",
                "value": new_session_callback_value(
                    action,
                    token,
                    input.scope,
                    input.operator,
                    input.request_id,
                ),
            }],
        }));
    }
    let header = crate::icons::header(
        t("cards.new_session.error_title"),
        "warning_outlined",
        "red",
        "red",
    );
    new_session_card(&t("cards.new_session.error_summary"), header, elements)
}

fn new_session_summary_lines(input: &NewSessionSummaryCardInput<'_>) -> String {
    let locale = input.locale;
    [
        larkline_i18n::tr!(
            locale,
            "cards.new_session.summary.group_name",
            value = input.group_name
        ),
        larkline_i18n::tr!(
            locale,
            "cards.new_session.summary.group_id",
            value = input.chat_id
        ),
        larkline_i18n::tr!(
            locale,
            "cards.new_session.summary.project",
            value = input.project
        ),
        larkline_i18n::tr!(locale, "cards.new_session.summary.cwd", value = input.cwd),
        larkline_i18n::tr!(
            locale,
            "cards.new_session.summary.agent",
            value = input.agent
        ),
        larkline_i18n::tr!(
            locale,
            "cards.new_session.summary.model",
            value = input.model
        ),
        larkline_i18n::tr!(
            locale,
            "cards.new_session.summary.effort",
            value = input.effort
        ),
    ]
    .join("\n")
}

/// Result card shown in the source conversation after successful creation.
pub fn new_session_created_card(input: &NewSessionSummaryCardInput<'_>) -> Value {
    let locale = input.locale;
    let summary = locale.t("cards.new_session.created_title", &[]);
    let header = crate::icons::header(summary.clone(), "yes_outlined", "green", "green");
    new_session_card(
        &summary,
        header,
        vec![
            json!({
                "tag": "markdown",
                "content": larkline_i18n::tr!(
                    locale,
                    "cards.new_session.created_heading",
                    group = input.group_name
                ),
            }),
            notation(mask_sensitive(&new_session_summary_lines(input))),
            notation(locale.t("cards.new_session.created_footer", &[])),
        ],
    )
}

/// Terminal card shown when the group was created but persisting the
/// session settings failed (fully or partially). It intentionally has no
/// retry/back/confirm buttons: retrying would create a duplicate group.
pub fn new_session_committed_error_card(
    input: &NewSessionSummaryCardInput<'_>,
    error: &str,
) -> Value {
    let locale = input.locale;
    let summary = locale.t("cards.new_session.committed_error_title", &[]);
    let header = crate::icons::header(summary.clone(), "warning_outlined", "orange", "orange");
    new_session_card(
        &summary,
        header,
        vec![
            json!({
                "tag": "markdown",
                "content": larkline_i18n::tr!(
                    locale,
                    "cards.new_session.committed_error_heading",
                    group = input.group_name
                ),
            }),
            notation(mask_sensitive(&new_session_summary_lines(input))),
            json!({
                "tag": "markdown",
                "content": mask_sensitive(error.trim()),
            }),
            notation(locale.t("cards.new_session.committed_error_footer", &[])),
        ],
    )
}

/// Welcome card sent to the newly created group chat.
pub fn new_session_welcome_card(input: &NewSessionSummaryCardInput<'_>) -> Value {
    let locale = input.locale;
    let summary = larkline_i18n::tr!(
        locale,
        "cards.new_session.welcome_summary",
        group = input.group_name
    );
    let header = crate::icons::header(
        larkline_i18n::tr!(
            locale,
            "cards.new_session.welcome_heading",
            group = input.group_name
        ),
        "chat_outlined",
        "green",
        "green",
    );
    new_session_card(
        &summary,
        header,
        vec![
            notation(locale.t("cards.new_session.welcome_intro", &[])),
            json!({
                "tag": "markdown",
                "content": mask_sensitive(&new_session_summary_lines(input)),
            }),
            notation(locale.t("cards.new_session.welcome_footer", &[])),
        ],
    )
}

/// Result card shown after the wizard is cancelled.
pub fn new_session_cancelled_card(locale: Localizer, message: &str) -> Value {
    let summary = locale.t("cards.new_session.cancelled_title", &[]);
    let header = crate::icons::header(summary.clone(), "close_outlined", "grey", "grey");
    new_session_card(
        &summary,
        header,
        vec![
            json!({
                "tag": "markdown",
                "content": locale.t("cards.new_session.cancelled_body", &[]),
            }),
            notation(mask_sensitive(message.trim())),
        ],
    )
}

/// Make plain command output easier to scan inside a card: preserve existing
/// Markdown structure, code fences, headings and blank lines, while turning a
/// multi-line list of short status/usage lines into bullets.
fn command_body_markdown(body: &str) -> String {
    let trimmed = body.trim();
    if trimmed.contains('\n') {
        let mut in_code = false;
        let mut out = Vec::new();
        for line in trimmed.lines() {
            let line = line.trim_end();
            let stripped = line.trim_start();
            if stripped.starts_with("```") {
                in_code = !in_code;
                out.push(line.to_string());
                continue;
            }
            if in_code
                || stripped.is_empty()
                || stripped.starts_with("- ")
                || stripped.starts_with("* ")
                || stripped.starts_with("+ ")
                || stripped.starts_with("• ")
                || stripped.starts_with("#")
                || stripped.starts_with(">")
                || stripped.starts_with('|')
                || stripped.chars().next().is_some_and(|c| c.is_ascii_digit())
                    && stripped.contains(". ")
                || line.starts_with(' ')
                || line.starts_with('\t')
            {
                out.push(line.to_string());
            } else if stripped.chars().count() <= 220
                && (stripped.contains(": ") || stripped.contains("：") || stripped.contains('='))
            {
                out.push(format!("- {stripped}"));
            } else {
                out.push(line.to_string());
            }
        }
        return out.join("\n");
    }
    trimmed.to_string()
}

/// Ordinary command result card: a small command label followed by the
/// formatted response body. No callbacks or destructive controls are added.
pub fn command_card(input: &CommandCardInput<'_>) -> Value {
    let command = mask_sensitive(input.command.trim());
    let title = if input.title.trim().is_empty() {
        format!("Larkline · {command}")
    } else {
        mask_sensitive(input.title.trim())
    };
    let body = command_body_markdown(&mask_sensitive(input.body));
    let mut elements = vec![notation(format!("Larkline · `{command}`"))];
    elements.push(json!({
        "tag": "markdown",
        "content": body
    }));
    let icon_token = input.icon_token.trim();
    let icon_token = if icon_token.is_empty() {
        "command_outlined"
    } else {
        icon_token
    };
    let header = crate::icons::header(title.clone(), icon_token, "blue", "wathet");
    card_with_header(title, header, elements)
}

/// Split a command result into sequential cards when it exceeds the card
/// budget. The command label appears on the first card; continuation cards
/// carry the remaining body in order.
pub fn command_cards(input: &CommandCardInput<'_>) -> Vec<Value> {
    crate::card_split::split_or_keep(command_card(input), CARD_MAX_BYTES)
}

/// `/help` command reference: compact grouped entries inside collapsible
/// CardKit 2.0 panels. No callback buttons are needed.
pub fn help_card(input: &HelpCardInput) -> Value {
    let mut elements = vec![json!({
        "tag": "markdown",
        "content": mask_sensitive(&input.subtitle),
    })];
    for section in &input.sections {
        let title = mask_sensitive(&section.title);
        let mut lines = Vec::new();
        for entry in &section.entries {
            let usage = if entry.usage.trim().is_empty() {
                String::new()
            } else {
                format!(" `{}`", entry.usage.trim())
            };
            lines.push(format!(
                "- **`{}`**{} — {}",
                entry.command.trim(),
                usage,
                entry.description.trim()
            ));
        }
        elements.push(json!({
            "tag": "collapsible_panel",
            "expanded": section.expanded,
            "header": {
                "title": {
                    "tag": "plain_text",
                    "content": title
                },
                "icon": crate::icons::panel_icon(
                    &section.icon,
                    crate::icons::help_section_icon_color(&section.icon)
                ),
                "icon_position": "left"
            },
            "elements": [{
                "tag": "markdown",
                "content": mask_sensitive(&lines.join("\n"))
            }]
        }));
    }
    if !input.notes.is_empty() {
        let notes = input
            .notes
            .iter()
            .map(|note| format!("• {}", note.trim()))
            .collect::<Vec<_>>()
            .join("\n");
        elements.push(notation(mask_sensitive(&notes)));
    }
    let summary = larkline_i18n::tr!(
        input.locale,
        "cards.help.summary",
        title = mask_sensitive(&input.title)
    );
    let header = crate::icons::header(
        mask_sensitive(&input.title),
        "helpdesk_outlined",
        "blue",
        "blue",
    );
    card_with_header(summary, header, elements)
}

pub fn panel_card(input: &PanelCardInput<'_>) -> Value {
    let content = mask_sensitive(input.markdown);
    let mut elements = vec![json!({
        "tag": "markdown",
        "content": content,
    })];
    for button in input.buttons {
        let mut value = json!({
            "tag": "button",
            "text": { "tag": "plain_text", "content": mask_sensitive(&button.label) },
            "type": if button.kind.is_empty() { "default" } else { button.kind.as_str() },
            "behaviors": [{
                "type": "callback",
                "value": button.value.clone(),
            }],
        });
        if button.disabled {
            value["disabled"] = json!(true);
        }
        elements.push(value);
    }
    let summary = mask_sensitive(input.title);
    let header = crate::icons::header(summary.clone(), "doc_outlined", "blue", "wathet");
    card_with_header(summary, header, elements)
}

/// Split a panel into sequential cards when its markdown exceeds the card
/// budget.
pub fn panel_cards(input: &PanelCardInput<'_>) -> Vec<Value> {
    crate::card_split::split_or_keep(panel_card(input), CARD_MAX_BYTES)
}

/// CardKit JSON renderer adapter implementing the core `CardRenderer` port.
#[derive(Debug, Default, Clone, Copy)]
pub struct LarkCardRenderer;

impl larkline_contract::ports::cards::CardRenderer for LarkCardRenderer {
    fn render_conversation_card(
        &self,
        view: &ConversationView,
        options: &CardRenderOptions,
    ) -> RenderedCard {
        crate::view_model::render_conversation_card(view, options)
    }

    fn render_markdown_card(
        &self,
        view: &ConversationView,
        options: &CardRenderOptions,
    ) -> RenderedCard {
        crate::view_model::render_markdown_card(view, options)
    }

    fn render_conversation_cards(
        &self,
        view: &ConversationView,
        options: &CardRenderOptions,
    ) -> Vec<RenderedCard> {
        crate::view_model::render_conversation_cards(view, options)
    }

    fn render_markdown_cards(
        &self,
        view: &ConversationView,
        options: &CardRenderOptions,
    ) -> Vec<RenderedCard> {
        crate::view_model::render_markdown_cards(view, options)
    }

    fn permission_card(&self, input: &PermissionCardInput<'_>) -> RenderedCard {
        into_rendered_card(permission_card(input))
    }

    fn permission_decided_card(
        &self,
        locale: Localizer,
        title: &str,
        status: &str,
    ) -> RenderedCard {
        into_rendered_card(permission_decided_card(locale, title, status))
    }

    fn question_card(&self, input: &QuestionCardInput<'_>) -> RenderedCard {
        into_rendered_card(question_card(input))
    }

    fn question_decided_card(
        &self,
        locale: Localizer,
        status: &str,
        answers: &[(String, String)],
    ) -> RenderedCard {
        into_rendered_card(question_decided_card(locale, status, answers))
    }

    fn new_session_step1_card(&self, input: &NewSessionStep1CardInput<'_>) -> RenderedCard {
        into_rendered_card(new_session_step1_card(input))
    }

    fn new_session_step2_card(&self, input: &NewSessionStep2CardInput<'_>) -> RenderedCard {
        into_rendered_card(new_session_step2_card(input))
    }

    fn new_session_error_card(&self, input: &NewSessionErrorCardInput<'_>) -> RenderedCard {
        into_rendered_card(new_session_error_card(input))
    }

    fn new_session_created_card(&self, input: &NewSessionSummaryCardInput<'_>) -> RenderedCard {
        into_rendered_card(new_session_created_card(input))
    }

    fn new_session_committed_error_card(
        &self,
        input: &NewSessionSummaryCardInput<'_>,
        error: &str,
    ) -> RenderedCard {
        into_rendered_card(new_session_committed_error_card(input, error))
    }

    fn new_session_welcome_card(&self, input: &NewSessionSummaryCardInput<'_>) -> RenderedCard {
        into_rendered_card(new_session_welcome_card(input))
    }

    fn new_session_cancelled_card(&self, locale: Localizer, message: &str) -> RenderedCard {
        into_rendered_card(new_session_cancelled_card(locale, message))
    }

    fn panel_card(&self, input: &PanelCardInput<'_>) -> RenderedCard {
        into_rendered_card(panel_card(input))
    }

    fn split_card(&self, card: &RenderedCard) -> Vec<RenderedCard> {
        crate::card_split::split_or_keep(card.as_value().clone(), CARD_MAX_BYTES)
            .into_iter()
            .map(into_rendered_card)
            .collect()
    }

    fn command_card(&self, input: &CommandCardInput<'_>) -> RenderedCard {
        into_rendered_card(command_card(input))
    }

    fn command_cards(&self, input: &CommandCardInput<'_>) -> Vec<RenderedCard> {
        command_cards(input)
            .into_iter()
            .map(into_rendered_card)
            .collect()
    }

    fn help_card(&self, input: &HelpCardInput) -> RenderedCard {
        into_rendered_card(help_card(input))
    }
}

#[cfg(test)]
mod tests;
