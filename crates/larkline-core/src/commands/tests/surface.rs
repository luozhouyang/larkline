use super::*;
use crate::commands::registry;
use async_trait::async_trait;
use larkline_contract::ports::agent::AgentError;
use larkline_contract::ports::agent::AgentRuntimeSnapshot;
use std::path::{Path, PathBuf};

#[test]
fn command_registry_is_unique_and_help_keys_are_complete() {
    let mut names = std::collections::BTreeSet::new();
    let mut aliases = std::collections::BTreeSet::new();
    for spec in registry::COMMANDS {
        assert!(
            names.insert(spec.name),
            "duplicate command name {}",
            spec.name
        );
        for alias in spec.aliases {
            assert!(
                aliases.insert(*alias),
                "duplicate command alias {alias} (owned by {})",
                spec.name
            );
            assert!(
                !names.contains(*alias),
                "alias {alias} collides with a canonical command name"
            );
            assert_eq!(registry::canonical(alias), spec.name);
        }
        assert!(
            larkline_i18n::has_key(larkline_i18n::DisplayLocale::Zh, spec.card_title_key),
            "missing zh card title key {}",
            spec.card_title_key
        );
        assert!(
            larkline_i18n::has_key(larkline_i18n::DisplayLocale::En, spec.card_title_key),
            "missing en card title key {}",
            spec.card_title_key
        );
        if let Some(help) = spec.help {
            for key in [help.usage_key(), help.description_key()] {
                assert!(
                    larkline_i18n::has_key(larkline_i18n::DisplayLocale::Zh, &key),
                    "missing zh help key {key}"
                );
                assert!(
                    larkline_i18n::has_key(larkline_i18n::DisplayLocale::En, &key),
                    "missing en help key {key}"
                );
            }
        }
    }
    for alias in &aliases {
        assert!(!names.contains(*alias), "alias {alias} shadows a command");
    }
    assert_eq!(registry::canonical("/reset"), "/clear");
    assert_eq!(registry::canonical("/work"), "/ws");
    assert_eq!(registry::canonical("/tasks"), "/task");
    assert_eq!(registry::canonical("/cost"), "/usage");
    assert!(registry::is_unconditional_admin("/invite"));
    assert!(!registry::is_unconditional_admin("/agent"));
}

#[tokio::test]
async fn unknown_slash_is_rejected_while_raw_escape_is_enqueued() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), plain_profile());
    bridge
        .core
        .handle_message(p2p("/definitely-not-a-command"))
        .await;
    {
        let sent = bridge
            .platform
            .sent_text
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        assert!(
            sent.iter().any(|(_, text)| text.contains("未知命令")),
            "unexpected replies: {sent:?}"
        );
    }
    assert!(
        bridge.core.queued_scope_list().is_empty(),
        "unknown slash text must not reach the agent"
    );

    let blocker: NormalizedMessage = serde_json::from_value(json!({
        "message_id": "om_blocker",
        "chat_id": "oc_1",
        "chat_type": "p2p",
        "sender_id": "ou_admin",
        "sender": { "open_id": "ou_admin", "sender_type": "user" },
        "text": "/blocker",
    }))
    .unwrap();
    bridge.core.queue_blocked_for_test(blocker);
    let raw: NormalizedMessage = serde_json::from_value(json!({
        "message_id": "om_raw",
        "chat_id": "oc_1",
        "chat_type": "p2p",
        "sender_id": "ou_admin",
        "sender": { "open_id": "ou_admin", "sender_type": "user" },
        "text": "/raw /literal-command",
    }))
    .unwrap();
    bridge.core.handle_message(raw).await;
    assert!(
        bridge
            .core
            .queued_scope_list()
            .iter()
            .any(|(scope, queued)| scope == "oc_1" && *queued >= 2),
        "raw escape should enqueue literal text: {:?}",
        bridge.core.queued_scope_list()
    );
}

#[tokio::test]
async fn scope_permission_override_is_clamped_and_persisted() {
    let root = tempfile::tempdir().unwrap();
    let mut profile = admin_profile();
    profile.extra.insert(
        "permissions".to_string(),
        json!({ "defaultAccess": "full", "maxAccess": "workspace" }),
    );
    let bridge = test_bridge(root.path(), profile);
    let message = p2p("/permissions set full");
    let set = dispatch(&bridge, &message, "/permissions set full").await;
    assert!(set.reply.contains("workspace"), "{}", set.reply);
    assert!(matches!(
        set.effect,
        CommandEffect::PermissionModeChanged {
            mode: Some(larkline_kernel::domain::permission::AccessMode::Workspace),
            ..
        }
    ));
    let stored = bridge
        .scope_settings
        .lock()
        .await
        .get("oc_1")
        .and_then(|settings| settings.permission_mode);
    assert_eq!(
        stored,
        Some(larkline_kernel::domain::permission::AccessMode::Workspace)
    );
    let effective =
        crate::commands::run_permissions_for_scope(&bridge.core, "oc_1", &bridge.live_profile())
            .await;
    assert_eq!(
        effective.effective_access(),
        larkline_kernel::domain::permission::AccessMode::Workspace
    );
    let plain = test_bridge(
        root.path(),
        ProfileConfig {
            access: Some(Access::default()),
            ..ProfileConfig::default()
        },
    );
    let denied_message = p2p("/permissions set workspace");
    let denied = dispatch(&plain, &denied_message, "/permissions set workspace").await;
    assert_eq!(
        denied.reply,
        larkline_i18n::Localizer::zh().t(crate::commands::ADMIN_DENIED_KEY, &[])
    );
}

#[tokio::test]
async fn rename_delete_and_resume_title_roundtrip() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), plain_profile());
    let cwd = bridge
        .core
        .resolve_effective_settings("oc_1", false)
        .await
        .cwd
        .to_string_lossy()
        .to_string();
    bridge
        .sessions
        .lock()
        .await
        .set_agent("oc_1", ProviderId::new("claude"), "sess-1", &cwd)
        .unwrap();
    let renamed = dispatch(
        &bridge,
        &p2p("/rename Release review"),
        "/rename Release review",
    )
    .await;
    assert!(
        renamed.reply.contains("Release review"),
        "{}",
        renamed.reply
    );
    assert_eq!(
        bridge
            .sessions
            .lock()
            .await
            .raw("oc_1")
            .and_then(|entry| entry.title.clone())
            .as_deref(),
        Some("Release review")
    );
    let (page, _) =
        crate::commands::build_resume_page_filtered(&bridge.core, "oc_1", 5, 1, None).await;
    assert!(page.contains("Release review"), "{page}");
    let deleted = dispatch(&bridge, &p2p("/delete"), "/delete").await;
    assert!(deleted.reply.contains("已删除"), "{}", deleted.reply);
    assert!(
        bridge
            .sessions
            .lock()
            .await
            .raw("oc_1")
            .and_then(|entry| entry.session_id.clone())
            .is_none()
    );
}

#[tokio::test]
async fn plan_mode_persists_to_scope_settings() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), admin_profile());
    let on = dispatch(&bridge, &p2p("/plan on"), "/plan on").await;
    assert!(
        on.reply.contains("Plan mode") || on.reply.contains("已开启"),
        "{}",
        on.reply
    );
    assert_eq!(
        bridge
            .scope_settings
            .lock()
            .await
            .get("oc_1")
            .and_then(|settings| settings.plan_mode),
        Some(true)
    );
    assert!(
        bridge
            .core
            .resolve_effective_settings("oc_1", false)
            .await
            .plan_mode
    );
    let off = dispatch(&bridge, &p2p("/plan off"), "/plan off").await;
    assert!(
        off.reply.contains("已关闭") || off.reply.contains("off"),
        "{}",
        off.reply
    );
    assert_eq!(
        bridge
            .scope_settings
            .lock()
            .await
            .get("oc_1")
            .and_then(|settings| settings.plan_mode),
        None
    );
}

#[tokio::test]
async fn init_agent_flag_is_explicitly_not_enabled() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), plain_profile());
    let outcome = dispatch(&bridge, &p2p("/init --agent"), "/init --agent").await;
    assert!(outcome.reply.contains("尚未启用"), "{}", outcome.reply);
    assert!(
        bridge
            .core
            .init_drafts
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .is_empty()
    );
}

#[tokio::test]
async fn subagents_are_discovered_and_switch_is_not_faked() {
    let root = tempfile::tempdir().unwrap();
    let cwd = root.path().join("workspace");
    std::fs::create_dir_all(cwd.join(".claude/agents")).unwrap();
    std::fs::write(
        cwd.join(".claude/agents/reviewer.md"),
        "---\nname: reviewer\ndescription: Reviews changes\n---\nbody\n",
    )
    .unwrap();
    let bridge = test_bridge(root.path(), admin_profile());
    bridge
        .scope_settings
        .lock()
        .await
        .set(
            "oc_1",
            larkline_contract::model::scope_settings::ScopeSettings {
                cwd: Some(cwd.to_string_lossy().to_string()),
                agent_id: Some(ProviderId::new("claude")),
                ..Default::default()
            },
        )
        .unwrap();
    let listed = dispatch(&bridge, &p2p("/agents"), "/agents").await;
    assert!(listed.reply.contains("reviewer"), "{}", listed.reply);
    assert!(listed.reply.contains("Reviews changes"), "{}", listed.reply);
    let shown = dispatch(
        &bridge,
        &p2p("/agents show reviewer"),
        "/agents show reviewer",
    )
    .await;
    assert!(shown.reply.contains("reviewer.md"), "{}", shown.reply);
    let switched = dispatch(
        &bridge,
        &p2p("/agents use reviewer"),
        "/agents use reviewer",
    )
    .await;
    assert!(switched.reply.contains("不支持"), "{}", switched.reply);
}

struct AdvertisedAdapter {
    snapshot: AgentRuntimeSnapshot,
}

#[async_trait]
impl crate::test_support::TestAgentAdapter for AdvertisedAdapter {
    fn kind(&self) -> ProviderId {
        ProviderId::new("claude")
    }

    async fn availability(&self) -> larkline_kernel::domain::capabilities::AgentAvailability {
        larkline_kernel::domain::capabilities::AgentAvailability::available(PathBuf::from(
            "/fake/claude",
        ))
    }

    async fn capabilities(
        &self,
        _project: Option<&Path>,
        locale: larkline_i18n::Localizer,
    ) -> larkline_kernel::domain::capabilities::AgentCapabilities {
        larkline_kernel::domain::capabilities::static_capabilities(
            ProviderId::new("claude"),
            locale,
        )
    }

    async fn list_sessions(
        &self,
        _cwd: &Path,
    ) -> Result<Vec<larkline_contract::ports::agent::AgentSessionSummary>, AgentError> {
        Ok(Vec::new())
    }

    fn runtime_snapshot(
        &self,
        _project: Option<&Path>,
        _session_id: Option<&str>,
    ) -> AgentRuntimeSnapshot {
        self.snapshot.clone()
    }
}

#[tokio::test]
async fn advertised_provider_commands_route_through_commands_and_message_router() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), admin_profile());
    let snapshot = AgentRuntimeSnapshot {
        available_commands: vec![larkline_kernel::domain::ProviderCommandInfo {
            name: "custom".to_string(),
            description: "Custom provider command".to_string(),
            input_hint: Some("text".to_string()),
            kind: larkline_kernel::domain::ProviderCommandKind::Command,
        }],
        ..Default::default()
    };
    bridge
        .agent
        .register(Arc::new(AdvertisedAdapter { snapshot }));
    let listed = dispatch(&bridge, &p2p("/commands"), "/commands").await;
    assert!(listed.reply.contains("/custom"), "{}", listed.reply);
    assert!(
        listed.reply.contains("Custom provider command"),
        "{}",
        listed.reply
    );

    let blocker: NormalizedMessage = serde_json::from_value(json!({
        "message_id": "om_block_custom",
        "chat_id": "oc_1",
        "chat_type": "p2p",
        "sender_id": "ou_admin",
        "sender": { "open_id": "ou_admin", "sender_type": "user" },
        "text": "/blocker",
    }))
    .unwrap();
    bridge.core.queue_blocked_for_test(blocker);
    let custom: NormalizedMessage = serde_json::from_value(json!({
        "message_id": "om_custom",
        "chat_id": "oc_1",
        "chat_type": "p2p",
        "sender_id": "ou_admin",
        "sender": { "open_id": "ou_admin", "sender_type": "user" },
        "text": "/custom hello",
    }))
    .unwrap();
    bridge.core.handle_message(custom).await;
    assert!(
        bridge
            .core
            .queued_scope_list()
            .iter()
            .any(|(scope, queued)| scope == "oc_1" && *queued >= 2),
        "advertised command should route to the provider: {:?}",
        bridge.core.queued_scope_list()
    );
}

#[tokio::test]
async fn commit_is_admin_gated_previews_and_confirms_staged_changes() {
    let root = tempfile::tempdir().unwrap();
    let plain = test_bridge(root.path(), plain_profile());
    let denied_message = p2p("/commit hello");
    let denied = dispatch(&plain, &denied_message, "/commit hello").await;
    assert_eq!(
        denied.reply,
        larkline_i18n::Localizer::zh().t(crate::commands::ADMIN_DENIED_KEY, &[])
    );

    let cwd = root.path().join("repo");
    std::fs::create_dir_all(&cwd).unwrap();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(&cwd)
            .args(args)
            .output()
            .expect("git");
        assert!(output.status.success(), "git {args:?} failed");
    };
    git(&["init", "-q"]);
    git(&["config", "user.email", "test@example.com"]);
    git(&["config", "user.name", "Test"]);
    std::fs::write(cwd.join("a.txt"), "one\n").unwrap();
    git(&["add", "a.txt"]);
    git(&["commit", "-q", "-m", "init"]);
    std::fs::write(cwd.join("a.txt"), "two\n").unwrap();
    git(&["add", "a.txt"]);

    let bridge = test_bridge(root.path(), admin_profile());
    bridge
        .scope_settings
        .lock()
        .await
        .set(
            "oc_1",
            larkline_contract::model::scope_settings::ScopeSettings {
                cwd: Some(cwd.to_string_lossy().to_string()),
                ..Default::default()
            },
        )
        .unwrap();
    let preview_message = p2p("/commit update file");
    let preview = dispatch(&bridge, &preview_message, "/commit update file").await;
    assert!(preview.reply.contains("update file"), "{}", preview.reply);
    assert!(preview.reply.contains("a.txt"), "{}", preview.reply);
    let confirm_message = p2p("/commit confirm");
    let confirmed = dispatch(&bridge, &confirm_message, "/commit confirm").await;
    assert!(
        confirmed.reply.contains("update file") || confirmed.reply.contains("已提交"),
        "{}",
        confirmed.reply
    );
    let log = std::process::Command::new("git")
        .arg("-C")
        .arg(&cwd)
        .args(["log", "-1", "--pretty=%s"])
        .output()
        .expect("git log");
    assert_eq!(String::from_utf8_lossy(&log.stdout).trim(), "update file");
}

#[tokio::test]
async fn continue_only_resumes_the_current_scope_session() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), plain_profile());
    let cwd_path = bridge
        .core
        .resolve_effective_settings("oc_1", false)
        .await
        .cwd;
    std::fs::create_dir_all(&cwd_path).unwrap();
    let cwd = cwd_path.to_string_lossy().to_string();
    {
        let mut sessions = bridge.sessions.lock().await;
        sessions
            .set_agent("oc_1", ProviderId::new("claude"), "sess-current", &cwd)
            .unwrap();
        sessions
            .set_agent("oc_2", ProviderId::new("claude"), "sess-other", &cwd)
            .unwrap();
    }
    let continued = dispatch(&bridge, &p2p("/continue"), "/continue").await;
    assert!(
        continued.reply.contains("已完成") || continued.reply.contains("Done"),
        "{}",
        continued.reply
    );
    assert_eq!(
        bridge
            .sessions
            .lock()
            .await
            .resume_for_agent("oc_1", ProviderId::new("claude"), &cwd),
        Some("sess-current")
    );
}

struct ModeAdapter {
    snapshot: AgentRuntimeSnapshot,
}

#[async_trait]
impl crate::test_support::TestAgentAdapter for ModeAdapter {
    fn kind(&self) -> ProviderId {
        ProviderId::new("claude")
    }

    async fn availability(&self) -> larkline_kernel::domain::capabilities::AgentAvailability {
        larkline_kernel::domain::capabilities::AgentAvailability::available(PathBuf::from(
            "/fake/claude",
        ))
    }

    async fn capabilities(
        &self,
        _project: Option<&Path>,
        locale: larkline_i18n::Localizer,
    ) -> larkline_kernel::domain::capabilities::AgentCapabilities {
        larkline_kernel::domain::capabilities::static_capabilities(
            ProviderId::new("claude"),
            locale,
        )
    }

    async fn list_sessions(
        &self,
        _cwd: &Path,
    ) -> Result<Vec<larkline_contract::ports::agent::AgentSessionSummary>, AgentError> {
        Ok(Vec::new())
    }

    fn runtime_snapshot(
        &self,
        _project: Option<&Path>,
        _session_id: Option<&str>,
    ) -> AgentRuntimeSnapshot {
        self.snapshot.clone()
    }
}

#[tokio::test]
async fn approvals_rejects_modes_above_scope_permissions() {
    let root = tempfile::tempdir().unwrap();
    let mut profile = admin_profile();
    profile.extra.insert(
        "permissions".to_string(),
        json!({ "defaultAccess": "workspace", "maxAccess": "workspace" }),
    );
    let bridge = test_bridge(root.path(), profile);
    let snapshot = AgentRuntimeSnapshot {
        modes: larkline_kernel::domain::SessionModeSnapshot {
            current: Some("workspace".to_string()),
            available: vec![
                larkline_kernel::domain::SessionModeOption {
                    id: "workspace".to_string(),
                    name: "Workspace".to_string(),
                    description: None,
                },
                larkline_kernel::domain::SessionModeOption {
                    id: "bypass".to_string(),
                    name: "Bypass permissions".to_string(),
                    description: None,
                },
            ],
        },
        ..Default::default()
    };
    bridge.agent.register(Arc::new(ModeAdapter { snapshot }));
    let denied = dispatch(&bridge, &p2p("/approvals bypass"), "/approvals bypass").await;
    assert!(denied.reply.contains("超出当前权限"), "{}", denied.reply);
}

#[tokio::test]
async fn provider_inspectors_only_read_the_active_providers_paths() {
    let root = tempfile::tempdir().unwrap();
    let cwd = root.path().join("workspace");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::write(
        cwd.join(".mcp.json"),
        r#"{"mcpServers":{"claude-only":{"command":"npx"}}}"#,
    )
    .unwrap();
    std::fs::write(
        cwd.join("opencode.json"),
        r#"{"mcp":{"opencode-only":{"type":"local"}}}"#,
    )
    .unwrap();
    let bridge = test_bridge(root.path(), admin_profile());
    bridge
        .scope_settings
        .lock()
        .await
        .set(
            "oc_1",
            larkline_contract::model::scope_settings::ScopeSettings {
                cwd: Some(cwd.to_string_lossy().to_string()),
                agent_id: Some(ProviderId::new("opencode")),
                ..Default::default()
            },
        )
        .unwrap();
    let mcp = dispatch(&bridge, &p2p("/mcp"), "/mcp").await;
    assert!(mcp.reply.contains("opencode-only"), "{}", mcp.reply);
    assert!(!mcp.reply.contains("claude-only"), "{}", mcp.reply);
}
