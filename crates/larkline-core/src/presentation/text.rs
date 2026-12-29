//! Plain-text and Markdown rendering for unified conversation views.

use larkline_contract::model::view_model::{ConversationStatus, ConversationView, ToolViewStatus};
use larkline_i18n::Localizer;
use larkline_kernel::domain::text::{mask_emails, truncate_chars};

pub const DEFAULT_REASONING_MAX_CHARS: usize = 3_000;
pub const DEFAULT_TEXT_MAX_CHARS: usize = 100_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TextFormat {
    #[default]
    Markdown,
    Plain,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextRenderOptions {
    pub format: TextFormat,
    pub show_tool_calls: bool,
    pub reasoning: bool,
    pub reasoning_max_chars: usize,
    pub max_chars: usize,
    pub locale: Localizer,
}

impl Default for TextRenderOptions {
    fn default() -> Self {
        Self {
            format: TextFormat::Markdown,
            show_tool_calls: true,
            reasoning: false,
            reasoning_max_chars: DEFAULT_REASONING_MAX_CHARS,
            max_chars: DEFAULT_TEXT_MAX_CHARS,
            locale: Localizer::default(),
        }
    }
}

impl TextRenderOptions {
    pub fn plain() -> Self {
        Self {
            format: TextFormat::Plain,
            ..Self::default()
        }
    }

    pub fn with_reasoning(mut self, reasoning: bool) -> Self {
        self.reasoning = reasoning;
        self
    }
}

/// Render a conversation snapshot for a text/markdown IM message.
pub fn render_conversation_text(view: &ConversationView, options: &TextRenderOptions) -> String {
    let locale = options.locale;
    let mut sections = Vec::new();
    if options.reasoning {
        let reasoning = truncate_chars(view.reasoning_text().trim(), options.reasoning_max_chars);
        if !reasoning.is_empty() {
            let label = locale.t("card.thinking", &[]);
            sections.push(match options.format {
                TextFormat::Markdown => format!("> **{label}**\n{}", quote_lines(&reasoning)),
                TextFormat::Plain => larkline_i18n::tr!(
                    locale,
                    "presentation.text.plain_reasoning",
                    label = label,
                    reasoning = reasoning
                ),
            });
        }
    }

    if options.show_tool_calls && !view.tools.is_empty() {
        let mut lines = vec![format!(
            "**{}**",
            locale.t("presentation.text.tool_calls", &[])
        )];
        for tool in &view.tools {
            let status = match tool.status {
                ToolViewStatus::Running => locale.t("card.tool.running", &[]),
                ToolViewStatus::Completed => locale.t("card.tool.completed", &[]),
                ToolViewStatus::Error => locale.t("card.tool.failed", &[]),
            };
            let input = summarize_tool_input(tool);
            if input.is_empty() {
                lines.push(format!("- **{}** · {status}", tool.display_name()));
            } else {
                lines.push(format!(
                    "- **{}** — {input} · {status}",
                    tool.display_name()
                ));
            }
        }
        sections.push(lines.join("\n"));
    }

    let answer = view.best_answer();
    let answer = answer.trim();
    if !answer.is_empty() {
        sections.push(answer.to_string());
    }

    for notice in &view.notices {
        sections.push(notice.clone());
    }
    if let Some(error) = &view.error {
        sections.push(error.message.clone());
    }
    match view.status {
        ConversationStatus::Running => sections.push(locale.t("presentation.status.running", &[])),
        ConversationStatus::WaitingForInteraction => {
            sections.push(locale.t("presentation.status.waiting_interaction", &[]))
        }
        ConversationStatus::Cancelled => sections.push(locale.t("card.metadata.cancelled", &[])),
        _ => {}
    }

    let mut text = sections
        .into_iter()
        .filter(|section| !section.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    text = mask_emails(&text);
    if text.trim().is_empty() {
        return String::new();
    }
    if text.chars().count() > options.max_chars {
        let suffix = locale.t("presentation.text.truncation_suffix", &[]);
        let keep = options.max_chars.saturating_sub(suffix.chars().count());
        let mut capped: String = text.chars().take(keep).collect();
        capped.push_str(&suffix);
        return capped;
    }
    text
}

pub fn render_text(view: &ConversationView, options: TextRenderOptions) -> String {
    render_conversation_text(view, &options)
}

fn quote_lines(text: &str) -> String {
    text.lines()
        .map(|line| format!("> {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn summarize_tool_input(tool: &larkline_contract::model::view_model::ToolView) -> String {
    for key in [
        "command",
        "file_path",
        "path",
        "pattern",
        "query",
        "url",
        "description",
    ] {
        if let Some(value) = tool.input.get(key).and_then(serde_json::Value::as_str) {
            let redacted = larkline_kernel::domain::redaction::redact_sensitive_text(value);
            let compact = redacted.split_whitespace().collect::<Vec<_>>().join(" ");
            return truncate_chars(&compact, 1_200);
        }
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use larkline_contract::model::view_model::{ConversationView, MessageStatus, MessageView};
    use larkline_kernel::domain::{AgentSessionRecordId, MessageRole, SessionId};

    #[test]
    fn text_answer_reasoning_tools_and_notices_render_in_order() {
        let mut view = ConversationView::new(SessionId::new("s"), AgentSessionRecordId::new("a"));
        view.messages.push(MessageView {
            id: "m1".into(),
            role: MessageRole::Assistant,
            parts: vec![
                larkline_contract::model::view_model::MessagePart::Thinking {
                    text: "plan".into(),
                },
                larkline_contract::model::view_model::MessagePart::Text {
                    text: "hello".into(),
                },
            ],
            status: MessageStatus::Completed,
            created_at: None,
            completed_at: None,
        });
        view.notices.push("retrying".into());
        let rendered =
            render_conversation_text(&view, &TextRenderOptions::default().with_reasoning(true));
        assert!(rendered.contains("思考过程"));
        assert!(rendered.contains("hello"));
        assert!(rendered.contains("retrying"));
    }

    #[test]
    fn text_process_sections_precede_answer_and_use_status_labels() {
        let mut view = ConversationView::new(SessionId::new("s"), AgentSessionRecordId::new("a"));
        view.messages.push(MessageView {
            id: "m1".into(),
            role: MessageRole::Assistant,
            parts: vec![
                larkline_contract::model::view_model::MessagePart::Thinking {
                    text: "plan".into(),
                },
                larkline_contract::model::view_model::MessagePart::Text {
                    text: "hello".into(),
                },
            ],
            status: MessageStatus::Completed,
            created_at: None,
            completed_at: None,
        });
        view.tools
            .push(larkline_contract::model::view_model::ToolView {
                id: "t1".into(),
                name: "bash".into(),
                title: Some("Run tests".into()),
                kind: Some("command".into()),
                input: serde_json::json!({"command": "cargo test\n--all"}),
                locations: vec![],
                status: ToolViewStatus::Completed,
                output: vec![],
                is_error: false,
                started_at: "2025-01-01T00:00:00Z".parse().unwrap(),
                completed_at: None,
            });
        let rendered =
            render_conversation_text(&view, &TextRenderOptions::default().with_reasoning(true));
        let thinking = rendered.find("思考过程").expect("thinking label");
        let tools = rendered.find("工具调用").expect("tools label");
        let answer = rendered.find("hello").expect("answer");
        assert!(thinking < tools && tools < answer, "{rendered}");
        assert!(
            rendered.contains("**Run tests** — cargo test --all"),
            "{rendered}"
        );
        assert!(rendered.contains("完成"), "{rendered}");
        assert!(
            !rendered.contains('✓') && !rendered.contains('✗'),
            "{rendered}"
        );
    }
}
