//! Rendering helpers for usage, interaction, and content-block sections.

use larkline_contract::model::view_model::{InteractionView, UsageView};
use larkline_i18n::Localizer;
use larkline_kernel::domain::ContentBlock;
use larkline_kernel::domain::interaction::{InteractionPayload, InteractionStatus};
use serde_json::Value;

use super::MAX_INPUT_CHARS;
use super::elements::{collapsible_panel, markdown, single_line};

pub(super) fn render_usage(usage: &UsageView, locale: Localizer) -> String {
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

fn interaction_status(status: InteractionStatus) -> (&'static str, &'static str, &'static str) {
    match status {
        InteractionStatus::Pending => (
            "lark.interaction.status.pending",
            "loading_outlined",
            "orange",
        ),
        InteractionStatus::Resolving => (
            "lark.interaction.status.resolving",
            "loading_outlined",
            "blue",
        ),
        InteractionStatus::Responded => (
            "lark.interaction.status.responded",
            "check_outlined",
            "green",
        ),
        InteractionStatus::Expired => {
            ("lark.interaction.status.expired", "reduce_outlined", "grey")
        }
        InteractionStatus::Cancelled => (
            "lark.interaction.status.cancelled",
            "reduce_outlined",
            "grey",
        ),
        InteractionStatus::Failed => ("lark.interaction.status.failed", "close_outlined", "red"),
    }
}

fn interaction_title(interaction: &InteractionView, locale: Localizer) -> String {
    let (status_key, _, _) = interaction_status(interaction.status);
    let status = locale.t(status_key, &[]);
    let raw_title = match &interaction.payload {
        InteractionPayload::Permission(request) => request.title.as_str(),
        InteractionPayload::Question(request) => request.title.as_str(),
    };
    format!("{} · {status}", single_line(raw_title, 120))
}

fn interaction_body(interaction: &InteractionView, locale: Localizer) -> String {
    match &interaction.payload {
        InteractionPayload::Permission(request) => {
            let mut lines = Vec::new();
            if let Some(description) = &request.description {
                lines.push(single_line(description, 240));
            }
            if let Some(resource) = &request.resource {
                lines.push(format!(
                    "{}: `{}`",
                    locale.t("lark.interaction.resource", &[]),
                    single_line(resource, 160)
                ));
            }
            if let Some(command) = &request.command {
                lines.push(format!(
                    "{}: `{}`",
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
                    "{}: {labels}",
                    locale.t("lark.interaction.options", &[])
                ));
            }
            if lines.is_empty() {
                "—".to_string()
            } else {
                lines.join("\n")
            }
        }
        InteractionPayload::Question(request) => {
            let mut lines = Vec::new();
            for question in &request.questions {
                let labels = question
                    .options
                    .iter()
                    .map(|option| option.label.as_str())
                    .collect::<Vec<_>>()
                    .join(" / ");
                if labels.is_empty() {
                    lines.push(format!("- {}", single_line(&question.question, 200)));
                } else {
                    lines.push(format!(
                        "- {} ({})",
                        single_line(&question.question, 200),
                        labels
                    ));
                }
            }
            if lines.is_empty() {
                "—".to_string()
            } else {
                lines.join("\n")
            }
        }
    }
}

/// One-line summary used by the digest policy when full interaction panels
/// would exceed the card budget.
pub(super) fn render_interaction_digest_line(
    interaction: &InteractionView,
    locale: Localizer,
) -> String {
    format!("- **{}**", interaction_title(interaction, locale))
}

/// One permission/question interaction rendered as a nested collapsible panel,
/// mirroring tool-call panels so resolved interactions collapse automatically.
pub(super) fn render_interaction_panel(
    interaction: &InteractionView,
    expanded: bool,
    locale: Localizer,
) -> Value {
    let (_, icon_token, icon_color) = interaction_status(interaction.status);
    let title = interaction_title(interaction, locale);
    let body = interaction_body(interaction, locale);
    collapsible_panel(
        title,
        icon_token,
        icon_color,
        expanded,
        vec![markdown(body)],
    )
}

pub(super) fn content_block_text(block: &ContentBlock, locale: Localizer) -> Option<String> {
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
