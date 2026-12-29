//! Feishu-facing rendering of the unified [`ConversationView`].
//!
//! This module is the single run-card renderer. It consumes only the
//! platform-neutral view model folded by the core event pipeline and emits
//! CardKit 2.0 payloads; provider-native payloads, legacy run views and ACP
//! wire types never enter the renderer.

use larkline_contract::model::view_model::{
    ConversationStatus, ConversationView, InteractionView, MessagePart, ToolView, ToolViewStatus,
    UsageView,
};
use larkline_contract::presentation::{
    CARD_MAX_BYTES, CardRenderOptions, MAX_CARD_TEXT_CHARS, conversation_summary,
};
use larkline_i18n::Localizer;
use larkline_kernel::domain::card::RenderedCard;
use larkline_kernel::domain::interaction::{InteractionPayload, InteractionStatus};
use larkline_kernel::domain::redaction::redact_sensitive_text;
use larkline_kernel::domain::text::mask_emails;
use larkline_kernel::domain::{ContentBlock, MessageRole};
use serde_json::{Value, json};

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
/// Section order is fixed: thinking, tools, answer, plan, diff, usage,
/// interactions, notices, error, then the streaming/terminal footer. Thinking
/// and tools use collapsible panels and precede the answer so finished cards
/// stay readable without pushing the answer below prior process output. Live
/// frames can append the metadata note and signed stop button; terminal
/// frames never carry the stop button.
pub fn render_conversation_card(
    view: &ConversationView,
    options: &CardRenderOptions,
) -> RenderedCard {
    render_adaptive_card(view, options, false)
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
    into_rendered_card(trim_answer_text(last, cap, options.locale))
}

/// Render the lightweight markdown reply card for `MessageReplyMode::Markdown`.
///
/// It keeps the same collapsible thinking/tool panels as the rich card so long
/// tool traces never bury or flood the answer. Live frames still support the
/// signed stop button; metadata notes and trailing notes stay omitted.
pub fn render_markdown_card(view: &ConversationView, options: &CardRenderOptions) -> RenderedCard {
    let options = CardRenderOptions {
        trailing_note: None,
        ..options.clone()
    };
    render_adaptive_card(view, &options, true)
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

/// How much of the card survives the size budget.
///
/// Policies are ordered from richest to leanest; [`render_conversation_card`]
/// picks the first one that fits. Reasoning is reduced before tool previews are
/// compacted, and tool details are dropped before the answer is trimmed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CardPolicy {
    reasoning_limit: Option<usize>,
    tools_mode: ToolsMode,
    shows_metadata: bool,
    shows_streaming_footer: bool,
}

impl CardPolicy {
    const ALL: [Self; 9] = [
        Self {
            reasoning_limit: Some(REASONING_MAX_CHARS),
            tools_mode: ToolsMode::Full,
            shows_metadata: true,
            shows_streaming_footer: true,
        },
        Self {
            reasoning_limit: Some(SHORT_REASONING_MAX_CHARS),
            tools_mode: ToolsMode::Full,
            shows_metadata: true,
            shows_streaming_footer: true,
        },
        Self {
            reasoning_limit: None,
            tools_mode: ToolsMode::Full,
            shows_metadata: true,
            shows_streaming_footer: true,
        },
        Self {
            reasoning_limit: Some(SHORT_REASONING_MAX_CHARS),
            tools_mode: ToolsMode::Compact,
            shows_metadata: true,
            shows_streaming_footer: true,
        },
        Self {
            reasoning_limit: None,
            tools_mode: ToolsMode::Compact,
            shows_metadata: true,
            shows_streaming_footer: true,
        },
        Self {
            reasoning_limit: Some(SHORT_REASONING_MAX_CHARS),
            tools_mode: ToolsMode::Hidden,
            shows_metadata: true,
            shows_streaming_footer: true,
        },
        Self {
            reasoning_limit: None,
            tools_mode: ToolsMode::Hidden,
            shows_metadata: true,
            shows_streaming_footer: true,
        },
        Self {
            reasoning_limit: None,
            tools_mode: ToolsMode::Hidden,
            shows_metadata: false,
            shows_streaming_footer: true,
        },
        Self {
            reasoning_limit: None,
            tools_mode: ToolsMode::Hidden,
            shows_metadata: false,
            shows_streaming_footer: false,
        },
    ];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolsMode {
    Full,
    Compact,
    Hidden,
}

fn build_elements(
    view: &ConversationView,
    options: &CardRenderOptions,
    policy: CardPolicy,
    markdown_mode: bool,
) -> Vec<Value> {
    let mut elements = Vec::new();
    let locale = options.locale;
    let expanded = view.status.is_active();

    if options.show_reasoning
        && let Some(limit) = policy.reasoning_limit
    {
        let mut thinking = Vec::new();
        for message in &view.messages {
            for part in &message.parts {
                if let MessagePart::Thinking { text } = part
                    && !text.trim().is_empty()
                {
                    thinking.push(text.trim().to_string());
                }
            }
        }
        if !thinking.is_empty() {
            elements.push(collapsible_panel(
                locale.t("card.thinking", &[]),
                "details_outlined",
                "purple",
                expanded,
                vec![markdown(truncate_section(
                    &thinking.join("\n\n"),
                    limit,
                    locale,
                ))],
            ));
        }
    }

    if options.show_tools && !view.tools.is_empty() && policy.tools_mode != ToolsMode::Hidden {
        let compact = policy.tools_mode == ToolsMode::Compact;
        let mut lines = Vec::with_capacity(view.tools.len());
        for tool in &view.tools {
            lines.push(render_tool(tool, compact, locale));
        }
        let count = view.tools.len().to_string();
        elements.push(collapsible_panel(
            locale.t("card.tool_calls", &[("count", &count)]),
            "code_outlined",
            "blue",
            expanded,
            vec![markdown(lines.join("\n\n"))],
        ));
    }

    let mut answers = Vec::new();
    for message in &view.messages {
        for part in &message.parts {
            match part {
                MessagePart::Text { text } if !text.trim().is_empty() => {
                    answers.push(with_role(message.role, text, locale));
                }
                MessagePart::Content { block } => {
                    if let Some(rendered) = content_block_text(block, locale)
                        && !rendered.trim().is_empty()
                    {
                        answers.push(with_role(message.role, &rendered, locale));
                    }
                }
                _ => {}
            }
        }
    }
    if !answers.is_empty() {
        let joined = answers.join("\n\n");
        let content = if markdown_mode {
            joined
        } else {
            format!("**{}**\n{joined}", locale.t("card.answer", &[]))
        };
        let mut element = markdown(truncate_chars(&content, MAX_CARD_TEXT_CHARS));
        if let Some(id) = options
            .answer_element_id
            .as_deref()
            .filter(|id| !id.is_empty())
        {
            element["element_id"] = json!(id);
        }
        elements.push(element);
    }

    if let Some(plan) = &view.plan {
        let mut lines = vec![locale.t("lark.section.plan", &[])];
        if plan.steps.is_empty() {
            lines.push(locale.t("lark.plan.empty", &[]));
        }
        for step in &plan.steps {
            let marker = match step.status.as_str() {
                "completed" | "done" => "<font color='green'>✓</font>",
                "in_progress" | "running" => "<font color='blue'>…</font>",
                "cancelled" | "canceled" => "<font color='grey'>-</font>",
                "failed" | "error" => "<font color='red'>✗</font>",
                _ => "<font color='grey'>○</font>",
            };
            lines.push(larkline_i18n::tr!(
                locale,
                "lark.plan.step",
                marker = marker,
                title = step.title,
                status = step.status
            ));
        }
        elements.push(markdown(lines.join("\n")));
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

    if !view.interactions.is_empty() {
        let mut lines = vec![locale.t("lark.section.interactions", &[])];
        for interaction in &view.interactions {
            lines.push(render_interaction(interaction, locale));
        }
        elements.push(markdown(lines.join("\n")));
    }

    if !view.notices.is_empty() {
        let mut lines = vec![locale.t("lark.section.notices", &[])];
        for notice in &view.notices {
            lines.push(format!("- {notice}"));
        }
        elements.push(markdown(lines.join("\n")));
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

    let metadata_note = policy
        .shows_metadata
        .then_some(options.metadata_note.as_deref())
        .flatten()
        .map(str::trim)
        .filter(|note| !note.is_empty());
    let metadata_carries_status = markdown_mode && metadata_note.is_some();

    if view.status.is_active() {
        if policy.shows_streaming_footer && !metadata_carries_status {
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

fn markdown(content: impl Into<String>) -> Value {
    json!({ "tag": "markdown", "content": content.into() })
}

fn collapsible_panel(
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

fn notation(content: impl Into<String>) -> Value {
    json!({
        "tag": "markdown",
        "content": content.into(),
        "text_size": "notation"
    })
}

fn stop_button(value: Value, locale: Localizer) -> Value {
    json!({
        "tag": "button",
        "text": { "tag": "plain_text", "content": locale.t("card.stop", &[]) },
        "type": "danger",
        "icon": crate::icons::standard_icon("stop_outlined", "white"),
        "behaviors": [{ "type": "callback", "value": value }]
    })
}

fn empty_state_text(status: ConversationStatus, locale: Localizer) -> String {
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

fn streaming_state_text(status: ConversationStatus, locale: Localizer) -> String {
    let key = match status {
        ConversationStatus::WaitingForInteraction => "lark.empty.waiting_interaction",
        _ => "lark.streaming.generating",
    };
    locale.t(key, &[])
}

fn terminal_state_text(status: ConversationStatus, locale: Localizer) -> String {
    let key = match status {
        ConversationStatus::Completed => "card.metadata.completed",
        ConversationStatus::Failed => "lark.terminal.failed",
        ConversationStatus::Cancelled => "card.metadata.cancelled",
        _ => return String::new(),
    };
    locale.t(key, &[])
}

fn with_role(role: MessageRole, content: &str, locale: Localizer) -> String {
    match role {
        MessageRole::Assistant => content.to_string(),
        MessageRole::User => format!("{}\n{content}", locale.t("lark.role.user", &[])),
        MessageRole::System => format!("{}\n{content}", locale.t("lark.role.system", &[])),
        MessageRole::Tool => format!("{}\n{content}", locale.t("lark.role.tool", &[])),
    }
}

fn render_tool(tool: &ToolView, compact: bool, locale: Localizer) -> String {
    let (status, color) = match tool.status {
        ToolViewStatus::Running => (locale.t("card.tool.running", &[]), "blue"),
        ToolViewStatus::Completed => (locale.t("card.tool.completed", &[]), "green"),
        ToolViewStatus::Error => (locale.t("card.tool.failed", &[]), "red"),
    };
    let name = single_line(&tool.name, 80);
    let mut out = format!("**{name}**");
    if let Some(title) = tool
        .title
        .as_deref()
        .map(str::trim)
        .filter(|title| !title.is_empty() && *title != tool.name)
    {
        out.push_str(&format!(" · {}", single_line(title, 120)));
    }
    out.push_str(&format!(" · <font color='{color}'>{status}</font>"));
    let input_limit = if compact {
        COMPACT_INPUT_CHARS
    } else {
        MAX_INPUT_CHARS
    };
    if let Some((input, lang)) = tool_input_code(tool, input_limit, compact) {
        let heading = format!("**{}**", locale.t("card.input", &[]));
        out.push_str(&format!("\n{heading}\n{}", fenced_code(&input, lang)));
    }
    let output_limit = if compact {
        COMPACT_OUTPUT_CHARS
    } else {
        MAX_OUTPUT_CHARS
    };
    if let Some((output, lang)) = tool_output_code(tool, output_limit, compact, locale) {
        let heading = format!("**{}**", locale.t("card.output", &[]));
        out.push_str(&format!("\n{heading}\n{}", fenced_code(&output, lang)));
    } else if tool.is_error {
        let heading = format!("**{}**", locale.t("card.output", &[]));
        out.push_str(&format!(
            "\n{heading}\n```plain_text\n{}\n```",
            locale.t("lark.tool.execution_failed", &[])
        ));
    }
    out
}

fn tool_input_code(
    tool: &ToolView,
    max_chars: usize,
    compact: bool,
) -> Option<(String, &'static str)> {
    let (raw, lang) = match &tool.input {
        Value::Null => return None,
        Value::String(text) => (text.clone(), tool_input_lang(tool, false)),
        Value::Object(map) => {
            if let Some(command) = map
                .get("command")
                .or_else(|| map.get("cmd"))
                .or_else(|| map.get("script"))
                .and_then(Value::as_str)
            {
                (command.to_string(), "bash")
            } else {
                (format_json_pretty(&tool.input), tool_input_lang(tool, true))
            }
        }
        other => (format_json_pretty(other), tool_input_lang(tool, true)),
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some((truncate_tool_code(trimmed, max_chars, compact), lang))
}

fn tool_input_lang(tool: &ToolView, is_json: bool) -> &'static str {
    let name = tool.name.to_ascii_lowercase();
    if name.contains("bash")
        || name.contains("shell")
        || name.contains("exec")
        || name.contains("command")
        || name.contains("terminal")
    {
        "bash"
    } else if is_json {
        "json"
    } else {
        "plain_text"
    }
}

fn tool_output_code(
    tool: &ToolView,
    max_chars: usize,
    compact: bool,
    locale: Localizer,
) -> Option<(String, &'static str)> {
    let mut rendered = Vec::new();
    let mut only_json = true;
    for block in &tool.output {
        match block {
            ContentBlock::Json { value } => rendered.push(format_json_pretty(value)),
            other => {
                if let Some(text) = content_block_text(other, locale)
                    && !text.trim().is_empty()
                {
                    only_json = false;
                    rendered.push(text);
                }
            }
        }
    }
    if rendered.is_empty() {
        return None;
    }
    let joined = rendered.join("\n");
    let trimmed = joined.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lang = if only_json { "json" } else { "plain_text" };
    Some((truncate_tool_code(trimmed, max_chars, compact), lang))
}

fn format_json_pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}

fn truncate_tool_code(value: &str, max_chars: usize, compact: bool) -> String {
    if compact {
        single_line(value, max_chars)
    } else {
        truncate_chars(value, max_chars)
    }
}

fn fenced_code(content: &str, lang: &str) -> String {
    let mut max_run = 0usize;
    let mut run = 0usize;
    for ch in content.chars() {
        if ch == '`' {
            run += 1;
            max_run = max_run.max(run);
        } else {
            run = 0;
        }
    }
    let fence = "`".repeat((max_run + 1).max(3));
    format!("{fence}{lang}\n{content}\n{fence}")
}

fn render_usage(usage: &UsageView, locale: Localizer) -> String {
    let mut parts = Vec::new();
    if let Some(value) = usage.input_tokens {
        parts.push(larkline_i18n::tr!(
            locale,
            "lark.usage.input",
            tokens = value
        ));
    }
    if let Some(value) = usage.output_tokens {
        parts.push(larkline_i18n::tr!(
            locale,
            "lark.usage.output",
            tokens = value
        ));
    }
    if let Some(value) = usage.cached_input_tokens {
        parts.push(larkline_i18n::tr!(
            locale,
            "lark.usage.cached",
            tokens = value
        ));
    }
    if let Some(value) = usage.reasoning_output_tokens {
        parts.push(larkline_i18n::tr!(
            locale,
            "lark.usage.reasoning",
            tokens = value
        ));
    }
    if let Some(cost) = usage.cost_usd {
        parts.push(larkline_i18n::tr!(
            locale,
            "lark.usage.cost",
            cost = format!("{cost:.4}")
        ));
    }
    parts.join(" · ")
}

fn render_interaction(interaction: &InteractionView, locale: Localizer) -> String {
    let status = locale.t(
        match interaction.status {
            InteractionStatus::Pending => "lark.interaction.status.pending",
            InteractionStatus::Resolving => "lark.interaction.status.resolving",
            InteractionStatus::Responded => "lark.interaction.status.responded",
            InteractionStatus::Expired => "lark.interaction.status.expired",
            InteractionStatus::Cancelled => "lark.interaction.status.cancelled",
            InteractionStatus::Failed => "lark.interaction.status.failed",
        },
        &[],
    );
    match &interaction.payload {
        InteractionPayload::Permission(request) => {
            let mut lines = vec![larkline_i18n::tr!(
                locale,
                "lark.interaction.permission_line",
                status = status.as_str(),
                title = single_line(&request.title, 160)
            )];
            if let Some(description) = &request.description {
                lines.push(format!("  {}", single_line(description, 240)));
            }
            if let Some(resource) = &request.resource {
                lines.push(format!(
                    "  {}: `{}`",
                    locale.t("lark.interaction.resource", &[]),
                    single_line(resource, 160)
                ));
            }
            if let Some(command) = &request.command {
                lines.push(format!(
                    "  {}: `{}`",
                    locale.t("lark.interaction.command", &[]),
                    single_line(command, 160)
                ));
            }
            if !request.options.is_empty() {
                let labels = request
                    .options
                    .iter()
                    .map(|option| option.label.as_str())
                    .collect::<Vec<_>>()
                    .join(" / ");
                lines.push(format!(
                    "  {}: {labels}",
                    locale.t("lark.interaction.options", &[])
                ));
            }
            lines.join("\n")
        }
        InteractionPayload::Question(request) => {
            let mut lines = vec![larkline_i18n::tr!(
                locale,
                "lark.interaction.question_line",
                status = status.as_str(),
                title = single_line(&request.title, 160)
            )];
            for question in &request.questions {
                let labels = question
                    .options
                    .iter()
                    .map(|option| option.label.as_str())
                    .collect::<Vec<_>>()
                    .join(" / ");
                if labels.is_empty() {
                    lines.push(format!("  - {}", single_line(&question.question, 200)));
                } else {
                    lines.push(format!(
                        "  - {} ({})",
                        single_line(&question.question, 200),
                        labels
                    ));
                }
            }
            lines.join("\n")
        }
    }
}

fn content_block_text(block: &ContentBlock, locale: Localizer) -> Option<String> {
    match block {
        ContentBlock::Text { text } => Some(text.clone()),
        ContentBlock::Image { alt, .. } => Some(match alt {
            Some(alt) if !alt.is_empty() => {
                larkline_i18n::tr!(locale, "lark.content.image_alt", alt = alt)
            }
            _ => locale.t("lark.content.image", &[]),
        }),
        ContentBlock::Resource { uri, .. } => Some(larkline_i18n::tr!(
            locale,
            "lark.content.resource",
            uri = uri
        )),
        ContentBlock::File { name, .. } => {
            Some(larkline_i18n::tr!(locale, "lark.content.file", name = name))
        }
        ContentBlock::Json { value } => Some(format!(
            "`{}`",
            single_line(&value.to_string(), MAX_INPUT_CHARS)
        )),
    }
}

fn single_line(value: &str, max_chars: usize) -> String {
    let collapsed = value.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= max_chars {
        collapsed
    } else {
        let mut out: String = collapsed.chars().take(max_chars).collect();
        out.push('…');
        out
    }
}

fn truncate_chars(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        value.to_string()
    } else {
        let mut out: String = value.chars().take(max_chars).collect();
        out.push('…');
        out
    }
}

fn truncate_section(value: &str, max_chars: usize, locale: Localizer) -> String {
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

fn json_len(value: &Value) -> usize {
    serde_json::to_vec(value)
        .map(|bytes| bytes.len())
        .unwrap_or(usize::MAX)
}

/// Shrink markdown elements until the serialized card fits `cap`.
///
/// Plain markdown elements (answer blocks) are preferred; notation blocks
/// (such as a pathological terminal notice) are only shrunk when nothing else
/// remains. Buttons and note elements are never candidates.
fn trim_answer_text(value: Value, cap: usize, locale: Localizer) -> Value {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::streaming::STREAMING_ELEMENT_ID;
    use larkline_contract::model::view_model::{
        ConversationStatus, ConversationView, MessageStatus, MessageView, ToolView, ToolViewStatus,
        UsageView,
    };
    use larkline_kernel::domain::agent_event::{AgentDiff, AgentPlan, DiffFile, PlanStep};
    use larkline_kernel::domain::ids::{AgentSessionRecordId, SessionId};
    use serde_json::json;

    macro_rules! timestamp {
        () => {
            serde_json::from_value(json!("2023-11-14T22:13:20Z")).unwrap()
        };
    }

    fn base_view() -> ConversationView {
        ConversationView::new(
            SessionId::new("sess-1"),
            AgentSessionRecordId::new("agent-1"),
        )
    }

    fn rich_view() -> ConversationView {
        let mut view = base_view();
        view.status = ConversationStatus::Running;
        view.messages.push(MessageView {
            id: "m1".into(),
            role: MessageRole::Assistant,
            parts: vec![
                MessagePart::Thinking {
                    text: "consider the tests for alice@example.com".into(),
                },
                MessagePart::Text {
                    text: "final answer".into(),
                },
            ],
            status: MessageStatus::Streaming,
            created_at: Some(timestamp!()),
            completed_at: None,
        });
        view.tools.push(ToolView {
            id: "t1".into(),
            name: "bash".into(),
            title: Some("Run tests".into()),
            kind: Some("command".into()),
            input: json!({"command": "cargo test"}),
            locations: vec![],
            status: ToolViewStatus::Completed,
            output: vec![ContentBlock::text("all green")],
            is_error: false,
            started_at: timestamp!(),
            completed_at: Some(timestamp!()),
        });
        view.plan = Some(AgentPlan {
            steps: vec![PlanStep {
                title: "Write tests".into(),
                status: "completed".into(),
            }],
        });
        view.diff = Some(AgentDiff {
            files: vec![DiffFile {
                path: "src/lib.rs".into(),
                old_text: Some("old\n".into()),
                new_text: "new\nline\n".into(),
            }],
        });
        view.usage = UsageView {
            input_tokens: Some(10),
            output_tokens: Some(20),
            cached_input_tokens: None,
            reasoning_output_tokens: None,
            cost_usd: Some(0.0012),
        };
        view
    }

    fn payload(view: &ConversationView, options: &CardRenderOptions) -> String {
        serde_json::to_string(render_conversation_card(view, options).as_value()).unwrap()
    }

    #[test]
    fn renders_sections_and_options_in_order() {
        let view = rich_view();
        let options = CardRenderOptions {
            metadata_note: Some("Claude Code · 运行中 · 0.1s".into()),
            stop_value: Some(json!({"__bridge_cb": true, "action": "stop", "token": "tk"})),
            answer_element_id: Some("stream_md".into()),
            ..CardRenderOptions::default()
        };
        let card = render_conversation_card(&view, &options);
        let text = serde_json::to_string(card.as_value()).unwrap();
        for needle in [
            "思考过程",
            "consider the tests",
            "工具调用",
            "Run tests",
            "**回答**",
            "final answer",
            "all green",
            "**计划**",
            "Write tests",
            "**变更**",
            "src/lib.rs",
            "**用量**",
            "输入 10",
            "正在生成",
            "Claude Code",
            "__bridge_cb",
            "终止",
        ] {
            assert!(text.contains(needle), "missing {needle:?} in:\n{text}");
        }
        assert!(!text.contains("alice@example.com"), "{text}");
        assert!(text.contains("a[at]example.com"), "{text}");
        assert!(!text.contains(r#""tag":"note""#), "{text}");

        let elements = card.as_value()["body"]["elements"].as_array().unwrap();
        let metadata = elements
            .iter()
            .find(|element| element["content"] == "Claude Code · 运行中 · 0.1s")
            .expect("metadata element");
        assert_eq!(metadata["tag"], "markdown");
        assert_eq!(metadata["text_size"], "notation");
        let answer = elements
            .iter()
            .find(|element| element.get("element_id").is_some())
            .expect("answer element id");
        assert_eq!(answer["element_id"], "stream_md");
        assert_eq!(elements.last().unwrap()["tag"], "button");

        let positions: Vec<usize> = [
            "思考过程",
            "工具调用",
            "**回答**",
            "**计划**",
            "**变更**",
            "**用量**",
        ]
        .iter()
        .map(|needle| text.find(needle).unwrap())
        .collect();
        let mut sorted = positions.clone();
        sorted.sort();
        assert_eq!(positions, sorted);
    }

    #[test]
    fn honours_visibility_switches_and_terminal_frames_drop_stop_and_metadata() {
        let mut view = rich_view();
        view.status = ConversationStatus::Completed;
        let options = CardRenderOptions {
            show_reasoning: false,
            show_tools: false,
            metadata_note: Some("Claude Code · 已完成".into()),
            stop_value: Some(json!({"action": "stop"})),
            ..CardRenderOptions::default()
        };
        let text = payload(&view, &options);
        assert!(text.contains("final answer"), "{text}");
        assert!(!text.contains("思考过程"), "{text}");
        assert!(!text.contains("工具调用"), "{text}");
        assert!(text.contains("已完成"), "{text}");
        assert!(!text.contains("正在生成"), "{text}");
        assert!(!text.contains("__bridge_cb"), "{text}");
    }

    #[test]
    fn empty_states_render_status_footers() {
        let mut idle = base_view();
        assert!(payload(&idle, &CardRenderOptions::default()).contains("暂无内容"));

        idle.status = ConversationStatus::Running;
        let streaming = payload(&idle, &CardRenderOptions::default());
        assert!(streaming.contains("正在等待模型响应"), "{streaming}");
        assert!(streaming.contains("正在生成"), "{streaming}");

        idle.status = ConversationStatus::Completed;
        let completed = payload(&idle, &CardRenderOptions::default());
        assert!(completed.contains("未返回内容"), "{completed}");
        assert!(completed.contains("已完成"), "{completed}");

        idle.status = ConversationStatus::Failed;
        idle.error = Some(larkline_kernel::domain::AgentError::new("kaboom"));
        let failed = payload(&idle, &CardRenderOptions::default());
        assert!(failed.contains("kaboom"), "{failed}");
        assert!(failed.contains("运行失败"), "{failed}");
    }

    #[test]
    fn process_panels_are_collapsible_and_collapse_when_terminal() {
        let mut view = rich_view();
        let running = render_conversation_card(&view, &CardRenderOptions::default());
        let running_elements = running.as_value()["body"]["elements"].as_array().unwrap();
        let thinking = running_elements
            .iter()
            .find(|element| element["header"]["title"]["content"] == "思考过程")
            .expect("thinking panel");
        assert_eq!(thinking["tag"], "collapsible_panel");
        assert_eq!(thinking["expanded"], true);
        let tools = running_elements
            .iter()
            .find(|element| {
                element["header"]["title"]["content"]
                    .as_str()
                    .is_some_and(|title| title.starts_with("工具调用"))
            })
            .expect("tools panel");
        assert_eq!(tools["tag"], "collapsible_panel");
        assert_eq!(tools["expanded"], true);

        view.status = ConversationStatus::Completed;
        let finished = render_conversation_card(&view, &CardRenderOptions::default());
        let finished_elements = finished.as_value()["body"]["elements"].as_array().unwrap();
        let thinking = finished_elements
            .iter()
            .find(|element| element["header"]["title"]["content"] == "思考过程")
            .expect("thinking panel");
        assert_eq!(thinking["expanded"], false);
        let tools = finished_elements
            .iter()
            .find(|element| {
                element["header"]["title"]["content"]
                    .as_str()
                    .is_some_and(|title| title.starts_with("工具调用"))
            })
            .expect("tools panel");
        assert_eq!(tools["expanded"], false);
    }

    #[test]
    fn max_bytes_degrades_and_truncates_answers() {
        let mut view = rich_view();
        view.messages[0].parts.push(MessagePart::Text {
            text: "答".repeat(20_000),
        });
        let options = CardRenderOptions {
            max_bytes: 4_096,
            ..CardRenderOptions::default()
        };
        let card = render_conversation_card(&view, &options);
        let text = serde_json::to_string(card.as_value()).unwrap();
        assert!(text.len() <= 4_096, "{} bytes", text.len());
        assert!(text.contains("内容过长，卡片已截断"), "{text}");
        assert!(text.contains("回答"), "{text}");
    }

    #[test]
    fn large_thinking_and_tool_traces_keep_the_answer_and_fit_the_card() {
        let mut view = rich_view();
        view.status = ConversationStatus::Completed;
        view.messages[0].parts.push(MessagePart::Thinking {
            text: "思".repeat(12_000),
        });
        for index in 0..6 {
            view.tools.push(ToolView {
                id: format!("t-long-{index}"),
                name: "bash".into(),
                title: Some(format!("Long tool {index}")),
                kind: Some("command".into()),
                input: json!({"command": "echo ".to_string() + &"x".repeat(500)}),
                locations: vec![],
                status: ToolViewStatus::Completed,
                output: vec![ContentBlock::text("y".repeat(4_000))],
                is_error: false,
                started_at: timestamp!(),
                completed_at: Some(timestamp!()),
            });
        }
        let card = render_conversation_card(&view, &CardRenderOptions::default());
        let text = serde_json::to_string(card.as_value()).unwrap();
        assert!(text.len() <= CARD_MAX_BYTES, "{} bytes", text.len());
        assert!(text.contains("final answer"), "{text}");
        assert!(text.contains("思考过程"), "{text}");
        assert!(text.contains("工具调用"), "{text}");
        assert!(text.contains("已截断"), "{text}");
    }

    #[test]
    fn markdown_card_folds_process_panels_and_keeps_stop_button() {
        let mut view = rich_view();
        let options = CardRenderOptions {
            answer_element_id: Some(STREAMING_ELEMENT_ID.into()),
            stop_value: Some(json!({
                "__bridge_cb": true,
                "action": "stop",
                "scope": "oc_1",
                "token": "tk"
            })),
            metadata_note: Some(
                "Claude Code · 已完成 · 3.2s · 模型：demo · effort：high · 输出：123 tokens".into(),
            ),
            ..CardRenderOptions::default()
        };
        let card = render_markdown_card(&view, &options);
        let elements = card.as_value()["body"]["elements"].as_array().unwrap();
        let thinking = elements
            .iter()
            .find(|element| element["header"]["title"]["content"] == "思考过程")
            .expect("thinking panel");
        assert_eq!(thinking["tag"], "collapsible_panel");
        assert_eq!(thinking["expanded"], true);
        let tools = elements
            .iter()
            .find(|element| {
                element["header"]["title"]["content"]
                    .as_str()
                    .is_some_and(|title| title.starts_with("工具调用"))
            })
            .expect("tools panel");
        assert_eq!(tools["tag"], "collapsible_panel");
        assert_eq!(tools["expanded"], true);
        let answer = elements
            .iter()
            .find(|element| element["element_id"] == STREAMING_ELEMENT_ID)
            .expect("streaming answer element");
        assert_eq!(answer["tag"], "markdown");
        assert_eq!(answer["content"], "final answer");
        let text = serde_json::to_string(card.as_value()).unwrap();
        assert!(text.contains("Claude Code · 已完成 · 3.2s"), "{text}");
        assert!(text.contains("输出：123 tokens"), "{text}");
        assert!(!text.contains("**回答**"), "{text}");
        assert!(!text.contains("**用量**"), "{text}");
        assert!(!text.contains("输入 10"), "{text}");
        assert_eq!(text.matches("已完成").count(), 1, "{text}");
        assert!(!text.contains("alice@example.com"), "{text}");
        assert!(text.contains("__bridge_cb"), "{text}");
        assert!(text.contains("\"tag\":\"button\""), "{text}");
        assert!(text.contains("终止"), "{text}");

        view.status = ConversationStatus::Completed;
        let finished = render_markdown_card(&view, &CardRenderOptions::default());
        let finished_text = serde_json::to_string(finished.as_value()).unwrap();
        assert!(finished_text.contains("已完成"), "{finished_text}");
        assert!(!finished_text.contains("---"), "{finished_text}");
        assert!(
            !finished_text.contains("\"tag\":\"button\""),
            "{finished_text}"
        );
        let finished_elements = finished.as_value()["body"]["elements"].as_array().unwrap();
        let tools = finished_elements
            .iter()
            .find(|element| {
                element["header"]["title"]["content"]
                    .as_str()
                    .is_some_and(|title| title.starts_with("工具调用"))
            })
            .expect("finished tools panel");
        assert_eq!(tools["expanded"], false);
    }

    #[test]
    fn tool_calls_render_fenced_code_blocks() {
        let mut view = base_view();
        view.tools.push(ToolView {
            id: "t-tool".into(),
            name: "bash".into(),
            title: Some("Run tests".into()),
            kind: Some("command".into()),
            input: json!({"command": "cargo test\n--all"}),
            locations: vec![],
            status: ToolViewStatus::Completed,
            output: vec![ContentBlock::text("line one\nline two")],
            is_error: false,
            started_at: timestamp!(),
            completed_at: Some(timestamp!()),
        });
        view.tools.push(ToolView {
            id: "t-read".into(),
            name: "read".into(),
            title: None,
            kind: Some("file".into()),
            input: json!({"path": "src/lib.rs", "offset": 10}),
            locations: vec![],
            status: ToolViewStatus::Running,
            output: vec![],
            is_error: false,
            started_at: timestamp!(),
            completed_at: None,
        });
        let card = render_markdown_card(&view, &CardRenderOptions::default());
        let elements = card.as_value()["body"]["elements"].as_array().unwrap();
        let tools = elements
            .iter()
            .find(|element| {
                element["header"]["title"]["content"]
                    .as_str()
                    .is_some_and(|title| title.starts_with("工具调用"))
            })
            .expect("tools panel");
        let body = tools["elements"][0]["content"].as_str().unwrap();
        assert!(
            body.contains("**bash** · Run tests · <font color='green'>完成</font>"),
            "{body}"
        );
        assert!(body.contains("```bash\ncargo test\n--all\n```"), "{body}");
        assert!(
            body.contains("```plain_text\nline one\nline two\n```"),
            "{body}"
        );
        assert!(
            body.contains("**read** · <font color='blue'>运行中</font>"),
            "{body}"
        );
        assert!(
            body.contains("```json\n{\n  \"path\": \"src/lib.rs\",\n  \"offset\": 10\n}\n```"),
            "{body}"
        );
    }

    #[test]
    fn trailing_note_replaces_buttons() {
        let view = rich_view();
        let options = CardRenderOptions {
            stop_value: Some(json!({"action": "stop"})),
            trailing_note: Some("已暂停更新".into()),
            ..CardRenderOptions::default()
        };
        let card = render_conversation_card(&view, &options);
        let elements = card.as_value()["body"]["elements"].as_array().unwrap();
        assert!(
            elements.iter().all(|element| element["tag"] != "button"),
            "{elements:?}"
        );
        assert!(
            serde_json::to_string(card.as_value())
                .unwrap()
                .contains("已暂停更新")
        );
    }

    #[test]
    fn visible_sections_helper_detects_content() {
        assert!(has_visible_sections(&rich_view()));
    }
}

#[cfg(test)]
mod english {
    use super::*;
    use larkline_contract::model::view_model::{MessageStatus, MessageView};
    use larkline_kernel::domain::ids::{AgentSessionRecordId, SessionId};

    #[test]
    fn english_conversation_card_uses_english_section_labels() {
        let mut view = ConversationView::new(
            SessionId::new("sess-en"),
            AgentSessionRecordId::new("agent-en"),
        );
        view.status = ConversationStatus::Completed;
        view.messages.push(MessageView {
            id: "m1".into(),
            role: MessageRole::Assistant,
            parts: vec![
                MessagePart::Thinking {
                    text: "consider tests".into(),
                },
                MessagePart::Text {
                    text: "final answer".into(),
                },
            ],
            status: MessageStatus::Completed,
            created_at: None,
            completed_at: None,
        });
        view.tools.push(ToolView {
            id: "t1".into(),
            name: "bash".into(),
            title: Some("Run tests".into()),
            kind: Some("command".into()),
            input: serde_json::json!({"command": "cargo test"}),
            locations: vec![],
            status: ToolViewStatus::Completed,
            output: vec![ContentBlock::text("ok")],
            is_error: false,
            started_at: serde_json::from_value(serde_json::json!("2023-11-14T22:13:20Z")).unwrap(),
            completed_at: Some(
                serde_json::from_value(serde_json::json!("2023-11-14T22:13:21Z")).unwrap(),
            ),
        });
        let options = CardRenderOptions {
            locale: larkline_i18n::Localizer::en(),
            metadata_note: Some(
                "Claude Code · Completed · 1.2s · Model: demo · effort: high · Output: 10 tokens"
                    .into(),
            ),
            stop_value: None,
            ..CardRenderOptions::default()
        };
        let card = render_conversation_card(&view, &options);
        let text = serde_json::to_string(card.as_value()).unwrap();
        assert!(text.contains("Thinking"), "{text}");
        assert!(text.contains("Tool calls"), "{text}");
        assert!(text.contains("Tool calls (1)"), "{text}");
        assert!(text.contains("Run tests"), "{text}");
        assert!(!text.contains("思考过程"), "{text}");
        assert!(!text.contains("工具调用"), "{text}");
        assert!(!text.contains("**输入**"), "{text}");
        assert!(!text.contains("**输出**"), "{text}");
    }

    #[test]
    fn english_conversation_card_preserves_producer_localized_notices() {
        let mut view = ConversationView::new(
            SessionId::new("sess-notice"),
            AgentSessionRecordId::new("agent-notice"),
        );
        view.status = ConversationStatus::Completed;
        view.push_notice("⏹ Interrupted");
        view.push_notice("Codex: rate limited (will retry automatically)");
        let options = CardRenderOptions {
            locale: larkline_i18n::Localizer::en(),
            ..CardRenderOptions::default()
        };
        let card = render_conversation_card(&view, &options);
        let text = serde_json::to_string(card.as_value()).unwrap();
        assert!(text.contains("⏹ Interrupted"), "{text}");
        assert!(
            text.contains("Codex: rate limited (will retry automatically)"),
            "{text}"
        );
        assert!(
            !text.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)),
            "{text}"
        );
    }
}
