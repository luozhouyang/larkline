use super::*;

pub mod clear;
pub mod compact;
pub mod context;
pub mod delete;
pub mod effort;
pub mod export;
pub mod fork;
pub mod model;
pub mod new;
pub mod plan;
pub mod rename;
pub mod resume;
pub mod timeout;
pub mod undo;
pub mod usage;

/// Runtime snapshot for command discovery, probing an existing ACP session
/// through the provider protocol when the short-lived driver has no live
/// session (runs end their driver session after each turn).
pub(crate) async fn command_snapshot(
    bridge: &CoreRuntime,
    scope: &str,
    agent: ProviderId,
    cwd: &Path,
) -> larkline_contract::ports::agent::AgentRuntimeSnapshot {
    let session_id = latest_session_id(bridge, scope, agent, &cwd.to_string_lossy()).await;
    let mut snapshot = bridge
        .agent_registry()
        .runtime_snapshot(agent, Some(cwd), session_id.as_deref())
        .await;
    let needs_probe = session_id.is_some()
        && (snapshot.available_commands.is_empty()
            || snapshot.modes.is_empty()
            || snapshot
                .config_options
                .iter()
                .all(|option| option.choices.is_empty()));
    if needs_probe {
        let details = bridge
            .agent_registry()
            .probe_runtime_details(agent, cwd, session_id.as_deref())
            .await;
        if !details.available_commands.is_empty() {
            snapshot.available_commands = details.available_commands;
        }
        if !details.modes.is_empty() {
            snapshot.modes = details.modes;
        }
        if !details.config_options.is_empty() {
            snapshot.config_options = details.config_options;
        }
    }
    snapshot
}

/// Capability snapshot merged with dynamic ACP config options from the live
/// runtime cache. The static/negotiated flags remain authoritative; only
/// model/effort option lists are replaced when the provider supplied choices.
pub(crate) async fn capabilities_with_snapshot(
    bridge: &CoreRuntime,
    scope: &str,
    agent: ProviderId,
    cwd: &Path,
    locale: larkline_i18n::Localizer,
) -> larkline_kernel::domain::AgentCapabilities {
    let mut capabilities = bridge
        .agent_registry()
        .capabilities(agent, Some(cwd), locale)
        .await;
    let snapshot = command_snapshot(bridge, scope, agent, cwd).await;
    if !snapshot.modes.available.is_empty() {
        capabilities.mode_selection = true;
        capabilities.commands.plan_mode = larkline_kernel::domain::CommandSupport::Provider;
        capabilities.commands.permission_modes = larkline_kernel::domain::CommandSupport::Provider;
    }
    let advertised = |name: &str| {
        snapshot
            .available_commands
            .iter()
            .any(|command| command.name.eq_ignore_ascii_case(name))
    };
    if advertised("compact") {
        capabilities.commands.compact = larkline_kernel::domain::CommandSupport::Passthrough;
    }
    if advertised("undo") {
        capabilities.commands.undo = larkline_kernel::domain::CommandSupport::Passthrough;
    }
    if advertised("redo") {
        capabilities.commands.redo = larkline_kernel::domain::CommandSupport::Passthrough;
    }
    if advertised("rewind") {
        capabilities.commands.rewind = larkline_kernel::domain::CommandSupport::Passthrough;
    }
    if snapshot
        .available_commands
        .iter()
        .any(|command| command.kind == larkline_kernel::domain::ProviderCommandKind::Skill)
    {
        capabilities.commands.skills_inspect = larkline_kernel::domain::CommandSupport::Passthrough;
    }
    if !snapshot.available_commands.is_empty() {
        capabilities.commands.native_commands =
            larkline_kernel::domain::CommandSupport::Passthrough;
    }
    for option in &snapshot.config_options {
        let id = option.id.to_ascii_lowercase();
        let name = option.name.to_ascii_lowercase();
        let is_model = id == "model" || name.contains("model");
        let is_effort = id == "effort"
            || id == "thought_level"
            || name.contains("effort")
            || name.contains("thinking");
        if (!is_model && !is_effort) || option.choices.is_empty() {
            continue;
        }
        let mut options = vec![larkline_kernel::domain::capabilities::default_option(
            locale,
        )];
        options.extend(
            option
                .choices
                .iter()
                .map(|choice| larkline_kernel::domain::AgentOption {
                    id: Some(choice.id.clone()),
                    label: if choice.name.is_empty() {
                        choice.id.clone()
                    } else {
                        choice.name.clone()
                    },
                    is_default: option.current.as_deref() == Some(choice.id.as_str()),
                }),
        );
        if is_model {
            capabilities.models = options;
            capabilities.model_selection = true;
        } else {
            capabilities.efforts = options;
            capabilities.effort_selection = true;
        }
    }
    capabilities
}

// ---------------------------------------------------------------------------
// /session
// ---------------------------------------------------------------------------

pub(super) async fn handle_session(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    args: &str,
) -> CommandOutcome {
    let scope = scope_key(message);
    let locale = bridge.localizer_for_scope(&scope).await;
    let parsed = parse_session(args);
    let modifying = !matches!(parsed, SessionCommand::Show | SessionCommand::Usage);
    if modifying
        && !bridge
            .can_run_admin_command(message_sender_id(message))
            .await
    {
        tracing::info!(command = "/session", "admin-deny");
        return CommandOutcome::reply(locale.t(crate::commands::ADMIN_DENIED_KEY, &[]));
    }
    match parsed {
        SessionCommand::Show => handle_session_show(bridge, &scope, locale).await,
        SessionCommand::Project(value) => {
            handle_session_project(bridge, &scope, &value, locale).await
        }
        SessionCommand::Agent(value) => handle_session_agent(bridge, &scope, &value, locale).await,
        SessionCommand::Model(value) => handle_session_model(bridge, &scope, &value, locale).await,
        SessionCommand::Effort(value) => {
            handle_session_effort(bridge, &scope, &value, locale).await
        }
        SessionCommand::Usage => {
            let profile = bridge.live_profile();
            CommandOutcome::reply(session_usage_text(&profile, locale))
        }
    }
}

pub(crate) async fn require_admin(bridge: &Arc<CoreRuntime>, message: &InboundMessage) -> bool {
    bridge
        .can_run_admin_command(message_sender_id(message))
        .await
}

pub(crate) fn usage_line(
    locale: larkline_i18n::Localizer,
    usage: &larkline_kernel::domain::agent_event::UsageInfo,
) -> String {
    let mut parts = Vec::new();
    if let Some(value) = usage.input_tokens {
        parts.push(larkline_i18n::tr!(
            locale,
            "commands.session.usage_line.input",
            value = value
        ));
    }
    if let Some(value) = usage.output_tokens {
        parts.push(larkline_i18n::tr!(
            locale,
            "commands.session.usage_line.output",
            value = value
        ));
    }
    if let Some(value) = usage.cached_input_tokens {
        parts.push(larkline_i18n::tr!(
            locale,
            "commands.session.usage_line.cached",
            value = value
        ));
    }
    if let Some(value) = usage.reasoning_output_tokens {
        parts.push(larkline_i18n::tr!(
            locale,
            "commands.session.usage_line.reasoning",
            value = value
        ));
    }
    if let Some(value) = usage.cost_usd {
        parts.push(larkline_i18n::tr!(
            locale,
            "commands.session.usage_line.cost",
            value = format!("{value:.4}")
        ));
    }
    if parts.is_empty() {
        locale.t("commands.session.none", &[])
    } else {
        parts.join(" · ")
    }
}

pub(crate) async fn latest_session_id(
    bridge: &CoreRuntime,
    scope: &str,
    agent: crate::config::ProviderId,
    cwd: &str,
) -> Option<String> {
    bridge
        .sessions
        .raw(scope)
        .await
        .ok()
        .flatten()
        .and_then(|entry| entry.resume_for_agent(agent, cwd).map(str::to_string))
}

pub(crate) async fn provider_stats(
    bridge: &Arc<CoreRuntime>,
    scope: &str,
    agent: crate::config::ProviderId,
    cwd: &std::path::Path,
    model: Option<&str>,
) -> Option<larkline_contract::ports::agent::SessionOperationOutcome> {
    let cwd_text = cwd.to_string_lossy();
    let session_id = latest_session_id(bridge, scope, agent, &cwd_text).await?;
    bridge
        .agent_registry()
        .session_operation(
            agent,
            cwd,
            Some(&session_id),
            model,
            larkline_contract::ports::agent::SessionOperation::GetStats,
        )
        .await
        .ok()
}

pub(crate) fn short_session_id(id: &str) -> String {
    let short: String = id.chars().take(8).collect();
    format!("{short}…")
}

pub(super) async fn handle_session_show(
    bridge: &Arc<CoreRuntime>,
    scope: &str,
    locale: larkline_i18n::Localizer,
) -> CommandOutcome {
    let effective = bridge.resolve_effective_settings(scope, false).await;
    let cwd_text = effective.cwd.to_string_lossy().to_string();
    let context = context_status(bridge, scope, effective.agent, &cwd_text).await;
    let profile = bridge.live_profile();
    let default_agent = profile.default_agent();
    let enabled_agents = profile
        .enabled_agents()
        .iter()
        .map(|agent| agent.display_name())
        .collect::<Vec<_>>()
        .join(", ");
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
    let capabilities = capabilities_with_snapshot(
        bridge,
        scope,
        effective.agent,
        effective.cwd.as_path(),
        locale,
    )
    .await;
    let snapshot = bridge
        .agent_registry()
        .runtime_snapshot(
            effective.agent,
            Some(effective.cwd.as_path()),
            session_id.as_deref(),
        )
        .await;
    let follow_default = locale.t("commands.session.follow_default", &[]);
    let project_label = effective
        .project_name
        .as_deref()
        .map(str::to_string)
        .unwrap_or_else(|| locale.t("commands.session.show.unset_project", &[]));
    let mut lines = vec![
        locale.t("commands.session.show.heading", &[]),
        larkline_i18n::tr!(
            locale,
            "commands.session.show.project",
            project = project_label
        ),
        format!("cwd: {}", effective.cwd.display()),
        format!(
            "agent: {} (`{}`)",
            effective.agent.display_name(),
            effective.agent
        ),
        format!(
            "model: {}",
            effective.model.as_deref().unwrap_or(&follow_default)
        ),
        format!(
            "effort: {}",
            effective.effort.as_deref().unwrap_or(&follow_default)
        ),
        larkline_i18n::tr!(locale, "commands.session.show.context", context = context),
        format!(
            "runtime: {}",
            runtime_status_label(locale, snapshot.runtime_started)
        ),
        larkline_i18n::tr!(
            locale,
            "commands.session.show.model_options",
            options = format_options(&capabilities.models, locale)
        ),
        larkline_i18n::tr!(
            locale,
            "commands.session.show.effort_options",
            options = format_options(&capabilities.efforts, locale)
        ),
        format!(
            "config options: {}",
            config_options_label(locale, &snapshot)
        ),
        larkline_i18n::tr!(
            locale,
            "commands.session.show.bot_defaults",
            agent = default_agent.display_name(),
            model = profile
                .default_model()
                .map(str::to_string)
                .unwrap_or_else(|| follow_default.clone()),
            effort = profile
                .default_effort()
                .map(str::to_string)
                .unwrap_or_else(|| follow_default.clone())
        ),
        larkline_i18n::tr!(
            locale,
            "commands.session.show.enabled_agents",
            agents = enabled_agents
        ),
    ];
    for notice in &effective.notices {
        lines.push(larkline_i18n::tr!(
            locale,
            "commands.session.notice",
            notice = notice
        ));
    }
    CommandOutcome::reply(lines.join("\n"))
}

pub(super) async fn handle_session_project(
    bridge: &Arc<CoreRuntime>,
    scope: &str,
    input: &str,
    locale: larkline_i18n::Localizer,
) -> CommandOutcome {
    let input = input.trim();
    if input.is_empty() {
        let profile = bridge.live_profile();
        return CommandOutcome::reply(session_usage_text(&profile, locale));
    }
    let saved = bridge.projects_store().get(input).await.ok().flatten();
    let (canonical, project_name) = match saved {
        Some(entry) => match crate::chat::validate_cd_target_with_locale(&entry.realpath, locale) {
            Ok(path) => (path, Some(entry.name)),
            Err(error) => {
                return CommandOutcome::reply(larkline_i18n::tr!(
                    locale,
                    "commands.session.project.path_unavailable",
                    name = entry.name,
                    error = error
                ));
            }
        },
        None => match crate::chat::validate_cd_target_with_locale(input, locale) {
            Ok(path) => {
                let cwd_text = path.to_string_lossy().to_string();
                let matching_name = bridge
                    .projects_store()
                    .list()
                    .await
                    .unwrap_or_default()
                    .iter()
                    .find(|entry| entry.realpath == cwd_text || entry.path == input)
                    .map(|entry| entry.name.clone());
                (path, matching_name)
            }
            Err(error) => return CommandOutcome::reply(error),
        },
    };
    // Persist before interrupting/resetting so a write failure preserves the
    // running task and old context.
    if let Err(err) = apply_scope_location(bridge, scope, &canonical, project_name.clone()).await {
        return CommandOutcome::reply(err);
    }
    bridge.interrupt_scope(scope);
    bridge.bump_scope_generation(scope);
    let project_label = project_name
        .as_deref()
        .map(str::to_string)
        .unwrap_or_else(|| locale.t("commands.session.project.custom_path", &[]));
    let mut reply = larkline_i18n::tr!(
        locale,
        "commands.session.project.switched",
        project = project_label,
        cwd = canonical.display()
    );
    if let Err(err) = bridge.reset_scope_session(scope).await {
        reply.push_str(&larkline_i18n::tr!(
            locale,
            "commands.session.project.reset_failed",
            err = err
        ));
    }
    CommandOutcome::applied(
        reply,
        CommandEffect::SessionProjectChanged {
            scope: scope.to_string(),
            cwd: canonical.display().to_string(),
            project_name,
        },
    )
}

pub(super) async fn handle_session_agent(
    bridge: &Arc<CoreRuntime>,
    scope: &str,
    raw: &str,
    locale: larkline_i18n::Localizer,
) -> CommandOutcome {
    let profile = bridge.live_profile();
    let Some(kind) = crate::commands::resolve_provider_for_profile(&profile, raw) else {
        let available = crate::commands::available_providers_text(&profile);
        return CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.session.agent.unknown",
            raw = raw,
            available = available,
            usage = session_usage_text(&profile, locale)
        ));
    };
    if !bridge.agent_registry().is_enabled(kind) {
        return CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.session.agent.not_enabled",
            agent = crate::commands::provider_display_name(&profile, kind)
        ));
    }
    let availability = bridge.agent_registry().availability(kind).await;
    if !availability.available {
        let reason = availability
            .reason
            .unwrap_or_else(|| locale.t("commands.session.agent.binary_unavailable", &[]));
        return CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.session.agent.unavailable",
            agent = kind.display_name(),
            reason = reason
        ));
    }
    let effective = bridge.resolve_effective_settings(scope, false).await;
    let capabilities =
        capabilities_with_snapshot(bridge, scope, kind, effective.cwd.as_path(), locale).await;
    let stored = bridge
        .scope_settings_store()
        .get(scope)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    if !capabilities.available {
        let reason = capabilities
            .unavailable_reason
            .unwrap_or_else(|| locale.t("commands.session.agent.reason_unavailable", &[]));
        return CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.session.agent.unavailable",
            agent = kind.display_name(),
            reason = reason
        ));
    }
    let fallback = resolve_selection_with_fallback(
        &capabilities,
        stored.model.as_deref(),
        stored.effort.as_deref(),
        locale,
    );
    let mut notices = fallback.notices.clone();
    let profile_defaults = bridge.live_profile();
    if stored.model.is_none()
        && let Some(default_model) = profile_defaults.default_model()
        && !capabilities.has_model(default_model)
    {
        notices.push(larkline_i18n::tr!(
            locale,
            "commands.session.agent.default_model_unavailable",
            model = default_model,
            agent = crate::commands::provider_display_name(&profile, kind)
        ));
    }
    if stored.effort.is_none()
        && let Some(default_effort) = profile_defaults.default_effort()
        && !capabilities.has_effort(default_effort)
    {
        notices.push(larkline_i18n::tr!(
            locale,
            "commands.session.agent.default_effort_unavailable",
            effort = default_effort,
            agent = crate::commands::provider_display_name(&profile, kind)
        ));
    }
    // Persist the new selection before any destructive step: a settings write
    // failure leaves the old agent/context and live run untouched.
    let previous_settings = bridge
        .scope_settings_store()
        .get(scope)
        .await
        .ok()
        .flatten();
    if let Err(err) = update_scope_settings(bridge, scope, |settings| {
        settings.agent_id = Some(kind);
        settings.model = fallback.selection.model.clone();
        settings.effort = fallback.selection.effort.clone();
    })
    .await
    {
        return CommandOutcome::reply(err);
    }
    bridge.interrupt_scope(scope);
    if let Err(err) = bridge.reset_scope_session(scope).await {
        restore_scope_settings(bridge, scope, previous_settings).await;
        return CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.session.reset_failed",
            err = err
        ));
    }
    let mut reply = larkline_i18n::tr!(
        locale,
        "commands.session.agent.switched",
        agent = kind.display_name()
    );
    for notice in &notices {
        reply.push('\n');
        reply.push_str(&larkline_i18n::tr!(
            locale,
            "commands.session.notice",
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

pub(super) async fn apply_provider_session_config(
    bridge: &Arc<CoreRuntime>,
    scope: &str,
    settings: &larkline_contract::model::settings::EffectiveSessionSettings,
    model: Option<&str>,
    effort: Option<&str>,
) -> Result<(), String> {
    let profile = bridge.live_profile();
    let catalog = larkline_kernel::provider_catalog::ProviderCatalog::effective(&profile);
    let dynamic = catalog.get(&settings.agent).is_some_and(|definition| {
        definition.capability_baseline.validation
            == larkline_kernel::provider_catalog::OptionValidation::Dynamic
    });
    if !dynamic {
        return Ok(());
    }
    let cwd_text = settings.cwd.to_string_lossy();
    let session_id = bridge
        .sessions
        .raw(scope)
        .await
        .ok()
        .flatten()
        .filter(|entry| {
            entry.agent_id == Some(settings.agent)
                && entry.cwd.as_deref() == Some(cwd_text.as_ref())
        })
        .and_then(|entry| entry.session_id);
    let Some(session_id) = session_id else {
        return Ok(());
    };
    bridge
        .agent_registry()
        .apply_session_config(settings.agent, &session_id, &settings.cwd, model, effort)
        .await
        .map_err(|error| error.message)
}

pub(super) async fn handle_session_model(
    bridge: &Arc<CoreRuntime>,
    scope: &str,
    raw: &str,
    locale: larkline_i18n::Localizer,
) -> CommandOutcome {
    let effective = bridge.resolve_effective_settings(scope, false).await;
    let capabilities = capabilities_with_snapshot(
        bridge,
        scope,
        effective.agent,
        effective.cwd.as_path(),
        locale,
    )
    .await;
    let requested = normalize_selection_value(raw);
    let validated = match validate_selection(&capabilities, requested.as_deref(), None) {
        Ok(validated) => validated,
        Err(error) => {
            return CommandOutcome::reply(larkline_i18n::tr!(
                locale,
                "commands.session.model.invalid",
                error = error.localized(locale)
            ));
        }
    };
    let stored_before = bridge
        .scope_settings_store()
        .get(scope)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    if let Err(error) = apply_provider_session_config(
        bridge,
        scope,
        &effective,
        validated.model.as_deref(),
        stored_before.effort.as_deref(),
    )
    .await
    {
        return CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.session.model.apply_failed",
            error = error
        ));
    }
    if let Err(err) = update_scope_settings(bridge, scope, |settings| {
        settings.model = validated.model.clone();
    })
    .await
    {
        return CommandOutcome::reply(err);
    }
    let follow_default = locale.t("commands.session.follow_default", &[]);
    let label = validated.model.as_deref().unwrap_or(&follow_default);
    CommandOutcome::applied(
        larkline_i18n::tr!(locale, "commands.session.model.updated", label = label),
        CommandEffect::SessionModelChanged {
            scope: scope.to_string(),
            model: validated.model,
        },
    )
}

pub(super) async fn handle_session_effort(
    bridge: &Arc<CoreRuntime>,
    scope: &str,
    raw: &str,
    locale: larkline_i18n::Localizer,
) -> CommandOutcome {
    let effective = bridge.resolve_effective_settings(scope, false).await;
    let capabilities = capabilities_with_snapshot(
        bridge,
        scope,
        effective.agent,
        effective.cwd.as_path(),
        locale,
    )
    .await;
    let requested = normalize_selection_value(raw);
    let validated = match validate_selection(&capabilities, None, requested.as_deref()) {
        Ok(validated) => validated,
        Err(error) => {
            return CommandOutcome::reply(larkline_i18n::tr!(
                locale,
                "commands.session.effort.invalid",
                error = error.localized(locale)
            ));
        }
    };
    let stored_before = bridge
        .scope_settings_store()
        .get(scope)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    if let Err(error) = apply_provider_session_config(
        bridge,
        scope,
        &effective,
        stored_before.model.as_deref(),
        validated.effort.as_deref(),
    )
    .await
    {
        return CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.session.effort.apply_failed",
            error = error
        ));
    }
    if let Err(err) = update_scope_settings(bridge, scope, |settings| {
        settings.effort = validated.effort.clone();
    })
    .await
    {
        return CommandOutcome::reply(err);
    }
    let follow_default = locale.t("commands.session.follow_default", &[]);
    let label = validated.effort.as_deref().unwrap_or(&follow_default);
    CommandOutcome::applied(
        larkline_i18n::tr!(locale, "commands.session.effort.updated", label = label),
        CommandEffect::SessionEffortChanged {
            scope: scope.to_string(),
            effort: validated.effort,
        },
    )
}

// ---------------------------------------------------------------------------
// /account
// ---------------------------------------------------------------------------

/// Locale key for the `/session` usage text.
pub const SESSION_USAGE: &str = "commands.session.usage";

fn session_usage_text(
    profile: &crate::config::ProfileConfig,
    locale: larkline_i18n::Localizer,
) -> String {
    let available = crate::commands::available_providers_text(profile);
    locale.t(SESSION_USAGE, &[("available", available.as_str())])
}
/// Parsed `/session` subcommand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionCommand {
    Show,
    Project(String),
    Agent(String),
    Model(String),
    Effort(String),
    Usage,
}

/// Pure `/session` parser.
pub fn parse_session(args: &str) -> SessionCommand {
    let trimmed = args.trim();
    if trimmed.is_empty() {
        return SessionCommand::Show;
    }
    let (sub, rest) = match trimmed.find(char::is_whitespace) {
        Some(index) => (&trimmed[..index], trimmed[index..].trim()),
        None => (trimmed, ""),
    };
    match (sub, rest.is_empty()) {
        ("show", true) => SessionCommand::Show,
        ("show", false) => SessionCommand::Usage,
        ("project", false) => SessionCommand::Project(rest.to_string()),
        ("agent", false) => SessionCommand::Agent(rest.to_string()),
        ("model", false) => SessionCommand::Model(rest.to_string()),
        ("effort", false) => SessionCommand::Effort(rest.to_string()),
        _ => SessionCommand::Usage,
    }
}
