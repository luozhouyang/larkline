use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};

use async_trait::async_trait;
use chrono::{TimeZone, Utc};
use serde_json::json;

use crate::commands::{CommandEffect, CommandOutcome, handle};
use crate::config::{Access, ProfileConfig, ProviderId, SecretInput, TenantBrand};
use crate::test_support::{TestAgentAdapter, TestBridge};
use larkline_contract::ports::agent::{
    AgentRuntimeSnapshot, AgentSessionSummary, SessionOperation, SessionOperationOutcome,
};
use larkline_contract::ports::durable::{EventRepository, TurnRepository};
use larkline_kernel::domain::agent_event::{AgentEvent, AgentEventEnvelope};
use larkline_kernel::domain::message::InboundMessage;
use larkline_kernel::domain::{
    AgentAvailability, AgentCapabilities, AgentError, AgentErrorKind, AgentSessionRecordId,
    EventId, SessionId, Turn, TurnId, TurnStatus, UsageInfo,
};

struct OpsAdapter {
    kind: ProviderId,
    ops: StdMutex<Vec<SessionOperation>>,
    stats: Option<SessionOperationOutcome>,
    compact_unsupported: bool,
    fork_id: Option<String>,
}

impl OpsAdapter {
    fn new(kind: ProviderId) -> Self {
        Self {
            kind,
            ops: StdMutex::new(Vec::new()),
            stats: None,
            compact_unsupported: false,
            fork_id: None,
        }
    }
}

#[async_trait]
impl TestAgentAdapter for OpsAdapter {
    fn kind(&self) -> ProviderId {
        self.kind
    }

    async fn availability(&self) -> AgentAvailability {
        AgentAvailability::available(PathBuf::from(format!("/fake/{}", self.kind.binary_name())))
    }

    async fn capabilities(
        &self,
        _project: Option<&Path>,
        locale: larkline_i18n::Localizer,
    ) -> AgentCapabilities {
        larkline_kernel::domain::capabilities::static_capabilities(self.kind, locale)
    }

    async fn list_sessions(&self, _cwd: &Path) -> Result<Vec<AgentSessionSummary>, AgentError> {
        Ok(Vec::new())
    }

    fn runtime_snapshot(
        &self,
        _project: Option<&Path>,
        _session_id: Option<&str>,
    ) -> AgentRuntimeSnapshot {
        AgentRuntimeSnapshot::default()
    }

    async fn session_operation(
        &self,
        _cwd: &Path,
        _native_session_id: Option<&str>,
        _model: Option<&str>,
        operation: SessionOperation,
    ) -> Result<SessionOperationOutcome, AgentError> {
        self.ops
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(operation.clone());
        match operation {
            SessionOperation::GetStats => self.stats.clone().ok_or_else(|| {
                AgentError::with_kind(AgentErrorKind::Unsupported, "stats unsupported")
            }),
            SessionOperation::Compact { .. } if self.compact_unsupported => Err(
                AgentError::with_kind(AgentErrorKind::Unsupported, "compact unsupported"),
            ),
            SessionOperation::Compact { .. } => Ok(SessionOperationOutcome {
                message: "已压缩上下文（测试）".to_string(),
                ..Default::default()
            }),
            SessionOperation::Fork => {
                let id = self.fork_id.clone().ok_or_else(|| {
                    AgentError::with_kind(AgentErrorKind::Unsupported, "fork unsupported")
                })?;
                Ok(SessionOperationOutcome {
                    message: format!("已创建分支 {id}"),
                    native_session_id: Some(id),
                    ..Default::default()
                })
            }
            SessionOperation::ExportHtml | SessionOperation::Undo => Err(AgentError::with_kind(
                AgentErrorKind::Unsupported,
                "operation unsupported",
            )),
            SessionOperation::Close
            | SessionOperation::SetMode { .. }
            | SessionOperation::ProviderCommand { .. } => Err(AgentError::with_kind(
                AgentErrorKind::Unsupported,
                "operation unsupported",
            )),
        }
    }
}

fn admin_profile() -> ProfileConfig {
    let mut profile = ProfileConfig::new(
        ProviderId::new("claude"),
        "cli_test",
        SecretInput::Plain("secret".into()),
        TenantBrand::Feishu,
    );
    profile.access = Some(Access {
        admins: vec!["ou_admin".into()],
        ..Access::default()
    });
    profile
}

fn plain_profile() -> ProfileConfig {
    let mut profile = ProfileConfig::new(
        ProviderId::new("claude"),
        "cli_test",
        SecretInput::Plain("secret".into()),
        TenantBrand::Feishu,
    );
    profile.access = Some(Access::default());
    profile
}

fn message(text: &str) -> InboundMessage {
    serde_json::from_value(json!({
        "message_id": "om_test",
        "chat_id": "oc_1",
        "chat_type": "p2p",
        "sender_id": "ou_admin",
        "sender": { "open_id": "ou_admin", "sender_type": "user" },
        "text": text,
    }))
    .expect("message fixture")
}

async fn dispatch(bridge: &Arc<TestBridge>, text: &str) -> CommandOutcome {
    let command = text.split_whitespace().next().expect("command");
    let args = text.get(command.len()..).unwrap_or_default().trim();
    handle(&bridge.core, &message(text), command, args)
        .await
        .unwrap_or_else(|| panic!("command should be owned: {text}"))
}

async fn set_cwd(bridge: &Arc<TestBridge>, cwd: &Path) {
    std::fs::create_dir_all(cwd).unwrap();
    bridge
        .workspaces
        .lock()
        .await
        .set("oc_1", cwd)
        .expect("set workspace");
}

async fn bind_session(bridge: &Arc<TestBridge>, agent: ProviderId, id: &str) {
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
        .set_agent("oc_1", agent, id, &cwd)
        .expect("set session");
}

#[test]
fn help_lists_expanded_commands() {
    let input = crate::commands::help::help_card_input(larkline_i18n::Localizer::zh());
    let commands: Vec<&str> = input
        .sections
        .iter()
        .flat_map(|section| section.entries.iter())
        .map(|entry| entry.command.as_str())
        .collect();
    for expected in [
        "/model",
        "/effort",
        "/context",
        "/usage",
        "/compact",
        "/review",
        "/init",
        "/permissions",
        "/mcp",
        "/skills",
        "/memory",
        "/export",
        "/plan",
        "/fork",
        "/undo",
        "/agents",
    ] {
        assert!(commands.contains(&expected), "help card missing {expected}");
    }
}

#[tokio::test]
async fn model_and_effort_aliases_query_and_update_scope() {
    let root = tempfile::tempdir().unwrap();
    let bridge = TestBridge::new(root.path(), admin_profile());
    let adapter = Arc::new(OpsAdapter::new(ProviderId::new("claude")));
    bridge.agent.register(adapter);

    let query = dispatch(&bridge, "/model").await;
    assert!(query.reply.contains("当前模型"), "{}", query.reply);
    assert!(query.reply.contains("claude-sonnet-5"), "{}", query.reply);

    let changed = dispatch(&bridge, "/model claude-sonnet-5").await;
    assert!(
        matches!(
            changed.effect,
            CommandEffect::SessionModelChanged { ref model, .. }
                if model.as_deref() == Some("claude-sonnet-5")
        ),
        "{:?}",
        changed.effect
    );
    assert_eq!(
        bridge
            .scope_settings
            .lock()
            .await
            .get("oc_1")
            .and_then(|settings| settings.model.clone()),
        Some("claude-sonnet-5".to_string())
    );

    let effort = dispatch(&bridge, "/effort high").await;
    assert!(
        matches!(
            effort.effect,
            CommandEffect::SessionEffortChanged { ref effort, .. }
                if effort.as_deref() == Some("high")
        ),
        "{:?}",
        effort.effect
    );

    let root2 = tempfile::tempdir().unwrap();
    let denied = TestBridge::new(root2.path(), plain_profile());
    denied
        .agent
        .register(Arc::new(OpsAdapter::new(ProviderId::new("claude"))));
    let response = dispatch(&denied, "/model claude-sonnet-5").await;
    assert_eq!(
        response.reply,
        larkline_i18n::Localizer::zh().t(crate::commands::ADMIN_DENIED_KEY, &[])
    );
}

#[tokio::test]
async fn context_and_usage_use_provider_stats_and_fallback() {
    let root = tempfile::tempdir().unwrap();
    let cwd = root.path().join("workspace");
    let bridge = TestBridge::new(root.path(), admin_profile());
    set_cwd(&bridge, &cwd).await;
    bind_session(&bridge, ProviderId::new("claude"), "sess-1").await;
    let adapter = Arc::new(OpsAdapter {
        kind: ProviderId::new("claude"),
        ops: StdMutex::new(Vec::new()),
        stats: Some(SessionOperationOutcome {
            message: "stats".to_string(),
            context_used: Some(100),
            context_size: Some(1000),
            usage: Some(UsageInfo {
                input_tokens: Some(10),
                output_tokens: Some(20),
                cached_input_tokens: Some(5),
                reasoning_output_tokens: Some(2),
                cost_usd: Some(0.01),
            }),
            ..Default::default()
        }),
        compact_unsupported: false,
        fork_id: None,
    });
    bridge.agent.register(adapter);

    let context = dispatch(&bridge, "/context").await;
    assert!(context.reply.contains("100 / 1000"), "{}", context.reply);
    assert!(context.reply.contains("输入 10"), "{}", context.reply);
    let usage = dispatch(&bridge, "/usage").await;
    assert!(usage.reply.contains("总 token: 30"), "{}", usage.reply);
    assert!(usage.reply.contains("费用 $0.0100"), "{}", usage.reply);

    let root2 = tempfile::tempdir().unwrap();
    let fallback = TestBridge::new(root2.path(), admin_profile());
    fallback
        .agent
        .register(Arc::new(OpsAdapter::new(ProviderId::new("claude"))));
    let empty = dispatch(&fallback, "/usage").await;
    assert!(empty.reply.contains("暂无用量数据"), "{}", empty.reply);
}

#[tokio::test]
async fn compact_uses_provider_operation_and_reports_unsupported() {
    let root = tempfile::tempdir().unwrap();
    let cwd = root.path().join("workspace");
    let bridge = TestBridge::new(root.path(), admin_profile());
    set_cwd(&bridge, &cwd).await;
    bind_session(&bridge, ProviderId::new("claude"), "sess-1").await;
    let adapter = Arc::new(OpsAdapter::new(ProviderId::new("claude")));
    bridge.agent.register(adapter.clone());

    let ok = dispatch(&bridge, "/compact focus on tests").await;
    assert!(ok.reply.contains("已压缩上下文"), "{}", ok.reply);
    let ops = adapter.ops.lock().unwrap().clone();
    assert!(matches!(
        ops.last(),
        Some(SessionOperation::Compact { instructions: Some(value) })
            if value == "focus on tests"
    ));

    let root2 = tempfile::tempdir().unwrap();
    let cwd2 = root2.path().join("workspace");
    let unsupported = TestBridge::new(root2.path(), admin_profile());
    set_cwd(&unsupported, &cwd2).await;
    bind_session(&unsupported, ProviderId::new("claude"), "sess-1").await;
    unsupported.agent.register(Arc::new(OpsAdapter {
        kind: ProviderId::new("claude"),
        ops: StdMutex::new(Vec::new()),
        stats: None,
        compact_unsupported: true,
        fork_id: None,
    }));
    let reply = dispatch(&unsupported, "/compact").await;
    assert!(
        reply.reply.contains("不支持 bridge 侧 `/compact`"),
        "{}",
        reply.reply
    );
    assert!(reply.reply.contains("/clear"), "{}", reply.reply);
}

#[tokio::test]
async fn plan_toggles_read_only_mode_and_requires_admin() {
    let root = tempfile::tempdir().unwrap();
    let bridge = TestBridge::new(root.path(), admin_profile());
    let show = dispatch(&bridge, "/plan").await;
    assert!(show.reply.contains("Plan mode: off"), "{}", show.reply);
    let on = dispatch(&bridge, "/plan on").await;
    assert!(bridge.core.plan_mode_enabled("oc_1"));
    assert!(
        matches!(
            on.effect,
            CommandEffect::PlanModeChanged {
                ref scope,
                enabled: true
            } if scope == "oc_1"
        ),
        "{:?}",
        on.effect
    );
    let off = dispatch(&bridge, "/plan off").await;
    assert!(!bridge.core.plan_mode_enabled("oc_1"));
    assert!(matches!(
        off.effect,
        CommandEffect::PlanModeChanged { enabled: false, .. }
    ));

    let root2 = tempfile::tempdir().unwrap();
    let denied = TestBridge::new(root2.path(), plain_profile());
    let reply = dispatch(&denied, "/plan on").await;
    assert_eq!(
        reply.reply,
        larkline_i18n::Localizer::zh().t(crate::commands::ADMIN_DENIED_KEY, &[])
    );
}

#[tokio::test]
async fn init_previews_confirms_and_protects_existing_file() {
    let root = tempfile::tempdir().unwrap();
    let cwd = root.path().join("workspace");
    let bridge = TestBridge::new(root.path(), admin_profile());
    set_cwd(&bridge, &cwd).await;
    bridge
        .agent
        .register(Arc::new(OpsAdapter::new(ProviderId::new("claude"))));

    let preview = dispatch(&bridge, "/init").await;
    assert!(preview.reply.contains("建议写入"), "{}", preview.reply);
    assert!(preview.reply.contains("CLAUDE.md"), "{}", preview.reply);
    assert!(!cwd.join("CLAUDE.md").exists());

    let confirm = dispatch(&bridge, "/init confirm").await;
    assert!(
        matches!(confirm.effect, CommandEffect::ProjectInitialized { .. }),
        "{:?}",
        confirm.effect
    );
    let written = std::fs::read_to_string(cwd.join("CLAUDE.md")).unwrap();
    assert!(written.contains("# Project Instructions"), "{written}");

    let existing = dispatch(&bridge, "/init").await;
    assert!(existing.reply.contains("已存在"), "{}", existing.reply);
    let forced = dispatch(&bridge, "/init --force").await;
    assert!(forced.reply.contains("建议写入"), "{}", forced.reply);
    let cancelled = dispatch(&bridge, "/init cancel").await;
    assert!(cancelled.reply.contains("已取消"), "{}", cancelled.reply);
    assert!(bridge.core.init_drafts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn permissions_mcp_skills_memory_and_agents_are_read_only_views() {
    let root = tempfile::tempdir().unwrap();
    let cwd = root.path().join("workspace");
    let bridge = TestBridge::new(root.path(), admin_profile());
    set_cwd(&bridge, &cwd).await;
    bridge
        .agent
        .register(Arc::new(OpsAdapter::new(ProviderId::new("claude"))));

    std::fs::write(
        cwd.join(".mcp.json"),
        r#"{"mcpServers":{"filesystem":{"command":"npx"}}}"#,
    )
    .unwrap();
    std::fs::create_dir_all(cwd.join(".claude/skills/demo")).unwrap();
    std::fs::write(cwd.join(".claude/skills/demo/SKILL.md"), "# Demo").unwrap();
    std::fs::write(cwd.join("CLAUDE.md"), "# Rules").unwrap();

    let permissions = dispatch(&bridge, "/permissions").await;
    assert!(
        permissions.reply.contains("default access:"),
        "{}",
        permissions.reply
    );
    let mcp = dispatch(&bridge, "/mcp").await;
    assert!(mcp.reply.contains("filesystem"), "{}", mcp.reply);
    let skills = dispatch(&bridge, "/skills").await;
    assert!(skills.reply.contains("demo"), "{}", skills.reply);
    let memory = dispatch(&bridge, "/memory").await;
    assert!(memory.reply.contains("CLAUDE.md"), "{}", memory.reply);
    let providers = dispatch(&bridge, "/providers").await;
    assert!(
        providers.reply.contains("Claude Code"),
        "{}",
        providers.reply
    );
    let provider = dispatch(&bridge, "/providers show claude").await;
    assert!(
        provider.reply.contains("native subagents"),
        "{}",
        provider.reply
    );
    let agents = dispatch(&bridge, "/agents").await;
    assert!(agents.reply.contains("子 Agent"), "{}", agents.reply);
}

#[tokio::test]
async fn export_writes_json_and_markdown_from_durable_records() {
    let root = tempfile::tempdir().unwrap();
    let cwd = root.path().join("workspace");
    let bridge = TestBridge::new(root.path(), admin_profile());
    set_cwd(&bridge, &cwd).await;

    let session_id = SessionId::new("session:oc_1");
    let agent_session_id = AgentSessionRecordId::new("agent-session:oc_1:claude");
    let turn_id = TurnId::new("turn-1");
    let now = Utc.timestamp_opt(1_700_000_000, 0).unwrap();
    bridge
        .durable
        .insert(&Turn {
            id: turn_id.clone(),
            session_id: session_id.clone(),
            agent_session_id: agent_session_id.clone(),
            sequence: 1,
            status: TurnStatus::Completed,
            idempotency_key: "k-1".to_string(),
            started_at: Some(now),
            completed_at: Some(now),
            error: None,
        })
        .await
        .unwrap();
    bridge
        .durable
        .append(
            &AgentEventEnvelope {
                event_id: EventId::new("event-1"),
                session_id,
                agent_session_id,
                turn_id: Some(turn_id),
                provider_id: ProviderId::new("claude"),
                sequence: 1,
                occurred_at: now,
                event: AgentEvent::TextDelta {
                    message_id: None,
                    text: "hello export".to_string(),
                },
                native: None,
            },
            now,
        )
        .await
        .unwrap();

    let json_reply = dispatch(&bridge, "/export json").await;
    assert!(
        json_reply.reply.contains("\"profile\""),
        "{}",
        json_reply.reply
    );
    assert!(json_reply.reply.contains("turn-1"), "{}", json_reply.reply);
    assert!(
        json_reply.reply.contains("hello export"),
        "{}",
        json_reply.reply
    );

    let md_reply = dispatch(&bridge, "/export markdown").await;
    assert!(
        md_reply.reply.contains("# Larkline Session Export"),
        "{}",
        md_reply.reply
    );
    assert!(
        md_reply.reply.contains("hello export"),
        "{}",
        md_reply.reply
    );

    let html_reply = dispatch(&bridge, "/export html").await;
    assert!(
        html_reply.reply.contains("<!doctype html>"),
        "{}",
        html_reply.reply
    );
    assert!(
        html_reply.reply.contains("hello export"),
        "{}",
        html_reply.reply
    );

    let file_reply = dispatch(&bridge, "/export md report.md").await;
    assert!(
        file_reply.reply.contains("report.md"),
        "{}",
        file_reply.reply
    );
    let files = bridge
        .platform
        .sent_files
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    assert!(
        files.iter().any(|(_, name, bytes)| {
            name == "report.md" && String::from_utf8_lossy(bytes).contains("hello export")
        }),
        "sent files: {:?}",
        files.iter().map(|(_, name, _)| name).collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn fork_switches_scope_and_undo_reports_provider_limitations() {
    let root = tempfile::tempdir().unwrap();
    let cwd = root.path().join("workspace");
    let bridge = TestBridge::new(root.path(), admin_profile());
    set_cwd(&bridge, &cwd).await;
    bind_session(&bridge, ProviderId::new("pi"), "old-session").await;
    // The default profile agent is Claude; force the effective agent to Pi.
    bridge
        .scope_settings
        .lock()
        .await
        .set(
            "oc_1",
            larkline_contract::model::scope_settings::ScopeSettings {
                cwd: Some(cwd.to_string_lossy().to_string()),
                agent_id: Some(ProviderId::new("pi")),
                ..Default::default()
            },
        )
        .unwrap();
    let adapter = Arc::new(OpsAdapter {
        kind: ProviderId::new("pi"),
        ops: StdMutex::new(Vec::new()),
        stats: None,
        compact_unsupported: false,
        fork_id: Some("fork-session".to_string()),
    });
    bridge.agent.register(adapter);

    let fork = dispatch(&bridge, "/fork").await;
    assert!(
        matches!(
            fork.effect,
            CommandEffect::SessionForked { ref session_id, .. } if session_id == "fork-session"
        ),
        "{:?}",
        fork.effect
    );
    let cwd_text = cwd.to_string_lossy();
    assert_eq!(
        bridge
            .sessions
            .lock()
            .await
            .resume_for_agent("oc_1", ProviderId::new("pi"), &cwd_text),
        Some("fork-session")
    );

    let undo = dispatch(&bridge, "/undo").await;
    assert!(
        undo.reply.contains("没有可验证的文件撤销协议"),
        "{}",
        undo.reply
    );
}

#[tokio::test]
async fn review_creates_background_review_task() {
    let root = tempfile::tempdir().unwrap();
    let cwd = root.path().join("workspace");
    std::fs::create_dir_all(&cwd).unwrap();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(&cwd)
            .args(args)
            .output()
            .expect("git");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    git(&["init", "-q"]);
    git(&["config", "user.email", "test@example.com"]);
    git(&["config", "user.name", "Test"]);
    std::fs::write(cwd.join("a.txt"), "a\n").unwrap();
    git(&["add", "a.txt"]);
    git(&["commit", "-q", "-m", "init"]);
    std::fs::write(cwd.join("a.txt"), "b\n").unwrap();

    let bridge = TestBridge::new(root.path(), admin_profile());
    set_cwd(&bridge, &cwd).await;
    bridge
        .agent
        .register(Arc::new(OpsAdapter::new(ProviderId::new("claude"))));

    let reply = dispatch(&bridge, "/review").await;
    assert!(
        reply.reply.contains("已创建代码审查任务"),
        "{}",
        reply.reply
    );
    let groups = bridge.core.task_groups.lock().unwrap();
    assert_eq!(groups.len(), 1);
    let group = groups.values().next().unwrap();
    assert!(group.goal.contains("请审查"), "{}", group.goal);
}
