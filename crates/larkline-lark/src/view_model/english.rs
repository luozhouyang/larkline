//! English-localization regression tests for the card renderer.

use super::*;
use larkline_contract::model::view_model::{
    ConversationStatus, MessagePart, MessageStatus, MessageView, ToolView, ToolViewStatus,
};
use larkline_kernel::domain::ids::{AgentSessionRecordId, SessionId};
use larkline_kernel::domain::{ContentBlock, MessageRole};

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
