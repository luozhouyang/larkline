use super::*;
use larkline_core::domain::{AgentEvent, TerminationReason};
use serde_json::json;
use std::time::Duration;

// ---- fold -----------------------------------------------------------------

fn applied(events: &[AgentEvent]) -> RunView {
    let mut view = RunView::default();
    for event in events {
        view.apply(event);
    }
    view
}

fn text(delta: &str) -> AgentEvent {
    AgentEvent::Text {
        delta: delta.into(),
    }
}

fn thinking(delta: &str) -> AgentEvent {
    AgentEvent::Thinking {
        delta: delta.into(),
    }
}

fn tool_use(id: &str, name: &str, input: serde_json::Value) -> AgentEvent {
    AgentEvent::ToolUse {
        id: id.into(),
        name: name.into(),
        input,
    }
}

fn tool_result(id: &str, output: &str, is_error: bool) -> AgentEvent {
    AgentEvent::ToolResult {
        id: id.into(),
        output: output.into(),
        is_error,
    }
}

fn done(reason: TerminationReason) -> AgentEvent {
    AgentEvent::Done {
        session_id: None,
        thread_id: None,
        termination_reason: reason,
    }
}

fn error(message: &str, reason: TerminationReason) -> AgentEvent {
    AgentEvent::Error {
        message: message.into(),
        termination_reason: reason,
    }
}

#[test]
fn folds_text_reasoning_and_tools() {
    let mut view = RunView::default();
    view.apply(&text("hello "));
    view.apply(&thinking("thinking"));
    view.apply(&tool_use("t1", "Bash", json!({ "command": "ls -la" })));
    view.apply(&done(TerminationReason::Normal));

    assert_eq!(view.best_answer(), "hello ");
    assert_eq!(view.session_key(), None);
    assert_eq!(view.tools.len(), 1);
    assert!(view.finished);
    assert!(stats_contains(&view, "2.0s"));

    // The blocks interleave text and tools in event order.
    assert_eq!(
        view.blocks,
        vec![
            Block::Text {
                content: "hello ".into(),
                streaming: false,
            },
            Block::Tool(0),
        ]
    );
    assert_eq!(view.tool_calls[0].name, "Bash");
    assert_eq!(view.tool_calls[0].status, ToolStatus::Running);
    assert_eq!(view.terminal(), Terminal::Done);
}

#[test]
fn final_text_replaces_streamed_commentary() {
    let mut view = RunView::default();
    view.apply(&text("working"));
    view.apply(&AgentEvent::FinalText {
        content: "answer".into(),
    });
    assert_eq!(view.best_answer(), "answer");
    assert_eq!(
        view.blocks,
        vec![Block::Text {
            content: "answer".into(),
            streaming: false,
        }]
    );
}

#[test]
fn final_text_after_a_tool_gets_its_own_trailing_block() {
    let view = applied(&[
        text("working"),
        tool_use("t1", "Bash", json!({ "command": "pwd" })),
        tool_result("t1", "/repo", false),
        AgentEvent::FinalText {
            content: "answer".into(),
        },
    ]);

    assert_eq!(
        view.blocks,
        vec![
            Block::Text {
                content: "working".into(),
                streaming: false,
            },
            Block::Tool(0),
            Block::Text {
                content: "answer".into(),
                streaming: false,
            },
        ]
    );
}

#[test]
fn final_text_already_streamed_before_a_tool_is_not_duplicated() {
    let view = applied(&[
        AgentEvent::FinalText {
            content: "answer".into(),
        },
        tool_use("t1", "Bash", json!({ "command": "pwd" })),
        tool_result("t1", "/repo", false),
        AgentEvent::FinalText {
            content: "answer".into(),
        },
    ]);

    let text_blocks: Vec<&str> = view
        .blocks
        .iter()
        .filter_map(|block| match block {
            Block::Text { content, .. } => Some(content.as_str()),
            Block::Tool(_) => None,
        })
        .collect();
    assert_eq!(text_blocks, vec!["answer"], "{:?}", view.blocks);
    assert_eq!(view.best_answer(), "answer");
}

#[test]
fn error_becomes_the_answer() {
    let mut view = RunView::default();
    view.apply(&error("boom", TerminationReason::Failed));
    assert_eq!(view.best_answer(), "boom");
    assert!(view.finished);
    assert_eq!(view.terminal(), Terminal::Error);
}

#[test]
fn initial_view_is_running_and_empty() {
    let view = RunView::default();
    assert_eq!(view.best_answer(), "");
    assert!(view.reasoning.is_empty());
    assert!(view.tools.is_empty());
    assert!(view.tool_calls.is_empty());
    assert!(view.blocks.is_empty());
    assert_eq!(view.tool_errors, 0);
    assert!(view.session_key().is_none());
    assert!(view.error.is_none());
    assert_eq!(view.termination, None);
    assert!(!view.finished);
    assert!(!view.reasoning_active);
    assert_eq!(view.footer_status, Some(FooterStatus::Thinking));
    assert_eq!(view.idle_timeout_minutes, None);
    assert_eq!(view.terminal(), Terminal::Running);
    assert_eq!(view.footer(Duration::ZERO), "0.0s");
}

#[test]
fn folds_thinking_before_and_after_the_answer() {
    let mut view = applied(&[thinking("checking options")]);
    assert_eq!(view.reasoning, "checking options");
    assert!(view.reasoning_active);
    assert_eq!(view.footer_status, Some(FooterStatus::Thinking));
    assert!(!view.finished);

    view.apply(&text("final answer"));
    assert!(!view.reasoning_active);
    assert_eq!(view.footer_status, Some(FooterStatus::Streaming));
    view.apply(&done(TerminationReason::Normal));
    assert_eq!(view.reasoning, "checking options");
    assert_eq!(view.best_answer(), "final answer");
    assert_eq!(view.termination, Some(TerminationReason::Normal));
    assert_eq!(view.footer_status, None);
    assert!(view.finished);
}

#[test]
fn folds_tool_running_done_and_error_states() {
    let running = applied(&[tool_use("tool-1", "Bash", json!({ "command": "pwd" }))]);
    assert_eq!(running.tools, vec!["Bash: pwd"]);
    assert_eq!(running.tool_errors, 0);
    assert_eq!(running.tool_calls[0].status, ToolStatus::Running);
    assert_eq!(running.footer_status, Some(FooterStatus::ToolRunning));
    assert!(!running.finished);

    let completed = applied(&[
        tool_use("tool-1", "Bash", json!({ "command": "pwd" })),
        tool_result("tool-1", "/repo", false),
        done(TerminationReason::Normal),
    ]);
    assert_eq!(completed.tool_errors, 0);
    assert_eq!(completed.tool_calls[0].status, ToolStatus::Done);
    assert_eq!(completed.tool_calls[0].output.as_deref(), Some("/repo"));
    assert_eq!(completed.termination, Some(TerminationReason::Normal));
    assert!(completed.finished);

    let failed = applied(&[
        tool_use("tool-2", "Read", json!({ "file_path": "/missing.ts" })),
        tool_result("tool-2", "ENOENT", true),
        done(TerminationReason::Normal),
    ]);
    assert_eq!(failed.tool_errors, 1);
    assert_eq!(failed.tool_calls[0].status, ToolStatus::Error);
    assert!(stats_contains(&failed, "1 failed"));
    assert!(failed.finished);
}

#[test]
fn keeps_consecutive_tool_calls_in_order() {
    let events = [
        tool_use("tool-1", "Bash", json!({ "command": "pwd" })),
        tool_result("tool-1", "/repo", false),
        tool_use("tool-2", "Read", json!({ "file_path": "/repo/a.ts" })),
        tool_result("tool-2", "a", false),
        tool_use("tool-3", "Edit", json!({ "file_path": "/repo/a.ts" })),
    ];
    let running = applied(&events);
    assert_eq!(
        running.tools,
        vec!["Bash: pwd", "Read: /repo/a.ts", "Edit: /repo/a.ts"]
    );
    assert_eq!(running.tool_errors, 0);
    assert_eq!(
        running.blocks,
        vec![Block::Tool(0), Block::Tool(1), Block::Tool(2)]
    );
    assert!(!running.finished);

    let mut with_result = events.to_vec();
    with_result.push(tool_result("tool-3", "ok", false));
    with_result.push(done(TerminationReason::Normal));
    let completed = applied(&with_result);
    assert_eq!(completed.tools.len(), 3);
    assert_eq!(completed.tool_errors, 0);
    assert!(completed.finished);
}

#[test]
fn records_done_error_interrupted_and_idle_timeout_terminals() {
    let finished = applied(&[done(TerminationReason::Normal)]);
    assert_eq!(finished.termination, Some(TerminationReason::Normal));
    assert!(finished.finished);
    assert_eq!(finished.terminal(), Terminal::Done);

    let failed = applied(&[AgentEvent::Error {
        message: "process failed".into(),
        termination_reason: TerminationReason::Failed,
    }]);
    assert_eq!(failed.best_answer(), "process failed");
    assert_eq!(failed.error.as_deref(), Some("process failed"));
    assert_eq!(failed.termination, Some(TerminationReason::Failed));
    assert!(failed.finished);
    assert_eq!(failed.terminal(), Terminal::Error);

    let interrupted = applied(&[text("partial"), done(TerminationReason::Interrupted)]);
    assert_eq!(interrupted.best_answer(), "partial");
    assert_eq!(
        interrupted.termination,
        Some(TerminationReason::Interrupted)
    );
    assert!(interrupted.finished);
    assert_eq!(interrupted.terminal(), Terminal::Interrupted);

    let done_timeout = applied(&[done(TerminationReason::Timeout)]);
    assert_eq!(done_timeout.termination, Some(TerminationReason::Timeout));
    assert!(done_timeout.finished);
    assert_eq!(done_timeout.terminal(), Terminal::IdleTimeout);

    let timed_out = applied(&[AgentEvent::Error {
        message: "run timed out".into(),
        termination_reason: TerminationReason::Timeout,
    }]);
    assert_eq!(timed_out.termination, Some(TerminationReason::Timeout));
    assert!(timed_out.finished);
    assert_eq!(timed_out.terminal(), Terminal::IdleTimeout);

    let mut marked = applied(&[text("partial")]);
    marked.mark_idle_timeout(15);
    assert_eq!(marked.terminal(), Terminal::IdleTimeout);
    assert_eq!(marked.idle_timeout_minutes, Some(15));
    assert_eq!(marked.best_answer(), "partial");
    assert_eq!(marked.footer_status, None);
}

#[test]
fn keeps_local_paths_in_answers_and_tool_lines() {
    let path = "/Users/example/private/customer/repo/secret.txt";
    let view = applied(&[
        text(&format!("I read {path}")),
        tool_use("tool-1", "Read", json!({ "file_path": path })),
        tool_result("tool-1", &format!("content from {path}"), false),
        done(TerminationReason::Normal),
    ]);

    assert!(view.best_answer().contains(path));
    assert_eq!(view.tools, vec![format!("Read: {path}")]);
    let payload = serialized(&render(&view));
    assert!(payload.contains(path), "{payload}");
}

#[test]
fn footer_reports_elapsed_tokens_tools_and_failures_in_order() {
    let view = applied(&[
        AgentEvent::Usage {
            input_tokens: Some(10),
            output_tokens: Some(20),
            cached_input_tokens: None,
            reasoning_output_tokens: None,
            cost_usd: None,
        },
        tool_use("tool-1", "Bash", json!({ "command": "pwd" })),
        tool_result("tool-1", "/repo", false),
        tool_use("tool-2", "Read", json!({ "file_path": "/missing.ts" })),
        tool_result("tool-2", "ENOENT", true),
    ]);

    assert_eq!(
        view.footer(Duration::from_millis(1_500)),
        "1.5s · 10 in / 20 out · 2 tool call(s) · 1 failed"
    );
    assert_eq!(
        applied(&[done(TerminationReason::Normal)]).footer(Duration::from_secs(2)),
        "2.0s"
    );
}

#[test]
fn tool_lines_truncate_long_details_with_a_single_ellipsis() {
    let long = "a".repeat(100);
    let view = applied(&[tool_use("tool-1", "Bash", json!({ "command": long }))]);

    assert_eq!(view.tools, vec![format!("Bash: {}…", "a".repeat(80))]);
}

#[test]
fn tool_lines_prefer_command_then_path_then_file_path_then_the_name() {
    let command = applied(&[tool_use(
        "tool-1",
        "Bash",
        json!({ "command": "pwd", "path": "/p", "file_path": "/f" }),
    )]);
    assert_eq!(command.tools, vec!["Bash: pwd"]);

    let path = applied(&[tool_use(
        "tool-1",
        "Read",
        json!({ "path": "/p", "file_path": "/f" }),
    )]);
    assert_eq!(path.tools, vec!["Read: /p"]);

    let file_path = applied(&[tool_use("tool-1", "Read", json!({ "file_path": "/f" }))]);
    assert_eq!(file_path.tools, vec!["Read: /f"]);

    let name_only = applied(&[tool_use("tool-1", "TodoWrite", json!({ "todos": [] }))]);
    assert_eq!(name_only.tools, vec!["TodoWrite"]);
}

#[test]
fn system_and_done_events_keep_both_id_flavours() {
    let system = applied(&[AgentEvent::System {
        session_id: Some("sess-1".into()),
        thread_id: Some("thread-1".into()),
        cwd: None,
        model: None,
    }]);
    assert_eq!(system.session_id.as_deref(), Some("sess-1"));
    assert_eq!(system.thread_id.as_deref(), Some("thread-1"));
    assert!(!system.finished);
    assert_eq!(system.session_key(), Some("sess-1"));

    let mut with_ids = applied(&[done(TerminationReason::Normal)]);
    with_ids.apply(&AgentEvent::System {
        session_id: None,
        thread_id: Some("thread-only".into()),
        cwd: None,
        model: None,
    });
    assert_eq!(with_ids.session_key(), Some("thread-only"));
}

#[test]
fn session_key_prefers_the_session_id_over_the_thread_id() {
    let view = applied(&[AgentEvent::System {
        session_id: Some("sess".into()),
        thread_id: Some("thread".into()),
        cwd: None,
        model: None,
    }]);
    assert_eq!(view.session_key(), Some("sess"));

    let thread_only = applied(&[AgentEvent::System {
        session_id: None,
        thread_id: Some("thread".into()),
        cwd: None,
        model: None,
    }]);
    assert_eq!(thread_only.session_key(), Some("thread"));
}

#[test]
fn an_error_overrides_a_final_answer_for_the_visible_answer() {
    let view = applied(&[
        AgentEvent::FinalText {
            content: "answer".into(),
        },
        AgentEvent::Error {
            message: "boom".into(),
            termination_reason: TerminationReason::Failed,
        },
    ]);

    assert_eq!(view.final_answer.as_deref(), Some("answer"));
    assert_eq!(view.best_answer(), "boom");
    assert_eq!(view.error.as_deref(), Some("boom"));
    assert_eq!(view.termination, Some(TerminationReason::Failed));
    assert!(view.finished);
}

#[test]
fn mark_interrupted_keeps_the_partial_answer_and_a_real_terminal_wins() {
    let mut partial = applied(&[text("partial answer")]);
    partial.mark_interrupted();
    assert_eq!(partial.best_answer(), "partial answer");
    assert_eq!(partial.termination, Some(TerminationReason::Interrupted));
    assert!(partial.is_interrupted());
    assert!(partial.finished);
    assert_eq!(partial.footer_status, None);

    let mut done = applied(&[text("answer"), done(TerminationReason::Normal)]);
    done.mark_interrupted();
    assert_eq!(done.termination, Some(TerminationReason::Normal));
    assert!(!done.is_interrupted());
    assert_eq!(done.best_answer(), "answer");

    let mut failed = applied(&[error("boom", TerminationReason::Failed)]);
    failed.mark_interrupted();
    assert_eq!(failed.termination, Some(TerminationReason::Failed));
    assert_eq!(failed.best_answer(), "boom");
}

#[test]
fn usage_with_missing_numbers_is_zero() {
    let view = applied(&[AgentEvent::Usage {
        input_tokens: None,
        output_tokens: None,
        cached_input_tokens: None,
        reasoning_output_tokens: None,
        cost_usd: None,
    }]);
    assert_eq!(view.input_tokens, 0);
    assert_eq!(view.output_tokens, 0);
    assert_eq!(view.footer(Duration::ZERO), "0.0s");
}

// ---- card rendering helpers ----------------------------------------------

fn render(view: &RunView) -> Value {
    render_card(view, &CardRenderOptions::default())
}

fn render_with_stop(view: &RunView) -> Value {
    render_card(
        view,
        &CardRenderOptions {
            stop_value: Some(json!({ "cmd": "stop", "token": "tk" })),
            answer_element_id: Some("stream_md".into()),
            ..CardRenderOptions::default()
        },
    )
}

fn elements(card: &Value) -> &Vec<Value> {
    card["body"]["elements"]
        .as_array()
        .expect("card body elements")
}

fn panel_titles(card: &Value) -> Vec<String> {
    elements(card)
        .iter()
        .filter(|element| element["tag"] == "collapsible_panel")
        .filter_map(|element| {
            element["header"]["title"]["content"]
                .as_str()
                .map(str::to_string)
        })
        .collect()
}

fn panel_bodies(card: &Value) -> Vec<String> {
    elements(card)
        .iter()
        .filter(|element| element["tag"] == "collapsible_panel")
        .filter_map(|element| {
            element["elements"][0]["content"]
                .as_str()
                .map(str::to_string)
        })
        .collect()
}

fn notation_texts(card: &Value) -> Vec<String> {
    elements(card)
        .iter()
        .filter(|element| element["tag"] == "markdown" && element["text_size"] == "notation")
        .filter_map(|element| element["content"].as_str().map(str::to_string))
        .collect()
}

fn plain_markdown(card: &Value) -> Vec<String> {
    elements(card)
        .iter()
        .filter(|element| element["tag"] == "markdown" && element.get("text_size").is_none())
        .filter_map(|element| element["content"].as_str().map(str::to_string))
        .collect()
}

fn serialized(card: &Value) -> String {
    serde_json::to_string(card).expect("card serializes")
}

fn stats_contains(view: &RunView, needle: &str) -> bool {
    view.footer(Duration::from_secs(2)).contains(needle)
}

// ---- reasoning panel ------------------------------------------------------

#[test]
fn reasoning_panel_is_open_while_thinking_and_titled_done_afterwards() {
    let running = applied(&[thinking("checking options")]);
    let card = render(&running);
    assert_eq!(panel_titles(&card), vec!["🧠 **思考中**"]);
    assert_eq!(panel_bodies(&card), vec!["checking options"]);
    assert_eq!(elements(&card)[0]["expanded"], true);
    assert_eq!(elements(&card)[0]["border"]["color"], "grey");

    let mut finished = running.clone();
    finished.apply(&done(TerminationReason::Normal));
    let card = render(&finished);
    assert_eq!(panel_titles(&card), vec!["🧠 **思考完成，点击查看**"]);
    assert_eq!(elements(&card)[0]["expanded"], false);
}

#[test]
fn reasoning_panel_truncates_to_the_ts_cap() {
    let reasoning = "思".repeat(REASONING_MAX_CHARS + 10);
    let view = applied(&[thinking(&reasoning)]);
    let card = render(&view);
    let body = &panel_bodies(&card)[0];
    assert_eq!(body.chars().count(), REASONING_MAX_CHARS + 1);
    assert!(body.ends_with('…'));
}

#[test]
fn reasoning_panel_can_be_disabled() {
    let view = applied(&[thinking("hidden")]);
    let card = render_card(
        &view,
        &CardRenderOptions {
            reasoning: false,
            ..CardRenderOptions::default()
        },
    );
    assert!(panel_titles(&card).is_empty());
    assert!(!serialized(&card).contains("hidden"));
}

// ---- tool panels ----------------------------------------------------------

#[test]
fn tool_panels_carry_status_icons_borders_and_bodies() {
    let running = applied(&[tool_use("t1", "Bash", json!({ "command": "pwd" }))]);
    let card = render(&running);
    assert_eq!(panel_titles(&card), vec!["⏳ **Bash** — pwd"]);
    assert_eq!(elements(&card)[0]["border"]["color"], "grey");
    assert_eq!(
        panel_bodies(&card),
        vec!["**Command**\n```bash\npwd\n```\n\n_运行中…_"]
    );

    let completed = applied(&[
        tool_use("t1", "Bash", json!({ "command": "pwd" })),
        tool_result("t1", "/repo", false),
        done(TerminationReason::Normal),
    ]);
    let card = render(&completed);
    assert_eq!(panel_titles(&card), vec!["✅ **Bash** — pwd"]);
    assert_eq!(elements(&card)[0]["border"]["color"], "grey");
    assert_eq!(
        panel_bodies(&card),
        vec!["**Command**\n```bash\npwd\n```\n\n**Output**\n```\n/repo\n```"]
    );

    let failed = applied(&[
        tool_use("t2", "Read", json!({ "file_path": "/missing.ts" })),
        tool_result("t2", "ENOENT", true),
        done(TerminationReason::Normal),
    ]);
    let card = render(&failed);
    assert_eq!(panel_titles(&card), vec!["❌ **Read** — /missing.ts"]);
    assert_eq!(elements(&card)[0]["border"]["color"], "red");
    assert_eq!(
        panel_bodies(&card),
        vec!["**File** `/missing.ts`\n\n**Error**\n```\nENOENT\n```"]
    );
}

#[test]
fn tool_panel_without_body_uses_the_ts_placeholder() {
    let view = applied(&[
        tool_use("t1", "TodoWrite", json!({ "todos": [] })),
        tool_result("t1", "", false),
        done(TerminationReason::Normal),
    ]);
    let card = render(&view);
    assert_eq!(panel_bodies(&card), vec!["_无输出_"]);
}

#[test]
fn tool_header_summaries_follow_the_ts_tool_table() {
    for (name, input, expected) in [
        ("Bash", json!({ "command": "git  status" }), "git status"),
        ("Read", json!({ "file_path": "/a/b.ts" }), "/a/b.ts"),
        (
            "Grep",
            json!({ "pattern": "foo", "path": "/src" }),
            "foo in /src",
        ),
        ("Glob", json!({ "pattern": "**/*.rs" }), "**/*.rs"),
        (
            "WebFetch",
            json!({ "url": "https://x.test" }),
            "https://x.test",
        ),
        ("WebSearch", json!({ "query": "rust card" }), "rust card"),
        (
            "Agent",
            json!({ "description": "audit", "subagent_type": "x" }),
            "audit",
        ),
        ("Task", json!({ "subagent_type": "explore" }), "explore"),
        ("Custom", json!({ "query": "q" }), "q"),
    ] {
        let view = applied(&[tool_use("t1", name, input)]);
        let card = render(&view);
        assert_eq!(
            panel_titles(&card),
            vec![format!("⏳ **{name}** — {expected}")],
            "tool {name}"
        );
    }
}

#[test]
fn tool_body_caps_match_the_ts_renderer() {
    // Header cap: 80 chars + ellipsis.
    let long = "x".repeat(200);
    let card = render(&applied(&[tool_use(
        "t1",
        "Bash",
        json!({ "command": long }),
    )]));
    assert_eq!(
        panel_titles(&card),
        vec![format!("⏳ **Bash** — {}…", "x".repeat(80))]
    );

    // Input field cap: 600 chars + ellipsis.
    let card = render(&applied(&[tool_use(
        "t1",
        "Bash",
        json!({ "command": "y".repeat(1_000) }),
    )]));
    let body = &panel_bodies(&card)[0];
    assert!(body.contains(&format!("{}…", "y".repeat(600))));

    // Output cap: 1200 chars + ellipsis.
    let view = applied(&[
        tool_use("t1", "Bash", json!({ "command": "pwd" })),
        tool_result("t1", &"z".repeat(3_000), false),
        done(TerminationReason::Normal),
    ]);
    let body = &panel_bodies(&render(&view))[0];
    assert!(body.contains(&format!("{}…", "z".repeat(1_200))));

    // Cumulative body cap: 2500 chars + the TS note (Grep fields are not
    // field-capped, so they can push the body past the total).
    let view = applied(&[
        tool_use(
            "t1",
            "Grep",
            json!({ "pattern": "p".repeat(2_000), "path": "/p".repeat(2_000) }),
        ),
        tool_result("t1", &"o".repeat(1_200), false),
        done(TerminationReason::Normal),
    ]);
    let body = &panel_bodies(&render(&view))[0];
    assert!(body.contains(TOOL_BODY_TRUNCATION_SUFFIX));
    assert!(
        body.chars().count() <= TOOL_BODY_TOTAL_MAX_CHARS + 40,
        "body cap exceeded: {} chars",
        body.chars().count()
    );
}

// ---- collapse rules -------------------------------------------------------

#[test]
fn fewer_than_three_tools_render_one_panel_each() {
    // The TS snapshot keeps individual panels collapsed in the UI
    // (`expanded: false`); "expanded" here means "not summarized".
    let view = applied(&[
        tool_use("t1", "Bash", json!({ "command": "pwd" })),
        tool_result("t1", "/repo", false),
        tool_use("t2", "Read", json!({ "file_path": "/a.ts" })),
        tool_result("t2", "a", false),
    ]);
    let card = render(&view);
    assert_eq!(
        panel_titles(&card),
        vec!["✅ **Bash** — pwd", "✅ **Read** — /a.ts"]
    );
    assert!(
        elements(&card)
            .iter()
            .filter(|element| element["tag"] == "collapsible_panel")
            .all(|element| element["expanded"] == false)
    );
    assert!(!serialized(&card).contains("个工具调用"));
}

#[test]
fn three_running_tools_collapse_prior_calls_and_expand_the_latest() {
    let view = applied(&[
        tool_use("t1", "Bash", json!({ "command": "pwd" })),
        tool_result("t1", "/repo", false),
        tool_use("t2", "Read", json!({ "file_path": "/a.ts" })),
        tool_result("t2", "a", false),
        tool_use("t3", "Edit", json!({ "file_path": "/a.ts" })),
    ]);
    let card = render(&view);
    assert_eq!(
        panel_titles(&card),
        vec!["☕ **2 个工具调用**", "⏳ **Edit** — /a.ts"]
    );
    let panels = elements(&card);
    assert_eq!(panels[0]["expanded"], false);
    assert_eq!(panels[0]["border"]["color"], "blue");
    assert_eq!(
        panel_bodies(&card)[0],
        "- ✅ **Bash** — pwd\n- ✅ **Read** — /a.ts"
    );
    assert_eq!(panels[1]["expanded"], true);
    // The summary drops bodies; the latest tool keeps its body.
    assert!(!panel_bodies(&card)[0].contains("**Command**"));
    assert!(panel_bodies(&card)[1].contains("**File** `/a.ts`"));
}

#[test]
fn finished_runs_collapse_every_tool_into_one_summary() {
    let view = applied(&[
        tool_use("t1", "Bash", json!({ "command": "pwd" })),
        tool_result("t1", "/repo", false),
        tool_use("t2", "Read", json!({ "file_path": "/a.ts" })),
        tool_result("t2", "a", false),
        tool_use("t3", "Edit", json!({ "file_path": "/a.ts" })),
        tool_result("t3", "ok", false),
        done(TerminationReason::Normal),
    ]);
    let card = render(&view);
    assert_eq!(panel_titles(&card), vec!["☕ **3 个工具调用（已结束）**"]);
    assert_eq!(
        panel_bodies(&card),
        vec!["- ✅ **Bash** — pwd\n- ✅ **Read** — /a.ts\n- ✅ **Edit** — /a.ts"]
    );
    assert_eq!(elements(&card)[0]["expanded"], false);
}

#[test]
fn tool_panels_can_be_hidden_without_hiding_the_answer() {
    let view = applied(&[
        text("answer"),
        tool_use("t1", "Bash", json!({ "command": "pwd" })),
        done(TerminationReason::Normal),
    ]);
    let card = render_card(
        &view,
        &CardRenderOptions {
            tool_panels: false,
            ..CardRenderOptions::default()
        },
    );
    assert!(panel_titles(&card).is_empty());
    assert!(!serialized(&card).contains("Bash"));
    assert_eq!(plain_markdown(&card), vec!["answer"]);
}

// ---- blocks / terminal ----------------------------------------------------

#[test]
fn text_and_tools_interleave_in_block_order() {
    let view = applied(&[
        text("first"),
        tool_use("t1", "Bash", json!({ "command": "pwd" })),
        tool_result("t1", "/repo", false),
        text("second"),
    ]);
    let card = render(&view);
    let payload = serialized(&card);
    let first = payload.find("first").expect("first text");
    let tool = payload.find("**Bash**").expect("tool panel");
    let second = payload.find("second").expect("second text");
    assert!(first < tool, "{payload}");
    assert!(tool < second, "{payload}");
    assert_eq!(plain_markdown(&card), vec!["first", "second"]);
}

#[test]
fn terminal_notices_match_the_ts_strings() {
    let empty_done = render(&applied(&[done(TerminationReason::Normal)]));
    assert_eq!(notation_texts(&empty_done), vec!["_（未返回内容）_"]);
    assert_eq!(
        empty_done["config"]["summary"]["content"],
        Value::String("已完成".into())
    );

    let interrupted = render(&applied(&[
        text("partial"),
        done(TerminationReason::Interrupted),
    ]));
    assert_eq!(
        notation_texts(&interrupted),
        vec!["_⏹ 已被中断_"],
        "{}",
        serialized(&interrupted)
    );

    let mut timed_out = applied(&[text("partial")]);
    timed_out.mark_idle_timeout(15);
    let timed_out = render(&timed_out);
    assert_eq!(
        notation_texts(&timed_out),
        vec!["_⏱ 15 分钟无响应,已自动终止_"]
    );

    let failed = render(&applied(&[error(
        "process failed",
        TerminationReason::Failed,
    )]));
    assert_eq!(
        notation_texts(&failed),
        vec!["⚠️ agent 失败：process failed"]
    );
}

#[test]
fn thirty_minute_timeout_notice_and_terminal_frame_clear_the_stop_button() {
    let mut view = applied(&[error(
        "运行超时（30 分钟），已终止。",
        TerminationReason::Timeout,
    )]);
    view.idle_timeout_minutes = Some(30);
    let card = render_with_stop(&view);
    assert_eq!(notation_texts(&card), vec!["_⏱ 30 分钟无响应,已自动终止_"]);
    assert_eq!(card["config"]["summary"]["content"], "已超时");
    let payload = serialized(&card);
    assert!(!payload.contains("__bridge_cb"), "{payload}");
    assert!(!payload.contains("正在输出"), "{payload}");
}

#[test]
fn long_terminal_notices_fit_without_policy_truncation() {
    let message = "e".repeat(10_000);
    let view = applied(&[error(&message, TerminationReason::Failed)]);
    let card = render(&view);
    let payload = serialized(&card);
    assert!(
        payload.contains(&format!("agent 失败：{message}")),
        "{payload}"
    );
    assert!(payload.len() <= CARD_MAX_BYTES);
}

// ---- footer + stop button -------------------------------------------------

#[test]
fn live_frames_carry_the_status_phrase_then_meta_then_stop_button() {
    let mut view = applied(&[text("answer")]);
    let card = render_card(
        &view,
        &CardRenderOptions {
            metadata_note: Some("Claude Code · 运行中 · 0.1s".into()),
            stop_value: Some(json!({ "cmd": "stop" })),
            ..CardRenderOptions::default()
        },
    );
    let tags: Vec<&str> = elements(&card)
        .iter()
        .filter_map(|element| element["tag"].as_str())
        .collect();
    assert_eq!(tags, vec!["markdown", "markdown", "note", "button"]);
    assert_eq!(notation_texts(&card), vec!["✍️ 正在输出"]);
    assert_eq!(
        elements(&card)[3]["text"]["content"],
        Value::String("⏹ 终止".into())
    );
    assert_eq!(elements(&card)[3]["type"], "danger");
    assert_eq!(
        elements(&card)[3]["behaviors"][0]["value"],
        json!({ "cmd": "stop" })
    );

    // Footer phrases follow the last event.
    assert_eq!(
        notation_texts(&render(&RunView::default())),
        vec!["🧠 正在思考"]
    );
    let tool = applied(&[tool_use("t1", "Bash", json!({ "command": "pwd" }))]);
    assert_eq!(notation_texts(&render(&tool)), vec!["🧰 正在调用工具"]);

    view.apply(&done(TerminationReason::Normal));
    let terminal = render_card(
        &view,
        &CardRenderOptions {
            stop_value: Some(json!({ "cmd": "stop" })),
            ..CardRenderOptions::default()
        },
    );
    assert!(notation_texts(&terminal).is_empty());
    assert!(
        elements(&terminal)
            .iter()
            .all(|element| element["tag"] != "button"),
        "terminal frame kept a stop button"
    );
}

#[test]
fn paused_frames_can_suppress_the_running_footer() {
    let view = applied(&[text("answer")]);
    let card = render_card(
        &view,
        &CardRenderOptions {
            running_footer: false,
            ..CardRenderOptions::default()
        },
    );
    assert!(notation_texts(&card).is_empty());
}

// ---- summary labels -------------------------------------------------------

#[test]
fn summary_labels_follow_terminal_and_footer() {
    assert_eq!(card_summary(&RunView::default()), "思考中");
    assert_eq!(card_summary(&applied(&[text("x")])), "正在输出");
    assert_eq!(
        card_summary(&applied(&[tool_use(
            "t1",
            "Bash",
            json!({ "command": "x" })
        )])),
        "正在调用工具"
    );
    assert_eq!(
        card_summary(&applied(&[done(TerminationReason::Normal)])),
        "已完成"
    );
    assert_eq!(
        card_summary(&applied(&[done(TerminationReason::Interrupted)])),
        "已中断"
    );
    assert_eq!(
        card_summary(&applied(&[done(TerminationReason::Timeout)])),
        "已超时"
    );
    assert_eq!(
        card_summary(&applied(&[error("x", TerminationReason::Failed)])),
        "出错"
    );

    assert_eq!(card_status(&RunView::default()), "运行中");
    assert_eq!(
        card_status(&applied(&[done(TerminationReason::Normal)])),
        "已完成"
    );
    assert_eq!(
        card_status(&applied(&[error("x", TerminationReason::Failed)])),
        "出错"
    );
}

// ---- email masking + size policy -----------------------------------------

#[test]
fn masks_emails_in_every_panel_before_rendering() {
    let view = applied(&[
        thinking("reason a@example.org"),
        text("answer b@example.com"),
        tool_use(
            "t1",
            "Bash",
            json!({ "command": "git log --author=c@example.net" }),
        ),
        tool_result("t1", "mail d@example.io", false),
        error("failed for e@example.dev", TerminationReason::Failed),
    ]);
    let card = render(&view);
    let payload = serialized(&card);
    assert!(!payload.contains('@'), "{payload}");
    for masked in [
        "a[at]example.org",
        "b[at]example.com",
        "c[at]example.net",
        "d[at]example.io",
        "e[at]example.dev",
    ] {
        assert!(payload.contains(masked), "{masked} missing: {payload}");
    }
}

#[test]
fn pathological_terminal_notice_is_capped_as_a_last_resort() {
    let message = "e".repeat(CARD_MAX_BYTES + 5_000);
    let view = applied(&[error(&message, TerminationReason::Failed)]);
    let card = render(&view);
    let payload = serialized(&card);
    assert!(payload.len() <= CARD_MAX_BYTES, "{} bytes", payload.len());
    assert!(payload.contains("agent 失败："), "{payload}");
    assert!(payload.contains("卡片已截断"), "{payload}");
}

#[test]
fn representative_run_stays_under_the_30kb_card_cap() {
    let mut view = RunView::default();
    view.apply(&thinking(&"想".repeat(5_000)));
    view.apply(&text(&"答".repeat(20_000)));
    for index in 0..8 {
        view.apply(&tool_use(
            &format!("t{index}"),
            "Bash",
            json!({ "command": format!("{index}{}", "x".repeat(4_000)) }),
        ));
        view.apply(&tool_result(
            &format!("t{index}"),
            &"y".repeat(4_000),
            index % 2 == 0,
        ));
    }
    view.apply(&text("收尾"));

    let card = render_with_stop(&view);
    let payload = serialized(&card);
    assert!(
        payload.len() <= CARD_MAX_BYTES,
        "card is {} bytes: {payload}",
        payload.len()
    );
    // The answer is the highest-value content: its beginning survives and
    // the truncation is announced.
    assert!(payload.contains("答答答"), "{payload}");
    assert!(payload.contains("内容过长，卡片已截断"), "{payload}");
    // The stop button and status phrase are never dropped.
    assert!(payload.contains("⏹ 终止"), "{payload}");
    assert!(payload.contains("正在输出"), "{payload}");
    // Low-value panels are what the policy sacrifices first.
    assert!(!payload.contains("☕"), "{payload}");
    assert!(!payload.contains("🧠"), "{payload}");
}

#[test]
fn card_renders_the_streaming_element_id_once() {
    let view = applied(&[
        text("first"),
        tool_use("t1", "Bash", json!({ "command": "pwd" })),
        tool_result("t1", "/repo", false),
        text("second"),
    ]);
    let card = render_with_stop(&view);
    assert_eq!(
        serialized(&card).matches("\"element_id\"").count(),
        1,
        "{card}"
    );
    let tagged = elements(&card)
        .iter()
        .find(|element| element.get("element_id").is_some())
        .expect("answer element");
    assert_eq!(tagged["element_id"], "stream_md");
    assert_eq!(tagged["content"], "first");
}

#[test]
fn answers_under_the_card_cap_are_kept_whole() {
    let answer = "x".repeat(9_000);
    let view = applied(&[text(&answer), done(TerminationReason::Normal)]);
    let card = render(&view);
    let payload = serialized(&card);
    assert!(payload.contains(&answer), "answer was truncated");
    assert!(!payload.contains("内容过长已截断"), "{payload}");
    assert_eq!(card["config"]["summary"]["content"], "已完成");
}

#[test]
fn small_cards_are_not_truncated() {
    let view = applied(&[text("short answer"), done(TerminationReason::Normal)]);
    let card = render(&view);
    assert_eq!(plain_markdown(&card), vec!["short answer"]);
    assert!(!serialized(&card).contains("卡片已截断"));
    assert_eq!(card["schema"], "2.0");
    assert_eq!(card["config"]["update_multi"], true);
    assert_eq!(card["config"]["streaming_mode"], false);
}
#[test]
fn approval_card_binds_both_buttons_and_masks_emails() {
    let card = approval_card(&ApprovalCardInput {
        scope: "oc_1",
        operator: "ou_operator",
        run_id: 7,
        request_id: "req-1",
        tool_name: "Bash",
        context: Some("Claude Code · /work"),
        description: Some("run a command"),
        input_preview: "echo me@example.com",
        input_json: r#"{"command":"echo me@example.com"}"#,
        input_truncated: false,
        allow_action: "approval:allow:req-1:ou_operator:7",
        allow_token: "allow-token",
        deny_action: "approval:deny:req-1:ou_operator:7",
        deny_token: "deny-token",
        session_action: Some("approval:allow_session:req-1:ou_operator:7"),
        session_token: Some("session-token"),
        timeout_minutes: 10,
    });
    let text = serde_json::to_string(&card).unwrap();
    let buttons: Vec<&Value> = card["body"]["elements"]
        .as_array()
        .expect("elements")
        .iter()
        .filter(|element| element["tag"] == "button")
        .collect();
    assert_eq!(buttons.len(), 3, "{text}");
    assert_eq!(
        buttons[0]["behaviors"][0]["value"]["action"], "approval:allow:req-1:ou_operator:7",
        "{text}"
    );
    assert_eq!(
        buttons[1]["behaviors"][0]["value"]["action"], "approval:allow_session:req-1:ou_operator:7",
        "{text}"
    );
    assert_eq!(
        buttons[2]["behaviors"][0]["value"]["action"], "approval:deny:req-1:ou_operator:7",
        "{text}"
    );
    assert!(text.contains("allow-token"), "{text}");
    assert!(text.contains("deny-token"), "{text}");
    assert!(text.contains("\"decision\":\"allow\""), "{text}");
    assert!(text.contains("\"decision\":\"deny\""), "{text}");
    assert!(text.contains("ou_operator"), "{text}");
    assert!(!text.contains("me@example.com"), "{text}");
    assert!(text.contains("me[at]example.com"), "{text}");
    assert_eq!(
        card["body"]["elements"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|element| element["tag"] == "button")
            .count(),
        3
    );

    let decided = approval_decided_card("Bash", "✅ 已允许");
    let decided_text = serde_json::to_string(&decided).unwrap();
    assert!(!decided_text.contains("__bridge_cb"), "{decided_text}");
    assert!(decided_text.contains("已允许"), "{decided_text}");
}

#[test]
fn a_pending_approval_is_visible_in_the_progress_card_summary() {
    let mut view = RunView::default();
    view.apply(&AgentEvent::ToolUse {
        id: "t1".into(),
        name: "Bash".into(),
        input: json!({ "command": "pwd" }),
    });
    view.pending_approval = Some("Bash".into());
    let card = render_card(
        &view,
        &CardRenderOptions {
            stop_value: Some(json!({ "cmd": "stop" })),
            ..CardRenderOptions::default()
        },
    );
    let text = serde_json::to_string(&card).unwrap();
    assert!(text.contains("等待授权"), "{text}");
    assert_eq!(card["config"]["summary"]["content"], "等待授权");
}
