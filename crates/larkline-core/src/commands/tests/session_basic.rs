use super::*;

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
    assert_eq!(
        outcome.reply,
        larkline_i18n::Localizer::zh().t(crate::commands::RESUME_APPLIED_KEY, &[])
    );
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
    assert_eq!(
        direct.reply,
        larkline_i18n::Localizer::zh().t(crate::commands::RESUME_APPLIED_KEY, &[])
    );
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
    assert_eq!(
        outcome.reply,
        larkline_i18n::Localizer::zh().t(crate::commands::RESUME_APPLIED_KEY, &[])
    );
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
                agent_id: Some(ProviderId::new("claude")),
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
    assert_eq!(synced.agent_id, Some(ProviderId::new("claude")));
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
        agent_id: Some(ProviderId::new("claude")),
        model: Some("claude-sonnet-5".into()),
        effort: Some("high".into()),
        created_at: Some(42),
        created_by: Some("ou_admin".into()),
        display_locale: None,
        ..Default::default()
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
                ProviderId::new("claude"),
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
        .set_agent("oc_1", ProviderId::new("claude"), "sess-reset", &cwd)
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
async fn resume_command_preserves_queued_messages_and_sends_card() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), plain_profile());
    let cwd = root.path().join("resume-pending");
    fs::create_dir_all(&cwd).unwrap();
    bridge
        .workspace_store()
        .lock()
        .await
        .set("oc_1", &cwd)
        .unwrap();
    bridge
        .core
        .queue_blocked_for_test(message("p2p", "oc_1", "ou_admin", "queued message"));

    let mut list = p2p("/resume");
    list.message_id = "om_resume_list".into();
    bridge.core.handle_message(list).await;
    assert!(
        bridge
            .core
            .queued_scope_list()
            .iter()
            .any(|(scope, count)| scope == "oc_1" && *count == 1),
        "read-only /resume must preserve the pending queue"
    );
    {
        let cards = bridge
            .platform
            .sent_cards
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        assert_eq!(cards.len(), 1, "expected one resume card, got {cards:?}");
    }

    let mut use_session = p2p("/resume use sess-queued");
    use_session.message_id = "om_resume_use".into();
    bridge.core.handle_message(use_session).await;
    let bound = bridge
        .sessions
        .lock()
        .await
        .resume_for_agent("oc_1", ProviderId::new("claude"), &cwd.to_string_lossy())
        .map(str::to_string);
    assert_eq!(bound.as_deref(), Some("sess-queued"));
    assert!(
        bridge
            .core
            .queued_scope_list()
            .iter()
            .any(|(scope, count)| scope == "oc_1" && *count == 1),
        "/resume use must keep queued messages for the resumed session"
    );
}

#[tokio::test]
async fn resume_accepts_codex_threads_now() {
    let root = tempfile::tempdir().unwrap();
    let profile = ProfileConfig {
        agent_kind: ProviderId::new("codex"),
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
    assert_eq!(
        outcome.reply,
        larkline_i18n::Localizer::zh().t(crate::commands::RESUME_APPLIED_KEY, &[])
    );
    assert!(matches!(
        outcome.effect,
        CommandEffect::SessionResumed { ref scope, ref session_id, ref cwd }
            if scope == "oc_1" && session_id == "thread-1" && cwd == &cwd_text
    ));
    assert_eq!(
        bridge.sessions.lock().await.resume_for_agent(
            "oc_1",
            ProviderId::new("codex"),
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
        "用法:`/timeout <1-120>` / `/timeout off` / `/timeout default`"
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
    assert_eq!(denied.reply, "指定 scope 设置 timeout 仅管理员可用。");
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
    assert!(work_list.reply.contains("工作目录"), "{}", work_list.reply);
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
        agent_id: Some(ProviderId::new("claude")),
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
        .set_agent(
            "oc_1",
            ProviderId::new("claude"),
            "sess-123456789",
            &cwd_text,
        )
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
        assert_eq!(
            outcome.reply,
            larkline_i18n::Localizer::zh().t(crate::commands::ADMIN_DENIED_KEY, &[]),
            "{text}"
        );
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
        agent_id: Some(ProviderId::new("claude")),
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
        .set_agent("oc_1", ProviderId::new("claude"), "sess-old", &old_text)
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
    assert_eq!(stored.agent_id, Some(ProviderId::new("claude")));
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
        enabled: Some(vec![ProviderId::new("claude"), ProviderId::new("codex")]),
        binaries: Some(BTreeMap::from([(
            ProviderId::new("codex"),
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
        agent_id: Some(ProviderId::new("claude")),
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
        .set_agent("oc_1", ProviderId::new("claude"), "sess-old", &cwd_text)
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
            assert_eq!(agent, ProviderId::new("codex"));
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
    assert_eq!(stored.agent_id, Some(ProviderId::new("codex")));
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
        enabled: Some(vec![ProviderId::new("claude"), ProviderId::new("codex")]),
        binaries: Some(BTreeMap::from([(
            ProviderId::new("codex"),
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
        agent_id: Some(ProviderId::new("claude")),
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
        agent_id: Some(ProviderId::new("claude")),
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
        .set_agent("oc_1", ProviderId::new("claude"), "sess-keep", &cwd_text)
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
        assert_eq!(stored.agent_id, Some(ProviderId::new("claude")));
    }
    assert!(!live.is_finished());
    assert_eq!(
        bridge
            .sessions
            .lock()
            .await
            .resume_for_agent("oc_1", ProviderId::new("claude"), &cwd_text)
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
            .resume_for_agent("oc_1", ProviderId::new("claude"), &cwd_text)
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
