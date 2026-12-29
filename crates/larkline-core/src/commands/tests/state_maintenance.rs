use super::*;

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
        enabled: Some(vec![ProviderId::new("claude"), ProviderId::new("codex")]),
        binaries: Some(BTreeMap::from([(
            ProviderId::new("codex"),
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
                agent_id: Some(ProviderId::new("codex")),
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
        enabled: Some(vec![ProviderId::new("claude"), ProviderId::new("codex")]),
        binaries: Some(BTreeMap::from([(
            ProviderId::new("codex"),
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
            .workspace_store()
            .lock()
            .await
            .set("oc_1", &old_canonical)
            .unwrap();
        bridge
            .sessions
            .lock()
            .await
            .set_agent("oc_1", ProviderId::new("claude"), "sess-old", &old_text)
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

#[tokio::test]
async fn resume_list_and_use_work_for_opencode_history() {
    use larkline_contract::model::action::{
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
                agent_id: Some(ProviderId::new("opencode")),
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
        super::build_resume_page_filtered(&bridge.core, "oc_1", 2, 1, None).await;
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
        super::build_resume_page_filtered(&bridge.core, "oc_1", 2, 2, None).await;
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
    assert_eq!(
        applied.reply,
        larkline_i18n::Localizer::zh().t(crate::commands::RESUME_APPLIED_KEY, &[])
    );
    assert_eq!(
        bridge.sessions.lock().await.resume_for_agent(
            "oc_1",
            ProviderId::new("opencode"),
            &cwd_text
        ),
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
        bridge.sessions.lock().await.resume_for_agent(
            "oc_1",
            ProviderId::new("opencode"),
            &cwd_text
        ),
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
                agent_id: Some(ProviderId::new("opencode")),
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
                agent_id: Some(ProviderId::new("opencode")),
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
        .set_agent(
            "oc_1",
            ProviderId::new("opencode"),
            "sess-123456789",
            &cwd_text,
        )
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
    use crate::durable::retention::DurableCleanupPolicy;
    use chrono::{Duration as ChronoDuration, Utc};
    use larkline_contract::model::durable::OutboxEntry;
    use larkline_contract::model::durable::OutboxStatus;
    use larkline_contract::ports::durable::OutboxRepository;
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
    use crate::durable::retention::CleanupSkipReason;
    use chrono::{Duration as ChronoDuration, Utc};
    use larkline_contract::model::durable::{OutboxEntry, OutboxStatus};
    use larkline_contract::ports::durable::OutboxRepository;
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
async fn resume_catalog_filters_local_sessions_by_current_agent_and_cwd() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), admin_profile());
    let cwd = root.path().join("resume-filter");
    fs::create_dir_all(&cwd).unwrap();
    let cwd_text = cwd.canonicalize().unwrap().to_string_lossy().to_string();
    let other_cwd = root.path().join("resume-other");
    fs::create_dir_all(&other_cwd).unwrap();
    let other_cwd_text = other_cwd
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .to_string();
    bridge
        .scope_settings_store()
        .lock()
        .await
        .set(
            "oc_1",
            ScopeSettings {
                project_name: None,
                cwd: Some(cwd_text.clone()),
                agent_id: Some(ProviderId::new("opencode")),
                model: None,
                effort: None,
                ..Default::default()
            },
        )
        .unwrap();
    {
        let mut sessions = bridge.sessions.lock().await;
        sessions
            .set_agent(
                "oc_1",
                ProviderId::new("opencode"),
                "ses-current",
                &cwd_text,
            )
            .unwrap();
        // Keep a different provider binding for the same scope/cwd. It must
        // not leak into OpenCode's current catalog.
        sessions
            .set_agent(
                "oc_1",
                ProviderId::new("claude"),
                "ses-wrong-agent",
                &cwd_text,
            )
            .unwrap();
        sessions
            .set_agent(
                "oc_2",
                ProviderId::new("opencode"),
                "ses-other-cwd",
                &other_cwd_text,
            )
            .unwrap();
        sessions
            .set_agent(
                "oc_3",
                ProviderId::new("opencode"),
                "ses-other-scope-same-cwd",
                &cwd_text,
            )
            .unwrap();
    }
    bridge
        .agent_registry()
        .register(Arc::new(FakeOpenCodeAdapter {
            sessions: Vec::new(),
            list_error: None,
            snapshot: fake_runtime_snapshot(false),
        }));

    let listed = dispatch(&bridge, &p2p("/resume 20"), "/resume 20").await;
    assert!(
        listed.reply.contains("ses-current"),
        "current agent/cwd session must be listed: {}",
        listed.reply
    );
    assert!(
        listed.reply.contains("ses-other-scope-same-cwd"),
        "same agent/cwd from another scope is still resumable: {}",
        listed.reply
    );
    assert!(
        !listed.reply.contains("ses-wrong-agent"),
        "other agent must be filtered out: {}",
        listed.reply
    );
    assert!(
        !listed.reply.contains("ses-other-cwd"),
        "other cwd must be filtered out: {}",
        listed.reply
    );
}
