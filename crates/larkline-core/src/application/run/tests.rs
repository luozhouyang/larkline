use std::path::Path;
use std::sync::atomic::AtomicUsize;

use super::*;
use crate::ScopeSettings;
use crate::config::{Access, AgentKind, ProfileConfig, SecretInput, TenantBrand};
use crate::domain::action::{CardActionContext, CardActionOperator, CardActionPayload};
use crate::domain::capabilities::{AgentAvailability, AgentCapabilities, static_capabilities};
use crate::domain::message::{
    InboundMessage as NormalizedMessage, ResourceDescriptor, ResourceType,
};
use crate::domain::presentation::{FooterStatus, Terminal};
use crate::ports::agent::{AgentConfigOptionView, AgentError, AgentRuntimeSnapshot};
use crate::ports::callback::{CallbackExpected, CallbackPayload, CallbackRejection};
use crate::ports::media::MediaRequiredness;
use crate::ports::owner::{OwnerDirectory, OwnerInfo};
use crate::test_support::{
    RecordingCards, TestAgentAdapter, TestAppPaths as AppPaths, TestBridge as Bridge,
    TestWorkspaceHandle,
};
use async_trait::async_trait;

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
    message.chat_id = crate::domain::ids::ChatId(chat_id.to_string());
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
        SecretInput::Plain("secret".into()),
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
impl OwnerDirectory for FakeOwnerSource {
    async fn fetch_owner(&self, _app_id: &str) -> Result<Option<OwnerInfo>, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        match self.result.lock().expect("fake owner result").clone() {
            Ok(Some(open_id)) => Ok(Some(OwnerInfo { open_id })),
            Ok(None) => Ok(None),
            Err(error) => Err(error),
        }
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
        requiredness: MediaRequiredness::Optional,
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

struct FakeMediaResolver;

#[async_trait]
impl crate::ports::media::MediaResolverPort for FakeMediaResolver {
    async fn resolve(
        &self,
        resources: &[ResourceDescriptor],
        _profile: &ProfileConfig,
    ) -> Vec<crate::ports::media::NormalizedAttachment> {
        resources
            .iter()
            .filter_map(|resource| {
                let key = resource
                    .image_key
                    .as_deref()
                    .or(resource.file_key.as_deref())
                    .unwrap_or_default();
                if key == "img_bad" {
                    return None;
                }
                let (kind, path) = if resource.resource_type == ResourceType::Image {
                    (AttachmentKind::Image, "/tmp/media/ok.png")
                } else {
                    (AttachmentKind::File, "/tmp/media/ok.txt")
                };
                Some(crate::ports::media::NormalizedAttachment {
                    path: PathBuf::from(path),
                    kind,
                    size: 5,
                    mime: "application/octet-stream".to_string(),
                    hash: "hash".to_string(),
                    source_message_id: resource.message_id.clone(),
                    source_file_key: key.to_string(),
                    original_name: None,
                    requiredness: MediaRequiredness::Optional,
                    decision: AttachmentDecision::Accepted,
                    rejection_reason: None,
                })
            })
            .collect()
    }
}

fn resource(message_id: &str, resource_type: ResourceType, key: &str) -> ResourceDescriptor {
    let (file_key, image_key) = match resource_type {
        ResourceType::Image => (None, Some(key.to_string())),
        _ => (Some(key.to_string()), None),
    };
    ResourceDescriptor {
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
    let bridge = Bridge::with_media(root.path(), profile(), Arc::new(FakeMediaResolver));

    let mut first = message("om_1", "ou_1", "user", "look");
    first.resources = vec![resource("", ResourceType::Image, "img_ok")];
    let mut second = message("om_2", "ou_1", "user", "");
    second.resources = vec![
        resource("om_2", ResourceType::Image, "img_bad"),
        resource("om_2", ResourceType::File, "file_ok"),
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
    assert!(prompt.contains(r#""sourceMessageId":"om_2""#));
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
    let mut pending: Pin<Box<dyn Future<Output = Option<Vec<AgentEvent>>> + Send>> =
        Box::pin(std::future::pending());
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

    let cards = RecordingCards::new();
    let _card = build_card(
        &cards,
        &profile(),
        &view,
        card_status(&view),
        Instant::now(),
        None,
    );
    let (recorded_view, options) = cards.last();
    assert_eq!(recorded_view.best_answer(), "partial answer");
    assert_eq!(recorded_view.terminal(), Terminal::IdleTimeout);
    assert!(
        options
            .metadata_note
            .as_deref()
            .is_some_and(|note| note.contains("Claude Code") && note.contains("已超时")),
        "timed-out card metadata: {:?}",
        options.metadata_note
    );
    assert!(
        options.stop_value.is_none(),
        "a timed-out run must not keep a stop button"
    );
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

    let mut pending: Pin<Box<dyn Future<Output = Option<Vec<AgentEvent>>> + Send>> =
        Box::pin(std::future::pending());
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

    let cards = RecordingCards::new();
    let _card = build_card(
        &cards,
        &profile(),
        &view,
        card_status(&view),
        Instant::now(),
        None,
    );
    let (recorded_view, options) = cards.last();
    assert_eq!(recorded_view.best_answer(), "partial answer");
    assert_eq!(recorded_view.terminal(), Terminal::Interrupted);
    assert!(
        options
            .metadata_note
            .as_deref()
            .is_some_and(|note| note.contains("已中断")),
        "interrupted card metadata: {:?}",
        options.metadata_note
    );
    assert!(
        options.stop_value.is_none(),
        "the final interrupted frame must not carry a live stop button"
    );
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
            bridge: Arc::clone(&bridge_task.core),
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
    let options = run_card_options(
        &profile(),
        &view,
        card_status(&view),
        Instant::now(),
        Some(("oc_1", "deadbeef")),
    );
    assert!(options.reasoning);
    assert!(options.tool_panels);
    assert_eq!(view.footer_status, Some(FooterStatus::ToolRunning));
    let metadata = options.metadata_note.expect("metadata note");
    assert!(metadata.contains("Claude Code"), "{metadata}");
    assert!(metadata.contains("运行中"), "{metadata}");
    let stop = options.stop_value.expect("signed stop button");
    assert_eq!(stop["__bridge_cb"], true);
    assert_eq!(stop["action"], "stop");
    assert_eq!(stop["scope"], "oc_1");
    assert_eq!(stop["token"], "deadbeef");
    assert_eq!(
        options.answer_element_id.as_deref(),
        Some(STREAMING_ELEMENT_ID)
    );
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
    assert!(!payload.contains(r#""tag":"button""#), "{payload}");
    assert_eq!(payload.matches(STREAM_PAUSED_NOTE).count(), 1);

    let cards = RecordingCards::new();
    let _rich = paused_rich_card(&cards, &profile(), &view, Instant::now());
    let (paused_view, options) = cards.last();
    assert_eq!(paused_view.best_answer(), "partial answer");
    assert_eq!(paused_view.footer_status, None);
    assert!(paused_view.continuation_note.is_none());
    assert_eq!(options.summary_override.as_deref(), Some("仍在运行"));
    assert_eq!(options.trailing_note.as_deref(), Some(STREAM_PAUSED_NOTE));
    assert!(options.stop_value.is_none());
    assert!(
        options
            .metadata_note
            .as_deref()
            .is_some_and(|note| note.contains("Claude Code")),
        "paused metadata: {:?}",
        options.metadata_note
    );
}

#[tokio::test]
async fn expiry_pause_tick_fires_once_then_the_loop_stops_pausing() {
    let interrupt = RunInterrupt::new();
    let mut pending: Pin<Box<dyn Future<Output = Option<Vec<AgentEvent>>> + Send>> =
        Box::pin(std::future::pending());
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
    let cards = RecordingCards::new();
    let _card = build_card(&cards, &profile(), &view, "完成", Instant::now(), None);
    let (recorded_view, options) = cards.last();
    assert_eq!(recorded_view.answer, "hello");
    assert!(
        recorded_view
            .tool_calls
            .iter()
            .any(|tool| tool.name == "Bash")
    );
    assert_eq!(recorded_view.terminal(), Terminal::Done);
    assert!(
        options
            .metadata_note
            .as_deref()
            .is_some_and(|note| note.contains("完成")),
        "metadata: {:?}",
        options.metadata_note
    );
}

#[test]
fn run_card_exposes_the_streaming_element_and_safe_window() {
    let mut view = RunView::default();
    view.apply(&AgentEvent::Text {
        delta: "hello".into(),
    });
    let options = run_card_options(
        &profile(),
        &view,
        "运行中",
        Instant::now(),
        Some(("oc_1", "deadbeef")),
    );
    assert_eq!(
        options.answer_element_id.as_deref(),
        Some(STREAMING_ELEMENT_ID)
    );

    // The bridge guard is the crate's CardKit constant, below Feishu's
    // ~10 minute server cutoff.
    assert_eq!(CARD_SAFE_AGE, Duration::from_secs(8 * 60 + 30));
    assert!(CARD_SAFE_AGE < Duration::from_secs(10 * 60));
}

#[test]
fn running_card_carries_signed_stop_button() {
    let view = RunView::default();
    let live = run_card_options(
        &profile(),
        &view,
        "运行中",
        Instant::now(),
        Some(("oc_1", "deadbeef")),
    );
    let stop = live.stop_value.expect("live stop button value");
    assert_eq!(stop["__bridge_cb"], true);
    assert_eq!(stop["action"], "stop");
    assert_eq!(stop["scope"], "oc_1");
    assert_eq!(stop["token"], "deadbeef");

    let finished = run_card_options(&profile(), &view, "完成", Instant::now(), None);
    assert!(finished.stop_value.is_none());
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
    let shown = run_card_options(&profile(), &view, "运行中", Instant::now(), None);
    assert!(shown.tool_panels, "tool panels are on by default");

    let mut hidden_profile = profile();
    hidden_profile
        .preferences
        .get_or_insert_with(Preferences::default)
        .show_tool_calls = Some(false);
    let hidden = run_card_options(&hidden_profile, &view, "运行中", Instant::now(), None);
    assert!(!hidden.tool_panels);
    // Hiding tools is a renderer preference; the view keeps both the answer
    // and tool records for the text fallback and later status checks.
    assert_eq!(view.best_answer(), "the answer");
    assert!(view.tool_calls.iter().any(|tool| tool.name == "Bash"));
    assert_eq!(view.footer_status, Some(FooterStatus::ToolRunning));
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
    let cards = RecordingCards::new();
    let _card = build_card(
        &cards,
        &profile(),
        &view,
        card_status(&view),
        Instant::now(),
        None,
    );
    let (recorded_view, _options) = cards.last();
    assert_eq!(recorded_view.answer, answer);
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

#[tokio::test]
async fn effective_cwd_prefers_the_chat_override_over_the_profile_default() {
    let store = TestWorkspaceHandle::new("/profile/default");
    store.lock().await.set("oc_1", "/work/one").unwrap();

    let guard = store.lock().await;
    assert_eq!(guard.cwd_for("oc_1"), Some("/work/one"));
    assert_eq!(guard.cwd_for("oc_2"), None);
    assert_eq!(guard.default_dir(), Some("/profile/default"));
}

#[tokio::test]
async fn effective_cwd_uses_the_fallback_when_the_store_has_no_default() {
    let store = TestWorkspaceHandle::new("");
    let guard = store.lock().await;
    assert_eq!(guard.cwd_for("oc_1"), None);
    assert_eq!(guard.default_dir(), Some(""));
}

// ---- card callbacks -------------------------------------------------

fn test_bridge(root: &Path, profile: ProfileConfig) -> Arc<Bridge> {
    test_bridge_with_secret(
        root,
        profile,
        FakeOwnerSource::failure("offline test"),
        None,
    )
}

/// Effective callback secret for fake auth, matching explicit profile keys
/// taking precedence over the App Secret fallback.
fn test_callback_secret(profile: &ProfileConfig, app_secret: Option<&str>) -> Option<String> {
    profile
        .extra
        .get("callback")
        .and_then(|callback| callback.get("secret"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| app_secret.map(str::to_string))
}

fn test_bridge_with_secret(
    root: &Path,
    profile: ProfileConfig,
    owner_source: Arc<dyn OwnerDirectory>,
    app_secret: Option<&str>,
) -> Arc<Bridge> {
    let agent_binary = root.join("nonexistent-agent");
    if let Some(secret) = test_callback_secret(&profile, app_secret) {
        Bridge::with_callback_auth(
            root,
            profile,
            owner_source,
            agent_binary,
            Arc::new(TestCallbackAuth::new(&secret)),
        )
    } else {
        Bridge::with_owner(root, profile, owner_source)
    }
}

/// Bridge with the profile's resolved App Secret threaded through exactly
/// as `larkline run` does.
fn test_bridge_with_app_secret(
    root: &Path,
    profile: ProfileConfig,
    app_secret: Option<&str>,
) -> Arc<Bridge> {
    test_bridge_with_secret(
        root,
        profile,
        FakeOwnerSource::failure("offline test"),
        app_secret,
    )
}

fn test_bridge_with_owner(
    root: &Path,
    profile: ProfileConfig,
    owner_source: Arc<dyn OwnerDirectory>,
) -> Arc<Bridge> {
    test_bridge_with_secret(root, profile, owner_source, None)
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

/// Minimal fake callback verifier mirroring the adapter contract: token binds
/// secret, chat, operator, action and run metadata.
struct TestCallbackAuth {
    secret: String,
}

impl TestCallbackAuth {
    fn new(secret: &str) -> Self {
        Self {
            secret: secret.to_string(),
        }
    }

    fn sign(&self, chat_id: &str, operator: &str, nonce: &str) -> String {
        format!(
            "test-callback|{}|run_1|{chat_id}|{chat_id}|{operator}|{}|{nonce}",
            self.secret, AGENT_CALLBACK_ACTION
        )
    }
}

impl crate::ports::callback::CallbackAuthPort for TestCallbackAuth {
    fn verify(
        &self,
        token: &str,
        expected: &CallbackExpected,
    ) -> Result<CallbackPayload, CallbackRejection> {
        let parts: Vec<&str> = token.split('|').collect();
        if parts.len() != 8 || parts[0] != "test-callback" {
            return Err(CallbackRejection::Malformed);
        }
        if parts[1] != self.secret {
            return Err(CallbackRejection::BadSignature);
        }
        if parts[3] != expected.scope
            || parts[4] != expected.chat_id
            || parts[5] != expected.operator_open_id
            || parts[6] != expected.action
        {
            return Err(CallbackRejection::ContextMismatch);
        }
        Ok(CallbackPayload {
            r: parts[2].to_string(),
            s: parts[3].to_string(),
            c: parts[4].to_string(),
            o: parts[5].to_string(),
            a: parts[6].to_string(),
            exp: 0,
            fp: fingerprint_placeholder(),
            n: parts[7].to_string(),
            kv: 1,
        })
    }
}

fn fingerprint_placeholder() -> String {
    String::new()
}

fn sign_callback(secret: &str, nonce: &str) -> String {
    TestCallbackAuth::new(secret).sign("oc_1", "ou_1", nonce)
}

fn card_action_event(value: Value) -> CardActionEvent {
    card_action_event_in(value, "oc_1")
}

fn card_action_event_in(value: Value, chat_id: &str) -> CardActionEvent {
    CardActionEvent {
        operator: CardActionOperator {
            tenant_key: None,
            user_id: Some("on_1".to_string()),
            open_id: Some("ou_1".to_string()),
            union_id: None,
        },
        action: CardActionPayload {
            value,
            form_value: None,
            raw: Value::Null,
        },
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
    assert_eq!(batch[0].chat_id.0, "oc_1");
    assert_eq!(batch[0].sender_id.0, "ou_1");
    assert_eq!(batch[0].message_id.0, "om_card");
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
    direct.chat_type = ChatType::P2p;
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

struct RecordingStopHook {
    scopes: std::sync::Mutex<Vec<String>>,
    result: bool,
}

impl ScopeStopHook for RecordingStopHook {
    fn interrupt_scope(&self, scope: &str) -> bool {
        self.scopes
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(scope.to_string());
        self.result
    }
}

#[tokio::test]
async fn explicit_stop_notifies_external_scope_hook() {
    let root = tempfile::tempdir().unwrap();
    let mut profile = profile();
    profile.access = Some(Access {
        admins: vec!["ou_admin".into()],
        ..Access::default()
    });
    let bridge = test_bridge(root.path(), profile);
    let hook = Arc::new(RecordingStopHook {
        scopes: std::sync::Mutex::new(Vec::new()),
        result: true,
    });
    bridge.core.set_scope_stop_hook(hook.clone());

    let reply = bridge
        .handle_command(
            &message("om_stop", "ou_admin", "user", "/stop meeting:70055"),
            "/stop meeting:70055",
        )
        .await
        .expect("handled");
    assert_eq!(reply, "已请求停止 `meeting:70055`。");
    assert_eq!(
        hook.scopes.lock().unwrap().as_slice(),
        ["meeting:70055".to_string()]
    );

    // Plain `/stop` is scoped to the sender's chat and never invokes the
    // explicit-target hook.
    let _ = bridge
        .handle_command(&message("om_stop", "ou_admin", "user", "/stop"), "/stop")
        .await
        .expect("handled");
    assert_eq!(hook.scopes.lock().unwrap().len(), 1);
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

    let persisted = crate::test_support::persisted_profile(root.path()).expect("profile");
    let prefs = persisted.preferences.clone().expect("preferences");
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
fn card_status_distinguishes_running_done_and_failed() {
    assert_eq!(card_status(&RunView::default()), "运行中");

    let mut done = RunView::default();
    done.apply(&AgentEvent::Done {
        session_id: None,
        thread_id: None,
        termination_reason: TerminationReason::Normal,
    });
    assert_eq!(card_status(&done), "已完成");
    let cards = RecordingCards::new();
    let _card = build_card(
        &cards,
        &profile(),
        &done,
        card_status(&done),
        Instant::now(),
        None,
    );
    let (_, options) = cards.last();
    assert!(
        options
            .metadata_note
            .as_deref()
            .is_some_and(|note| note.contains("已完成")),
        "done metadata: {:?}",
        options.metadata_note
    );

    let mut failed = RunView::default();
    failed.apply(&AgentEvent::Error {
        message: "boom".into(),
        termination_reason: TerminationReason::Failed,
    });
    assert_eq!(card_status(&failed), "出错");
    let cards = RecordingCards::new();
    let _card = build_card(
        &cards,
        &profile(),
        &failed,
        card_status(&failed),
        Instant::now(),
        None,
    );
    let (_, options) = cards.last();
    assert!(
        options
            .metadata_note
            .as_deref()
            .is_some_and(|note| note.contains("出错")),
        "failed metadata: {:?}",
        options.metadata_note
    );
    assert!(options.stop_value.is_none());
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
        let options = run_card_options(&configured, &view, "运行中", Instant::now(), None);
        assert!(options.reasoning, "{display:?} must show reasoning");
        assert_eq!(view.reasoning, "checking options");
    }

    for display in [ReasoningDisplay::Off, ReasoningDisplay::Bubble] {
        let mut configured = profile();
        configured
            .preferences
            .get_or_insert_with(Preferences::default)
            .reasoning_display = Some(display);
        let options = run_card_options(&configured, &view, "运行中", Instant::now(), None);
        assert!(!options.reasoning, "{display:?} must hide reasoning");
    }
}

#[test]
fn rich_card_timeout_notice_reports_minutes_and_has_no_stop_button() {
    let mut view = RunView::default();
    view.apply(&AgentEvent::Text {
        delta: "partial".into(),
    });
    view.mark_idle_timeout(15);
    let options = run_card_options(&profile(), &view, card_status(&view), Instant::now(), None);
    assert!(
        options
            .metadata_note
            .as_deref()
            .is_some_and(|note| note.contains("已超时")),
        "timeout metadata: {:?}",
        options.metadata_note
    );
    assert!(options.stop_value.is_none());
    assert_eq!(card_status(&view), "已超时");
    assert_eq!(view.terminal(), Terminal::IdleTimeout);
    assert_eq!(view.idle_timeout_minutes, Some(15));
    assert_eq!(view.best_answer(), "partial");

    // The run loop's 30-minute deadline applies an Error event and pins
    // the minutes, so the card explains the wall-clock kill.
    let mut deadline = RunView::default();
    deadline.apply(&AgentEvent::Error {
        message: "运行超时（30 分钟），已终止。".into(),
        termination_reason: TerminationReason::Timeout,
    });
    deadline.idle_timeout_minutes = Some(RUN_TIMEOUT.as_secs() / 60);
    assert_eq!(deadline.terminal(), Terminal::IdleTimeout);
    assert_eq!(deadline.idle_timeout_minutes, Some(30));
    assert_eq!(card_status(&deadline), "已超时");
    let options = run_card_options(
        &profile(),
        &deadline,
        card_status(&deadline),
        Instant::now(),
        None,
    );
    assert!(options.stop_value.is_none());
}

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

    // Without a scope override, a configured workspaces.default wins over
    // the CLI fallback directory.
    let configured_default = root.path().join("configured-default");
    bridge
        .workspaces
        .lock()
        .await
        .set_default_dir(&configured_default)
        .unwrap();
    assert_eq!(bridge.workspace_cwd("oc_unset").await, configured_default);
    assert!(configured_default.is_dir());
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
        snapshot: AgentRuntimeSnapshot {
            runtime_started: Some(true),
            version: Some("opencode test 1.2.3".into()),
            current_model: Some("p/m2".into()),
            current_effort: Some("high".into()),
            config_options: vec![AgentConfigOptionView {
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
    let bridge = test_bridge(root.path(), profile);
    let admin = message("om_1", "ou_admin", "user", "");

    let saved = bridge.handle_config(&admin, "set messageReply text").await;
    assert!(saved.starts_with('✓'), "{saved}");
    assert_eq!(
        bridge.live_profile().message_reply(),
        MessageReplyMode::Text,
        "text must survive the live reload instead of being coerced back to markdown"
    );

    let persisted = crate::test_support::persisted_profile(root.path()).expect("profile");
    let prefs = persisted.preferences.clone().expect("preferences");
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
        let file = AppPaths::resolve(root.path(), "test").pending_file;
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
    snapshot: AgentRuntimeSnapshot,
}

#[async_trait]
impl TestAgentAdapter for SpyAdapter {
    fn kind(&self) -> AgentKind {
        self.kind
    }

    async fn availability(&self) -> AgentAvailability {
        AgentAvailability::available(PathBuf::from("/fake/spy-agent"))
    }

    async fn capabilities(&self, _project: Option<&Path>) -> AgentCapabilities {
        static_capabilities(self.kind)
    }

    async fn start_run(&self, request: AgentRunRequest) -> Result<(), AgentError> {
        self.requests.lock().unwrap().push(request);
        Err(AgentError::new("spy adapter start"))
    }

    async fn list_sessions(
        &self,
        _cwd: &Path,
    ) -> Result<Vec<crate::ports::agent::AgentSessionSummary>, AgentError> {
        Err(AgentError::new("spy adapter list"))
    }

    fn runtime_snapshot(
        &self,
        _project: Option<&Path>,
        _session_id: Option<&str>,
    ) -> AgentRuntimeSnapshot {
        self.snapshot.clone()
    }

    async fn close(&self) -> Result<(), AgentError> {
        self.closes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}
