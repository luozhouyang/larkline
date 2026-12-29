//! CardKit 2.0 builders for the unified interaction and `/new` cards.
//!
//! The run card renderer lives in [`crate::view_model`]; this module owns the
//! remaining semantic cards required by the core `CardRenderer` port:
//! unified permission/question prompts and the `/new` session wizard/result
//! cards.

use larkline_contract::model::view_model::ConversationView;
use larkline_contract::presentation::cards::{
    CardRenderOptions, CommandCardInput, HelpCardInput, NewSessionCardButton,
    NewSessionErrorCardInput, NewSessionStep1CardInput, NewSessionStep2CardInput,
    NewSessionSummaryCardInput, PanelCardInput, PermissionCardInput, PermissionCardOption,
    QuestionCardInput,
};
use larkline_contract::presentation::permission_option_label;
use larkline_i18n::{DisplayLocale, translate_text};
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
    Some(json!({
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
    }))
}

/// A unified permission request as an interactive card.
pub fn permission_card(input: &PermissionCardInput<'_>) -> Value {
    let locale = input.locale;
    let title = truncate_chars(&mask_sensitive(input.tool_title.trim()), 200);
    let mut elements = vec![json!({
        "tag": "markdown",
        "content": translate_text(locale, &format!("🔐 **需要授权：{title}**")),
    })];
    if let Some(kind) = input
        .tool_kind
        .map(str::trim)
        .filter(|kind| !kind.is_empty())
    {
        elements.push(notation(translate_text(
            locale,
            &format!("工具类型：{}", mask_sensitive(kind)),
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
        elements.push(notation(translate_text(
            locale,
            &format!("预览超过 {PERMISSION_PREVIEW_MAX_CHARS} 字符，已截断显示。"),
        )));
    }

    for option in input.options {
        if let Some(button) = permission_option_button(input, option) {
            elements.push(button);
        }
    }

    elements.push(notation(translate_text(
        locale,
        &format!(
            "仅发起本次任务的人或管理员可以操作；{} 分钟内未处理将自动拒绝。",
            input.timeout_minutes
        ),
    )));
    card_value(
        translate_text(locale, &format!("等待授权：{title}")),
        elements,
    )
}

/// The unified permission card after a decision: result and actor, no buttons.
pub fn permission_decided_card(locale: DisplayLocale, tool_title: &str, status: &str) -> Value {
    let title = truncate_chars(&mask_sensitive(tool_title.trim()), 200);
    card_value(
        translate_text(locale, "授权已处理"),
        vec![
            json!({
                "tag": "markdown",
                "content": format!("🔐 **{title}**"),
            }),
            json!({
                "tag": "markdown",
                "content": translate_text(locale, &mask_sensitive(status)),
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
        "text": { "tag": "plain_text", "content": translate_text(input.locale, "提交回答") },
        "type": "primary",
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
        translate_text(locale, "需要你的选择或回答")
    } else {
        mask_sensitive(input.title.trim())
    };
    let mut elements = vec![json!({
        "tag": "markdown",
        "content": format!("🙋 **{heading}**"),
    })];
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
            let prefix = if is_selected {
                "✅ "
            } else if question.multi_select {
                "◻️ "
            } else {
                ""
            };
            elements.push(json!({
                "tag": "button",
                "text": {
                    "tag": "plain_text",
                    "content": format!("{prefix}{}", mask_sensitive(option.label.trim()))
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
            }));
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
                    translate_text(locale, &format!("问题 {} 的回答", question_index + 1))
                })
            } else {
                format!(
                    "{}（其他回答，可选）",
                    header.unwrap_or_else(|| {
                        translate_text(locale, &format!("问题 {}", question_index + 1))
                    })
                )
            };
            let label = translate_text(locale, &label);
            let placeholder = translate_text(
                locale,
                if question.options.is_empty() {
                    if question.is_secret {
                        "输入你的回答（保密）"
                    } else {
                        "输入你的回答"
                    }
                } else {
                    "也可以输入其他回答"
                },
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

    elements.push(notation(translate_text(
        locale,
        &format!(
            "仅发起本次任务的用户可以操作；{} 分钟内未回答将自动拒绝。选择选项后点「提交回答」生效；其他回答可填在输入框。",
            input.timeout_minutes
        ),
    )));
    card_value(
        translate_text(
            locale,
            if has_text_question {
                "等待你的回答"
            } else {
                "等待你的选择"
            },
        ),
        elements,
    )
}

/// The question card after an answer/timeout: status plus a compact Q/A log.
pub fn question_decided_card(
    locale: DisplayLocale,
    status: &str,
    answers: &[(String, String)],
) -> Value {
    let status = translate_text(locale, &mask_sensitive(status.trim()));
    let mut elements = vec![json!({
        "tag": "markdown",
        "content": format!("🙋 **{status}**"),
    })];
    for (question, answer) in answers {
        elements.push(notation(format!(
            "**{}**\n{}",
            mask_sensitive(question),
            mask_sensitive(answer)
        )));
    }
    card_value(status, elements)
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
    locale: DisplayLocale,
) -> Value {
    let label = translate_text(locale, &mask_sensitive(&button.label));
    let label = if button.selected {
        format!("✅ {label}")
    } else {
        label
    };
    let mut value = json!({
        "tag": "button",
        "text": { "tag": "plain_text", "content": label },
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
    if button.disabled {
        value["disabled"] = json!(true);
    }
    value
}

fn push_new_session_buttons(
    elements: &mut Vec<Value>,
    buttons: &[NewSessionCardButton],
    scope: &str,
    operator: &str,
    request_id: &str,
    locale: DisplayLocale,
) {
    for button in buttons {
        elements.push(new_session_button(
            button, scope, operator, request_id, locale,
        ));
        if let Some(note) = button
            .note
            .as_deref()
            .map(str::trim)
            .filter(|note| !note.is_empty())
        {
            elements.push(notation(translate_text(locale, &mask_sensitive(note))));
        }
    }
}

fn new_session_card(summary: &str, elements: Vec<Value>) -> Value {
    json!({
        "schema": "2.0",
        "config": {
            "update_multi": true,
            "streaming_mode": false,
            "summary": { "content": summary }
        },
        "body": { "elements": elements }
    })
}

/// Step 1 wizard card: group name, project selection/input and agent choice.
pub fn new_session_step1_card(input: &NewSessionStep1CardInput<'_>) -> Value {
    let locale = input.locale;
    let l = |s: &str| translate_text(locale, s);
    let mut elements = vec![json!({
        "tag": "markdown",
        "content": l("🆕 **新建会话 · 第 1 步：项目与 Agent**"),
    })];
    if let Some(error) = input.error.map(str::trim).filter(|error| !error.is_empty()) {
        elements.push(json!({
            "tag": "markdown",
            "content": format!("⚠️ {}", mask_sensitive(error)),
        }));
    }
    let mut current = l("当前选择：");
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
            current.push_str(&format!("{} `{project}` (`{cwd}`)", l("项目")));
        }
        (Some(project), None) => current.push_str(&format!("{} `{project}`", l("项目"))),
        (None, Some(cwd)) => current.push_str(&format!("{} `{cwd}`", l("工作目录"))),
        (None, None) => current.push_str(&l("尚未选择项目")),
    }
    if !input.group_name.trim().is_empty() {
        current.push_str(&format!(
            "{} `{}`",
            l("；当前群名"),
            input.group_name.trim()
        ));
    }
    current.push_str(&format!(
        "{} `{}`。",
        l("；默认群名"),
        input.group_name_placeholder
    ));
    elements.push(notation(mask_sensitive(&current)));
    if !input.projects.is_empty() {
        elements.push(json!({
            "tag": "markdown",
            "content": l("**已保存项目**"),
        }));
        push_new_session_buttons(
            &mut elements,
            input.projects,
            input.scope,
            input.operator,
            input.request_id,
            locale,
        );
    }
    elements.push(json!({
        "tag": "markdown",
        "content": "**Agent**",
    }));
    push_new_session_buttons(
        &mut elements,
        input.agents,
        input.scope,
        input.operator,
        input.request_id,
        locale,
    );
    let mut group_name_input = json!({
        "tag": "input",
        "name": "group_name",
        "label": { "tag": "plain_text", "content": l("群名（可选）") },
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
            "label": { "tag": "plain_text", "content": l("项目（已保存项目名或绝对路径，留空沿用当前选择）") },
            "placeholder": { "tag": "plain_text", "content": l("输入项目名或 /absolute/path（支持 ~/...）") },
            "max_length": 500,
            "required": false,
        }),
        json!({
            "tag": "input",
            "name": "project_name",
            "label": { "tag": "plain_text", "content": l("保存为项目名（可选，仅自定义路径）") },
            "placeholder": { "tag": "plain_text", "content": l("留空则使用默认项目名规则") },
            "max_length": 64,
            "required": false,
        }),
        json!({
            "tag": "button",
            "name": larkline_contract::presentation::NEW_SESSION_FORM_NEXT_BUTTON,
            "text": { "tag": "plain_text", "content": l("下一步 →") },
            "type": "primary",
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
        "text": { "tag": "plain_text", "content": l("取消") },
        "type": "danger",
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
    elements.push(notation(l(
        "仅发起本次会话创建的用户可以操作；项目路径需为可访问的绝对路径或 `~/子路径`。",
    )));
    new_session_card(&l("新建会话 · 第 1 步"), elements)
}

/// Step 2 wizard card: capability options for the chosen agent/project plus a
/// summary and confirm/back/cancel actions.
pub fn new_session_step2_card(input: &NewSessionStep2CardInput<'_>) -> Value {
    let locale = input.locale;
    let l = |s: &str| translate_text(locale, s);
    let mut elements = vec![json!({
        "tag": "markdown",
        "content": l("🆕 **新建会话 · 第 2 步：模型与思考强度**"),
    })];
    if let Some(error) = input.error.map(str::trim).filter(|error| !error.is_empty()) {
        elements.push(json!({
            "tag": "markdown",
            "content": format!("⚠️ {}", mask_sensitive(error)),
        }));
    }
    elements.push(json!({
        "tag": "markdown",
        "content": translate_text(locale, &mask_sensitive(input.summary)),
    }));
    elements.push(json!({
        "tag": "markdown",
        "content": l("**模型**"),
    }));
    push_new_session_buttons(
        &mut elements,
        input.models,
        input.scope,
        input.operator,
        input.request_id,
        locale,
    );
    elements.push(json!({
        "tag": "markdown",
        "content": l("**思考强度**"),
    }));
    if input.efforts.is_empty() {
        elements.push(notation(l("该 Agent 暂无可选思考强度，使用默认。")));
    } else {
        push_new_session_buttons(
            &mut elements,
            input.efforts,
            input.scope,
            input.operator,
            input.request_id,
            locale,
        );
    }
    elements.push(json!({
        "tag": "button",
        "text": { "tag": "plain_text", "content": l("✅ 确认创建") },
        "type": "primary",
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
        "text": { "tag": "plain_text", "content": l("⬅️ 上一步") },
        "type": "default",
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
        "text": { "tag": "plain_text", "content": l("取消") },
        "type": "danger",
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
    elements.push(notation(l(
        "仅发起本次会话创建的用户可以操作；确认后将在飞书创建新群并写入会话设置。",
    )));
    new_session_card(&l("新建会话 · 第 2 步"), elements)
}

/// Creation failure card: no state was written, user can retry, go back or
/// cancel.
pub fn new_session_error_card(input: &NewSessionErrorCardInput<'_>) -> Value {
    let locale = input.locale;
    let l = |s: &str| translate_text(locale, s);
    let mut elements = vec![
        json!({
            "tag": "markdown",
            "content": l("❌ **创建会话失败**"),
        }),
        json!({
            "tag": "markdown",
            "content": mask_sensitive(input.error.trim()),
        }),
        json!({
            "tag": "markdown",
            "content": l("未创建群聊，也未写入任何会话设置。可重试、返回修改或取消本次创建。"),
            "text_size": "notation",
        }),
    ];
    let buttons = [
        (
            l("🔄 重试"),
            "primary",
            input.retry_action,
            input.retry_token,
        ),
        (
            l("⬅️ 返回修改"),
            "default",
            input.back_action,
            input.back_token,
        ),
        (l("取消"), "danger", input.cancel_action, input.cancel_token),
    ];
    for (label, button_type, action, token) in buttons {
        let label = label.as_str();
        elements.push(json!({
            "tag": "button",
            "text": { "tag": "plain_text", "content": label },
            "type": button_type,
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
    new_session_card(&l("创建会话失败"), elements)
}

fn new_session_summary_lines(input: &NewSessionSummaryCardInput<'_>) -> String {
    let locale = input.locale;
    format!(
        "- {}：**{}**\n- {}：`{}`\n- {}：{}\n- {}：`{}`\n- Agent：{}\n- {}：{}\n- {}：{}",
        translate_text(locale, "群名"),
        input.group_name,
        translate_text(locale, "群 ID"),
        input.chat_id,
        translate_text(locale, "项目"),
        input.project,
        translate_text(locale, "工作目录"),
        input.cwd,
        input.agent,
        translate_text(locale, "模型"),
        input.model,
        translate_text(locale, "思考强度"),
        input.effort,
    )
}

/// Result card shown in the source conversation after successful creation.
pub fn new_session_created_card(input: &NewSessionSummaryCardInput<'_>) -> Value {
    let locale = input.locale;
    let l = |s: &str| translate_text(locale, s);
    new_session_card(
        &l("会话已创建"),
        vec![
            json!({
                "tag": "markdown",
                "content": format!(
                    "✅ **{}：{}**",
                    l("会话已创建"),
                    input.group_name
                ),
            }),
            notation(mask_sensitive(&new_session_summary_lines(input))),
            notation(l(
                "已写入会话的项目、Agent、模型与思考强度设置；请到新群继续对话。",
            )),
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
    let l = |s: &str| translate_text(locale, s);
    new_session_card(
        &l("群聊已创建，会话设置保存失败"),
        vec![
            json!({
                "tag": "markdown",
                "content": format!(
                    "⚠️ **{}：{}**",
                    l("群聊已创建，但会话设置保存失败"),
                    input.group_name
                ),
            }),
            notation(mask_sensitive(&new_session_summary_lines(input))),
            json!({
                "tag": "markdown",
                "content": mask_sensitive(error.trim()),
            }),
            notation(l(
                "群聊已创建，不可重试创建。请在群聊内使用 `/session` 手动配置，或修复存储权限后重新配置。",
            )),
        ],
    )
}

/// Welcome card sent to the newly created group chat.
pub fn new_session_welcome_card(input: &NewSessionSummaryCardInput<'_>) -> Value {
    let locale = input.locale;
    let l = |s: &str| translate_text(locale, s);
    new_session_card(
        &format!("{}: {}", l("新会话已就绪"), input.group_name),
        vec![
            json!({
                "tag": "markdown",
                "content": format!("👋 **{}「{}」**", l("欢迎使用新会话"), input.group_name),
            }),
            notation(l("直接在本群发送消息即可开始对话，已自动应用以下设置：")),
            json!({
                "tag": "markdown",
                "content": mask_sensitive(&new_session_summary_lines(input)),
            }),
            notation(l(
                "常用命令：`/clear` 清空上下文 · `/session show` 查看当前设置 · `/help` 查看全部命令。",
            )),
        ],
    )
}

/// Result card shown after the wizard is cancelled.
pub fn new_session_cancelled_card(locale: DisplayLocale, message: &str) -> Value {
    new_session_card(
        &translate_text(locale, "已取消创建会话"),
        vec![
            json!({
                "tag": "markdown",
                "content": translate_text(locale, "已取消创建会话。"),
            }),
            notation(mask_sensitive(&translate_text(locale, message.trim()))),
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
    let truncated = body.chars().count() > 12_000;
    let body = if truncated {
        format!("{}…", body.chars().take(12_000).collect::<String>())
    } else {
        body
    };
    let mut elements = vec![notation(format!("Larkline · `{command}`"))];
    elements.push(json!({
        "tag": "markdown",
        "content": body
    }));
    if truncated {
        elements.push(notation(translate_text(
            input.locale,
            "输出较长，卡片显示已截断。",
        )));
    }
    card_value(title, elements)
}

/// `/help` command reference: compact grouped entries inside collapsible
/// CardKit 2.0 panels. No callback buttons are needed.
pub fn help_card(input: &HelpCardInput) -> Value {
    let mut elements = vec![json!({
        "tag": "markdown",
        "content": format!(
            "📖 **{}**\n{}",
            mask_sensitive(&input.title),
            mask_sensitive(&input.subtitle)
        ),
    })];
    for section in &input.sections {
        let title = format!("{} {}", section.icon, section.title);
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
                    "content": mask_sensitive(&title)
                }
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
    card_value(
        translate_text(
            input.locale,
            &format!("命令帮助：{}", mask_sensitive(&input.title)),
        ),
        elements,
    )
}

pub fn panel_card(input: &PanelCardInput<'_>) -> Value {
    let content = truncate_chars(&mask_sensitive(input.markdown), 12_000);
    let mut elements = vec![json!({
        "tag": "markdown",
        "content": content,
    })];
    for button in input.buttons {
        let mut value = json!({
            "tag": "button",
            "text": { "tag": "plain_text", "content": translate_text(input.locale, &mask_sensitive(&button.label)) },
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
    card_value(
        translate_text(input.locale, &mask_sensitive(input.title)),
        elements,
    )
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

    fn permission_card(&self, input: &PermissionCardInput<'_>) -> RenderedCard {
        into_rendered_card(permission_card(input))
    }

    fn permission_decided_card(
        &self,
        locale: DisplayLocale,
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
        locale: DisplayLocale,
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

    fn new_session_cancelled_card(&self, locale: DisplayLocale, message: &str) -> RenderedCard {
        into_rendered_card(new_session_cancelled_card(locale, message))
    }

    fn panel_card(&self, input: &PanelCardInput<'_>) -> RenderedCard {
        into_rendered_card(panel_card(input))
    }

    fn command_card(&self, input: &CommandCardInput<'_>) -> RenderedCard {
        into_rendered_card(command_card(input))
    }

    fn help_card(&self, input: &HelpCardInput) -> RenderedCard {
        into_rendered_card(help_card(input))
    }
}

#[cfg(test)]
mod tests;
