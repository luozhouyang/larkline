//! Feishu-facing rendering of the unified [`ConversationView`].
//!
//! This module consumes only the platform-neutral view model folded by the
//! core event pipeline. It never reads provider-native payloads, ACP wire
//! types or agent driver internals: what is not represented in
//! `ConversationView` cannot leak into a card.

use larkline_core::domain::card::{CardBlock, CardSpec};
use larkline_core::domain::view_model::{
    ConversationStatus, ConversationView, InteractionView, MessagePart, ToolView, ToolViewStatus,
    UsageView,
};
use larkline_kernel::domain::MessageRole;
use larkline_kernel::domain::card::RenderedCard;
use larkline_kernel::domain::interaction::{InteractionPayload, InteractionStatus};
use serde_json::{Value, json};

const MAX_INPUT_CHARS: usize = 180;
const MAX_OUTPUT_CHARS: usize = 500;

/// Card title for a conversation snapshot.
pub fn conversation_title(view: &ConversationView) -> String {
    format!("Agent 会话 · {}", status_label(view.status))
}

/// Renders a conversation snapshot to the existing platform-neutral card
/// model (`CardSpec` / `CardBlock`).
pub fn render_conversation(view: &ConversationView) -> CardSpec {
    CardSpec::Custom {
        title: conversation_title(view),
        blocks: render_conversation_blocks(view),
    }
}

/// Renders the ordered card blocks for a conversation snapshot.
///
/// Section order: answer, thinking, tools, plan, diff, usage, interactions,
/// notices, error, and the streaming/terminal footer. Empty conversations
/// always produce at least one placeholder block.
pub fn render_conversation_blocks(view: &ConversationView) -> Vec<CardBlock> {
    let mut blocks = Vec::new();

    let mut answers = Vec::new();
    for message in &view.messages {
        for part in &message.parts {
            match part {
                MessagePart::Text { text } if !text.is_empty() => {
                    answers.push(with_role(message.role, text));
                }
                MessagePart::Content { block } => {
                    if let Some(rendered) = content_block_text(block)
                        && !rendered.is_empty()
                    {
                        answers.push(with_role(message.role, &rendered));
                    }
                }
                _ => {}
            }
        }
    }
    if !answers.is_empty() {
        blocks.push(CardBlock::Markdown(format!(
            "**回答**\n{}",
            answers.join("\n\n")
        )));
    }

    let mut thinking = Vec::new();
    for message in &view.messages {
        for part in &message.parts {
            if let MessagePart::Thinking { text } = part
                && !text.is_empty()
            {
                thinking.push(text.trim().to_string());
            }
        }
    }
    if !thinking.is_empty() {
        blocks.push(CardBlock::Markdown(format!(
            "**思考**\n{}",
            thinking.join("\n\n")
        )));
    }

    if !view.tools.is_empty() {
        let mut lines = vec!["**工具调用**".to_string()];
        for tool in &view.tools {
            lines.push(render_tool(tool));
        }
        blocks.push(CardBlock::Markdown(lines.join("\n")));
    }

    if let Some(plan) = &view.plan {
        let mut lines = vec!["**计划**".to_string()];
        if plan.steps.is_empty() {
            lines.push("（暂无步骤）".to_string());
        }
        for step in &plan.steps {
            let marker = match step.status.as_str() {
                "completed" | "done" => "✅",
                "in_progress" | "running" => "⏳",
                "cancelled" | "canceled" => "⏹",
                "failed" | "error" => "❌",
                _ => "⬜",
            };
            lines.push(format!("- {marker} {}（{}）", step.title, step.status));
        }
        blocks.push(CardBlock::Markdown(lines.join("\n")));
    }

    if let Some(diff) = &view.diff {
        let mut lines = vec!["**变更**".to_string()];
        if diff.files.is_empty() {
            lines.push("（无文件变更）".to_string());
        }
        for file in &diff.files {
            let added = file.new_text.lines().count();
            match &file.old_text {
                Some(old) => lines.push(format!(
                    "- `{}`（{} → {} 行）",
                    file.path,
                    old.lines().count(),
                    added
                )),
                None => lines.push(format!("- `{}`（新增 {} 行）", file.path, added)),
            }
        }
        blocks.push(CardBlock::Markdown(lines.join("\n")));
    }

    if view.usage.has_data() {
        blocks.push(CardBlock::Markdown(format!(
            "**用量**\n{}",
            render_usage(&view.usage)
        )));
    }

    if !view.interactions.is_empty() {
        let mut lines = vec!["**交互**".to_string()];
        for interaction in &view.interactions {
            lines.push(render_interaction(interaction));
        }
        blocks.push(CardBlock::Markdown(lines.join("\n")));
    }

    if !view.notices.is_empty() {
        let mut lines = vec!["**提示**".to_string()];
        for notice in &view.notices {
            lines.push(format!("- {notice}"));
        }
        blocks.push(CardBlock::Markdown(lines.join("\n")));
    }

    if let Some(error) = &view.error {
        blocks.push(CardBlock::Markdown(format!("**错误**\n{}", error.message)));
    }

    if view.is_empty() {
        blocks.push(CardBlock::Markdown(
            empty_state_text(view.status).to_string(),
        ));
    }

    if view.status.is_active() {
        blocks.push(CardBlock::Markdown(
            streaming_state_text(view.status).to_string(),
        ));
    } else if view.status.is_terminal() {
        blocks.push(CardBlock::Markdown(format!(
            "---\n{}",
            terminal_state_text(view.status)
        )));
    }

    if blocks.is_empty() {
        blocks.push(CardBlock::Text("（暂无内容）".to_string()));
    }
    blocks
}

/// Renders a conversation snapshot directly as a CardKit 2.0 payload.
///
/// Adapters can send the returned [`RenderedCard`] to Feishu without
/// re-reading any native event data.
pub fn render_conversation_card(view: &ConversationView) -> RenderedCard {
    let title = conversation_title(view);
    let blocks = render_conversation_blocks(view);
    let elements: Vec<Value> = blocks.iter().map(card_block_element).collect();
    let value = json!({
        "schema": "2.0",
        "config": {
            "update_multi": true,
            "summary": { "content": title }
        },
        "body": { "elements": elements }
    });
    RenderedCard::from_value(value).expect("conversation card must be valid schema 2.0")
}

fn card_block_element(block: &CardBlock) -> Value {
    match block {
        CardBlock::Text(text) => json!({ "tag": "markdown", "content": text }),
        CardBlock::Markdown(markdown) => json!({ "tag": "markdown", "content": markdown }),
        CardBlock::Button(button) => json!({
            "tag": "markdown",
            "content": format!("[{}]", button.label)
        }),
        CardBlock::Form(form) => json!({
            "tag": "markdown",
            "content": format!("[表单：{}]", form.fields.iter().map(|field| field.label.as_str()).collect::<Vec<_>>().join(" / "))
        }),
    }
}

fn status_label(status: ConversationStatus) -> &'static str {
    match status {
        ConversationStatus::Idle => "空闲",
        ConversationStatus::Running => "运行中",
        ConversationStatus::WaitingForInteraction => "等待交互",
        ConversationStatus::Completed => "已完成",
        ConversationStatus::Failed => "失败",
        ConversationStatus::Cancelled => "已取消",
    }
}

fn empty_state_text(status: ConversationStatus) -> &'static str {
    match status {
        ConversationStatus::Running => "⏳ 正在等待模型响应…",
        ConversationStatus::WaitingForInteraction => "⏳ 等待用户处理交互…",
        ConversationStatus::Completed => "（未返回内容）",
        ConversationStatus::Failed => "❌ 运行失败，未返回内容",
        ConversationStatus::Cancelled => "⏹ 已取消，未返回内容",
        ConversationStatus::Idle => "（暂无内容）",
    }
}

fn streaming_state_text(status: ConversationStatus) -> &'static str {
    match status {
        ConversationStatus::WaitingForInteraction => "⏳ 等待用户处理交互…",
        _ => "⏳ 正在生成…",
    }
}

fn terminal_state_text(status: ConversationStatus) -> &'static str {
    match status {
        ConversationStatus::Completed => "✅ 已完成",
        ConversationStatus::Failed => "❌ 运行失败",
        ConversationStatus::Cancelled => "⏹ 已取消",
        _ => "",
    }
}

fn with_role(role: MessageRole, content: &str) -> String {
    match role {
        MessageRole::Assistant => content.to_string(),
        MessageRole::User => format!("**用户**\n{content}"),
        MessageRole::System => format!("**系统**\n{content}"),
        MessageRole::Tool => format!("**工具**\n{content}"),
    }
}

fn render_tool(tool: &ToolView) -> String {
    let (icon, status) = match tool.status {
        ToolViewStatus::Running => ("⏳", "运行中"),
        ToolViewStatus::Completed => ("✅", "完成"),
        ToolViewStatus::Error => ("❌", "失败"),
    };
    let mut out = format!(
        "- {icon} **{}**（{status}）",
        single_line(tool.display_name(), 120)
    );
    if let Some(input) = summarize_input(&tool.input) {
        out.push_str(&format!("\n  输入：`{input}`"));
    }
    if !tool.output.is_empty() {
        let rendered: Vec<String> = tool
            .output
            .iter()
            .filter_map(content_block_text)
            .filter(|text| !text.is_empty())
            .collect();
        if !rendered.is_empty() {
            let joined = rendered.join("\n");
            out.push_str(&format!(
                "\n  输出：{}",
                single_line(&joined, MAX_OUTPUT_CHARS)
            ));
        }
    } else if tool.is_error {
        out.push_str("\n  输出：执行失败");
    }
    out
}

fn render_usage(usage: &UsageView) -> String {
    let mut parts = Vec::new();
    if let Some(value) = usage.input_tokens {
        parts.push(format!("输入 {value}"));
    }
    if let Some(value) = usage.output_tokens {
        parts.push(format!("输出 {value}"));
    }
    if let Some(value) = usage.cached_input_tokens {
        parts.push(format!("缓存 {value}"));
    }
    if let Some(value) = usage.reasoning_output_tokens {
        parts.push(format!("推理 {value}"));
    }
    if let Some(cost) = usage.cost_usd {
        parts.push(format!("费用 ${cost:.4}"));
    }
    parts.join(" · ")
}

fn render_interaction(interaction: &InteractionView) -> String {
    let status = match interaction.status {
        InteractionStatus::Pending => "⏳ 等待中",
        InteractionStatus::Resolving => "⏳ 处理中",
        InteractionStatus::Responded => "✅ 已响应",
        InteractionStatus::Expired => "⌛ 已过期",
        InteractionStatus::Cancelled => "⏹ 已取消",
        InteractionStatus::Failed => "❌ 失败",
    };
    match &interaction.payload {
        InteractionPayload::Permission(request) => {
            let mut lines = vec![format!(
                "- {status} **权限请求**：{}",
                single_line(&request.title, 160)
            )];
            if let Some(description) = &request.description {
                lines.push(format!("  {}", single_line(description, 240)));
            }
            if let Some(resource) = &request.resource {
                lines.push(format!("  资源：`{}`", single_line(resource, 160)));
            }
            if let Some(command) = &request.command {
                lines.push(format!("  命令：`{}`", single_line(command, 160)));
            }
            if !request.options.is_empty() {
                let labels = request
                    .options
                    .iter()
                    .map(|option| option.label.as_str())
                    .collect::<Vec<_>>()
                    .join(" / ");
                lines.push(format!("  选项：{labels}"));
            }
            lines.join("\n")
        }
        InteractionPayload::Question(request) => {
            let mut lines = vec![format!(
                "- {status} **用户提问**：{}",
                single_line(&request.title, 160)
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
                        "  - {}（{}）",
                        single_line(&question.question, 200),
                        labels
                    ));
                }
            }
            lines.join("\n")
        }
    }
}

fn content_block_text(block: &larkline_kernel::domain::ContentBlock) -> Option<String> {
    use larkline_kernel::domain::ContentBlock;
    match block {
        ContentBlock::Text { text } => Some(text.clone()),
        ContentBlock::Image { alt, .. } => Some(match alt {
            Some(alt) if !alt.is_empty() => format!("[图片：{alt}]"),
            _ => "[图片]".to_string(),
        }),
        ContentBlock::Resource { uri, .. } => Some(format!("[资源] {uri}")),
        ContentBlock::File { name, .. } => Some(format!("[文件] {name}")),
        ContentBlock::Json { value } => Some(format!(
            "`{}`",
            single_line(&value.to_string(), MAX_INPUT_CHARS)
        )),
    }
}

fn summarize_input(input: &Value) -> Option<String> {
    match input {
        Value::Null => None,
        Value::String(text) => Some(single_line(text, MAX_INPUT_CHARS)),
        other => Some(single_line(&other.to_string(), MAX_INPUT_CHARS)),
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
    use larkline_core::domain::agent_event::{AgentDiff, AgentPlan, DiffFile, PlanStep};
    use larkline_core::domain::view_model::{
        ConversationView, InteractionView, MessageStatus, MessageView, ToolView, ToolViewStatus,
        UsageView,
    };
    use larkline_kernel::domain::agent_event::ContentBlock;
    use larkline_kernel::domain::ids::{
        AgentSessionRecordId, InteractionId, ProviderId, SessionId, TurnId,
    };
    use larkline_kernel::domain::interaction::{
        InteractionPayload, PermissionKind, PermissionOption, PermissionRequest, QuestionOption,
        QuestionRequest, UserQuestion,
    };
    use larkline_kernel::domain::permission::PermissionOptionKind;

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

    fn joined(blocks: &[CardBlock]) -> String {
        blocks
            .iter()
            .map(|block| match block {
                CardBlock::Text(text) => text.clone(),
                CardBlock::Markdown(markdown) => markdown.clone(),
                CardBlock::Button(button) => button.label.clone(),
                CardBlock::Form(form) => form
                    .fields
                    .iter()
                    .map(|field| field.label.clone())
                    .collect::<Vec<_>>()
                    .join(" "),
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn rich_view() -> ConversationView {
        let mut view = base_view();
        view.status = ConversationStatus::Running;
        view.version = 7;
        view.messages.push(MessageView {
            id: "m1".into(),
            role: MessageRole::Assistant,
            parts: vec![
                MessagePart::Thinking {
                    text: "consider the tests".into(),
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
        let turn = TurnId::new("turn-1");
        view.interactions.push(InteractionView {
            id: InteractionId::new("perm-1"),
            provider_id: ProviderId::new("pi"),
            turn_id: turn.clone(),
            status: InteractionStatus::Pending,
            payload: InteractionPayload::Permission(PermissionRequest {
                id: InteractionId::new("perm-1"),
                session_id: SessionId::new("sess-1"),
                agent_session_id: AgentSessionRecordId::new("agent-1"),
                turn_id: turn.clone(),
                provider_id: ProviderId::new("pi"),
                kind: PermissionKind::Tool,
                title: "Run command".into(),
                description: Some("Needs shell access".into()),
                resource: None,
                command: Some("cargo test".into()),
                options: vec![PermissionOption {
                    id: "allow".into(),
                    label: "允许".into(),
                    kind: PermissionOptionKind::AllowOnce,
                    provider_option_id: None,
                    description: None,
                }],
                expires_at: None,
            }),
            requested_at: timestamp!(),
            resolved_at: None,
        });
        view.interactions.push(InteractionView {
            id: InteractionId::new("q-1"),
            provider_id: ProviderId::new("pi"),
            turn_id: turn,
            status: InteractionStatus::Pending,
            payload: InteractionPayload::Question(QuestionRequest {
                id: InteractionId::new("q-1"),
                session_id: SessionId::new("sess-1"),
                agent_session_id: AgentSessionRecordId::new("agent-1"),
                turn_id: TurnId::new("turn-1"),
                provider_id: ProviderId::new("pi"),
                title: "Pick a mode".into(),
                questions: vec![UserQuestion {
                    id: "q".into(),
                    header: None,
                    question: "Which mode?".into(),
                    options: vec![QuestionOption {
                        label: "fast".into(),
                        description: None,
                    }],
                    multi_select: false,
                    is_other: false,
                    is_secret: false,
                }],
                expires_at: None,
            }),
            requested_at: timestamp!(),
            resolved_at: None,
        });
        view
    }

    #[test]
    fn renders_all_sections_in_order() {
        let view = rich_view();
        let blocks = render_conversation_blocks(&view);
        let text = joined(&blocks);
        for needle in [
            "**回答**",
            "final answer",
            "**思考**",
            "consider the tests",
            "**工具调用**",
            "Run tests",
            "all green",
            "**计划**",
            "Write tests",
            "**变更**",
            "src/lib.rs",
            "**用量**",
            "输入 10",
            "输出 20",
            "**交互**",
            "Run command",
            "Which mode?",
        ] {
            assert!(text.contains(needle), "missing {needle:?} in:\n{text}");
        }
        let positions: Vec<usize> = [
            "**回答**",
            "**思考**",
            "**工具调用**",
            "**计划**",
            "**变更**",
            "**用量**",
            "**交互**",
        ]
        .iter()
        .map(|needle| text.find(needle).unwrap())
        .collect();
        let mut sorted = positions.clone();
        sorted.sort();
        assert_eq!(positions, sorted);
        // Streaming view carries a non-terminal footer.
        assert!(text.contains("正在生成"));
        assert!(!text.contains("已完成"));
    }

    #[test]
    fn renders_card_spec_and_cardkit_payload() {
        let view = rich_view();
        let spec = render_conversation(&view);
        match spec {
            CardSpec::Custom { title, blocks } => {
                assert!(title.contains("运行中"));
                assert!(blocks.len() >= 7);
            }
            other => panic!("unexpected spec: {other:?}"),
        }
        let card = render_conversation_card(&view);
        assert_eq!(card.as_value()["schema"], "2.0");
        let elements = card.as_value()["body"]["elements"].as_array().unwrap();
        assert_eq!(elements.len(), render_conversation_blocks(&view).len());
        assert!(elements.iter().any(|element| {
            element["content"]
                .as_str()
                .is_some_and(|content| content.contains("final answer"))
        }));
    }

    #[test]
    fn renders_empty_streaming_and_terminal_states() {
        let mut empty = base_view();
        let text = joined(&render_conversation_blocks(&empty));
        assert!(text.contains("暂无内容"), "{text}");

        empty.status = ConversationStatus::Running;
        let streaming = joined(&render_conversation_blocks(&empty));
        assert!(streaming.contains("正在等待模型响应"), "{streaming}");
        assert!(streaming.contains("正在生成"), "{streaming}");

        empty.status = ConversationStatus::Completed;
        let completed = joined(&render_conversation_blocks(&empty));
        assert!(completed.contains("未返回内容"), "{completed}");
        assert!(completed.contains("已完成"), "{completed}");
        assert!(!completed.contains("正在生成"), "{completed}");

        let mut failed = base_view();
        failed.status = ConversationStatus::Failed;
        failed.error = Some(larkline_kernel::domain::AgentError::new("kaboom"));
        let text = joined(&render_conversation_blocks(&failed));
        assert!(text.contains("kaboom"), "{text}");
        assert!(text.contains("运行失败"), "{text}");

        let mut cancelled = base_view();
        cancelled.status = ConversationStatus::Cancelled;
        let text = joined(&render_conversation_blocks(&cancelled));
        assert!(text.contains("已取消"), "{text}");
        assert!(!text.contains("正在生成"), "{text}");
    }

    #[test]
    fn renders_tool_error_and_content_blocks() {
        let mut view = base_view();
        view.status = ConversationStatus::Running;
        view.messages.push(MessageView {
            id: "m1".into(),
            role: MessageRole::Assistant,
            parts: vec![MessagePart::Content {
                block: ContentBlock::Image {
                    source: larkline_kernel::domain::ImageSource::Url {
                        url: "https://example.com/a.png".into(),
                    },
                    alt: Some("screenshot".into()),
                },
            }],
            status: MessageStatus::Completed,
            created_at: None,
            completed_at: None,
        });
        view.tools.push(ToolView {
            id: "t1".into(),
            name: "read".into(),
            title: None,
            kind: None,
            input: Value::Null,
            locations: vec![],
            status: ToolViewStatus::Error,
            output: vec![ContentBlock::text("permission denied")],
            is_error: true,
            started_at: timestamp!(),
            completed_at: Some(timestamp!()),
        });
        let text = joined(&render_conversation_blocks(&view));
        assert!(text.contains("[图片：screenshot]"), "{text}");
        assert!(text.contains("失败"), "{text}");
        assert!(text.contains("permission denied"), "{text}");
        assert!(has_visible_sections(&view));
    }
}
