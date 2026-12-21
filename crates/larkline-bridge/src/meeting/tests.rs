use super::*;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Mutex as StdMutex;

use larkline_core::config::Access;
use larkline_core::{AppPaths, TenantBrand};
use larkline_lark::{Channel, EventsPage, MeetingActivityItem};
use serde_json::json;

use crate::run::BridgeMeetingHost;
use larkline_agent::agent_runner::AgentSpec;

// -----------------------------------------------------------------------
// Fakes: network + bridge seam
// -----------------------------------------------------------------------

#[derive(Default)]
struct FakeApiState {
    joins: VecDeque<RestResult<JoinResult>>,
    pages: HashMap<String, VecDeque<RestResult<EventsPage>>>,
    calls: Vec<(String, Option<String>)>,
    sent: Vec<(String, String)>,
    leaves: Vec<String>,
}

#[derive(Clone, Default)]
struct FakeApi {
    state: Arc<StdMutex<FakeApiState>>,
}

impl FakeApi {
    fn new() -> Self {
        Self::default()
    }

    fn push_join(&self, result: RestResult<JoinResult>) {
        lock(&self.state).joins.push_back(result);
    }

    fn push_page(&self, meeting_id: &str, page: EventsPage) {
        lock(&self.state)
            .pages
            .entry(meeting_id.to_string())
            .or_default()
            .push_back(Ok(page));
    }

    fn push_error(&self, meeting_id: &str, message: &str) {
        lock(&self.state)
            .pages
            .entry(meeting_id.to_string())
            .or_default()
            .push_back(Err(RestError::Message(message.to_string())));
    }

    fn calls(&self) -> Vec<(String, Option<String>)> {
        lock(&self.state).calls.clone()
    }

    fn sent(&self) -> Vec<(String, String)> {
        lock(&self.state).sent.clone()
    }

    fn leaves(&self) -> Vec<String> {
        lock(&self.state).leaves.clone()
    }
}

#[async_trait]
impl MeetingApi for FakeApi {
    async fn join(&self, _meeting_no: &str) -> RestResult<JoinResult> {
        lock(&self.state)
            .joins
            .pop_front()
            .unwrap_or_else(|| Err(RestError::Message("no scripted join".to_string())))
    }

    async fn leave(&self, meeting_id: &str) -> RestResult<()> {
        lock(&self.state).leaves.push(meeting_id.to_string());
        Ok(())
    }

    async fn send_text(&self, meeting_id: &str, text: &str) -> RestResult<()> {
        lock(&self.state)
            .sent
            .push((meeting_id.to_string(), text.to_string()));
        Ok(())
    }

    async fn events(
        &self,
        meeting_id: &str,
        page_size: u32,
        page_token: Option<&str>,
    ) -> RestResult<EventsPage> {
        let mut state = lock(&self.state);
        state
            .calls
            .push((meeting_id.to_string(), page_token.map(str::to_string)));
        assert_eq!(page_size, EVENTS_PAGE_SIZE);
        state
            .pages
            .get_mut(meeting_id)
            .and_then(VecDeque::pop_front)
            .unwrap_or_else(|| Ok(EventsPage::default()))
    }
}

type FakeReply = (String, Option<String>, Option<String>, String);

#[derive(Default)]
struct FakeHost {
    im: StdMutex<Vec<(String, String)>>,
    replies: StdMutex<Vec<FakeReply>>,
    binary: StdMutex<Option<PathBuf>>,
}

impl FakeHost {
    fn set_binary(&self, binary: PathBuf) {
        *lock(&self.binary) = Some(binary);
    }

    fn im(&self) -> Vec<(String, String)> {
        lock(&self.im).clone()
    }

    fn replies(&self) -> Vec<(String, Option<String>, Option<String>, String)> {
        lock(&self.replies).clone()
    }
}

#[async_trait]
impl MeetingHost for FakeHost {
    async fn headless_settings(&self, _scope: &str) -> EffectiveSessionSettings {
        EffectiveSessionSettings {
            project_name: None,
            cwd: std::env::temp_dir(),
            agent: AgentKind::Claude,
            model: None,
            effort: None,
            headless: true,
            notices: Vec::new(),
        }
    }

    async fn start_headless_run(&self, request: AgentRunRequest) -> anyhow::Result<AgentProcess> {
        let binary = lock(&self.binary).clone().unwrap_or_else(|| {
            // A missing binary makes the run fail fast, which is exactly
            // what the delivery-path tests need offline.
            PathBuf::from("/nonexistent/larkline-test-agent")
        });
        let spec = AgentSpec {
            kind: request.kind,
            approvals: request.approvals,
            binary,
            cwd: request.cwd,
            prompt: request.prompt,
            session_id: request.session_id,
            model: request.model,
            effort: request.effort,
            permissions: request.permissions,
            images: request.images,
            bot_open_id: request.bot_open_id,
            bot_name: request.bot_name,
        };
        AgentProcess::spawn(spec).await
    }

    async fn resume_session(&self, _scope: &str, _agent: AgentKind, _cwd: &str) -> Option<String> {
        None
    }

    async fn save_session(&self, _scope: &str, _agent: AgentKind, _session_key: &str, _cwd: &str) {
        // Every fake run fails at spawn, so there is no session id to keep.
    }

    async fn send_im_text(&self, to: &str, text: &str) {
        lock(&self.im).push((to.to_string(), text.to_string()));
    }

    async fn send_im_text_reply(&self, to: &str, target: ImReplyTarget<'_>, text: &str) {
        lock(&self.replies).push((
            to.to_string(),
            target.scope.map(str::to_string),
            target.parent_message_id.map(str::to_string),
            text.to_string(),
        ));
        self.send_im_text(to, text).await;
    }
}

// -----------------------------------------------------------------------
// Helpers
// -----------------------------------------------------------------------

fn join_result(meeting_id: &str, meeting_no: &str) -> JoinResult {
    JoinResult {
        meeting_id: meeting_id.to_string(),
        meeting_no: meeting_no.to_string(),
        topic: Some("周会".to_string()),
    }
}

fn session(config: MeetingConfig) -> MeetingSession {
    MeetingSession::new(MeetingSessionConfig {
        meeting_id: "70001".to_string(),
        meeting_no: "123456789".to_string(),
        topic: Some("周会".to_string()),
        origin_chat_id: None,
        config,
        bot_open_id: None,
        started_at_ms: 0,
    })
}

fn manager(config: MeetingConfig, api: Arc<FakeApi>, host: Arc<FakeHost>) -> Arc<MeetingManager> {
    manager_with_binary(
        config,
        api,
        host,
        // A missing binary makes the run fail fast, which is exactly
        // what the delivery-path tests need offline.
        PathBuf::from("/nonexistent/larkline-test-agent"),
    )
}

fn manager_with_binary(
    config: MeetingConfig,
    api: Arc<FakeApi>,
    host: Arc<FakeHost>,
    binary: PathBuf,
) -> Arc<MeetingManager> {
    host.set_binary(binary);
    Arc::new(MeetingManager::new(
        config,
        AgentSettings {
            permissions: RunPermissions::default(),
            bot_open_id: None,
            bot_name: None,
        },
        api,
        host,
    ))
}

/// Manager with a built-in limiter; returns both so the test can hold or
/// inspect slots.
fn manager_with_limiter(
    config: MeetingConfig,
    api: Arc<FakeApi>,
    host: Arc<FakeHost>,
    binary: PathBuf,
    cap: u32,
) -> (Arc<MeetingManager>, Arc<RunLimiter>) {
    let limiter = Arc::new(RunLimiter::new(cap));
    host.set_binary(binary);
    let manager = Arc::new(
        MeetingManager::new(
            config,
            AgentSettings {
                permissions: RunPermissions::default(),
                bot_open_id: None,
                bot_name: None,
            },
            api,
            host,
        )
        .with_run_limit(Arc::clone(&limiter)),
    );
    (manager, limiter)
}

/// Minimal real bridge, used by the `/stop meeting:<id>` integration test.
fn bridge_with_agent(root: &std::path::Path, binary: PathBuf) -> Arc<crate::run::Bridge> {
    let paths = AppPaths::resolve(root, "test").expect("app paths");
    let profile = ProfileConfig {
        agent_kind: AgentKind::Claude,
        ..ProfileConfig::default()
    };
    Arc::new(
        crate::run::Bridge::new(
            Channel::new("cli_test_app", "secret", TenantBrand::Feishu),
            profile,
            binary,
            root.join("workspace"),
            None,
            None,
            paths,
            None,
        )
        .expect("bridge"),
    )
}

/// Serialize fake-script write + spawn across the test binary; see
/// [`crate::TEST_FAKE_AGENT_LOCK`].
#[cfg(unix)]
async fn fake_agent_lock() -> tokio::sync::MutexGuard<'static, ()> {
    crate::TEST_FAKE_AGENT_LOCK.lock().await
}

#[cfg(unix)]
fn fake_agent(dir: &std::path::Path, sleep_ms: u64) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let path = dir.join("fake-meeting-agent");
    let script = format!(
        "#!/bin/sh\ncat > /dev/null\nsleep {}\nprintf '%s\\n' '{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"sess-meeting\",\"cwd\":\"/work\",\"model\":\"fake\"}}'\nprintf '%s\\n' '{{\"type\":\"assistant\",\"message\":{{\"id\":\"m1\",\"content\":[{{\"type\":\"text\",\"text\":\"meeting done\"}}]}}}}'\nprintf '%s\\n' '{{\"type\":\"result\",\"session_id\":\"sess-meeting\",\"usage\":{{\"input_tokens\":1,\"output_tokens\":1}}}}'\n",
        sleep_ms as f64 / 1000.0
    );
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// Fake agent that blocks until the test creates `release`, after writing
/// `started`; makes the permit-held assertion deterministic.
#[cfg(unix)]
fn blocking_fake_agent(
    dir: &std::path::Path,
    started: &std::path::Path,
    release: &std::path::Path,
) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let path = dir.join("fake-meeting-agent-blocking");
    let script = format!(
        "#!/bin/sh\ncat > /dev/null\ntouch '{}'\nwhile [ ! -f '{}' ]; do sleep 0.01; done\nprintf '%s\\n' '{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"sess-meeting\",\"cwd\":\"/work\",\"model\":\"fake\"}}'\nprintf '%s\\n' '{{\"type\":\"assistant\",\"message\":{{\"id\":\"m1\",\"content\":[{{\"type\":\"text\",\"text\":\"meeting done\"}}]}}}}'\nprintf '%s\\n' '{{\"type\":\"result\",\"session_id\":\"sess-meeting\",\"usage\":{{\"input_tokens\":1,\"output_tokens\":1}}}}'\n",
        started.display(),
        release.display()
    );
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn activity(value: Value) -> MeetingActivityItem {
    serde_json::from_value(value).expect("valid activity item")
}

fn transcript_item(
    event_id: Option<&str>,
    sentence_id: &str,
    text: &str,
    speaker: &str,
) -> MeetingActivityItem {
    activity(json!({
        "event_id": event_id,
        "meeting": {"id": "70001"},
        "activity_event_type": "transcript_received",
        "transcript_received_items": [{
            "sentence_id": sentence_id,
            "text": text,
            "speaker": {"open_id": format!("ou_{speaker}"), "name": speaker},
            "start_time_ms": 1000
        }]
    }))
}

fn chat_item(content: &str, message_type: Option<i64>, from: &str) -> MeetingActivityItem {
    activity(json!({
        "meeting": {"id": "70001"},
        "activity_event_type": "chat_received",
        "chat_received_items": [{
            "content": content,
            "sender": {"open_id": format!("ou_{from}"), "name": from},
            "message_type": message_type
        }]
    }))
}

fn page(items: Vec<MeetingActivityItem>, token: Option<&str>, has_more: bool) -> EventsPage {
    EventsPage {
        events: items,
        page_token: token.map(str::to_string),
        has_more,
    }
}

fn push(event_type: &str, body: Value) -> Value {
    json!({
        "header": {"event_type": event_type, "event_id": "evt_1"},
        "event": body,
    })
}

fn activity_frame(items: Vec<MeetingActivityItem>) -> Value {
    push(
        "vc.bot.meeting_activity_v1",
        json!({ "meeting_activity_items": items }),
    )
}

async fn wait_until(mut condition: impl FnMut() -> bool) {
    for _ in 0..300 {
        if condition() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("condition was not met in time");
}

// -----------------------------------------------------------------------
// Config
// -----------------------------------------------------------------------

#[test]
fn meeting_config_defaults_match_typescript() {
    let config = MeetingConfig::from_value(None);
    assert_eq!(config, MeetingConfig::default());
    assert!(!config.enabled);
    assert!(!config.auto_join_on_invite);
    assert_eq!(config.transcript.keep, 200);
    assert_eq!(config.transcript.stabilize_ms, 0);
    assert_eq!(config.respond_in, RespondIn::Meeting);
    assert_eq!(config.trigger, "@bot");
    assert_eq!(config.poll_interval_ms, 3_000);
    assert!(!config.summary_on_end);
    assert_eq!(config.summary_target, SummaryTarget::Origin);
    assert_eq!(config.bot_open_id, None);
    assert_eq!(config.summary_owner_open_id, None);
}

#[test]
fn meeting_config_reads_extra_keys_and_clamps_numbers() {
    let config = MeetingConfig::from_value(Some(&json!({
        "enabled": true,
        "autoJoinOnInvite": true,
        "transcript": {"keep": 1, "stabilizeMs": 99_999},
        "respondIn": "both",
        "trigger": "  @小助手  ",
        "pollIntervalMs": 10,
        "summaryOnEnd": true,
        "summaryTarget": "owner",
        "botOpenId": "ou_bot",
        "botName": "小助手",
        "summaryOwnerOpenId": "ou_owner"
    })));
    assert!(config.enabled);
    assert!(config.auto_join_on_invite);
    assert_eq!(config.transcript.keep, 10);
    assert_eq!(config.transcript.stabilize_ms, 30_000);
    assert_eq!(config.respond_in, RespondIn::Both);
    assert_eq!(config.trigger, "@小助手");
    assert_eq!(config.poll_interval_ms, 1_000);
    assert!(config.summary_on_end);
    assert_eq!(config.summary_target, SummaryTarget::Owner);
    assert_eq!(config.bot_open_id.as_deref(), Some("ou_bot"));
    assert_eq!(config.bot_name.as_deref(), Some("小助手"));
    assert_eq!(config.summary_owner_open_id.as_deref(), Some("ou_owner"));

    let clamped = MeetingConfig::from_value(Some(&json!({
        "transcript": {"keep": 99_999, "stabilizeMs": -1},
        "pollIntervalMs": 999_999,
        "respondIn": "telepathy",
        "trigger": "   "
    })));
    assert_eq!(clamped.transcript.keep, 2_000);
    assert_eq!(clamped.transcript.stabilize_ms, 0);
    assert_eq!(clamped.poll_interval_ms, 60_000);
    assert_eq!(clamped.respond_in, RespondIn::Meeting);
    assert_eq!(clamped.trigger, "@bot");
}

#[test]
fn meeting_config_is_read_from_profile_extra() {
    let mut profile = ProfileConfig::default();
    assert!(!meeting_enabled(&profile));

    profile.extra.insert(
        MEETING_CONFIG_KEY.to_string(),
        json!({"enabled": true, "trigger": "@小助手"}),
    );
    let config = config_from_profile(&profile);
    assert!(config.enabled);
    assert_eq!(config.trigger, "@小助手");
    assert!(meeting_enabled(&profile));

    // A non-object `meeting` value falls back to the defaults.
    profile
        .extra
        .insert(MEETING_CONFIG_KEY.to_string(), json!("yes"));
    assert!(!meeting_enabled(&profile));
}

#[test]
fn admin_gate_matches_the_typescript_command_policy() {
    let mut profile = ProfileConfig::default();
    // Default profile: empty admin and allowlist lists -> fail closed.
    assert!(!can_run_meeting_command(&profile, "ou_1"));

    profile.access = Some(Access {
        admins: vec!["ou_admin".to_string()],
        allowed_users: vec!["ou_user".to_string()],
        ..Access::default()
    });
    assert!(can_run_meeting_command(&profile, "ou_admin"));
    assert!(!can_run_meeting_command(&profile, "ou_user"));

    profile.access = Some(Access {
        allowed_users: vec!["ou_user".to_string()],
        ..Access::default()
    });
    assert!(can_run_meeting_command(&profile, "ou_user"));
    assert!(!can_run_meeting_command(&profile, "ou_other"));
}

// -----------------------------------------------------------------------
// Event unpacking
// -----------------------------------------------------------------------

#[test]
fn unpack_activity_normalizes_every_supported_event() {
    let transcript = activity(json!({
        "activity_event_type": "transcript_received",
        "transcript_received_items": [
            {
                "sentence_id": "s1",
                "text": "大家好",
                "speaker": {"open_id": "ou_bot", "name": "小助手"},
                "start_time_ms": "1000",
                "end_time_ms": 2000,
                "language": "zh"
            },
            {
                "sentence_id": 7,
                "content": "第二句",
                "user": {"user_id": "u2", "user_name": "张三"}
            }
        ]
    }));
    let events = unpack_activity(&transcript, Some("ou_bot"));
    assert_eq!(events.len(), 2);
    let MeetingEvent::Transcript(first) = &events[0] else {
        panic!("expected a transcript event");
    };
    assert!(first.self_echo);
    assert_eq!(first.text, "大家好");
    assert_eq!(first.start_ms, Some(1000));
    assert_eq!(first.end_ms, Some(2000));
    assert_eq!(first.language.as_deref(), Some("zh"));
    let MeetingEvent::Transcript(second) = &events[1] else {
        panic!("expected a transcript event");
    };
    assert_eq!(second.sentence_id, "7");
    assert!(!second.self_echo);
    assert_eq!(second.speaker.name.as_deref(), Some("张三"));

    // The payload container is accepted for every type.
    let chat = activity(json!({
        "event_type": "chat_received",
        "payload": {"chat_received_items": [{
            "content": "hi",
            "sender": {"open_id": "ou_u", "name": "李四"},
            "message_type": "3"
        }]}
    }));
    let events = unpack_activity(&chat, None);
    let MeetingEvent::Chat(chat) = &events[0] else {
        panic!("expected a chat event");
    };
    assert_eq!(chat.content, "hi");
    assert_eq!(chat.message_type, Some(3));
    assert_eq!(chat.from.name.as_deref(), Some("李四"));

    let participant = activity(json!({
        "activity_event_type": "participant_left",
        "participant_left_items": [{
            "user": {"open_id": "ou_x", "name": "王五"},
            "leave_reason": "left"
        }]
    }));
    let MeetingEvent::Participant(participant) = &unpack_activity(&participant, None)[0] else {
        panic!("expected a participant event");
    };
    assert_eq!(participant.action, ParticipantAction::Left);
    assert_eq!(participant.user.name.as_deref(), Some("王五"));
    assert_eq!(participant.leave_reason.as_deref(), Some("left"));

    let share = activity(json!({
        "activity_event_type": "magic_share_started",
        "magic_share_started_items": [{"url": "https://example.test/doc", "title": "设计稿"}]
    }));
    let MeetingEvent::Share(share) = &unpack_activity(&share, None)[0] else {
        panic!("expected a share event");
    };
    assert_eq!(share.action, ShareAction::Started);
    assert_eq!(share.title.as_deref(), Some("设计稿"));

    let unknown = activity(json!({
        "activity_event_type": "not_a_meeting_event",
        "not_a_meeting_event_items": [{"x": 1}]
    }));
    assert!(unpack_activity(&unknown, None).is_empty());
}

// -----------------------------------------------------------------------
// Session state: dedupe, transcript stabilization, poll schedule
// -----------------------------------------------------------------------

#[test]
fn session_dedupes_event_ids_and_content_keys() {
    let mut session = session(MeetingConfig::default());
    let item = transcript_item(Some("e1"), "s1", "你好", "Alice");

    let first = session.ingest(&item, 0);
    assert!(!first.duplicate);
    assert_eq!(first.events.len(), 1);
    let again = session.ingest(&item, 0);
    assert!(again.duplicate);
    assert!(again.events.is_empty());

    // No event_id: the content-derived key still collapses a replay.
    let no_id = chat_item("晚上好", None, "Bob");
    assert!(!session.ingest(&no_id, 0).duplicate);
    assert!(session.ingest(&no_id, 0).duplicate);

    let status = session.status();
    assert_eq!(status.ingested, 2);
    assert_eq!(status.transcript_lines, 1);
    assert_eq!(status.event_counts.get("transcript_received"), Some(&1));
    assert_eq!(status.event_counts.get("chat_received"), Some(&1));

    // An item that yields no event is still counted, marked with `?`.
    let unparsed = activity(json!({"activity_event_type": "magic_share_started"}));
    let report = session.ingest(&unparsed, 0);
    assert_eq!(report.unparsed_kind.as_deref(), Some("magic_share_started"));
    assert_eq!(
        session.status().event_counts.get("?magic_share_started"),
        Some(&1)
    );
}

#[test]
fn transcript_debounce_replaces_the_sentence_in_place() {
    let mut config = MeetingConfig::default();
    config.transcript.stabilize_ms = 500;
    config.transcript.keep = 2;
    let mut session = session(config);

    let report = session.ingest(&transcript_item(Some("e1"), "s1", "你", "Alice"), 0);
    assert!(
        report.events.is_empty(),
        "debounced lines are not emitted yet"
    );
    assert!(session.flush_due_transcripts(499).is_empty());
    let committed = session.flush_due_transcripts(500);
    assert_eq!(committed.len(), 1);
    assert_eq!(committed[0].text, "你");
    assert_eq!(session.recent_transcript(None), vec!["Alice: 你"]);

    let report = session.ingest(&transcript_item(Some("e2"), "s1", "你好", "Alice"), 600);
    assert!(report.events.is_empty());
    assert_eq!(session.next_transcript_deadline_ms(), Some(1100));
    session.flush_due_transcripts(1100);
    assert_eq!(session.recent_transcript(None), vec!["Alice: 你好"]);

    // Same text again (new event id): an exact repeat is not rescheduled.
    let report = session.ingest(&transcript_item(Some("e3"), "s1", "你好", "Alice"), 1200);
    assert!(report.events.is_empty());
    assert_eq!(session.pending_transcripts(), 0);

    // The keep window drops the oldest committed sentence.
    session.ingest(&transcript_item(Some("e4"), "s2", "第二句", "Bob"), 2000);
    session.ingest(&transcript_item(Some("e5"), "s3", "第三句", "Carol"), 2000);
    session.flush_due_transcripts(2500);
    assert_eq!(session.transcript_len(), 2);
    assert_eq!(
        session.recent_transcript(None),
        vec!["Bob: 第二句", "Carol: 第三句"]
    );
}

#[test]
fn self_echo_transcripts_are_dropped() {
    let mut session = MeetingSession::new(MeetingSessionConfig {
        meeting_id: "70001".to_string(),
        meeting_no: "123456789".to_string(),
        topic: None,
        origin_chat_id: None,
        config: MeetingConfig::default(),
        bot_open_id: Some("ou_bot".to_string()),
        started_at_ms: 0,
    });
    let echo = transcript_item(Some("e1"), "s1", "这是我自己说的", "bot");
    let report = session.ingest(&echo, 0);
    assert!(report.events.is_empty());
    assert_eq!(session.transcript_len(), 0);

    let other = transcript_item(Some("e2"), "s2", "别人说的", "Alice");
    assert_eq!(session.ingest(&other, 0).events.len(), 1);
    assert_eq!(session.transcript_len(), 1);
}

#[test]
fn poll_schedule_backs_off_and_caps_like_the_typescript_timer() {
    let mut schedule = PollSchedule::new();
    assert_eq!(schedule.delay_ms(3_000), 3_000);
    schedule.on_page(0, false);
    assert_eq!(schedule.idle_rounds(), 1);
    assert_eq!(schedule.delay_ms(3_000), 6_000);
    schedule.on_page(0, false);
    assert_eq!(schedule.delay_ms(3_000), 10_000);
    schedule.on_page(0, false);
    assert_eq!(schedule.delay_ms(3_000), 10_000);
    schedule.on_page(2, false);
    assert_eq!(schedule.idle_rounds(), 0);
    assert_eq!(schedule.delay_ms(3_000), 3_000);
    schedule.on_page(0, true);
    assert_eq!(schedule.idle_rounds(), -1);
    assert_eq!(schedule.delay_ms(3_000), 0);

    let mut errors = PollSchedule::new();
    errors.on_error();
    assert_eq!(errors.delay_ms(3_000), 6_000);
}

#[test]
fn session_cursor_schedule_and_push_handoff() {
    let mut session = session(MeetingConfig::default());
    assert!(session.poll_due(0));
    session.note_page(1_000, Some("tok2".to_string()), 0, false);
    assert_eq!(session.cursor(), Some("tok2"));
    assert!(!session.poll_due(6_999));
    assert!(session.poll_due(7_000));

    session.note_page(8_000, None, 2, false);
    assert_eq!(session.cursor(), Some("tok2"));
    assert_eq!(session.next_poll_at_ms(), Some(11_000));

    assert!(session.mark_push_active());
    assert!(!session.mark_push_active());
    assert!(!session.poll_due(20_000));
    assert_eq!(session.next_poll_at_ms(), None);

    session.mark_ended();
    assert!(session.is_ended());
}

// -----------------------------------------------------------------------
// Manager: polling, dedupe and push routing (offline)
// -----------------------------------------------------------------------

#[tokio::test]
async fn poller_pages_with_a_cursor_and_collapses_push_overlap() {
    let api = Arc::new(FakeApi::new());
    api.push_join(Ok(join_result("70001", "123456789")));
    api.push_page(
        "70001",
        page(
            vec![
                transcript_item(Some("e1"), "s1", "第一句", "Alice"),
                chat_item("随便聊聊", None, "Bob"),
            ],
            Some("tok2"),
            false,
        ),
    );
    api.push_page(
        "70001",
        page(
            vec![transcript_item(Some("e3"), "s2", "第二句", "Alice")],
            Some("tok3"),
            false,
        ),
    );
    let host = Arc::new(FakeHost::default());
    let manager = manager(MeetingConfig::default(), Arc::clone(&api), host);

    manager
        .join("123456789", Some("oc_origin"))
        .await
        .expect("scripted join");
    let events = manager.poll_session_once("70001").await;
    assert_eq!(events.len(), 2);
    assert_eq!(
        api.calls(),
        vec![("70001".to_string(), None)],
        "first poll has no cursor"
    );
    assert_eq!(
        manager
            .snapshot("70001")
            .expect("session")
            .recent_transcript(None),
        vec!["Alice: 第一句"]
    );
    assert_eq!(manager.statuses()[0].ingested, 2);

    let events = manager.poll_session_once("70001").await;
    assert_eq!(events.len(), 1);
    assert_eq!(
        api.calls(),
        vec![
            ("70001".to_string(), None),
            ("70001".to_string(), Some("tok2".to_string()))
        ],
        "the cursor is threaded into the next page request"
    );
    assert_eq!(manager.statuses()[0].ingested, 3);
    assert_eq!(
        manager
            .snapshot("70001")
            .expect("session")
            .recent_transcript(None),
        vec!["Alice: 第一句", "Alice: 第二句"]
    );

    // The same three items arrive again over push: every one is a
    // duplicate, so nothing is ingested twice and no run sees them.
    let frame = activity_frame(vec![
        transcript_item(Some("e1"), "s1", "第一句", "Alice"),
        chat_item("随便聊聊", None, "Bob"),
        transcript_item(Some("e3"), "s2", "第二句", "Alice"),
    ]);
    assert!(manager.handle_push(&frame));
    assert_eq!(manager.statuses()[0].ingested, 3);
    assert_eq!(manager.statuses()[0].transcript_lines, 2);
    assert_eq!(manager.push_health().received, 1);
    assert_eq!(
        manager.snapshot("70001").expect("session").source,
        MeetingEventSource::Push
    );

    // Push is now the primary lane, so polling stops for this meeting.
    assert!(manager.poll_session_once("70001").await.is_empty());
    assert_eq!(api.calls().len(), 2);
}

#[tokio::test]
async fn push_only_meetings_wake_for_debounced_transcripts() {
    let mut config = MeetingConfig::default();
    config.transcript.stabilize_ms = 1_000;
    let api = Arc::new(FakeApi::new());
    api.push_join(Ok(join_result("70001", "123456789")));
    let manager = manager(config, Arc::clone(&api), Arc::new(FakeHost::default()));
    manager
        .join("123456789", None)
        .await
        .expect("scripted join");

    let wake = manager.wake.notified();
    tokio::pin!(wake);
    assert!(manager.handle_push(&activity_frame(vec![transcript_item(
        Some("e1"),
        "s1",
        "hello",
        "Alice"
    )])));
    assert_eq!(
        manager.snapshot("70001").expect("session").source,
        MeetingEventSource::Push
    );
    let wait = manager.next_wakeup().expect("debounce deadline");
    assert!(wait <= Duration::from_millis(1_000));
    assert!(
        tokio::time::timeout(Duration::from_millis(50), wake)
            .await
            .is_ok(),
        "a push must wake the loop so the debounced line is committed"
    );
}

#[tokio::test]
async fn poll_errors_back_off_without_dropping_the_session() {
    let api = Arc::new(FakeApi::new());
    api.push_join(Ok(join_result("70001", "123456789")));
    api.push_error("70001", "network down");
    let manager = manager(
        MeetingConfig::default(),
        Arc::clone(&api),
        Arc::new(FakeHost::default()),
    );

    manager
        .join("123456789", None)
        .await
        .expect("scripted join");
    assert!(manager.poll_session_once("70001").await.is_empty());
    assert_eq!(manager.statuses().len(), 1);
    assert_eq!(manager.statuses()[0].ingested, 0);
    assert!(manager.next_wakeup().is_some(), "the poller keeps retrying");
}

#[tokio::test]
async fn chat_trigger_runs_the_agent_with_the_transcript_context() {
    let api = Arc::new(FakeApi::new());
    api.push_join(Ok(join_result("70001", "123456789")));
    let host = Arc::new(FakeHost::default());
    let manager = manager(
        MeetingConfig::default(),
        Arc::clone(&api),
        Arc::clone(&host),
    );
    manager
        .join("123456789", Some("oc_origin"))
        .await
        .expect("scripted join");

    // A message that is not addressed to the bot never starts a run.
    assert!(manager.handle_push(&activity_frame(vec![chat_item("随便聊聊", None, "Alice")])));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(api.sent().is_empty());
    assert!(manager.snapshot("70001").expect("session").ended.eq(&false));

    // A stop word with no live run answers in-meeting.
    assert!(manager.handle_push(&activity_frame(vec![chat_item("@bot stop", None, "Alice")])));
    wait_until(|| !api.sent().is_empty()).await;
    assert!(api.sent()[0].1.contains("当前没有正在执行的任务"));

    // A trigger with a question spawns a run; the missing agent binary
    // fails fast, and the failure is delivered where the ask happened.
    let before = api.sent().len();
    assert!(manager.handle_push(&activity_frame(vec![chat_item(
        "@bot, 我们决定用哪个方案？",
        None,
        "Alice"
    )])));
    wait_until(|| api.sent().len() > before).await;
    let (meeting_id, text) = api.sent().last().cloned().expect("reply");
    assert_eq!(meeting_id, "70001");
    assert!(
        text.contains("无法启动 agent"),
        "expected a spawn failure, got {text:?}"
    );
}

#[tokio::test]
async fn end_of_meeting_summary_falls_back_to_the_origin_chat() {
    let config = MeetingConfig {
        summary_on_end: true,
        summary_target: SummaryTarget::Owner,
        ..MeetingConfig::default()
    };
    let api = Arc::new(FakeApi::new());
    api.push_join(Ok(join_result("70001", "123456789")));
    let host = Arc::new(FakeHost::default());
    let manager = manager(config, Arc::clone(&api), Arc::clone(&host));
    manager
        .join("123456789", Some("oc_origin"))
        .await
        .expect("scripted join");

    assert!(manager.handle_push(&activity_frame(vec![transcript_item(
        Some("e1"),
        "s1",
        "我们决定用方案 A",
        "Alice"
    )])));
    assert!(manager.end_meeting("70001").is_some());
    assert!(manager.snapshot("70001").is_none());

    wait_until(|| !host.im().is_empty()).await;
    let (to, text) = &host.im()[0];
    assert_eq!(to, "oc_origin");
    assert!(text.starts_with("**会议纪要 · 周会**"), "got {text:?}");
    assert!(text.contains("无法启动 agent"));
}

#[tokio::test]
async fn summary_is_skipped_when_disabled_or_without_a_target() {
    let api = Arc::new(FakeApi::new());
    api.push_join(Ok(join_result("70001", "123456789")));
    let host = Arc::new(FakeHost::default());
    let disabled = manager(
        MeetingConfig::default(),
        Arc::clone(&api),
        Arc::clone(&host),
    );
    disabled
        .join("123456789", None)
        .await
        .expect("scripted join");
    assert!(disabled.handle_push(&activity_frame(vec![transcript_item(
        Some("e1"),
        "s1",
        "内容",
        "Alice"
    )])));
    disabled.end_meeting("70001");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(host.im().is_empty());

    // Enabled, but neither an origin chat (joined without one) nor an
    // owner DM is configured, so there is nowhere to send the summary.
    let config = MeetingConfig {
        summary_on_end: true,
        summary_target: SummaryTarget::Owner,
        ..MeetingConfig::default()
    };
    let api = Arc::new(FakeApi::new());
    api.push_join(Ok(join_result("70001", "123456789")));
    let host = Arc::new(FakeHost::default());
    let targetless = manager(config, Arc::clone(&api), Arc::clone(&host));
    targetless
        .join("123456789", None)
        .await
        .expect("scripted join");
    assert!(targetless.handle_push(&activity_frame(vec![transcript_item(
        Some("e1"),
        "s1",
        "内容",
        "Alice"
    )])));
    targetless.end_meeting("70001");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(host.im().is_empty());
}

// -----------------------------------------------------------------------
// Trigger matching, prompt building, targets
// -----------------------------------------------------------------------

#[test]
fn trigger_matching_accepts_the_configured_prefix_and_bot_name() {
    let prefixes = trigger_prefixes("@bot", Some("小助手"));
    assert_eq!(prefixes, vec!["@bot".to_string(), "@小助手".to_string()]);
    assert_eq!(
        match_trigger("@bot, 你好", &prefixes).as_deref(),
        Some("你好")
    );
    assert_eq!(
        match_trigger("  @小助手：总结一下  ", &prefixes).as_deref(),
        Some("总结一下")
    );
    assert_eq!(match_trigger("@BOT  hi", &prefixes).as_deref(), Some("hi"));
    assert_eq!(match_trigger("@bot", &prefixes).as_deref(), Some(""));
    assert_eq!(match_trigger("hello", &prefixes), None);
    assert_eq!(trigger_prefixes("", None), Vec::<String>::new());
    assert_eq!(
        trigger_prefixes("@bot", Some("bot")),
        vec!["@bot".to_string()],
        "the `@<botName>` form is de-duplicated against the configured prefix"
    );
}

#[test]
fn meeting_prompt_orders_context_then_question() {
    let prompt = build_meeting_prompt(
        "方案 A 还是 B？",
        &["Alice: 用 A".to_string()],
        Some("周会"),
        Some("Alice"),
    );
    assert!(prompt.starts_with("你正在参加一场飞书视频会议"));
    assert!(prompt.contains("会议主题：周会"));
    assert!(prompt.contains("Alice: 用 A"));
    assert!(prompt.contains("参会人「Alice」在会中向你提问："));
    assert!(prompt.contains("方案 A 还是 B？"));
    assert!(!prompt.contains("（暂无字幕）"));

    let empty = build_meeting_prompt("hi", &[], None, None);
    assert!(empty.contains("（暂无字幕）"));
    assert!(empty.contains("收到的请求："));
}

#[test]
fn summary_targets_prefer_the_configured_lane_and_fall_back() {
    let origin = Some("oc_origin");
    let owner = Some("ou_owner");

    let target = resolve_summary_target(SummaryTarget::Origin, origin, owner).expect("target");
    assert_eq!(target.to, "oc_origin");
    assert_eq!(target.kind, SummaryTarget::Origin);
    assert!(!target.fell_back);

    let target = resolve_summary_target(SummaryTarget::Owner, origin, owner).expect("target");
    assert_eq!(target.to, "ou_owner");
    assert_eq!(target.kind, SummaryTarget::Owner);
    assert!(!target.fell_back);

    let target = resolve_summary_target(SummaryTarget::Owner, origin, None).expect("target");
    assert_eq!(target.to, "oc_origin");
    assert_eq!(target.kind, SummaryTarget::Origin);
    assert!(target.fell_back);

    assert!(resolve_summary_target(SummaryTarget::Origin, None, None).is_none());
}

// -----------------------------------------------------------------------
// Push parsing and preflight hints
// -----------------------------------------------------------------------

#[test]
fn meeting_push_frames_are_parsed() {
    let invited = push(
        "vc.bot.meeting_invited_v1",
        json!({"meeting": {"meeting_no": "123456789"}, "operator": {"open_id": "ou_inv"}}),
    );
    assert_eq!(
        parse_meeting_push(&invited),
        Some(MeetingPush::Invited {
            meeting_no: "123456789".to_string(),
            inviter_id: Some("ou_inv".to_string()),
        })
    );

    let ended = push(
        "vc.bot.meeting_ended_v1",
        json!({"meeting": {"id": "70001"}}),
    );
    assert_eq!(
        parse_meeting_push(&ended),
        Some(MeetingPush::Ended {
            meeting_id: "70001".to_string()
        })
    );

    let items = vec![transcript_item(Some("e1"), "s1", "hi", "Alice")];
    match parse_meeting_push(&activity_frame(items.clone())) {
        Some(MeetingPush::Activity(parsed)) => assert_eq!(parsed, items),
        other => panic!("unexpected push: {other:?}"),
    }

    assert!(parse_meeting_push(&push("im.message.receive_v1", json!({}))).is_none());
    assert_eq!(
        push_event_type(&json!({"event_type": "vc.bot.meeting_ended_v1"})),
        Some("vc.bot.meeting_ended_v1")
    );
}

#[test]
fn preflight_and_error_hints_are_actionable() {
    assert!(
        describe_meeting_error(&RestError::Api {
            code: 20_017,
            message: "ErrNotInGray".to_string()
        })
        .contains("内测")
    );
    assert!(
        describe_meeting_error(&RestError::Api {
            code: 99_991_672,
            message: "no permission: vc:meeting.message:write".to_string()
        })
        .contains("vc:meeting.bot.join:write")
    );
    assert_eq!(
        describe_meeting_error(&RestError::Message("boom".to_string())),
        "boom"
    );

    assert_eq!(
        classify_preflight(&json!({"ok": true})).status,
        MeetingPreflightStatus::Ok
    );
    let beta = classify_preflight(&json!({
        "error": {"code": 20017, "message": "ErrNotInGray"}
    }));
    assert_eq!(beta.status, MeetingPreflightStatus::NotInBeta);
    assert_eq!(beta.beta_chat_url.as_deref(), Some(MEETING_BETA_CHAT_URL));

    let scopes = classify_preflight(&json!({
        "error": {
            "code": 99991672,
            "console_url": "https://open.feishu.cn/scope",
            "missing_scopes": ["vc:meeting.bot.join:write"]
        }
    }));
    assert_eq!(scopes.status, MeetingPreflightStatus::ScopeMissing);
    assert_eq!(
        scopes.missing_scopes,
        vec!["vc:meeting.bot.join:write".to_string()]
    );
    assert_eq!(
        scopes.console_url.as_deref(),
        Some("https://open.feishu.cn/scope")
    );

    assert_eq!(
        classify_preflight(&json!({"error": {"code": 1, "message": "boom"}})).status,
        MeetingPreflightStatus::Unknown
    );
    assert_eq!(MEETING_REQUIRED_EVENTS.len(), 3);
    assert_eq!(MEETING_REQUIRED_SCOPES.len(), 3);
}

// -----------------------------------------------------------------------
// Command surface
// -----------------------------------------------------------------------

#[tokio::test]
async fn meeting_commands_join_status_ask_and_leave() {
    let api = Arc::new(FakeApi::new());
    api.push_join(Ok(join_result("70001", "123456789")));
    api.push_join(Ok(join_result("70002", "123456788")));
    let host = Arc::new(FakeHost::default());
    let manager = manager(
        MeetingConfig::default(),
        Arc::clone(&api),
        Arc::clone(&host),
    );

    let usage = manager
        .handle_command("join 123", "ou_admin", "oc_origin")
        .await;
    assert!(usage.contains("用法"));

    let joined = manager
        .handle_command("join 123456789", "ou_admin", "oc_origin")
        .await;
    assert!(joined.contains("已入会"), "got {joined:?}");
    assert!(joined.contains("123456789"));

    let second = manager
        .join("123456789", Some("oc_origin"))
        .await
        .expect("already joined");
    assert!(second.already_joined);

    let status = manager.handle_command("", "ou_admin", "oc_origin").await;
    assert!(status.contains("正在跟 1 场会议"), "got {status:?}");
    assert!(status.contains("来源 轮询"));

    let transcript = manager
        .handle_command("transcript", "ou_admin", "oc_origin")
        .await;
    assert!(transcript.contains("字幕缓冲为空"));

    assert!(manager.handle_push(&activity_frame(vec![transcript_item(
        Some("e1"),
        "s1",
        "我们决定用方案 A",
        "Alice"
    )])));
    let transcript = manager
        .handle_command("transcript", "ou_admin", "oc_origin")
        .await;
    assert!(
        transcript.contains("Alice: 我们决定用方案 A"),
        "got {transcript:?}"
    );
    assert!(transcript.contains("```"));

    let answer = manager
        .handle_command("ask 现在开会了吗", "ou_admin", "oc_origin")
        .await;
    assert!(answer.contains("无法启动 agent"), "got {answer:?}");
    assert!(
        host.im()
            .iter()
            .any(|(to, text)| to == "oc_origin" && text == "正在思考…"),
        "the command acknowledges before the slow run"
    );

    let joined = manager
        .handle_command("join 123 456 788", "ou_admin", "oc_origin")
        .await;
    assert!(joined.contains("已入会"), "got {joined:?}");

    let ambiguous = manager
        .handle_command("leave", "ou_admin", "oc_origin")
        .await;
    assert!(ambiguous.contains("请指定会议号"), "got {ambiguous:?}");

    let left = manager
        .handle_command("leave 123456789", "ou_admin", "oc_origin")
        .await;
    assert!(left.contains("已离会"));
    assert_eq!(api.leaves(), vec!["70001".to_string()]);

    let left = manager
        .handle_command("leave", "ou_admin", "oc_origin")
        .await;
    assert!(left.contains("已离会"));
    assert_eq!(api.leaves(), vec!["70001".to_string(), "70002".to_string()]);

    let empty = manager.handle_command("", "ou_admin", "oc_origin").await;
    assert!(empty.contains("当前没有在跟的会议"));

    let unknown = manager
        .handle_command("nope", "ou_admin", "oc_origin")
        .await;
    assert!(unknown.contains("/meeting ask"));
}

#[tokio::test]
async fn stop_interrupts_a_live_run_and_busy_asks_are_refused() {
    let api = Arc::new(FakeApi::new());
    api.push_join(Ok(join_result("70001", "123456789")));
    let manager = manager(
        MeetingConfig::default(),
        Arc::clone(&api),
        Arc::new(FakeHost::default()),
    );
    manager
        .join("123456789", Some("oc_origin"))
        .await
        .expect("scripted join");

    // Simulate an in-flight answer run that never finishes.
    let handle = tokio::spawn(std::future::pending::<()>());
    lock(&manager.runs).insert(
        meeting_scope_id("70001"),
        ActiveMeetingRun { id: 1, handle },
    );

    let busy = manager
        .handle_command("ask 还有多久", "ou_admin", "oc_origin")
        .await;
    assert!(busy.contains("上一个任务还在执行"), "got {busy:?}");
    assert!(busy.contains("@bot stop"), "the hint quotes the trigger");

    let stopped = manager
        .handle_command("stop", "ou_admin", "oc_origin")
        .await;
    assert!(stopped.contains("已中断该会议的当前任务"));
    let again = manager
        .handle_command("stop", "ou_admin", "oc_origin")
        .await;
    assert!(again.contains("当前没有正在执行的任务"));
}

#[tokio::test]
async fn im_only_answers_go_to_the_origin_chat() {
    let config = MeetingConfig {
        respond_in: RespondIn::Im,
        ..MeetingConfig::default()
    };
    let api = Arc::new(FakeApi::new());
    api.push_join(Ok(join_result("70001", "123456789")));
    let host = Arc::new(FakeHost::default());
    let manager = manager(config, Arc::clone(&api), Arc::clone(&host));
    manager
        .join("123456789", Some("oc_origin"))
        .await
        .expect("scripted join");

    assert!(manager.handle_push(&activity_frame(vec![chat_item(
        "@bot 方案 A 的风险是什么？",
        None,
        "Alice"
    )])));
    wait_until(|| !host.im().is_empty()).await;
    let (to, text) = &host.im()[0];
    assert_eq!(to, "oc_origin");
    assert!(text.contains("无法启动 agent"));
    assert!(
        api.sent().is_empty(),
        "respondIn=im must not post into the meeting"
    );
}

#[tokio::test]
async fn invitation_push_auto_joins_when_configured() {
    let config = MeetingConfig {
        auto_join_on_invite: true,
        ..MeetingConfig::default()
    };
    let api = Arc::new(FakeApi::new());
    api.push_join(Ok(join_result("70001", "123456789")));
    let manager = manager(config, Arc::clone(&api), Arc::new(FakeHost::default()));

    assert!(manager.handle_push(&push(
        "vc.bot.meeting_invited_v1",
        json!({"meeting": {"meeting_no": "123456789"}, "operator": {"open_id": "ou_inv"}})
    )));
    wait_until(|| manager.statuses().len() == 1).await;
    assert_eq!(manager.push_health().received, 1);
    let session = manager.snapshot("70001").expect("auto-joined session");
    assert_eq!(session.meeting_no, "123456789");
    assert_eq!(
        session.origin_chat_id, None,
        "a push join has no origin chat"
    );
}

#[tokio::test]
async fn join_failure_surfaces_the_not_in_gray_hint() {
    let api = Arc::new(FakeApi::new());
    api.push_join(Err(RestError::Api {
        code: 20_017,
        message: "ErrNotInGray".to_string(),
    }));
    let manager = manager(
        MeetingConfig::default(),
        Arc::clone(&api),
        Arc::new(FakeHost::default()),
    );
    let reply = manager
        .handle_command("join 123456789", "ou_admin", "oc_origin")
        .await;
    assert!(reply.starts_with("入会失败："), "got {reply:?}");
    assert!(reply.contains("内测"));
}

#[test]
fn scope_ids_are_meeting_scoped() {
    assert_eq!(meeting_scope_id("70001"), "meeting:70001");
    assert_eq!(
        format_summary("周会", "纪要"),
        "**会议纪要 · 周会**\n\n纪要"
    );
}

// ---- global run limiter ---------------------------------------------

#[cfg(unix)]
#[tokio::test]
async fn meeting_run_holds_a_global_slot_for_the_whole_fake_run() {
    let _agent_lock = fake_agent_lock().await;
    let root = tempfile::tempdir().unwrap();
    let started = root.path().join("meeting-started");
    let release = root.path().join("meeting-release");
    let api = Arc::new(FakeApi::new());
    let host = Arc::new(FakeHost::default());
    let (manager, limiter) = manager_with_limiter(
        MeetingConfig::default(),
        api,
        host,
        blocking_fake_agent(root.path(), &started, &release),
        1,
    );
    let scope = meeting_scope_id("70001");

    let task = {
        let manager = Arc::clone(&manager);
        let scope = scope.clone();
        tokio::spawn(async move { manager.run_agent(&scope, "hi".to_string()).await })
    };

    for _ in 0..400 {
        if started.exists() || task.is_finished() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    if task.is_finished() && !started.exists() {
        let answer = task.await.expect("meeting task");
        panic!("the meeting run ended before the fake agent started: {answer}");
    }
    assert!(started.exists(), "the fake agent must start");
    assert_eq!(limiter.active(), 1);
    assert!(
        limiter.try_acquire().is_none(),
        "a live meeting run must consume the global cap"
    );

    std::fs::write(&release, "go").unwrap();
    let answer = tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .expect("fake meeting run finished")
        .expect("meeting task");
    assert_eq!(answer, "meeting done");
    assert_eq!(limiter.active(), 0);
    assert!(limiter.try_acquire().is_some());
}

#[cfg(unix)]
#[tokio::test]
async fn meeting_run_releases_its_slot_when_the_agent_cannot_start() {
    let api = Arc::new(FakeApi::new());
    let host = Arc::new(FakeHost::default());
    let (manager, limiter) = manager_with_limiter(
        MeetingConfig::default(),
        api,
        host,
        PathBuf::from("/nonexistent/meeting-agent"),
        1,
    );
    let answer = manager
        .run_agent_with_wait(
            &meeting_scope_id("70001"),
            "hi".to_string(),
            Duration::from_millis(100),
        )
        .await;
    assert!(answer.contains("无法启动 agent"), "{answer}");
    assert_eq!(limiter.active(), 0);
    assert!(limiter.try_acquire().is_some());
}

#[cfg(unix)]
#[tokio::test]
async fn meeting_run_times_out_with_a_user_visible_slot_message() {
    let _agent_lock = fake_agent_lock().await;
    let root = tempfile::tempdir().unwrap();
    let api = Arc::new(FakeApi::new());
    let host = Arc::new(FakeHost::default());
    let (manager, limiter) = manager_with_limiter(
        MeetingConfig::default(),
        api,
        host,
        fake_agent(root.path(), 0),
        1,
    );
    let held = limiter.try_acquire().expect("only slot");

    let answer = manager
        .run_agent_with_wait(
            &meeting_scope_id("70001"),
            "hi".to_string(),
            Duration::from_millis(25),
        )
        .await;
    assert_eq!(answer, RUN_SLOT_TIMEOUT_REPLY);
    assert_eq!(limiter.active(), 1, "the held slot is untouched");

    drop(held);
    assert_eq!(limiter.active(), 0);
}
#[cfg(unix)]
#[tokio::test]
async fn bridge_stop_aborts_a_meeting_run_and_releases_the_slot() {
    let _agent_lock = fake_agent_lock().await;
    let root = tempfile::tempdir().unwrap();
    let started = root.path().join("meeting-stop-started");
    let release = root.path().join("meeting-stop-release");
    let bridge = bridge_with_agent(
        root.path(),
        blocking_fake_agent(root.path(), &started, &release),
    );
    let host: Arc<dyn MeetingHost> = Arc::new(BridgeMeetingHost {
        bridge: Arc::downgrade(&bridge),
    });
    let api = Arc::new(FakeApi::new());
    api.push_join(Ok(join_result("70001", "123456789")));
    let manager = Arc::new(
        MeetingManager::new(
            MeetingConfig {
                respond_in: RespondIn::Im,
                ..MeetingConfig::default()
            },
            AgentSettings {
                permissions: RunPermissions::default(),
                bot_open_id: None,
                bot_name: None,
            },
            api,
            host,
        )
        .with_run_limit(Arc::clone(bridge.run_limiter())),
    );
    manager
        .join("123456789", Some("oc_origin"))
        .await
        .expect("scripted join");
    assert!(manager.handle_push(&activity_frame(vec![chat_item(
        "@bot 方案 A 的风险是什么？",
        None,
        "Alice"
    )])));

    for _ in 0..400 {
        if started.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(started.exists(), "the fake meeting agent must start");
    let scope = meeting_scope_id("70001");
    assert!(
        bridge.is_scope_active(&scope),
        "the meeting run must be registered in the bridge"
    );
    assert_eq!(bridge.run_limiter().active(), 1);

    let (stopped, dropped) = bridge.stop_scope(&scope);
    assert!(stopped, "the meeting run must be aborted");
    assert_eq!(dropped, 0, "a meeting scope has no pending queue");
    assert!(!bridge.is_scope_active(&scope));

    // The manager's own map and the global slot are released by the
    // aborted task's guards.
    for _ in 0..400 {
        if lock(&manager.runs).is_empty() && bridge.run_limiter().active() == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        lock(&manager.runs).is_empty(),
        "the manager run entry must be removed on abort"
    );
    assert_eq!(
        bridge.run_limiter().active(),
        0,
        "the aborted meeting run must release its global slot"
    );
    assert!(bridge.run_limiter().try_acquire().is_some());
    assert!(
        !manager.interrupt("70001"),
        "nothing is left for a second interrupt"
    );
}
#[tokio::test]
async fn ask_acknowledgement_uses_the_topic_reply_target() {
    let api = Arc::new(FakeApi::new());
    api.push_join(Ok(join_result("70001", "123456789")));
    let host = Arc::new(FakeHost::default());
    let manager = manager(
        MeetingConfig::default(),
        Arc::clone(&api),
        Arc::clone(&host),
    );
    manager
        .join("123456789", Some("oc_origin"))
        .await
        .expect("scripted join");

    let answer = manager
        .handle_command_with_reply(
            "ask 现在开会了吗",
            "ou_admin",
            "oc_origin",
            ImReplyTarget {
                scope: Some("oc_origin:omt_1"),
                parent_message_id: Some("om_1"),
            },
        )
        .await;
    assert!(answer.contains("无法启动 agent"), "got {answer:?}");

    let replies = host.replies();
    assert_eq!(replies.len(), 1, "one immediate acknowledgement");
    let (to, scope, parent, text) = &replies[0];
    assert_eq!(to, "oc_origin");
    assert_eq!(scope.as_deref(), Some("oc_origin:omt_1"));
    assert_eq!(parent.as_deref(), Some("om_1"));
    assert!(text.contains("正在思考"), "got {text:?}");
}
