use super::*;
use std::sync::Arc;

use larkline_contract::model::settings::EffectiveSessionSettings;
use larkline_contract::ports::agent::{AgentError, HeadlessAgentOutcome, HeadlessAgentRequest};
use larkline_core::chat::RunLimiter;
use larkline_kernel::config::ProfileConfig;
use larkline_kernel::config::{Access, ProviderId};
use larkline_kernel::domain::UsageInfo;
use serde_json::json;

use crate::domain::CommentRef;
use crate::ports::CommentGatewayError;
use async_trait::async_trait;

fn profile() -> ProfileConfig {
    ProfileConfig {
        agent_kind: ProviderId::new("claude"),
        ..ProfileConfig::default()
    }
}

fn event(value: Value) -> CommentEventParse {
    parse_comment_event(&value)
}

fn mention(value: Value) -> CommentMention {
    let CommentEventParse::Parsed(event) = event(value) else {
        panic!("expected a parsed comment event");
    };
    let comment: Comment = serde_json::from_value(json!({
        "comment_id": "comment_1",
        "quote": "selected text",
        "is_whole": false,
        "replies": [
            { "reply_id": "reply_1", "content": { "elements": [
                { "type": "text_run", "text_run": { "text": "context" } }
            ] } },
            { "reply_id": "reply_2", "content": { "elements": [
                { "type": "text_run", "text_run": { "text": "explain this" } }
            ] } }
        ]
    }))
    .expect("comment fixture");
    CommentMention::from_thread(&event, &comment)
}

fn flat_event_body() -> Value {
    json!({
        "header": {
            "event_id": "event_1",
            "event_type": COMMENT_EVENT_TYPE,
            "create_time": "1690000000000",
            "tenant_key": "tenant_1"
        },
        "event": {
            "file_token": "doccn_token",
            "file_type": "docx",
            "comment_id": "comment_1",
            "reply_id": "reply_2",
            "is_mentioned": true,
            "user_id": { "open_id": "ou_author" }
        }
    })
}

#[test]
fn parses_the_flat_event_shape() {
    let CommentEventParse::Parsed(event) = event(flat_event_body()) else {
        panic!("expected a parsed comment event");
    };
    assert_eq!(event.file_token, "doccn_token");
    assert_eq!(event.file_type, "docx");
    assert_eq!(event.comment_id, "comment_1");
    assert_eq!(event.reply_id.as_deref(), Some("reply_2"));
    assert!(event.is_mentioned);
    assert_eq!(event.operator_open_id, "ou_author");
    // `create_time` lives on the *header*, which the TypeScript normalizer
    // also ignored; only a body `create_time`/`notice_meta.timestamp`
    // counts.
    assert_eq!(event.timestamp, None);
}

#[test]
fn reads_the_timestamp_from_the_event_body() {
    let mut value = flat_event_body();
    value["event"]
        .as_object_mut()
        .unwrap()
        .insert("create_time".into(), json!("1690000000001"));
    let CommentEventParse::Parsed(event) = event(value) else {
        panic!("expected a parsed comment event");
    };
    assert_eq!(event.timestamp, Some(1_690_000_000_001));
}

#[test]
fn parses_the_notice_meta_event_shape() {
    // Newer payloads put everything under `notice_meta` and omit the flat
    // fields; the TypeScript SDK accepted both.
    let CommentEventParse::Parsed(event) = event(json!({
        "header": { "event_id": "e", "event_type": COMMENT_EVENT_TYPE },
        "event": {
            "notice_meta": {
                "file_token": "doccn_meta",
                "file_type": "sheet",
                "from_user_id": { "open_id": "ou_meta", "user_id": "u_1" },
                "timestamp": "1690000000123",
                "is_mentioned": true
            },
            "comment_id": "comment_meta",
            "reply_id": "reply_meta"
        }
    })) else {
        panic!("expected a parsed comment event");
    };
    assert_eq!(event.file_token, "doccn_meta");
    assert_eq!(event.file_type, "sheet");
    assert_eq!(event.operator_open_id, "ou_meta");
    assert_eq!(event.timestamp, Some(1_690_000_000_123));
    assert!(event.is_mentioned);
}

#[test]
fn ignores_events_that_are_not_comments() {
    let parsed = event(json!({
        "header": { "event_id": "e", "event_type": "im.message.receive_v1" },
        "event": {}
    }));
    assert_eq!(parsed, CommentEventParse::NotAComment);
    assert!(!parsed.is_comment_event());
    assert_eq!(
        event(json!({ "event": {} })),
        CommentEventParse::NotAComment,
        "an event without a header cannot be a comment event"
    );
    assert!(!is_file_comment_event(&json!({})));
    assert!(is_file_comment_event(&flat_event_body()));
}

#[test]
fn reports_the_missing_required_field() {
    let mut value = flat_event_body();
    value["event"].as_object_mut().unwrap().remove("comment_id");
    assert_eq!(
        event(value),
        CommentEventParse::Incomplete {
            missing: "comment_id"
        }
    );

    let mut value = flat_event_body();
    value["event"].as_object_mut().unwrap().remove("user_id");
    assert_eq!(
        event(value),
        CommentEventParse::Incomplete {
            missing: "operator_open_id"
        }
    );

    assert_eq!(
        event(json!({
            "header": { "event_id": "e", "event_type": COMMENT_EVENT_TYPE }
        })),
        CommentEventParse::Incomplete { missing: "event" }
    );
}

#[test]
fn mention_without_the_flag_is_not_mentioned() {
    let mut value = flat_event_body();
    value["event"]
        .as_object_mut()
        .unwrap()
        .remove("is_mentioned");
    let CommentEventParse::Parsed(event) = event(value) else {
        panic!("expected a parsed comment event");
    };
    assert!(!event.is_mentioned);
}

#[test]
fn parses_the_legacy_is_mention_alias() {
    let mut value = flat_event_body();
    let body = value["event"].as_object_mut().unwrap();
    body.remove("is_mentioned");
    body.insert("is_mention".into(), json!("true"));
    let CommentEventParse::Parsed(event) = event(value) else {
        panic!("expected a parsed comment event");
    };
    assert!(event.is_mentioned);
}

#[test]
fn comment_scope_ids_match_the_typescript_scheme() {
    // The TypeScript bridge took the first 16 hex chars of sha256(scope).
    assert_eq!(comment_token_digest("doccn_token"), "f48b2d1aa2f2683a");
    assert_eq!(
        comment_token_digest("doccn_token:comment_1"),
        "65e7ae180aaf7336"
    );
    assert_eq!(
        comment_document_scope_id("doccn_token"),
        "doc:f48b2d1aa2f2683a"
    );
    assert_eq!(
        comment_scope_id("doccn_token", "comment_1"),
        "comment:65e7ae180aaf7336"
    );
    assert_eq!(
        legacy_comment_document_scope_id("doccn_token"),
        "doc:doccn_token"
    );
    // Thread digests differ per comment id and per document.
    assert_ne!(
        comment_scope_id("doccn_token", "comment_1"),
        comment_scope_id("doccn_token", "comment_2")
    );
    assert_ne!(
        comment_scope_id("a", "comment_1"),
        comment_scope_id("b", "comment_1")
    );
}

#[test]
fn gates_follow_the_message_access_rules() {
    let CommentEventParse::Parsed(event) = event(flat_event_body()) else {
        panic!("expected a parsed comment event");
    };
    assert_eq!(comment_skip(&profile(), &event, Some("ou_bot")), None);

    let mut not_mentioned = event.clone();
    not_mentioned.is_mentioned = false;
    assert_eq!(
        comment_skip(&profile(), &not_mentioned, Some("ou_bot")),
        Some(CommentSkip::NotMentioned)
    );

    let mut wiki = event.clone();
    wiki.file_type = "wiki".to_string();
    assert_eq!(
        comment_skip(&profile(), &wiki, Some("ou_bot")),
        Some(CommentSkip::UnsupportedFileType)
    );

    let mut self_reply = event.clone();
    self_reply.operator_open_id = "ou_bot".to_string();
    assert_eq!(
        comment_skip(&profile(), &self_reply, Some("ou_bot")),
        Some(CommentSkip::SelfReply)
    );

    let mut allowlisted = profile();
    allowlisted.access = Some(Access {
        allowed_users: vec!["ou_owner".into()],
        ..Access::default()
    });
    assert_eq!(
        comment_skip(&allowlisted, &event, Some("ou_bot")),
        Some(CommentSkip::NotAllowlisted)
    );
    let mut allowed = event.clone();
    allowed.operator_open_id = "ou_owner".to_string();
    assert_eq!(comment_skip(&allowlisted, &allowed, Some("ou_bot")), None);
}

#[test]
fn mention_keeps_question_quote_and_prior_replies() {
    let mention = mention(flat_event_body());
    assert_eq!(mention.file_token, "doccn_token");
    assert_eq!(mention.file_type, "docx");
    assert_eq!(mention.comment_id, "comment_1");
    assert!(!mention.is_whole_document);
    assert_eq!(mention.question, "explain this");
    assert_eq!(mention.quote.as_deref(), Some("selected text"));
    assert_eq!(mention.target_reply_id.as_deref(), Some("reply_2"));
    assert_eq!(mention.prior_replies, vec!["context".to_string()]);
    assert_eq!(mention.document_scope_id(), "doc:f48b2d1aa2f2683a");
    let _ = mention.reference();
}

#[test]
fn falls_back_to_the_last_reply_without_a_reply_id() {
    let empty_reply = CommentReply::default();
    let replies = std::slice::from_ref(&empty_reply);
    assert_eq!(extract_question(replies, None), (String::new(), None));

    let comment: Comment = serde_json::from_value(json!({
        "is_whole": true,
        "replies": [
            { "reply_id": "a", "content": { "elements": [
                { "type": "text_run", "text_run": { "text": "first" } } ] } },
            { "reply_id": "b", "content": { "elements": [
                { "type": "text_run", "text_run": { "text": "last" } } ] } }
        ]
    }))
    .unwrap();
    let CommentEventParse::Parsed(event) = event(flat_event_body()) else {
        panic!("expected a parsed comment event");
    };
    let mut event = event;
    event.reply_id = None;
    let mention = CommentMention::from_thread(&event, &comment);
    assert_eq!(mention.question, "last");
    assert_eq!(mention.target_reply_id.as_deref(), Some("b"));
    assert!(mention.is_whole_document);
}

#[test]
fn builds_the_plain_text_comment_prompt() {
    let prompt = build_comment_prompt(&mention(flat_event_body()));
    assert!(prompt.contains("https://feishu.cn/docx/doccn_token"));
    assert!(prompt.contains("- file_token：doccn_token"));
    assert!(prompt.contains("- 类型：docx"));
    assert!(prompt.contains("行内评论（针对选中文字）"));
    assert!(prompt.contains("> selected text"));
    assert!(prompt.contains("1. context"));
    assert!(prompt.contains("用户的问题：explain this"));
    assert!(
        prompt.contains("lark-cli docs +fetch --api-version v2 --doc doccn_token"),
        "the read instruction must carry the real file token: {prompt}"
    );
    assert!(prompt.contains("直接用纯文本"));

    let whole = CommentMention {
        is_whole_document: true,
        ..mention(flat_event_body())
    };
    assert!(build_comment_prompt(&whole).contains("全文评论（针对整篇）"));
}

#[test]
fn comment_section_is_camel_case_and_escapes_the_question() {
    let mut mention = mention(flat_event_body());
    mention.question = "a <b> & c".to_string();
    let section = CommentPromptSection::new(&mention, "comment:abc");
    let value = serde_json::to_value(&section).unwrap();
    assert_eq!(value["commentScopeId"], "comment:abc");
    assert_eq!(value["isWholeDocument"], false);
    assert_eq!(value["docsLink"], "https://feishu.cn/docx/doccn_token");
    assert_eq!(value["question"], "a <b> & c");
    assert_eq!(value["quote"], "selected text");
    assert_eq!(value["priorReplies"], json!(["context"]));

    let prompt = build_comment_agent_prompt(
        &comment_prompt_context("ou_author", "comment:abc", Some("ou_bot")),
        &section,
        "body",
    );
    assert!(!prompt.contains("a <b> & c"));
    assert!(prompt.contains("\\u003cb\\u003e"));
    assert!(prompt.contains("\\u0026"));
}

#[test]
fn prompt_has_three_sections_and_comment_source() {
    let mention = mention(flat_event_body());
    let context = comment_prompt_context("ou_author", "comment:abc", Some("ou_bot"));
    let prompt = build_comment_agent_prompt(
        &context,
        &CommentPromptSection::new(&mention, "comment:abc"),
        &build_comment_prompt(&mention),
    );
    let bridge = prompt.find("<bridge_context>").unwrap();
    let comment = prompt.find("<comment_context>").unwrap();
    let input = prompt.find("<user_input>").unwrap();
    assert!(bridge < comment && comment < input);
    assert!(prompt.contains("\"source\":\"comment\""));
    assert!(prompt.contains("\"chatType\":\"comment\""));
    assert!(prompt.contains("\"senderId\":\"ou_author\""));
    assert!(prompt.contains("\"botOpenId\":\"ou_bot\""));
    assert_eq!(prompt.matches("<comment_context>").count(), 1);
}

#[test]
fn reply_text_strips_markdown_and_caps_at_2000_chars() {
    let outcome = CommentAgentOutcome {
        answer:
            "## 标题\n**粗体** 和 _斜体_ 以及 `代码`\n- 列表\n> 引用\n```rust\nfn main() {}\n```"
                .into(),
        ..Default::default()
    };
    assert_eq!(
        comment_reply_text(&outcome, "Claude Code", larkline_i18n::Localizer::zh()),
        "标题\n粗体 和 斜体 以及 代码\n列表\n引用\nfn main() {}"
    );
    let long = CommentAgentOutcome {
        answer: "x".repeat(2_500),
        ..Default::default()
    };
    let text = comment_reply_text(&long, "Claude Code", larkline_i18n::Localizer::zh());
    assert_eq!(text.chars().count(), 2_000);
    assert!(text.ends_with('…'));
}

#[test]
fn reply_text_handles_errors_and_empty_answers() {
    let error = CommentAgentOutcome {
        error: Some("boom".into()),
        ..Default::default()
    };
    assert_eq!(
        comment_reply_text(&error, "Claude Code", larkline_i18n::Localizer::zh()),
        "Claude Code 报错：boom"
    );
    assert_eq!(
        comment_reply_text(
            &CommentAgentOutcome::default(),
            "Codex",
            larkline_i18n::Localizer::zh(),
        ),
        "（无回复内容）"
    );
    let timeout = CommentAgentOutcome {
        timed_out: true,
        ..Default::default()
    };
    assert_eq!(
        comment_reply_text(&timeout, "Claude Code", larkline_i18n::Localizer::zh()),
        "本次评论任务已超时，请重新 @ 我。"
    );
}

#[test]
fn reply_text_localizes_static_errors_and_fallbacks_to_english() {
    let error = CommentAgentOutcome {
        error: Some("boom".into()),
        ..Default::default()
    };
    let timeout = CommentAgentOutcome {
        timed_out: true,
        ..Default::default()
    };
    for text in [
        comment_reply_text(&error, "Claude Code", larkline_i18n::Localizer::en()),
        comment_reply_text(
            &CommentAgentOutcome::default(),
            "Codex",
            larkline_i18n::Localizer::en(),
        ),
        comment_reply_text(&timeout, "Claude Code", larkline_i18n::Localizer::en()),
    ] {
        assert!(
            !text.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)),
            "comment reply still contains Chinese: {text}"
        );
    }
}

#[test]
fn strip_markdown_keeps_identifiers_and_lone_markers() {
    assert_eq!(
        strip_markdown("file_token 和 comment_id 都没变"),
        "file_token 和 comment_id 都没变"
    );
    assert_eq!(strip_markdown("2 * 3 * 4"), "2 * 3 * 4");
    assert_eq!(strip_markdown("**bold** __bold__"), "bold bold");
    assert_eq!(strip_markdown("# 一级"), "一级");
    assert_eq!(strip_markdown("  # 不是标题"), "  # 不是标题");
}

#[test]
fn one_run_per_comment_thread_is_enforced() {
    // Unique scope so the process-global guard cannot collide with other
    // tests running in parallel.
    let scope = "comment:test-one-run-per-thread";
    let active = Arc::new(StdMutex::new(HashSet::new()));
    let first = CommentRunGuard::acquire(&active, scope).expect("first acquire");
    assert!(
        CommentRunGuard::acquire(&active, scope).is_none(),
        "a second event for the same thread must not start another run"
    );
    drop(first);
    assert!(CommentRunGuard::acquire(&active, scope).is_some());
}

// ---- global run limiter ---------------------------------------------

struct FakeGateway;

#[async_trait]
impl CommentGateway for FakeGateway {
    async fn fetch_thread(
        &self,
        _target: &CommentRef,
    ) -> Result<Option<Comment>, CommentGatewayError> {
        Ok(None)
    }

    async fn reply(&self, _target: &CommentRef, _text: &str) -> Result<(), CommentGatewayError> {
        Ok(())
    }

    async fn reply_top_level(
        &self,
        _file_token: &str,
        _file_type: &str,
        _text: &str,
    ) -> Result<(), CommentGatewayError> {
        Ok(())
    }

    async fn add_reaction(
        &self,
        _file_token: &str,
        _file_type: &str,
        _reply_id: &str,
        _emoji_type: &str,
    ) -> Result<(), CommentGatewayError> {
        Ok(())
    }

    async fn remove_reaction(
        &self,
        _file_token: &str,
        _file_type: &str,
        _reply_id: &str,
        _emoji_type: &str,
    ) -> Result<(), CommentGatewayError> {
        Ok(())
    }
}

struct FakeHost {
    profile: ProfileConfig,
    limiter: Arc<RunLimiter>,
    gate: StdMutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>,
    response: StdMutex<Option<String>>,
}

impl FakeHost {
    fn new(profile: ProfileConfig, cap: u32) -> Self {
        Self {
            profile,
            limiter: Arc::new(RunLimiter::new(cap)),
            gate: StdMutex::new(None),
            response: StdMutex::new(None),
        }
    }

    fn block_next_start(
        &self,
        started: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    ) {
        *self.gate.lock().unwrap() = Some((started, release));
        *self.response.lock().unwrap() = Some("comment done".to_string());
    }
}

#[async_trait]
impl CommentHost for FakeHost {
    fn live_profile(&self) -> ProfileConfig {
        self.profile.clone()
    }

    fn profile_name(&self) -> String {
        "test".to_string()
    }

    fn bot_open_id(&self) -> Option<String> {
        None
    }

    fn bot_name(&self) -> Option<String> {
        None
    }

    async fn headless_settings(&self, _scope: &str) -> EffectiveSessionSettings {
        EffectiveSessionSettings {
            project_name: None,
            cwd: std::env::temp_dir(),
            agent: ProviderId::new("claude"),
            model: None,
            effort: None,
            headless: true,
            plan_mode: false,
            permission_mode: None,
            pr_ref: None,
            notices: Vec::new(),
        }
    }

    async fn resume_session(&self, _scope: &str, _agent: ProviderId, _cwd: &str) -> Option<String> {
        None
    }

    async fn save_session(&self, _scope: &str, _agent: ProviderId, _session_key: &str, _cwd: &str) {
    }

    async fn run_headless(
        &self,
        _request: HeadlessAgentRequest,
    ) -> Result<HeadlessAgentOutcome, AgentError> {
        let gate = self.gate.lock().unwrap().take();
        if let Some((started, release)) = gate {
            started.notify_one();
            release.notified().await;
        }
        let response = self.response.lock().unwrap().clone();
        let Some(response) = response else {
            return Err(AgentError::new("no scripted comment agent"));
        };
        Ok(HeadlessAgentOutcome {
            answer: response,
            native_session_id: Some("sess-comment".to_string()),
            usage: UsageInfo {
                input_tokens: None,
                output_tokens: None,
                cached_input_tokens: None,
                reasoning_output_tokens: None,
                cost_usd: None,
            },
        })
    }

    fn run_limiter(&self) -> Arc<RunLimiter> {
        Arc::clone(&self.limiter)
    }

    fn spawn_tracked(
        &self,
        _scope: &str,
        future: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(future)
    }
}

fn service_for(host: Arc<FakeHost>) -> Arc<CommentService> {
    Arc::new(CommentService::new(Arc::new(FakeGateway), host))
}

/// Parse the standard fixture into the event + enriched mention a run
/// needs, without touching the network (the fetch step is skipped).
fn run_fixture() -> (RawCommentEvent, CommentMention) {
    let CommentEventParse::Parsed(event) = event(flat_event_body()) else {
        panic!("expected a parsed comment event");
    };
    let mention = mention(flat_event_body());
    (event, mention)
}

#[tokio::test]
async fn comment_run_holds_a_global_slot_for_the_whole_fake_run() {
    let host = Arc::new(FakeHost::new(profile(), 1));
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    host.block_next_start(Arc::clone(&started), Arc::clone(&release));
    let service = service_for(Arc::clone(&host));
    let (event, mention) = run_fixture();
    let thread_scope = comment_scope_id(&event.file_token, &event.comment_id);

    let task = {
        let service = Arc::clone(&service);
        tokio::spawn(async move {
            service
                .run_comment_agent(&event, &mention, &thread_scope)
                .await
        })
    };

    tokio::time::timeout(Duration::from_secs(3), started.notified())
        .await
        .expect("the scripted comment agent must start");
    assert_eq!(host.limiter.active(), 1);
    assert!(
        host.limiter.try_acquire().is_none(),
        "a live comment run must consume the global cap"
    );

    release.notify_one();
    let view = tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .expect("scripted comment run finished")
        .expect("comment task");
    assert_eq!(view.answer, "comment done");
    assert_eq!(host.limiter.active(), 0);
    assert!(host.limiter.try_acquire().is_some());
}

#[tokio::test]
async fn comment_run_releases_its_slot_when_the_agent_cannot_start() {
    let host = Arc::new(FakeHost::new(profile(), 1));
    let service = service_for(Arc::clone(&host));
    let (event, mention) = run_fixture();
    let thread_scope = comment_scope_id(&event.file_token, &event.comment_id);

    let view = service
        .run_comment_agent_with_wait(&event, &mention, &thread_scope, Duration::from_millis(100))
        .await;
    let reply = comment_reply_text(&view, "Claude Code", larkline_i18n::Localizer::zh());
    assert!(
        reply.contains("无法启动") || reply.contains("报错"),
        "spawn failure should surface: {reply}"
    );
    assert_eq!(host.limiter.active(), 0);
    assert!(host.limiter.try_acquire().is_some());
}

#[tokio::test]
async fn comment_run_times_out_with_a_user_visible_slot_message() {
    let host = Arc::new(FakeHost::new(profile(), 1));
    let held = host.limiter.try_acquire().expect("only slot");
    let service = service_for(Arc::clone(&host));
    let (event, mention) = run_fixture();
    let thread_scope = comment_scope_id(&event.file_token, &event.comment_id);

    let view = service
        .run_comment_agent_with_wait(&event, &mention, &thread_scope, Duration::from_millis(25))
        .await;
    let reply = comment_reply_text(&view, "Claude Code", larkline_i18n::Localizer::zh());
    assert!(reply.contains("并发任务"), "{reply}");
    assert!(reply.contains("超时"), "{reply}");
    assert_eq!(host.limiter.active(), 1, "the held slot is untouched");

    drop(held);
    assert_eq!(host.limiter.active(), 0);
}

#[tokio::test]
async fn comment_run_waits_for_the_slot_an_im_run_holds() {
    let host = Arc::new(FakeHost::new(profile(), 1));
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    host.block_next_start(Arc::clone(&started), Arc::clone(&release));
    let service = service_for(Arc::clone(&host));
    let (event, mention) = run_fixture();
    let thread_scope = comment_scope_id(&event.file_token, &event.comment_id);

    // Stand in for a live IM run: the queue driver takes its permit with
    // `try_acquire`, and this test holds exactly that.
    let im_permit = host.limiter.try_acquire().expect("IM run slot");
    let task = {
        let service = Arc::clone(&service);
        tokio::spawn(async move {
            service
                .run_comment_agent_with_wait(
                    &event,
                    &mention,
                    &thread_scope,
                    Duration::from_secs(2),
                )
                .await
        })
    };

    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(1), started.notified())
            .await
            .is_err(),
        "the comment agent must not start while the IM run holds the cap"
    );
    assert_eq!(host.limiter.active(), 1);
    assert!(!task.is_finished());

    // Releasing the IM run's slot lets the waiting comment run start.
    drop(im_permit);
    tokio::time::timeout(Duration::from_secs(3), started.notified())
        .await
        .expect("the comment run starts after the release");
    release.notify_one();
    let view = tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .expect("comment run finishes after the slot is released")
        .expect("comment task");
    assert_eq!(view.answer, "comment done");
    assert_eq!(host.limiter.active(), 0);
}

#[tokio::test]
async fn aborting_the_comment_run_releases_guard_and_slot() {
    let host = Arc::new(FakeHost::new(profile(), 1));
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    host.block_next_start(Arc::clone(&started), Arc::clone(&release));
    let service = service_for(Arc::clone(&host));
    let (event, mention) = run_fixture();
    let thread_scope = comment_scope_id(&event.file_token, &event.comment_id);
    let active = Arc::clone(&service.active_runs);
    let run_guard = CommentRunGuard::acquire(&active, &thread_scope).expect("thread guard");

    let handle = service.spawn_comment_run(event, mention, thread_scope.clone(), run_guard);
    tokio::time::timeout(Duration::from_secs(3), started.notified())
        .await
        .expect("the scripted comment agent must start");
    assert_eq!(host.limiter.active(), 1);

    handle.abort();
    let error = tokio::time::timeout(Duration::from_secs(3), handle)
        .await
        .expect("aborted comment task finishes")
        .expect_err("aborting a task yields JoinError");
    assert!(error.is_cancelled(), "the task must be cancelled");
    assert!(
        CommentRunGuard::acquire(&active, &thread_scope).is_some(),
        "the per-thread run guard must be released on abort"
    );
    for _ in 0..200 {
        if host.limiter.active() == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        host.limiter.active(),
        0,
        "the aborted run must release its global slot"
    );
    assert!(host.limiter.try_acquire().is_some());
}
