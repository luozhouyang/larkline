//! `/agent` commands: provider discovery, session provider switching and
//! capability inspection.
//!
//! `/agent use <provider>` changes only the active provider binding for the
//! scope. It never clears another provider's session record: the stored
//! `SessionEntry` keeps its own `agent_id`, and the run flow resolves
//! resumable sessions through `resume_for_agent` so a different provider's
//! native session id can never be reused.

use super::*;

pub mod agents;
mod inspect_support;
pub mod mcp;
pub mod memory;
pub mod permissions;
pub mod skills;

use crate::config::ProfileConfig;
use larkline_kernel::domain::AgentTransport;
use larkline_kernel::domain::capabilities::{AgentCapabilities, CapabilitySupport};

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
        .and_then(|entry| {
            entry
                .resume_for_agent(effective.agent, &cwd_text)
                .map(str::to_string)
        });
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
        .and_then(|entry| entry.resume_for_agent(kind, &cwd_text).map(str::to_string))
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

/// `/agent` usage text.
pub const AGENT_USAGE: &str = "用法：`/agent [list|show|use <provider>|capabilities]`\n\
可用 Provider：claude、codex、opencode、pi、omp";

/// Parsed `/agent` subcommand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentCommand {
    List,
    Show,
    Use(String),
    Capabilities,
    Usage,
}

/// Pure `/agent` parser. Bare `/agent` behaves like `/agent list`.
pub fn parse_agent(args: &str) -> AgentCommand {
    let trimmed = args.trim();
    if trimmed.is_empty() {
        return AgentCommand::List;
    }
    let (sub, rest) = match trimmed.find(char::is_whitespace) {
        Some(index) => (&trimmed[..index], trimmed[index..].trim()),
        None => (trimmed, ""),
    };
    match (sub.to_ascii_lowercase().as_str(), rest.is_empty()) {
        ("list", true) => AgentCommand::List,
        ("show", true) => AgentCommand::Show,
        ("use", false) => AgentCommand::Use(rest.to_string()),
        ("capabilities" | "caps", true) => AgentCommand::Capabilities,
        _ => AgentCommand::Usage,
    }
}

/// Parse a stable provider id/alias accepted by `/agent`, `/session agent`
/// and `/new --agent`.
pub fn parse_provider_id(raw: &str) -> Option<AgentKind> {
    let normalized = raw.trim().to_ascii_lowercase();
    if matches!(
        normalized.as_str(),
        "claude-code" | "claude code" | "claude_code"
    ) {
        return Some(AgentKind::Claude);
    }
    AgentKind::from_provider_id(&normalized)
}

/// Parse an agent id/name accepted by `/session agent`.
pub fn parse_session_agent(raw: &str) -> Option<AgentKind> {
    parse_provider_id(raw)
}

/// Effective transport for `kind`: explicit `agents.providers.<id>.transport`
/// when present and valid, otherwise the provider default (Pi defaults to ACP,
/// OMP and the legacy Claude/Codex providers stay native).
pub fn agent_transport(profile: &ProfileConfig, kind: AgentKind) -> AgentTransport {
    profile
        .agents
        .as_ref()
        .and_then(|agents| agents.providers.as_ref())
        .and_then(|providers| providers.get(&kind))
        .and_then(|provider| provider.transport())
        .unwrap_or_else(|| kind.default_transport())
}

/// Whether the transport came from an explicit `agents.providers` entry.
pub fn agent_transport_is_configured(profile: &ProfileConfig, kind: AgentKind) -> bool {
    profile
        .agents
        .as_ref()
        .and_then(|agents| agents.providers.as_ref())
        .and_then(|providers| providers.get(&kind))
        .and_then(|provider| provider.transport())
        .is_some()
}

pub fn agent_kind_label(kind: AgentKind) -> &'static str {
    match kind {
        AgentKind::Claude => "claude",
        AgentKind::Codex => "codex",
        AgentKind::Opencode => "opencode",
        AgentKind::Pi => "pi",
        AgentKind::Omp => "omp",
    }
}
