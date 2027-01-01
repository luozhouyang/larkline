//! Unit tests for the Feishu conversation card renderer.

use super::*;
use crate::streaming::STREAMING_ELEMENT_ID;
use larkline_contract::model::view_model::{
    ConversationStatus, ConversationView, MessagePart, MessageStatus, MessageView, ToolView,
    ToolViewStatus, UsageView,
};
use larkline_kernel::domain::agent_event::{AgentDiff, AgentPlan, DiffFile, PlanStep};
use larkline_kernel::domain::ids::{AgentSessionRecordId, SessionId};
use larkline_kernel::domain::{ContentBlock, MessageRole};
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
    assert_eq!(
        thinking["expanded"], false,
        "earlier sections stay folded while the answer streams"
    );
    let tools = running_elements
        .iter()
        .find(|element| {
            element["header"]["title"]["content"]
                .as_str()
                .is_some_and(|title| title.starts_with("工具调用"))
        })
        .expect("tools panel");
    assert_eq!(tools["tag"], "collapsible_panel");
    assert_eq!(tools["expanded"], false);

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
fn streaming_expands_only_the_current_section() {
    use larkline_kernel::domain::agent_event::AgentEvent;

    let view = folded_view(vec![
        AgentEvent::TurnStarted,
        AgentEvent::MessageStarted {
            message_id: Some("m1".into()),
            role: MessageRole::Assistant,
        },
        AgentEvent::ThinkingDelta {
            message_id: Some("m1".into()),
            text: "first thought".into(),
        },
        started_tool("tool-a", "bash", "ToolA"),
        completed_tool("tool-a"),
        AgentEvent::ThinkingDelta {
            message_id: Some("m1".into()),
            text: "second thought".into(),
        },
    ]);
    let card = render_markdown_card(&view, &CardRenderOptions::default());
    let elements = card.as_value()["body"]["elements"].as_array().unwrap();
    let thinking_panels: Vec<&serde_json::Value> = elements
        .iter()
        .filter(|element| element["header"]["title"]["content"] == "思考过程")
        .collect();
    assert_eq!(
        thinking_panels.len(),
        2,
        "each thinking block is its own section"
    );
    assert_eq!(
        thinking_panels[0]["expanded"], false,
        "the older thinking section stays collapsed"
    );
    assert_eq!(
        thinking_panels[1]["expanded"], true,
        "only the current thinking section expands"
    );
    let tools = elements
        .iter()
        .find(|element| {
            element["header"]["title"]["content"]
                .as_str()
                .is_some_and(|title| title.starts_with("工具调用"))
        })
        .expect("tools panel");
    assert_eq!(
        tools["expanded"], false,
        "a tool section with no running tool stays collapsed"
    );
}

#[test]
fn running_tool_streams_open_then_folds_into_the_same_section() {
    use larkline_kernel::domain::agent_event::AgentEvent;

    let events = || {
        vec![
            AgentEvent::TurnStarted,
            AgentEvent::MessageStarted {
                message_id: Some("m1".into()),
                role: MessageRole::Assistant,
            },
            AgentEvent::ThinkingDelta {
                message_id: Some("m1".into()),
                text: "plan".into(),
            },
            started_tool("tool-a", "bash", "ToolA"),
            completed_tool("tool-a"),
            started_tool("tool-b", "read", "ToolB"),
        ]
    };
    let find_tools = |view: &ConversationView| {
        let card = render_markdown_card(view, &CardRenderOptions::default());
        let elements = card.as_value()["body"]["elements"]
            .as_array()
            .unwrap()
            .clone();
        elements
            .into_iter()
            .find(|element| {
                element["header"]["title"]["content"]
                    .as_str()
                    .is_some_and(|title| title.starts_with("工具调用"))
            })
            .expect("tools panel")
    };

    let running_view = folded_view(events());
    let running = find_tools(&running_view);
    assert_eq!(running["expanded"], true, "running tool opens the section");
    let tools = running["elements"].as_array().unwrap();
    assert_eq!(tools.len(), 2);
    assert_eq!(
        tools[0]["header"]["title"]["content"],
        "bash · ToolA · 完成"
    );
    assert_eq!(tools[0]["expanded"], false, "previous tool stays folded");
    assert_eq!(
        tools[1]["header"]["title"]["content"],
        "read · ToolB · 运行中"
    );
    assert_eq!(tools[1]["expanded"], true, "current tool streams open");

    let mut done_events = events();
    done_events.push(completed_tool("tool-b"));
    let done_view = folded_view(done_events);
    let done = find_tools(&done_view);
    assert_eq!(
        done["expanded"], false,
        "tool section folds once no tool is running"
    );
    let tools = done["elements"].as_array().unwrap();
    assert_eq!(tools.len(), 2, "finished tool folds into the same section");
    assert_eq!(tools[0]["expanded"], false);
    assert_eq!(
        tools[1]["header"]["title"]["content"],
        "read · ToolB · 完成"
    );
    assert_eq!(tools[1]["expanded"], false);
}

#[test]
fn long_answers_split_into_sequential_cards_without_truncation() {
    let mut view = rich_view();
    view.status = ConversationStatus::Completed;
    let answer = "长".repeat(20_000);
    view.messages[0].parts.push(MessagePart::Text {
        text: answer.clone(),
    });
    let options = CardRenderOptions::default();
    let cards = render_conversation_cards(&view, &options);
    assert!(cards.len() > 1, "expected continuation cards");
    let mut combined = String::new();
    for card in &cards {
        let value = card.as_value();
        let text = serde_json::to_string(value).unwrap();
        assert!(
            text.len() <= larkline_contract::presentation::CARD_MAX_BYTES,
            "card exceeds budget: {} bytes",
            text.len()
        );
        assert!(!text.contains("内容过长，卡片已截断"), "{text}");
        for element in value["body"]["elements"].as_array().unwrap() {
            if element["tag"] == "markdown"
                && let Some(content) = element["content"].as_str()
            {
                combined.push_str(content);
            }
        }
    }
    assert!(combined.contains(&answer), "split lost answer content");
    assert!(
        combined.contains("final answer"),
        "split lost earlier answer"
    );
}

#[test]
fn very_long_answers_split_into_five_or_more_ordered_cards() {
    use larkline_contract::presentation::CARD_MAX_BYTES;

    let mut view = rich_view();
    view.status = ConversationStatus::Completed;
    let answer = (0..4000)
        .map(|index| format!("line-{index:04} {}\n", "x".repeat(40)))
        .collect::<String>();
    view.messages[0].parts.push(MessagePart::Text {
        text: answer.clone(),
    });
    let options = CardRenderOptions {
        answer_element_id: Some(STREAMING_ELEMENT_ID.into()),
        ..CardRenderOptions::default()
    };
    let cards = render_conversation_cards(&view, &options);
    assert!(cards.len() >= 5, "expected 5+ cards, got {}", cards.len());

    let mut combined = String::new();
    let mut stream_element_cards = 0usize;
    for card in &cards {
        let value = card.as_value();
        let serialized = serde_json::to_string(value).unwrap();
        assert!(
            serialized.len() <= CARD_MAX_BYTES,
            "card exceeds budget: {} bytes",
            serialized.len()
        );
        assert!(!serialized.contains("内容过长，卡片已截断"), "{serialized}");
        let mut has_stream_element = false;
        for element in value["body"]["elements"].as_array().unwrap() {
            if element["tag"] == "markdown"
                && let Some(content) = element["content"].as_str()
            {
                combined.push_str(content);
            }
            if element.get("element_id").and_then(|id| id.as_str()) == Some(STREAMING_ELEMENT_ID) {
                has_stream_element = true;
            }
        }
        if has_stream_element {
            stream_element_cards += 1;
        }
    }
    assert_eq!(
        stream_element_cards, 1,
        "only one card may carry the streaming element id"
    );
    assert!(combined.contains(&answer), "split lost answer content");
    let mut cursor = 0usize;
    for marker in [
        "line-0000",
        "line-1000",
        "line-2000",
        "line-3000",
        "line-3999",
    ] {
        let found = combined[cursor..]
            .find(marker)
            .unwrap_or_else(|| panic!("missing or out-of-order marker {marker}"));
        cursor += found + marker.len();
    }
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
    let cards = render_conversation_cards(&view, &CardRenderOptions::default());
    assert!(cards.len() > 1, "expected continuation cards");
    let mut markdown = String::new();
    let mut titles = Vec::new();
    for card in &cards {
        let text = serde_json::to_string(card.as_value()).unwrap();
        assert!(text.len() <= CARD_MAX_BYTES, "{} bytes", text.len());
        collect_card_content(card.as_value(), &mut markdown, &mut titles);
    }
    assert!(markdown.contains("final answer"), "{markdown}");
    assert!(titles.iter().any(|title| title == "思考过程"), "{titles:?}");
    assert!(
        titles.iter().any(|title| title.starts_with("工具调用")),
        "{titles:?}"
    );
    assert!(
        markdown.contains(&"思".repeat(12_000)),
        "thinking content was truncated"
    );
    assert!(!markdown.contains("内容过长，卡片已截断"));
}

fn collect_card_content(
    value: &serde_json::Value,
    markdown: &mut String,
    titles: &mut Vec<String>,
) {
    if let Some(elements) = value
        .pointer("/body/elements")
        .and_then(serde_json::Value::as_array)
    {
        for element in elements {
            collect_card_content(element, markdown, titles);
        }
        return;
    }
    match value.get("tag").and_then(serde_json::Value::as_str) {
        Some("markdown") => {
            if let Some(content) = value.get("content").and_then(serde_json::Value::as_str) {
                markdown.push_str(content);
            }
        }
        Some("collapsible_panel") => {
            if let Some(title) = value
                .pointer("/header/title/content")
                .and_then(serde_json::Value::as_str)
            {
                titles.push(title.to_string());
            }
        }
        _ => {}
    }
    if let Some(elements) = value.get("elements").and_then(serde_json::Value::as_array) {
        for element in elements {
            collect_card_content(element, markdown, titles);
        }
    }
}

#[test]
fn live_card_updates_keep_previous_sections_when_tool_and_thinking_content_grows() {
    let mut view = rich_view();
    let options = CardRenderOptions {
        metadata_note: Some("Claude Code · 运行中 · 0.1s".into()),
        stop_value: Some(json!({"action": "stop", "token": "tk"})),
        answer_element_id: Some(STREAMING_ELEMENT_ID.into()),
        ..CardRenderOptions::default()
    };
    let small = render_markdown_card(&view, &options);
    let small_text = serde_json::to_string(small.as_value()).unwrap();
    assert!(small_text.contains("思考过程"), "{small_text}");
    assert!(small_text.contains("工具调用（1）"), "{small_text}");

    view.messages[0].parts.push(MessagePart::Thinking {
        text: "思".repeat(40_000),
    });
    view.messages[0].parts.push(MessagePart::Text {
        text: "答".repeat(20_000),
    });
    for index in 0..120 {
        view.tools.push(ToolView {
            id: format!("t-growth-{index}"),
            name: format!("bash-{index}"),
            title: Some(format!("Growing tool {index}")),
            kind: Some("command".into()),
            input: json!({"command": "echo ".to_string() + &"x".repeat(1_000)}),
            locations: vec![],
            status: ToolViewStatus::Completed,
            output: vec![ContentBlock::text("y".repeat(2_000))],
            is_error: false,
            started_at: timestamp!(),
            completed_at: Some(timestamp!()),
        });
    }
    let big = render_markdown_cards(&view, &options);
    assert!(big.len() > 1, "expected continuation cards");
    let mut markdown = String::new();
    let mut titles = Vec::new();
    let mut serialized_cards = String::new();
    for card in &big {
        let text = serde_json::to_string(card.as_value()).unwrap();
        assert!(
            text.len() <= larkline_contract::presentation::CARD_MAX_BYTES,
            "{} bytes",
            text.len()
        );
        serialized_cards.push_str(&text);
        collect_card_content(card.as_value(), &mut markdown, &mut titles);
    }
    assert!(
        titles.iter().any(|title| title == "思考过程"),
        "thinking panel disappeared after growth: {titles:?}"
    );
    assert!(
        titles.iter().any(|title| title == "工具调用（121）"),
        "tools panel disappeared after growth: {titles:?}"
    );
    assert!(
        titles.iter().any(|title| title.starts_with("bash-0 ")),
        "{titles:?}"
    );
    assert!(
        titles.iter().any(|title| title.starts_with("bash-119 ")),
        "{titles:?}"
    );
    assert!(
        markdown.contains(&"思".repeat(40_000)),
        "thinking content was truncated"
    );
    assert!(
        markdown.contains(&"答".repeat(20_000)),
        "answer content was truncated"
    );
    assert_eq!(
        serialized_cards
            .matches("\"element_id\":\"stream_md\"")
            .count(),
        1,
        "only one card may carry the streaming element id"
    );
    assert!(!markdown.contains("内容过长，卡片已截断"));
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
    assert_eq!(thinking["expanded"], false);
    let tools = elements
        .iter()
        .find(|element| {
            element["header"]["title"]["content"]
                .as_str()
                .is_some_and(|title| title.starts_with("工具调用"))
        })
        .expect("tools panel");
    assert_eq!(tools["tag"], "collapsible_panel");
    assert_eq!(tools["expanded"], false);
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
    view.status = ConversationStatus::Running;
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
    let tool_elements = tools["elements"].as_array().unwrap();
    assert_eq!(tool_elements.len(), 2);
    let done = &tool_elements[0];
    assert_eq!(done["tag"], "collapsible_panel");
    assert_eq!(done["expanded"], false, "finished tools are folded");
    assert_eq!(
        done["header"]["title"]["content"],
        "bash · Run tests · 完成"
    );
    assert_eq!(done["header"]["icon"]["token"], "check_outlined");
    assert_eq!(done["header"]["icon"]["color"], "green");
    let body = done["elements"][0]["content"].as_str().unwrap();
    assert!(body.contains("```bash\ncargo test\n--all\n```"), "{body}");
    assert!(
        body.contains("```plain_text\nline one\nline two\n```"),
        "{body}"
    );
    let running = &tool_elements[1];
    assert_eq!(running["tag"], "collapsible_panel");
    assert_eq!(running["expanded"], true, "the running tool streams open");
    assert_eq!(running["header"]["title"]["content"], "read · 运行中");
    assert_eq!(running["header"]["icon"]["token"], "loading_outlined");
    assert_eq!(running["header"]["icon"]["color"], "blue");
    let read = running["elements"][0]["content"].as_str().unwrap();
    assert!(
        read.contains("```json\n{\n  \"path\": \"src/lib.rs\",\n  \"offset\": 10\n}\n```"),
        "{read}"
    );
}

#[test]
fn plan_steps_use_feishu_status_icons() {
    let mut view = base_view();
    view.plan = Some(AgentPlan {
        steps: vec![
            PlanStep {
                title: "done step".into(),
                status: "completed".into(),
            },
            PlanStep {
                title: "active step".into(),
                status: "running".into(),
            },
            PlanStep {
                title: "cancelled step".into(),
                status: "cancelled".into(),
            },
            PlanStep {
                title: "failed step".into(),
                status: "failed".into(),
            },
            PlanStep {
                title: "pending step".into(),
                status: "pending".into(),
            },
        ],
    });
    let card = render_conversation_card(&view, &CardRenderOptions::default());
    let elements = card.as_value()["body"]["elements"].as_array().unwrap();
    let step = |title: &str| {
        elements
            .iter()
            .find(|element| {
                element["content"]
                    .as_str()
                    .is_some_and(|content| content.starts_with(title))
            })
            .unwrap_or_else(|| panic!("missing plan step {title}"))
    };
    for (title, token, color) in [
        ("done step", "check_outlined", "green"),
        ("active step", "loading_outlined", "blue"),
        ("cancelled step", "reduce_outlined", "grey"),
        ("failed step", "close_outlined", "red"),
        ("pending step", "ellipse_outlined", "grey"),
    ] {
        let element = step(title);
        assert_eq!(element["icon"]["tag"], "standard_icon", "{element}");
        assert_eq!(element["icon"]["token"], token, "{element}");
        assert_eq!(element["icon"]["color"], color, "{element}");
    }
    let text = serde_json::to_string(card.as_value()).unwrap();
    for glyph in ['✓', '✗', '○'] {
        assert!(!text.contains(glyph), "{glyph}: {text}");
    }
    assert!(!text.contains("…"), "{text}");
}

#[test]
fn markdown_card_renders_paused_note_and_drops_stop_button() {
    let mut view = rich_view();
    view.status = ConversationStatus::Running;
    let card = render_markdown_card(
        &view,
        &CardRenderOptions {
            stop_value: Some(json!({"action": "stop"})),
            summary_override: Some("已暂停更新".into()),
            trailing_note: Some(
                "任务仍在运行，过程消息已停止更新；完成后会单独发送最终答案。".into(),
            ),
            ..CardRenderOptions::default()
        },
    );
    let text = serde_json::to_string(card.as_value()).unwrap();
    assert!(text.contains("已暂停更新"), "{text}");
    assert!(text.contains("任务仍在运行，过程消息已停止更新"), "{text}");
    let elements = card.as_value()["body"]["elements"].as_array().unwrap();
    assert!(elements.iter().all(|element| element["tag"] != "button"));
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

fn folded_view(events: Vec<larkline_kernel::domain::agent_event::AgentEvent>) -> ConversationView {
    use larkline_kernel::domain::agent_event::AgentEventEnvelope;
    use larkline_kernel::domain::ids::{EventId, ProviderId, TurnId};

    let mut view = base_view();
    let turn = TurnId::new("turn-1");
    for (index, event) in events.into_iter().enumerate() {
        let envelope = AgentEventEnvelope {
            event_id: EventId::new(format!("evt-{}", index + 1)),
            session_id: view.session_id.clone(),
            agent_session_id: view.agent_session_id.clone(),
            turn_id: Some(turn.clone()),
            provider_id: ProviderId::new("claude"),
            sequence: index as u64 + 1,
            occurred_at: timestamp!(),
            event,
            native: None,
        };
        view.apply(&envelope).unwrap();
    }
    view
}

fn started_tool(
    id: &str,
    name: &str,
    title: &str,
) -> larkline_kernel::domain::agent_event::AgentEvent {
    larkline_kernel::domain::agent_event::AgentEvent::ToolStarted {
        tool: larkline_kernel::domain::agent_event::ToolInfo {
            tool_call_id: id.into(),
            name: name.into(),
            title: Some(title.into()),
            kind: Some("command".into()),
            input: json!({ "command": format!("run {name}") }),
            locations: vec![],
        },
    }
}

fn completed_tool(id: &str) -> larkline_kernel::domain::agent_event::AgentEvent {
    larkline_kernel::domain::agent_event::AgentEvent::ToolCompleted {
        tool_call_id: id.into(),
        result: larkline_kernel::domain::agent_event::ToolResult::text("ok", false),
    }
}

#[test]
fn card_preserves_interleaved_thinking_tools_text_and_notices_order() {
    use larkline_kernel::domain::agent_event::AgentEvent;

    let view = folded_view(vec![
        AgentEvent::TurnStarted,
        AgentEvent::MessageStarted {
            message_id: Some("m1".into()),
            role: MessageRole::Assistant,
        },
        AgentEvent::ThinkingDelta {
            message_id: Some("m1".into()),
            text: "plan".into(),
        },
        started_tool("tool-a", "bash", "ToolA"),
        completed_tool("tool-a"),
        AgentEvent::TextDelta {
            message_id: Some("m1".into()),
            text: "first answer".into(),
        },
        started_tool("tool-b", "read", "ToolB"),
        completed_tool("tool-b"),
        AgentEvent::Notice {
            message: "mid notice".into(),
        },
        AgentEvent::TextDelta {
            message_id: Some("m1".into()),
            text: "second answer".into(),
        },
        AgentEvent::Notice {
            message: "final notice".into(),
        },
    ]);
    let options = CardRenderOptions {
        answer_element_id: Some("stream_md".into()),
        ..CardRenderOptions::default()
    };
    for (markdown, card) in [
        (true, render_markdown_card(&view, &options)),
        (false, render_conversation_card(&view, &options)),
    ] {
        let elements = card.as_value()["body"]["elements"].as_array().unwrap();
        let sequence: Vec<&str> = elements
            .iter()
            .filter_map(|element| {
                if let Some(title) = element["header"]["title"]["content"].as_str() {
                    if title == "思考过程" {
                        return Some("thinking");
                    }
                    if title.starts_with("工具调用") {
                        let nested: String = element["elements"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|tool| tool["header"]["title"]["content"].as_str())
                            .collect::<Vec<_>>()
                            .join(" ");
                        if nested.contains("ToolA") {
                            return Some("tool-a");
                        }
                        if nested.contains("ToolB") {
                            return Some("tool-b");
                        }
                        return Some("tools");
                    }
                    return None;
                }
                let content = element["content"].as_str()?;
                if content.contains("first answer") {
                    Some("text-first")
                } else if content.contains("second answer") {
                    Some("text-second")
                } else if content.contains("mid notice") {
                    Some("notice-mid")
                } else if content.contains("final notice") {
                    Some("notice-final")
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(
            sequence,
            vec![
                "thinking",
                "tool-a",
                "text-first",
                "tool-b",
                "notice-mid",
                "text-second",
                "notice-final",
            ],
            "markdown_mode={markdown}"
        );
        let answer_with_id = elements
            .iter()
            .filter(|element| element.get("element_id").is_some())
            .collect::<Vec<_>>();
        assert_eq!(answer_with_id.len(), 1, "markdown_mode={markdown}");
        assert!(
            answer_with_id[0]["content"]
                .as_str()
                .unwrap_or_default()
                .contains("second answer"),
            "markdown_mode={markdown}"
        );
    }
}

#[test]
fn split_cards_remain_within_card_max_bytes_after_enable_streaming() {
    use larkline_contract::presentation::CARD_MAX_BYTES;

    let mut view = rich_view();
    view.messages[0].parts.push(MessagePart::Text {
        text: "word ".repeat(15_000),
    });
    let cards = render_markdown_cards(&view, &CardRenderOptions::default());
    assert!(cards.len() > 1);
    for (idx, rendered) in cards.iter().enumerate() {
        let sdk_card = lark_channel::Card::from_value(rendered.as_value().clone()).unwrap();
        let streaming = crate::enable_streaming(sdk_card).unwrap();
        let bytes = serde_json::to_vec(streaming.as_value()).unwrap().len();
        assert!(
            bytes <= CARD_MAX_BYTES,
            "streaming card {idx} exceeded CARD_MAX_BYTES ({bytes} > {CARD_MAX_BYTES})"
        );
    }
}

#[test]
fn trim_answer_text_never_inflates_short_markdown_elements() {
    use super::elements::trim_answer_text;

    let elements: Vec<serde_json::Value> = (0..40)
        .map(|i| json!({ "tag": "markdown", "content": format!("x{i}") }))
        .collect();
    let card = json!({
        "schema": "2.0",
        "body": { "elements": elements }
    });
    let before = serde_json::to_vec(&card).unwrap().len();
    let cap = before.saturating_sub(80);
    let trimmed = trim_answer_text(card, cap, larkline_i18n::Localizer::default());
    let after = serde_json::to_vec(&trimmed).unwrap().len();
    assert!(
        after <= cap,
        "trim_answer_text must monotonically shrink short elements ({after} <= {cap})"
    );
    assert!(after < before);
}

#[test]
fn interaction_section_expands_while_pending_and_collapses_in_timeline_order_once_resolved() {
    use larkline_contract::model::view_model::TimelineEntry;
    use larkline_kernel::domain::ProviderId;
    use larkline_kernel::domain::ids::{InteractionId, TurnId};
    use larkline_kernel::domain::interaction::{
        InteractionPayload, InteractionStatus, PermissionKind, PermissionOption, PermissionRequest,
    };
    use larkline_kernel::domain::permission::PermissionOptionKind;

    let interaction_id = InteractionId::new("perm-1");
    let mut view =
        ConversationView::new(SessionId::new("s-int"), AgentSessionRecordId::new("a-int"));
    view.status = ConversationStatus::WaitingForInteraction;
    view.interactions
        .push(larkline_contract::model::view_model::InteractionView {
            id: interaction_id.clone(),
            provider_id: ProviderId::new("claude"),
            turn_id: TurnId::new("t-int"),
            status: InteractionStatus::Pending,
            payload: InteractionPayload::Permission(PermissionRequest {
                id: interaction_id.clone(),
                session_id: SessionId::new("s-int"),
                agent_session_id: AgentSessionRecordId::new("a-int"),
                provider_id: ProviderId::new("claude"),
                turn_id: TurnId::new("t-int"),
                kind: PermissionKind::Command,
                title: "Run cargo test".into(),
                description: Some("Execute workspace test suite".into()),
                resource: None,
                command: Some("cargo test".into()),
                options: vec![PermissionOption {
                    id: "allow".into(),
                    label: "允许".into(),
                    kind: PermissionOptionKind::AllowOnce,
                    description: None,
                    provider_option_id: None,
                }],
                expires_at: None,
            }),
            requested_at: timestamp!(),
            resolved_at: None,
        });
    view.timeline.push(TimelineEntry::Interaction {
        interaction_id: interaction_id.clone(),
    });

    // While pending, both the outer section and the pending item are expanded.
    let pending_card = render_markdown_card(&view, &CardRenderOptions::default());
    let pending_els = pending_card.as_value()["body"]["elements"]
        .as_array()
        .unwrap();
    let pending_section = pending_els
        .iter()
        .find(|el| el["header"]["title"]["content"] == "交互请求（1）")
        .expect("pending interaction collapsible_panel");
    assert_eq!(pending_section["tag"], "collapsible_panel");
    assert_eq!(pending_section["expanded"], true);
    assert_eq!(pending_section["header"]["icon"]["token"], "lock_outlined");
    let pending_item = &pending_section["elements"][0];
    assert_eq!(pending_item["tag"], "collapsible_panel");
    assert_eq!(pending_item["expanded"], true);
    assert_eq!(pending_item["header"]["icon"]["token"], "loading_outlined");
    assert_eq!(pending_item["header"]["icon"]["color"], "orange");

    // Once authorized and answer text arrives, the interaction section folds
    // closed and stays ahead of the final answer in timeline order.
    assert!(view.resolve_interaction(&interaction_id, InteractionStatus::Responded, timestamp!()));
    view.messages.push(MessageView {
        id: "m-final".into(),
        role: MessageRole::Assistant,
        parts: vec![MessagePart::Text {
            text: "Done running tests.".into(),
        }],
        status: MessageStatus::Streaming,
        created_at: None,
        completed_at: None,
    });
    view.timeline.push(TimelineEntry::MessagePart {
        message_index: 0,
        part_index: 0,
    });

    let resolved_card = render_markdown_card(&view, &CardRenderOptions::default());
    let resolved_els = resolved_card.as_value()["body"]["elements"]
        .as_array()
        .unwrap();
    let interaction_pos = resolved_els
        .iter()
        .position(|el| el["header"]["title"]["content"] == "交互请求（1）")
        .expect("resolved interaction collapsible_panel");
    let answer_pos = resolved_els
        .iter()
        .position(|el| {
            el["tag"] == "markdown"
                && el["content"]
                    .as_str()
                    .is_some_and(|c| c.contains("Done running tests."))
        })
        .expect("answer markdown");
    assert!(
        interaction_pos < answer_pos,
        "interaction section must remain before subsequent answer text ({interaction_pos} < {answer_pos})"
    );
    let resolved_section = &resolved_els[interaction_pos];
    assert_eq!(resolved_section["expanded"], false);
    let resolved_item = &resolved_section["elements"][0];
    assert_eq!(resolved_item["expanded"], false);
    assert_eq!(resolved_item["header"]["icon"]["token"], "check_outlined");
    assert_eq!(resolved_item["header"]["icon"]["color"], "green");
}
