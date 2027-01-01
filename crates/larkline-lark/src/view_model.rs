//! Feishu-facing rendering of the unified [`ConversationView`].
//!
//! This module is the single run-card renderer. It consumes only the
//! platform-neutral view model folded by the core event pipeline and emits
//! CardKit 2.0 payloads; provider-native payloads, legacy run views and ACP
//! wire types never enter the renderer.

mod elements;
mod sections;
mod timeline;
mod tool;

#[cfg(test)]
mod english;
#[cfg(test)]
mod tests;

use larkline_contract::model::view_model::ConversationView;
use larkline_contract::presentation::{
    CARD_MAX_BYTES, CardRenderOptions, STREAMING_CARD_MAX_BYTES, conversation_summary,
};
use larkline_i18n::Localizer;
use larkline_kernel::domain::card::RenderedCard;
use larkline_kernel::domain::redaction::redact_sensitive_text;
use larkline_kernel::domain::text::mask_emails;
use serde_json::{Value, json};

use self::elements::{
    empty_state_text, json_len, markdown, markdown_with_icon, notation, stop_button,
    streaming_state_text, terminal_state_text, trim_answer_text,
};
use self::sections::render_usage;
use self::timeline::push_timeline_elements;

const MAX_INPUT_CHARS: usize = 800;
const MAX_OUTPUT_CHARS: usize = 1_200;
const COMPACT_INPUT_CHARS: usize = 160;
const COMPACT_OUTPUT_CHARS: usize = 300;

/// Max characters kept from the aggregated reasoning section.
pub const REASONING_MAX_CHARS: usize = 6_000;
/// Reasoning body cap used by the compact size-degradation step.
pub const SHORT_REASONING_MAX_CHARS: usize = 2_000;
/// Key of the suffix appended to a markdown block when the card had to be truncated.
pub const CARD_TRUNCATION_KEY: &str = "lark.truncation.card";
/// Key of the suffix appended to a collapsible-panel body when it had to be truncated.
const SECTION_TRUNCATION_KEY: &str = "lark.truncation.section";

/// Redact secrets and mask e-mail addresses before text reaches a card.
pub(crate) fn mask_sensitive(input: &str) -> String {
    mask_emails(&redact_sensitive_text(input))
}

pub(crate) fn into_rendered_card(value: Value) -> RenderedCard {
    RenderedCard::from_value(value).expect("card renderer must produce a valid schema 2.0 card")
}

fn mask_card_sensitive(value: &mut Value) {
    match value {
        Value::String(text) => {
            let masked = mask_sensitive(text);
            if masked != *text {
                *text = masked;
            }
        }
        Value::Array(items) => items.iter_mut().for_each(mask_card_sensitive),
        Value::Object(map) => map.values_mut().for_each(mask_card_sensitive),
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

/// Card title for a conversation snapshot.
pub fn conversation_title(view: &ConversationView, locale: Localizer) -> String {
    larkline_i18n::tr!(
        locale,
        "lark.conversation.title",
        summary = conversation_summary(view, locale)
    )
}

/// Render the rich CardKit 2.0 card for a conversation snapshot.
///
/// Thinking, tool calls, text, and notices follow the view's event timeline so
/// the card preserves the agent's real emission order. Consecutive thinking or
/// tool calls share one collapsible panel, while a later tool call after text
/// starts a new panel instead of appending to the earlier one. Plan, diff,
/// usage, interactions, error, and the streaming/terminal footer follow the
/// timeline. Live frames can append the metadata note and signed stop button;
/// terminal frames never carry the stop button.
pub fn render_conversation_card(
    view: &ConversationView,
    options: &CardRenderOptions,
) -> RenderedCard {
    render_adaptive_card(view, options, false)
}

/// Render the conversation as one card, or multiple adjacent continuation
/// cards when the content exceeds the serialized card budget.
pub fn render_conversation_cards(
    view: &ConversationView,
    options: &CardRenderOptions,
) -> Vec<RenderedCard> {
    render_adaptive_cards(view, options, false)
}

fn render_adaptive_card(
    view: &ConversationView,
    options: &CardRenderOptions,
    markdown_mode: bool,
) -> RenderedCard {
    let cap = if options.max_bytes == 0 {
        CARD_MAX_BYTES
    } else {
        options.max_bytes
    };
    let locale = options.locale;
    let title = conversation_title(view, locale);
    let summary = options.summary_override.as_deref().unwrap_or(&title);

    let mut last = Value::Null;
    for policy in CardPolicy::ALL {
        let mut card = build_card(view, options, policy, summary, markdown_mode);
        // Mask before measuring: masking can grow the payload (`@` -> `[at]`),
        // and a later truncation must never cut a raw address back open.
        mask_card_sensitive(&mut card);
        if json_len(&card) <= cap {
            return into_rendered_card(card);
        }
        last = card;
    }
    // Last-resort single-card contract: callers that cannot accept multiple
    // cards (legacy card_update paths and tiny caps) get trimmed content.
    // Production streaming and final delivery use the plural renderers below.
    into_rendered_card(trim_answer_text(last, cap, options.locale))
}

/// Render the lightweight markdown reply card for `MessageReplyMode::Markdown`.
///
/// It keeps the same collapsible thinking/tool panels as the rich card so long
/// tool traces never bury or flood the answer. Live frames still support the
/// signed stop button; a trailing note is only rendered when a caller supplies
/// one (for example the paused-progress snapshot).
pub fn render_markdown_card(view: &ConversationView, options: &CardRenderOptions) -> RenderedCard {
    render_adaptive_card(view, options, true)
}

/// Render a markdown-style conversation reply as one or more cards.
pub fn render_markdown_cards(
    view: &ConversationView,
    options: &CardRenderOptions,
) -> Vec<RenderedCard> {
    render_adaptive_cards(view, options, true)
}

fn render_adaptive_cards(
    view: &ConversationView,
    options: &CardRenderOptions,
    markdown_mode: bool,
) -> Vec<RenderedCard> {
    let cap = if options.max_bytes == 0 || options.max_bytes >= CARD_MAX_BYTES {
        STREAMING_CARD_MAX_BYTES
    } else {
        options.max_bytes
    };
    let locale = options.locale;
    let title = conversation_title(view, locale);
    let summary = options.summary_override.as_deref().unwrap_or(&title);

    // Render the complete conversation first and spread it over sequential
    // cards. Sections are never hidden or truncated because the card grew:
    // collapsible panels and long answers continue on the next card.
    let mut card = build_card(view, options, CardPolicy::FULL, summary, markdown_mode);
    mask_card_sensitive(&mut card);
    if json_len(&card) <= cap {
        return vec![into_rendered_card(card)];
    }
    if let Some(cards) = crate::card_split::split_card_value(card.clone(), cap) {
        return cards.into_iter().map(into_rendered_card).collect();
    }
    // Degenerate caps or unsplittable headers fall back through degraded
    // policies, still preferring multi-card splitting before single-card trim.
    let mut last = card;
    for policy in CardPolicy::DEGRADED {
        let mut candidate = build_card(view, options, policy, summary, markdown_mode);
        mask_card_sensitive(&mut candidate);
        if json_len(&candidate) <= cap {
            return vec![into_rendered_card(candidate)];
        }
        if let Some(cards) = crate::card_split::split_card_value(candidate.clone(), cap) {
            return cards.into_iter().map(into_rendered_card).collect();
        }
        last = candidate;
    }
    vec![into_rendered_card(trim_answer_text(
        last,
        cap,
        options.locale,
    ))]
}

fn build_card(
    view: &ConversationView,
    options: &CardRenderOptions,
    policy: CardPolicy,
    summary: &str,
    markdown_mode: bool,
) -> Value {
    json!({
        "schema": "2.0",
        "config": {
            "update_multi": true,
            "streaming_mode": false,
            "summary": { "content": summary }
        },
        "body": { "elements": build_elements(view, options, policy, markdown_mode) }
    })
}

/// Reasoning body budget for one card rendering pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReasoningLimit {
    /// Keep the complete reasoning text without truncation.
    Unlimited,
    /// Cap reasoning text to this many Unicode scalar values.
    MaxChars(usize),
}

/// How much content each rendered section keeps in a single-card render.
///
/// Multi-card renders (`render_*_cards`) always start from [`CardPolicy::FULL`]
/// and split the completed card across messages, so sections are never hidden
/// or truncated just because the conversation grew. The leaner policies exist
/// only as a fallback for the singular legacy API and caps too small to split.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CardPolicy {
    reasoning_limit: ReasoningLimit,
    tools_mode: ToolsMode,
}

impl CardPolicy {
    const FULL: Self = Self {
        reasoning_limit: ReasoningLimit::Unlimited,
        tools_mode: ToolsMode::Full,
    };

    const DEGRADED: [Self; 7] = [
        Self {
            reasoning_limit: ReasoningLimit::MaxChars(REASONING_MAX_CHARS),
            tools_mode: ToolsMode::Full,
        },
        Self {
            reasoning_limit: ReasoningLimit::MaxChars(SHORT_REASONING_MAX_CHARS),
            tools_mode: ToolsMode::Full,
        },
        Self {
            reasoning_limit: ReasoningLimit::MaxChars(SHORT_REASONING_MAX_CHARS),
            tools_mode: ToolsMode::Compact,
        },
        Self {
            reasoning_limit: ReasoningLimit::MaxChars(600),
            tools_mode: ToolsMode::Compact,
        },
        Self {
            reasoning_limit: ReasoningLimit::MaxChars(200),
            tools_mode: ToolsMode::Compact,
        },
        Self {
            reasoning_limit: ReasoningLimit::MaxChars(200),
            tools_mode: ToolsMode::Digest,
        },
        Self {
            reasoning_limit: ReasoningLimit::MaxChars(80),
            tools_mode: ToolsMode::Digest,
        },
    ];

    const ALL: [Self; 8] = [
        Self::FULL,
        Self::DEGRADED[0],
        Self::DEGRADED[1],
        Self::DEGRADED[2],
        Self::DEGRADED[3],
        Self::DEGRADED[4],
        Self::DEGRADED[5],
        Self::DEGRADED[6],
    ];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolsMode {
    Full,
    Compact,
    /// Render every tool as one compact status line in the shared panel.
    Digest,
}

fn build_elements(
    view: &ConversationView,
    options: &CardRenderOptions,
    policy: CardPolicy,
    markdown_mode: bool,
) -> Vec<Value> {
    let mut elements = Vec::new();
    let locale = options.locale;

    let mut last_answer_index = None;
    push_timeline_elements(
        view,
        options,
        policy,
        markdown_mode,
        &mut elements,
        &mut last_answer_index,
    );
    if let Some(index) = last_answer_index
        && let Some(id) = options
            .answer_element_id
            .as_deref()
            .filter(|id| !id.is_empty())
        && let Some(element) = elements.get_mut(index)
    {
        element["element_id"] = json!(id);
    }

    if let Some(plan) = &view.plan {
        elements.push(markdown(locale.t("lark.section.plan", &[])));
        if plan.steps.is_empty() {
            elements.push(markdown(locale.t("lark.plan.empty", &[])));
        }
        for step in &plan.steps {
            let (icon_token, icon_color) = match step.status.as_str() {
                "completed" | "done" => ("check_outlined", "green"),
                "in_progress" | "running" => ("loading_outlined", "blue"),
                "cancelled" | "canceled" => ("reduce_outlined", "grey"),
                "failed" | "error" => ("close_outlined", "red"),
                _ => ("ellipse_outlined", "grey"),
            };
            elements.push(markdown_with_icon(
                larkline_i18n::tr!(
                    locale,
                    "lark.plan.step",
                    title = step.title,
                    status = step.status
                ),
                icon_token,
                icon_color,
            ));
        }
    }

    if let Some(diff) = &view.diff {
        let mut lines = vec![locale.t("lark.section.diff", &[])];
        if diff.files.is_empty() {
            lines.push(locale.t("lark.diff.empty", &[]));
        }
        for file in &diff.files {
            let added = file.new_text.lines().count();
            match &file.old_text {
                Some(old) => lines.push(larkline_i18n::tr!(
                    locale,
                    "lark.diff.file_changed",
                    path = file.path,
                    old = old.lines().count(),
                    new = added
                )),
                None => lines.push(larkline_i18n::tr!(
                    locale,
                    "lark.diff.file_added",
                    path = file.path,
                    added = added
                )),
            }
        }
        elements.push(markdown(lines.join("\n")));
    }

    if !markdown_mode && view.usage.has_data() {
        let heading = format!("**{}**", locale.t("card.usage", &[]));
        elements.push(markdown(format!(
            "{heading}\n{}",
            render_usage(&view.usage, locale)
        )));
    }

    if let Some(error) = &view.error {
        elements.push(markdown(format!(
            "{}\n{}",
            locale.t("lark.section.error", &[]),
            error.message
        )));
    }

    if view.is_empty() {
        elements.push(notation(empty_state_text(view.status, locale)));
    }

    let metadata_note = options
        .metadata_note
        .as_deref()
        .map(str::trim)
        .filter(|note| !note.is_empty());
    let metadata_carries_status = markdown_mode && metadata_note.is_some();

    if view.status.is_active() {
        if !metadata_carries_status {
            elements.push(notation(streaming_state_text(view.status, locale)));
        }
    } else if view.status.is_terminal() && !metadata_carries_status {
        let footer = terminal_state_text(view.status, locale);
        elements.push(notation(if markdown_mode {
            footer.to_string()
        } else {
            format!("---\n{footer}")
        }));
    }

    if let Some(note) = metadata_note {
        elements.push(notation(note));
    }

    // The stop button is last, after the footer, on live frames only.
    if view.status.is_active()
        && let Some(value) = &options.stop_value
    {
        elements.push(stop_button(value.clone(), locale));
    }

    if let Some(note) = options.trailing_note.as_deref() {
        let note = note.trim();
        if !note.is_empty() {
            elements.retain(|element| element["tag"] != "button");
            elements.push(notation(note));
        }
    }

    if elements.is_empty() {
        elements.push(notation(locale.t("lark.empty.idle", &[])));
    }
    elements
}

/// Whether the view has any content that would be rendered (excluding the
/// status/footer blocks).
pub fn has_visible_sections(view: &ConversationView) -> bool {
    view.messages
        .iter()
        .any(|message| !message.parts.is_empty())
        || !view.tools.is_empty()
        || view.plan.is_some()
        || view.diff.is_some()
        || view.usage.has_data()
        || !view.interactions.is_empty()
        || !view.notices.is_empty()
        || view.error.is_some()
}
