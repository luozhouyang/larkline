//! Rendering helpers for usage, interaction, and content-block sections.

use larkline_contract::model::view_model::{InteractionView, UsageView};
use larkline_i18n::Localizer;
use larkline_kernel::domain::ContentBlock;
use larkline_kernel::domain::interaction::{InteractionPayload, InteractionStatus};

use super::MAX_INPUT_CHARS;
use super::elements::single_line;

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

pub(super) fn render_interaction(interaction: &InteractionView, locale: Localizer) -> String {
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
