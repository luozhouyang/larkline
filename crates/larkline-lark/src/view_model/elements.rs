//! CardKit element constructors, status labels, and text helpers.

use larkline_contract::model::view_model::ConversationStatus;
use larkline_i18n::Localizer;
use larkline_kernel::domain::MessageRole;
use serde_json::{Value, json};

use super::{CARD_TRUNCATION_KEY, SECTION_TRUNCATION_KEY};

pub(super) fn markdown(content: impl Into<String>) -> Value {
    json!({ "tag": "markdown", "content": content.into() })
}

pub(super) fn markdown_with_icon(
    content: impl Into<String>,
    icon_token: &str,
    icon_color: &str,
) -> Value {
    let mut element = markdown(content);
    element["icon"] = crate::icons::standard_icon(icon_token, icon_color);
    element
}

pub(super) fn collapsible_panel(
    title: impl Into<String>,
    icon_token: &str,
    icon_color: &str,
    expanded: bool,
    elements: Vec<Value>,
) -> Value {
    json!({
        "tag": "collapsible_panel",
        "expanded": expanded,
        "header": {
            "title": {
                "tag": "plain_text",
                "content": title.into()
            },
            "icon": crate::icons::panel_icon(icon_token, icon_color),
            "icon_position": "left"
        },
        "elements": elements
    })
}

pub(super) fn notation(content: impl Into<String>) -> Value {
    json!({
        "tag": "markdown",
        "content": content.into(),
        "text_size": "notation"
    })
}

pub(super) fn stop_button(value: Value, locale: Localizer) -> Value {
    json!({
        "tag": "button",
        "text": { "tag": "plain_text", "content": locale.t("card.stop", &[]) },
        "type": "danger",
        "icon": crate::icons::standard_icon("stop_outlined", "white"),
        "behaviors": [{ "type": "callback", "value": value }]
    })
}

pub(super) fn empty_state_text(status: ConversationStatus, locale: Localizer) -> String {
    let key = match status {
        ConversationStatus::Running => "lark.empty.waiting_model",
        ConversationStatus::WaitingForInteraction => "lark.empty.waiting_interaction",
        ConversationStatus::Completed => "lark.empty.completed_no_output",
        ConversationStatus::Failed => "lark.empty.failed_no_output",
        ConversationStatus::Cancelled => "lark.empty.cancelled_no_output",
        ConversationStatus::Idle => "lark.empty.idle",
    };
    locale.t(key, &[])
}

pub(super) fn streaming_state_text(status: ConversationStatus, locale: Localizer) -> String {
    let key = match status {
        ConversationStatus::WaitingForInteraction => "lark.empty.waiting_interaction",
        _ => "lark.streaming.generating",
    };
    locale.t(key, &[])
}

pub(super) fn terminal_state_text(status: ConversationStatus, locale: Localizer) -> String {
    let key = match status {
        ConversationStatus::Completed => "card.metadata.completed",
        ConversationStatus::Failed => "lark.terminal.failed",
        ConversationStatus::Cancelled => "card.metadata.cancelled",
        _ => return String::new(),
    };
    locale.t(key, &[])
}

pub(super) fn with_role(role: MessageRole, content: &str, locale: Localizer) -> String {
    match role {
        MessageRole::Assistant => content.to_string(),
        MessageRole::User => format!("{}\n{content}", locale.t("lark.role.user", &[])),
        MessageRole::System => format!("{}\n{content}", locale.t("lark.role.system", &[])),
        MessageRole::Tool => format!("{}\n{content}", locale.t("lark.role.tool", &[])),
    }
}

pub(super) fn single_line(value: &str, max_chars: usize) -> String {
    let collapsed = value.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= max_chars {
        collapsed
    } else {
        let mut out: String = collapsed.chars().take(max_chars).collect();
        out.push('…');
        out
    }
}

pub(super) fn truncate_chars(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        value.to_string()
    } else {
        let mut out: String = value.chars().take(max_chars).collect();
        out.push('…');
        out
    }
}

pub(super) fn truncate_section(value: &str, max_chars: usize, locale: Localizer) -> String {
    if value.chars().count() <= max_chars {
        value.to_string()
    } else {
        let suffix = locale.t(SECTION_TRUNCATION_KEY, &[]);
        let suffix_len = suffix.chars().count();
        let keep = max_chars.saturating_sub(suffix_len);
        let mut out: String = value.chars().take(keep).collect();
        out.push_str(&suffix);
        out
    }
}

pub(super) fn json_len(value: &Value) -> usize {
    serde_json::to_vec(value)
        .map(|bytes| bytes.len())
        .unwrap_or(usize::MAX)
}

/// Shrink markdown elements until the serialized card fits `cap`.
///
/// Plain markdown elements (answer blocks) are preferred; notation blocks
/// (such as a pathological terminal notice) are only shrunk when nothing else
/// remains. Buttons and note elements are never candidates.
pub(super) fn trim_answer_text(value: Value, cap: usize, locale: Localizer) -> Value {
    let suffix = locale.t(CARD_TRUNCATION_KEY, &[]);
    let mut value = value;
    for _ in 0..128 {
        let len = json_len(&value);
        if len <= cap {
            return value;
        }
        let Some(elements) = value["body"]["elements"].as_array_mut() else {
            return value;
        };
        let mut best: Option<usize> = None;
        let mut best_chars = 0;
        let mut fallback: Option<(usize, usize)> = None;
        for (index, element) in elements.iter().enumerate() {
            if element["tag"] != "markdown" {
                continue;
            }
            let chars = element["content"]
                .as_str()
                .map(|content| content.chars().count())
                .unwrap_or(0);
            if chars == 0 {
                continue;
            }
            if element.get("text_size").is_none() {
                if chars > best_chars {
                    best_chars = chars;
                    best = Some(index);
                }
            } else if fallback.is_none_or(|(_, fallback_chars)| chars > fallback_chars) {
                fallback = Some((index, chars));
            }
        }
        let (index, best_chars) = match best {
            Some(index) => (index, best_chars),
            None => match fallback {
                Some((index, chars)) => (index, chars),
                None => return value,
            },
        };
        if best_chars == 0 {
            return value;
        }
        let overflow = len.saturating_sub(cap);
        let already_suffixed = elements[index]["content"]
            .as_str()
            .is_some_and(|content| content.ends_with(&suffix));
        let reserve = if already_suffixed { 0 } else { suffix.len() };
        let drop_chars = ((overflow + reserve) / 3).max(1) + 1;
        let content = elements[index]["content"].as_str().unwrap_or_default();
        let body = content.strip_suffix(&suffix).unwrap_or(content);
        let keep = body.chars().count().saturating_sub(drop_chars);
        let mut next: String = body.chars().take(keep).collect();
        next.push_str(&suffix);
        elements[index]["content"] = Value::String(next);
    }
    value
}
