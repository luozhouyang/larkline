use crate::commands::{CommandEffect, CommandOutcome, handle};
use crate::config::{Access, AgentsConfig, ProfileConfig};
use crate::test_support::{TestAgentAdapter, TestBridge};
use async_trait::async_trait;
use larkline_contract::model::scope_settings::ScopeSettings;
use larkline_contract::ports::agent::{AgentError, AgentRuntimeSnapshot, AgentSessionSummary};
use larkline_kernel::config::ProviderId;
use larkline_kernel::domain::capabilities::{AgentAvailability, AgentCapabilities};
use larkline_kernel::domain::message::InboundMessage;
use serde_json::json;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

struct StaticAdapter {
    kind: ProviderId,
}

#[async_trait]
impl TestAgentAdapter for StaticAdapter {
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
}

fn admin_profile(
    enabled: Vec<ProviderId>,
    binaries: BTreeMap<ProviderId, String>,
) -> ProfileConfig {
    ProfileConfig {
        agents: Some(AgentsConfig {
            enabled: Some(enabled),
            binaries: Some(binaries),
            ..AgentsConfig::default()
        }),
        access: Some(Access {
            admins: vec!["ou_admin".to_string()],
            ..Access::default()
        }),
        ..ProfileConfig::default()
    }
}

fn message(text: &str) -> InboundMessage {
    serde_json::from_value(json!({
        "message_id": "om_test",
        "chat_id": "oc_1",
        "chat_type": "group",
        "sender_id": "ou_admin",
        "sender": { "open_id": "ou_admin", "sender_type": "user" },
        "text": text,
    }))
    .expect("normalized message")
}

fn fake_executable(path: &Path) {
    std::fs::write(path, "#!/bin/sh\nexit 0\n").expect("write fake executable");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake executable");
    }
}

async fn run_agent(bridge: &Arc<TestBridge>, args: &str) -> CommandOutcome {
    let text = if args.is_empty() {
        "/agent".to_string()
    } else {
        format!("/agent {args}")
    };
    handle(&bridge.core, &message(&text), "/agent", args)
        .await
        .expect("owned command")
}

#[tokio::test]
async fn list_shows_enabled_available_and_marks_unavailable() {
    let root = tempfile::tempdir().unwrap();
    let claude = root.path().join("claude-bin");
    fake_executable(&claude);
    let codex_missing = root.path().join("missing-codex");
    let profile = admin_profile(
        vec![ProviderId::new("claude"), ProviderId::new("codex")],
        BTreeMap::from([
            (
                ProviderId::new("claude"),
                claude.to_string_lossy().to_string(),
            ),
            (
                ProviderId::new("codex"),
                codex_missing.to_string_lossy().to_string(),
            ),
        ]),
    );
    let bridge = TestBridge::new(root.path(), profile);
    let outcome = run_agent(&bridge, "list").await;
    assert!(outcome.reply.contains("Claude Code"), "{}", outcome.reply);
    assert!(outcome.reply.contains("claude"), "{}", outcome.reply);
    assert!(
        outcome.reply.contains("transport=native_stdio"),
        "{}",
        outcome.reply
    );
    assert!(
        outcome.reply.contains("1 个已启用 Provider 当前不可用"),
        "{}",
        outcome.reply
    );
    assert!(!outcome.reply.contains("`codex`"), "{}", outcome.reply);
    assert!(!outcome.reply.contains("`opencode`"), "{}", outcome.reply);
    assert!(!outcome.reply.contains("`pi`"), "{}", outcome.reply);
    assert_eq!(outcome.effect, CommandEffect::None);
}

#[tokio::test]
async fn show_and_capabilities_report_provider_transport_and_unsupported_features() {
    let root = tempfile::tempdir().unwrap();
    let claude = root.path().join("claude-bin");
    fake_executable(&claude);
    let mut profile = admin_profile(
        vec![ProviderId::new("claude")],
        BTreeMap::from([(
            ProviderId::new("claude"),
            claude.to_string_lossy().to_string(),
        )]),
    );
    profile.agents.as_mut().unwrap().providers = Some(BTreeMap::from([(
        ProviderId::new("claude"),
        crate::config::ProviderConfig {
            transport: Some("native".to_string()),
            ..Default::default()
        },
    )]));
    let bridge = TestBridge::new(root.path(), profile);
    bridge.agent_registry().register(Arc::new(StaticAdapter {
        kind: ProviderId::new("claude"),
    }));

    let shown = run_agent(&bridge, "show").await;
    assert!(
        shown.reply.contains("provider: Claude Code (`claude`)"),
        "{}",
        shown.reply
    );
    assert!(
        shown.reply.contains("transport: native_stdio (configured)"),
        "{}",
        shown.reply
    );
    assert!(
        shown.reply.contains("streaming: supported"),
        "{}",
        shown.reply
    );
    assert!(
        shown.reply.contains("subagents: unsupported"),
        "{}",
        shown.reply
    );
    assert_eq!(shown.effect, CommandEffect::None);

    let caps = run_agent(&bridge, "capabilities").await;
    assert!(
        caps.reply.contains("Claude Code (`claude`) 能力"),
        "{}",
        caps.reply
    );
    assert!(
        caps.reply.contains("permission_requests: supported"),
        "{}",
        caps.reply
    );
    assert!(
        caps.reply.contains("subagents: unsupported"),
        "{}",
        caps.reply
    );
    assert!(
        caps.reply.contains("native_extensions: none"),
        "{}",
        caps.reply
    );
    assert_eq!(caps.effect, CommandEffect::None);
}

#[tokio::test]
async fn use_switches_provider_without_deleting_other_session_records() {
    let root = tempfile::tempdir().unwrap();
    let claude = root.path().join("claude-bin");
    let codex = root.path().join("codex-bin");
    fake_executable(&claude);
    fake_executable(&codex);
    let profile = admin_profile(
        vec![ProviderId::new("claude"), ProviderId::new("codex")],
        BTreeMap::from([
            (
                ProviderId::new("claude"),
                claude.to_string_lossy().to_string(),
            ),
            (
                ProviderId::new("codex"),
                codex.to_string_lossy().to_string(),
            ),
        ]),
    );
    let bridge = TestBridge::new(root.path(), profile);
    let cwd = root.path().join("ws");
    std::fs::create_dir_all(&cwd).unwrap();
    let cwd_text = cwd.canonicalize().unwrap().to_string_lossy().to_string();
    bridge
        .scope_settings_store()
        .lock()
        .await
        .set(
            "oc_1",
            ScopeSettings {
                cwd: Some(cwd_text.clone()),
                agent_id: Some(ProviderId::new("claude")),
                model: Some("claude-sonnet-5".to_string()),
                effort: Some("high".to_string()),
                ..ScopeSettings::default()
            },
        )
        .unwrap();
    bridge
        .sessions
        .lock()
        .await
        .set_agent("oc_1", ProviderId::new("claude"), "sess-claude", &cwd_text)
        .unwrap();

    let switched = run_agent(&bridge, "use codex").await;
    assert!(switched.reply.contains("Codex"), "{}", switched.reply);
    assert!(switched.reply.contains("codex"), "{}", switched.reply);
    assert!(
        switched.reply.contains("不会复用其他 Provider"),
        "{}",
        switched.reply
    );
    assert_eq!(
        switched.effect,
        CommandEffect::SessionAgentChanged {
            scope: "oc_1".to_string(),
            agent: ProviderId::new("codex"),
        }
    );
    let stored = bridge
        .scope_settings_store()
        .lock()
        .await
        .get("oc_1")
        .cloned()
        .expect("settings");
    assert_eq!(stored.agent_id, Some(ProviderId::new("codex")));
    // The old provider's session record is preserved.
    let entry = bridge
        .sessions
        .lock()
        .await
        .raw("oc_1")
        .cloned()
        .expect("session record preserved");
    assert_eq!(entry.agent_id, Some(ProviderId::new("claude")));
    assert_eq!(entry.session_id.as_deref(), Some("sess-claude"));
    // And it is never resumed through the new provider.
    assert_eq!(
        bridge
            .sessions
            .lock()
            .await
            .resume_for_agent("oc_1", ProviderId::new("codex"), &cwd_text),
        None
    );
    assert_eq!(
        bridge
            .sessions
            .lock()
            .await
            .resume_for_agent("oc_1", ProviderId::new("claude"), &cwd_text),
        Some("sess-claude")
    );
}

#[tokio::test]
async fn use_rejects_unknown_and_disabled_providers_without_changes() {
    let root = tempfile::tempdir().unwrap();
    let claude = root.path().join("claude-bin");
    fake_executable(&claude);
    let profile = admin_profile(
        vec![ProviderId::new("claude")],
        BTreeMap::from([(
            ProviderId::new("claude"),
            claude.to_string_lossy().to_string(),
        )]),
    );
    let bridge = TestBridge::new(root.path(), profile);

    let unknown = run_agent(&bridge, "use bogus").await;
    assert!(unknown.reply.contains("未知 Provider"), "{}", unknown.reply);
    assert_eq!(unknown.effect, CommandEffect::None);

    let disabled = run_agent(&bridge, "use pi").await;
    assert!(
        disabled.reply.contains("未在当前 Profile 启用"),
        "{}",
        disabled.reply
    );
    assert_eq!(disabled.effect, CommandEffect::None);

    let missing = run_agent(&bridge, "use codex").await;
    assert!(
        missing.reply.contains("未在当前 Profile 启用"),
        "{}",
        missing.reply
    );
    assert_eq!(missing.effect, CommandEffect::None);
}

#[tokio::test]
async fn use_is_admin_gated() {
    let root = tempfile::tempdir().unwrap();
    let claude = root.path().join("claude-bin");
    fake_executable(&claude);
    let profile = ProfileConfig {
        agents: Some(AgentsConfig {
            enabled: Some(vec![ProviderId::new("claude"), ProviderId::new("codex")]),
            ..AgentsConfig::default()
        }),
        access: Some(Access::default()),
        ..ProfileConfig::default()
    };
    let bridge = TestBridge::new(root.path(), profile);
    let msg: InboundMessage = serde_json::from_value(json!({
        "message_id": "om_test",
        "chat_id": "oc_1",
        "chat_type": "group",
        "sender_id": "ou_visitor",
        "sender": { "open_id": "ou_visitor", "sender_type": "user" },
        "text": "/agent use codex",
    }))
    .unwrap();
    let outcome = handle(&bridge.core, &msg, "/agent", "use codex")
        .await
        .expect("owned command");
    assert_eq!(
        outcome.reply,
        larkline_i18n::Localizer::zh().t(crate::commands::ADMIN_DENIED_KEY, &[])
    );
    assert_eq!(outcome.effect, CommandEffect::None);

    // Read-only forms stay available to non-admins.
    let listed = handle(&bridge.core, &msg, "/agent", "list")
        .await
        .expect("owned command");
    assert!(!listed.reply.is_empty());
    assert_eq!(listed.effect, CommandEffect::None);
}

#[test]
fn new_session_parser_accepts_new_provider_ids() {
    for (input, expected) in [
        ("--agent pi", ProviderId::new("pi")),
        ("ops --agent=omp", ProviderId::new("omp")),
        ("\"my group\" --agent \"pi\"", ProviderId::new("pi")),
    ] {
        let args = crate::commands::session::new::parse_new_session_args(input)
            .unwrap_or_else(|error| panic!("{input}: {error}"));
        assert_eq!(args.agent, Some(expected), "{input}");
    }
    let error = crate::commands::session::new::parse_new_session_args("--agent bogus")
        .expect_err("unknown rejected");
    assert!(error.contains("未知的 agent"), "{error}");
    let duplicate = crate::commands::session::new::parse_new_session_args("--agent pi --agent omp")
        .expect_err("duplicate agent rejected");
    assert!(duplicate.contains("不能重复"), "{duplicate}");
}
