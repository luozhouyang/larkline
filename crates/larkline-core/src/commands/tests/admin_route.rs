use super::*;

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
    assert_eq!(
        parse_session_agent("claude"),
        Some(ProviderId::new("claude"))
    );
    assert_eq!(parse_session_agent("CODEX"), Some(ProviderId::new("codex")));
    assert_eq!(
        parse_session_agent("opencode"),
        Some(ProviderId::new("opencode"))
    );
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
    assert!(preserves_pending("/resume", ""));
    assert!(preserves_pending("/resume", "page 2"));
    assert!(preserves_pending("/resume", "search Alpha"));
    assert!(preserves_pending("/resume", "use sess-1"));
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
    assert_eq!(
        cancel.reply,
        larkline_i18n::Localizer::zh().t(crate::commands::ACCOUNT_CHANGE_GUIDANCE_KEY, &[])
    );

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
    assert_eq!(
        outcome.reply,
        larkline_i18n::Localizer::zh().t(crate::commands::DOC_REPLY_KEY, &[])
    );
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
        added.reply.contains("已把 New 加入用户白名单。"),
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
        "`/invite group` 只能在群里发，在私聊里没有 chat_id 可以加。"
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
    assert_eq!(
        usage.reply,
        larkline_i18n::Localizer::zh().t(crate::commands::INVITE_USAGE_KEY, &[])
    );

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
    use larkline_contract::model::action::{
        CardActionEvent, CardActionOperator, CardActionPayload,
    };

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
    use larkline_contract::model::keepalive::ConnectionStatus;
    use larkline_contract::ports::connection::ConnectionControl;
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
        removed.reply.contains("已把 Old 移出用户白名单。"),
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
    assert_eq!(removed.reply, "已把当前群移出响应群名单。");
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
    assert_eq!(
        usage.reply,
        larkline_i18n::Localizer::zh().t(crate::commands::REMOVE_USAGE_KEY, &[])
    );

    assert_admin_denied(root.path(), "/remove user @x").await;
}
