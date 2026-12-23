//! `/agent` commands: provider discovery, session provider switching and
//! capability inspection.
//!
//! `/agent use <provider>` changes only the active provider binding for the
//! scope. It never clears another provider's session record: the stored
//! `SessionEntry` keeps its own `agent_id`, and the run flow resolves
//! resumable sessions through `resume_for_agent` so a different provider's
//! native session id can never be reused.

use super::*;
use crate::config::ProfileConfig;
use crate::domain::capabilities::{AgentCapabilities, CapabilitySupport};
use crate::domain::command::{
    AGENT_USAGE, AgentCommand, agent_transport, agent_transport_is_configured, parse_agent,
    parse_provider_id,
};

/// Dispatch `/agent ...`. `/agent use` is admin-gated; the read-only forms
/// are open to any message policy-admitted user, matching `/session show`.
pub(super) async fn handle_agent(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    args: &str,
) -> CommandOutcome {
    let parsed = parse_agent(args);
    if matches!(parsed, AgentCommand::Use(_))
        && !bridge
            .can_run_admin_command(message_sender_id(message))
            .await
    {
        tracing::info!(command = "/agent use", "admin-deny");
        return CommandOutcome::reply(ADMIN_DENIED_REPLY);
    }
    let scope = scope_key(message);
    match parsed {
        AgentCommand::List => handle_agent_list(bridge).await,
        AgentCommand::Show => handle_agent_show(bridge, &scope).await,
        AgentCommand::Use(raw) => handle_agent_use(bridge, &scope, &raw).await,
        AgentCommand::Capabilities => handle_agent_capabilities(bridge, &scope).await,
        AgentCommand::Usage => CommandOutcome::reply(AGENT_USAGE),
    }
}

fn provider_line(kind: AgentKind, profile: &ProfileConfig, default: AgentKind) -> String {
    let transport = agent_transport(profile, kind);
    let source = if agent_transport_is_configured(profile, kind) {
        "configured"
    } else {
        "default"
    };
    let marker = if kind == default { "（默认）" } else { "" };
    format!(
        "- {} — {}{} · transport={} ({})",
        kind.binary_name(),
        kind.display_name(),
        marker,
        transport.as_str(),
        source
    )
}

async fn handle_agent_list(bridge: &Arc<CoreRuntime>) -> CommandOutcome {
    let profile = bridge.live_profile();
    let registry = bridge.agent_registry();
    let default = profile.default_agent();
    let mut lines = vec![format!(
        "🤖 可用 Provider（profile: {}）",
        bridge.profile_name
    )];
    let mut available = Vec::new();
    let mut unavailable = 0usize;
    for kind in profile.enabled_agents() {
        if !registry.is_enabled(kind) {
            continue;
        }
        let availability = registry.availability(kind).await;
        if availability.available {
            let mut line = provider_line(kind, &profile, default);
            if let Some(binary) = availability.binary.as_deref() {
                line.push_str(&format!(" · binary={}", binary.display()));
            }
            available.push(line);
        } else {
            unavailable += 1;
        }
    }
    if available.is_empty() {
        lines.push("当前没有可用且已启用的 Provider。".to_string());
    } else {
        lines.extend(available);
    }
    if unavailable > 0 {
        lines.push(format!(
            "另有 {unavailable} 个已启用 Provider 当前不可用，可用 `/doctor` 查看原因。"
        ));
    }
    lines.push(format!(
        "默认 Provider：{} (`{}`)",
        default.display_name(),
        default.binary_name()
    ));
    CommandOutcome::reply(lines.join("\n"))
}

async fn handle_agent_show(bridge: &Arc<CoreRuntime>, scope: &str) -> CommandOutcome {
    let profile = bridge.live_profile();
    let effective = bridge.resolve_effective_settings(scope, false).await;
    let registry = bridge.agent_registry();
    let availability = registry.availability(effective.agent).await;
    let capabilities = registry
        .capabilities(effective.agent, Some(effective.cwd.as_path()))
        .await;
    let transport = agent_transport(&profile, effective.agent);
    let transport_source = if agent_transport_is_configured(&profile, effective.agent) {
        "configured"
    } else {
        "default"
    };
    let cwd_text = effective.cwd.to_string_lossy().to_string();
    let session_id = bridge
        .sessions
        .raw(scope)
        .await
        .ok()
        .flatten()
        .filter(|entry| {
            entry.agent_id == Some(effective.agent)
                && entry.cwd.as_deref() == Some(cwd_text.as_str())
        })
        .and_then(|entry| entry.session_id);
    let enabled = profile
        .enabled_agents()
        .iter()
        .map(|kind| kind.binary_name())
        .collect::<Vec<_>>()
        .join(", ");
    let binary = availability
        .binary
        .as_deref()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "(default)".to_string());
    let available_text = if availability.available {
        "yes".to_string()
    } else {
        format!(
            "no ({})",
            availability.reason.as_deref().unwrap_or("unavailable")
        )
    };
    let mut lines = vec![
        "📋 当前 Provider".to_string(),
        format!(
            "provider: {} (`{}`)",
            effective.agent.display_name(),
            effective.agent.binary_name()
        ),
        format!(
            "default: {} (`{}`)",
            profile.default_agent().display_name(),
            profile.default_agent().binary_name()
        ),
        format!("transport: {} ({transport_source})", transport.as_str()),
        format!("enabled: {enabled}"),
        format!("available: {available_text}"),
        format!("binary: {binary}"),
        format!(
            "model: {} / effort: {}",
            effective.model.as_deref().unwrap_or("跟随默认"),
            effective.effort.as_deref().unwrap_or("跟随默认")
        ),
        format!(
            "session: {}",
            session_id
                .as_deref()
                .map(short_session_id)
                .unwrap_or_else(|| "(无)".to_string())
        ),
        "capabilities:".to_string(),
    ];
    lines.extend(capability_lines(&capabilities));
    for notice in &effective.notices {
        lines.push(format!("提示：{notice}"));
    }
    CommandOutcome::reply(lines.join("\n"))
}

async fn handle_agent_capabilities(bridge: &Arc<CoreRuntime>, scope: &str) -> CommandOutcome {
    let profile = bridge.live_profile();
    let effective = bridge.resolve_effective_settings(scope, false).await;
    let capabilities = bridge
        .agent_registry()
        .capabilities(effective.agent, Some(effective.cwd.as_path()))
        .await;
    let transport = agent_transport(&profile, effective.agent);
    let mut lines = vec![
        format!(
            "🧩 {} (`{}`) 能力",
            effective.agent.display_name(),
            effective.agent.binary_name()
        ),
        format!("transport: {}", transport.as_str()),
        format!(
            "available: {}",
            if capabilities.available { "yes" } else { "no" }
        ),
    ];
    if let Some(reason) = capabilities
        .unavailable_reason
        .as_deref()
        .filter(|reason| !reason.trim().is_empty())
    {
        lines.push(format!("unavailable reason: {reason}"));
    }
    lines.push("capabilities:".to_string());
    lines.extend(capability_lines(&capabilities));
    CommandOutcome::reply(lines.join("\n"))
}

async fn handle_agent_use(bridge: &Arc<CoreRuntime>, scope: &str, raw: &str) -> CommandOutcome {
    let raw = raw.trim();
    let Some(kind) = parse_provider_id(raw) else {
        return CommandOutcome::reply(format!(
            "未知 Provider：`{raw}`。可选：claude、codex、opencode、pi、omp。\n{AGENT_USAGE}"
        ));
    };
    let profile = bridge.live_profile();
    if !profile.enabled_agents().contains(&kind) {
        return CommandOutcome::reply(format!(
            "{} (`{}`) 未在当前 Profile 启用；请在 `agents.enabled` / `agents.providers` 中启用。",
            kind.display_name(),
            kind.binary_name()
        ));
    }
    let registry = bridge.agent_registry();
    if !registry.is_enabled(kind) {
        return CommandOutcome::reply(format!(
            "{} (`{}`) 未在当前 Profile 启用。",
            kind.display_name(),
            kind.binary_name()
        ));
    }
    let availability = registry.availability(kind).await;
    if !availability.available {
        let reason = availability
            .reason
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| "二进制不可用".to_string());
        return CommandOutcome::reply(format!("{} 当前不可用：{reason}", kind.display_name()));
    }
    let effective = bridge.resolve_effective_settings(scope, false).await;
    let capabilities = registry
        .capabilities(kind, Some(effective.cwd.as_path()))
        .await;
    if !capabilities.available {
        let reason = capabilities
            .unavailable_reason
            .clone()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| "不可用".to_string());
        return CommandOutcome::reply(format!("{} 当前不可用：{reason}", kind.display_name()));
    }
    let stored = bridge
        .scope_settings_store()
        .get(scope)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    let fallback = resolve_selection_with_fallback(
        &capabilities,
        stored.model.as_deref(),
        stored.effort.as_deref(),
    );
    let mut notices = fallback.notices.clone();
    if stored.model.is_none()
        && let Some(default_model) = profile.default_model()
        && !capabilities.has_model(default_model)
    {
        notices.push(format!(
            "机器人默认模型 `{default_model}` 对 {} 不可用，新会话将回落默认。",
            kind.display_name()
        ));
    }
    if stored.effort.is_none()
        && let Some(default_effort) = profile.default_effort()
        && !capabilities.has_effort(default_effort)
    {
        notices.push(format!(
            "机器人默认思考强度 `{default_effort}` 对 {} 不可用，新会话将回落默认。",
            kind.display_name()
        ));
    }
    if let Err(err) = update_scope_settings(bridge, scope, |settings| {
        settings.agent_id = Some(kind);
        settings.model = fallback.selection.model.clone();
        settings.effort = fallback.selection.effort.clone();
    })
    .await
    {
        return CommandOutcome::reply(err);
    }
    // Interrupt and bump the generation so an in-flight run from the old
    // provider cannot write its session back, but leave the stored session
    // entry intact: provider isolation is enforced by its `agent_id` binding.
    let interrupted = bridge.interrupt_scope(scope);
    bridge.bump_scope_generation(scope);
    let cwd_text = effective.cwd.to_string_lossy().to_string();
    let reusable = bridge
        .sessions
        .raw(scope)
        .await
        .ok()
        .flatten()
        .filter(|entry| {
            entry.agent_id == Some(kind)
                && entry.cwd.as_deref() == Some(cwd_text.as_str())
                && entry.session_id.is_some()
        })
        .is_some();
    let transport = agent_transport(&profile, kind);
    let mut reply = format!(
        "✓ 会话 Provider 已切换为 {}（`{}`，transport={}，下一次运行生效）",
        kind.display_name(),
        kind.binary_name(),
        transport.as_str()
    );
    if interrupted {
        reply.push_str("\n已中断当前运行。");
    }
    if reusable {
        reply.push_str("\n提示：该 Provider 已有可恢复的原生会话。");
    } else {
        reply.push_str("\n提示：不会复用其他 Provider 的原生 Session ID。");
    }
    for notice in &notices {
        reply.push_str(&format!("\n提示：{notice}"));
    }
    CommandOutcome::applied(
        reply,
        CommandEffect::SessionAgentChanged {
            scope: scope.to_string(),
            agent: kind,
        },
    )
}

fn bool_support(value: bool) -> &'static str {
    if value { "supported" } else { "unsupported" }
}

fn support_label(value: CapabilitySupport) -> &'static str {
    match value {
        CapabilitySupport::Supported => "supported",
        CapabilitySupport::Unsupported => "unsupported",
        CapabilitySupport::Experimental => "experimental",
        CapabilitySupport::Unknown => "unknown",
    }
}

fn capability_lines(capabilities: &AgentCapabilities) -> Vec<String> {
    let extensions = if capabilities.native_extensions.is_empty() {
        "none".to_string()
    } else {
        capabilities.native_extensions.join(", ")
    };
    vec![
        format!("  streaming: {}", bool_support(capabilities.streaming)),
        format!("  thinking: {}", support_label(capabilities.thinking)),
        format!(
            "  tool_updates: {}",
            bool_support(capabilities.tool_updates)
        ),
        format!(
            "  permission_requests: {}",
            bool_support(capabilities.permission_requests)
        ),
        format!(
            "  user_questions: {}",
            bool_support(capabilities.user_questions)
        ),
        format!("  image_input: {}", bool_support(capabilities.image_input)),
        format!(
            "  file_attachments: {}",
            bool_support(capabilities.file_attachments)
        ),
        format!(
            "  session_resume: {}",
            bool_support(capabilities.session_resume)
        ),
        format!(
            "  model_selection: {}",
            bool_support(capabilities.model_selection)
        ),
        format!(
            "  effort_selection: {}",
            bool_support(capabilities.effort_selection)
        ),
        format!(
            "  mode_selection: {}",
            bool_support(capabilities.mode_selection)
        ),
        format!(
            "  plan_updates: {}",
            bool_support(capabilities.plan_updates)
        ),
        format!(
            "  diff_updates: {}",
            bool_support(capabilities.diff_updates)
        ),
        format!("  usage: {}", bool_support(capabilities.usage)),
        format!("  subagents: {}", bool_support(capabilities.subagents)),
        format!("  native_extensions: {extensions}"),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::commands::handle;
    use crate::config::{Access, AgentsConfig};
    use crate::domain::capabilities::AgentAvailability;
    use crate::domain::scope_settings::ScopeSettings;
    use crate::ports::agent::{AgentError, AgentRuntimeSnapshot, AgentSessionSummary};
    use crate::test_support::{TestAgentAdapter, TestBridge};
    use async_trait::async_trait;
    use serde_json::json;
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};

    struct StaticAdapter {
        kind: AgentKind,
    }

    #[async_trait]
    impl TestAgentAdapter for StaticAdapter {
        fn kind(&self) -> AgentKind {
            self.kind
        }

        async fn availability(&self) -> AgentAvailability {
            AgentAvailability::available(PathBuf::from(format!(
                "/fake/{}",
                self.kind.binary_name()
            )))
        }

        async fn capabilities(&self, _project: Option<&Path>) -> AgentCapabilities {
            crate::domain::capabilities::static_capabilities(self.kind)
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
        enabled: Vec<AgentKind>,
        binaries: BTreeMap<AgentKind, String>,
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
            vec![AgentKind::Claude, AgentKind::Codex],
            BTreeMap::from([
                (AgentKind::Claude, claude.to_string_lossy().to_string()),
                (
                    AgentKind::Codex,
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
        assert!(!outcome.reply.contains("codex"), "{}", outcome.reply);
        assert!(!outcome.reply.contains("opencode"), "{}", outcome.reply);
        assert!(!outcome.reply.contains("pi"), "{}", outcome.reply);
        assert_eq!(outcome.effect, CommandEffect::None);
    }

    #[tokio::test]
    async fn show_and_capabilities_report_provider_transport_and_unsupported_features() {
        let root = tempfile::tempdir().unwrap();
        let claude = root.path().join("claude-bin");
        fake_executable(&claude);
        let mut profile = admin_profile(
            vec![AgentKind::Claude],
            BTreeMap::from([(AgentKind::Claude, claude.to_string_lossy().to_string())]),
        );
        profile.agents.as_mut().unwrap().providers = Some(BTreeMap::from([(
            AgentKind::Claude,
            crate::config::ProviderConfig {
                transport: Some("native".to_string()),
                ..Default::default()
            },
        )]));
        let bridge = TestBridge::new(root.path(), profile);
        bridge.agent_registry().register(Arc::new(StaticAdapter {
            kind: AgentKind::Claude,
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
            vec![AgentKind::Claude, AgentKind::Codex],
            BTreeMap::from([
                (AgentKind::Claude, claude.to_string_lossy().to_string()),
                (AgentKind::Codex, codex.to_string_lossy().to_string()),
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
                    agent_id: Some(AgentKind::Claude),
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
            .set_agent("oc_1", AgentKind::Claude, "sess-claude", &cwd_text)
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
                agent: AgentKind::Codex,
            }
        );
        let stored = bridge
            .scope_settings_store()
            .lock()
            .await
            .get("oc_1")
            .cloned()
            .expect("settings");
        assert_eq!(stored.agent_id, Some(AgentKind::Codex));
        // The old provider's session record is preserved.
        let entry = bridge
            .sessions
            .lock()
            .await
            .raw("oc_1")
            .cloned()
            .expect("session record preserved");
        assert_eq!(entry.agent_id, Some(AgentKind::Claude));
        assert_eq!(entry.session_id.as_deref(), Some("sess-claude"));
        // And it is never resumed through the new provider.
        assert_eq!(
            bridge
                .sessions
                .lock()
                .await
                .resume_for_agent("oc_1", AgentKind::Codex, &cwd_text),
            None
        );
        assert_eq!(
            bridge
                .sessions
                .lock()
                .await
                .resume_for_agent("oc_1", AgentKind::Claude, &cwd_text),
            Some("sess-claude")
        );
    }

    #[tokio::test]
    async fn use_rejects_unknown_and_disabled_providers_without_changes() {
        let root = tempfile::tempdir().unwrap();
        let claude = root.path().join("claude-bin");
        fake_executable(&claude);
        let profile = admin_profile(
            vec![AgentKind::Claude],
            BTreeMap::from([(AgentKind::Claude, claude.to_string_lossy().to_string())]),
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
                enabled: Some(vec![AgentKind::Claude, AgentKind::Codex]),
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
        assert_eq!(outcome.reply, ADMIN_DENIED_REPLY);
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
            ("--agent pi", AgentKind::Pi),
            ("ops --agent=omp", AgentKind::Omp),
            ("\"my group\" --agent \"pi\"", AgentKind::Pi),
        ] {
            let args = crate::application::new_session::parse_new_session_args(input)
                .unwrap_or_else(|error| panic!("{input}: {error}"));
            assert_eq!(args.agent, Some(expected), "{input}");
        }
        let error = crate::application::new_session::parse_new_session_args("--agent bogus")
            .expect_err("unknown rejected");
        assert!(error.contains("未知的 agent"), "{error}");
        let duplicate =
            crate::application::new_session::parse_new_session_args("--agent pi --agent omp")
                .expect_err("duplicate agent rejected");
        assert!(duplicate.contains("不能重复"), "{duplicate}");
    }
}
