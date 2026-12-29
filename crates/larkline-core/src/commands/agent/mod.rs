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
pub mod commands;
mod inspect_support;
pub mod mcp;
pub mod memory;
pub mod permissions;
pub mod providers;
pub mod skills;

use crate::config::ProfileConfig;
use larkline_i18n::Localizer;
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
    let scope = scope_key(message);
    let locale = bridge.localizer_for_scope(&scope).await;
    if matches!(parsed, AgentCommand::Use(_))
        && !bridge
            .can_run_admin_command(message_sender_id(message))
            .await
    {
        tracing::info!(command = "/agent use", "admin-deny");
        return CommandOutcome::reply(locale.t(ADMIN_DENIED_KEY, &[]));
    }
    match parsed {
        AgentCommand::List => handle_agent_list(bridge, locale).await,
        AgentCommand::Show => handle_agent_show(bridge, &scope, locale).await,
        AgentCommand::Use(raw) => handle_agent_use(bridge, &scope, &raw, locale).await,
        AgentCommand::Capabilities => handle_agent_capabilities(bridge, &scope, locale).await,
        AgentCommand::Usage => {
            let profile = bridge.live_profile();
            CommandOutcome::reply(agent_usage_text(&profile, locale))
        }
    }
}

/// Display name for a provider using the active profile's catalog (custom
/// providers fall back to their configured `displayName`).
pub fn provider_display_name(profile: &ProfileConfig, kind: ProviderId) -> String {
    larkline_kernel::provider_catalog::ProviderCatalog::effective(profile)
        .get(&kind)
        .map(|definition| definition.display_name.clone())
        .unwrap_or_else(|| kind.display_name())
}

/// Comma-separated provider ids available in `profile` (or built-in ids when
/// nothing is enabled).
pub fn available_providers_text(profile: &ProfileConfig) -> String {
    let enabled = profile.enabled_agents();
    let ids = if enabled.is_empty() {
        larkline_kernel::provider_catalog::builtin_ids()
    } else {
        enabled
    };
    ids.iter()
        .map(|id| id.as_str().to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Localized `/agent` usage text listing `profile`'s usable providers.
pub fn agent_usage_text(profile: &ProfileConfig, locale: Localizer) -> String {
    let available = available_providers_text(profile);
    locale.t(AGENT_USAGE_KEY, &[("available", available.as_str())])
}

fn capability_source_label(
    bridge: &Arc<CoreRuntime>,
    profile: &ProfileConfig,
    provider: ProviderId,
) -> &'static str {
    if bridge
        .agent_registry()
        .has_negotiated_capabilities(provider)
    {
        return "negotiated";
    }
    let negotiated_baseline =
        larkline_kernel::provider_catalog::ProviderCatalog::effective(profile)
            .get(&provider)
            .is_some_and(|definition| definition.capability_baseline.negotiated);
    if negotiated_baseline {
        "baseline"
    } else {
        "static"
    }
}

fn provider_line(
    locale: Localizer,
    kind: ProviderId,
    profile: &ProfileConfig,
    default: ProviderId,
) -> String {
    let transport = agent_transport(profile, kind);
    let catalog = larkline_kernel::provider_catalog::ProviderCatalog::effective(profile);
    let origin = catalog.get(&kind).map(|definition| definition.origin);
    let source = if origin == Some(larkline_kernel::provider_catalog::ProviderOrigin::Custom) {
        locale.t("commands.agent.source_custom", &[])
    } else if agent_transport_is_configured(profile, kind) {
        locale.t("commands.agent.source_configured", &[])
    } else {
        locale.t("commands.agent.source_default", &[])
    };
    let marker = if kind == default {
        locale.t("commands.agent.default_marker", &[])
    } else {
        String::new()
    };
    larkline_i18n::tr!(
        locale,
        "commands.agent.provider_line",
        id = kind.as_str(),
        name = provider_display_name(profile, kind),
        marker = marker,
        transport = transport.as_str(),
        source = source
    )
}

async fn handle_agent_list(bridge: &Arc<CoreRuntime>, locale: Localizer) -> CommandOutcome {
    let profile = bridge.live_profile();
    let registry = bridge.agent_registry();
    let default = profile.default_agent();
    let mut lines = vec![larkline_i18n::tr!(
        locale,
        "commands.agent.list_header",
        profile = bridge.profile_name
    )];
    let mut available = Vec::new();
    let mut unavailable = 0usize;
    for kind in profile.enabled_agents() {
        if !registry.is_enabled(kind) {
            continue;
        }
        let availability = registry.availability(kind).await;
        if availability.available {
            let mut line = provider_line(locale, kind, &profile, default);
            if let Some(binary) = availability.binary.as_deref() {
                line.push_str(&format!(" · binary={}", binary.display()));
            }
            available.push(line);
        } else {
            unavailable += 1;
        }
    }
    if available.is_empty() {
        lines.push(locale.t("commands.agent.list_no_available", &[]));
    } else {
        lines.extend(available);
    }
    if unavailable > 0 {
        lines.push(larkline_i18n::tr!(
            locale,
            "commands.agent.list_unavailable_others",
            count = unavailable
        ));
    }
    lines.push(larkline_i18n::tr!(
        locale,
        "commands.agent.list_default_provider",
        name = provider_display_name(&profile, default),
        id = default.as_str()
    ));
    CommandOutcome::reply(lines.join("\n"))
}

async fn handle_agent_show(
    bridge: &Arc<CoreRuntime>,
    scope: &str,
    locale: Localizer,
) -> CommandOutcome {
    let profile = bridge.live_profile();
    let effective = bridge.resolve_effective_settings(scope, false).await;
    let registry = bridge.agent_registry();
    let availability = registry.availability(effective.agent).await;
    let capabilities = crate::commands::session::capabilities_with_snapshot(
        bridge,
        scope,
        effective.agent,
        effective.cwd.as_path(),
        locale,
    )
    .await;
    let transport = agent_transport(&profile, effective.agent);
    let capability_source = capability_source_label(bridge, &profile, effective.agent);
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
        .map(|kind| kind.as_str())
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
    let follow_default = locale.t("commands.agent.follow_default", &[]);
    let mut lines = vec![
        locale.t("commands.agent.show_header", &[]),
        format!(
            "provider: {} (`{}`)",
            provider_display_name(&profile, effective.agent),
            effective.agent
        ),
        format!(
            "default: {} (`{}`)",
            provider_display_name(&profile, profile.default_agent()),
            profile.default_agent()
        ),
        format!("transport: {} ({transport_source})", transport.as_str()),
        format!("capabilities source: {capability_source}"),
        format!("enabled: {enabled}"),
        format!("available: {available_text}"),
        format!("binary: {binary}"),
        format!(
            "model: {} / effort: {}",
            effective.model.as_deref().unwrap_or(&follow_default),
            effective.effort.as_deref().unwrap_or(&follow_default)
        ),
        format!(
            "session: {}",
            session_id
                .as_deref()
                .map(short_session_id)
                .unwrap_or_else(|| locale.t("commands.agent.none", &[]))
        ),
        "capabilities:".to_string(),
    ];
    lines.extend(capability_lines(&capabilities));
    for notice in &effective.notices {
        lines.push(larkline_i18n::tr!(
            locale,
            "commands.agent.hint_notice",
            notice = notice
        ));
    }
    CommandOutcome::reply(lines.join("\n"))
}

async fn handle_agent_capabilities(
    bridge: &Arc<CoreRuntime>,
    scope: &str,
    locale: Localizer,
) -> CommandOutcome {
    let profile = bridge.live_profile();
    let effective = bridge.resolve_effective_settings(scope, false).await;
    let capabilities = crate::commands::session::capabilities_with_snapshot(
        bridge,
        scope,
        effective.agent,
        effective.cwd.as_path(),
        locale,
    )
    .await;
    let transport = agent_transport(&profile, effective.agent);
    let capability_source = capability_source_label(bridge, &profile, effective.agent);
    let mut lines = vec![
        larkline_i18n::tr!(
            locale,
            "commands.agent.capabilities_header",
            name = provider_display_name(&profile, effective.agent),
            binary = effective.agent
        ),
        format!("transport: {}", transport.as_str()),
        format!("capabilities source: {capability_source}"),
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

async fn handle_agent_use(
    bridge: &Arc<CoreRuntime>,
    scope: &str,
    raw: &str,
    locale: Localizer,
) -> CommandOutcome {
    let raw = raw.trim();
    let profile = bridge.live_profile();
    let Some(kind) = resolve_provider_for_profile(&profile, raw) else {
        let usage = agent_usage_text(&profile, locale);
        let available = available_providers_text(&profile);
        return CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.agent.unknown_provider",
            raw = raw,
            available = available,
            usage = usage
        ));
    };
    if !profile.enabled_agents().contains(&kind) {
        return CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.agent.not_enabled_in_profile",
            name = provider_display_name(&profile, kind),
            binary = kind
        ));
    }
    let registry = bridge.agent_registry();
    if !registry.is_enabled(kind) {
        return CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.agent.not_enabled",
            name = provider_display_name(&profile, kind),
            binary = kind
        ));
    }
    let availability = registry.availability(kind).await;
    if !availability.available {
        let reason = availability
            .reason
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| locale.t("commands.agent.binary_unavailable", &[]));
        return CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.agent.currently_unavailable",
            name = provider_display_name(&profile, kind),
            reason = reason
        ));
    }
    let effective = bridge.resolve_effective_settings(scope, false).await;
    let capabilities = crate::commands::session::capabilities_with_snapshot(
        bridge,
        scope,
        kind,
        effective.cwd.as_path(),
        locale,
    )
    .await;
    if !capabilities.available {
        let reason = capabilities
            .unavailable_reason
            .clone()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| locale.t("commands.agent.unavailable", &[]));
        return CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.agent.currently_unavailable",
            name = provider_display_name(&profile, kind),
            reason = reason
        ));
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
        locale,
    );
    let mut notices = fallback.notices.clone();
    if stored.model.is_none()
        && let Some(default_model) = profile.default_model()
        && !capabilities.has_model(default_model)
    {
        notices.push(larkline_i18n::tr!(
            locale,
            "commands.agent.default_model_unavailable",
            model = default_model,
            name = provider_display_name(&profile, kind)
        ));
    }
    if stored.effort.is_none()
        && let Some(default_effort) = profile.default_effort()
        && !capabilities.has_effort(default_effort)
    {
        notices.push(larkline_i18n::tr!(
            locale,
            "commands.agent.default_effort_unavailable",
            effort = default_effort,
            name = provider_display_name(&profile, kind)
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
    let mut reply = larkline_i18n::tr!(
        locale,
        "commands.agent.switched",
        name = kind.display_name(),
        binary = kind,
        transport = transport.as_str()
    );
    if interrupted {
        reply.push('\n');
        reply.push_str(&locale.t("commands.agent.run_interrupted", &[]));
    }
    if reusable {
        reply.push('\n');
        reply.push_str(&locale.t("commands.agent.reusable_session_hint", &[]));
    } else {
        reply.push('\n');
        reply.push_str(&locale.t("commands.agent.no_reuse_hint", &[]));
    }
    for notice in &notices {
        reply.push('\n');
        reply.push_str(&larkline_i18n::tr!(
            locale,
            "commands.agent.hint_notice",
            notice = notice
        ));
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

fn command_support_label(value: larkline_kernel::domain::CommandSupport) -> &'static str {
    match value {
        larkline_kernel::domain::CommandSupport::Unsupported => "unsupported",
        larkline_kernel::domain::CommandSupport::Bridge => "bridge",
        larkline_kernel::domain::CommandSupport::Provider => "provider",
        larkline_kernel::domain::CommandSupport::Passthrough => "passthrough",
    }
}

fn command_capability_line(commands: &larkline_kernel::domain::CommandCapabilities) -> String {
    format!(
        "  commands: compact={} context={} usage={} fork={} undo={} redo={} rewind={} export_md={} export_json={} export_html={} rename={} delete={} plan={} permissions={} mcp={} skills={} memory={} native={}",
        command_support_label(commands.compact),
        command_support_label(commands.context_stats),
        command_support_label(commands.usage_stats),
        command_support_label(commands.fork),
        command_support_label(commands.undo),
        command_support_label(commands.redo),
        command_support_label(commands.rewind),
        command_support_label(commands.export_markdown),
        command_support_label(commands.export_json),
        command_support_label(commands.export_html),
        command_support_label(commands.rename),
        command_support_label(commands.delete),
        command_support_label(commands.plan_mode),
        command_support_label(commands.permission_modes),
        command_support_label(commands.mcp_inspect),
        command_support_label(commands.skills_inspect),
        command_support_label(commands.memory_inspect),
        command_support_label(commands.native_commands),
    )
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
        command_capability_line(&capabilities.commands),
        format!("  native_extensions: {extensions}"),
    ]
}

/// Locale key for `/agent` usage text.
pub const AGENT_USAGE_KEY: &str = "commands.agent.usage";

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

/// Parse a built-in provider id/alias accepted by `/agent`, `/session agent`
/// and `/new --agent`.
pub fn parse_provider_id(raw: &str) -> Option<ProviderId> {
    ProviderId::parse_canonical(raw)
        .filter(|id| larkline_kernel::provider_catalog::ProviderCatalog::builtin().contains_key(id))
}

/// Resolve a provider id/alias against the active profile, accepting custom
/// ACP providers defined under `agents.providers`.
pub fn resolve_provider_for_profile(profile: &ProfileConfig, raw: &str) -> Option<ProviderId> {
    let id = ProviderId::parse_canonical(raw)?;
    larkline_kernel::provider_catalog::ProviderCatalog::effective(profile)
        .get(&id)
        .map(|_| id)
}

/// Parse an agent id/name accepted by `/session agent`.
pub fn parse_session_agent(raw: &str) -> Option<ProviderId> {
    parse_provider_id(raw)
}

/// Effective transport for `kind`: explicit `agents.providers.<id>.transport`
/// when present and valid, otherwise the provider default (Pi defaults to ACP,
/// OMP and the legacy Claude/Codex providers stay native).
pub fn agent_transport(profile: &ProfileConfig, kind: ProviderId) -> AgentTransport {
    let catalog = larkline_kernel::provider_catalog::ProviderCatalog::effective(profile);
    let Some(definition) = catalog.get(&kind) else {
        return kind.default_transport();
    };
    profile
        .agents
        .as_ref()
        .and_then(|agents| agents.providers.as_ref())
        .and_then(|providers| providers.get(&kind))
        .and_then(|provider| provider.transport())
        .unwrap_or(definition.transport)
}

/// Whether the transport came from an explicit `agents.providers` entry.
pub fn agent_transport_is_configured(profile: &ProfileConfig, kind: ProviderId) -> bool {
    profile
        .agents
        .as_ref()
        .and_then(|agents| agents.providers.as_ref())
        .and_then(|providers| providers.get(&kind))
        .and_then(|provider| provider.transport())
        .is_some()
}

pub fn agent_kind_label(kind: ProviderId) -> String {
    kind.as_str().to_string()
}
