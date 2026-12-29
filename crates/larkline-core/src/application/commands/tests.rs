use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::config::{Access, AgentKind, Preferences, ProfileConfig, SecretInput, TenantBrand};
use crate::domain::message::InboundMessage as NormalizedMessage;
use crate::test_support::TestBridge as Bridge;
use serde_json::json;

use super::*;

fn admin_profile() -> ProfileConfig {
    ProfileConfig {
        access: Some(Access {
            admins: vec!["ou_admin".into()],
            ..Access::default()
        }),
        ..ProfileConfig::default()
    }
}

fn app_admin_profile(app_id: &str) -> ProfileConfig {
    let mut profile = ProfileConfig::new(
        AgentKind::Claude,
        app_id,
        SecretInput::Plain("secret".into()),
        TenantBrand::Feishu,
    );
    profile.access = Some(Access {
        admins: vec!["ou_admin".into()],
        ..Access::default()
    });
    profile
}

/// No admins, no app id: the admin gate fails closed without any network.
fn plain_profile() -> ProfileConfig {
    ProfileConfig {
        access: Some(Access::default()),
        ..ProfileConfig::default()
    }
}

fn test_bridge(_root: &Path, profile: ProfileConfig) -> Arc<Bridge> {
    let root = _root;
    Bridge::new(root, profile)
}

fn fake_executable(path: &Path) {
    fs::write(path, "#!/bin/sh\nexit 0\n").expect("write fake executable");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))
            .expect("chmod fake executable");
    }
}

/// Write a root config so access-list edits have a profile to land in.
fn seed_config(_root: &Path, _profile: &ProfileConfig) {}

fn persisted_access(root: &Path) -> Access {
    crate::test_support::persisted_profile(root)
        .expect("profile")
        .access
        .expect("access")
}

fn message(chat_type: &str, chat_id: &str, sender: &str, text: &str) -> NormalizedMessage {
    serde_json::from_value(json!({
        "message_id": "om_test",
        "chat_id": chat_id,
        "chat_type": chat_type,
        "sender_id": sender,
        "sender": { "open_id": sender, "sender_type": "user" },
        "text": text,
    }))
    .expect("normalized message fixture")
}

fn group(text: &str) -> NormalizedMessage {
    message("group", "oc_1", "ou_admin", text)
}

fn p2p(text: &str) -> NormalizedMessage {
    message("p2p", "oc_1", "ou_admin", text)
}

fn with_mentions(
    mut message: NormalizedMessage,
    mentions: &[(&str, &str, bool)],
) -> NormalizedMessage {
    message.mentions = mentions
        .iter()
        .enumerate()
        .map(|(index, (id, name, is_bot))| {
            serde_json::from_value(json!({
                "key": format!("@_user_{index}"),
                "open_id": id,
                "name": name,
                "mentioned_type": if *is_bot { "bot" } else { "user" },
            }))
            .expect("mention fixture")
        })
        .collect();
    message
}

async fn dispatch(bridge: &Arc<Bridge>, message: &NormalizedMessage, text: &str) -> CommandOutcome {
    let command = text.split_whitespace().next().expect("command");
    let args = text.get(command.len()..).unwrap_or_default().trim();
    handle(&bridge.core, message, command, args)
        .await
        .unwrap_or_else(|| panic!("command belongs to this module: {text}"))
}

/// Every admin-only command answers with the shared denial reply.
async fn assert_admin_denied(root: &Path, text: &str) {
    let bridge = test_bridge(root, plain_profile());
    let message = message("group", "oc_1", "ou_visitor", text);
    let outcome = dispatch(&bridge, &message, text).await;
    assert_eq!(outcome.reply, ADMIN_DENIED_REPLY);
    assert_eq!(outcome.effect, CommandEffect::None);
}

#[test]
fn parsers_match_the_typescript_shapes() {
    assert_eq!(parse_account(""), AccountCommand::Show);
    assert_eq!(parse_account("change"), AccountCommand::Change);
    assert_eq!(parse_account("submit"), AccountCommand::Change);
    assert_eq!(parse_account("nope"), AccountCommand::Usage);

    assert_eq!(mask_app_id("short"), "short");
    assert_eq!(mask_app_id("cli_1234567890abcdef"), "cli_123456789****ef");

    assert_eq!(parse_ws(""), WsCommand::List);
    assert_eq!(parse_ws("list"), WsCommand::List);
    assert_eq!(
        parse_ws("save main work"),
        WsCommand::Save("main work".into())
    );
    assert_eq!(parse_ws("use main"), WsCommand::Use("main".into()));
    assert_eq!(parse_ws("rm main"), WsCommand::Remove("main".into()));
    assert_eq!(parse_ws("nope"), WsCommand::Usage);

    assert_eq!(parse_resume(""), ResumeCommand::List { limit: 5 });
    assert_eq!(
        parse_resume("page 2"),
        ResumeCommand::Page { limit: 5, page: 2 }
    );
    assert_eq!(
        parse_resume("search Alpha"),
        ResumeCommand::Search {
            query: "Alpha".into()
        }
    );
    assert_eq!(parse_resume("search"), ResumeCommand::List { limit: 5 });
    assert_eq!(parse_resume("3"), ResumeCommand::List { limit: 3 });
    assert_eq!(parse_resume("99"), ResumeCommand::List { limit: 5 });
    assert_eq!(
        parse_resume("use sess-1"),
        ResumeCommand::Use {
            session_id: "sess-1".into()
        }
    );
    assert_eq!(parse_resume("use"), ResumeCommand::List { limit: 5 });
    assert_eq!(
        parse_resume("sess-direct"),
        ResumeCommand::Use {
            session_id: "sess-direct".into()
        }
    );

    let current = parse_timeout("", "oc_1");
    assert_eq!(current.scope, "oc_1");
    assert_eq!(current.value, "");
    assert!(!current.targeted);
    let targeted = parse_timeout("COMMENT:AbC 15", "oc_1");
    assert_eq!(targeted.scope, "comment:abc");
    assert_eq!(targeted.value, "15");
    assert!(targeted.targeted);

    assert_eq!(
        parse_invite("all group", Vec::new()),
        InviteCommand::AllGroups
    );
    assert_eq!(parse_invite("group", Vec::new()), InviteCommand::Group);
    assert_eq!(parse_invite("", Vec::new()), InviteCommand::Usage);
    assert_eq!(
        parse_remove("remove user @x", Vec::new()),
        RemoveCommand::Targets {
            kind: AccessKind::User,
            targets: Vec::new()
        }
    );

    assert_eq!(parse_exit_target("  #2 ").as_deref(), Some("#2"));
    assert!(!parse_reconnect("").wait);
    assert!(parse_reconnect("--wait").wait);

    assert_eq!(parse_session(""), SessionCommand::Show);
    assert_eq!(parse_session("show"), SessionCommand::Show);
    assert_eq!(parse_session("show extra"), SessionCommand::Usage);
    assert_eq!(
        parse_session("project repo one"),
        SessionCommand::Project("repo one".into())
    );
    assert_eq!(
        parse_session("project /tmp/a b"),
        SessionCommand::Project("/tmp/a b".into())
    );
    assert_eq!(
        parse_session("agent codex"),
        SessionCommand::Agent("codex".into())
    );
    assert_eq!(
        parse_session("model claude-sonnet-5"),
        SessionCommand::Model("claude-sonnet-5".into())
    );
    assert_eq!(
        parse_session("effort default"),
        SessionCommand::Effort("default".into())
    );
    assert_eq!(parse_session("project"), SessionCommand::Usage);
    assert_eq!(parse_session("agent"), SessionCommand::Usage);
    assert_eq!(parse_session("nope"), SessionCommand::Usage);
    assert_eq!(parse_session_agent("claude"), Some(AgentKind::Claude));
    assert_eq!(parse_session_agent("CODEX"), Some(AgentKind::Codex));
    assert_eq!(parse_session_agent("opencode"), Some(AgentKind::Opencode));
    assert_eq!(parse_session_agent("bogus"), None);

    assert_eq!(new_chat_alias_args("chat"), Some(""));
    assert_eq!(new_chat_alias_args("chat my group"), Some("my group"));
    assert_eq!(
        new_chat_alias_args("chat --project /tmp/x"),
        Some("--project /tmp/x")
    );
    assert_eq!(new_chat_alias_args("chatroom"), None);
    assert_eq!(new_chat_alias_args("my group"), None);

    assert!(preserves_pending("/session", ""));
    assert!(preserves_pending("/session", "show"));
    assert!(preserves_pending("/session", "model claude-sonnet-5"));
    assert!(preserves_pending("/session", "effort high"));
    assert!(!preserves_pending("/session", "project repo"));
    assert!(!preserves_pending("/session", "agent codex"));
    assert!(!preserves_pending("/clear", ""));
    assert!(!preserves_pending("/cd", "/tmp"));
    assert!(!preserves_pending("/ws", "use main"));
}

#[tokio::test]
async fn account_shows_the_app_and_guides_credential_changes() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), app_admin_profile("cli_1234567890abcdef"));
    let message = group("/account");

    let outcome = dispatch(&bridge, &message, "/account").await;
    assert_eq!(outcome.effect, CommandEffect::None);
    assert!(outcome.reply.contains("当前应用"), "{}", outcome.reply);
    assert!(
        outcome.reply.contains("cli_123456789****ef"),
        "{}",
        outcome.reply
    );
    assert!(outcome.reply.contains("profile: test"), "{}", outcome.reply);

    let change = dispatch(&bridge, &message, "/account change").await;
    assert!(change.reply.contains("onboard"), "{}", change.reply);
    assert!(
        change.reply.contains("不会被聊天消息修改"),
        "{}",
        change.reply
    );

    let cancel = dispatch(&bridge, &message, "/account cancel").await;
    assert_eq!(cancel.reply, ACCOUNT_CHANGE_GUIDANCE);

    let usage = dispatch(&bridge, &message, "/account nope").await;
    assert_eq!(usage.reply, "用法：`/account` 或 `/account change`");

    assert_admin_denied(root.path(), "/account").await;
}

#[tokio::test]
async fn doc_returns_the_verbatim_typescript_reply_without_a_gate() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), plain_profile());
    let message = message("group", "oc_1", "ou_visitor", "/doc anything");

    let outcome = dispatch(&bridge, &message, "/doc anything").await;
    assert_eq!(outcome.reply, DOC_REPLY);
    assert_eq!(
        outcome.reply,
        "云文档评论现在不需要绑定工作区；在支持的文档评论里 @bot 即可触发回复。"
    );
    assert_eq!(outcome.effect, CommandEffect::None);
}

#[tokio::test]
async fn doctor_summarizes_in_process_facts() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("workspace")).unwrap();
    let profile = app_admin_profile("cli_doctor");
    let bridge = test_bridge(root.path(), profile);
    let message = group("/doctor");

    let outcome = dispatch(&bridge, &message, "/doctor").await;
    let reply = &outcome.reply;
    assert!(reply.contains("self-check: ok"), "{reply}");
    assert!(reply.contains("profile: test"), "{reply}");
    assert!(reply.contains("agent: Claude Code (claude)"), "{reply}");
    assert!(reply.contains("app id: cli_doctor"), "{reply}");
    assert!(
        reply.contains("app secret: configured (plaintext)"),
        "{reply}"
    );
    assert!(reply.contains("keystore: missing"), "{reply}");
    assert!(reply.contains("(missing)"), "{reply}");
    assert!(
        reply.contains("workspace: ") && reply.contains("(ok)"),
        "{reply}"
    );
    assert!(reply.contains("workspace default: missing"), "{reply}");
    assert!(reply.contains("admin: yes"), "{reply}");
    assert!(
        reply.contains("owner API: unknown owner=missing"),
        "{reply}"
    );
    assert!(reply.contains("run slots: 0/10 active"), "{reply}");
    assert!(
        reply.contains("runtimes: 0 active, 0 inactive · sessions=0"),
        "{reply}"
    );
    assert!(
        reply.contains(
            "durable: outbox pending=0 · dead_letter=0 · interactions pending=0 · unknown turns=0"
        ),
        "{reply}"
    );
    assert!(reply.contains("oldest_outbox=-"), "{reply}");
    assert!(reply.contains("oldest_interaction=-"), "{reply}");
    assert!(reply.contains("dead_letter_recent=-"), "{reply}");
    assert!(reply.contains("unknown_ids=-"), "{reply}");
    assert!(reply.contains("maintenance=never"), "{reply}");
    assert!(reply.contains("storage=db=0B wal=0B"), "{reply}");
    assert!(reply.contains("retention_pruned=0"), "{reply}");
    assert!(reply.contains("provider cache age="), "{reply}");
    assert!(reply.contains("transaction_failures=0"), "{reply}");
    assert!(reply.contains("cleanup: disabled"), "{reply}");
    assert!(reply.contains("cleanup_runs=0"), "{reply}");
    assert!(
        reply.contains("connection: unknown (host did not report a status)"),
        "{reply}"
    );
    assert!(
        reply.contains("agent echo check: not run (use `/doctor echo` for opt-in probe)"),
        "{reply}"
    );
    assert_eq!(outcome.effect, CommandEffect::None);

    assert_admin_denied(root.path(), "/doctor").await;
}

#[tokio::test]
async fn exit_returns_cli_guidance_and_never_claims_a_shutdown() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), admin_profile());
    let message = group("/exit");

    let usage = dispatch(&bridge, &message, "/exit").await;
    assert!(
        usage.reply.contains("用法：`/exit <id|#>`"),
        "{}",
        usage.reply
    );
    assert!(
        usage.reply.contains("larkline kill <id|#>"),
        "{}",
        usage.reply
    );
    assert!(usage.reply.contains("larkline stop"), "{}", usage.reply);

    let targeted = dispatch(&bridge, &message, "/exit #2").await;
    assert!(
        targeted.reply.contains("关闭进程 `#2`"),
        "{}",
        targeted.reply
    );
    assert!(
        targeted.reply.contains("larkline kill #2"),
        "{}",
        targeted.reply
    );
    assert!(!targeted.reply.contains("已关闭 bot"), "{}", targeted.reply);
    assert_eq!(targeted.effect, CommandEffect::None);

    assert_admin_denied(root.path(), "/exit").await;
}

#[tokio::test]
async fn invite_mutates_access_lists_under_the_config_lock() {
    let root = tempfile::tempdir().unwrap();
    let mut profile = admin_profile();
    profile.access = Some(Access {
        admins: vec!["ou_admin".into()],
        allowed_users: vec!["ou_user".into()],
        ..Access::default()
    });
    seed_config(root.path(), &profile);
    let bridge = test_bridge(root.path(), profile);

    // Existing user + a bot mention: the bot is ignored, the user is
    // reported as already present.
    let message = with_mentions(
        group("/invite user @User"),
        &[("ou_user", "User", false), ("ou_bot", "Bot", true)],
    );
    let already = dispatch(&bridge, &message, "/invite user @User").await;
    assert!(
        already.reply.contains("已经在用户白名单里，跳过"),
        "{}",
        already.reply
    );
    assert!(matches!(already.effect, CommandEffect::AccessLists { .. }));
    assert_eq!(
        persisted_access(root.path()).allowed_users,
        vec!["ou_user".to_string()]
    );

    // New user: added, config and live profile both updated.
    let message = with_mentions(group("/invite user @New"), &[("ou_new", "New", false)]);
    let added = dispatch(&bridge, &message, "/invite user @New").await;
    assert!(
        added.reply.contains("✅ 已把 New 加入用户白名单。"),
        "{}",
        added.reply
    );
    assert_eq!(
        persisted_access(root.path()).allowed_users,
        vec!["ou_user".to_string(), "ou_new".to_string()]
    );
    assert_eq!(
        bridge.live_profile().access.unwrap().allowed_users,
        vec!["ou_user".to_string(), "ou_new".to_string()]
    );

    // Admin target.
    let message = with_mentions(group("/invite admin @Boss"), &[("ou_boss", "Boss", false)]);
    let added = dispatch(&bridge, &message, "/invite admin @Boss").await;
    assert!(added.reply.contains("Boss 加入管理员"), "{}", added.reply);
    assert!(
        persisted_access(root.path())
            .admins
            .contains(&"ou_boss".to_string())
    );

    // A DM cannot add a group chat.
    let dm = with_mentions(p2p("/invite group"), &[]);
    let denied = dispatch(&bridge, &dm, "/invite group").await;
    assert_eq!(
        denied.reply,
        "❌ `/invite group` 只能在群里发，在私聊里没有 chat_id 可以加。"
    );

    // Group add, persisted, idempotent.
    let group_message = group("/invite group");
    let added = dispatch(&bridge, &group_message, "/invite group").await;
    assert!(
        added.reply.contains("已把当前群（`oc_1`）加入响应群名单"),
        "{}",
        added.reply
    );
    assert!(
        persisted_access(root.path())
            .allowed_chats
            .contains(&"oc_1".to_string())
    );
    let again = dispatch(&bridge, &group_message, "/invite group").await;
    assert!(
        again.reply.contains("当前群已在白名单里"),
        "{}",
        again.reply
    );

    // `all group` needs the chat-list API; the reply says so.
    let all = dispatch(&bridge, &group("/invite all group"), "/invite all group").await;
    assert!(
        all.reply.contains("没有移植「列出 bot 所在群」的接口"),
        "{}",
        all.reply
    );

    // Missing mentions / unknown kind.
    let none = dispatch(&bridge, &group("/invite user"), "/invite user").await;
    assert!(none.reply.contains("没检测到 @ 的用户"), "{}", none.reply);
    let usage = dispatch(&bridge, &group("/invite nope"), "/invite nope").await;
    assert_eq!(usage.reply, INVITE_USAGE);

    assert_admin_denied(root.path(), "/invite user @x").await;
}

#[tokio::test]
async fn ps_lists_active_scopes_and_queued_batches() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), admin_profile());

    // `spawn_tracked` registers a run but does not take a global slot;
    // hold one so `/ps` reports a realistic in-use slot.
    let _permit = bridge.run_limiter().try_acquire().expect("run slot");
    let active = bridge.spawn_tracked("oc_live", std::future::pending::<()>());
    bridge.queue_blocked_for_test(message("group", "oc_queued", "ou_admin", "queued message"));

    let outcome = dispatch(&bridge, &group("/ps"), "/ps").await;
    let reply = &outcome.reply;
    assert!(reply.contains("Bridge 运行状态"), "{reply}");
    assert!(reply.contains("运行槽：1/10 active"), "{reply}");
    assert!(reply.contains("活动运行"), "{reply}");
    assert!(reply.contains("`oc_live`"), "{reply}");
    assert!(reply.contains("排队中（尚未运行）"), "{reply}");
    assert!(reply.contains("`oc_queued`：1 条"), "{reply}");
    assert!(reply.contains("larkline ps"), "{reply}");
    assert_eq!(outcome.effect, CommandEffect::None);

    assert!(bridge.stop_scope("oc_live").0);
    let error = tokio::time::timeout(Duration::from_secs(2), active)
        .await
        .expect("aborted task finishes")
        .expect_err("abort yields JoinError");
    assert!(error.is_cancelled());

    assert_admin_denied(root.path(), "/ps").await;
}

#[tokio::test]
async fn stop_button_callback_stops_active_run_and_rejects_bad_token() {
    use crate::domain::action::{CardActionEvent, CardActionOperator, CardActionPayload};

    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), admin_profile());
    let active = bridge.spawn_tracked("oc_live", std::future::pending::<()>());
    let scope = "oc_live";
    let good = bridge.callback_token_for(scope, "stop");
    let action = |token: &str| CardActionEvent {
        operator: CardActionOperator {
            open_id: Some("ou_admin".into()),
            ..CardActionOperator::default()
        },
        action: CardActionPayload {
            value: json!({
                "__bridge_cb": true,
                "action": "stop",
                "scope": scope,
                "token": token,
            }),
            form_value: None,
            raw: json!({}),
        },
        card_context: None,
        raw: json!({}),
    };

    let bad = bridge.core.handle_card_action(&action("bad-token")).await;
    assert_eq!(bad.as_deref(), Some("操作已失效，请重新发起。"));
    assert!(bridge.active_run_id_for_scope(scope).is_some());

    let stopped = bridge.core.handle_card_action(&action(&good)).await;
    assert_eq!(stopped.as_deref(), Some("已停止当前任务。"));
    let error = tokio::time::timeout(Duration::from_secs(2), active)
        .await
        .expect("aborted task finishes")
        .expect_err("abort yields JoinError");
    assert!(error.is_cancelled());

    let idle = bridge.core.handle_card_action(&action(&good)).await;
    assert_eq!(idle.as_deref(), Some("当前没有正在运行的任务。"));
}

#[tokio::test]
async fn ps_reports_an_idle_bridge() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), admin_profile());
    let outcome = dispatch(&bridge, &group("/ps"), "/ps").await;
    assert!(
        outcome.reply.contains("当前没有正在运行或排队的任务"),
        "{}",
        outcome.reply
    );
}

#[tokio::test]
async fn reconnect_returns_guidance_instead_of_faking_a_restart() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), admin_profile());

    let outcome = dispatch(&bridge, &group("/reconnect"), "/reconnect").await;
    assert!(
        outcome.reply.contains("没有提供进程内连接控制接口"),
        "{}",
        outcome.reply
    );
    assert!(
        outcome.reply.contains("larkline restart"),
        "{}",
        outcome.reply
    );
    assert!(!outcome.reply.contains("已重连"), "{}", outcome.reply);
    assert_eq!(outcome.effect, CommandEffect::None);

    let wait = dispatch(&bridge, &group("/reconnect --wait"), "/reconnect --wait").await;
    assert!(wait.reply.contains("`--wait`"), "{}", wait.reply);
    assert!(parse_reconnect("--wait").wait);

    assert_admin_denied(root.path(), "/reconnect").await;
}

#[tokio::test]
async fn reconnect_uses_host_control_and_doctor_reports_connection_status() {
    use crate::domain::keepalive::ConnectionStatus;
    use crate::ports::connection::ConnectionControl;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct FakeControl {
        requests: AtomicUsize,
    }
    impl ConnectionControl for FakeControl {
        fn connection_status(&self) -> Option<ConnectionStatus> {
            Some(ConnectionStatus::new("reconnecting", 2))
        }
        fn request_reconnect(&self) {
            self.requests.fetch_add(1, Ordering::SeqCst);
        }
    }

    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), admin_profile());
    let control = Arc::new(FakeControl {
        requests: AtomicUsize::new(0),
    });
    bridge
        .core
        .set_connection_control(Arc::clone(&control) as Arc<dyn ConnectionControl>);

    let reconnect = dispatch(&bridge, &group("/reconnect"), "/reconnect").await;
    assert!(
        reconnect.reply.contains("已请求重连"),
        "{}",
        reconnect.reply
    );
    assert_eq!(control.requests.load(Ordering::SeqCst), 1);

    let wait = dispatch(&bridge, &group("/reconnect --wait"), "/reconnect --wait").await;
    assert!(wait.reply.contains("/doctor"), "{}", wait.reply);
    assert_eq!(control.requests.load(Ordering::SeqCst), 2);

    let doctor = dispatch(&bridge, &group("/doctor"), "/doctor").await;
    assert!(
        doctor
            .reply
            .contains("connection: reconnecting (reconnect attempts: 2)"),
        "{}",
        doctor.reply
    );
}

#[tokio::test]
async fn remove_mutates_access_lists_under_the_config_lock() {
    let root = tempfile::tempdir().unwrap();
    let mut profile = admin_profile();
    profile.access = Some(Access {
        admins: vec!["ou_admin".into()],
        allowed_users: vec!["ou_old".into(), "ou_keep".into()],
        allowed_chats: vec!["oc_1".into(), "oc_2".into()],
        ..Access::default()
    });
    seed_config(root.path(), &profile);
    let bridge = test_bridge(root.path(), profile);

    let message = with_mentions(group("/remove user @Old"), &[("ou_old", "Old", false)]);
    let removed = dispatch(&bridge, &message, "/remove user @Old").await;
    assert!(
        removed.reply.contains("✅ 已把 Old 移出用户白名单。"),
        "{}",
        removed.reply
    );
    assert_eq!(
        persisted_access(root.path()).allowed_users,
        vec!["ou_keep".to_string()]
    );
    assert!(matches!(removed.effect, CommandEffect::AccessLists { .. }));

    let missing = with_mentions(group("/remove user @Old"), &[("ou_old", "Old", false)]);
    let not_there = dispatch(&bridge, &missing, "/remove user @Old").await;
    assert!(
        not_there.reply.contains("Old 本来就不在用户白名单里"),
        "{}",
        not_there.reply
    );

    // Group removal only works from a group.
    let dm = p2p("/remove group");
    let denied = dispatch(&bridge, &dm, "/remove group").await;
    assert_eq!(
        denied.reply,
        "`/remove group` 请在要移除的群里发，私聊里没有可移除的群。"
    );

    let group_message = group("/remove group");
    let removed = dispatch(&bridge, &group_message, "/remove group").await;
    assert_eq!(removed.reply, "✅ 已把当前群移出响应群名单。");
    assert_eq!(
        persisted_access(root.path()).allowed_chats,
        vec!["oc_2".to_string()]
    );
    let again = dispatch(&bridge, &group_message, "/remove group").await;
    assert!(
        again.reply.contains("本来就不在响应名单里"),
        "{}",
        again.reply
    );

    let none = dispatch(&bridge, &group("/remove user"), "/remove user").await;
    assert!(none.reply.contains("请 @ 上要移除的人"), "{}", none.reply);
    let usage = dispatch(&bridge, &group("/remove nope"), "/remove nope").await;
    assert_eq!(usage.reply, REMOVE_USAGE);

    assert_admin_denied(root.path(), "/remove user @x").await;
}

#[tokio::test]
async fn resume_use_persists_the_session_and_interrupts_the_live_run() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), admin_profile());
    let cwd = root.path().join("resume-workspace");
    std::fs::create_dir_all(&cwd).unwrap();
    bridge
        .workspace_store()
        .lock()
        .await
        .set("oc_1", &cwd)
        .unwrap();
    let live = bridge.spawn_tracked("oc_1", std::future::pending::<()>());

    let outcome = dispatch(
        &bridge,
        &group("/resume use sess-abc"),
        "/resume use sess-abc",
    )
    .await;
    assert_eq!(outcome.reply, RESUME_APPLIED_REPLY);
    assert_eq!(
        bridge
            .sessions
            .lock()
            .await
            .resume_for("oc_1", &cwd.to_string_lossy()),
        Some("sess-abc")
    );
    match outcome.effect {
        CommandEffect::SessionResumed {
            ref scope,
            ref session_id,
            cwd: ref effect_cwd,
        } => {
            assert_eq!(scope, "oc_1");
            assert_eq!(session_id, "sess-abc");
            assert_eq!(effect_cwd, &cwd.to_string_lossy());
        }
        other => panic!("unexpected effect: {other:?}"),
    }
    let error = tokio::time::timeout(Duration::from_secs(2), live)
        .await
        .expect("aborted live run finishes")
        .expect_err("abort yields JoinError");
    assert!(error.is_cancelled());
    assert!(!bridge.is_scope_active("oc_1"));

    // Direct `<session-id>` form documented by the Rust port.
    let direct = dispatch(
        &bridge,
        &group("/resume sess-direct"),
        "/resume sess-direct",
    )
    .await;
    assert_eq!(direct.reply, RESUME_APPLIED_REPLY);
    assert_eq!(
        bridge
            .sessions
            .lock()
            .await
            .resume_for("oc_1", &cwd.to_string_lossy()),
        Some("sess-direct")
    );

    // List mode returns the interactive resume card in groups as well.
    let group_list = dispatch(&bridge, &group("/resume"), "/resume").await;
    assert!(
        group_list.card.is_some(),
        "group /resume must return an interactive card"
    );
    assert!(
        group_list.reply.contains("sess-dir") && group_list.reply.contains("恢复"),
        "{}",
        group_list.reply
    );
    let p2p_list = dispatch(&bridge, &p2p("/resume 3"), "/resume 3").await;
    assert!(p2p_list.reply.contains("当前 cwd"), "{}", p2p_list.reply);
    assert!(
        p2p_list.reply.contains("无法列出历史会话"),
        "{}",
        p2p_list.reply
    );
    assert!(p2p_list.reply.contains("sess-dir"), "{}", p2p_list.reply);

    // A missing cwd is rejected before a session is written.
    bridge
        .workspace_store()
        .lock()
        .await
        .set("oc_1", root.path().join("missing-dir"))
        .unwrap();
    let bad = dispatch(&bridge, &group("/resume use sess-x"), "/resume use sess-x").await;
    assert!(bad.reply.contains("工作目录不可用"), "{}", bad.reply);
    assert_eq!(bad.effect, CommandEffect::None);

    // Invalid ids never reach the session store.
    let invalid = dispatch(&bridge, &group("/resume use --evil"), "/resume use --evil").await;
    assert!(
        invalid.reply.contains("无效的 session id"),
        "{}",
        invalid.reply
    );
    assert_eq!(invalid.effect, CommandEffect::None);

    // No admin gate: an ordinary profile can resume (fresh state so no
    // migrated ScopeSettings cwd is present).
    let root2 = tempfile::tempdir().unwrap();
    let ordinary_cwd = root2.path().join("resume-workspace");
    fs::create_dir_all(&ordinary_cwd).unwrap();
    let ordinary = test_bridge(root2.path(), plain_profile());
    ordinary
        .workspace_store()
        .lock()
        .await
        .set("oc_1", &ordinary_cwd)
        .unwrap();
    let outcome = dispatch(
        &ordinary,
        &message("group", "oc_1", "ou_visitor", "/resume use sess-user"),
        "/resume use sess-user",
    )
    .await;
    assert_eq!(outcome.reply, RESUME_APPLIED_REPLY);
}

#[tokio::test]
async fn cd_is_admin_gated_and_resets_the_scope_session() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), admin_profile());
    let cwd = root.path().join("old-cwd");
    fs::create_dir_all(&cwd).unwrap();
    let target = root.path().join("new-cwd");
    fs::create_dir_all(&target).unwrap();
    let old_cwd = cwd.to_string_lossy().into_owned();
    bridge
        .sessions
        .lock()
        .await
        .set("oc_1", "sess-old", &old_cwd)
        .unwrap();
    bridge
        .scope_settings_store()
        .lock()
        .await
        .set(
            "oc_1",
            ScopeSettings {
                project_name: Some("old-project".into()),
                cwd: Some(old_cwd.clone()),
                agent_id: Some(AgentKind::Claude),
                model: Some("claude-sonnet-5".into()),
                effort: Some("high".into()),
                ..Default::default()
            },
        )
        .unwrap();

    // A live run is interrupted before the cwd/session swap.
    let live = bridge.spawn_tracked("oc_1", std::future::pending::<()>());
    let text = format!("/cd {}", target.display());
    let outcome = dispatch(&bridge, &group(&text), &text).await;

    let canonical = target.canonicalize().unwrap();
    assert!(
        outcome.reply.contains("session 已重置"),
        "{}",
        outcome.reply
    );
    assert!(
        outcome
            .reply
            .contains(&format!("`{}`", canonical.display())),
        "{}",
        outcome.reply
    );
    match outcome.effect {
        CommandEffect::WorkspaceCwd { ref scope, ref cwd } => {
            assert_eq!(scope, "oc_1");
            assert_eq!(cwd, &canonical.to_string_lossy());
        }
        other => panic!("unexpected effect: {other:?}"),
    }
    assert_eq!(
        bridge
            .workspace_store()
            .lock()
            .await
            .cwd_for("oc_1")
            .map(str::to_string),
        Some(canonical.to_string_lossy().into_owned())
    );
    let synced = bridge
        .scope_settings_store()
        .lock()
        .await
        .get("oc_1")
        .cloned()
        .expect("scope settings");
    assert_eq!(
        synced.cwd.as_deref(),
        Some(canonical.to_string_lossy().as_ref())
    );
    assert_eq!(synced.project_name, None);
    assert_eq!(synced.agent_id, Some(AgentKind::Claude));
    assert_eq!(synced.model.as_deref(), Some("claude-sonnet-5"));
    assert_eq!(synced.effort.as_deref(), Some("high"));
    assert_eq!(
        bridge.resolve_effective_settings("oc_1", false).await.cwd,
        canonical
    );
    assert_eq!(
        bridge
            .sessions
            .lock()
            .await
            .resume_for("oc_1", &canonical.to_string_lossy()),
        None,
        "the cwd swap must reset the session"
    );
    let error = tokio::time::timeout(Duration::from_secs(2), live)
        .await
        .expect("interrupted run finishes")
        .expect_err("interrupt aborts a tracked run");
    assert!(error.is_cancelled());
}

#[tokio::test]
async fn cd_denies_non_admins_before_touching_state() {
    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("admin-only");
    fs::create_dir_all(&target).unwrap();
    assert_admin_denied(root.path(), &format!("/cd {}", target.display())).await;
}

#[tokio::test]
async fn clear_and_reset_interrupt_clear_context_and_keep_settings() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), plain_profile());
    let cwd = root.path().join("new-cwd");
    fs::create_dir_all(&cwd).unwrap();
    let cwd = cwd.to_string_lossy().into_owned();
    bridge
        .sessions
        .lock()
        .await
        .set("oc_1", "sess-live", &cwd)
        .unwrap();
    bridge
        .sessions
        .lock()
        .await
        .set_idle_timeout_minutes("oc_1", 15)
        .unwrap();
    let saved_settings = ScopeSettings {
        project_name: Some("saved".into()),
        cwd: Some(cwd.clone()),
        agent_id: Some(AgentKind::Claude),
        model: Some("claude-sonnet-5".into()),
        effort: Some("high".into()),
        created_at: Some(42),
        created_by: Some("ou_admin".into()),
        display_locale: None,
    };
    bridge
        .scope_settings_store()
        .lock()
        .await
        .set("oc_1", saved_settings.clone())
        .unwrap();
    let generation = bridge.scope_generation("oc_1");

    let live = bridge.spawn_tracked("oc_1", std::future::pending::<()>());
    let outcome = dispatch(&bridge, &group("/clear"), "/clear").await;
    assert_eq!(
        outcome.reply,
        "已中断当前任务并清空上下文，会话设置已保留。"
    );
    assert!(matches!(
        outcome.effect,
        CommandEffect::SessionReset { ref scope } if scope == "oc_1"
    ));
    let error = tokio::time::timeout(Duration::from_secs(2), live)
        .await
        .expect("interrupted run finishes")
        .expect_err("interrupt aborts a tracked run");
    assert!(error.is_cancelled());
    assert_eq!(bridge.sessions.lock().await.resume_for("oc_1", &cwd), None);
    assert_eq!(
        bridge.sessions.lock().await.idle_timeout_minutes("oc_1"),
        Some(15)
    );
    assert_eq!(
        bridge.scope_settings_store().lock().await.get("oc_1"),
        Some(&saved_settings)
    );

    // A run that started before `/clear` finishes later: its save is
    // rejected because the scope generation moved on.
    assert!(
            !bridge
                .save_scope_session_if_current(
                    "oc_1",
                    AgentKind::Claude,
                    "sess-late",
                    &cwd,
                    generation,
                )
                .await
        );
    assert_eq!(
        bridge.sessions.lock().await.resume_for("oc_1", &cwd),
        None,
        "a finished run must not resurrect the cleared session"
    );

    // `/reset` is the legacy alias for the same clear-context operation.
    bridge
        .sessions
        .lock()
        .await
        .set_agent("oc_1", AgentKind::Claude, "sess-reset", &cwd)
        .unwrap();
    let idle = dispatch(&bridge, &group("/reset"), "/reset").await;
    assert_eq!(idle.reply, "已清空上下文，会话设置已保留。");
    assert!(matches!(
        idle.effect,
        CommandEffect::SessionReset { ref scope } if scope == "oc_1"
    ));
    assert_eq!(bridge.sessions.lock().await.resume_for("oc_1", &cwd), None);
    assert_eq!(
        bridge.scope_settings_store().lock().await.get("oc_1"),
        Some(&saved_settings)
    );
}

#[tokio::test]
async fn resume_accepts_codex_threads_now() {
    let root = tempfile::tempdir().unwrap();
    let profile = ProfileConfig {
        agent_kind: AgentKind::Codex,
        access: Some(Access {
            admins: vec!["ou_admin".into()],
            ..Access::default()
        }),
        ..ProfileConfig::default()
    };
    let bridge = test_bridge(root.path(), profile);
    let cwd = root.path().join("workspace");
    std::fs::create_dir_all(&cwd).unwrap();
    // The store canonicalizes paths; compare against the same form
    // (`/private/var` on macOS, a verbatim prefix on Windows).
    let cwd = std::fs::canonicalize(&cwd).unwrap();
    bridge
        .workspace_store()
        .lock()
        .await
        .set("oc_1", &cwd)
        .unwrap();

    let cwd_text = cwd.to_string_lossy().to_string();
    let outcome = dispatch(
        &bridge,
        &group("/resume use thread-1"),
        "/resume use thread-1",
    )
    .await;
    assert_eq!(outcome.reply, RESUME_APPLIED_REPLY);
    assert!(matches!(
        outcome.effect,
        CommandEffect::SessionResumed { ref scope, ref session_id, ref cwd }
            if scope == "oc_1" && session_id == "thread-1" && cwd == &cwd_text
    ));
    assert_eq!(
        bridge.sessions.lock().await.resume_for_agent(
            "oc_1",
            AgentKind::Codex,
            &cwd.to_string_lossy()
        ),
        Some("thread-1")
    );
}

#[tokio::test]
async fn timeout_display_set_off_default_and_targeted_scope() {
    let root = tempfile::tempdir().unwrap();
    let mut profile = admin_profile();
    profile
        .preferences
        .get_or_insert_with(Preferences::default)
        .run_idle_timeout_minutes = Some(30);
    let bridge = test_bridge(root.path(), profile);

    let shown = dispatch(&bridge, &group("/timeout"), "/timeout").await;
    assert!(
        shown.reply.contains("探活:跟随全局(30 分钟)"),
        "{}",
        shown.reply
    );
    assert!(shown.reply.contains("用法:"), "{}", shown.reply);

    let set = dispatch(&bridge, &group("/timeout 15"), "/timeout 15").await;
    assert!(set.reply.contains("已设为 15 分钟"), "{}", set.reply);
    assert_eq!(
        bridge.sessions.lock().await.idle_timeout_minutes("oc_1"),
        Some(15)
    );
    assert_eq!(
        set.effect,
        CommandEffect::TimeoutOverride {
            scope: "oc_1".into(),
            minutes: Some(15)
        }
    );

    let shown = dispatch(&bridge, &group("/timeout"), "/timeout").await;
    assert!(shown.reply.contains("探活:15 分钟"), "{}", shown.reply);

    let off = dispatch(&bridge, &group("/timeout off"), "/timeout off").await;
    assert!(
        off.reply.contains("已关闭当前 session 的探活"),
        "{}",
        off.reply
    );
    assert_eq!(
        bridge.sessions.lock().await.idle_timeout_minutes("oc_1"),
        Some(0)
    );

    let shown = dispatch(&bridge, &group("/timeout"), "/timeout").await;
    assert!(
        shown.reply.contains("已关闭（当前 session）"),
        "{}",
        shown.reply
    );

    let cleared = dispatch(&bridge, &group("/timeout default"), "/timeout default").await;
    assert!(
        cleared
            .reply
            .contains("已清除 session 覆盖,回退到全局(30 分钟)"),
        "{}",
        cleared.reply
    );
    assert_eq!(
        bridge.sessions.lock().await.idle_timeout_minutes("oc_1"),
        None
    );
    let nothing = dispatch(&bridge, &group("/timeout default"), "/timeout default").await;
    assert!(
        nothing.reply.contains("本来就没设过覆盖"),
        "{}",
        nothing.reply
    );

    let invalid = dispatch(&bridge, &group("/timeout 999"), "/timeout 999").await;
    assert_eq!(
        invalid.reply,
        "❌ 用法:`/timeout <1-120>` / `/timeout off` / `/timeout default`"
    );
    assert_eq!(
        bridge.sessions.lock().await.idle_timeout_minutes("oc_1"),
        None
    );

    // Explicit comment scopes are admin-only.
    let comment = dispatch(
        &bridge,
        &group("/timeout comment:abc 2"),
        "/timeout comment:abc 2",
    )
    .await;
    assert!(comment.reply.contains("已设为 2 分钟"), "{}", comment.reply);
    assert_eq!(
        bridge
            .sessions
            .lock()
            .await
            .idle_timeout_minutes("comment:abc"),
        Some(2)
    );

    let outsider_root = tempfile::tempdir().unwrap();
    let outsider = test_bridge(outsider_root.path(), plain_profile());
    let denied = dispatch(
        &outsider,
        &message("group", "oc_1", "ou_visitor", "/timeout comment:abc 2"),
        "/timeout comment:abc 2",
    )
    .await;
    assert_eq!(denied.reply, "❌ 指定 scope 设置 timeout 仅管理员可用。");
    assert_eq!(
        outsider
            .sessions
            .lock()
            .await
            .idle_timeout_minutes("comment:abc"),
        None
    );
}

#[tokio::test]
async fn ws_manages_named_aliases_for_the_scope_and_work_is_an_alias() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), admin_profile());
    let cwd = root.path().join("workspace");
    std::fs::create_dir_all(&cwd).unwrap();
    // Match the canonical form the store persists (`/private/var` on
    // macOS, a verbatim prefix on Windows).
    let cwd = std::fs::canonicalize(&cwd).unwrap();
    bridge
        .workspace_store()
        .lock()
        .await
        .set("oc_1", &cwd)
        .unwrap();

    let saved = dispatch(&bridge, &group("/ws save main"), "/ws save main").await;
    assert!(
        saved.reply.contains("工作目录别名已保存：`main`"),
        "{}",
        saved.reply
    );
    {
        let projects_store = bridge.projects_store();
        let projects = projects_store.lock().await;
        let entry = projects.get("main").expect("project synced from /ws save");
        assert_eq!(entry.realpath, cwd.to_string_lossy());
        assert_eq!(entry.path, cwd.to_string_lossy());
    }
    match saved.effect {
        CommandEffect::WorkspaceAliasSaved {
            ref name,
            cwd: ref saved_cwd,
        } => {
            assert_eq!(name, "main");
            assert_eq!(saved_cwd, &cwd.to_string_lossy());
        }
        other => panic!("unexpected effect: {other:?}"),
    }
    let keys = bridge.workspace_store().lock().await.list_named();
    let key = keys.keys().next().expect("scoped alias");
    assert!(key.contains(WORKSPACE_NAME_SEPARATOR), "{key}");
    assert!(key.contains("test"), "{key}");
    assert!(key.contains("oc_1"), "{key}");

    let listed = dispatch(&bridge, &group("/ws list"), "/ws list").await;
    assert!(listed.reply.contains("当前 cwd："), "{}", listed.reply);
    assert!(listed.reply.contains("**main**"), "{}", listed.reply);
    assert!(listed.reply.contains("已保存项目"), "{}", listed.reply);
    assert!(listed.reply.contains("← 当前"), "{}", listed.reply);
    assert_eq!(listed.effect, CommandEffect::None);

    // `/ws use` validates and canonicalizes the target, resets state.
    bridge
        .workspace_store()
        .lock()
        .await
        .set("oc_1", root.path().join("elsewhere"))
        .unwrap();
    bridge
        .sessions
        .lock()
        .await
        .set("oc_1", "old-session", &cwd.to_string_lossy())
        .unwrap();
    let used = dispatch(&bridge, &group("/ws use main"), "/ws use main").await;
    assert!(used.reply.contains("已切换到 `main`"), "{}", used.reply);
    assert_eq!(
        bridge.workspace_store().lock().await.cwd_for("oc_1"),
        Some(cwd.to_string_lossy().as_ref())
    );
    {
        let settings_store = bridge.scope_settings_store();
        let scopes = settings_store.lock().await;
        let scoped = scopes.get("oc_1").expect("scope settings synced");
        assert_eq!(scoped.cwd.as_deref(), Some(cwd.to_string_lossy().as_ref()));
        assert_eq!(scoped.project_name, None);
    }
    assert_eq!(
        bridge
            .sessions
            .lock()
            .await
            .resume_for("oc_1", &cwd.to_string_lossy()),
        None
    );

    // Aliases saved under another owner segment (the TypeScript bridge
    // always knows the real bot owner) stay resolvable.
    let foreign_key = scoped_workspace_key("test", Some("ou_owner"), "oc_1", "shared");
    bridge
        .workspace_store()
        .lock()
        .await
        .save_named(&foreign_key, &cwd)
        .unwrap();
    let shared_use = dispatch(&bridge, &group("/ws use shared"), "/ws use shared").await;
    assert!(
        shared_use.reply.contains("已切换到 `shared`"),
        "{}",
        shared_use.reply
    );
    let shared_list = dispatch(&bridge, &group("/ws"), "/ws").await;
    assert!(
        shared_list.reply.contains("**shared**"),
        "{}",
        shared_list.reply
    );

    // Legacy (unscoped) aliases remain resolvable.
    bridge
        .workspace_store()
        .lock()
        .await
        .save_named("legacy", &cwd)
        .unwrap();
    let legacy_use = dispatch(&bridge, &group("/ws use legacy"), "/ws use legacy").await;
    assert!(
        legacy_use.reply.contains("已切换到 `legacy`"),
        "{}",
        legacy_use.reply
    );
    let legacy_list = dispatch(&bridge, &group("/ws"), "/ws").await;
    assert!(
        legacy_list.reply.contains("**legacy**"),
        "{}",
        legacy_list.reply
    );

    // `/work` is the same command with its own usage spelling.
    let work_list = dispatch(&bridge, &group("/work list"), "/work list").await;
    assert!(
        work_list.reply.contains("📂 工作目录"),
        "{}",
        work_list.reply
    );
    let work_usage = dispatch(&bridge, &group("/work nope"), "/work nope").await;
    assert!(
        work_usage.reply.contains("`/work ["),
        "{}",
        work_usage.reply
    );
    let work_save = dispatch(&bridge, &group("/work save second"), "/work save second").await;
    assert!(work_save.reply.contains("`second`"), "{}", work_save.reply);

    let removed = dispatch(&bridge, &group("/ws remove main"), "/ws remove main").await;
    assert!(
        removed.reply.contains("已删除工作目录别名"),
        "{}",
        removed.reply
    );
    assert!(
        !bridge
            .workspace_store()
            .lock()
            .await
            .list_named()
            .contains_key(key)
    );
    assert!(bridge.projects_store().lock().await.get("main").is_none());
    let missing = dispatch(&bridge, &group("/ws use missing"), "/ws use missing").await;
    assert!(
        missing.reply.contains("未找到工作目录别名"),
        "{}",
        missing.reply
    );
    let usage = dispatch(&bridge, &group("/ws save"), "/ws save").await;
    assert_eq!(usage.reply, "用法：`/ws save <name>`");

    assert_admin_denied(root.path(), "/ws").await;
}

#[tokio::test]
async fn session_show_is_open_but_modifications_require_admin() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), plain_profile());
    let cwd = root.path().join("show-ws");
    fs::create_dir_all(&cwd).unwrap();
    let cwd_text = cwd.canonicalize().unwrap().to_string_lossy().to_string();
    let settings = ScopeSettings {
        project_name: Some("demo".into()),
        cwd: Some(cwd_text.clone()),
        agent_id: Some(AgentKind::Claude),
        model: Some("claude-sonnet-5".into()),
        effort: Some("high".into()),
        ..Default::default()
    };
    bridge
        .scope_settings_store()
        .lock()
        .await
        .set("oc_1", settings.clone())
        .unwrap();
    bridge
        .projects_store()
        .lock()
        .await
        .upsert("demo", &cwd_text, &cwd_text, 1)
        .unwrap();
    bridge
        .sessions
        .lock()
        .await
        .set_agent("oc_1", AgentKind::Claude, "sess-123456789", &cwd_text)
        .unwrap();

    let shown = dispatch(&bridge, &group("/session"), "/session").await;
    assert_eq!(shown.effect, CommandEffect::None);
    for expected in [
        "当前会话设置",
        "项目: demo",
        "agent: Claude Code",
        "model: claude-sonnet-5",
        "effort: high",
        "上下文: 可恢复（sess-123…）",
        "机器人默认: agent",
        "可用 agents:",
    ] {
        assert!(
            shown.reply.contains(expected),
            "{expected}: {}",
            shown.reply
        );
    }
    assert!(!shown.reply.contains("sess-123456789"), "{}", shown.reply);

    for text in [
        "/session project /tmp",
        "/session model default",
        "/session effort default",
        "/session agent codex",
    ] {
        let outcome = dispatch(&bridge, &group(text), text).await;
        assert_eq!(outcome.reply, ADMIN_DENIED_REPLY, "{text}");
        assert_eq!(outcome.effect, CommandEffect::None, "{text}");
    }
    assert_eq!(
        bridge.scope_settings_store().lock().await.get("oc_1"),
        Some(&settings)
    );
}

#[tokio::test]
async fn session_project_switches_location_and_clears_context() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), admin_profile());
    let old = root.path().join("old-project");
    let new = root.path().join("new-project");
    fs::create_dir_all(&old).unwrap();
    fs::create_dir_all(&new).unwrap();
    let old_text = old.canonicalize().unwrap().to_string_lossy().to_string();
    let new_canonical = new.canonicalize().unwrap();
    let new_text = new_canonical.to_string_lossy().to_string();
    let initial = ScopeSettings {
        project_name: Some("old".into()),
        cwd: Some(old_text.clone()),
        agent_id: Some(AgentKind::Claude),
        model: Some("claude-sonnet-5".into()),
        effort: Some("high".into()),
        ..Default::default()
    };
    bridge
        .scope_settings_store()
        .lock()
        .await
        .set("oc_1", initial.clone())
        .unwrap();
    bridge
        .sessions
        .lock()
        .await
        .set_agent("oc_1", AgentKind::Claude, "sess-old", &old_text)
        .unwrap();

    let text = format!("/session project {}", new.display());
    let live = bridge.spawn_tracked("oc_1", std::future::pending::<()>());
    let changed = dispatch(&bridge, &group(&text), &text).await;
    assert!(
        changed.reply.contains("会话项目已切换"),
        "{}",
        changed.reply
    );
    assert!(changed.reply.contains("上下文已清空"), "{}", changed.reply);
    match changed.effect {
        CommandEffect::SessionProjectChanged {
            ref scope,
            ref cwd,
            project_name: None,
        } => {
            assert_eq!(scope, "oc_1");
            assert_eq!(cwd, &new_text);
        }
        other => panic!("unexpected effect: {other:?}"),
    }
    let stored = bridge
        .scope_settings_store()
        .lock()
        .await
        .get("oc_1")
        .cloned()
        .expect("synced settings");
    assert_eq!(stored.cwd.as_deref(), Some(new_text.as_str()));
    assert_eq!(stored.project_name, None);
    assert_eq!(stored.agent_id, Some(AgentKind::Claude));
    assert_eq!(stored.model.as_deref(), Some("claude-sonnet-5"));
    assert_eq!(stored.effort.as_deref(), Some("high"));
    assert_eq!(
        bridge.workspace_store().lock().await.cwd_for("oc_1"),
        Some(new_text.as_str())
    );
    assert_eq!(
        bridge.resolve_effective_settings("oc_1", false).await.cwd,
        new_canonical
    );
    assert_eq!(
        bridge
            .sessions
            .lock()
            .await
            .raw("oc_1")
            .and_then(|e| e.session_id.clone()),
        None
    );
    let error = tokio::time::timeout(Duration::from_secs(2), live)
        .await
        .expect("interrupted run finishes")
        .expect_err("interrupt aborts a tracked run");
    assert!(error.is_cancelled());

    // A saved project name resolves through ProjectStore and keeps its name.
    bridge
        .projects_store()
        .lock()
        .await
        .upsert("repo", &new_text, &new_text, 1)
        .unwrap();
    let by_name = dispatch(
        &bridge,
        &group("/session project repo"),
        "/session project repo",
    )
    .await;
    assert!(by_name.reply.contains("repo"), "{}", by_name.reply);
    match by_name.effect {
        CommandEffect::SessionProjectChanged {
            project_name: Some(ref name),
            ref cwd,
            ..
        } => {
            assert_eq!(name, "repo");
            assert_eq!(cwd, &new_text);
        }
        other => panic!("unexpected effect: {other:?}"),
    }
    let stored = bridge
        .scope_settings_store()
        .lock()
        .await
        .get("oc_1")
        .cloned()
        .expect("synced settings");
    assert_eq!(stored.project_name.as_deref(), Some("repo"));
    assert_eq!(stored.cwd.as_deref(), Some(new_text.as_str()));

    // Invalid targets fail before touching settings or interrupting a run.
    let live = bridge.spawn_tracked("oc_1", std::future::pending::<()>());
    let invalid = dispatch(
        &bridge,
        &group("/session project relative-path"),
        "/session project relative-path",
    )
    .await;
    assert!(invalid.reply.contains("绝对路径"), "{}", invalid.reply);
    assert_eq!(invalid.effect, CommandEffect::None);
    assert_eq!(
        bridge.scope_settings_store().lock().await.get("oc_1"),
        Some(&stored)
    );
    assert!(!live.is_finished());
    live.abort();
    let _ = live.await;
}

#[tokio::test]
async fn session_agent_validates_and_resets_invalid_options() {
    let root = tempfile::tempdir().unwrap();
    fake_executable(&root.path().join("nonexistent-agent"));
    let codex_binary = root.path().join("codex-bin");
    fake_executable(&codex_binary);
    let mut profile = admin_profile();
    profile.agents = Some(crate::config::AgentsConfig {
        enabled: Some(vec![AgentKind::Claude, AgentKind::Codex]),
        binaries: Some(BTreeMap::from([(
            AgentKind::Codex,
            codex_binary.to_string_lossy().to_string(),
        )])),
        ..Default::default()
    });
    let bridge = test_bridge(root.path(), profile);
    let cwd = root.path().join("agent-ws");
    fs::create_dir_all(&cwd).unwrap();
    let cwd_text = cwd.canonicalize().unwrap().to_string_lossy().to_string();
    let initial = ScopeSettings {
        project_name: None,
        cwd: Some(cwd_text.clone()),
        agent_id: Some(AgentKind::Claude),
        model: Some("claude-sonnet-5".into()),
        effort: Some("high".into()),
        ..Default::default()
    };
    bridge
        .scope_settings_store()
        .lock()
        .await
        .set("oc_1", initial.clone())
        .unwrap();
    bridge
        .sessions
        .lock()
        .await
        .set_agent("oc_1", AgentKind::Claude, "sess-old", &cwd_text)
        .unwrap();
    let live = bridge.spawn_tracked("oc_1", std::future::pending::<()>());

    let unknown = dispatch(
        &bridge,
        &group("/session agent bogus"),
        "/session agent bogus",
    )
    .await;
    assert!(unknown.reply.contains("未知 agent"), "{}", unknown.reply);
    assert_eq!(unknown.effect, CommandEffect::None);
    let disabled = dispatch(
        &bridge,
        &group("/session agent opencode"),
        "/session agent opencode",
    )
    .await;
    assert!(disabled.reply.contains("OpenCode"), "{}", disabled.reply);
    assert!(disabled.reply.contains("不可用"), "{}", disabled.reply);
    assert_eq!(disabled.effect, CommandEffect::None);
    assert_eq!(
        bridge.scope_settings_store().lock().await.get("oc_1"),
        Some(&initial)
    );
    assert!(!live.is_finished());

    let switched = dispatch(
        &bridge,
        &group("/session agent codex"),
        "/session agent codex",
    )
    .await;
    assert!(switched.reply.contains("Codex"), "{}", switched.reply);
    assert!(
        switched.reply.contains("上下文已清空"),
        "{}",
        switched.reply
    );
    assert!(
        switched.reply.contains("claude-sonnet-5"),
        "{}",
        switched.reply
    );
    assert!(switched.reply.contains("回落默认"), "{}", switched.reply);
    match switched.effect {
        CommandEffect::SessionAgentChanged { ref scope, agent } => {
            assert_eq!(scope, "oc_1");
            assert_eq!(agent, AgentKind::Codex);
        }
        other => panic!("unexpected effect: {other:?}"),
    }
    let stored = bridge
        .scope_settings_store()
        .lock()
        .await
        .get("oc_1")
        .cloned()
        .expect("synced settings");
    assert_eq!(stored.agent_id, Some(AgentKind::Codex));
    assert_eq!(stored.model, None);
    assert_eq!(stored.effort.as_deref(), Some("high"));
    assert_eq!(stored.cwd.as_deref(), Some(cwd_text.as_str()));
    assert_eq!(
        bridge
            .sessions
            .lock()
            .await
            .raw("oc_1")
            .and_then(|e| e.session_id.clone()),
        None
    );
    let error = tokio::time::timeout(Duration::from_secs(2), live)
        .await
        .expect("interrupted run finishes")
        .expect_err("interrupt aborts a tracked run");
    assert!(error.is_cancelled());

    // Unavailable agent (missing binary) keeps settings and does not interrupt.
    let root2 = tempfile::tempdir().unwrap();
    fake_executable(&root2.path().join("nonexistent-agent"));
    let mut profile2 = admin_profile();
    profile2.agents = Some(crate::config::AgentsConfig {
        enabled: Some(vec![AgentKind::Claude, AgentKind::Codex]),
        binaries: Some(BTreeMap::from([(
            AgentKind::Codex,
            root2
                .path()
                .join("missing-codex")
                .to_string_lossy()
                .to_string(),
        )])),
        ..Default::default()
    });
    let bridge2 = test_bridge(root2.path(), profile2);
    let cwd2 = root2.path().join("ws");
    fs::create_dir_all(&cwd2).unwrap();
    let cwd2_text = cwd2.canonicalize().unwrap().to_string_lossy().to_string();
    let initial2 = ScopeSettings {
        project_name: None,
        cwd: Some(cwd2_text.clone()),
        agent_id: Some(AgentKind::Claude),
        model: None,
        effort: None,
        ..Default::default()
    };
    bridge2
        .scope_settings_store()
        .lock()
        .await
        .set("oc_1", initial2.clone())
        .unwrap();
    let live2 = bridge2.spawn_tracked("oc_1", std::future::pending::<()>());
    let unavailable = dispatch(
        &bridge2,
        &group("/session agent codex"),
        "/session agent codex",
    )
    .await;
    assert!(unavailable.reply.contains("Codex"), "{}", unavailable.reply);
    assert!(
        unavailable.reply.contains("不可用"),
        "{}",
        unavailable.reply
    );
    assert_eq!(unavailable.effect, CommandEffect::None);
    assert_eq!(
        bridge2.scope_settings_store().lock().await.get("oc_1"),
        Some(&initial2)
    );
    assert!(!live2.is_finished());
    live2.abort();
    let _ = live2.await;
}

#[tokio::test]
async fn session_model_and_effort_validate_without_interrupting() {
    let root = tempfile::tempdir().unwrap();
    fake_executable(&root.path().join("nonexistent-agent"));
    let bridge = test_bridge(root.path(), admin_profile());
    let cwd = root.path().join("model-ws");
    fs::create_dir_all(&cwd).unwrap();
    let cwd_text = cwd.canonicalize().unwrap().to_string_lossy().to_string();
    let initial = ScopeSettings {
        project_name: None,
        cwd: Some(cwd_text.clone()),
        agent_id: Some(AgentKind::Claude),
        model: Some("claude-sonnet-5".into()),
        effort: Some("high".into()),
        ..Default::default()
    };
    bridge
        .scope_settings_store()
        .lock()
        .await
        .set("oc_1", initial.clone())
        .unwrap();
    bridge
        .sessions
        .lock()
        .await
        .set_agent("oc_1", AgentKind::Claude, "sess-keep", &cwd_text)
        .unwrap();
    let generation = bridge.scope_generation("oc_1");
    let live = bridge.spawn_tracked("oc_1", std::future::pending::<()>());

    let bad_model = dispatch(
        &bridge,
        &group("/session model no-such-model"),
        "/session model no-such-model",
    )
    .await;
    assert!(
        bad_model.reply.contains("不支持模型"),
        "{}",
        bad_model.reply
    );
    assert_eq!(bad_model.effect, CommandEffect::None);
    let bad_effort = dispatch(
        &bridge,
        &group("/session effort turbo"),
        "/session effort turbo",
    )
    .await;
    assert!(
        bad_effort.reply.contains("不支持思考强度"),
        "{}",
        bad_effort.reply
    );
    assert_eq!(bad_effort.effect, CommandEffect::None);
    assert_eq!(
        bridge.scope_settings_store().lock().await.get("oc_1"),
        Some(&initial)
    );
    assert!(!live.is_finished());

    let model = dispatch(
        &bridge,
        &group("/session model claude-opus-4-8"),
        "/session model claude-opus-4-8",
    )
    .await;
    assert!(model.reply.contains("claude-opus-4-8"), "{}", model.reply);
    assert!(model.reply.contains("未中断当前任务"), "{}", model.reply);
    assert!(matches!(
        model.effect,
        CommandEffect::SessionModelChanged { ref scope, model: Some(ref value) }
            if scope == "oc_1" && value == "claude-opus-4-8"
    ));
    {
        let settings_store = bridge.scope_settings_store();
        let store = settings_store.lock().await;
        let stored = store.get("oc_1").expect("settings");
        assert_eq!(stored.model.as_deref(), Some("claude-opus-4-8"));
        assert_eq!(stored.effort.as_deref(), Some("high"));
        assert_eq!(stored.agent_id, Some(AgentKind::Claude));
    }
    assert!(!live.is_finished());
    assert_eq!(
        bridge
            .sessions
            .lock()
            .await
            .resume_for_agent("oc_1", AgentKind::Claude, &cwd_text)
            .map(str::to_string),
        Some("sess-keep".to_string())
    );
    assert_eq!(bridge.scope_generation("oc_1"), generation);

    let default_model = dispatch(
        &bridge,
        &group("/session model default"),
        "/session model default",
    )
    .await;
    assert!(matches!(
        default_model.effect,
        CommandEffect::SessionModelChanged { model: None, .. }
    ));
    assert_eq!(
        bridge
            .scope_settings_store()
            .lock()
            .await
            .get("oc_1")
            .unwrap()
            .model,
        None
    );

    let effort = dispatch(
        &bridge,
        &group("/session effort max"),
        "/session effort max",
    )
    .await;
    assert!(effort.reply.contains("max"), "{}", effort.reply);
    assert!(matches!(
        effort.effect,
        CommandEffect::SessionEffortChanged { ref scope, effort: Some(ref value) }
            if scope == "oc_1" && value == "max"
    ));
    assert_eq!(
        bridge
            .scope_settings_store()
            .lock()
            .await
            .get("oc_1")
            .unwrap()
            .effort
            .as_deref(),
        Some("max")
    );
    assert!(!live.is_finished());
    assert_eq!(
        bridge
            .sessions
            .lock()
            .await
            .resume_for_agent("oc_1", AgentKind::Claude, &cwd_text)
            .map(str::to_string),
        Some("sess-keep".to_string())
    );
    assert_eq!(bridge.scope_generation("oc_1"), generation);

    let default_effort = dispatch(
        &bridge,
        &group("/session effort default"),
        "/session effort default",
    )
    .await;
    assert!(matches!(
        default_effort.effect,
        CommandEffect::SessionEffortChanged { effort: None, .. }
    ));
    assert_eq!(
        bridge
            .scope_settings_store()
            .lock()
            .await
            .get("oc_1")
            .unwrap()
            .effort,
        None
    );
    assert!(!live.is_finished());
    live.abort();
    let _ = live.await;
}

#[tokio::test]
async fn resume_uses_the_effective_agent_for_use_and_list() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), admin_profile());
    let cwd = root.path().join("resume-eff");
    fs::create_dir_all(&cwd).unwrap();
    let cwd_text = cwd.canonicalize().unwrap().to_string_lossy().to_string();
    bridge
        .scope_settings_store()
        .lock()
        .await
        .set(
            "oc_1",
            ScopeSettings {
                project_name: None,
                cwd: Some(cwd_text.clone()),
                agent_id: Some(AgentKind::Codex),
                model: None,
                effort: None,
                ..Default::default()
            },
        )
        .unwrap();
    let codex = dispatch(
        &bridge,
        &group("/resume use thread-1"),
        "/resume use thread-1",
    )
    .await;
    assert_eq!(codex.reply, RESUME_APPLIED_REPLY);
    assert!(matches!(
        codex.effect,
        CommandEffect::SessionResumed { ref session_id, .. } if session_id == "thread-1"
    ));
    let codex_list = dispatch(&bridge, &p2p("/resume"), "/resume").await;
    assert!(codex_list.reply.contains("Codex"), "{}", codex_list.reply);

    {
        let settings_store = bridge.scope_settings_store();
        let mut store = settings_store.lock().await;
        let mut settings = store.get("oc_1").cloned().expect("settings");
        settings.agent_id = Some(AgentKind::Claude);
        store.set("oc_1", settings).unwrap();
    }
    let claude = dispatch(
        &bridge,
        &group("/resume use sess-claude"),
        "/resume use sess-claude",
    )
    .await;
    assert_eq!(claude.reply, RESUME_APPLIED_REPLY);
    assert!(matches!(
        claude.effect,
        CommandEffect::SessionResumed { ref scope, ref session_id, ref cwd }
            if scope == "oc_1" && session_id == "sess-claude" && cwd == &cwd_text
    ));
    {
        let sessions = bridge.sessions.lock().await;
        assert_eq!(
            sessions.raw("oc_1").and_then(|entry| entry.agent_id),
            Some(AgentKind::Claude)
        );
        assert_eq!(
            sessions.resume_for_agent("oc_1", AgentKind::Claude, &cwd_text),
            Some("sess-claude")
        );
    }
    let claude_list = dispatch(&bridge, &p2p("/resume 3"), "/resume 3").await;
    assert!(
        claude_list.reply.contains("当前 agent：Claude Code"),
        "{}",
        claude_list.reply
    );
    assert!(
        claude_list.reply.contains("无法列出历史会话"),
        "{}",
        claude_list.reply
    );
}

#[tokio::test]
async fn new_session_wizard_next_form_callback_advances_to_step2() {
    use crate::domain::action::{
        CardActionContext, CardActionEvent, CardActionOperator, CardActionPayload,
    };

    let root = tempfile::tempdir().unwrap();
    fake_executable(&root.path().join("nonexistent-agent"));
    let bridge = test_bridge(root.path(), plain_profile());
    let mentioned = with_mentions(group("@Larkline /new"), &[("ou_bot", "Larkline", true)]);
    let context = crate::application::new_session::new_session_context_from_message(&mentioned);
    let opened = bridge
        .core
        .open_new_session_wizard(context)
        .await
        .expect("wizard opens");
    // CardKit 2.0 form submit buttons have no behaviors; Feishu sends only
    // action.name + form_value, not the button's old action value.
    let value = json!({});
    let action = CardActionEvent {
        operator: CardActionOperator {
            open_id: Some("ou_admin".into()),
            ..CardActionOperator::default()
        },
        action: CardActionPayload {
            value,
            form_value: Some(json!({
                "group_name": "wizard-test",
                "project": root.path().to_string_lossy(),
                "project_name": "",
            })),
            raw: json!({
                "name": "new_session_next",
                "tag": "button",
                "form_value": {
                    "group_name": "wizard-test",
                    "project": root.path().to_string_lossy(),
                    "project_name": "",
                },
            }),
        },
        card_context: Some(CardActionContext {
            open_chat_id: Some("oc_1".into()),
            open_message_id: Some(opened.message_id.clone()),
            ..CardActionContext::default()
        }),
        raw: json!({}),
    };
    let status = bridge.core.handle_card_action(&action).await;
    assert!(
        status
            .as_deref()
            .is_some_and(|text| text.contains("模型与思考强度")),
        "unexpected status: {status:?}"
    );
    let updated = bridge
        .platform
        .updated_cards
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    assert!(
        updated.iter().any(|id| id == &opened.message_id),
        "wizard card should be updated, got {updated:?}"
    );
    let wizard = bridge
        .core
        .new_session_broker()
        .get(&opened.request_id)
        .expect("wizard remains tracked");
    assert_eq!(wizard.step, crate::domain::new_session::WizardStep::Step2);
    let _followup = bridge
        .core
        .followup_card_for_form_submit(&action)
        .await
        .expect("callback ack should carry followup card");
}

#[tokio::test]
async fn at_bot_new_sends_wizard_card() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), plain_profile());
    let mentioned = with_mentions(group("@Larkline /new"), &[("ou_bot", "Larkline", true)]);
    bridge.core.handle_message(mentioned).await;
    let cards = bridge
        .platform
        .sent_cards
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    assert_eq!(cards.len(), 1, "expected one wizard card, got {cards:?}");
    let sent = bridge
        .platform
        .sent_text
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    assert!(
        sent.is_empty(),
        "wizard command should not send text: {sent:?}"
    );
}

#[tokio::test]
async fn new_session_wizard_agent_callback_switches_agent_and_returns_updated_card() {
    use crate::domain::action::{
        CardActionContext, CardActionEvent, CardActionOperator, CardActionPayload,
    };

    let root = tempfile::tempdir().unwrap();
    let claude_binary = root.path().join("claude-fake");
    let codex_binary = root.path().join("codex-fake");
    fake_executable(&claude_binary);
    fake_executable(&codex_binary);
    let mut profile = plain_profile();
    profile.agents = Some(crate::config::AgentsConfig {
        enabled: Some(vec![AgentKind::Claude, AgentKind::Codex]),
        binaries: Some(BTreeMap::from([
            (
                AgentKind::Claude,
                claude_binary.to_string_lossy().to_string(),
            ),
            (AgentKind::Codex, codex_binary.to_string_lossy().to_string()),
        ])),
        ..Default::default()
    });
    let bridge = test_bridge(root.path(), profile);
    let mentioned = with_mentions(group("@Larkline /new"), &[("ou_bot", "Larkline", true)]);
    let scope = crate::application::run::scope_key(&mentioned);
    let context = crate::application::new_session::new_session_context_from_message(&mentioned);
    let opened = bridge
        .core
        .open_new_session_wizard(context)
        .await
        .expect("wizard opens");
    let action_name = crate::application::new_session::WizardAction::SelectAgent {
        request_id: opened.request_id.clone(),
        value: "codex".to_string(),
    }
    .encode();
    let token = bridge.callback_token_for(&scope, &action_name);
    let value = json!({
        "__bridge_cb": true,
        "action": action_name,
        "scope": scope,
        "operator": "ou_admin",
        "request_id": opened.request_id,
        "token": token,
    });
    let action = CardActionEvent {
        operator: CardActionOperator {
            open_id: Some("ou_admin".into()),
            ..CardActionOperator::default()
        },
        action: CardActionPayload {
            value,
            form_value: None,
            raw: json!({}),
        },
        card_context: Some(CardActionContext {
            open_chat_id: Some("oc_1".into()),
            open_message_id: Some(opened.message_id.clone()),
            ..CardActionContext::default()
        }),
        raw: json!({}),
    };
    let status = bridge.core.handle_card_action(&action).await;
    assert!(
        status.as_deref().is_some_and(|text| text.contains("Codex")),
        "unexpected status: {status:?}"
    );
    let wizard = bridge
        .core
        .new_session_broker()
        .get(&opened.request_id)
        .expect("wizard remains tracked");
    assert_eq!(wizard.selected_agent, AgentKind::Codex);
    assert!(
        bridge
            .core
            .followup_card_for_wizard_callback(&action)
            .await
            .is_some(),
        "callback ack must carry the updated step 1 card"
    );
}

#[tokio::test]
async fn at_bot_slash_command_is_dispatched_instead_of_agent_prompt() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), plain_profile());
    let mentioned = with_mentions(
        group("@Larkline /new --nope"),
        &[("ou_bot", "Larkline", true)],
    );
    bridge.core.handle_message(mentioned).await;
    let sent = bridge
        .platform
        .sent_text
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    assert!(
        sent.iter().any(|(_, text)| text.contains("未知参数")),
        "{sent:?}"
    );
}

#[tokio::test]
async fn new_chat_alias_and_parse_errors_are_reported_without_network() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), plain_profile());
    let plain = dispatch(&bridge, &group("/new --nope"), "/new --nope").await;
    assert!(plain.reply.contains("未知参数"), "{}", plain.reply);
    assert!(!plain.reply.contains("迁移"), "{}", plain.reply);
    assert_eq!(plain.effect, CommandEffect::None);
    let alias = dispatch(&bridge, &group("/new chat --nope"), "/new chat --nope").await;
    assert!(alias.reply.contains("未知参数"), "{}", alias.reply);
    assert!(alias.reply.contains("迁移"), "{}", alias.reply);
    assert!(alias.reply.contains("/new"), "{}", alias.reply);
    assert_eq!(alias.effect, CommandEffect::None);
}

#[tokio::test]
async fn doctor_reports_effective_agent_project_and_registry_availability() {
    let root = tempfile::tempdir().unwrap();
    let codex_binary = root.path().join("codex-doctor");
    fake_executable(&codex_binary);
    let target = root.path().join("effective-workspace");
    fs::create_dir_all(&target).unwrap();
    let canonical = target.canonicalize().unwrap();
    let canonical_text = canonical.to_string_lossy().to_string();
    let mut profile = admin_profile();
    profile.agents = Some(crate::config::AgentsConfig {
        enabled: Some(vec![AgentKind::Claude, AgentKind::Codex]),
        binaries: Some(BTreeMap::from([(
            AgentKind::Codex,
            codex_binary.to_string_lossy().to_string(),
        )])),
        ..Default::default()
    });
    let bridge = test_bridge(root.path(), profile);
    bridge
        .projects_store()
        .lock()
        .await
        .upsert("demo", &canonical_text, &canonical_text, 1)
        .unwrap();
    bridge
        .scope_settings_store()
        .lock()
        .await
        .set(
            "oc_1",
            ScopeSettings {
                project_name: Some("demo".into()),
                cwd: None,
                agent_id: Some(AgentKind::Codex),
                ..Default::default()
            },
        )
        .unwrap();

    let outcome = dispatch(&bridge, &group("/doctor"), "/doctor").await;
    let reply = &outcome.reply;
    assert!(reply.contains("agent: Codex (codex)"), "{reply}");
    assert!(reply.contains("agent available: yes"), "{reply}");
    assert!(!reply.contains("agent: Claude Code"), "{reply}");
    assert!(reply.contains("project: demo"), "{reply}");
    assert!(
        reply.contains(&format!("workspace: {} (ok)", canonical.display())),
        "{reply}"
    );
    assert!(reply.contains("(found)"), "{reply}");
    assert_eq!(outcome.effect, CommandEffect::None);
}

#[tokio::test]
async fn migrated_scope_ws_use_and_session_project_override_legacy_cwd() {
    let root = tempfile::tempdir().unwrap();
    let legacy_dir = root.path().join("legacy-work");
    let alias_target = root.path().join("alias-target");
    let session_target = root.path().join("session-target");
    for dir in [&legacy_dir, &alias_target, &session_target] {
        fs::create_dir_all(dir).unwrap();
    }
    let legacy_text = legacy_dir.to_string_lossy().to_string();
    let bridge = test_bridge(root.path(), admin_profile());
    // State produced by CLI startup migration (tested in larkline-cli):
    // the legacy workspace cwd is copied into ScopeSettings.
    bridge
        .scope_settings_store()
        .lock()
        .await
        .set(
            "oc_1",
            ScopeSettings {
                cwd: Some(legacy_text.clone()),
                ..Default::default()
            },
        )
        .unwrap();
    bridge
        .workspace_store()
        .lock()
        .await
        .set("oc_1", &legacy_text)
        .unwrap();
    assert_eq!(
        bridge
            .scope_settings_store()
            .lock()
            .await
            .get("oc_1")
            .and_then(|settings| settings.cwd.clone()),
        Some(legacy_text)
    );

    let alias_canonical = alias_target.canonicalize().unwrap();
    let alias_text = alias_canonical.to_string_lossy().to_string();
    bridge
        .workspace_store()
        .lock()
        .await
        .save_named("migrated-alias", &alias_canonical)
        .unwrap();
    let used = dispatch(
        &bridge,
        &group("/ws use migrated-alias"),
        "/ws use migrated-alias",
    )
    .await;
    assert!(used.reply.contains("已切换到"), "{}", used.reply);
    {
        let settings_store = bridge.scope_settings_store();
        let scopes = settings_store.lock().await;
        let scoped = scopes.get("oc_1").expect("scope settings");
        assert_eq!(scoped.cwd.as_deref(), Some(alias_text.as_str()));
        assert_eq!(scoped.project_name, None);
    }
    assert_eq!(
        bridge.resolve_effective_settings("oc_1", false).await.cwd,
        alias_canonical
    );
    assert_eq!(
        bridge.workspace_store().lock().await.cwd_for("oc_1"),
        Some(alias_text.as_str())
    );

    let session_canonical = session_target.canonicalize().unwrap();
    let session_text = session_canonical.to_string_lossy().to_string();
    let text = format!("/session project {}", session_target.display());
    let changed = dispatch(&bridge, &group(&text), &text).await;
    assert!(
        changed.reply.contains("会话项目已切换"),
        "{}",
        changed.reply
    );
    {
        let settings_store = bridge.scope_settings_store();
        let scopes = settings_store.lock().await;
        let scoped = scopes.get("oc_1").expect("scope settings");
        assert_eq!(scoped.cwd.as_deref(), Some(session_text.as_str()));
        assert_eq!(scoped.project_name, None);
    }
    assert_eq!(
        bridge.resolve_effective_settings("oc_1", false).await.cwd,
        session_canonical
    );
    assert_eq!(
        bridge.workspace_store().lock().await.cwd_for("oc_1"),
        Some(session_text.as_str())
    );
}

#[tokio::test]
async fn session_agent_write_failure_preserves_old_state_and_live_run() {
    let root = tempfile::tempdir().unwrap();
    fake_executable(&root.path().join("nonexistent-agent"));
    let codex_binary = root.path().join("codex-bin");
    fake_executable(&codex_binary);
    let mut profile = admin_profile();
    profile.agents = Some(crate::config::AgentsConfig {
        enabled: Some(vec![AgentKind::Claude, AgentKind::Codex]),
        binaries: Some(BTreeMap::from([(
            AgentKind::Codex,
            codex_binary.to_string_lossy().to_string(),
        )])),
        ..Default::default()
    });
    let bridge = test_bridge(root.path(), profile);
    let cwd = root.path().join("agent-failure-ws");
    fs::create_dir_all(&cwd).unwrap();
    let cwd_text = cwd.canonicalize().unwrap().to_string_lossy().to_string();
    let initial = ScopeSettings {
        project_name: None,
        cwd: Some(cwd_text.clone()),
        agent_id: Some(AgentKind::Claude),
        model: Some("claude-sonnet-5".into()),
        effort: Some("high".into()),
        ..Default::default()
    };
    bridge
        .scope_settings_store()
        .lock()
        .await
        .set("oc_1", initial.clone())
        .unwrap();
    bridge
        .sessions
        .lock()
        .await
        .set_agent("oc_1", AgentKind::Claude, "sess-old", &cwd_text)
        .unwrap();
    let generation = bridge.scope_generation("oc_1");
    let live = bridge.spawn_tracked("oc_1", std::future::pending::<()>());
    bridge.scope_settings.fail_saves(true);

    let outcome = dispatch(
        &bridge,
        &group("/session agent codex"),
        "/session agent codex",
    )
    .await;
    assert!(
        outcome.reply.contains("保存会话设置失败"),
        "{}",
        outcome.reply
    );
    assert_eq!(outcome.effect, CommandEffect::None);
    assert_eq!(
        bridge.scope_settings_store().lock().await.get("oc_1"),
        Some(&initial)
    );
    assert_eq!(
        bridge
            .sessions
            .lock()
            .await
            .raw("oc_1")
            .and_then(|entry| entry.session_id.clone()),
        Some("sess-old".to_string())
    );
    assert_eq!(bridge.scope_generation("oc_1"), generation);
    assert!(
        !live.is_finished(),
        "write failure must not interrupt the run"
    );
    live.abort();
    let _ = live.await;
}

#[tokio::test]
async fn location_commands_roll_back_settings_when_workspace_save_fails() {
    for kind in ["cd", "session_project", "ws_use"] {
        let root = tempfile::tempdir().unwrap();
        let old = root.path().join("old-location");
        let new = root.path().join("new-location");
        fs::create_dir_all(&old).unwrap();
        fs::create_dir_all(&new).unwrap();
        let old_canonical = old.canonicalize().unwrap();
        let old_text = old_canonical.to_string_lossy().to_string();
        let new_canonical = new.canonicalize().unwrap();
        let bridge = test_bridge(root.path(), admin_profile());
        let initial = ScopeSettings {
            project_name: Some("old-project".into()),
            cwd: Some(old_text.clone()),
            agent_id: Some(AgentKind::Claude),
            model: Some("claude-sonnet-5".into()),
            effort: Some("high".into()),
            ..Default::default()
        };
        bridge
            .scope_settings_store()
            .lock()
            .await
            .set("oc_1", initial.clone())
            .unwrap();
        bridge
            .workspace_store()
            .lock()
            .await
            .set("oc_1", &old_canonical)
            .unwrap();
        bridge
            .sessions
            .lock()
            .await
            .set_agent("oc_1", AgentKind::Claude, "sess-old", &old_text)
            .unwrap();
        if kind == "ws_use" {
            bridge
                .workspace_store()
                .lock()
                .await
                .save_named("main", &new_canonical)
                .unwrap();
        }
        let live = bridge.spawn_tracked("oc_1", std::future::pending::<()>());
        bridge.workspaces.fail_saves(true);

        let text = match kind {
            "cd" => format!("/cd {}", new.display()),
            "session_project" => format!("/session project {}", new.display()),
            _ => "/ws use main".to_string(),
        };
        let outcome = dispatch(&bridge, &group(&text), &text).await;
        assert!(
            outcome.reply.contains("保存工作目录失败"),
            "{kind}: {}",
            outcome.reply
        );
        assert_eq!(outcome.effect, CommandEffect::None, "{kind}");
        assert_eq!(
            bridge.scope_settings_store().lock().await.get("oc_1"),
            Some(&initial),
            "{kind} must roll back scope settings"
        );
        assert_eq!(
            bridge.workspace_store().lock().await.cwd_for("oc_1"),
            Some(old_text.as_str()),
            "{kind} must keep the old workspace cwd"
        );
        assert_eq!(
            bridge
                .sessions
                .lock()
                .await
                .raw("oc_1")
                .and_then(|entry| entry.session_id.clone()),
            Some("sess-old".to_string()),
            "{kind} must preserve the session context"
        );
        assert!(
            !live.is_finished(),
            "{kind} persistence failure must not interrupt the run"
        );
        live.abort();
        let _ = live.await;
    }
}

#[tokio::test]
async fn ws_save_and_remove_roll_back_on_store_failures() {
    // /ws save: project write fails after alias write; alias is rolled back.
    let root = tempfile::tempdir().unwrap();
    let cwd = root.path().join("ws-save-cwd");
    fs::create_dir_all(&cwd).unwrap();
    let bridge = test_bridge(root.path(), admin_profile());
    bridge
        .workspace_store()
        .lock()
        .await
        .set("oc_1", cwd.canonicalize().unwrap())
        .unwrap();
    bridge.projects.fail_saves(true);
    let outcome = dispatch(&bridge, &group("/ws save main"), "/ws save main").await;
    assert!(outcome.reply.contains("保存项目失败"), "{}", outcome.reply);
    assert_eq!(outcome.effect, CommandEffect::None);
    let key = scoped_workspace_key("test", None, "oc_1", "main");
    assert!(
        bridge
            .workspace_store()
            .lock()
            .await
            .get_named(&key)
            .is_none()
    );
    assert!(bridge.projects_store().lock().await.get("main").is_none());

    // /ws save: workspace alias write fails first; project store untouched.
    let root2 = tempfile::tempdir().unwrap();
    let cwd2 = root2.path().join("ws-save-cwd2");
    fs::create_dir_all(&cwd2).unwrap();
    let bridge2 = test_bridge(root2.path(), admin_profile());
    bridge2
        .workspace_store()
        .lock()
        .await
        .set("oc_1", cwd2.canonicalize().unwrap())
        .unwrap();
    bridge2.workspaces.fail_saves(true);
    let outcome2 = dispatch(&bridge2, &group("/ws save main"), "/ws save main").await;
    assert!(
        outcome2.reply.contains("保存工作目录别名失败"),
        "{}",
        outcome2.reply
    );
    assert_eq!(outcome2.effect, CommandEffect::None);
    assert!(bridge2.projects_store().lock().await.get("main").is_none());
    assert!(
        bridge2
            .workspace_store()
            .lock()
            .await
            .get_named(&key)
            .is_none()
    );

    // /ws remove: alias removed, then project removal fails; alias restored.
    let root3 = tempfile::tempdir().unwrap();
    let cwd3 = root3.path().join("ws-remove-cwd");
    fs::create_dir_all(&cwd3).unwrap();
    let bridge3 = test_bridge(root3.path(), admin_profile());
    bridge3
        .workspace_store()
        .lock()
        .await
        .set("oc_1", cwd3.canonicalize().unwrap())
        .unwrap();
    let saved = dispatch(&bridge3, &group("/ws save main"), "/ws save main").await;
    assert!(saved.reply.contains("已保存"), "{}", saved.reply);
    bridge3.projects.fail_saves(true);
    let removed = dispatch(&bridge3, &group("/ws remove main"), "/ws remove main").await;
    assert!(removed.reply.contains("删除项目失败"), "{}", removed.reply);
    assert_eq!(removed.effect, CommandEffect::None);
    assert!(
        bridge3
            .workspace_store()
            .lock()
            .await
            .get_named(&key)
            .is_some()
    );
    assert!(bridge3.projects_store().lock().await.get("main").is_some());
}

#[tokio::test]
async fn ws_save_collision_and_remove_ownership_checks() {
    let root = tempfile::tempdir().unwrap();
    let p1 = root.path().join("project-one");
    let p2 = root.path().join("project-two");
    fs::create_dir_all(&p1).unwrap();
    fs::create_dir_all(&p2).unwrap();
    let p1 = p1.canonicalize().unwrap();
    let p2 = p2.canonicalize().unwrap();
    let p1_text = p1.to_string_lossy().to_string();
    let bridge = test_bridge(root.path(), admin_profile());

    bridge
        .workspace_store()
        .lock()
        .await
        .set("oc_a", &p1)
        .unwrap();
    let saved_a = dispatch(
        &bridge,
        &message("group", "oc_a", "ou_admin", "/ws save shared"),
        "/ws save shared",
    )
    .await;
    assert!(saved_a.reply.contains("已保存"), "{}", saved_a.reply);
    assert_eq!(
        bridge
            .projects_store()
            .lock()
            .await
            .get("shared")
            .map(|entry| entry.realpath.clone()),
        Some(p1_text.clone())
    );
    let key_a = scoped_workspace_key("test", None, "oc_a", "shared");
    let key_b = scoped_workspace_key("test", None, "oc_b", "shared");
    let key_c = scoped_workspace_key("test", None, "oc_c", "shared");
    assert!(
        bridge
            .workspace_store()
            .lock()
            .await
            .get_named(&key_a)
            .is_some()
    );

    // Same name at a different path from another scope is rejected.
    bridge
        .workspace_store()
        .lock()
        .await
        .set("oc_b", &p2)
        .unwrap();
    let conflict = dispatch(
        &bridge,
        &message("group", "oc_b", "ou_admin", "/ws save shared"),
        "/ws save shared",
    )
    .await;
    assert!(
        conflict.reply.contains("已被其他路径占用"),
        "{}",
        conflict.reply
    );
    assert_eq!(conflict.effect, CommandEffect::None);
    assert!(
        bridge
            .workspace_store()
            .lock()
            .await
            .get_named(&key_b)
            .is_none()
    );
    assert_eq!(
        bridge
            .projects_store()
            .lock()
            .await
            .get("shared")
            .map(|entry| entry.realpath.clone()),
        Some(p1_text.clone())
    );

    // Same name at the same path is idempotent for another scope.
    bridge
        .workspace_store()
        .lock()
        .await
        .set("oc_b", &p1)
        .unwrap();
    let idempotent = dispatch(
        &bridge,
        &message("group", "oc_b", "ou_admin", "/ws save shared"),
        "/ws save shared",
    )
    .await;
    assert!(idempotent.reply.contains("已保存"), "{}", idempotent.reply);
    assert!(
        bridge
            .workspace_store()
            .lock()
            .await
            .get_named(&key_b)
            .is_some()
    );

    // Removing from a scope without an alias must not delete the global project.
    bridge
        .workspace_store()
        .lock()
        .await
        .set("oc_c", &p2)
        .unwrap();
    let foreign_remove = dispatch(
        &bridge,
        &message("group", "oc_c", "ou_admin", "/ws remove shared"),
        "/ws remove shared",
    )
    .await;
    assert!(
        foreign_remove.reply.contains("未找到工作目录别名"),
        "{}",
        foreign_remove.reply
    );
    assert_eq!(foreign_remove.effect, CommandEffect::None);
    assert!(
        bridge
            .workspace_store()
            .lock()
            .await
            .get_named(&key_c)
            .is_none()
    );
    assert!(bridge.projects_store().lock().await.get("shared").is_some());

    // Removing one scope keeps the project while another scope still has the alias.
    let remove_a = dispatch(
        &bridge,
        &message("group", "oc_a", "ou_admin", "/ws remove shared"),
        "/ws remove shared",
    )
    .await;
    assert!(
        remove_a.reply.contains("已删除工作目录别名"),
        "{}",
        remove_a.reply
    );
    assert!(
        bridge
            .workspace_store()
            .lock()
            .await
            .get_named(&key_a)
            .is_none()
    );
    assert!(
        bridge
            .workspace_store()
            .lock()
            .await
            .get_named(&key_b)
            .is_some()
    );
    assert!(bridge.projects_store().lock().await.get("shared").is_some());

    // A project referenced by another scope's settings is kept on alias removal.
    bridge
        .scope_settings_store()
        .lock()
        .await
        .set(
            "oc_ref",
            ScopeSettings {
                project_name: Some("shared".into()),
                cwd: Some(p1_text.clone()),
                ..Default::default()
            },
        )
        .unwrap();
    let remove_b = dispatch(
        &bridge,
        &message("group", "oc_b", "ou_admin", "/ws remove shared"),
        "/ws remove shared",
    )
    .await;
    assert!(
        remove_b.reply.contains("已删除工作目录别名"),
        "{}",
        remove_b.reply
    );
    assert!(
        bridge
            .workspace_store()
            .lock()
            .await
            .get_named(&key_b)
            .is_none()
    );
    assert!(bridge.projects_store().lock().await.get("shared").is_some());
}

use async_trait::async_trait;

use crate::domain::capabilities::{
    AgentAvailability, AgentCapabilities, default_option, option, static_capabilities,
};
use crate::ports::agent::{AgentError, AgentRuntimeSnapshot, AgentSessionSummary};
use crate::test_support::TestAgentAdapter;
use larkline_kernel::domain::ConfigOption;

struct FakeOpenCodeAdapter {
    sessions: Vec<AgentSessionSummary>,
    list_error: Option<String>,
    snapshot: AgentRuntimeSnapshot,
}

#[async_trait]
impl TestAgentAdapter for FakeOpenCodeAdapter {
    fn kind(&self) -> AgentKind {
        AgentKind::Opencode
    }

    async fn availability(&self) -> AgentAvailability {
        AgentAvailability::available(PathBuf::from("/fake/opencode"))
    }

    async fn capabilities(&self, _project: Option<&Path>) -> AgentCapabilities {
        let mut capabilities = static_capabilities(AgentKind::Opencode);
        capabilities.models = vec![default_option(), option("p/m2", "Model 2")];
        capabilities.efforts = vec![default_option(), option("high", "High")];
        capabilities
    }

    async fn list_sessions(&self, _cwd: &Path) -> Result<Vec<AgentSessionSummary>, AgentError> {
        if let Some(error) = self.list_error.as_deref() {
            return Err(AgentError::new(error.to_string()));
        }
        Ok(self.sessions.clone())
    }

    fn runtime_snapshot(
        &self,
        _project: Option<&Path>,
        _session_id: Option<&str>,
    ) -> AgentRuntimeSnapshot {
        self.snapshot.clone()
    }
}

fn fake_summary(id: &str, title: Option<&str>, updated_at: Option<i64>) -> AgentSessionSummary {
    fake_summary_with_source(id, title, updated_at, Some("opencode"))
}

fn fake_summary_with_source(
    id: &str,
    title: Option<&str>,
    updated_at: Option<i64>,
    source: Option<&str>,
) -> AgentSessionSummary {
    AgentSessionSummary {
        id: id.to_string(),
        title: title.map(str::to_string),
        updated_at,
        source: source.map(str::to_string),
    }
}

fn fake_runtime_snapshot(running: bool) -> AgentRuntimeSnapshot {
    AgentRuntimeSnapshot {
        runtime_started: Some(running),
        version: Some("opencode test 1.2.3".into()),
        transport: Some(larkline_kernel::domain::AgentTransport::AcpStdio),
        current_model: Some("p/m2".into()),
        current_effort: Some("high".into()),
        config_options: vec![
            ConfigOption {
                id: "model".into(),
                name: "Model".into(),
                current: Some("p/m2".into()),
                choices: Vec::new(),
            },
            ConfigOption {
                id: "effort".into(),
                name: "Effort".into(),
                current: Some("high".into()),
                choices: Vec::new(),
            },
        ],
    }
}

#[tokio::test]
async fn resume_list_and_use_work_for_opencode_history() {
    use crate::domain::action::{
        CardActionContext, CardActionEvent, CardActionOperator, CardActionPayload,
    };
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), admin_profile());
    let cwd = root.path().join("oc-history");
    fs::create_dir_all(&cwd).unwrap();
    let cwd_text = cwd.canonicalize().unwrap().to_string_lossy().to_string();
    bridge
        .scope_settings_store()
        .lock()
        .await
        .set(
            "oc_1",
            ScopeSettings {
                project_name: None,
                cwd: Some(cwd_text.clone()),
                agent_id: Some(AgentKind::Opencode),
                model: None,
                effort: None,
                ..Default::default()
            },
        )
        .unwrap();
    bridge
        .agent_registry()
        .register(Arc::new(FakeOpenCodeAdapter {
            sessions: vec![
                fake_summary("ses_b", Some("Beta  title"), Some(1_000)),
                fake_summary("ses_a", Some("Alpha"), Some(2_000)),
                fake_summary("ses_c", None, None),
            ],
            list_error: None,
            snapshot: fake_runtime_snapshot(false),
        }));

    let listed = dispatch(&bridge, &p2p("/resume 2"), "/resume 2").await;
    assert!(
        listed.reply.contains("当前 agent：OpenCode"),
        "{}",
        listed.reply
    );
    assert!(listed.reply.contains("最近 2 个会话"), "{}", listed.reply);
    assert!(
        listed.reply.contains("1. `ses_a` — Alpha"),
        "{}",
        listed.reply
    );
    assert!(
        listed.reply.contains("2. `ses_b` — Beta title"),
        "{}",
        listed.reply
    );
    assert!(!listed.reply.contains("ses_c"), "{}", listed.reply);

    let (page_one, page_buttons) =
        super::admin::build_resume_page_filtered(&bridge.core, "oc_1", 2, 1, None).await;
    assert!(page_one.contains("ses_a"), "{page_one}");
    assert!(page_buttons.iter().any(|button| button.label == "下一页"));
    assert!(
        page_buttons
            .iter()
            .any(|button| button.label.starts_with("恢复 "))
    );
    let next_button = page_buttons
        .iter()
        .find(|button| button.label == "下一页")
        .expect("next-page button");
    assert_eq!(
        next_button
            .value
            .get("limit")
            .and_then(|value| value.as_u64()),
        Some(2),
        "page callback must preserve the requested page size"
    );
    let page_result = super::handle_resume_card_action(
        &bridge.core,
        "oc_1",
        "resume_page",
        next_button.value.as_object().expect("next button object"),
        None,
    )
    .await;
    assert_eq!(page_result.as_deref(), Some("已加载第 2 页"));
    let page_action = CardActionEvent {
        operator: CardActionOperator::default(),
        action: CardActionPayload {
            value: next_button.value.clone(),
            form_value: None,
            raw: json!({}),
        },
        card_context: Some(CardActionContext {
            open_chat_id: Some("oc_1".into()),
            ..CardActionContext::default()
        }),
        raw: json!({}),
    };
    assert!(
        bridge
            .core
            .followup_card_for_resume_callback(&page_action)
            .await
            .is_some(),
        "page callback ack must carry updated resume card"
    );
    let (page_two, page_two_buttons) =
        super::admin::build_resume_page_filtered(&bridge.core, "oc_1", 2, 2, None).await;
    assert!(page_two.contains("ses_c"), "{page_two}");
    assert!(
        page_two_buttons
            .iter()
            .any(|button| button.label == "上一页")
    );

    let group_list = dispatch(&bridge, &group("/resume"), "/resume").await;
    assert!(
        group_list.card.is_some(),
        "group /resume must return an interactive card"
    );
    assert!(
        group_list.reply.contains("ses_a") && group_list.reply.contains("恢复"),
        "{}",
        group_list.reply
    );

    let applied = dispatch(&bridge, &group("/resume use ses_c"), "/resume use ses_c").await;
    assert_eq!(applied.reply, RESUME_APPLIED_REPLY);
    assert_eq!(
        bridge
            .sessions
            .lock()
            .await
            .resume_for_agent("oc_1", AgentKind::Opencode, &cwd_text),
        Some("ses_c")
    );

    let use_value = serde_json::json!({ "session_id": "ses_a" });
    let resumed = super::handle_resume_card_action(
        &bridge.core,
        "oc_1",
        "resume_use",
        use_value.as_object().expect("use value object"),
        None,
    )
    .await;
    assert!(
        resumed
            .as_deref()
            .is_some_and(|text| text.contains("ses_a"))
    );
    assert_eq!(
        bridge
            .sessions
            .lock()
            .await
            .resume_for_agent("oc_1", AgentKind::Opencode, &cwd_text),
        Some("ses_a")
    );
    let use_button = page_buttons
        .iter()
        .find(|button| button.label.contains("ses_a"))
        .expect("restore button for ses_a");
    let use_action = CardActionEvent {
        operator: CardActionOperator::default(),
        action: CardActionPayload {
            value: use_button.value.clone(),
            form_value: None,
            raw: json!({}),
        },
        card_context: Some(CardActionContext {
            open_chat_id: Some("oc_1".into()),
            ..CardActionContext::default()
        }),
        raw: json!({}),
    };
    assert!(
        bridge
            .core
            .followup_card_for_resume_callback(&use_action)
            .await
            .is_some(),
        "resume callback ack must carry confirmation card"
    );
}

#[tokio::test]
async fn resume_list_for_opencode_surfaces_adapter_errors() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), admin_profile());
    let cwd = root.path().join("oc-history-error");
    fs::create_dir_all(&cwd).unwrap();
    let cwd_text = cwd.canonicalize().unwrap().to_string_lossy().to_string();
    bridge
        .scope_settings_store()
        .lock()
        .await
        .set(
            "oc_1",
            ScopeSettings {
                project_name: None,
                cwd: Some(cwd_text),
                agent_id: Some(AgentKind::Opencode),
                model: None,
                effort: None,
                ..Default::default()
            },
        )
        .unwrap();
    bridge
        .agent_registry()
        .register(Arc::new(FakeOpenCodeAdapter {
            sessions: Vec::new(),
            list_error: Some("OpenCode 不可用：missing binary".into()),
            snapshot: fake_runtime_snapshot(false),
        }));
    let listed = dispatch(&bridge, &p2p("/resume"), "/resume").await;
    assert!(
        listed.reply.contains("无法列出历史会话"),
        "{}",
        listed.reply
    );
    assert!(listed.reply.contains("missing binary"), "{}", listed.reply);
}

#[tokio::test]
async fn session_show_model_validation_and_doctor_expose_dynamic_options_and_runtime_status() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), admin_profile());
    let cwd = root.path().join("oc-status");
    fs::create_dir_all(&cwd).unwrap();
    let cwd_text = cwd.canonicalize().unwrap().to_string_lossy().to_string();
    bridge
        .scope_settings_store()
        .lock()
        .await
        .set(
            "oc_1",
            ScopeSettings {
                project_name: None,
                cwd: Some(cwd_text.clone()),
                agent_id: Some(AgentKind::Opencode),
                model: Some("p/m2".into()),
                effort: Some("high".into()),
                ..Default::default()
            },
        )
        .unwrap();
    bridge
        .sessions
        .lock()
        .await
        .set_agent("oc_1", AgentKind::Opencode, "sess-123456789", &cwd_text)
        .unwrap();
    bridge
        .agent_registry()
        .register(Arc::new(FakeOpenCodeAdapter {
            sessions: Vec::new(),
            list_error: None,
            snapshot: fake_runtime_snapshot(true),
        }));

    let shown = dispatch(&bridge, &group("/session"), "/session").await;
    for expected in [
        "runtime: running",
        "model 可选: 跟随默认（不指定）, `p/m2`",
        "effort 可选: 跟随默认（不指定）, `high`",
        "config options: model=p/m2, effort=high",
    ] {
        assert!(
            shown.reply.contains(expected),
            "{expected}: {}",
            shown.reply
        );
    }
    assert!(!shown.reply.contains("sess-123456789"));

    let changed = dispatch(
        &bridge,
        &group("/session model p/m2"),
        "/session model p/m2",
    )
    .await;
    assert!(
        changed.reply.contains("会话模型已更新为"),
        "{}",
        changed.reply
    );
    let rejected = dispatch(
        &bridge,
        &group("/session model unknown"),
        "/session model unknown",
    )
    .await;
    assert!(
        rejected.reply.contains("无法修改模型"),
        "{}",
        rejected.reply
    );
    assert!(
        rejected.reply.contains("OpenCode 不支持模型"),
        "{}",
        rejected.reply
    );

    let doctor = dispatch(&bridge, &group("/doctor"), "/doctor").await;
    for expected in [
        "agent: OpenCode (opencode)",
        "agent version: opencode test 1.2.3",
        "runtime: running",
        "session: sess-123… (cwd:",
        "model/effort: p/m2 / high",
        "model options:",
        "config options: model=p/m2, effort=high",
    ] {
        assert!(
            doctor.reply.contains(expected),
            "{expected}: {}",
            doctor.reply
        );
    }
}

#[tokio::test]
async fn maintenance_cleanup_updates_status_metrics_and_doctor() {
    use crate::application::retention::DurableCleanupPolicy;
    use crate::domain::durable::OutboxEntry;
    use crate::domain::durable::OutboxStatus;
    use crate::ports::durable::OutboxRepository;
    use chrono::{Duration as ChronoDuration, Utc};
    use larkline_kernel::domain::ProfileId;

    let root = tempfile::tempdir().unwrap();
    let mut profile = admin_profile();
    profile.preferences = Some(Preferences {
        session_retention_days: Some(1),
        outbox_audit_retention_days: Some(1),
        inbound_dedup_retention_days: Some(1),
        ..Preferences::default()
    });
    let bridge = test_bridge(root.path(), profile);
    let created = Utc::now() - ChronoDuration::days(2);
    let old_sent = OutboxEntry {
        id: "outbox-old-sent".into(),
        profile_id: ProfileId::new("test"),
        conversation_id: None,
        aggregate_id: "agg-old".into(),
        aggregate_version: 1,
        destination: "feishu:card".into(),
        payload: json!({}),
        status: OutboxStatus::Sent,
        attempts: 1,
        next_attempt_at: None,
        last_error: None,
        created_at: created,
        sent_at: Some(created),
    };
    OutboxRepository::enqueue(bridge.durable.as_ref(), &old_sent)
        .await
        .unwrap();

    let policy = bridge.core.durable_cleanup_policy();
    assert!(policy.is_enabled());
    assert_eq!(policy.session_days, 1);
    assert_eq!(policy.outbox_days, 1);
    assert_eq!(policy.inbound_days, 1);

    let (events, cleanup) = bridge.core.run_maintenance_once().await;
    assert!(events.is_ok());
    let cleanup = cleanup.unwrap().expect("cleanup report");
    assert_eq!(cleanup.outbox, 1);
    assert!(!cleanup.audit_deleted);
    assert!(
        OutboxRepository::get(bridge.durable.as_ref(), &old_sent.id)
            .await
            .unwrap()
            .is_none()
    );

    let status = bridge.core.retention_status();
    assert_eq!(status.last_cleanup.unwrap().outbox, 1);
    assert!(status.last_cleanup_error.is_none());
    let metrics = bridge.core.metrics.snapshot();
    assert_eq!(metrics.cleanup_runs, 1);
    assert_eq!(metrics.cleanup_deleted_rows, 1);
    assert!(metrics.wal_checkpoints >= 1);
    assert_eq!(metrics.wal_checkpoint_failures, 0);
    let _ = DurableCleanupPolicy::from_profile(&bridge.core.live_profile());
}

#[tokio::test]
async fn maintenance_cleanup_batch_guard_skip_status_metrics_and_doctor() {
    use crate::application::retention::CleanupSkipReason;
    use crate::domain::durable::{OutboxEntry, OutboxStatus};
    use crate::ports::durable::OutboxRepository;
    use chrono::{Duration as ChronoDuration, Utc};
    use larkline_kernel::domain::ProfileId;

    let root = tempfile::tempdir().unwrap();
    let mut profile = admin_profile();
    profile.preferences = Some(Preferences {
        outbox_audit_retention_days: Some(1),
        cleanup_max_batch: Some(1),
        cleanup_on_startup: Some(false),
        ..Preferences::default()
    });
    let bridge = test_bridge(root.path(), profile);
    let created = Utc::now() - ChronoDuration::days(2);
    for index in 0..2 {
        let entry = OutboxEntry {
            id: format!("outbox-guard-{index}"),
            profile_id: ProfileId::new("test"),
            conversation_id: None,
            aggregate_id: format!("agg-guard-{index}"),
            aggregate_version: 1,
            destination: "feishu:card".into(),
            payload: json!({}),
            status: OutboxStatus::Sent,
            attempts: 1,
            next_attempt_at: None,
            last_error: None,
            created_at: created,
            sent_at: Some(created),
        };
        OutboxRepository::enqueue(bridge.durable.as_ref(), &entry)
            .await
            .unwrap();
    }

    let (_, cleanup) = bridge.core.run_maintenance_once().await;
    assert!(cleanup.unwrap().is_none(), "large batch must be skipped");
    let status = bridge.core.retention_status();
    assert_eq!(
        status.last_cleanup_skip,
        Some(CleanupSkipReason::BatchLimitExceeded {
            projected: 2,
            max: 1
        })
    );
    let metrics = bridge.core.metrics.snapshot();
    assert_eq!(metrics.cleanup_skipped_large_batches, 1);
    assert_eq!(metrics.cleanup_runs, 0);
    assert!(
        OutboxRepository::get(bridge.durable.as_ref(), "outbox-guard-0")
            .await
            .unwrap()
            .is_some()
    );
    let doctor = dispatch(&bridge, &group("/doctor"), "/doctor").await;
    assert!(
        doctor
            .reply
            .contains("cleanup: skipped (projected 2 rows exceeds max batch 1)"),
        "{}",
        doctor.reply
    );
    assert!(
        doctor.reply.contains("outbox_audit_retention_days=1")
            || doctor.reply.contains("max_batch=1"),
        "{}",
        doctor.reply
    );

    let (_, startup_cleanup) = bridge.core.run_startup_maintenance_once().await;
    assert!(startup_cleanup.unwrap().is_none());
    assert_eq!(
        bridge.core.retention_status().last_cleanup_skip,
        Some(CleanupSkipReason::StartupDisabled)
    );
}

#[tokio::test]
async fn coding_workflow_commands_are_control_plane_and_project_aware() {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    let git = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(args)
            .output()
            .expect("git available");
        assert!(
            status.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&status.stderr)
        );
    };
    git(&["init", "-q"]);
    git(&["config", "user.email", "test@example.com"]);
    git(&["config", "user.name", "Test"]);
    fs::write(repo.join("AGENTS.md"), "# agent\n").unwrap();
    fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    git(&["add", "AGENTS.md", "Cargo.toml"]);
    git(&["commit", "-q", "-m", "init"]);
    fs::write(repo.join("AGENTS.md"), "# changed\n").unwrap();

    let bridge = test_bridge(root.path(), plain_profile());
    bridge
        .workspace_store()
        .lock()
        .await
        .set("oc_1", repo.as_path())
        .unwrap();

    let task_list = dispatch(&bridge, &group("/task list"), "/task list").await;
    assert!(
        task_list.reply.contains("当前没有后台任务"),
        "{}",
        task_list.reply
    );
    let task_usage = dispatch(&bridge, &group("/task help"), "/task help").await;
    assert!(
        task_usage.reply.contains("/task <目标>"),
        "{}",
        task_usage.reply
    );

    let project = dispatch(&bridge, &group("/project"), "/project").await;
    assert!(project.reply.contains("项目上下文"), "{}", project.reply);
    assert!(project.reply.contains("AGENTS.md"), "{}", project.reply);
    assert!(project.reply.contains("Cargo.toml"), "{}", project.reply);

    let diff = dispatch(&bridge, &group("/diff"), "/diff").await;
    assert!(diff.reply.contains("Diff review"), "{}", diff.reply);
    assert!(diff.reply.contains("AGENTS.md"), "{}", diff.reply);
    assert!(diff.reply.contains("unstaged"), "{}", diff.reply);

    let no_repo = tempfile::tempdir().unwrap();
    let other = test_bridge(no_repo.path(), plain_profile());
    let diff = dispatch(&other, &group("/diff"), "/diff").await;
    assert!(diff.reply.contains("Diff review"), "{}", diff.reply);
    assert!(
        diff.reply.contains("not a git repository"),
        "{}",
        diff.reply
    );
    let ci = dispatch(&other, &group("/ci"), "/ci").await;
    assert!(ci.reply.contains("不是可用的 Git 仓库"), "{}", ci.reply);
}

#[tokio::test]
async fn resume_lists_local_session_catalog_for_saved_sessions() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), admin_profile());
    let cwd = root.path().join("catalog-cwd");
    fs::create_dir_all(&cwd).unwrap();
    bridge
        .sessions
        .lock()
        .await
        .set("oc_saved", "sess-catalog-1234", &cwd.to_string_lossy())
        .unwrap();
    let reply = dispatch(&bridge, &p2p("/resume 5"), "/resume 5").await;
    assert!(
        reply.reply.contains("本地已保存会话目录"),
        "{}",
        reply.reply
    );
    assert!(reply.reply.contains("sess-catalog-1234"), "{}", reply.reply);
    assert!(reply.reply.contains("oc_saved"), "{}", reply.reply);
}

#[tokio::test]
async fn persisted_task_group_is_loaded_and_interrupted_states_marked_failed() {
    use crate::SessionId;
    use crate::application::chat_task::ChatTaskGroup;
    use crate::ports::task::{AgentTaskState, AgentTaskStatus, ChatTaskRepository, TaskId};
    use crate::test_support::{
        FakeAgentRuntime, TestDurableStore, TestPlatform, build_runtime_harness_with_store,
    };
    use larkline_kernel::domain::ids::ProviderId;

    let root = tempfile::tempdir().unwrap();
    let profile = plain_profile();
    let durable = Arc::new(TestDurableStore::default());
    let cwd = root.path().join("repo");
    fs::create_dir_all(&cwd).unwrap();
    let group = ChatTaskGroup {
        id: "task-group-persisted".to_string(),
        scope: "oc_1".to_string(),
        chat_id: "oc_1".to_string(),
        source_message_id: Some("om_source".to_string()),
        goal: "restore task".to_string(),
        agent: AgentKind::Claude,
        provider_id: ProviderId::new("claude"),
        cwd: cwd.clone(),
        worktree: false,
        max_tasks: 1,
        task_ids: vec![TaskId("task-persisted-1".to_string())],
        created_at: "2026-01-01T00:00:00Z".to_string(),
        card_message_id: Some("om_card".to_string()),
        profile_name: None,
        superseded_by: None,
    };
    let state = AgentTaskState {
        id: TaskId("task-persisted-1".to_string()),
        parent_session_id: SessionId::new("chat:oc_1"),
        agent_session_id: None,
        provider_id: ProviderId::new("claude"),
        workspace: cwd,
        status: AgentTaskStatus::Running,
        result_summary: None,
        error: None,
    };
    durable.save_group(&group).unwrap();
    durable
        .save_states(&group.id, std::slice::from_ref(&state))
        .unwrap();
    let agent = Arc::new(FakeAgentRuntime::new(
        profile.clone(),
        root.path().join("fake"),
    ));
    let platform = Arc::new(TestPlatform::new());
    let harness =
        build_runtime_harness_with_store(root.path(), profile, agent, platform, durable.clone());
    assert!(
        harness
            .core
            .task_groups
            .lock()
            .unwrap()
            .contains_key(&group.id),
        "persisted group must be loaded at runtime construction"
    );
    let outcome = super::handle(
        &harness.core,
        &p2p("/task show task-group-persisted"),
        "/task",
        "show task-group-persisted",
    )
    .await
    .expect("task show handled");
    assert!(
        outcome.reply.contains("task-group-persisted"),
        "{}",
        outcome.reply
    );
    assert!(outcome.reply.contains("failed"), "{}", outcome.reply);
    assert!(
        outcome.reply.contains("task interrupted by bridge restart"),
        "{}",
        outcome.reply
    );
    let states = durable.load_states(&group.id).unwrap();
    assert_eq!(states[0].status, AgentTaskStatus::Failed);
}

#[tokio::test]
async fn resume_catalog_merges_local_and_native_entries_with_search() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), admin_profile());
    let cwd = root.path().join("catalog-merged");
    fs::create_dir_all(&cwd).unwrap();
    let cwd_text = cwd.canonicalize().unwrap().to_string_lossy().to_string();
    bridge
        .scope_settings_store()
        .lock()
        .await
        .set(
            "oc_1",
            ScopeSettings {
                project_name: None,
                cwd: Some(cwd_text.clone()),
                agent_id: Some(AgentKind::Opencode),
                model: None,
                effort: None,
                ..Default::default()
            },
        )
        .unwrap();
    bridge
        .sessions
        .lock()
        .await
        .set("oc_saved", "ses_a", &cwd_text)
        .unwrap();
    bridge
        .agent_registry()
        .register(Arc::new(FakeOpenCodeAdapter {
            sessions: vec![
                fake_summary_with_source("ses_a", Some("Alpha"), Some(2_000), Some("opencode")),
                fake_summary_with_source("ses_b", Some("Beta"), Some(1_000), Some("opencode")),
            ],
            list_error: None,
            snapshot: fake_runtime_snapshot(false),
        }));

    let listed = dispatch(&bridge, &p2p("/resume 5"), "/resume 5").await;
    assert!(
        listed.reply.contains("1. `ses_a` — Alpha"),
        "{}",
        listed.reply
    );
    assert!(
        listed.reply.contains("[local+opencode]"),
        "{}",
        listed.reply
    );
    assert_eq!(
        listed.reply.matches("ses_a").count(),
        1,
        "duplicate session must be merged: {}",
        listed.reply
    );
    assert!(
        listed.reply.contains("本地已保存会话目录：1 个"),
        "{}",
        listed.reply
    );

    let searched = dispatch(&bridge, &p2p("/resume search Beta"), "/resume search Beta").await;
    assert!(
        searched.reply.contains("搜索：`Beta`"),
        "{}",
        searched.reply
    );
    assert!(searched.reply.contains("ses_b"), "{}", searched.reply);
    assert!(!searched.reply.contains("ses_a"), "{}", searched.reply);

    let missing = dispatch(
        &bridge,
        &p2p("/resume search missing-session"),
        "/resume search missing-session",
    )
    .await;
    assert!(missing.reply.contains("没有匹配项"), "{}", missing.reply);
}

#[tokio::test]
async fn task_retry_creates_new_persisted_group_and_rejects_stale_retry() {
    use crate::SessionId;
    use crate::application::chat_task::ChatTaskGroup;
    use crate::ports::task::{AgentTaskState, AgentTaskStatus, ChatTaskRepository, TaskId};
    use crate::test_support::{
        FakeAgentRuntime, TestDurableStore, TestPlatform, build_runtime_harness_with_store,
    };
    use larkline_kernel::domain::ids::ProviderId;

    let root = tempfile::tempdir().unwrap();
    let profile = admin_profile();
    let durable = Arc::new(TestDurableStore::default());
    let cwd = root.path().join("repo");
    fs::create_dir_all(&cwd).unwrap();
    let group = ChatTaskGroup {
        id: "task-old".to_string(),
        scope: "oc_1".to_string(),
        chat_id: "oc_1".to_string(),
        source_message_id: Some("om_source".to_string()),
        goal: "restore task".to_string(),
        agent: AgentKind::Claude,
        provider_id: ProviderId::new("claude"),
        cwd: cwd.clone(),
        worktree: false,
        max_tasks: 1,
        task_ids: vec![TaskId("task-old-1".to_string())],
        created_at: "2026-01-01T00:00:00Z".to_string(),
        card_message_id: Some("om_card".to_string()),
        profile_name: Some("test".to_string()),
        superseded_by: None,
    };
    let state = AgentTaskState {
        id: TaskId("task-old-1".to_string()),
        parent_session_id: SessionId::new("chat:oc_1"),
        agent_session_id: None,
        provider_id: ProviderId::new("claude"),
        workspace: cwd,
        status: AgentTaskStatus::Failed,
        result_summary: None,
        error: Some("task interrupted by bridge restart".to_string()),
    };
    durable.save_group(&group).unwrap();
    durable
        .save_states(&group.id, std::slice::from_ref(&state))
        .unwrap();
    let agent = Arc::new(FakeAgentRuntime::new(
        profile.clone(),
        root.path().join("fake"),
    ));
    let platform = Arc::new(TestPlatform::new());
    let harness =
        build_runtime_harness_with_store(root.path(), profile, agent, platform, durable.clone());
    let outcome = super::handle(
        &harness.core,
        &p2p("/task retry task-old"),
        "/task",
        "retry task-old",
    )
    .await
    .expect("retry handled");
    assert!(
        outcome.reply.contains("已重新提交任务组"),
        "{}",
        outcome.reply
    );
    let groups = durable.load_groups().unwrap();
    assert_eq!(
        groups.len(),
        2,
        "retry must keep old group and create a new one"
    );
    let old = groups
        .iter()
        .find(|candidate| candidate.id == "task-old")
        .expect("old group");
    let created_id = old
        .superseded_by
        .clone()
        .expect("old group points to retry");
    assert_ne!(created_id, "task-old");
    let created = groups
        .iter()
        .find(|candidate| candidate.id == created_id)
        .expect("new group");
    assert_eq!(created.profile_name.as_deref(), Some("test"));
    assert!(!created.task_ids.is_empty());

    let stale = super::handle(
        &harness.core,
        &p2p("/task retry task-old"),
        "/task",
        "retry task-old",
    )
    .await
    .expect("stale retry handled");
    assert!(stale.reply.contains("已重试为"), "{}", stale.reply);
    assert_eq!(durable.load_groups().unwrap().len(), 2);
}

#[tokio::test]
async fn task_groups_are_isolated_by_profile_and_cancel_persists_terminal_state() {
    use crate::SessionId;
    use crate::application::chat_task::ChatTaskGroup;
    use crate::ports::task::{AgentTaskState, AgentTaskStatus, ChatTaskRepository, TaskId};
    use crate::test_support::{
        FakeAgentRuntime, TestDurableStore, TestPlatform, build_runtime_harness_with_store,
    };
    use larkline_kernel::domain::ids::ProviderId;

    let root = tempfile::tempdir().unwrap();
    let profile = admin_profile();
    let durable = Arc::new(TestDurableStore::default());
    let cwd = root.path().join("repo");
    fs::create_dir_all(&cwd).unwrap();
    let make_group = |id: &str, profile_name: Option<&str>| ChatTaskGroup {
        id: id.to_string(),
        scope: "oc_1".to_string(),
        chat_id: "oc_1".to_string(),
        source_message_id: Some("om_source".to_string()),
        goal: "persisted task".to_string(),
        agent: AgentKind::Claude,
        provider_id: ProviderId::new("claude"),
        cwd: cwd.clone(),
        worktree: false,
        max_tasks: 1,
        task_ids: vec![TaskId(format!("{id}-task"))],
        created_at: "2026-01-01T00:00:00Z".to_string(),
        card_message_id: Some("om_card".to_string()),
        profile_name: profile_name.map(str::to_string),
        superseded_by: None,
    };
    let legacy = make_group("task-legacy", None);
    let other = make_group("task-other", Some("other"));
    for group in [&legacy, &other] {
        durable.save_group(group).unwrap();
        durable
            .save_states(
                &group.id,
                &[AgentTaskState {
                    id: group.task_ids[0].clone(),
                    parent_session_id: SessionId::new("chat:oc_1"),
                    agent_session_id: None,
                    provider_id: ProviderId::new("claude"),
                    workspace: cwd.clone(),
                    status: AgentTaskStatus::Running,
                    result_summary: None,
                    error: None,
                }],
            )
            .unwrap();
    }
    let agent = Arc::new(FakeAgentRuntime::new(
        profile.clone(),
        root.path().join("fake"),
    ));
    let platform = Arc::new(TestPlatform::new());
    let harness =
        build_runtime_harness_with_store(root.path(), profile, agent, platform, durable.clone());
    assert!(
        harness
            .core
            .task_groups
            .lock()
            .unwrap()
            .contains_key(&legacy.id)
    );
    assert!(
        !harness
            .core
            .task_groups
            .lock()
            .unwrap()
            .contains_key(&other.id)
    );

    let hidden = super::handle(
        &harness.core,
        &p2p("/task show task-other"),
        "/task",
        "show task-other",
    )
    .await
    .expect("show handled");
    assert!(hidden.reply.contains("不存在"), "{}", hidden.reply);

    let show = super::handle(
        &harness.core,
        &p2p("/task show task-legacy"),
        "/task",
        "show task-legacy",
    )
    .await
    .expect("show handled");
    assert!(show.reply.contains("failed"), "{}", show.reply);

    let cancel = super::handle(
        &harness.core,
        &p2p("/task cancel task-legacy"),
        "/task",
        "cancel task-legacy",
    )
    .await
    .expect("cancel handled");
    assert!(cancel.reply.contains("已请求取消"), "{}", cancel.reply);
    let states = durable.load_states(&legacy.id).unwrap();
    assert_eq!(states[0].status, AgentTaskStatus::Failed);
}

#[tokio::test]
async fn help_command_sends_a_grouped_card_instead_of_a_text_wall() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), plain_profile());
    let mentioned = with_mentions(group("@Larkline /help"), &[("ou_bot", "Larkline", true)]);
    bridge.core.handle_message(mentioned).await;

    let cards = bridge
        .platform
        .sent_cards
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    assert_eq!(cards.len(), 1, "expected one help card, got {cards:?}");
    let sent = bridge
        .platform
        .sent_text
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    assert!(
        sent.is_empty(),
        "/help should not send a text wall: {sent:?}"
    );

    let input =
        crate::application::commands::help::help_card_input(larkline_i18n::DisplayLocale::Zh);
    assert!(input.sections.len() >= 4);
    assert!(input.sections[0].expanded, "常用命令 should start open");
    assert!(
        input
            .sections
            .iter()
            .skip(1)
            .all(|section| !section.expanded),
        "secondary categories should start collapsed"
    );
    let commands: Vec<&str> = input
        .sections
        .iter()
        .flat_map(|section| section.entries.iter())
        .map(|entry| entry.command.as_str())
        .collect();
    for expected in [
        "/new", "/clear", "/session", "/resume", "/status", "/stop", "/agent", "/task", "/diff",
        "/project", "/test", "/build", "/lint", "/pr", "/ci", "/config", "/lang", "/doctor",
        "/help",
    ] {
        assert!(commands.contains(&expected), "help card missing {expected}");
    }
}

#[tokio::test]
async fn ordinary_command_replies_are_delivered_as_cards() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), plain_profile());
    bridge.core.handle_message(p2p("/pwd")).await;
    let cards = bridge
        .platform
        .sent_cards
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    assert_eq!(cards.len(), 1, "expected a result card for /pwd: {cards:?}");
    let sent = bridge
        .platform
        .sent_text
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    assert!(sent.is_empty(), "command reply should use a card: {sent:?}");
}

#[tokio::test]
async fn language_command_sets_scope_override_and_resets_to_profile_default() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), plain_profile());
    let en = dispatch(&bridge, &p2p("/lang en"), "/lang en").await;
    assert!(en.reply.contains("English"), "{}", en.reply);
    assert!(
        matches!(
            en.effect,
            CommandEffect::LanguageChanged {
                ref scope,
                locale: larkline_i18n::DisplayLocale::En,
            } if scope == "oc_1"
        ),
        "{:?}",
        en.effect
    );
    assert_eq!(
        bridge.core.display_locale_for_scope("oc_1").await,
        larkline_i18n::DisplayLocale::En
    );
    assert_eq!(
        bridge
            .scope_settings_store()
            .lock()
            .await
            .get("oc_1")
            .and_then(|settings| settings.display_locale),
        Some(larkline_i18n::DisplayLocale::En)
    );

    let reset = dispatch(&bridge, &p2p("/lang reset"), "/lang reset").await;
    assert!(reset.reply.contains("中文"), "{}", reset.reply);
    assert_eq!(
        bridge.core.display_locale_for_scope("oc_1").await,
        larkline_i18n::DisplayLocale::Zh
    );
    assert_eq!(
        bridge
            .scope_settings_store()
            .lock()
            .await
            .get("oc_1")
            .and_then(|settings| settings.display_locale),
        None
    );
}

#[tokio::test]
async fn language_command_card_buttons_switch_language() {
    use crate::domain::action::{CardActionEvent, CardActionOperator, CardActionPayload};
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), plain_profile());
    let shown = dispatch(&bridge, &p2p("/lang"), "/lang").await;
    assert!(shown.card.is_some());
    let action_name = "lang:en";
    let token = bridge.callback_token_for("oc_1", action_name);
    let action = CardActionEvent {
        operator: CardActionOperator {
            open_id: Some("ou_admin".into()),
            ..CardActionOperator::default()
        },
        action: CardActionPayload {
            value: json!({
                "__bridge_cb": true,
                "action": action_name,
                "scope": "oc_1",
                "token": token,
            }),
            form_value: None,
            raw: json!({}),
        },
        card_context: None,
        raw: json!({}),
    };
    let status = bridge.core.handle_card_action(&action).await;
    assert_eq!(status.as_deref(), Some("Display language set to English."));
    assert_eq!(
        bridge.core.display_locale_for_scope("oc_1").await,
        larkline_i18n::DisplayLocale::En
    );
}

#[tokio::test]
async fn language_defaults_to_profile_setting_and_reports_source() {
    let root = tempfile::tempdir().unwrap();
    let mut profile = plain_profile();
    profile.preferences = Some(Preferences {
        display_locale: Some(larkline_i18n::DisplayLocale::En),
        ..Default::default()
    });
    let bridge = test_bridge(root.path(), profile);
    assert_eq!(
        bridge.core.display_locale_for_scope("oc_1").await,
        larkline_i18n::DisplayLocale::En
    );
    let shown = dispatch(&bridge, &p2p("/lang"), "/lang").await;
    assert!(
        shown.reply.contains("Current language: English"),
        "{}",
        shown.reply
    );
    assert!(
        shown.reply.contains("Profile default: English"),
        "{}",
        shown.reply
    );
}

#[tokio::test]
async fn english_command_replies_and_help_use_english_labels() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), plain_profile());
    dispatch(&bridge, &p2p("/lang en"), "/lang en").await;

    let session = dispatch(&bridge, &p2p("/session show"), "/session show").await;
    let localized = larkline_i18n::localize_text(larkline_i18n::DisplayLocale::En, &session.reply);
    assert!(localized.contains("Current session"), "{localized}");

    let help =
        crate::application::commands::help::help_card_input(larkline_i18n::DisplayLocale::En);
    assert_eq!(help.title, "Larkline command help");
    assert!(
        help.sections
            .iter()
            .any(|section| section.title == "Common")
    );
    assert!(
        help.sections
            .iter()
            .flat_map(|section| section.entries.iter())
            .any(|entry| entry.command == "/lang"
                && entry.description.contains("display language"))
    );
}

#[tokio::test]
async fn english_help_contains_no_legacy_chinese_in_static_labels() {
    let help =
        crate::application::commands::help::help_card_input(larkline_i18n::DisplayLocale::En);
    assert!(!help.title.chars().any(is_han), "{}", help.title);
    assert!(!help.subtitle.chars().any(is_han), "{}", help.subtitle);
    for section in &help.sections {
        assert!(
            !section.title.chars().any(is_han),
            "section title still Chinese: {}",
            section.title
        );
        for entry in &section.entries {
            assert!(
                !entry.description.chars().any(is_han),
                "description for {} still Chinese: {}",
                entry.command,
                entry.description
            );
            assert!(
                !entry.usage.chars().any(is_han),
                "usage for {} still Chinese: {}",
                entry.command,
                entry.usage
            );
        }
    }
}

fn is_han(c: char) -> bool {
    ('\u{4e00}'..='\u{9fff}').contains(&c)
}

#[tokio::test]
async fn english_localizes_representative_command_replies() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), admin_profile());
    for command in [
        "/session show",
        "/agent list",
        "/agent capabilities",
        "/ps",
        "/task",
        "/task list",
        "/resume",
        "/resume page 2",
        "/diff",
        "/project",
        "/account",
        "/timeout",
        "/ws list",
    ] {
        let outcome = dispatch(&bridge, &p2p(command), command).await;
        let localized =
            larkline_i18n::localize_text(larkline_i18n::DisplayLocale::En, &outcome.reply);
        assert!(
            !localized.chars().any(is_han),
            "{command} still contains Chinese: {localized}"
        );
    }
}
