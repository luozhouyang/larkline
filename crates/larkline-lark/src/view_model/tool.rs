//! Tool-call panel formatting with compact input/output previews.

use larkline_contract::model::view_model::{ToolView, ToolViewStatus};
use larkline_i18n::Localizer;
use larkline_kernel::domain::ContentBlock;
use serde_json::Value;

use super::elements::{markdown, single_line, truncate_chars};
use super::sections::content_block_text;
use super::{COMPACT_INPUT_CHARS, COMPACT_OUTPUT_CHARS, MAX_INPUT_CHARS, MAX_OUTPUT_CHARS};

pub(super) fn render_tool(tool: &ToolView, compact: bool, locale: Localizer) -> Value {
    let (status_key, icon_token, color) = match tool.status {
        ToolViewStatus::Running => ("card.tool.running", "loading_outlined", "blue"),
        ToolViewStatus::Completed => ("card.tool.completed", "check_outlined", "green"),
        ToolViewStatus::Error => ("card.tool.failed", "close_outlined", "red"),
    };
    let status = locale.t(status_key, &[]);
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
    let mut element = markdown(out);
    element["icon"] = crate::icons::standard_icon(icon_token, color);
    element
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
