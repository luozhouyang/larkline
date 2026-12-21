use std::sync::atomic::AtomicUsize;

use super::*;
use async_trait::async_trait;
use lark_channel::event::{CardActionContext, CardActionOperator, CardActionPayload, EventContext};
use larkline_core::config::{Access, AgentKind};
use larkline_core::{RootConfig, ScopeSettings, SessionDefaults};

use crate::render::Terminal;
use larkline_agent::agent_registry::{AgentAdapter, AgentAvailability};
use larkline_lark::callback::{CallbackKey, CallbackSignInput};
use larkline_lark::owner::OwnerSource;

fn profile() -> ProfileConfig {
    ProfileConfig {
        agent_kind: AgentKind::Claude,
        ..ProfileConfig::default()
    }
}

/// Minimal `NormalizedMessage` fixture for queue/prompt-merge tests.
fn message(id: &str, sender_id: &str, sender_type: &str, text: &str) -> NormalizedMessage {
    serde_json::from_value(json!({
        "message_id": id,
        "chat_id": "oc_1",
        "chat_type": "group",
        "sender_id": sender_id,
        "sender": { "open_id": sender_id, "sender_type": sender_type },
        "text": text,
    }))
    .expect("normalized message fixture")
}

fn message_in(
    chat_id: &str,
    id: &str,
    sender_id: &str,
    sender_type: &str,
    text: &str,
) -> NormalizedMessage {
    let mut message = message(id, sender_id, sender_type, text);
    message.chat_id = chat_id.to_string();
    message
}

/// Topic-group message: same chat, explicit `thread_id`.
fn topic_message(
    chat_id: &str,
    thread_id: &str,
    id: &str,
    sender_id: &str,
    text: &str,
) -> NormalizedMessage {
    let mut message = message_in(chat_id, id, sender_id, "user", text);
    message.thread_id = Some(thread_id.to_string());
    message
}

/// Profile with an app id, so runtime-owner resolution has an endpoint.
fn profile_with_app() -> ProfileConfig {
    ProfileConfig::new(
        AgentKind::Claude,
        "cli_test_app",
        larkline_core::SecretInput::Plain("secret".into()),
        TenantBrand::Feishu,
    )
}

/// Deterministic owner source; no network and no timing dependency.
struct FakeOwnerSource {
    result: std::sync::Mutex<Result<Option<String>, String>>,
    calls: AtomicUsize,
}

impl FakeOwnerSource {
    fn owner(id: &str) -> Arc<Self> {
        Arc::new(Self {
            result: std::sync::Mutex::new(Ok(Some(id.to_string()))),
            calls: AtomicUsize::new(0),
        })
    }

    fn failure(message: &str) -> Arc<Self> {
        Arc::new(Self {
            result: std::sync::Mutex::new(Err(message.to_string())),
            calls: AtomicUsize::new(0),
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl OwnerSource for FakeOwnerSource {
    async fn fetch_owner(&self, _app_id: &str) -> Result<Option<String>, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.result.lock().expect("fake owner result").clone()
    }
}

#[test]
fn single_message_batches_keep_the_text_verbatim() {
    let batch = vec![message("om_1", "ou_1", "user", "  hello  ")];
    assert_eq!(batch_user_input(&batch, false), "hello");
}

#[test]
fn merged_batches_annotate_each_sender_and_join_with_blank_lines() {
    let batch = vec![
        message("om_1", "ou_1", "user", "first"),
        message("om_2", "ou_2", "bot", " second "),
    ];
    assert_eq!(
        batch_user_input(&batch, false),
        "[ou_1 (user)]: first\n\n[ou_2 (bot)]: second"
    );
}

#[test]
fn unknown_sender_types_use_the_plain_annotation() {
    let batch = vec![
        message("om_1", "ou_1", "user", "a"),
        message("om_2", "ou_2", "unknown", "b"),
    ];
    assert_eq!(
        batch_user_input(&batch, false),
        "[ou_1 (user)]: a\n\n[ou_2]: b"
    );
}

#[test]
fn attachment_only_batches_use_the_ts_attachment_fallback() {
    let batch = vec![message("om_1", "ou_1", "user", "  ")];
    assert_eq!(batch_user_input(&batch, true), "请看下面的附件。");
    assert!(batch_user_input(&batch, false).contains("没有正文"));
}

fn attachment(
    path: &str,
    kind: AttachmentKind,
    decision: AttachmentDecision,
    source_message_id: &str,
) -> NormalizedAttachment {
    NormalizedAttachment {
        path: PathBuf::from(path),
        kind,
        size: 5,
        mime: "image/png".to_string(),
        hash: "hash".to_string(),
        source_message_id: source_message_id.to_string(),
        source_file_key: "file_key".to_string(),
        original_name: None,
        requiredness: larkline_lark::media::AttachmentRequiredness::Optional,
        decision,
        rejection_reason: None,
    }
}

#[test]
fn accepted_image_paths_ignore_rejected_and_non_image_attachments() {
    let attachments = vec![
        attachment(
            "/tmp/a.png",
            AttachmentKind::Image,
            AttachmentDecision::Accepted,
            "om_1",
        ),
        attachment(
            "/tmp/b.png",
            AttachmentKind::Image,
            AttachmentDecision::Rejected,
            "om_2",
        ),
        attachment(
            "/tmp/c.pdf",
            AttachmentKind::File,
            AttachmentDecision::Accepted,
            "om_3",
        ),
        attachment(
            "/tmp/d.png",
            AttachmentKind::Image,
            AttachmentDecision::Skipped,
            "om_4",
        ),
    ];
    assert_eq!(accepted_image_paths(&attachments), ["/tmp/a.png"]);
}

#[tokio::test]
async fn batch_prompt_reports_attachments_and_merges_the_batch() {
    let root = tempfile::tempdir().expect("temp home");
    let bridge = test_bridge(root.path(), profile());
    let first = message("om_1", "ou_1", "user", "look");
    let second = message("om_2", "ou_2", "user", "  ");
    let attachments = vec![attachment(
        "/tmp/media/abc.png",
        AttachmentKind::Image,
        AttachmentDecision::Accepted,
        "om_1",
    )];

    let prompt = bridge.build_batch_prompt(&[first, second], &attachments);

    let context_at = prompt.find("<bridge_context>").expect("context");
    let attachments_at = prompt.find("<attachments>").expect("attachments");
    let user_at = prompt.find("<user_input>").expect("user input");
    assert!(context_at < attachments_at);
    assert!(attachments_at < user_at);
    assert!(prompt.contains("\"sourceMessageId\":\"om_1\""));
    assert!(prompt.contains("\"path\":\"/tmp/media/abc.png\""));
    assert!(prompt.contains("\"kind\":\"image\""));
    assert!(prompt.contains("[ou_1 (user)]: look"));
}

struct FakeAttachmentDownloader;

#[async_trait]
impl larkline_lark::media::ResourceDownloader for FakeAttachmentDownloader {
    async fn download(
        &self,
        resource: &lark_channel::media::ResourceDescriptor,
    ) -> Result<lark_channel::media::DownloadedResource, larkline_lark::media::MediaError> {
        let key = resource
            .image_key
            .clone()
            .or_else(|| resource.file_key.clone())
            .unwrap_or_default();
        if key == "img_bad" {
            return Err(larkline_lark::media::MediaError::Download(
                "not found".into(),
            ));
        }
        Ok(lark_channel::media::DownloadedResource {
            bytes: b"bytes".to_vec(),
            content_type: Some("image/png".to_string()),
            content_disposition: None,
        })
    }
}

fn resource(
    message_id: &str,
    resource_type: lark_channel::media::ResourceType,
    key: &str,
) -> lark_channel::media::ResourceDescriptor {
    let (file_key, image_key) = match resource_type {
        lark_channel::media::ResourceType::Image => (None, Some(key.to_string())),
        _ => (Some(key.to_string()), None),
    };
    lark_channel::media::ResourceDescriptor {
        message_id: message_id.to_string(),
        resource_type,
        file_key,
        image_key,
        file_name: None,
        duration_ms: None,
    }
}

#[tokio::test]
async fn resolve_attachments_downloads_batch_resources_and_tolerates_failures() {
    let root = tempfile::tempdir().expect("temp home");
    let paths = AppPaths::resolve(root.path(), "test").expect("app paths");
    let bridge = Bridge::new(
        Channel::new("cli_test_app", "secret", TenantBrand::Feishu),
        profile(),
        PathBuf::from("/nonexistent/larkline-test-agent"),
        root.path().join("workspace"),
        None,
        None,
        paths,
        None,
    )
    .expect("bridge")
    .with_attachment_downloader(Arc::new(FakeAttachmentDownloader));

    let mut first = message("om_1", "ou_1", "user", "look");
    first.resources = vec![resource(
        "om_1",
        lark_channel::media::ResourceType::Image,
        "img_ok",
    )];
    let mut second = message("om_2", "ou_1", "user", "");
    second.resources = vec![
        resource("om_2", lark_channel::media::ResourceType::Image, "img_bad"),
        resource("om_2", lark_channel::media::ResourceType::File, "file_ok"),
    ];

    let attachments = bridge
        .resolve_attachments(&[first, second], &profile())
        .await;
    assert_eq!(attachments.len(), 2, "the failed image is omitted");
    assert_eq!(attachments[0].kind, AttachmentKind::Image);
    assert_eq!(attachments[0].source_message_id, "om_1");
    assert_eq!(attachments[1].kind, AttachmentKind::File);
    assert_eq!(attachments[1].source_message_id, "om_2");
    assert!(attachments.iter().all(NormalizedAttachment::is_accepted));

    let prompt =
        bridge.build_batch_prompt(&[message("om_1", "ou_1", "user", "look")], &attachments);
    assert!(prompt.contains("<attachments>"));
    assert!(prompt.contains("\"sourceMessageId\":\"om_2\""));
}

#[test]
fn merge_mentions_deduplicates_by_open_id_and_keeps_order() {
    let mut first = message("om_1", "ou_1", "user", "a");
    first.mentions = vec![
        serde_json::from_value(json!({
            "key": "@_user_1",
            "open_id": "ou_bot",
            "name": "Bot",
            "mentioned_type": "bot"
        }))
        .unwrap(),
    ];
    let mut second = message("om_2", "ou_2", "user", "b");
    second.mentions = vec![
        serde_json::from_value(json!({
            "key": "@_user_2",
            "open_id": "ou_bot",
            "name": "Bot",
            "mentioned_type": "bot"
        }))
        .unwrap(),
        serde_json::from_value(json!({
            "key": "@_user_3",
            "open_id": "ou_other",
            "name": "Other",
            "mentioned_type": "user"
        }))
        .unwrap(),
    ];

    let mentions = merge_mentions(&[first, second]);
    assert_eq!(mentions.len(), 2);
    assert_eq!(mentions[0].open_id.as_deref(), Some("ou_bot"));
    assert_eq!(mentions[0].is_bot, Some(true));
    assert_eq!(mentions[1].open_id.as_deref(), Some("ou_other"));
    assert_eq!(mentions[1].is_bot, Some(false));
}

#[test]
fn reaction_lifecycle_removes_once_on_normal_cleanup() {
    let mut state = ReactionState::default();
    state.begin_add();
    assert!(!state.added("re_1"));
    assert_eq!(state.finish(), Some("re_1".to_string()));
    // Dropping the guard a second time must not delete anything.
    assert_eq!(state.finish(), None);
}

#[test]
fn reaction_lifecycle_hands_cleanup_to_the_add_task_after_abort() {
    let mut state = ReactionState::default();
    state.begin_add();
    // The run ended (e.g. `/stop` aborted the task) before the add landed.
    assert_eq!(state.finish(), None);
    // The add task must delete the reaction itself.
    assert!(state.added("re_2"));
    assert_eq!(state.finish(), None);
}

#[test]
fn reaction_lifecycle_ignores_failed_adds() {
    let mut state = ReactionState::default();
    state.begin_add();
    state.add_failed();
    assert_eq!(state.finish(), None);
}

#[test]
fn reaction_lifecycle_without_an_add_needs_no_cleanup() {
    let mut state = ReactionState::default();
    assert_eq!(state.finish(), None);
}

/// Event source that never produces an event; used to prove a pending
/// agent read is preempted by the cooperative interrupt / pause timer.
struct PendingSource;

#[async_trait]
impl EventSource for PendingSource {
    async fn next_events(&mut self) -> Option<Vec<AgentEvent>> {
        std::future::pending().await
    }
}

#[tokio::test]
async fn interrupt_requested_before_the_wait_is_not_lost() {
    let interrupt = RunInterrupt::new();
    interrupt.request();
    assert!(
        tokio::time::timeout(Duration::from_millis(100), interrupt.wait())
            .await
            .is_ok(),
        "a request that races the wait preamble must still wake the loop"
    );
    assert!(interrupt.is_requested());
}

// ---- idle watchdog ---------------------------------------------------

#[test]
fn idle_timeout_resolution_prefers_the_scope_override_over_the_preference() {
    // No override: the global preference applies (TS `getRunIdleTimeoutMs`).
    assert_eq!(resolve_idle_timeout_minutes(None, Some(15)), Some(15));
    // `/timeout 5` wins over a different global default.
    assert_eq!(resolve_idle_timeout_minutes(Some(5), Some(30)), Some(5));
    // `/timeout off` (0) disables the watchdog even with a global default.
    assert_eq!(resolve_idle_timeout_minutes(Some(0), Some(30)), None);
    // Absent / 0 preference means no watchdog.
    assert_eq!(resolve_idle_timeout_minutes(None, None), None);
    assert_eq!(resolve_idle_timeout_minutes(None, Some(0)), None);
    // The global preference is clamped to 1-120, like TS.
    assert_eq!(resolve_idle_timeout_minutes(None, Some(999)), Some(120));
}

#[tokio::test]
async fn bridge_resolves_the_idle_timeout_from_preferences_and_the_scope_override() {
    let root = tempfile::tempdir().unwrap();
    let mut profile = profile();
    profile
        .preferences
        .get_or_insert_with(Preferences::default)
        .run_idle_timeout_minutes = Some(20);
    let bridge = test_bridge(root.path(), profile);
    let scope = "oc_idle";

    // No `/timeout` override: the profile preference is the default.
    assert_eq!(bridge.run_idle_timeout_minutes(scope).await, Some(20));

    // A per-scope override wins over the preference.
    bridge
        .sessions
        .lock()
        .await
        .set_idle_timeout_minutes(scope, 5)
        .unwrap();
    assert_eq!(bridge.run_idle_timeout_minutes(scope).await, Some(5));

    // `/timeout 0` disables the watchdog for this scope only.
    bridge
        .sessions
        .lock()
        .await
        .set_idle_timeout_minutes(scope, 0)
        .unwrap();
    assert_eq!(bridge.run_idle_timeout_minutes(scope).await, None);

    // `/timeout default` clears the override and falls back to the profile.
    assert!(
        bridge
            .sessions
            .lock()
            .await
            .clear_idle_timeout_override(scope)
            .unwrap()
    );
    assert_eq!(bridge.run_idle_timeout_minutes(scope).await, Some(20));
}

#[test]
fn idle_watchdog_pauses_while_a_tool_is_in_flight_and_rearms_when_it_returns() {
    let start = tokio::time::Instant::now();
    let mut watchdog = IdleWatchdog::new(Some(1), Duration::from_secs(60), start);
    assert_eq!(
        watchdog.deadline(),
        Some(start + Duration::from_secs(60)),
        "a fresh run arms the idle timer immediately"
    );

    // A tool call pauses the watchdog: the agent may legitimately be
    // silent while the tool runs (an OAuth flow waiting on the user).
    watchdog.observe(
        &AgentEvent::ToolUse {
            id: "t1".into(),
            name: "Bash".into(),
            input: json!({ "command": "sleep 600" }),
        },
        start,
    );
    assert_eq!(watchdog.deadline(), None);

    // Other events do not re-arm it while the tool window is open.
    watchdog.observe(
        &AgentEvent::Thinking {
            delta: "waiting for the tool".into(),
        },
        start,
    );
    assert_eq!(watchdog.deadline(), None);

    // The matching tool_result drains the set and re-arms the timer.
    let returned = start + Duration::from_secs(5);
    watchdog.observe(
        &AgentEvent::ToolResult {
            id: "t1".into(),
            output: "done".into(),
            is_error: false,
        },
        returned,
    );
    assert_eq!(
        watchdog.deadline(),
        Some(returned + Duration::from_secs(60))
    );

    // Overlapping tools keep it paused until the last one returns.
    for id in ["t2", "t3"] {
        watchdog.observe(
            &AgentEvent::ToolUse {
                id: id.into(),
                name: "Read".into(),
                input: json!({}),
            },
            returned,
        );
    }
    watchdog.observe(
        &AgentEvent::ToolResult {
            id: "t2".into(),
            output: String::new(),
            is_error: false,
        },
        returned,
    );
    assert_eq!(watchdog.deadline(), None);
    watchdog.observe(
        &AgentEvent::ToolResult {
            id: "t3".into(),
            output: String::new(),
            is_error: false,
        },
        returned,
    );
    assert!(watchdog.deadline().is_some());
}

#[test]
fn idle_watchdog_pauses_while_an_acp_interaction_is_pending() {
    let start = tokio::time::Instant::now();
    let mut watchdog = IdleWatchdog::new(Some(1), Duration::from_secs(60), start);
    watchdog.observe(
        &AgentEvent::InteractionPending {
            request_id: "acp-1-1".into(),
        },
        start,
    );
    assert_eq!(watchdog.deadline(), None);
    // Streaming text or tool updates while an approval card is pending
    // must not re-arm the idle timer.
    let later = start + Duration::from_secs(30);
    watchdog.observe(
        &AgentEvent::Text {
            delta: "still streaming while waiting".into(),
        },
        later,
    );
    assert_eq!(watchdog.deadline(), None);
    watchdog.observe(
        &AgentEvent::ToolUse {
            id: "t1".into(),
            name: "Read".into(),
            input: json!({}),
        },
        later,
    );
    assert_eq!(watchdog.deadline(), None);
    watchdog.observe(
        &AgentEvent::InteractionResolved {
            request_id: "acp-1-1".into(),
        },
        later,
    );
    // The tool is still in flight, so resolving alone does not re-arm.
    assert_eq!(watchdog.deadline(), None);
    let returned = later + Duration::from_secs(5);
    watchdog.observe(
        &AgentEvent::ToolResult {
            id: "t1".into(),
            output: "ok".into(),
            is_error: false,
        },
        returned,
    );
    assert_eq!(
        watchdog.deadline(),
        Some(returned + Duration::from_secs(60))
    );

    // Pending then resolved without a tool re-arms from the resolution.
    watchdog.observe(
        &AgentEvent::InteractionPending {
            request_id: "acp-1-2".into(),
        },
        returned,
    );
    assert_eq!(watchdog.deadline(), None);
    let resolved = returned + Duration::from_secs(7);
    watchdog.observe(
        &AgentEvent::InteractionResolved {
            request_id: "acp-1-2".into(),
        },
        resolved,
    );
    assert_eq!(
        watchdog.deadline(),
        Some(resolved + Duration::from_secs(60))
    );
    assert!(watchdog.pending_interactions.is_empty());
}

#[test]
fn idle_watchdog_rearms_on_text_and_thinking_activity() {
    let start = tokio::time::Instant::now();
    let mut watchdog = IdleWatchdog::new(Some(2), Duration::from_secs(60), start);
    let first = watchdog.deadline().unwrap();
    let text_at = start + Duration::from_secs(30);
    watchdog.observe(&AgentEvent::Text { delta: "hi".into() }, text_at);
    assert_eq!(
        watchdog.deadline(),
        Some(text_at + Duration::from_secs(120))
    );
    assert!(watchdog.deadline().unwrap() > first);
    let thinking_at = text_at + Duration::from_secs(10);
    watchdog.observe(&AgentEvent::Thinking { delta: "hm".into() }, thinking_at);
    assert_eq!(
        watchdog.deadline(),
        Some(thinking_at + Duration::from_secs(120))
    );
    // Text/thinking events are irrelevant to the tool window.
    assert!(watchdog.in_flight_tools.is_empty());
}

#[test]
fn the_wall_clock_is_only_armed_when_the_idle_watchdog_is_disabled() {
    let now = tokio::time::Instant::now();
    // Idle watchdog on: no wall-clock deadline (TS has none either).
    assert_eq!(wall_clock_deadline(Some(15), now), None);
    // Idle watchdog off: the 30-minute cap stays as the safety net.
    assert_eq!(wall_clock_deadline(None, now), Some(now + RUN_TIMEOUT));
    assert_eq!(
        IdleWatchdog::new(None, Duration::from_secs(60), now).deadline(),
        None
    );
}

#[tokio::test]
async fn idle_expiry_stops_the_run_and_renders_the_ts_timeout_notice() {
    let start = tokio::time::Instant::now();
    let watchdog = IdleWatchdog::new(Some(15), Duration::from_secs(60), start);
    let mut source = PendingSource;
    let mut pending = EventSource::next_events(&mut source);
    let interrupt = RunInterrupt::new();
    // The watchdog deadline has been reached: no agent event arrived and
    // no tool is in flight, so the tick must fire instead of waiting.
    let tick = next_tick(&mut pending, &interrupt, None, None, Some(start)).await;
    assert!(
        matches!(tick, LoopTick::IdleTimeout),
        "an idle run must yield to the idle watchdog"
    );
    drop(pending);

    // What the run loop does on `IdleTimeout`: keep the partial answer,
    // mark the TS terminal, then render the final card.
    let mut view = RunView::default();
    view.apply(&AgentEvent::Text {
        delta: "partial answer".into(),
    });
    view.mark_idle_timeout(watchdog.minutes().unwrap());
    assert_eq!(view.terminal(), Terminal::IdleTimeout);
    assert_eq!(view.idle_timeout_minutes, Some(15));
    assert_eq!(view.best_answer(), "partial answer");

    let card = build_card(&profile(), &view, card_status(&view), Instant::now(), None);
    let payload = serde_json::to_string(card.as_value()).unwrap();
    assert!(payload.contains("partial answer"), "{payload}");
    assert!(payload.contains("⏱ 15 分钟无响应,已自动终止"), "{payload}");
    assert!(
        !payload.contains("__bridge_cb"),
        "a timed-out run must not keep a stop button: {payload}"
    );
    assert_eq!(card.as_value()["config"]["summary"]["content"], "已超时");
    assert_eq!(card_status(&view), "已超时");

    // Text and markdown replies use the view's watchdog minutes for the
    // notice, exactly like TS `renderText` reading `state.idleTimeoutMinutes`.
    assert!(
        text_final_body(&profile(), &view).contains("⏱ 15 分钟无响应,已自动终止"),
        "text notice must report the watchdog minutes"
    );
    assert!(
        markdown_final_body(&profile(), &view).contains("⏱ 15 分钟无响应,已自动终止"),
        "markdown notice must report the watchdog minutes"
    );
}

#[tokio::test]
async fn cooperative_interrupt_keeps_the_partial_answer_and_a_terminal_card() {
    let interrupt = RunInterrupt::new();
    let signal = Arc::clone(&interrupt);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        signal.request();
    });

    let mut source = PendingSource;
    let mut pending = EventSource::next_events(&mut source);
    let deadline = Some(tokio::time::Instant::now() + RUN_TIMEOUT);
    let tick = next_tick(&mut pending, &interrupt, deadline, None, None).await;
    assert!(
        matches!(tick, LoopTick::Interrupted),
        "a pending agent read must yield to the stop signal"
    );

    // What the run loop does after the tick: keep the streamed text, mark
    // the terminal, then render the final card.
    let mut view = RunView::default();
    view.apply(&AgentEvent::Text {
        delta: "partial answer".into(),
    });
    view.mark_interrupted();
    assert_eq!(view.best_answer(), "partial answer");

    let card = build_card(&profile(), &view, card_status(&view), Instant::now(), None);
    let payload = serde_json::to_string(card.as_value()).unwrap();
    assert!(payload.contains("partial answer"), "{payload}");
    assert!(payload.contains("⏹ 已被中断"), "{payload}");
    assert!(!payload.contains("运行中"), "stale running card: {payload}");
    assert!(
        !payload.contains("__bridge_cb"),
        "live button left: {payload}"
    );
    assert_eq!(card.as_value()["config"]["summary"]["content"], "已中断");
    assert_eq!(card_status(&view), "已中断");
}

#[tokio::test]
async fn stop_button_requests_a_cooperative_interrupt_instead_of_aborting() {
    let root = tempfile::tempdir().unwrap();
    let mut profile = profile();
    profile.access = Some(Access {
        admins: vec!["ou_admin".into()],
        ..Access::default()
    });
    let bridge = test_bridge(root.path(), profile);
    let scope = "oc_1";
    let interrupt = RunInterrupt::new();
    let task = tokio::spawn(std::future::pending::<()>());
    {
        let mut active = lock(&bridge.active);
        active.insert(
            scope.to_string(),
            ActiveRun {
                id: 42,
                abort: task.abort_handle(),
                interrupt: Some(Arc::clone(&interrupt)),
                interactions: None,
            },
        );
    }

    let event = card_action_event(json!({
        "__bridge_cb": true,
        "action": "stop",
        "scope": scope,
        "token": bridge.tokens.sign(scope, "stop"),
    }));
    assert_eq!(
        bridge.handle_card_action(&event).await.as_deref(),
        Some("已停止当前任务。")
    );
    assert!(
        interrupt.is_requested(),
        "the stop button must signal the run, not silently abort it"
    );
    assert!(
        bridge.is_scope_active(scope),
        "the run stays registered until its finalize completes"
    );

    // The run loop finishes finalize and its guard releases the scope.
    bridge.finish_run(scope, 42);
    assert!(!bridge.is_scope_active(scope));
    task.abort();
}

#[tokio::test]
async fn stop_command_signals_a_cooperative_run() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), profile());
    let scope = "oc_1";
    let interrupt = RunInterrupt::new();
    let task = tokio::spawn(std::future::pending::<()>());
    {
        let mut active = lock(&bridge.active);
        active.insert(
            scope.to_string(),
            ActiveRun {
                id: 7,
                abort: task.abort_handle(),
                interrupt: Some(Arc::clone(&interrupt)),
                interactions: None,
            },
        );
    }

    let text = "/stop";
    let reply = bridge
        .handle_command(&message("om_stop", "ou_1", "user", text), text)
        .await
        .expect("handled");
    assert_eq!(reply, "已停止当前任务。");
    assert!(interrupt.is_requested());
    assert!(
        bridge.is_scope_active(scope),
        "the cooperative run finalizes before its guard releases the scope"
    );
    bridge.finish_run(scope, 7);
    assert!(!bridge.is_scope_active(scope));
    task.abort();
}

#[tokio::test]
async fn stop_watchdog_aborts_a_run_whose_finalize_hangs() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), profile());
    let scope = "oc_1".to_string();
    let interrupt = RunInterrupt::new();

    let bridge_task = Arc::clone(&bridge);
    let task_scope = scope.clone();
    let hung = tokio::spawn(async move {
        let _guard = RunGuard {
            bridge: bridge_task,
            scope: task_scope,
            id: 9,
            permit: None,
        };
        std::future::pending::<()>().await;
    });
    {
        let mut active = lock(&bridge.active);
        active.insert(
            scope.clone(),
            ActiveRun {
                id: 9,
                abort: hung.abort_handle(),
                interrupt: Some(Arc::clone(&interrupt)),
                interactions: None,
            },
        );
    }

    assert!(bridge.stop_scope(&scope).0);
    assert!(interrupt.is_requested());
    assert!(bridge.is_scope_active(&scope));

    let error = tokio::time::timeout(Duration::from_secs(5), hung)
        .await
        .expect("watchdog aborts the hung run")
        .expect_err("watchdog abort yields JoinError");
    assert!(error.is_cancelled());
    assert!(
        !bridge.is_scope_active(&scope),
        "the run guard must clear the scope after the watchdog abort"
    );
}

#[test]
fn markdown_mode_card_is_a_single_markdown_element_without_controls() {
    let mut view = RunView::default();
    view.apply(&AgentEvent::Thinking {
        delta: "inline reasoning".into(),
    });
    view.apply(&AgentEvent::Text {
        delta: "answer".into(),
    });
    view.apply(&AgentEvent::ToolUse {
        id: "t1".into(),
        name: "Bash".into(),
        input: json!({ "command": "pwd" }),
    });
    view.apply(&AgentEvent::Done {
        session_id: None,
        thread_id: None,
        termination_reason: TerminationReason::Normal,
    });
    let mut profile = profile();
    profile
        .preferences
        .get_or_insert_with(Preferences::default)
        .reasoning_display = Some(ReasoningDisplay::Inline);

    let card = build_markdown_card(&profile, &view, false);
    let value = card.as_value();
    let elements = value["body"]["elements"].as_array().unwrap();
    assert_eq!(elements.len(), 1, "only the markdown element: {value}");
    assert_eq!(elements[0]["tag"], "markdown");
    assert_eq!(elements[0]["element_id"], STREAMING_ELEMENT_ID);
    assert_eq!(value["config"]["streaming_mode"], false);

    let payload = serde_json::to_string(value).unwrap();
    assert!(payload.contains("answer"), "{payload}");
    assert!(payload.contains("inline reasoning"), "{payload}");
    assert!(!payload.contains("__bridge_cb"), "{payload}");
    assert!(!payload.contains("\"tag\":\"button\""), "{payload}");
    // No rich-card tool panel / footer note elements.
    assert!(!payload.contains("**工具**"), "{payload}");
    assert!(!payload.contains("\"tag\":\"note\""), "{payload}");
}

#[test]
fn card_mode_keeps_the_tool_panel_status_footer_and_signed_stop_button() {
    let mut view = RunView::default();
    view.apply(&AgentEvent::Text {
        delta: "answer".into(),
    });
    view.apply(&AgentEvent::ToolUse {
        id: "t1".into(),
        name: "Bash".into(),
        input: json!({ "command": "pwd" }),
    });
    let card = build_card(
        &profile(),
        &view,
        card_status(&view),
        Instant::now(),
        Some(("oc_1", "deadbeef")),
    );
    let payload = serde_json::to_string(card.as_value()).unwrap();
    // The flat 6-line "**工具**" block is gone: each tool call is a panel.
    assert!(!payload.contains("**工具**"), "{payload}");
    assert!(
        payload.contains("\"tag\":\"collapsible_panel\""),
        "{payload}"
    );
    assert!(payload.contains("⏳ **Bash** — pwd"), "{payload}");
    // The live footer phrase precedes the bridge metadata note and button.
    assert!(payload.contains("🧰 正在调用工具"), "{payload}");
    assert!(payload.contains("\"tag\":\"note\""), "{payload}");
    assert!(payload.contains("__bridge_cb"), "{payload}");
    assert!(payload.contains("deadbeef"), "{payload}");
    assert!(payload.contains("⏹ 终止"), "{payload}");
    let phrase = payload.find("🧰 正在调用工具").unwrap();
    let meta = payload.find("Claude Code").unwrap();
    let button = payload.find("⏹ 终止").unwrap();
    assert!(phrase < meta && meta < button, "{payload}");
}

#[test]
fn paused_progress_frames_are_final_and_carry_the_pause_note_once() {
    let mut view = RunView::default();
    view.apply(&AgentEvent::Text {
        delta: "partial answer".into(),
    });

    let markdown = build_markdown_card(&profile(), &view, true);
    let payload = serde_json::to_string(markdown.as_value()).unwrap();
    assert_eq!(markdown.as_value()["config"]["streaming_mode"], false);
    assert_eq!(
        markdown.as_value()["config"]["summary"]["content"],
        "仍在运行"
    );
    assert!(payload.contains("partial answer"), "{payload}");
    assert!(payload.contains(STREAM_PAUSED_NOTE), "{payload}");
    assert!(!payload.contains("正在输出"), "{payload}");
    assert!(!payload.contains("__bridge_cb"), "{payload}");
    assert!(!payload.contains("\"tag\":\"button\""), "{payload}");
    assert_eq!(payload.matches(STREAM_PAUSED_NOTE).count(), 1);

    let rich = paused_rich_card(&profile(), &view, Instant::now());
    let payload = serde_json::to_string(rich.as_value()).unwrap();
    assert_eq!(rich.as_value()["config"]["streaming_mode"], false);
    assert_eq!(rich.as_value()["config"]["summary"]["content"], "仍在运行");
    assert!(payload.contains("partial answer"), "{payload}");
    assert!(payload.contains(STREAM_PAUSED_NOTE), "{payload}");
    assert!(!payload.contains("__bridge_cb"), "{payload}");
    assert!(!payload.contains("\"tag\":\"button\""), "{payload}");
    assert_eq!(payload.matches(STREAM_PAUSED_NOTE).count(), 1);
}

#[tokio::test]
async fn expiry_pause_tick_fires_once_then_the_loop_stops_pausing() {
    let interrupt = RunInterrupt::new();
    let mut source = PendingSource;
    let mut pending = EventSource::next_events(&mut source);
    let deadline = Some(tokio::time::Instant::now() + RUN_TIMEOUT);
    let already_due = tokio::time::Instant::now();

    assert!(matches!(
        next_tick(&mut pending, &interrupt, deadline, Some(already_due), None).await,
        LoopTick::PauseElapsed
    ));
    // The run loop passes `None` once paused, so no second pause frame can
    // be produced while the run keeps streaming.
    let after_pause = tokio::time::timeout(
        Duration::from_millis(30),
        next_tick(&mut pending, &interrupt, deadline, None, None),
    )
    .await;
    assert!(
        after_pause.is_err(),
        "a paused loop must not emit another pause tick"
    );
}

#[test]
fn interrupted_text_mode_keeps_the_partial_answer() {
    let mut view = RunView::default();
    view.apply(&AgentEvent::Text {
        delta: "partial answer".into(),
    });
    view.mark_interrupted();
    assert_eq!(
        text_final_body(&profile(), &view),
        "partial answer\n\n⏹ 已被中断"
    );
}

#[test]
fn card_contains_answer_tools_and_footer() {
    let mut view = RunView::default();
    view.apply(&AgentEvent::Text {
        delta: "hello".into(),
    });
    view.apply(&AgentEvent::ToolUse {
        id: "t1".into(),
        name: "Bash".into(),
        input: json!({ "command": "ls" }),
    });
    view.apply(&AgentEvent::Done {
        session_id: None,
        thread_id: None,
        termination_reason: TerminationReason::Normal,
    });
    let card = build_card(&profile(), &view, "完成", Instant::now(), None);
    let text = serde_json::to_string(card.as_value()).unwrap();
    assert!(text.contains("hello"));
    assert!(text.contains("Bash"));
    assert!(text.contains("完成"));
}

#[test]
fn run_card_exposes_the_streaming_element_and_safe_window() {
    let mut view = RunView::default();
    view.apply(&AgentEvent::Text {
        delta: "hello".into(),
    });
    let card = build_card(
        &profile(),
        &view,
        "运行中",
        Instant::now(),
        Some(("oc_1", "deadbeef")),
    );
    assert_eq!(
        card.as_value()["body"]["elements"][0]["element_id"],
        STREAMING_ELEMENT_ID
    );

    // The bridge guard is the crate's CardKit constant, below Feishu's
    // ~10 minute server cutoff.
    assert_eq!(CARD_SAFE_AGE, Duration::from_secs(8 * 60 + 30));
    assert!(CARD_SAFE_AGE < Duration::from_secs(10 * 60));
}

#[test]
fn running_card_carries_signed_stop_button() {
    let view = RunView::default();
    let card = build_card(
        &profile(),
        &view,
        "运行中",
        Instant::now(),
        Some(("oc_1", "deadbeef")),
    );
    let text = serde_json::to_string(card.as_value()).unwrap();
    assert!(text.contains("__bridge_cb"));
    assert!(text.contains("deadbeef"));
    assert!(text.contains("⏹ 终止"));

    let finished = build_card(&profile(), &view, "完成", Instant::now(), None);
    let text = serde_json::to_string(finished.as_value()).unwrap();
    assert!(!text.contains("__bridge_cb"));
}

#[test]
fn show_tool_calls_false_hides_only_the_tool_panels() {
    let mut view = RunView::default();
    view.apply(&AgentEvent::Text {
        delta: "the answer".into(),
    });
    view.apply(&AgentEvent::ToolUse {
        id: "t1".into(),
        name: "Bash".into(),
        input: json!({ "command": "ls" }),
    });
    let shown = serde_json::to_string(
        build_card(&profile(), &view, "运行中", Instant::now(), None).as_value(),
    )
    .unwrap();
    assert!(shown.contains("Bash"), "{shown}");
    assert!(shown.contains("the answer"), "{shown}");

    let mut hidden = profile();
    hidden
        .preferences
        .get_or_insert_with(Preferences::default)
        .show_tool_calls = Some(false);
    let hidden_payload = serde_json::to_string(
        build_card(&hidden, &view, "运行中", Instant::now(), None).as_value(),
    )
    .unwrap();
    assert!(!hidden_payload.contains("Bash"), "{hidden_payload}");
    // Hiding tools must not hide the answer or the stop/footer plumbing.
    assert!(hidden_payload.contains("the answer"), "{hidden_payload}");
    assert!(hidden_payload.contains("正在调用工具"), "{hidden_payload}");
}

#[test]
fn huge_answers_are_kept_whole() {
    // Regression for the old 8000-char card cap: a long answer must render
    // in full (the only remaining cap is a 100k CardKit sanity guard).
    let answer = "x".repeat(9_000);
    let mut view = RunView::default();
    view.apply(&AgentEvent::Text {
        delta: answer.clone(),
    });
    view.apply(&AgentEvent::Done {
        session_id: None,
        thread_id: None,
        termination_reason: TerminationReason::Normal,
    });
    let card = build_card(&profile(), &view, card_status(&view), Instant::now(), None);
    let text = serde_json::to_string(card.as_value()).unwrap();
    assert!(text.contains(&answer), "answer was truncated: {text}");
    assert!(!text.contains("内容过长已截断"), "{text}");
    assert_eq!(text_final_body(&profile(), &view), answer);
    assert_eq!(markdown_final_body(&profile(), &view), answer);
}

#[test]
fn text_render_options_follow_profile_preferences() {
    let options = text_render_options(&profile());
    assert_eq!(options.format, TextFormat::Plain);
    assert!(options.show_tool_calls);
    assert!(!options.reasoning);

    // Only `inline` shows reasoning in a text reply; `auto` is card-only,
    // `off` disables it and `bubble` is the separate COT stream.
    for (display, expected) in [
        ("auto", false),
        ("off", false),
        ("inline", true),
        ("bubble", false),
    ] {
        let profile: ProfileConfig = serde_json::from_value(json!({
            "preferences": {
                "reasoningDisplay": display,
                "showToolCalls": false
            }
        }))
        .expect("profile fixture");
        let options = text_render_options(&profile);
        assert_eq!(options.reasoning, expected, "reasoningDisplay={display}");
        assert!(!options.show_tool_calls, "showToolCalls=false");
    }
}

#[test]
fn text_final_body_uses_the_text_renderer() {
    let mut view = RunView::default();
    view.apply(&AgentEvent::Text {
        delta: "hello".into(),
    });
    view.apply(&AgentEvent::ToolUse {
        id: "t1".into(),
        name: "Bash".into(),
        input: json!({ "command": "pwd" }),
    });
    view.apply(&AgentEvent::Done {
        session_id: None,
        thread_id: None,
        termination_reason: TerminationReason::Normal,
    });

    assert_eq!(text_final_body(&profile(), &view), "hello\n\n• Bash — pwd");

    let mut hidden_tools = profile();
    hidden_tools
        .preferences
        .as_mut()
        .expect("default preferences")
        .show_tool_calls = Some(false);
    assert_eq!(text_final_body(&hidden_tools, &view), "hello");

    // Emails are neutralized in the final text path too.
    let mut email_view = RunView::default();
    email_view.apply(&AgentEvent::Text {
        delta: "mail team@example.org".into(),
    });
    email_view.apply(&AgentEvent::Done {
        session_id: None,
        thread_id: None,
        termination_reason: TerminationReason::Normal,
    });
    let body = text_final_body(&profile(), &email_view);
    assert!(body.contains("team[at]example.org"));
    assert!(!body.contains('@'));

    // No answer at all keeps the bridge's historical placeholder.
    let mut empty = RunView::default();
    empty.apply(&AgentEvent::Done {
        session_id: None,
        thread_id: None,
        termination_reason: TerminationReason::Normal,
    });
    assert_eq!(text_final_body(&profile(), &empty), "（没有输出）");
}

#[test]
fn profile_default_workspace_reads_the_extra_map() {
    let mut profile = profile();
    assert_eq!(profile_default_workspace(&profile), None);

    profile.extra.insert(
        "workspaces".to_string(),
        json!({ "default": "  /profile/work  " }),
    );
    assert_eq!(
        profile_default_workspace(&profile),
        Some(PathBuf::from("/profile/work"))
    );

    // Blank and non-string values are ignored, like the TS normalizer.
    profile
        .extra
        .insert("workspaces".to_string(), json!({ "default": "   " }));
    assert_eq!(profile_default_workspace(&profile), None);
    profile
        .extra
        .insert("workspaces".to_string(), json!({ "default": 7 }));
    assert_eq!(profile_default_workspace(&profile), None);
}

#[tokio::test]
async fn meeting_manager_starts_only_when_the_profile_opts_in() {
    let root = tempfile::tempdir().expect("temp home");
    let paths = AppPaths::resolve(root.path(), "test").expect("app paths");
    let workspace = root.path().join("workspace");
    let channel = Channel::new("cli_test_app", "secret", TenantBrand::Feishu);
    let agent = PathBuf::from("/nonexistent/larkline-test-agent");

    // Disabled by default: no manager, and pushes are not consumed.
    let bridge = Arc::new(
        Bridge::new(
            channel.clone(),
            profile(),
            agent.clone(),
            workspace.clone(),
            None,
            None,
            paths.clone(),
            None,
        )
        .expect("bridge"),
    );
    assert!(!bridge.start_meeting());
    assert!(bridge.meeting_manager().is_none());
    assert!(!bridge.handle_meeting_event(&json!({
        "header": {"event_type": "vc.bot.meeting_ended_v1"},
        "event": {"meeting": {"id": "70001"}}
    })));

    // Enabling it in `extra.meeting` starts the poll task and routes pushes.
    let mut enabled = profile();
    enabled.extra.insert(
        "meeting".to_string(),
        json!({"enabled": true, "trigger": "@小助手"}),
    );
    let bridge = Arc::new(
        Bridge::new(channel, enabled, agent, workspace, None, None, paths, None).expect("bridge"),
    );
    assert!(bridge.start_meeting());
    let manager = bridge.meeting_manager().expect("manager");
    assert_eq!(manager.config().trigger, "@小助手");
    assert!(bridge.handle_meeting_event(&json!({
        "header": {"event_type": "vc.bot.meeting_ended_v1"},
        "event": {"meeting": {"id": "70001"}}
    })));
    assert_eq!(manager.push_health().received, 1);
    assert!(!bridge.handle_meeting_event(&json!({
        "header": {"event_type": "im.message.receive_v1"}
    })));

    bridge.stop_meeting().await;
    assert!(bridge.meeting_manager().is_none());
}

#[test]
fn validate_cd_target_canonicalizes_an_existing_directory() {
    let root = tempfile::tempdir().unwrap();
    let nested = root.path().join("nested");
    fs::create_dir_all(&nested).unwrap();

    // `nested/..` exercises the canonicalization (and must resolve to the
    // temp root, not to a path containing `..`).
    let requested = nested.join("..");
    let resolved = validate_cd_target(requested.to_str().unwrap()).unwrap();
    assert_eq!(resolved, root.path().canonicalize().unwrap());
    assert!(resolved.is_absolute());
}

#[test]
fn validate_cd_target_rejects_relative_paths_and_empty_arguments() {
    for input in ["", "   "] {
        let err = validate_cd_target(input).unwrap_err();
        assert!(err.contains("用法"), "{err}");
    }
    for input in ["relative/path", "../work", "~user/work"] {
        let err = validate_cd_target(input).unwrap_err();
        assert!(err.contains("绝对路径"), "{err}");
    }
    // A bare `~` with no home available is a distinct, actionable error.
    let err = validate_cd_target_with_home("~", None).unwrap_err();
    assert!(err.contains("主目录"), "{err}");
}

#[test]
fn validate_cd_target_expands_tilde_against_home() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let work = home.join("work");
    fs::create_dir_all(&work).unwrap();

    assert_eq!(
        validate_cd_target_with_home("~", Some(&home)).unwrap(),
        home.canonicalize().unwrap()
    );
    assert_eq!(
        validate_cd_target_with_home("~/work", Some(&home)).unwrap(),
        work.canonicalize().unwrap()
    );
    assert_eq!(
        expand_tilde_with_home("~/client work", Some(&home)).unwrap(),
        home.join("client work")
    );

    // Only the `~` / `~/…` forms are accepted, matching TS.
    let err = validate_cd_target_with_home("~user/work", Some(&home)).unwrap_err();
    assert!(err.contains("绝对路径"), "{err}");
    let err = validate_cd_target_with_home("~/missing", Some(&home)).unwrap_err();
    assert!(err.contains("不存在"), "{err}");
}

#[test]
fn validate_cd_target_rejects_missing_paths() {
    let root = tempfile::tempdir().unwrap();
    let missing = root.path().join("missing");
    let err = validate_cd_target(missing.to_str().unwrap()).unwrap_err();
    assert!(err.contains("不存在"), "{err}");
}

#[test]
fn validate_cd_target_rejects_files() {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("notes.txt");
    fs::write(&file, "hello").unwrap();
    let err = validate_cd_target(file.to_str().unwrap()).unwrap_err();
    assert!(err.contains("不是目录"), "{err}");
}

#[test]
fn effective_cwd_prefers_the_chat_override_over_the_profile_default() {
    let root = tempfile::tempdir().unwrap();
    let mut store =
        WorkspaceStore::load_with_default(root.path().join("workspaces.json"), "/profile/default")
            .unwrap();
    store.set("oc_1", "/work/one").unwrap();

    assert_eq!(
        effective_cwd(&store, "oc_1", Path::new("/cli/default")),
        PathBuf::from("/work/one")
    );
    assert_eq!(
        effective_cwd(&store, "oc_2", Path::new("/cli/default")),
        PathBuf::from("/profile/default")
    );
}

#[test]
fn effective_cwd_uses_the_fallback_when_the_store_has_no_default() {
    let root = tempfile::tempdir().unwrap();
    let store = WorkspaceStore::load(root.path().join("workspaces.json")).unwrap();
    assert_eq!(
        effective_cwd(&store, "oc_1", Path::new("/cli/default")),
        PathBuf::from("/cli/default")
    );
    assert_eq!(
        default_cwd(&store, Path::new("/cli/default")),
        PathBuf::from("/cli/default")
    );
}

// ---- card callbacks -------------------------------------------------

fn test_bridge(root: &Path, profile: ProfileConfig) -> Arc<Bridge> {
    test_bridge_with_app_secret(root, profile, None)
}

/// Bridge with the profile's resolved App Secret threaded through exactly
/// as `larkline run` does.
fn test_bridge_with_app_secret(
    root: &Path,
    profile: ProfileConfig,
    app_secret: Option<&str>,
) -> Arc<Bridge> {
    // Never hit the owner API from a unit test: the real source would try
    // to reach Feishu. Tests that exercise owner gating install their own
    // FakeOwnerSource with `test_bridge_with_owner`.
    test_bridge_with_owner_and_secret(
        root,
        profile,
        FakeOwnerSource::failure("offline test"),
        app_secret,
    )
}

fn test_bridge_with_owner(
    root: &Path,
    profile: ProfileConfig,
    owner_source: Arc<dyn OwnerSource>,
) -> Arc<Bridge> {
    test_bridge_with_owner_and_secret(root, profile, owner_source, None)
}

fn test_bridge_with_owner_and_secret(
    root: &Path,
    profile: ProfileConfig,
    owner_source: Arc<dyn OwnerSource>,
    app_secret: Option<&str>,
) -> Arc<Bridge> {
    let paths = AppPaths::resolve(root, "test").expect("app paths");
    let channel = Channel::new("cli_test_app", "secret", TenantBrand::Feishu);
    let mut bridge = Bridge::new(
        channel,
        profile,
        PathBuf::from("/nonexistent/larkline-test-agent"),
        root.join("workspace"),
        None,
        None,
        paths,
        app_secret,
    )
    .expect("bridge");
    bridge.owner = OwnerGate::new(owner_source);
    Arc::new(bridge)
}

/// Profile whose access policy accepts the fixture clicker (`ou_1`).
fn clickable_profile() -> ProfileConfig {
    // Card-click access uses the TS union; allow the fixture clicker.
    let mut profile = profile();
    profile.access = Some(Access {
        allowed_users: vec!["ou_1".into()],
        ..Access::default()
    });
    profile
}

fn callback_profile(secret: &str) -> ProfileConfig {
    let mut profile = clickable_profile();
    profile
        .extra
        .insert("callback".to_string(), json!({ "secret": secret }));
    profile
}

fn sign_callback(secret: &str, nonce: &str) -> String {
    CallbackAuth::new(vec![CallbackKey {
        version: 1,
        secret: secret.to_string(),
        retired: false,
    }])
    .expect("auth")
    .sign(&CallbackSignInput {
        run_id: "run_1".to_string(),
        scope: "oc_1".to_string(),
        chat_id: "oc_1".to_string(),
        operator_open_id: "ou_1".to_string(),
        action: AGENT_CALLBACK_ACTION.to_string(),
        policy_fingerprint: "fp_1".to_string(),
        ttl_ms: 60_000,
        nonce: Some(nonce.to_string()),
    })
    .expect("token")
}

fn card_action_event(value: Value) -> CardActionEvent {
    card_action_event_in(value, "oc_1")
}

fn card_action_event_in(value: Value, chat_id: &str) -> CardActionEvent {
    CardActionEvent {
        context: EventContext {
            event_id: "evt_1".to_string(),
            tenant_key: None,
            create_time: None,
        },
        operator: CardActionOperator {
            tenant_key: None,
            user_id: Some("on_1".to_string()),
            open_id: Some("ou_1".to_string()),
            union_id: None,
        },
        token: None,
        action: CardActionPayload {
            value,
            tag: None,
            timezone: None,
            name: None,
            form_value: None,
            input_value: None,
            option: None,
            options: Vec::new(),
            checked: None,
            raw: Value::Null,
        },
        host: None,
        delivery_type: None,
        card_context: Some(CardActionContext {
            url: None,
            preview_token: None,
            open_message_id: Some("om_card".to_string()),
            open_chat_id: Some(chat_id.to_string()),
            raw: Value::Null,
        }),
        raw: Value::Null,
    }
}

/// Pull the debounced batch the click was queued into.
fn take_batch(bridge: &Bridge) -> Vec<NormalizedMessage> {
    let now = Instant::now() + DEBOUNCE + Duration::from_millis(5);
    lock(&bridge.pending)
        .take_due(now)
        .map(|(_, batch)| batch)
        .unwrap_or_default()
}

#[test]
fn callback_markers_and_form_values_are_stripped() {
    let value = json!({
        "__bridge_cb": true,
        "bridge_token": "signed",
        "choice": "a",
        "ticket_id": 42
    });
    let stripped =
        strip_callback_markers(value.as_object().unwrap(), Some(&json!({ "input_1": "x" })));
    assert_eq!(
        serde_json::to_string(&stripped).unwrap(),
        r#"{"choice":"a","ticket_id":42,"form_value":{"input_1":"x"}}"#
    );

    let without_form = strip_callback_markers(value.as_object().unwrap(), None);
    assert_eq!(
        serde_json::to_string(&without_form).unwrap(),
        r#"{"choice":"a","ticket_id":42}"#
    );
}

#[test]
fn card_click_access_mirrors_the_ts_union_and_fails_closed() {
    let mut profile = profile();
    profile.access = Some(Access::default());
    assert!(!card_click_allowed(&profile, "oc_1", "ou_1"));

    profile.access = Some(Access {
        allowed_users: vec!["ou_dm".into()],
        ..Access::default()
    });
    assert!(card_click_allowed(&profile, "oc_1", "ou_dm"));
    assert!(!card_click_allowed(&profile, "oc_1", "ou_other"));

    profile.access = Some(Access {
        allowed_chats: vec!["oc_1".into()],
        ..Access::default()
    });
    assert!(card_click_allowed(&profile, "oc_1", "ou_anyone"));
    assert!(!card_click_allowed(&profile, "oc_2", "ou_anyone"));

    profile.access = Some(Access {
        admins: vec!["ou_admin".into()],
        ..Access::default()
    });
    assert!(card_click_allowed(&profile, "oc_2", "ou_admin"));

    profile.mode = ProfileMode::Team;
    profile.access = Some(Access::default());
    assert!(card_click_allowed(&profile, "oc_1", "ou_anyone"));
}

#[test]
fn config_set_validates_keys_and_values() {
    assert_eq!(
        parse_config_set("messageReply", "card").unwrap(),
        PreferenceEdit::MessageReply(MessageReplyMode::Card)
    );
    assert_eq!(
        parse_config_set("messageReply", "MARKDOWN").unwrap(),
        PreferenceEdit::MessageReply(MessageReplyMode::Markdown)
    );
    assert_eq!(
        parse_config_set("showToolCalls", "false").unwrap(),
        PreferenceEdit::ShowToolCalls(false)
    );
    assert_eq!(
        parse_config_set("showToolCalls", "TRUE").unwrap(),
        PreferenceEdit::ShowToolCalls(true)
    );
    assert_eq!(
        parse_config_set("maxConcurrentRuns", "5").unwrap(),
        PreferenceEdit::MaxConcurrentRuns(5)
    );
    // Same normalisation as the TypeScript config card: floor then clamp.
    assert_eq!(
        parse_config_set("maxConcurrentRuns", "2.9").unwrap(),
        PreferenceEdit::MaxConcurrentRuns(2)
    );
    assert_eq!(
        parse_config_set("maxConcurrentRuns", "99").unwrap(),
        PreferenceEdit::MaxConcurrentRuns(50)
    );
    for (key, value) in [
        ("messageReply", "html"),
        ("showToolCalls", "yes"),
        ("maxConcurrentRuns", "abc"),
        ("maxConcurrentRuns", "0"),
        ("unknown", "x"),
        ("", ""),
    ] {
        let err = parse_config_set(key, value).unwrap_err();
        assert!(
            err.contains("用法") || err.contains("1-50"),
            "{key}={value}: {err}"
        );
    }
}

#[tokio::test]
async fn agent_callback_is_forwarded_to_the_agent_as_a_card_click() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), callback_profile("s3cret"));
    let token = sign_callback("s3cret", "nonce_forward");
    let event = card_action_event(json!({
        "__bridge_cb": true,
        "bridge_token": token,
        "choice": "a",
        "ticket_id": 42
    }));

    assert!(bridge.handle_card_action(&event).await.is_none());

    let batch = take_batch(&bridge);
    assert_eq!(batch.len(), 1);
    assert_eq!(batch[0].chat_id, "oc_1");
    assert_eq!(batch[0].sender_id, "ou_1");
    assert_eq!(batch[0].message_id, "om_card");
    assert_eq!(
        batch[0].text,
        r#"[card-click] {"choice":"a","ticket_id":42}"#
    );
    assert!(!batch[0].text.contains("__bridge_cb"));
    assert!(!batch[0].text.contains("bridge_token"));
}

#[tokio::test]
async fn agent_callback_payload_fields_named_action_are_still_forwarded() {
    // An agent button may carry arbitrary state, including `action` and
    // `scope`; the presence of `bridge_token` must win over the native
    // button fields.
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), callback_profile("s3cret"));
    let token = sign_callback("s3cret", "nonce_state_fields");
    let event = card_action_event(json!({
        "__bridge_cb": true,
        "bridge_token": token,
        "action": "approve",
        "scope": "oc_other",
        "choice": "a"
    }));

    assert!(bridge.handle_card_action(&event).await.is_none());
    let batch = take_batch(&bridge);
    assert_eq!(batch.len(), 1);
    assert_eq!(
        batch[0].text,
        r#"[card-click] {"action":"approve","scope":"oc_other","choice":"a"}"#
    );
}

#[tokio::test]
async fn elicitation_callbacks_respect_bridge_token_guard_and_never_forward_internal_actions() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), callback_profile("s3cret"));
    let token = sign_callback("s3cret", "nonce_elicitation_action_name");
    let agent_event = card_action_event(json!({
        "__bridge_cb": true,
        "bridge_token": token,
        "action": "acp_elicitation:submit:7:req-1:ou_1",
        "action_type": "submit",
        "scope": "oc_1",
        "operator": "ou_1",
        "run_id": 7,
        "request_id": "req-1"
    }));
    assert!(bridge.handle_card_action(&agent_event).await.is_none());
    let batch = take_batch(&bridge);
    assert_eq!(batch.len(), 1);
    assert!(
        batch[0]
            .text
            .contains("acp_elicitation:submit:7:req-1:ou_1"),
        "{}",
        batch[0].text
    );

    let internal = card_action_event(json!({
        "__bridge_cb": true,
        "action": "acp_elicitation:submit:7:req-1:ou_1",
        "action_type": "submit",
        "scope": "oc_1",
        "operator": "ou_1",
        "run_id": 7,
        "request_id": "req-1",
        "token": "forged"
    }));
    let status = bridge.handle_card_action(&internal).await;
    assert_eq!(status.as_deref(), Some("操作已失效，请重新发起。"));
    assert!(take_batch(&bridge).is_empty());
}

#[tokio::test]
async fn agent_callback_with_a_forged_token_is_dropped() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), callback_profile("s3cret"));
    let forged = sign_callback("attacker", "nonce_forged");
    let event = card_action_event(json!({
        "__bridge_cb": true,
        "bridge_token": forged,
        "choice": "a"
    }));

    assert!(bridge.handle_card_action(&event).await.is_none());
    assert!(take_batch(&bridge).is_empty());
}

#[tokio::test]
async fn agent_callback_verifies_with_the_profile_app_secret() {
    // `larkline run` resolves the App Secret and hands it to `Bridge::new`;
    // the bridge installs it as key v1 exactly like TypeScript, so a
    // token minted by lark-cli verifies with no `extra.callback.*`.
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge_with_app_secret(root.path(), clickable_profile(), Some("app-s3cret"));
    let token = sign_callback("app-s3cret", "nonce_app_secret");
    let event = card_action_event(json!({
        "__bridge_cb": true,
        "bridge_token": token,
        "choice": "b"
    }));

    assert!(bridge.handle_card_action(&event).await.is_none());
    let batch = take_batch(&bridge);
    assert_eq!(batch.len(), 1);
    assert_eq!(batch[0].text, r#"[card-click] {"choice":"b"}"#);
}

#[tokio::test]
async fn explicit_callback_key_wins_over_the_profile_app_secret() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge_with_app_secret(
        root.path(),
        callback_profile("explicit"),
        Some("app-s3cret"),
    );

    // The App Secret is not added as a fallback key version when an
    // explicit key exists: its token is rejected.
    let app_token = sign_callback("app-s3cret", "nonce_app_fallback");
    let app_event = card_action_event(json!({
        "__bridge_cb": true,
        "bridge_token": app_token
    }));
    assert!(bridge.handle_card_action(&app_event).await.is_none());
    assert!(take_batch(&bridge).is_empty());

    // The explicitly configured key still verifies.
    let explicit_token = sign_callback("explicit", "nonce_explicit");
    let explicit_event = card_action_event(json!({
        "__bridge_cb": true,
        "bridge_token": explicit_token,
        "choice": "a"
    }));
    assert!(bridge.handle_card_action(&explicit_event).await.is_none());
    let batch = take_batch(&bridge);
    assert_eq!(batch.len(), 1);
    assert_eq!(batch[0].text, r#"[card-click] {"choice":"a"}"#);
}

#[tokio::test]
async fn used_callback_nonce_survives_a_bridge_restart() {
    // TS persists accepted nonces in `callback-nonces.json`, so a restart
    // cannot replay a token. The bridge must load that file on
    // construction and reject the same token from the second instance.
    let root = tempfile::tempdir().unwrap();
    let token = sign_callback("s3cret", "nonce_restart");
    let event = || {
        card_action_event(json!({
            "__bridge_cb": true,
            "bridge_token": token,
            "choice": "a"
        }))
    };
    {
        let bridge = test_bridge(root.path(), callback_profile("s3cret"));
        assert!(bridge.handle_card_action(&event()).await.is_none());
        assert_eq!(take_batch(&bridge).len(), 1, "first click must forward");
        // Write-through: the nonce file exists before the bridge drops.
        let path = root
            .path()
            .join("profiles")
            .join("test")
            .join("callback-nonces.json");
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("nonce_restart"), "{raw}");
        assert!(raw.contains("\"used\""), "{raw}");
    }

    let bridge = test_bridge(root.path(), callback_profile("s3cret"));
    assert!(bridge.handle_card_action(&event()).await.is_none());
    assert!(
        take_batch(&bridge).is_empty(),
        "a nonce accepted before the restart must not replay afterwards"
    );
}

#[tokio::test]
async fn expired_callback_nonces_are_pruned_when_the_bridge_starts() {
    let root = tempfile::tempdir().unwrap();
    let path = root
        .path()
        .join("profiles")
        .join("test")
        .join("callback-nonces.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    std::fs::write(
            &path,
            format!(
                r#"{{"n_expired":"used","n_live":"used","__larkline_nonce_expiry":{{"n_expired":1,"n_live":{}}} }}"#,
                now + 60_000
            ),
        )
        .unwrap();

    let _bridge = test_bridge(root.path(), callback_profile("s3cret"));
    let raw = std::fs::read_to_string(&path).unwrap();
    assert!(!raw.contains("n_expired"), "{raw}");
    assert!(raw.contains("n_live"), "{raw}");
}

#[tokio::test]
async fn corrupt_callback_nonce_file_does_not_disable_callbacks() {
    let root = tempfile::tempdir().unwrap();
    let path = root
        .path()
        .join("profiles")
        .join("test")
        .join("callback-nonces.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, b"this is not json").unwrap();

    let bridge = test_bridge(root.path(), callback_profile("s3cret"));
    let event = card_action_event(json!({
        "__bridge_cb": true,
        "bridge_token": sign_callback("s3cret", "nonce_after_corrupt"),
        "choice": "a"
    }));
    assert!(bridge.handle_card_action(&event).await.is_none());
    assert_eq!(
        take_batch(&bridge).len(),
        1,
        "a corrupt nonce store must not disable callbacks"
    );
    // The accepted nonce rewrote the file in the valid format.
    let raw = std::fs::read_to_string(&path).unwrap();
    assert!(raw.contains("nonce_after_corrupt"), "{raw}");
}

#[tokio::test]
async fn agent_callback_without_a_configured_key_is_dropped() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), profile());
    let token = sign_callback("s3cret", "nonce_disabled");
    let event = card_action_event(json!({
        "__bridge_cb": true,
        "bridge_token": token
    }));

    assert!(bridge.handle_card_action(&event).await.is_none());
    assert!(take_batch(&bridge).is_empty());
}

#[tokio::test]
async fn bridge_rendered_stop_button_still_works() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), profile());
    let token = bridge.tokens.sign("oc_1", "stop");
    let event = card_action_event(json!({
        "__bridge_cb": true,
        "action": "stop",
        "scope": "oc_1",
        "token": token
    }));
    assert_eq!(
        bridge.handle_card_action(&event).await.as_deref(),
        Some("当前没有正在运行的任务。")
    );

    let forged = card_action_event(json!({
        "__bridge_cb": true,
        "action": "stop",
        "scope": "oc_1",
        "token": "0".repeat(64)
    }));
    assert_eq!(
        bridge.handle_card_action(&forged).await.as_deref(),
        Some("操作已失效，请重新发起。")
    );
}

#[tokio::test]
async fn bridge_stop_button_from_another_chat_is_rejected() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), profile());
    let token = bridge.tokens.sign("oc_1", "stop");
    // Legitimate token for chat oc_1, but the card now lives in oc_2.
    let event = card_action_event_in(
        json!({
            "__bridge_cb": true,
            "action": "stop",
            "scope": "oc_1",
            "token": token
        }),
        "oc_2",
    );
    assert_eq!(
        bridge.handle_card_action(&event).await.as_deref(),
        Some("操作已失效，请重新发起。")
    );
}

// ---- topic-scoped sessions, queues and runs -------------------------

#[test]
fn scope_key_is_chat_for_direct_and_group_messages_and_chat_thread_for_topics() {
    let mut direct = message("om_1", "ou_1", "user", "hi");
    direct.chat_type = MessageChatType::P2p;
    assert_eq!(scope_key(&direct), "oc_1");

    let group = message("om_1", "ou_1", "user", "hi");
    assert_eq!(scope_key(&group), "oc_1");

    let topic = topic_message("oc_1", "omt_1", "om_1", "ou_1", "hi");
    assert_eq!(scope_key(&topic), "oc_1:omt_1");

    // An empty thread id is the same as an absent one: the key must stay
    // exactly the chat id so pre-topic sessions.json entries keep working.
    let mut empty_thread = group.clone();
    empty_thread.thread_id = Some(String::new());
    assert_eq!(scope_key(&empty_thread), "oc_1");
}

#[tokio::test]
async fn topic_messages_queue_per_thread_while_plain_messages_stay_on_the_chat() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), profile());

    bridge.enqueue(topic_message("oc_1", "omt_a", "om_a", "ou_1", "a"));
    bridge.enqueue(topic_message("oc_1", "omt_b", "om_b", "ou_1", "b"));
    bridge.enqueue(message_in("oc_1", "om_group", "ou_1", "user", "group"));

    {
        let pending = lock(&bridge.pending);
        assert_eq!(pending.queued("oc_1:omt_a"), 1);
        assert_eq!(pending.queued("oc_1:omt_b"), 1);
        assert_eq!(pending.queued("oc_1"), 1);
    }

    bridge.discard_pending("oc_1:omt_a");
    {
        let pending = lock(&bridge.pending);
        assert_eq!(pending.queued("oc_1:omt_a"), 0);
        assert_eq!(pending.queued("oc_1:omt_b"), 1);
        assert_eq!(pending.queued("oc_1"), 1);
    }
}

#[tokio::test]
async fn topic_sessions_are_isolated_from_each_other_and_from_the_chat() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), profile());
    let scope_a = scope_key(&topic_message("oc_1", "omt_a", "om_a", "ou_1", "a"));
    let scope_b = scope_key(&topic_message("oc_1", "omt_b", "om_b", "ou_1", "b"));

    bridge
        .save_scope_session(&scope_a, AgentKind::Claude, "sess-a", "/work/topic-a")
        .await;
    bridge
        .save_scope_session(&scope_b, AgentKind::Claude, "sess-b", "/work/topic-b")
        .await;
    bridge
        .save_scope_session("oc_1", AgentKind::Claude, "sess-chat", "/work/chat")
        .await;

    assert_eq!(
        bridge
            .resume_scope_session(&scope_a, AgentKind::Claude, "/work/topic-a")
            .await
            .as_deref(),
        Some("sess-a")
    );
    assert_eq!(
        bridge
            .resume_scope_session(&scope_b, AgentKind::Claude, "/work/topic-b")
            .await
            .as_deref(),
        Some("sess-b")
    );
    assert_eq!(
        bridge
            .resume_scope_session("oc_1", AgentKind::Claude, "/work/chat")
            .await
            .as_deref(),
        Some("sess-chat")
    );
    // A topic never resumes a sibling's session (or the chat-level one),
    // and a stale cwd still invalidates the entry.
    assert_eq!(
        bridge
            .resume_scope_session(&scope_a, AgentKind::Claude, "/work/topic-b")
            .await,
        None
    );
    assert_eq!(
        bridge
            .resume_scope_session(&scope_b, AgentKind::Claude, "/work/chat")
            .await,
        None
    );
    assert_eq!(
        bridge
            .resume_scope_session("oc_1", AgentKind::Claude, "/work/topic-a")
            .await,
        None
    );
}

#[tokio::test]
async fn clear_command_clears_only_the_topic_session() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), profile());
    let scope_a = scope_key(&topic_message("oc_1", "omt_a", "om_a", "ou_1", "a"));
    let scope_b = scope_key(&topic_message("oc_1", "omt_b", "om_b", "ou_1", "b"));
    bridge
        .save_scope_session(&scope_a, AgentKind::Claude, "sess-a", "/work")
        .await;
    bridge
        .save_scope_session(&scope_b, AgentKind::Claude, "sess-b", "/work")
        .await;

    let reply = bridge
        .handle_command(
            &topic_message("oc_1", "omt_a", "om_new", "ou_1", "/clear"),
            "/clear",
        )
        .await
        .expect("handled");
    assert!(reply.contains("清空上下文"), "{reply}");
    assert!(reply.contains("保留"), "{reply}");

    assert_eq!(
        bridge
            .resume_scope_session(&scope_a, AgentKind::Claude, "/work")
            .await,
        None
    );
    assert_eq!(
        bridge
            .resume_scope_session(&scope_b, AgentKind::Claude, "/work")
            .await
            .as_deref(),
        Some("sess-b")
    );
}

#[tokio::test]
async fn stop_command_aborts_only_the_topic_that_sent_it() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), profile());
    let scope_a = "oc_1:omt_a";
    let scope_b = "oc_1:omt_b";
    let handle_a = tokio::spawn(std::future::pending::<()>());
    let handle_b = tokio::spawn(std::future::pending::<()>());
    {
        let mut active = lock(&bridge.active);
        active.insert(
            scope_a.to_string(),
            ActiveRun {
                id: 1,
                abort: handle_a.abort_handle(),

                interrupt: None,
                interactions: None,
            },
        );
        active.insert(
            scope_b.to_string(),
            ActiveRun {
                id: 2,
                abort: handle_b.abort_handle(),

                interrupt: None,
                interactions: None,
            },
        );
    }
    {
        let mut pending = lock(&bridge.pending);
        let now = Instant::now();
        pending.block(scope_a);
        pending.push(
            scope_a,
            topic_message("oc_1", "omt_a", "om_queued_a", "ou_1", "queued a"),
            now,
        );
        pending.block(scope_b);
        pending.push(
            scope_b,
            topic_message("oc_1", "omt_b", "om_queued_b", "ou_1", "queued b"),
            now,
        );
    }

    let reply = bridge
        .handle_command(
            &topic_message("oc_1", "omt_a", "om_stop", "ou_1", "/stop"),
            "/stop",
        )
        .await
        .expect("handled");
    assert_eq!(reply, "已停止当前任务。");

    {
        let active = lock(&bridge.active);
        assert!(!active.contains_key(scope_a), "topic A must be aborted");
        assert!(active.contains_key(scope_b), "topic B must keep running");
    }
    {
        let pending = lock(&bridge.pending);
        assert_eq!(pending.queued(scope_a), 0);
        assert!(!pending.is_blocked(scope_a));
        assert_eq!(pending.queued(scope_b), 1);
        assert!(pending.is_blocked(scope_b));
    }

    // Cleanup: abort the sibling topic's fake run.
    assert!(bridge.stop_scope(scope_b).0);
}

#[tokio::test]
async fn topic_stop_button_is_bound_to_its_own_scope() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), profile());
    let scope_a = "oc_1:omt_a";
    let scope_b = "oc_1:omt_b";
    let handle_b = tokio::spawn(std::future::pending::<()>());
    {
        let mut active = lock(&bridge.active);
        active.insert(
            scope_a.to_string(),
            ActiveRun {
                id: 1,
                abort: tokio::spawn(std::future::pending::<()>()).abort_handle(),

                interrupt: None,
                interactions: None,
            },
        );
        active.insert(
            scope_b.to_string(),
            ActiveRun {
                id: 2,
                abort: handle_b.abort_handle(),

                interrupt: None,
                interactions: None,
            },
        );
    }

    let event = card_action_event(json!({
        "__bridge_cb": true,
        "action": "stop",
        "scope": scope_a,
        "token": bridge.tokens.sign(scope_a, "stop"),
    }));
    assert_eq!(
        bridge.handle_card_action(&event).await.as_deref(),
        Some("已停止当前任务。")
    );
    {
        let active = lock(&bridge.active);
        assert!(!active.contains_key(scope_a));
        assert!(active.contains_key(scope_b));
    }
    assert!(bridge.stop_scope(scope_b).0);
}

#[tokio::test]
async fn explicit_stop_aborts_comment_and_meeting_scopes_by_id() {
    let root = tempfile::tempdir().unwrap();
    let mut profile = profile();
    profile.access = Some(Access {
        admins: vec!["ou_admin".into()],
        ..Access::default()
    });
    let bridge = test_bridge(root.path(), profile);
    let comment_scope = "comment:0123456789abcdef";
    let meeting_scope = "meeting:70001";
    let other_scope = "oc_2";

    let comment_run = bridge.spawn_tracked(comment_scope, std::future::pending::<()>());
    let meeting_run = bridge.spawn_tracked(meeting_scope, std::future::pending::<()>());
    let other_run = bridge.spawn_tracked(other_scope, std::future::pending::<()>());
    assert!(bridge.is_scope_active(comment_scope));
    assert!(bridge.is_scope_active(meeting_scope));

    // A non-admin cannot target an arbitrary scope.
    let denied = bridge
        .handle_command(
            &message(
                "om_stop",
                "ou_user",
                "user",
                "/stop comment:0123456789abcdef",
            ),
            "/stop comment:0123456789abcdef",
        )
        .await
        .expect("handled");
    assert_eq!(denied, STOP_SCOPE_DENIED_REPLY);
    assert!(bridge.is_scope_active(comment_scope));

    let stopped = bridge
        .handle_command(
            &message(
                "om_stop",
                "ou_admin",
                "user",
                "/stop comment:0123456789abcdef",
            ),
            "/stop comment:0123456789abcdef",
        )
        .await
        .expect("handled");
    assert_eq!(stopped, "已请求停止 `comment:0123456789abcdef`。");
    assert!(!bridge.is_scope_active(comment_scope));
    assert!(
        bridge.is_scope_active(meeting_scope),
        "stopping a comment scope must not abort a meeting run"
    );
    assert!(bridge.is_scope_active(other_scope));

    let stopped = bridge
        .handle_command(
            &message("om_stop", "ou_admin", "user", "/stop meeting:70001"),
            "/stop meeting:70001",
        )
        .await
        .expect("handled");
    assert_eq!(stopped, "已请求停止 `meeting:70001`。");
    assert!(!bridge.is_scope_active(meeting_scope));
    assert!(
        bridge.is_scope_active(other_scope),
        "stopping a meeting scope must not abort an IM run"
    );

    let missing = bridge
        .handle_command(
            &message("om_stop", "ou_admin", "user", "/stop comment:missing"),
            "/stop comment:missing",
        )
        .await
        .expect("handled");
    assert_eq!(missing, "未找到正在运行的任务：`comment:missing`。");

    // Aborted tasks are cancelled, not left running.
    for handle in [comment_run, meeting_run] {
        let error = tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("aborted task finishes")
            .expect_err("abort yields JoinError");
        assert!(error.is_cancelled());
    }
    assert!(bridge.stop_scope(other_scope).0);
    assert!(!bridge.is_scope_active(other_scope));
    let _ = other_run.await;
}

#[tokio::test]
async fn plain_stop_does_not_abort_other_run_kinds() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), profile());
    let comment_scope = "comment:fedcba9876543210";
    let meeting_scope = "meeting:70002";
    let chat_scope = "oc_1";

    let comment_run = bridge.spawn_tracked(comment_scope, std::future::pending::<()>());
    let meeting_run = bridge.spawn_tracked(meeting_scope, std::future::pending::<()>());
    let chat_run = bridge.spawn_tracked(chat_scope, std::future::pending::<()>());

    let reply = bridge
        .handle_command(&message("om_stop", "ou_1", "user", "/stop"), "/stop")
        .await
        .expect("handled");
    assert_eq!(reply, "已停止当前任务。");
    assert!(!bridge.is_scope_active(chat_scope));
    assert!(bridge.is_scope_active(comment_scope));
    assert!(bridge.is_scope_active(meeting_scope));

    assert!(bridge.stop_scope(comment_scope).0);
    assert!(bridge.stop_scope(meeting_scope).0);
    for handle in [comment_run, meeting_run, chat_run] {
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    }
}

#[tokio::test]
async fn config_shows_and_persists_the_writable_preferences() {
    let root = tempfile::tempdir().unwrap();
    let mut profile = profile();
    profile.access = Some(Access {
        admins: vec!["ou_admin".into()],
        ..Access::default()
    });
    let paths = AppPaths::resolve(root.path(), "test").unwrap();
    let mut root_config = RootConfig {
        active_profile: "test".into(),
        ..RootConfig::default()
    };
    root_config.profiles.insert("test".into(), profile.clone());
    larkline_core::store::save_root(&paths.config_file, &root_config).unwrap();
    let bridge = test_bridge(root.path(), profile);
    let admin = message("om_1", "ou_admin", "user", "");

    let shown = bridge.handle_config(&admin, "").await;
    assert!(shown.contains("messageReply: markdown"), "{shown}");
    assert!(shown.contains("showToolCalls: true"), "{shown}");
    assert!(shown.contains("maxConcurrentRuns: 10"), "{shown}");

    let saved = bridge.handle_config(&admin, "set messageReply card").await;
    assert!(saved.starts_with('✓'), "{saved}");
    assert_eq!(
        bridge.live_profile().message_reply(),
        MessageReplyMode::Card
    );

    let saved = bridge
        .handle_config(&admin, "set showToolCalls false")
        .await;
    assert!(saved.starts_with('✓'), "{saved}");
    assert!(!bridge.live_profile().show_tool_calls());

    let saved = bridge
        .handle_config(&admin, "set maxConcurrentRuns 3")
        .await;
    assert!(saved.starts_with('✓'), "{saved}");
    assert_eq!(bridge.live_profile().max_concurrent_runs(), 3);
    assert_eq!(bridge.run_limit.cap(), 3);

    let persisted = larkline_core::store::load_root(&paths.config_file)
        .unwrap()
        .expect("root config");
    let prefs = persisted
        .profile("test")
        .expect("profile")
        .preferences
        .clone()
        .expect("preferences");
    assert_eq!(prefs.message_reply, Some(MessageReplyMode::Card));
    assert_eq!(prefs.message_reply_migrated, Some(true));
    assert_eq!(prefs.show_tool_calls, Some(false));
    assert_eq!(prefs.max_concurrent_runs, Some(3));
}

#[tokio::test]
async fn config_set_requires_an_admin_while_show_is_open() {
    let root = tempfile::tempdir().unwrap();
    let mut profile = profile();
    profile.access = Some(Access {
        admins: vec!["ou_admin".into()],
        allowed_users: vec!["ou_user".into()],
        ..Access::default()
    });
    let paths = AppPaths::resolve(root.path(), "test").unwrap();
    let mut root_config = RootConfig {
        active_profile: "test".into(),
        ..RootConfig::default()
    };
    root_config.profiles.insert("test".into(), profile.clone());
    larkline_core::store::save_root(&paths.config_file, &root_config).unwrap();
    let bridge = test_bridge(root.path(), profile);
    let user = message("om_1", "ou_user", "user", "");
    let admin = message("om_1", "ou_admin", "user", "");

    // Reads stay open to admitted users.
    let shown = bridge.handle_config(&user, "").await;
    assert!(shown.contains("messageReply"), "{shown}");

    let denied = bridge.handle_config(&user, "set messageReply card").await;
    assert!(denied.contains("管理员"), "{denied}");
    assert_eq!(
        bridge.live_profile().message_reply(),
        MessageReplyMode::Markdown
    );

    let unknown = bridge.handle_config(&admin, "set nope 1").await;
    assert!(unknown.contains("用法"), "{unknown}");

    // maxConcurrentRuns is writable now; the cap change is live.
    let saved = bridge
        .handle_config(&admin, "set maxConcurrentRuns 5")
        .await;
    assert!(saved.starts_with('✓'), "{saved}");
    assert_eq!(bridge.run_limit.cap(), 5);
}

#[tokio::test]
async fn config_change_resizes_the_live_run_cap() {
    let root = tempfile::tempdir().unwrap();
    let mut profile = profile();
    profile.access = Some(Access {
        admins: vec!["ou_admin".into()],
        ..Access::default()
    });
    let paths = AppPaths::resolve(root.path(), "test").unwrap();
    let mut root_config = RootConfig {
        active_profile: "test".into(),
        ..RootConfig::default()
    };
    root_config.profiles.insert("test".into(), profile.clone());
    larkline_core::store::save_root(&paths.config_file, &root_config).unwrap();
    let bridge = test_bridge(root.path(), profile);
    let admin = message("om_1", "ou_admin", "user", "");

    // One run holds a slot at the old cap (10).
    let held = bridge.run_limit.try_acquire().expect("initial slot");
    let saved = bridge
        .handle_config(&admin, "set maxConcurrentRuns 1")
        .await;
    assert!(saved.starts_with('✓'), "{saved}");
    assert_eq!(bridge.run_limit.cap(), 1);
    // Lowering below the number of live runs throttles new starts instead
    // of killing the live run, exactly like ProcessPool.release().
    assert!(bridge.run_limit.try_acquire().is_none());

    drop(held);
    let replacement = bridge.run_limit.try_acquire().expect("slot after run");
    assert!(bridge.run_limit.try_acquire().is_none());
    drop(replacement);
}

// ---- global run limiter / queue interaction -------------------------

fn seed_due(bridge: &Bridge, chat_id: &str, message_id: &str, text: &str, age: Duration) {
    let message = message_in(chat_id, message_id, "ou_1", "user", text);
    let mut pending = lock(&bridge.pending);
    pending.push(chat_id, message, Instant::now() - age);
}

fn claim_due(bridge: &Bridge) -> BatchClaim {
    let mut pending = lock(&bridge.pending);
    bridge.claim_due_batch_locked(&mut pending, Instant::now())
}

#[tokio::test]
async fn global_cap_leaves_due_batches_queued_until_a_slot_is_released() {
    let root = tempfile::tempdir().unwrap();
    let mut profile = profile();
    profile
        .preferences
        .get_or_insert_with(Preferences::default)
        .max_concurrent_runs = Some(1);
    let bridge = test_bridge(root.path(), profile);

    // Both quiet windows elapsed; `oc_a` is due first.
    seed_due(&bridge, "oc_a", "om_a", "first", Duration::from_secs(2));
    seed_due(&bridge, "oc_b", "om_b", "second", Duration::from_secs(1));

    let first = match claim_due(&bridge) {
        BatchClaim::Claimed(claimed) => claimed,
        _ => panic!("first batch should be startable"),
    };
    assert_eq!(first.scope, "oc_a");
    assert_eq!(first.batch.len(), 1);
    assert_eq!(bridge.run_limit.active(), 1);

    // The second batch is due but there is no slot: it must stay queued
    // and unblocked rather than be dropped or started.
    assert!(matches!(claim_due(&bridge), BatchClaim::AtCapacity));
    {
        let pending = lock(&bridge.pending);
        assert_eq!(pending.queued("oc_b"), 1);
        assert!(!pending.is_blocked("oc_b"));
        assert_eq!(pending.queued("oc_a"), 0);
        assert!(pending.is_blocked("oc_a"));
    }

    // Simulate the run ending: RunGuard drops the permit then unblocks the
    // scope (no task is spawned by this test, so unblock explicitly).
    drop(first);
    assert_eq!(bridge.run_limit.active(), 0);
    lock(&bridge.pending).unblock("oc_a", Instant::now());

    let second = match claim_due(&bridge) {
        BatchClaim::Claimed(claimed) => claimed,
        _ => panic!("queued batch should start after the slot is released"),
    };
    assert_eq!(second.scope, "oc_b");
    assert_eq!(second.batch[0].text, "second");
    drop(second);
}

/// Test-only wrapper that releases the global slot before signalling, so
/// the test never observes the notification before the semaphore count.
struct PermitSignal {
    permit: Option<RunPermit>,
    signal: Arc<Notify>,
}

impl Drop for PermitSignal {
    fn drop(&mut self) {
        drop(self.permit.take());
        self.signal.notify_one();
    }
}

#[tokio::test]
async fn aborting_a_run_releases_its_global_slot() {
    let root = tempfile::tempdir().unwrap();
    let mut profile = profile();
    profile
        .preferences
        .get_or_insert_with(Preferences::default)
        .max_concurrent_runs = Some(1);
    let bridge = test_bridge(root.path(), profile);

    let permit = bridge.run_limit.try_acquire().expect("only slot");
    let signal = Arc::new(Notify::new());
    let guard = PermitSignal {
        permit: Some(permit),
        signal: Arc::clone(&signal),
    };
    let handle = tokio::spawn(async move {
        let _guard = guard;
        std::future::pending::<()>().await;
    });
    let scope = "oc_1";
    lock(&bridge.pending).block(scope);
    lock(&bridge.active).insert(
        scope.to_string(),
        ActiveRun {
            id: 7,
            abort: handle.abort_handle(),

            interrupt: None,
            interactions: None,
        },
    );

    let (stopped, dropped) = bridge.stop_scope(scope);
    assert!(stopped);
    assert_eq!(dropped, 0);
    tokio::time::timeout(Duration::from_secs(2), signal.notified())
        .await
        .expect("aborted run dropped its future");
    assert_eq!(bridge.run_limit.active(), 0);
    assert!(bridge.run_limit.try_acquire().is_some());
}

// ---- runtime owner gating -------------------------------------------

fn owner_bridge(root: &Path, profile: ProfileConfig, source: Arc<FakeOwnerSource>) -> Arc<Bridge> {
    let paths = AppPaths::resolve(root, "test").unwrap();
    let mut root_config = RootConfig {
        active_profile: "test".into(),
        ..RootConfig::default()
    };
    root_config.profiles.insert("test".into(), profile.clone());
    larkline_core::store::save_root(&paths.config_file, &root_config).unwrap();
    test_bridge_with_owner(root, profile, source)
}

#[tokio::test]
async fn runtime_owner_can_write_config_without_being_in_the_allowlists() {
    let root = tempfile::tempdir().unwrap();
    let profile = profile_with_app();
    let source = FakeOwnerSource::owner("ou_owner");
    let bridge = owner_bridge(root.path(), profile, Arc::clone(&source));
    let owner = message("om_1", "ou_owner", "user", "");
    let stranger = message("om_2", "ou_stranger", "user", "");

    let saved = bridge.handle_config(&owner, "set messageReply card").await;
    assert!(saved.starts_with('✓'), "{saved}");
    assert_eq!(
        bridge.live_profile().message_reply(),
        MessageReplyMode::Card
    );
    assert_eq!(source.calls(), 1);

    let denied = bridge
        .handle_config(&stranger, "set messageReply markdown")
        .await;
    assert!(denied.contains("管理员"), "{denied}");
    // The owner lookup is cached: a denial does not re-hit the API.
    assert_eq!(source.calls(), 1);
}

#[tokio::test]
async fn owner_lookup_failure_fails_closed_for_non_admins() {
    let root = tempfile::tempdir().unwrap();
    let mut profile = profile_with_app();
    profile.access = Some(Access {
        admins: vec!["ou_admin".into()],
        ..Access::default()
    });
    let source = FakeOwnerSource::failure("permission denied");
    let bridge = owner_bridge(root.path(), profile, Arc::clone(&source));

    // Admins never trigger the owner lookup.
    assert!(bridge.can_run_admin_command("ou_admin").await);
    assert_eq!(source.calls(), 0);

    // A non-admin is denied, and the failed lookup is cached (no retry
    // storm). This is the fail-closed path for missing API scopes.
    assert!(!bridge.can_run_admin_command("ou_user").await);
    assert!(!bridge.can_run_admin_command("ou_other").await);
    assert_eq!(source.calls(), 1);

    let denied = bridge
        .handle_config(
            &message("om_1", "ou_user", "user", ""),
            "set messageReply card",
        )
        .await;
    assert!(denied.contains("管理员"), "{denied}");
    assert_eq!(source.calls(), 1);
}

#[tokio::test]
async fn no_app_id_keeps_admin_gating_fail_closed_without_an_api_call() {
    let root = tempfile::tempdir().unwrap();
    let mut profile = profile();
    profile.access = Some(Access {
        admins: vec!["ou_admin".into()],
        ..Access::default()
    });
    let source = FakeOwnerSource::owner("ou_owner");
    let bridge = owner_bridge(root.path(), profile, Arc::clone(&source));

    assert!(bridge.can_run_admin_command("ou_admin").await);
    assert!(!bridge.can_run_admin_command("ou_owner").await);
    assert_eq!(source.calls(), 0);
}

#[tokio::test]
async fn legacy_allowed_users_gate_still_works_without_an_owner_lookup() {
    let root = tempfile::tempdir().unwrap();
    let mut profile = profile_with_app();
    profile.access = Some(Access {
        allowed_users: vec!["ou_user".into()],
        ..Access::default()
    });
    let source = FakeOwnerSource::owner("ou_owner");
    let bridge = owner_bridge(root.path(), profile, Arc::clone(&source));

    assert!(bridge.can_run_admin_command("ou_user").await);
    assert_eq!(source.calls(), 0);
}

// ---- additional card contracts --------------------------------------

#[test]
fn card_payload_masks_raw_emails_end_to_end() {
    // Port of the TS "renderCard emits no raw email anywhere in the
    // payload" regression: Feishu's tenant audit rejects a card with an
    // unmasked address, so the card boundary must deep-mask like
    // `renderCard` does.
    let mut view = RunView::default();
    view.apply(&AgentEvent::Text {
        delta: "mail team@example.org and noreply@example.com".into(),
    });
    view.apply(&AgentEvent::ToolUse {
        id: "t1".into(),
        name: "Bash".into(),
        input: json!({ "command": "git log --author=a@example.net" }),
    });
    view.apply(&AgentEvent::Done {
        session_id: None,
        thread_id: None,
        termination_reason: TerminationReason::Normal,
    });

    let card = build_card(&profile(), &view, "完成", Instant::now(), None);
    let payload = serde_json::to_string(card.as_value()).unwrap();

    assert!(!payload.contains('@'), "{payload}");
    assert!(payload.contains("team[at]example.org"), "{payload}");
    assert!(payload.contains("noreply[at]example.com"), "{payload}");
    assert!(payload.contains("a[at]example.net"), "{payload}");
    for email in ["team@example.org", "noreply@example.com", "a@example.net"] {
        assert!(!payload.contains(email), "{email} leaked: {payload}");
    }
}

#[test]
fn card_status_distinguishes_running_done_and_failed() {
    assert_eq!(card_status(&RunView::default()), "运行中");

    let mut done = RunView::default();
    done.apply(&AgentEvent::Done {
        session_id: None,
        thread_id: None,
        termination_reason: TerminationReason::Normal,
    });
    assert_eq!(card_status(&done), "已完成");
    let text = serde_json::to_string(
        build_card(&profile(), &done, card_status(&done), Instant::now(), None).as_value(),
    )
    .unwrap();
    assert!(text.contains("已完成"), "{text}");
    assert!(text.contains("_（未返回内容）_"), "{text}");

    let mut failed = RunView::default();
    failed.apply(&AgentEvent::Error {
        message: "boom".into(),
        termination_reason: TerminationReason::Failed,
    });
    assert_eq!(card_status(&failed), "出错");
    let text = serde_json::to_string(
        build_card(
            &profile(),
            &failed,
            card_status(&failed),
            Instant::now(),
            None,
        )
        .as_value(),
    )
    .unwrap();
    assert!(text.contains("出错"), "{text}");
    assert!(text.contains("⚠️ agent 失败：boom"), "{text}");
}

#[test]
fn card_tool_groups_follow_the_ts_collapse_rule() {
    // Fewer than three calls: one panel each, no summary.
    let mut two = RunView::default();
    for (index, name, input) in [
        ("t1", "Bash", json!({ "command": "pwd" })),
        ("t2", "Read", json!({ "file_path": "/a.ts" })),
    ] {
        two.apply(&AgentEvent::ToolUse {
            id: index.into(),
            name: name.into(),
            input,
        });
        two.apply(&AgentEvent::ToolResult {
            id: index.into(),
            output: "ok".into(),
            is_error: false,
        });
    }
    let payload = serde_json::to_string(
        build_card(&profile(), &two, "运行中", Instant::now(), None).as_value(),
    )
    .unwrap();
    assert!(!payload.contains("个工具调用"), "{payload}");
    assert!(payload.contains("✅ **Bash** — pwd"), "{payload}");
    assert!(payload.contains("✅ **Read** — /a.ts"), "{payload}");
    assert_eq!(
        payload.matches("\"tag\":\"collapsible_panel\"").count(),
        2,
        "{payload}"
    );

    // Three or more while running: prior calls collapse into the summary,
    // the latest stays expanded with its body.
    let mut four = RunView::default();
    for index in 1..=4 {
        four.apply(&AgentEvent::ToolUse {
            id: format!("t{index}"),
            name: "Bash".into(),
            input: json!({ "command": format!("step-{index}") }),
        });
    }
    let payload = serde_json::to_string(
        build_card(&profile(), &four, "运行中", Instant::now(), None).as_value(),
    )
    .unwrap();
    assert!(payload.contains("☕ **3 个工具调用**"), "{payload}");
    assert!(payload.contains("⏳ **Bash** — step-4"), "{payload}");
    assert_eq!(
        payload.matches("\"tag\":\"collapsible_panel\"").count(),
        2,
        "{payload}"
    );
    // Only the latest panel keeps a body.
    assert_eq!(payload.matches("**Command**").count(), 1, "{payload}");
    assert!(
        payload.contains("step-1"),
        "summary keeps headers: {payload}"
    );

    // A finished run collapses every call into one summary.
    four.apply(&AgentEvent::Done {
        session_id: None,
        thread_id: None,
        termination_reason: TerminationReason::Normal,
    });
    let payload = serde_json::to_string(
        build_card(&profile(), &four, card_status(&four), Instant::now(), None).as_value(),
    )
    .unwrap();
    assert!(
        payload.contains("☕ **4 个工具调用（已结束）**"),
        "{payload}"
    );
    assert_eq!(
        payload.matches("\"tag\":\"collapsible_panel\"").count(),
        1,
        "{payload}"
    );
    assert!(!payload.contains("\"expanded\":true"), "{payload}");
}

#[test]
fn rich_card_reasoning_panel_follows_the_profile() {
    let mut view = RunView::default();
    view.apply(&AgentEvent::Thinking {
        delta: "checking options".into(),
    });

    for display in [
        None,
        Some(ReasoningDisplay::Auto),
        Some(ReasoningDisplay::Inline),
    ] {
        let mut configured = profile();
        configured
            .preferences
            .get_or_insert_with(Preferences::default)
            .reasoning_display = display;
        let payload = serde_json::to_string(
            build_card(&configured, &view, "运行中", Instant::now(), None).as_value(),
        )
        .unwrap();
        assert!(payload.contains("🧠 **思考中**"), "{display:?}: {payload}");
        assert!(
            payload.contains("checking options"),
            "{display:?}: {payload}"
        );
    }

    for display in [ReasoningDisplay::Off, ReasoningDisplay::Bubble] {
        let mut configured = profile();
        configured
            .preferences
            .get_or_insert_with(Preferences::default)
            .reasoning_display = Some(display);
        let payload = serde_json::to_string(
            build_card(&configured, &view, "运行中", Instant::now(), None).as_value(),
        )
        .unwrap();
        assert!(
            !payload.contains("🧠 **"),
            "{display:?} rendered the panel: {payload}"
        );
        assert!(
            !payload.contains("checking options"),
            "{display:?}: {payload}"
        );
    }
}

#[test]
fn rich_card_timeout_notice_reports_minutes_and_has_no_stop_button() {
    let mut view = RunView::default();
    view.apply(&AgentEvent::Text {
        delta: "partial".into(),
    });
    view.mark_idle_timeout(15);
    let card = build_card(
        &profile(),
        &view,
        card_status(&view),
        Instant::now(),
        Some(("oc_1", "deadbeef")),
    );
    let payload = serde_json::to_string(card.as_value()).unwrap();
    assert!(
        payload.contains("_⏱ 15 分钟无响应,已自动终止_"),
        "{payload}"
    );
    assert_eq!(card.as_value()["config"]["summary"]["content"], "已超时");
    assert!(!payload.contains("__bridge_cb"), "{payload}");
    assert!(!payload.contains("正在输出"), "{payload}");

    // The run loop's 30-minute deadline applies an Error event and pins
    // the minutes, so the card explains the wall-clock kill.
    let mut deadline = RunView::default();
    deadline.apply(&AgentEvent::Error {
        message: "运行超时（30 分钟），已终止。".into(),
        termination_reason: TerminationReason::Timeout,
    });
    deadline.idle_timeout_minutes = Some(RUN_TIMEOUT.as_secs() / 60);
    let payload = serde_json::to_string(
        build_card(
            &profile(),
            &deadline,
            card_status(&deadline),
            Instant::now(),
            None,
        )
        .as_value(),
    )
    .unwrap();
    assert!(
        payload.contains("_⏱ 30 分钟无响应,已自动终止_"),
        "{payload}"
    );
}

#[test]
fn empty_finished_card_uses_the_ts_no_content_note() {
    let mut view = RunView::default();
    view.apply(&AgentEvent::Done {
        session_id: None,
        thread_id: None,
        termination_reason: TerminationReason::Normal,
    });
    let card = build_card(&profile(), &view, card_status(&view), Instant::now(), None);

    // TS `renderCard` renders `_（未返回内容）_`, not the old bare "…".
    assert_eq!(
        card.as_value()["body"]["elements"][0]["content"],
        "_（未返回内容）_"
    );
    assert_ne!(card.as_value()["body"]["elements"][0]["content"], "…");
    assert_eq!(card.as_value()["config"]["summary"]["content"], "已完成");
    let payload = serde_json::to_string(card.as_value()).unwrap();
    assert!(payload.contains("完成"), "{payload}");
}

#[test]
fn card_keeps_local_paths_visible() {
    // Port of the TS "keeps local paths in user-visible cards and text
    // fallbacks" contract: cwd is not a redaction boundary.
    let path = "/Users/example/private/customer/repo/secret.txt";
    let mut view = RunView::default();
    view.apply(&AgentEvent::Text {
        delta: format!("I read {path}"),
    });
    view.apply(&AgentEvent::ToolUse {
        id: "t1".into(),
        name: "Read".into(),
        input: json!({ "file_path": path }),
    });
    view.apply(&AgentEvent::Done {
        session_id: None,
        thread_id: None,
        termination_reason: TerminationReason::Normal,
    });

    let payload = serde_json::to_string(
        build_card(&profile(), &view, "完成", Instant::now(), None).as_value(),
    )
    .unwrap();
    assert!(payload.contains(path), "{payload}");
}

// ---- additional command contracts -----------------------------------

#[tokio::test]
async fn workspace_cwd_creates_missing_directories_and_falls_back_on_failure() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), profile());
    let default = root.path().join("workspace");

    // A scope override that does not exist yet is created on demand.
    let nested = root.path().join("client/nested");
    bridge.workspaces.lock().await.set("oc_1", &nested).unwrap();
    assert_eq!(bridge.workspace_cwd("oc_1").await, nested);
    assert!(nested.is_dir());

    // A path replaced by a file cannot be created; the run still gets a
    // usable directory instead of failing or falling back to $HOME.
    let occupied = root.path().join("occupied");
    fs::write(&occupied, "not a directory").unwrap();
    bridge
        .workspaces
        .lock()
        .await
        .set("oc_2", &occupied)
        .unwrap();
    let cwd = bridge.workspace_cwd("oc_2").await;
    assert_eq!(cwd, default);
    assert!(cwd.is_dir());
}

#[tokio::test]
async fn cd_command_canonicalizes_and_persists_the_scope_directory() {
    let root = tempfile::tempdir().unwrap();
    // `/cd` is an admin command (same gate as `/config set`/`/ws`).
    let mut admin = profile();
    admin.access = Some(Access {
        admins: vec!["ou_1".into()],
        ..Access::default()
    });
    let bridge = test_bridge(root.path(), admin);
    // Spaces are legal in a path and must survive the whitespace-split
    // command parser.
    let target = root.path().join("client work");
    fs::create_dir_all(&target).unwrap();

    let text = format!("/cd {}", target.display());
    let reply = bridge
        .handle_command(&message("om_1", "ou_1", "user", &text), &text)
        .await
        .expect("handled");
    assert!(reply.contains("已切换 cwd"), "{reply}");

    let canonical = target.canonicalize().unwrap();
    assert_eq!(
        bridge
            .workspaces
            .lock()
            .await
            .cwd_for("oc_1")
            .map(str::to_string),
        Some(canonical.to_string_lossy().into_owned())
    );

    let relative = "/cd relative";
    let reply = bridge
        .handle_command(&message("om_2", "ou_1", "user", relative), relative)
        .await
        .expect("handled");
    assert!(reply.contains("绝对路径"), "{reply}");
}

#[tokio::test]
async fn pwd_command_reports_the_scope_override_then_the_profile_default() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), profile());
    let default = root.path().join("workspace");

    let reply = bridge
        .handle_command(&message("om_1", "ou_1", "user", "/pwd"), "/pwd")
        .await
        .expect("handled");
    assert_eq!(reply, format!("当前 cwd：{}", default.display()));

    let target = root.path().join("override");
    bridge.workspaces.lock().await.set("oc_1", &target).unwrap();
    let reply = bridge
        .handle_command(&message("om_2", "ou_1", "user", "/pwd"), "/pwd")
        .await
        .expect("handled");
    assert_eq!(reply, format!("当前 cwd：{}", target.display()));
}

#[tokio::test]
async fn status_command_reports_implemented_fields_and_active_scopes() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), profile());
    let cwd = root.path().join("workspace");
    bridge
        .sessions
        .lock()
        .await
        .set_agent(
            "oc_1",
            AgentKind::Claude,
            "sess-123456789",
            &cwd.to_string_lossy(),
        )
        .unwrap();

    let reply = bridge
        .handle_command(&message("om_1", "ou_1", "user", "/status"), "/status")
        .await
        .expect("handled");
    for expected in [
        "profile: test",
        "agent: Claude Code",
        "model: 跟随默认",
        "effort: 跟随默认",
        "project: (未设置)",
        "bot defaults: agent Claude Code",
        "available agents:",
        "app id: (未配置)",
        "tenant: (未配置)",
        "reply mode: markdown",
        "session: 可恢复（sess-123…）",
        "active run: no",
        "active scopes: (无)",
    ] {
        assert!(reply.contains(expected), "{expected} missing: {reply}");
    }
    assert!(
        reply.contains(&format!("cwd: {}", cwd.display())),
        "{reply}"
    );

    // Active scopes are sorted and include non-IM run kinds that
    // `/stop <scope>` can target.
    let chat_run = tokio::spawn(std::future::pending::<()>());
    let comment_run = tokio::spawn(std::future::pending::<()>());
    {
        let mut active = lock(&bridge.active);
        active.insert(
            "comment:abcdef".to_string(),
            ActiveRun {
                id: 1,
                abort: comment_run.abort_handle(),

                interrupt: None,
                interactions: None,
            },
        );
        active.insert(
            "oc_1".to_string(),
            ActiveRun {
                id: 2,
                abort: chat_run.abort_handle(),

                interrupt: None,
                interactions: None,
            },
        );
    }
    let reply = bridge
        .handle_command(&message("om_2", "ou_1", "user", "/status"), "/status")
        .await
        .expect("handled");
    assert!(reply.contains("active run: yes"), "{reply}");
    assert!(
        reply.contains("active scopes: comment:abcdef, oc_1"),
        "{reply}"
    );
    chat_run.abort();
    comment_run.abort();
}

#[tokio::test]
async fn status_and_help_expose_opencode_runtime_snapshot_and_limitations() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), profile());
    let cwd = root.path().join("workspace");
    fs::create_dir_all(&cwd).unwrap();
    let cwd_text = cwd.canonicalize().unwrap().to_string_lossy().to_string();
    bridge
        .scope_settings_store()
        .lock()
        .await
        .set(
            "oc_1",
            ScopeSettings {
                cwd: Some(cwd_text.clone()),
                agent_id: Some(AgentKind::Opencode),
                model: Some("p/m2".into()),
                effort: Some("high".into()),
                ..ScopeSettings::default()
            },
        )
        .unwrap();
    bridge
        .sessions
        .lock()
        .await
        .set_agent("oc_1", AgentKind::Opencode, "sess-abcdef123456", &cwd_text)
        .unwrap();
    bridge.agent_registry().register(Arc::new(SpyAdapter {
        kind: AgentKind::Opencode,
        requests: Arc::new(StdMutex::new(Vec::new())),
        closes: Arc::new(AtomicUsize::new(0)),
        snapshot: larkline_agent::agent_registry::AgentRuntimeSnapshot {
            runtime_started: Some(true),
            version: Some("opencode test 1.2.3".into()),
            current_model: Some("p/m2".into()),
            current_effort: Some("high".into()),
            config_options: vec![larkline_agent::agent_registry::AgentConfigOptionView {
                id: "model".into(),
                name: "Model".into(),
                current: Some("p/m2".into()),
            }],
        },
    }));

    let status = bridge
        .handle_command(&message("om_status", "ou_1", "user", "/status"), "/status")
        .await
        .expect("handled");
    for expected in [
        "agent: OpenCode",
        "model: p/m2",
        "effort: high",
        "agent version: opencode test 1.2.3",
        "runtime: running",
        "runtime config: model=p/m2, effort=high",
        "config options: model=p/m2",
        "session: 可恢复（sess-abc…）",
    ] {
        assert!(status.contains(expected), "{expected} missing: {status}");
    }

    let help = bridge
        .handle_command(&message("om_help", "ou_1", "user", "/help"), "/help")
        .await
        .expect("handled");
    for expected in [
        "OpenCode 说明",
        "opencode auth login",
        "同名斜杠命令",
        "/new chat",
        "/session",
        "/clear",
    ] {
        assert!(help.contains(expected), "{expected} missing: {help}");
    }
}

#[tokio::test]
async fn reset_command_clears_only_the_current_scope_session() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), profile());
    let cwd = root.path().join("workspace").to_string_lossy().into_owned();
    bridge
        .sessions
        .lock()
        .await
        .set_agent("oc_1", AgentKind::Claude, "sess-a", &cwd)
        .unwrap();
    bridge
        .sessions
        .lock()
        .await
        .set_agent("oc_2", AgentKind::Claude, "sess-b", &cwd)
        .unwrap();

    let reply = bridge
        .handle_command(&message("om_1", "ou_1", "user", "/clear"), "/clear")
        .await
        .expect("handled");
    assert!(reply.contains("清空上下文"), "{reply}");
    assert!(reply.contains("保留"), "{reply}");

    let reset = bridge
        .handle_command(&message("om_2", "ou_1", "user", "/reset"), "/reset")
        .await
        .expect("handled");
    assert!(reset.contains("清空上下文"), "{reset}");
    assert_eq!(
        bridge
            .resume_scope_session("oc_1", AgentKind::Claude, &cwd)
            .await,
        None
    );
    assert_eq!(
        bridge
            .resume_scope_session("oc_2", AgentKind::Claude, &cwd)
            .await
            .as_deref(),
        Some("sess-b")
    );
}

#[tokio::test]
async fn help_advertises_parity_commands_and_admin_notes() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), profile());
    let reply = bridge
        .handle_command(&message("om_1", "ou_1", "user", "/help"), "/help")
        .await
        .expect("handled");

    for command in [
        "/new",
        "/new chat",
        "/clear",
        "/reset",
        "/session",
        "/cd",
        "/pwd",
        "/ws",
        "/work",
        "/resume",
        "/timeout",
        "/status",
        "/config",
        "/doctor",
        "/account",
        "/ps",
        "/exit",
        "/reconnect",
        "/doc",
        "/invite",
        "/remove",
        "/stop",
        "/meeting",
        "/help",
    ] {
        assert!(reply.contains(command), "{command} missing: {reply}");
    }
    // The new semantics are visible in help too: `/clear` clears context
    // while keeping settings, `/new` creates a session (and is not the old
    // clear-context command), and `/session` exposes scope settings.
    assert!(reply.contains("/cd <绝对路径|~/子路径>"), "{reply}");
    assert!(reply.contains("会重置 session"), "{reply}");
    assert!(reply.contains("清空上下文"), "{reply}");
    assert!(reply.contains("保留会话设置"), "{reply}");
    assert!(reply.contains("/new chat"), "{reply}");
    assert!(reply.contains("/session ["), "{reply}");
    assert!(reply.contains("兼容别名"), "{reply}");
}

#[tokio::test]
async fn unknown_commands_are_left_for_the_agent() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), profile());

    for text in ["/nope", "/unknown-command", "hello"] {
        assert!(
            bridge
                .handle_command(&message("om_1", "ou_1", "user", text), text)
                .await
                .is_none(),
            "{text} should fall through to the agent"
        );
    }
}

#[tokio::test]
async fn config_usage_errors_do_not_write_and_show_excludes_access_lists() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), profile());
    let admin = message("om_1", "ou_admin", "user", "");

    for args in [
        "set messageReply",
        "set messageReply card extra",
        "nope",
        "set unknown x",
    ] {
        let reply = bridge.handle_config(&admin, args).await;
        assert!(
            reply.contains("用法") || reply.contains("未知配置项"),
            "{args}: {reply}"
        );
    }
    assert_eq!(
        bridge.live_profile().message_reply(),
        MessageReplyMode::Markdown
    );

    let shown = bridge.handle_config(&admin, "").await;
    for hidden in ["allowed_users", "allowed_chats", "admins"] {
        assert!(!shown.contains(hidden), "{hidden} leaked: {shown}");
    }
    assert!(shown.contains("messageReply: markdown"), "{shown}");
}

#[tokio::test]
async fn config_set_text_mode_stays_text_after_reload() {
    let root = tempfile::tempdir().unwrap();
    let mut profile = profile();
    profile.access = Some(Access {
        admins: vec!["ou_admin".into()],
        ..Access::default()
    });
    let paths = AppPaths::resolve(root.path(), "test").unwrap();
    let mut root_config = RootConfig {
        active_profile: "test".into(),
        ..RootConfig::default()
    };
    root_config.profiles.insert("test".into(), profile.clone());
    larkline_core::store::save_root(&paths.config_file, &root_config).unwrap();
    let bridge = test_bridge(root.path(), profile);
    let admin = message("om_1", "ou_admin", "user", "");

    let saved = bridge.handle_config(&admin, "set messageReply text").await;
    assert!(saved.starts_with('✓'), "{saved}");
    assert_eq!(
        bridge.live_profile().message_reply(),
        MessageReplyMode::Text,
        "text must survive the live reload instead of being coerced back to markdown"
    );

    let persisted = larkline_core::store::load_root(&paths.config_file)
        .unwrap()
        .expect("root config");
    let prefs = persisted
        .profile("test")
        .expect("profile")
        .preferences
        .clone()
        .expect("preferences");
    assert_eq!(prefs.message_reply, Some(MessageReplyMode::Text));
    assert_eq!(prefs.message_reply_migrated, Some(true));
}

#[tokio::test]
async fn stop_command_trims_an_explicit_target() {
    let root = tempfile::tempdir().unwrap();
    let mut profile = profile();
    profile.access = Some(Access {
        admins: vec!["ou_admin".into()],
        ..Access::default()
    });
    let bridge = test_bridge(root.path(), profile);

    let text = "/stop   comment:missing  ";
    let reply = bridge
        .handle_command(&message("om_1", "ou_admin", "user", text), text)
        .await
        .expect("handled");
    assert_eq!(reply, "未找到正在运行的任务：`comment:missing`。");
}

#[test]
fn scope_belongs_to_chat_accepts_chat_and_topic_scopes_only() {
    assert!(scope_belongs_to_chat("oc_1", "oc_1"));
    assert!(scope_belongs_to_chat("oc_1:omt_a", "oc_1"));
    assert!(!scope_belongs_to_chat("oc_1:omt_a", "oc_2"));
    assert!(!scope_belongs_to_chat("oc_2", "oc_1"));
    assert!(!scope_belongs_to_chat("oc_10", "oc_1"));
    assert!(!scope_belongs_to_chat("comment:abcdef", "oc_1"));
}

// ---- additional callback contracts ----------------------------------

#[tokio::test]
async fn legacy_claude_callback_markers_are_ignored() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), callback_profile("s3cret"));

    let event = card_action_event(json!({
        "__claude_cb": true,
        "cmd": "stop"
    }));
    assert!(bridge.handle_card_action(&event).await.is_none());
    assert!(take_batch(&bridge).is_empty());
}

#[tokio::test]
async fn unsigned_bridge_button_values_are_ignored() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), profile());
    let token = bridge.tokens.sign("oc_1", "stop");
    // The bridge marker is mandatory; a token alone is not a contract.
    let event = card_action_event(json!({
        "action": "stop",
        "scope": "oc_1",
        "token": token
    }));
    assert!(bridge.handle_card_action(&event).await.is_none());
    assert!(take_batch(&bridge).is_empty());
}

#[tokio::test]
async fn bridge_button_token_is_bound_to_the_action() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), profile());
    let token = bridge.tokens.sign("oc_1", "stop");
    let event = card_action_event(json!({
        "__bridge_cb": true,
        "action": "resume",
        "scope": "oc_1",
        "token": token
    }));
    assert_eq!(
        bridge.handle_card_action(&event).await.as_deref(),
        Some("操作已失效，请重新发起。")
    );
}

#[tokio::test]
async fn agent_callback_without_a_token_is_dropped() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), callback_profile("s3cret"));

    let event = card_action_event(json!({
        "__bridge_cb": true,
        "bridge_token": "",
        "choice": "a"
    }));
    assert!(bridge.handle_card_action(&event).await.is_none());
    assert!(take_batch(&bridge).is_empty());
}

#[tokio::test]
async fn agent_callback_without_chat_or_operator_context_is_dropped() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), callback_profile("s3cret"));
    let token = sign_callback("s3cret", "nonce_no_context");

    let mut without_chat = card_action_event(json!({
        "__bridge_cb": true,
        "bridge_token": token,
        "choice": "a"
    }));
    without_chat.card_context = None;
    assert!(bridge.handle_card_action(&without_chat).await.is_none());

    let mut without_operator = card_action_event(json!({
        "__bridge_cb": true,
        "bridge_token": sign_callback("s3cret", "nonce_no_operator"),
        "choice": "a"
    }));
    without_operator.operator.open_id = None;
    assert!(bridge.handle_card_action(&without_operator).await.is_none());
    assert!(take_batch(&bridge).is_empty());
}

#[test]
fn cot_final_view_keeps_only_the_answer_text() {
    let mut view = RunView::default();
    view.apply(&AgentEvent::Thinking {
        delta: "hidden reasoning".into(),
    });
    view.apply(&AgentEvent::ToolUse {
        id: "tool-1".into(),
        name: "Bash".into(),
        input: json!({ "command": "pwd" }),
    });
    view.apply(&AgentEvent::ToolResult {
        id: "tool-1".into(),
        output: "repo".into(),
        is_error: false,
    });
    view.apply(&AgentEvent::Text {
        delta: "the answer".into(),
    });
    view.apply(&AgentEvent::Done {
        session_id: None,
        thread_id: None,
        termination_reason: TerminationReason::Normal,
    });

    // TS `finalAnswerOnlyState`: the COT bubble already showed the
    // process, so the final reply carries only the answer text.
    let final_view = final_answer_only_view(&view);
    assert_eq!(final_view.best_answer(), "the answer");
    assert!(final_view.reasoning.is_empty());
    assert!(!final_view.reasoning_active);
    assert!(final_view.tool_calls.is_empty());
    assert!(final_view.tools.is_empty());
    assert!(final_view.footer_status.is_none());
    assert!(
        final_view
            .blocks
            .iter()
            .all(|block| matches!(block, Block::Text { .. })),
        "tool blocks must be dropped: {:?}",
        final_view.blocks
    );
    // The terminal state is preserved so the final reply still reports
    // interrupts/timeouts.
    assert_eq!(final_view.terminal(), view.terminal());
}

#[test]
fn cot_final_view_preserves_an_interrupted_terminal() {
    let mut view = RunView::default();
    view.apply(&AgentEvent::Text {
        delta: "partial".into(),
    });
    view.mark_interrupted();
    let final_view = final_answer_only_view(&view);
    assert_eq!(final_view.terminal(), Terminal::Interrupted);
    assert_eq!(final_view.best_answer(), "partial");
}

#[tokio::test]
async fn agent_callback_is_dropped_for_a_denied_operator() {
    let root = tempfile::tempdir().unwrap();
    let mut profile = callback_profile("s3cret");
    profile.access = Some(Access {
        allowed_users: vec!["ou_allowed".into()],
        ..Access::default()
    });
    let bridge = test_bridge(root.path(), profile);
    let token = sign_callback("s3cret", "nonce_denied_operator");

    let event = card_action_event(json!({
        "__bridge_cb": true,
        "bridge_token": token,
        "choice": "a"
    }));
    assert!(bridge.handle_card_action(&event).await.is_none());
    assert!(
        take_batch(&bridge).is_empty(),
        "a denied click must never be queued for the agent"
    );
}
#[tokio::test]
async fn pending_queue_survives_a_bridge_restart() {
    let root = tempfile::tempdir().unwrap();
    let message: NormalizedMessage = serde_json::from_value(json!({
        "message_id": "om_persisted",
        "chat_id": "oc_1",
        "chat_type": "p2p",
        "sender_id": "ou_user",
        "sender": { "open_id": "ou_user", "sender_type": "user" },
        "text": "queued while the agent was busy",
    }))
    .expect("message fixture");
    {
        let bridge = test_bridge(root.path(), profile());
        {
            let mut pending = lock(&bridge.pending);
            pending.push("oc_1", message, Instant::now());
        }
        bridge.persist_pending();
        let file = AppPaths::resolve(root.path(), "test")
            .expect("paths")
            .pending_file;
        assert!(file.exists(), "the queue was written through");
    }

    // A fresh bridge on the same state directory restores the message.
    let bridge = test_bridge(root.path(), profile());
    assert_eq!(bridge.restored_pending_count(), 1);
    assert_eq!(
        bridge.queued_scope_list(),
        vec![("oc_1".to_string(), 1)],
        "the restored batch keeps its scope"
    );

    // The access policy is re-checked on restore.
    let mut denied = profile();
    denied.access = Some(Access {
        allowed_users: vec!["ou_someone_else".into()],
        ..Access::default()
    });
    let denied_bridge = test_bridge(root.path(), denied);
    assert_eq!(
        denied_bridge.restored_pending_count(),
        0,
        "a sender removed from the allowlist is not replayed"
    );
}
#[test]
fn approval_input_json_keeps_small_inputs_whole_and_marks_truncation() {
    let (small, truncated) = approval_input_json(&json!({ "command": "pwd" }));
    assert!(!truncated);
    assert!(small.contains("\"command\""));
    assert!(small.contains("pwd"));

    let big = json!({ "content": "x".repeat(20_000) });
    let (large, truncated) = approval_input_json(&big);
    assert!(truncated);
    assert!(large.contains("完整参数超过飞书卡片上限"));
    assert!(large.len() <= 12_000 + 80);
}

struct SpyAdapter {
    kind: AgentKind,
    requests: Arc<StdMutex<Vec<AgentRunRequest>>>,
    closes: Arc<AtomicUsize>,
    snapshot: larkline_agent::agent_registry::AgentRuntimeSnapshot,
}

#[async_trait]
impl AgentAdapter for SpyAdapter {
    fn kind(&self) -> AgentKind {
        self.kind
    }

    async fn availability(&self) -> AgentAvailability {
        AgentAvailability::available(PathBuf::from("/fake/spy-agent"))
    }

    async fn capabilities(
        &self,
        _project: Option<&Path>,
    ) -> larkline_agent::agent_settings::AgentCapabilities {
        larkline_agent::agent_settings::static_capabilities(self.kind)
    }

    async fn start_run(&self, request: AgentRunRequest) -> anyhow::Result<AgentProcess> {
        self.requests.lock().unwrap().push(request);
        Err(anyhow::anyhow!("spy adapter start"))
    }

    fn runtime_snapshot(
        &self,
        _project: Option<&Path>,
        _session_id: Option<&str>,
    ) -> larkline_agent::agent_registry::AgentRuntimeSnapshot {
        self.snapshot.clone()
    }

    async fn close(&self) -> anyhow::Result<()> {
        self.closes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

#[tokio::test]
async fn bridge_migrates_legacy_state_once_and_discovers_legacy_cd() {
    let root = tempfile::tempdir().unwrap();
    let legacy_dir = root.path().join("legacy-work");
    fs::create_dir_all(&legacy_dir).unwrap();
    let legacy_cwd = legacy_dir.to_string_lossy().into_owned();
    let paths = AppPaths::resolve(root.path(), "test").expect("app paths");
    fs::create_dir_all(&paths.profile_dir).unwrap();
    fs::write(
        &paths.workspaces_file,
        serde_json::to_vec(&json!({
            "chats": { "oc_legacy": { "cwd": legacy_cwd } },
            "named": { "legacy-project": legacy_cwd }
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        &paths.sessions_file,
        serde_json::to_vec(&json!({
            "oc_legacy": {
                "sessionId": "sess-legacy",
                "cwd": legacy_cwd,
                "updatedAt": 1
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let bridge = test_bridge(root.path(), profile());
    assert_eq!(
        bridge
            .projects_store()
            .lock()
            .await
            .get("legacy-project")
            .map(|entry| entry.path.clone()),
        Some(legacy_cwd.clone())
    );
    assert_eq!(
        bridge
            .scope_settings_store()
            .lock()
            .await
            .get("oc_legacy")
            .and_then(|settings| settings.cwd.clone()),
        Some(legacy_cwd.clone())
    );
    assert_eq!(
        bridge
            .sessions
            .lock()
            .await
            .raw("oc_legacy")
            .and_then(|entry| entry.agent_id),
        Some(AgentKind::Claude)
    );

    let projects_before = fs::read(&paths.projects_file).unwrap();
    let scopes_before = fs::read(&paths.scope_settings_file).unwrap();
    let sessions_before = fs::read(&paths.sessions_file).unwrap();
    let second = test_bridge(root.path(), profile());
    assert_eq!(fs::read(&paths.projects_file).unwrap(), projects_before);
    assert_eq!(fs::read(&paths.scope_settings_file).unwrap(), scopes_before);
    assert_eq!(fs::read(&paths.sessions_file).unwrap(), sessions_before);
    assert_eq!(
        second
            .sessions
            .lock()
            .await
            .raw("oc_legacy")
            .and_then(|entry| entry.agent_id),
        Some(AgentKind::Claude)
    );

    // Old `/cd` only writes the legacy WorkspaceStore; the effective
    // resolver still discovers that cwd until Task 7 syncs ScopeSettings.
    let old_cd = root.path().join("old-cd-target");
    fs::create_dir_all(&old_cd).unwrap();
    second
        .workspaces
        .lock()
        .await
        .set("oc_oldcd", &old_cd)
        .unwrap();
    let settings = second.resolve_effective_settings("oc_oldcd", false).await;
    assert_eq!(settings.cwd, old_cd);
    assert_eq!(second.workspace_cwd("oc_oldcd").await, old_cd);
}

#[tokio::test]
async fn transient_run_agent_override_does_not_rewrite_legacy_session_agent() {
    let root = tempfile::tempdir().unwrap();
    let legacy_cwd = root.path().join("legacy-cwd");
    fs::create_dir_all(&legacy_cwd).unwrap();
    let legacy_cwd_str = legacy_cwd.to_string_lossy().into_owned();
    let paths = AppPaths::resolve(root.path(), "test").expect("app paths");
    fs::create_dir_all(&paths.profile_dir).unwrap();
    fs::write(
        &paths.sessions_file,
        serde_json::to_vec(&json!({
            "oc_legacy": {
                "sessionId": "sess-legacy",
                "cwd": legacy_cwd_str,
                "updatedAt": 1
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let persisted_profile = profile();
    let persisted_default_agent = persisted_profile.default_agent();
    assert_eq!(persisted_default_agent, AgentKind::Claude);

    // Mirror the CLI's `--agent codex` transient override: the in-memory
    // profile selects Codex for this process only.
    let mut overridden_profile = persisted_profile.clone();
    overridden_profile.agent_kind = AgentKind::Codex;
    overridden_profile
        .defaults
        .get_or_insert_with(Default::default)
        .agent = Some(AgentKind::Codex);

    let fake_binary = root.path().join("fake-codex-bin");
    let channel = Channel::new("cli_test_app", "secret", TenantBrand::Feishu);
    let bridge = Bridge::new_with_migration_default_agent(
        channel,
        overridden_profile,
        fake_binary.clone(),
        root.path().join("workspace"),
        None,
        None,
        paths.clone(),
        None,
        persisted_default_agent,
    )
    .expect("bridge");

    // Legacy agent-less session migrates to the persisted default
    // (Claude), not the transient CLI override (Codex), both in memory and
    // on disk.
    assert_eq!(
        bridge
            .sessions
            .lock()
            .await
            .raw("oc_legacy")
            .and_then(|entry| entry.agent_id),
        Some(AgentKind::Claude)
    );
    let on_disk = SessionStore::load(&paths.sessions_file).expect("reload sessions");
    assert_eq!(
        on_disk.raw("oc_legacy").and_then(|entry| entry.agent_id),
        Some(AgentKind::Claude)
    );
    assert_eq!(
        bridge
            .resume_scope_session("oc_legacy", AgentKind::Claude, &legacy_cwd_str)
            .await
            .as_deref(),
        Some("sess-legacy")
    );
    assert_eq!(
        bridge
            .resume_scope_session("oc_legacy", AgentKind::Codex, &legacy_cwd_str)
            .await,
        None
    );

    // The override still drives effective selection and registry binary
    // configuration for this process.
    let effective = bridge.resolve_effective_settings("oc_any", false).await;
    assert_eq!(effective.agent, AgentKind::Codex);
    assert_eq!(
        bridge.agent_registry().binary_override(AgentKind::Codex),
        Some(fake_binary)
    );
}

#[tokio::test]
async fn scope_session_saves_are_bound_to_agent_and_generation() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), profile());
    bridge
        .save_scope_session("oc_agent", AgentKind::Claude, "sess-claude", "/work")
        .await;
    assert_eq!(
        bridge
            .resume_scope_session("oc_agent", AgentKind::Claude, "/work")
            .await
            .as_deref(),
        Some("sess-claude")
    );
    assert_eq!(
        bridge
            .resume_scope_session("oc_agent", AgentKind::Codex, "/work")
            .await,
        None,
        "a session saved by Claude must not resume under Codex"
    );
    assert_eq!(
        bridge
            .sessions
            .lock()
            .await
            .raw("oc_agent")
            .and_then(|entry| entry.agent_id),
        Some(AgentKind::Claude)
    );

    let generation = bridge.scope_generation("oc_agent");
    assert!(
        bridge
            .save_scope_session_if_current(
                "oc_agent",
                AgentKind::Codex,
                "sess-codex",
                "/work",
                generation,
            )
            .await
    );
    assert_eq!(
        bridge
            .resume_scope_session("oc_agent", AgentKind::Codex, "/work")
            .await
            .as_deref(),
        Some("sess-codex")
    );
    assert_eq!(
        bridge
            .resume_scope_session("oc_agent", AgentKind::Claude, "/work")
            .await,
        None
    );

    bridge.bump_scope_generation("oc_agent");
    assert!(
        !bridge
            .save_scope_session_if_current(
                "oc_agent",
                AgentKind::Claude,
                "sess-late",
                "/work",
                generation,
            )
            .await,
        "a stale generation must not overwrite the newer session"
    );
    assert_eq!(
        bridge
            .resume_scope_session("oc_agent", AgentKind::Codex, "/work")
            .await
            .as_deref(),
        Some("sess-codex")
    );
}

fn profile_with_defaults() -> ProfileConfig {
    let mut profile = profile();
    profile.defaults = Some(SessionDefaults {
        agent: Some(AgentKind::Claude),
        project: None,
        model: Some("claude-opus-4-8".into()),
        effort: Some("high".into()),
    });
    profile
}

#[tokio::test]
async fn headless_settings_use_robot_defaults_not_scope_overrides() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), profile_with_defaults());
    let override_cwd = root.path().join("scope-override-cwd");
    fs::create_dir_all(&override_cwd).unwrap();
    bridge
        .scope_settings_store()
        .lock()
        .await
        .set(
            "oc_headless",
            ScopeSettings {
                cwd: Some(override_cwd.to_string_lossy().into_owned()),
                agent_id: Some(AgentKind::Codex),
                model: Some("gpt-5-codex".into()),
                effort: Some("low".into()),
                ..ScopeSettings::default()
            },
        )
        .unwrap();

    let interactive = bridge
        .resolve_effective_settings("oc_headless", false)
        .await;
    assert_eq!(interactive.agent, AgentKind::Codex);
    assert_eq!(interactive.model.as_deref(), Some("gpt-5-codex"));
    assert_eq!(interactive.effort.as_deref(), Some("low"));
    assert_eq!(interactive.cwd, override_cwd);

    let headless = bridge.resolve_headless_settings("oc_headless").await;
    assert!(headless.headless);
    assert_eq!(headless.agent, AgentKind::Claude);
    assert_eq!(headless.model.as_deref(), Some("claude-opus-4-8"));
    assert_eq!(headless.effort.as_deref(), Some("high"));
    assert_ne!(headless.cwd, override_cwd);
}

#[tokio::test]
async fn meeting_host_resolves_headless_defaults_and_starts_via_registry() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), profile_with_defaults());
    bridge
        .scope_settings_store()
        .lock()
        .await
        .set(
            "meeting:70001",
            ScopeSettings {
                agent_id: Some(AgentKind::Codex),
                model: Some("gpt-5-codex".into()),
                effort: Some("low".into()),
                ..ScopeSettings::default()
            },
        )
        .unwrap();
    let requests = Arc::new(StdMutex::new(Vec::new()));
    bridge.agent_registry().register(Arc::new(SpyAdapter {
        kind: AgentKind::Claude,
        requests: Arc::clone(&requests),
        closes: Arc::new(AtomicUsize::new(0)),
        snapshot: larkline_agent::agent_registry::AgentRuntimeSnapshot::default(),
    }));
    let host = BridgeMeetingHost {
        bridge: Arc::downgrade(&bridge),
    };
    let settings = host.headless_settings("meeting:70001").await;
    assert_eq!(settings.agent, AgentKind::Claude);
    assert_eq!(settings.model.as_deref(), Some("claude-opus-4-8"));
    assert_eq!(settings.effort.as_deref(), Some("high"));

    let request = AgentRunRequest {
        kind: settings.agent,
        binary: None,
        cwd: settings.cwd.clone(),
        prompt: "meeting question".into(),
        session_id: None,
        model: settings.model.clone(),
        effort: settings.effort.clone(),
        permissions: RunPermissions::default(),
        approvals: false,
        images: Vec::new(),
        bot_open_id: None,
        bot_name: None,
        acp_interaction: None,
    };
    match host.start_headless_run(request).await {
        Ok(_) => panic!("spy adapter unexpectedly started a process"),
        Err(err) => assert!(err.to_string().contains("spy adapter start"), "{err}"),
    }
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].kind, AgentKind::Claude);
    assert_eq!(requests[0].model.as_deref(), Some("claude-opus-4-8"));
    assert_eq!(requests[0].effort.as_deref(), Some("high"));
}

#[tokio::test]
async fn shutdown_agents_closes_registered_adapters() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), profile());
    let closes = Arc::new(AtomicUsize::new(0));
    bridge.agent_registry().register(Arc::new(SpyAdapter {
        kind: AgentKind::Claude,
        requests: Arc::new(StdMutex::new(Vec::new())),
        closes: Arc::clone(&closes),
        snapshot: larkline_agent::agent_registry::AgentRuntimeSnapshot::default(),
    }));
    bridge.shutdown_agents().await;
    assert_eq!(closes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn migrated_scope_cd_overrides_scope_settings_and_converges_pwd_and_status() {
    let root = tempfile::tempdir().unwrap();
    let legacy_dir = root.path().join("legacy-work");
    fs::create_dir_all(&legacy_dir).unwrap();
    let legacy_text = legacy_dir
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .to_string();
    let paths = AppPaths::resolve(root.path(), "test").expect("app paths");
    fs::create_dir_all(&paths.profile_dir).unwrap();
    fs::write(
        &paths.workspaces_file,
        serde_json::to_vec(&json!({
            "chats": { "oc_1": { "cwd": legacy_text } },
            "named": {}
        }))
        .unwrap(),
    )
    .unwrap();

    let mut admin = profile();
    admin.access = Some(Access {
        admins: vec!["ou_admin".into()],
        ..Access::default()
    });
    let bridge = test_bridge(root.path(), admin);
    // Migration copied the legacy workspace cwd into ScopeSettings.
    assert_eq!(
        bridge
            .scope_settings_store()
            .lock()
            .await
            .get("oc_1")
            .and_then(|settings| settings.cwd.clone()),
        Some(legacy_text.clone())
    );

    let target = root.path().join("new-work");
    fs::create_dir_all(&target).unwrap();
    let canonical = target.canonicalize().unwrap();
    let canonical_text = canonical.to_string_lossy().to_string();
    let text = format!("/cd {}", target.display());
    let reply = bridge
        .handle_command(&message("om_cd", "ou_admin", "user", &text), &text)
        .await
        .expect("handled");
    assert!(reply.contains("已切换 cwd"), "{reply}");

    let scoped = bridge
        .scope_settings_store()
        .lock()
        .await
        .get("oc_1")
        .cloned()
        .expect("scope settings");
    assert_eq!(scoped.cwd.as_deref(), Some(canonical_text.as_str()));
    assert_eq!(scoped.project_name, None);
    assert_eq!(
        bridge.resolve_effective_settings("oc_1", false).await.cwd,
        canonical
    );
    assert_eq!(
        bridge.workspaces.lock().await.cwd_for("oc_1"),
        Some(canonical_text.as_str())
    );

    let pwd = bridge
        .handle_command(&message("om_pwd", "ou_admin", "user", "/pwd"), "/pwd")
        .await
        .expect("handled");
    assert_eq!(pwd, format!("当前 cwd：{}", canonical.display()));

    let status = bridge
        .handle_command(
            &message("om_status", "ou_admin", "user", "/status"),
            "/status",
        )
        .await
        .expect("handled");
    assert!(
        status.contains(&format!("cwd: {}", canonical.display())),
        "{status}"
    );
}
