use super::*;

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

    let pr_no_args = dispatch(&bridge, &group("/pr"), "/pr").await;
    assert!(
        pr_no_args.reply.contains("没有配置 git remote"),
        "{}",
        pr_no_args.reply
    );
    let pr_create = dispatch(&bridge, &group("/pr create demo"), "/pr create demo").await;
    assert!(
        pr_create.reply.contains("没有配置 git remote"),
        "{}",
        pr_create.reply
    );
    let pr_outside = dispatch(&other, &group("/pr"), "/pr").await;
    assert!(
        pr_outside.reply.contains("当前目录不是可用的 Git 仓库"),
        "{}",
        pr_outside.reply
    );

    let empty = tempfile::tempdir().unwrap();
    let no_tool = test_bridge(empty.path(), plain_profile());
    no_tool
        .workspace_store()
        .lock()
        .await
        .set("oc_1", empty.path())
        .unwrap();
    for command in ["/test", "/build", "/lint"] {
        let outcome = dispatch(&no_tool, &group(command), command).await;
        assert!(
            outcome.reply.contains("未在") && outcome.reply.contains("识别到"),
            "{command}: {}",
            outcome.reply
        );
    }
}

#[tokio::test]
async fn resume_lists_local_session_catalog_for_saved_sessions() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), admin_profile());
    let cwd = root.path().join("catalog-cwd");
    fs::create_dir_all(&cwd).unwrap();
    let cwd = cwd.canonicalize().unwrap();
    let cwd_text = cwd.to_string_lossy().to_string();
    bridge
        .workspace_store()
        .lock()
        .await
        .set("oc_1", &cwd)
        .unwrap();
    bridge
        .sessions
        .lock()
        .await
        .set_agent(
            "oc_saved",
            ProviderId::new("claude"),
            "sess-catalog-1234",
            &cwd_text,
        )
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
    use crate::test_support::{
        FakeAgentRuntime, TestDurableStore, TestPlatform, build_runtime_harness_with_store,
    };
    use larkline_contract::model::ChatTaskGroup;
    use larkline_contract::ports::task::{
        AgentTaskState, AgentTaskStatus, ChatTaskRepository, TaskId,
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
        agent: ProviderId::new("claude"),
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
async fn resume_search_page_buttons_preserve_query_and_limit() {
    use larkline_contract::model::action::{
        CardActionContext, CardActionEvent, CardActionOperator, CardActionPayload,
    };
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), admin_profile());
    let cwd = root.path().join("catalog-search-paged");
    fs::create_dir_all(&cwd).unwrap();
    let cwd_text = cwd.canonicalize().unwrap().to_string_lossy().to_string();
    bridge
        .scope_settings_store()
        .lock()
        .await
        .set(
            "oc_1",
            ScopeSettings {
                cwd: Some(cwd_text),
                agent_id: Some(ProviderId::new("opencode")),
                ..Default::default()
            },
        )
        .unwrap();
    bridge
        .agent_registry()
        .register(Arc::new(FakeOpenCodeAdapter {
            sessions: vec![
                fake_summary_with_source(
                    "alpha-1",
                    Some("Alpha One"),
                    Some(3_000),
                    Some("opencode"),
                ),
                fake_summary_with_source(
                    "alpha-2",
                    Some("Alpha Two"),
                    Some(2_000),
                    Some("opencode"),
                ),
                fake_summary_with_source("beta-1", Some("Beta"), Some(1_000), Some("opencode")),
            ],
            list_error: None,
            snapshot: fake_runtime_snapshot(false),
        }));

    let (page_one, buttons) =
        super::build_resume_page_filtered(&bridge.core, "oc_1", 1, 1, Some("Alpha")).await;
    assert!(page_one.contains("搜索：`Alpha`"), "{page_one}");
    assert!(page_one.contains("alpha-1"), "{page_one}");
    assert!(!page_one.contains("alpha-2"), "{page_one}");
    let next = buttons
        .iter()
        .find(|button| button.label == "下一页")
        .expect("next page button for search results");
    assert_eq!(
        next.value.get("limit").and_then(serde_json::Value::as_u64),
        Some(1)
    );
    assert_eq!(
        next.value.get("query").and_then(serde_json::Value::as_str),
        Some("Alpha")
    );
    let action = CardActionEvent {
        operator: CardActionOperator::default(),
        action: CardActionPayload {
            value: next.value.clone(),
            form_value: None,
            raw: serde_json::json!({}),
        },
        card_context: Some(CardActionContext {
            open_chat_id: Some("oc_1".into()),
            ..CardActionContext::default()
        }),
        raw: serde_json::json!({}),
    };
    assert!(
        bridge
            .core
            .followup_card_for_resume_callback(&action)
            .await
            .is_some(),
        "search page callback ack must carry the second page card"
    );
    let (page_two, _) =
        super::build_resume_page_filtered(&bridge.core, "oc_1", 1, 2, Some("Alpha")).await;
    assert!(page_two.contains("alpha-2"), "{page_two}");
    assert!(!page_two.contains("beta-1"), "{page_two}");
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
                agent_id: Some(ProviderId::new("opencode")),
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
        .set_agent("oc_saved", ProviderId::new("opencode"), "ses_a", &cwd_text)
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
    use crate::test_support::{
        FakeAgentRuntime, TestDurableStore, TestPlatform, build_runtime_harness_with_store,
    };
    use larkline_contract::model::ChatTaskGroup;
    use larkline_contract::ports::task::{
        AgentTaskState, AgentTaskStatus, ChatTaskRepository, TaskId,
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
        agent: ProviderId::new("claude"),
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
    use crate::test_support::{
        FakeAgentRuntime, TestDurableStore, TestPlatform, build_runtime_harness_with_store,
    };
    use larkline_contract::model::ChatTaskGroup;
    use larkline_contract::ports::task::{
        AgentTaskState, AgentTaskStatus, ChatTaskRepository, TaskId,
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
        agent: ProviderId::new("claude"),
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
