use super::*;
use async_trait::async_trait;
use larkline_core::ProfileConfig;
use larkline_core::config::{CotMessagesMode, ReasoningDisplay};
use larkline_lark::RestError;
use serde_json::{Value, json};
use std::sync::Mutex;

fn params(run_id: &str) -> CotRunParams {
    CotRunParams {
        chat_id: "oc_chat".to_string(),
        origin_message_id: "om_origin".to_string(),
        run_id: run_id.to_string(),
        scope: "oc_chat:omt_topic".to_string(),
        input_preview: "draw a bear".to_string(),
    }
}

fn plan(detail: CotMessagesMode, mode: CotRunMode, include_reasoning: bool) -> CotPlan {
    CotPlan {
        detail,
        mode,
        include_reasoning,
    }
}

fn stream_event_types(events: &[CotEvent]) -> Vec<&str> {
    events
        .iter()
        .map(|event| event.event_type.as_str())
        .collect()
}

fn contents(events: &[CotEvent], event_type: CotEventType) -> Vec<Value> {
    events
        .iter()
        .filter(|event| event.event_type == event_type.as_str())
        .map(CotEvent::content_value)
        .collect()
}

fn profile_with(cot: Option<CotMessagesMode>, display: Option<ReasoningDisplay>) -> ProfileConfig {
    let mut profile = ProfileConfig::default();
    let prefs = profile.preferences.get_or_insert_with(Default::default);
    prefs.cot_messages = cot;
    prefs.reasoning_display = display;
    profile
}

// ---- plan resolution --------------------------------------------------

#[test]
fn cot_off_without_a_bubble_display_publishes_nothing() {
    for display in [
        None,
        Some(ReasoningDisplay::Auto),
        Some(ReasoningDisplay::Off),
        Some(ReasoningDisplay::Inline),
    ] {
        assert_eq!(
            CotPlan::for_profile(&profile_with(None, display)),
            None,
            "display={display:?}"
        );
        assert_eq!(
            CotPlan::for_profile(&profile_with(Some(CotMessagesMode::Off), display)),
            None,
            "display={display:?}"
        );
    }
}

#[test]
fn cot_modes_resolve_to_a_process_plan() {
    for (detail, expected) in [
        (CotMessagesMode::Brief, CotMessagesMode::Brief),
        (CotMessagesMode::Detailed, CotMessagesMode::Detailed),
    ] {
        let plan = CotPlan::for_profile(&profile_with(Some(detail), Some(ReasoningDisplay::Auto)))
            .expect("process plan");
        assert_eq!(plan.mode, CotRunMode::Process);
        assert_eq!(plan.detail, expected);
        assert!(plan.include_reasoning);
    }
}

#[test]
fn reasoning_display_off_keeps_process_tools_but_drops_reasoning() {
    let plan = CotPlan::for_profile(&profile_with(
        Some(CotMessagesMode::Brief),
        Some(ReasoningDisplay::Off),
    ))
    .expect("process plan");
    assert_eq!(plan.mode, CotRunMode::Process);
    assert!(!plan.include_reasoning);

    // No reasoning events at all when the delta is hidden.
    let mut stream = CotStream::new(&params("run-1"), plan);
    let events = stream.observe(&AgentEvent::Thinking {
        delta: "hidden".into(),
    });
    assert!(events.is_empty());
}

#[test]
fn bubble_display_with_cot_off_is_a_reasoning_only_bubble() {
    let plan = CotPlan::for_profile(&profile_with(None, Some(ReasoningDisplay::Bubble)))
        .expect("reasoning bubble plan");
    assert_eq!(plan.mode, CotRunMode::ReasoningOnly);
    assert_eq!(plan.detail, CotMessagesMode::Brief);
    assert!(plan.include_reasoning);

    // A process plan wins when COT is enabled: reasoning is not duplicated
    // into a second, reasoning-only bubble.
    let plan = CotPlan::for_profile(&profile_with(
        Some(CotMessagesMode::Brief),
        Some(ReasoningDisplay::Bubble),
    ))
    .expect("process plan");
    assert_eq!(plan.mode, CotRunMode::Process);
}

// ---- formatting -------------------------------------------------------

#[test]
fn brief_mode_publishes_tool_summaries_without_args_or_output() {
    let mut stream = CotStream::new(
        &params("run-1"),
        plan(CotMessagesMode::Brief, CotRunMode::Process, true),
    );
    let mut all = stream.started_events();
    all.extend(stream.observe(&AgentEvent::Text {
        delta: "我会先生成图片。".into(),
    }));
    all.extend(stream.observe(&AgentEvent::ToolUse {
        id: "tool-1".into(),
        name: "command_execution".into(),
        input: json!({ "command": "echo bear" }),
    }));
    all.extend(stream.observe(&AgentEvent::ToolResult {
        id: "tool-1".into(),
        output: "/private/secret/path".into(),
        is_error: false,
    }));
    all.extend(stream.observe(&AgentEvent::Text {
        delta: "图片已经生成。".into(),
    }));
    all.extend(stream.terminal(TerminationReason::Normal, None));

    assert_eq!(all[0].event_type, "RUN_STARTED");
    assert_eq!(all[1].event_type, "STEP_STARTED");
    let types = stream_event_types(&all);
    for expected in [
        "TEXT_MESSAGE_START",
        "TEXT_MESSAGE_CONTENT",
        "TEXT_MESSAGE_END",
        "TOOL_CALL_START",
        "TOOL_CALL_RESULT",
        "STEP_FINISHED",
        "RUN_FINISHED",
    ] {
        assert!(types.contains(&expected), "missing {expected} in {types:?}");
    }
    // Brief mode never ships raw tool args or output.
    assert!(!types.contains(&"TOOL_CALL_ARGS"));
    assert!(
        !all.iter()
            .any(|event| event.content.contains("/private/secret/path")),
        "brief mode leaked the tool output"
    );

    let tool_start = contents(&all, CotEventType::ToolCallStart);
    assert_eq!(tool_start[0]["toolCallId"], "tool-1");
    assert_eq!(tool_start[0]["icon"], "bash");
    assert_eq!(tool_start[0]["toolCallName"], "command_execution");
    // `⏳ command_execution — echo bear` with the bold markers stripped.
    assert_eq!(tool_start[0]["title"], "⏳ command_execution — echo bear");

    let results = contents(&all, CotEventType::ToolCallResult);
    assert_eq!(results[0]["toolCallId"], "tool-1");
    assert_eq!(results[0]["role"], "tool");
    assert_eq!(results[0]["content"], "✅ command_execution — echo bear");

    // The text deltas are the exact content of the two text events.
    let deltas: Vec<Value> = contents(&all, CotEventType::TextMessageContent)
        .into_iter()
        .map(|content| content["delta"].clone())
        .collect();
    assert_eq!(deltas, [json!("我会先生成图片。"), json!("图片已经生成。")]);
    // Two text segments => two message starts/ends.
    assert_eq!(contents(&all, CotEventType::TextMessageStart).len(), 2);
    assert_eq!(contents(&all, CotEventType::TextMessageEnd).len(), 2);

    let finished = contents(&all, CotEventType::RunFinished);
    assert_eq!(finished[0]["status"], "done");
    assert_eq!(finished[0]["runId"], "run-1");
    assert_eq!(finished[0]["threadId"], "oc_chat:omt_topic");
}

#[test]
fn detailed_mode_includes_args_and_truncated_tool_output() {
    let mut stream = CotStream::new(
        &params("run-2"),
        plan(CotMessagesMode::Detailed, CotRunMode::Process, true),
    );
    let output = "w".repeat(COT_TOOL_OUTPUT_MAX_CHARS + 50);
    let mut all = stream.observe(&AgentEvent::ToolUse {
        id: "tool-1".into(),
        name: "Bash".into(),
        input: json!({ "command": "pwd" }),
    });
    all.extend(stream.observe(&AgentEvent::ToolResult {
        id: "tool-1".into(),
        output: output.clone(),
        is_error: false,
    }));

    assert!(stream_event_types(&all).contains(&"TOOL_CALL_ARGS"));
    let args = contents(&all, CotEventType::ToolCallArgs);
    assert_eq!(args[0]["toolCallId"], "tool-1");
    assert_eq!(args[0]["delta"], "{\"command\":\"pwd\"}");

    let result = &contents(&all, CotEventType::ToolCallResult)[0]["content"];
    let expected = format!("{}{}", "w".repeat(COT_TOOL_OUTPUT_MAX_CHARS), "...");
    assert_eq!(result, &json!(expected));
}

#[test]
fn reasoning_and_text_deltas_use_the_typescript_caps() {
    let mut stream = CotStream::new(
        &params("run-3"),
        plan(CotMessagesMode::Brief, CotRunMode::Process, true),
    );
    let long = "理".repeat(COT_TEXT_MAX_CHARS + 10);
    let mut all = stream.observe(&AgentEvent::Thinking {
        delta: long.clone(),
    });
    all.extend(stream.observe(&AgentEvent::Text {
        delta: long.clone(),
    }));

    let reasoning = &contents(&all, CotEventType::ReasoningMessageContent)[0]["delta"];
    let text = &contents(&all, CotEventType::TextMessageContent)[0]["delta"];
    let expected = format!("{}{}", "理".repeat(COT_TEXT_MAX_CHARS), "...");
    assert_eq!(reasoning, &json!(expected));
    assert_eq!(text, &json!(expected));
    // Short values pass through untouched.
    let mut short = CotStream::new(
        &params("run-4"),
        plan(CotMessagesMode::Brief, CotRunMode::Process, true),
    );
    let events = short.observe(&AgentEvent::Thinking { delta: "ok".into() });
    assert_eq!(
        contents(&events, CotEventType::ReasoningMessageContent)[0]["delta"],
        "ok"
    );
}

#[test]
fn reasoning_closes_before_tools_and_text_reopens_a_message() {
    let mut stream = CotStream::new(
        &params("run-5"),
        plan(CotMessagesMode::Brief, CotRunMode::Process, true),
    );
    let mut all = stream.observe(&AgentEvent::Thinking {
        delta: "step one".into(),
    });
    all.extend(stream.observe(&AgentEvent::ToolUse {
        id: "tool-1".into(),
        name: "Read".into(),
        input: json!({ "file_path": "/repo/a.rs" }),
    }));
    all.extend(stream.observe(&AgentEvent::ToolResult {
        id: "tool-1".into(),
        output: "file".into(),
        is_error: false,
    }));
    all.extend(stream.observe(&AgentEvent::Thinking {
        delta: "step two".into(),
    }));

    let types = stream_event_types(&all);
    assert_eq!(
        types,
        [
            "REASONING_START",
            "REASONING_MESSAGE_START",
            "REASONING_MESSAGE_CONTENT",
            "REASONING_MESSAGE_END",
            "REASONING_END",
            "TOOL_CALL_START",
            "TOOL_CALL_END",
            "TOOL_CALL_RESULT",
            // Second reasoning segment reuses the message id, so REASONING
            // start/end pair again instead of staying open.
            "REASONING_START",
            "REASONING_MESSAGE_START",
            "REASONING_MESSAGE_CONTENT",
        ]
    );
    let reasoning_ids = contents(&all, CotEventType::ReasoningMessageStart);
    assert_eq!(reasoning_ids[0]["messageId"], "reasoning-run-5");
    assert_eq!(reasoning_ids[1]["messageId"], "reasoning-run-5");
}

#[test]
fn unknown_tool_result_without_a_tracked_call_uses_the_ts_fallback() {
    let mut stream = CotStream::new(
        &params("run-6"),
        plan(CotMessagesMode::Brief, CotRunMode::Process, true),
    );
    let events = stream.observe(&AgentEvent::ToolResult {
        id: "tool-x".into(),
        output: "ignored".into(),
        is_error: false,
    });
    assert_eq!(
        contents(&events, CotEventType::ToolCallResult)[0]["content"],
        TOOL_FALLBACK_RESULT
    );
}

#[test]
fn tool_icons_follow_the_ts_name_table() {
    assert_eq!(cot_tool_icon("WebSearch"), "search");
    assert_eq!(cot_tool_icon("Grep"), "search");
    assert_eq!(cot_tool_icon("Read"), "read");
    assert_eq!(cot_tool_icon("Write"), "write");
    assert_eq!(cot_tool_icon("Edit"), "write");
    assert_eq!(cot_tool_icon("Document"), "doc");
    assert_eq!(cot_tool_icon("Calendar"), "calendar");
    assert_eq!(cot_tool_icon("Task"), "task");
    assert_eq!(cot_tool_icon("Bash"), "bash");
    assert_eq!(cot_tool_icon("command_execution"), "bash");
    assert_eq!(cot_tool_icon("mystery"), "default");
}

#[test]
fn reasoning_only_mode_publishes_no_tool_or_text_events() {
    let mut stream = CotStream::new(
        &params("run-7"),
        plan(CotMessagesMode::Brief, CotRunMode::ReasoningOnly, true),
    );
    let mut all = stream.observe(&AgentEvent::Thinking {
        delta: "step one".into(),
    });
    all.extend(stream.observe(&AgentEvent::Text {
        delta: "progress text".into(),
    }));
    all.extend(stream.observe(&AgentEvent::ToolUse {
        id: "tool-1".into(),
        name: "Bash".into(),
        input: json!({ "command": "pwd" }),
    }));
    all.extend(stream.observe(&AgentEvent::ToolResult {
        id: "tool-1".into(),
        output: "/repo".into(),
        is_error: false,
    }));
    // The terminal closes the open reasoning segment but emits no
    // RUN_FINISHED: the run status is not part of a reasoning bubble.
    let tail = stream.terminal(TerminationReason::Normal, None);
    assert_eq!(
        stream_event_types(&tail),
        ["REASONING_MESSAGE_END", "REASONING_END"]
    );

    let types = stream_event_types(&all);
    assert_eq!(
        types,
        [
            "REASONING_START",
            "REASONING_MESSAGE_START",
            "REASONING_MESSAGE_CONTENT"
        ]
    );
}

#[test]
fn terminal_requires_reasoning_and_text_to_close() {
    let mut stream = CotStream::new(
        &params("run-8"),
        plan(CotMessagesMode::Brief, CotRunMode::Process, true),
    );
    let mut all = stream.observe(&AgentEvent::Thinking {
        delta: "think".into(),
    });
    all.extend(stream.observe(&AgentEvent::Text {
        delta: "answer".into(),
    }));
    // The text delta already closed the reasoning segment (TS
    // `closeReasoningIfNeeded`), so only the text/step/run close here.
    let reasoning_end = stream_event_types(&all)
        .iter()
        .filter(|event_type| **event_type == "REASONING_END")
        .count();
    assert_eq!(reasoning_end, 1);
    let tail = stream.terminal(TerminationReason::Normal, None);
    assert_eq!(
        stream_event_types(&tail),
        ["TEXT_MESSAGE_END", "STEP_FINISHED", "RUN_FINISHED"]
    );
    assert_eq!(
        CotStream::complete_reason(TerminationReason::Normal),
        CotCompleteReason::Done
    );
}

#[test]
fn terminal_maps_failure_interrupt_and_timeout_to_error() {
    for (termination, status) in [
        (TerminationReason::Interrupted, "interrupted"),
        (TerminationReason::Timeout, "timeout"),
    ] {
        let mut stream = CotStream::new(
            &params("run-9"),
            plan(CotMessagesMode::Brief, CotRunMode::Process, true),
        );
        let tail = stream.terminal(termination, None);
        assert_eq!(
            stream_event_types(&tail),
            ["RUN_FINISHED"],
            "termination={termination:?}"
        );
        assert_eq!(
            contents(&tail, CotEventType::RunFinished)[0]["status"],
            status
        );
        assert_eq!(
            CotStream::complete_reason(termination),
            CotCompleteReason::Error
        );
    }

    let mut stream = CotStream::new(
        &params("run-10"),
        plan(CotMessagesMode::Brief, CotRunMode::Process, true),
    );
    let tail = stream.terminal(TerminationReason::Failed, Some("agent crashed"));
    assert_eq!(stream_event_types(&tail), ["RUN_ERROR"]);
    assert_eq!(
        contents(&tail, CotEventType::RunError)[0],
        json!({ "message": "agent crashed", "code": "failed" })
    );
    assert_eq!(
        CotStream::complete_reason(TerminationReason::Failed),
        CotCompleteReason::Error
    );
}

// ---- publisher --------------------------------------------------------

#[derive(Default)]
struct FakeTransport {
    create_calls: Mutex<Vec<(String, Option<String>)>>,
    events: Mutex<Vec<CotEvent>>,
    updates: Mutex<Vec<Vec<CotEvent>>>,
    completed: Mutex<Vec<CotCompleteReason>>,
    fail_create: Mutex<Option<String>>,
    fail_update: Mutex<Option<String>>,
}

impl FakeTransport {
    fn with_failure_create(error: &str) -> Self {
        let fake = Self::default();
        *fake.fail_create.lock().unwrap() = Some(error.to_string());
        fake
    }

    fn with_failure_update(error: &str) -> Self {
        let fake = Self::default();
        *fake.fail_update.lock().unwrap() = Some(error.to_string());
        fake
    }

    fn update_count(&self) -> usize {
        self.updates.lock().unwrap().len()
    }

    fn completed(&self) -> Vec<CotCompleteReason> {
        self.completed.lock().unwrap().clone()
    }

    fn flat_events(&self) -> Vec<CotEvent> {
        self.events.lock().unwrap().clone()
    }
}

#[async_trait]
impl CotTransport for FakeTransport {
    async fn create(
        &self,
        chat_id: &str,
        origin_message_id: Option<&str>,
    ) -> Result<CotRef, RestError> {
        self.create_calls
            .lock()
            .unwrap()
            .push((chat_id.to_string(), origin_message_id.map(str::to_string)));
        if let Some(error) = self.fail_create.lock().unwrap().clone() {
            return Err(RestError::Message(error));
        }
        Ok(CotRef::new("cot_fake", "om_cot_fake"))
    }

    async fn update(&self, _reference: &CotRef, events: &[CotEvent]) -> Result<(), RestError> {
        if let Some(error) = self.fail_update.lock().unwrap().clone() {
            return Err(RestError::Message(error));
        }
        self.updates.lock().unwrap().push(events.to_vec());
        self.events.lock().unwrap().extend_from_slice(events);
        Ok(())
    }

    async fn complete(
        &self,
        _reference: &CotRef,
        reason: CotCompleteReason,
    ) -> Result<(), RestError> {
        self.completed.lock().unwrap().push(reason);
        Ok(())
    }
}

fn as_transport(fake: Arc<FakeTransport>) -> Arc<dyn CotTransport> {
    fake
}

/// Poll until `predicate` holds or 2 seconds elapse (the worker is async).
async fn eventually(mut predicate: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline {
        if predicate() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("condition not reached within 2s");
}

#[tokio::test]
async fn publisher_batches_events_into_one_update_per_window() {
    let fake = Arc::new(FakeTransport::default());
    let mut publisher = CotPublisher::start_with_throttle(
        as_transport(fake.clone()),
        params("run-batch"),
        plan(CotMessagesMode::Brief, CotRunMode::Process, true),
        Duration::from_millis(60),
    )
    .await;
    assert!(publisher.is_enabled());
    assert_eq!(
        fake.create_calls.lock().unwrap().as_slice(),
        &[("oc_chat".to_string(), Some("om_origin".to_string()))]
    );

    // Three observations inside one throttle window. The initial
    // RUN_STARTED/STEP_STARTED batch plus these must be coalesced into at
    // most one update per window.
    publisher.observe(&AgentEvent::Thinking { delta: "a".into() });
    publisher.observe(&AgentEvent::Text { delta: "b".into() });
    publisher.observe(&AgentEvent::ToolUse {
        id: "tool-1".into(),
        name: "Bash".into(),
        input: json!({ "command": "pwd" }),
    });
    eventually(|| fake.update_count() >= 1).await;

    let updates = fake.updates.lock().unwrap().clone();
    assert_eq!(updates.len(), 1, "one window must yield one update");
    let types: Vec<&str> = updates[0]
        .iter()
        .map(|event| event.event_type.as_str())
        .collect();
    for expected in [
        "RUN_STARTED",
        "STEP_STARTED",
        "REASONING_START",
        "REASONING_MESSAGE_CONTENT",
        "TEXT_MESSAGE_CONTENT",
        "TOOL_CALL_START",
        "TOOL_CALL_END",
    ] {
        assert!(types.contains(&expected), "missing {expected} in {types:?}");
    }

    // A later observation opens a new window and a new update.
    publisher.observe(&AgentEvent::ToolResult {
        id: "tool-1".into(),
        output: "ok".into(),
        is_error: false,
    });
    eventually(|| fake.update_count() >= 2).await;

    let _ = publisher.finish(TerminationReason::Normal, None).await;
    assert_eq!(fake.completed(), [CotCompleteReason::Done]);
}

#[tokio::test]
async fn create_failure_disables_the_publisher_and_never_retries() {
    let fake = Arc::new(FakeTransport::with_failure_create(
        "COT API failed: code=10002 msg=Bot/User can NOT be out of the chat.",
    ));
    let mut publisher = CotPublisher::start_with_throttle(
        as_transport(fake.clone()),
        params("run-fail-create"),
        plan(CotMessagesMode::Brief, CotRunMode::Process, true),
        Duration::from_millis(20),
    )
    .await;

    assert!(!publisher.is_enabled());
    assert!(publisher.is_disabled());
    assert_eq!(publisher.reference(), None);
    assert!(publisher.degraded_reason().unwrap().contains("code=10002"));
    // Publishing after the failure is a silent no-op.
    publisher.observe(&AgentEvent::Text {
        delta: "working".into(),
    });
    let _ = publisher.finish(TerminationReason::Normal, None).await;

    assert_eq!(fake.create_calls.lock().unwrap().len(), 1);
    assert!(fake.updates.lock().unwrap().is_empty());
    assert!(fake.completed().is_empty());
}

#[tokio::test]
async fn update_failure_disables_publishing_and_skips_completion() {
    let fake = Arc::new(FakeTransport::with_failure_update(
        "field validation failed",
    ));
    let mut publisher = CotPublisher::start_with_throttle(
        as_transport(fake.clone()),
        params("run-fail-update"),
        plan(CotMessagesMode::Brief, CotRunMode::Process, true),
        Duration::from_millis(20),
    )
    .await;
    assert!(publisher.is_enabled());

    publisher.observe(&AgentEvent::Text {
        delta: "working".into(),
    });
    eventually(|| publisher.is_disabled()).await;
    assert_eq!(
        publisher.degraded_reason().as_deref(),
        Some("field validation failed")
    );

    // The run keeps going: further observations are dropped, and finish
    // does not try to complete a bubble whose updates are failing.
    publisher.observe(&AgentEvent::Text {
        delta: "more".into(),
    });
    let _ = publisher.finish(TerminationReason::Normal, None).await;
    assert!(fake.completed().is_empty());
    assert_eq!(fake.update_count(), 0);
}

#[tokio::test]
async fn finish_without_a_bubble_is_a_no_op() {
    // Reasoning-only runs start lazily: a run without thinking never
    // creates the publisher, so there is nothing to complete.
    let publisher = CotPublisher {
        stream: CotStream::new(
            &params("run-lazy"),
            plan(CotMessagesMode::Brief, CotRunMode::ReasoningOnly, true),
        ),
        tx: None,
        state: Arc::new(PublishState::default()),
        reference: None,
    };
    assert!(!publisher.is_started());
    let _ = publisher.finish(TerminationReason::Normal, None).await;
}

#[tokio::test]
async fn interrupted_runs_complete_with_error_and_report_the_status() {
    let fake = Arc::new(FakeTransport::default());
    let mut publisher = CotPublisher::start_with_throttle(
        as_transport(fake.clone()),
        params("run-interrupt"),
        plan(CotMessagesMode::Brief, CotRunMode::Process, true),
        Duration::from_millis(20),
    )
    .await;
    publisher.observe(&AgentEvent::Text {
        delta: "partial answer".into(),
    });

    // The run loop kills the agent, marks the view interrupted and calls
    // finish with the interrupted termination.
    let _ = publisher.finish(TerminationReason::Interrupted, None).await;

    assert_eq!(fake.completed(), [CotCompleteReason::Error]);
    let events = fake.flat_events();
    let finished: Vec<&CotEvent> = events
        .iter()
        .filter(|event| event.event_type == "RUN_FINISHED")
        .collect();
    assert_eq!(finished.len(), 1);
    assert_eq!(finished[0].content_value()["status"], "interrupted");
}

#[tokio::test]
async fn dropped_handle_flushes_but_leaves_the_bubble_open() {
    let fake = Arc::new(FakeTransport::default());
    let publisher = CotPublisher::start_with_throttle(
        as_transport(fake.clone()),
        params("run-drop"),
        plan(CotMessagesMode::Brief, CotRunMode::Process, true),
        Duration::from_millis(20),
    )
    .await;
    drop(publisher);
    eventually(|| fake.update_count() >= 1).await;
    assert!(fake.completed().is_empty());
}

// ---- run-flow wiring (CotRun) ----------------------------------------

fn process_run(profile: &ProfileConfig) -> Option<CotPlan> {
    CotPlan::for_profile(profile)
}

#[tokio::test]
async fn cot_off_run_wiring_publishes_nothing() {
    // The default profile has cotMessages unset (off) and auto reasoning
    // display: the run must never prepare a publisher, so the card path is
    // used and no COT call is made.
    let profile = profile_with(None, None);
    assert!(
        CotRun::prepare(
            process_run(&profile),
            as_transport(Arc::new(FakeTransport::default())),
            params("run-off"),
        )
        .is_none()
    );

    // Explicitly off is the same no-op.
    let profile = profile_with(Some(CotMessagesMode::Off), Some(ReasoningDisplay::Inline));
    assert!(process_run(&profile).is_none());
}

#[tokio::test]
async fn process_run_starts_eagerly_and_completes_on_interrupt() {
    let fake = Arc::new(FakeTransport::default());
    let profile = profile_with(Some(CotMessagesMode::Brief), Some(ReasoningDisplay::Auto));
    let mut run = CotRun::prepare(
        process_run(&profile),
        as_transport(fake.clone()),
        params("run-flow"),
    )
    .expect("process COT run");
    assert!(run.is_active());
    // Eager create, exactly once, addressed to the chat + origin message.
    assert!(run.start().await);
    assert_eq!(
        fake.create_calls.lock().unwrap().as_slice(),
        &[("oc_chat".to_string(), Some("om_origin".to_string()))]
    );

    run.observe(&AgentEvent::Text {
        delta: "partial answer".into(),
    })
    .await;
    // A second `start` must not create a duplicate bubble.
    assert!(run.start().await);
    assert_eq!(fake.create_calls.lock().unwrap().len(), 1);

    // The run loop stops the agent, marks the view interrupted and calls
    // `finish` with the interrupted termination.
    let _ = run.finish(TerminationReason::Interrupted, None).await;
    assert_eq!(fake.completed(), [CotCompleteReason::Error]);
    let statuses: Vec<Value> = fake
        .flat_events()
        .iter()
        .filter(|event| event.event_type == "RUN_FINISHED")
        .map(|event| event.content_value()["status"].clone())
        .collect();
    assert_eq!(statuses, [json!("interrupted")]);
}

#[tokio::test]
async fn rejected_create_falls_back_to_the_card_path() {
    let fake = Arc::new(FakeTransport::with_failure_create(
        "COT API failed: code=10002 msg=Bot/User can NOT be out of the chat.",
    ));
    let profile = profile_with(Some(CotMessagesMode::Detailed), Some(ReasoningDisplay::Off));
    let mut run = CotRun::prepare(
        process_run(&profile),
        as_transport(fake.clone()),
        params("run-rejected"),
    )
    .expect("process COT run");
    // `false` is the caller's signal to keep the progress card.
    assert!(!run.start().await);
    // Further starts do not retry a create that may already have rendered.
    assert!(!run.start().await);
    // No publisher was kept, so there is no degraded notice to send.
    assert_eq!(run.finish(TerminationReason::Normal, None).await, None);
    assert_eq!(fake.create_calls.lock().unwrap().len(), 1);
    assert!(fake.completed().is_empty());
}

#[tokio::test]
async fn update_failure_is_reported_to_the_caller() {
    let fake = Arc::new(FakeTransport::with_failure_update(
        "field validation failed",
    ));
    let profile = profile_with(Some(CotMessagesMode::Brief), Some(ReasoningDisplay::Auto));
    let mut run = CotRun::prepare(
        process_run(&profile),
        as_transport(fake.clone()),
        params("run-degraded"),
    )
    .expect("process COT run");
    assert!(run.start().await);
    run.observe(&AgentEvent::Text {
        delta: "working".into(),
    })
    .await;

    // The buffered update is flushed by `finish`, fails, disables the
    // publisher and is reported so the run can send the TS notice.
    let degraded = run.finish(TerminationReason::Normal, None).await;
    assert_eq!(degraded.as_deref(), Some("field validation failed"));
    // A degraded bubble is never completed (TS leaves it to the server).
    assert!(fake.completed().is_empty());
}

#[tokio::test]
async fn reasoning_only_run_starts_on_the_first_thinking_event() {
    let fake = Arc::new(FakeTransport::default());
    let profile = profile_with(None, Some(ReasoningDisplay::Bubble));
    let mut run = CotRun::prepare(
        process_run(&profile),
        as_transport(fake.clone()),
        params("run-reasoning"),
    )
    .expect("reasoning COT run");
    // Lazy: `start` keeps the path active without a create.
    assert!(run.start().await);
    assert_eq!(fake.create_calls.lock().unwrap().len(), 0);

    // Text/tool events do not trigger the create in reasoning-only mode.
    run.observe(&AgentEvent::Text {
        delta: "answer".into(),
    })
    .await;
    run.observe(&AgentEvent::ToolUse {
        id: "tool-1".into(),
        name: "Bash".into(),
        input: json!({ "command": "pwd" }),
    })
    .await;
    assert_eq!(fake.create_calls.lock().unwrap().len(), 0);

    run.observe(&AgentEvent::Thinking {
        delta: "step one".into(),
    })
    .await;
    assert_eq!(fake.create_calls.lock().unwrap().len(), 1);

    let _ = run.finish(TerminationReason::Normal, None).await;
    assert_eq!(fake.completed(), [CotCompleteReason::Done]);
    let events = fake.flat_events();
    let types: Vec<&str> = events
        .iter()
        .map(|event| event.event_type.as_str())
        .collect();
    assert!(types.contains(&"REASONING_MESSAGE_CONTENT"), "{types:?}");
    assert!(!types.contains(&"TEXT_MESSAGE_CONTENT"), "{types:?}");
    assert!(!types.contains(&"TOOL_CALL_START"), "{types:?}");
}

#[tokio::test]
async fn reasoning_only_run_without_thinking_leaves_no_bubble() {
    let fake = Arc::new(FakeTransport::default());
    let profile = profile_with(None, Some(ReasoningDisplay::Bubble));
    let mut run = CotRun::prepare(
        process_run(&profile),
        as_transport(fake.clone()),
        params("run-no-reasoning"),
    )
    .expect("reasoning COT run");
    assert!(run.start().await);
    run.observe(&AgentEvent::Text {
        delta: "answer".into(),
    })
    .await;
    let _ = run.finish(TerminationReason::Normal, None).await;

    // No create, no update, no complete: the run leaves no empty bubble.
    assert_eq!(fake.create_calls.lock().unwrap().len(), 0);
    assert!(fake.updates.lock().unwrap().is_empty());
    assert!(fake.completed().is_empty());
}
