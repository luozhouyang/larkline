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

#[derive(Clone)]
struct TrimCandidate {
    pointer: String,
    bytes: usize,
    tier: u8,
}

fn collect_trim_candidates(value: &Value, suffix: &str, out: &mut Vec<TrimCandidate>) {
    let Some(elements) = value.pointer("/body/elements").and_then(Value::as_array) else {
        return;
    };
    for index in 0..elements.len() {
        collect_element_candidates(value, &format!("/body/elements/{index}"), suffix, out);
    }
}

fn collect_element_candidates(
    value: &Value,
    pointer: &str,
    suffix: &str,
    out: &mut Vec<TrimCandidate>,
) {
    let Some(element) = value.pointer(pointer) else {
        return;
    };
    if element.get("tag").and_then(Value::as_str) == Some("markdown") {
        let content = element
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let bytes = content.len();
        if bytes > 0 {
            let notation = element.get("text_size").is_some();
            // Tier 0: content markdown longer than `suffix` (shrink with suffix).
            // Tier 1: notation markdown longer than `suffix` (shrink with suffix).
            // Tier 2: content markdown <= `suffix` (shrink to empty, never inflate).
            // Tier 3: notation markdown <= `suffix` (shrink to empty, never inflate).
            let tier = if bytes > suffix.len() && content != suffix {
                u8::from(notation)
            } else {
                2 + u8::from(notation)
            };
            out.push(TrimCandidate {
                pointer: pointer.to_owned(),
                bytes,
                tier,
            });
        }
    }
    if let Some(children) = element.get("elements").and_then(Value::as_array) {
        for index in 0..children.len() {
            collect_element_candidates(value, &format!("{pointer}/elements/{index}"), suffix, out);
        }
    }
}

/// Shrink markdown content until the serialized card fits `cap`.
///
/// Content markdown (answers and collapsible-panel bodies) is trimmed before
/// notation footers. Sections and panels are never removed: only their body
/// text shrinks. Short elements are never inflated with a longer truncation
/// suffix; every step strictly reduces serialized byte length.
pub(super) fn trim_answer_text(value: Value, cap: usize, locale: Localizer) -> Value {
    let suffix = locale.t(CARD_TRUNCATION_KEY, &[]);
    let mut value = value;
    let mut candidates = Vec::new();
    for _ in 0..512 {
        let len = json_len(&value);
        if len <= cap {
            return value;
        }
        candidates.clear();
        collect_trim_candidates(&value, &suffix, &mut candidates);
        let Some(tier) = candidates.iter().map(|candidate| candidate.tier).min() else {
            return value;
        };
        let Some(candidate) = candidates
            .iter()
            .filter(|candidate| candidate.tier == tier)
            .max_by_key(|candidate| candidate.bytes)
            .cloned()
        else {
            return value;
        };
        let overflow = len.saturating_sub(cap);
        let Some(element) = value.pointer_mut(&candidate.pointer) else {
            return value;
        };
        let content = element
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let next = if tier >= 2 {
            // Element is already at or shorter than the truncation suffix;
            // clear it rather than inflating it with a longer suffix.
            String::new()
        } else {
            let already_suffixed = content.ends_with(&suffix);
            let reserve = if already_suffixed { 0 } else { suffix.len() };
            let drop_chars = ((overflow + reserve) / 3).max(1) + 1;
            let body = content.strip_suffix(&suffix).unwrap_or(content);
            let keep = body.chars().count().saturating_sub(drop_chars);
            let mut shrunk: String = body.chars().take(keep).collect();
            shrunk.push_str(&suffix);
            if shrunk.len() >= content.len() {
                // Guarantee strict monotonic shrinkage on every iteration.
                String::new()
            } else {
                shrunk
            }
        };
        element["content"] = Value::String(next);
    }
    value
}
