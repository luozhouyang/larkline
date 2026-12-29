use super::*;

pub mod clear;
pub mod compact;
pub mod context;
pub mod effort;
pub mod export;
pub mod fork;
pub mod model;
pub mod new;
pub mod plan;
pub mod resume;
pub mod timeout;
pub mod undo;
pub mod usage;

// ---------------------------------------------------------------------------
// /session
// ---------------------------------------------------------------------------

pub(super) async fn handle_session(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    args: &str,
) -> CommandOutcome {
    let parsed = parse_session(args);
    let modifying = !matches!(parsed, SessionCommand::Show | SessionCommand::Usage);
    if modifying
        && !bridge
            .can_run_admin_command(message_sender_id(message))
            .await
    {
        tracing::info!(command = "/session", "admin-deny");
        return CommandOutcome::reply(ADMIN_DENIED_REPLY);
    }
    let scope = scope_key(message);
    match parsed {
        SessionCommand::Show => handle_session_show(bridge, &scope).await,
        SessionCommand::Project(value) => handle_session_project(bridge, &scope, &value).await,
        SessionCommand::Agent(value) => handle_session_agent(bridge, &scope, &value).await,
        SessionCommand::Model(value) => handle_session_model(bridge, &scope, &value).await,
        SessionCommand::Effort(value) => handle_session_effort(bridge, &scope, &value).await,
        SessionCommand::Usage => CommandOutcome::reply(SESSION_USAGE),
    }
}

pub(crate) async fn require_admin(bridge: &Arc<CoreRuntime>, message: &InboundMessage) -> bool {
    bridge
        .can_run_admin_command(message_sender_id(message))
        .await
}

pub(crate) fn usage_line(usage: &larkline_kernel::domain::agent_event::UsageInfo) -> String {
    let mut parts = Vec::new();
    if let Some(value) = usage.input_tokens {
        parts.push(format!("输入 {value}"));
    }
    if let Some(value) = usage.output_tokens {
        parts.push(format!("输出 {value}"));
    }
    if let Some(value) = usage.cached_input_tokens {
        parts.push(format!("缓存 {value}"));
    }
    if let Some(value) = usage.reasoning_output_tokens {
        parts.push(format!("推理 {value}"));
    }
    if let Some(value) = usage.cost_usd {
        parts.push(format!("费用 ${value:.4}"));
    }
    if parts.is_empty() {
        "无".to_string()
    } else {
        parts.join(" · ")
    }
}

pub(crate) async fn latest_session_id(
    bridge: &Arc<CoreRuntime>,
    scope: &str,
    agent: crate::config::AgentKind,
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
    agent: crate::config::AgentKind,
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

pub(super) async fn handle_session_show(bridge: &Arc<CoreRuntime>, scope: &str) -> CommandOutcome {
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
    let capabilities = bridge
        .agent_registry()
        .capabilities(effective.agent, Some(effective.cwd.as_path()))
        .await;
    let snapshot = bridge
        .agent_registry()
        .runtime_snapshot(
            effective.agent,
            Some(effective.cwd.as_path()),
            session_id.as_deref(),
        )
        .await;
    let mut lines = vec![
        "📋 当前会话设置".to_string(),
        format!(
            "项目: {}",
            effective.project_name.as_deref().unwrap_or("(未设置)")
        ),
        format!("cwd: {}", effective.cwd.display()),
        format!(
            "agent: {} (`{}`)",
            effective.agent.display_name(),
            effective.agent.binary_name()
        ),
        format!(
            "model: {}",
            effective.model.as_deref().unwrap_or("跟随默认")
        ),
        format!(
            "effort: {}",
            effective.effort.as_deref().unwrap_or("跟随默认")
        ),
        format!("上下文: {context}"),
        format!(
            "runtime: {}",
            runtime_status_label(snapshot.runtime_started)
        ),
        format!("model 可选: {}", format_options(&capabilities.models)),
        format!("effort 可选: {}", format_options(&capabilities.efforts)),
        format!("config options: {}", config_options_label(&snapshot)),
        format!(
            "机器人默认: agent {} / model {} / effort {}",
            default_agent.display_name(),
            profile.default_model().unwrap_or("跟随默认"),
            profile.default_effort().unwrap_or("跟随默认"),
        ),
        format!("可用 agents: {enabled_agents}"),
    ];
    for notice in &effective.notices {
        lines.push(format!("提示：{notice}"));
    }
    CommandOutcome::reply(lines.join("\n"))
}

pub(super) async fn handle_session_project(
    bridge: &Arc<CoreRuntime>,
    scope: &str,
    input: &str,
) -> CommandOutcome {
    let input = input.trim();
    if input.is_empty() {
        return CommandOutcome::reply(SESSION_USAGE);
    }
    let saved = bridge.projects_store().get(input).await.ok().flatten();
    let (canonical, project_name) = match saved {
        Some(entry) => match validate_cd_target(&entry.realpath) {
            Ok(path) => (path, Some(entry.name)),
            Err(error) => {
                return CommandOutcome::reply(format!("项目 `{}` 路径不可用：{error}", entry.name));
            }
        },
        None => match validate_cd_target(input) {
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
    let mut reply = format!(
        "✓ 会话项目已切换：{} ({})\n（上下文已清空）",
        project_name.as_deref().unwrap_or("自定义路径"),
        canonical.display()
    );
    if let Err(err) = bridge.reset_scope_session(scope).await {
        reply.push_str(&format!("\n⚠️ session 重置失败：{err}"));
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
) -> CommandOutcome {
    let Some(kind) = parse_session_agent(raw) else {
        return CommandOutcome::reply(format!(
            "未知 agent：`{raw}`。可选：claude、codex、opencode。\n{SESSION_USAGE}"
        ));
    };
    if !bridge.agent_registry().is_enabled(kind) {
        return CommandOutcome::reply(format!(
            "{} 当前不可用：agent {} is not enabled for this profile",
            kind.display_name(),
            kind.display_name()
        ));
    }
    let availability = bridge.agent_registry().availability(kind).await;
    if !availability.available {
        let reason = availability
            .reason
            .unwrap_or_else(|| "二进制不可用".to_string());
        return CommandOutcome::reply(format!("{} 当前不可用：{reason}", kind.display_name()));
    }
    let effective = bridge.resolve_effective_settings(scope, false).await;
    let capabilities = bridge
        .agent_registry()
        .capabilities(kind, Some(effective.cwd.as_path()))
        .await;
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
            .unwrap_or_else(|| "不可用".to_string());
        return CommandOutcome::reply(format!("{} 当前不可用：{reason}", kind.display_name()));
    }
    let fallback = resolve_selection_with_fallback(
        &capabilities,
        stored.model.as_deref(),
        stored.effort.as_deref(),
    );
    let mut notices = fallback.notices.clone();
    let profile_defaults = bridge.live_profile();
    if stored.model.is_none()
        && let Some(default_model) = profile_defaults.default_model()
        && !capabilities.has_model(default_model)
    {
        notices.push(format!(
            "机器人默认模型 `{default_model}` 对 {} 不可用，新会话将回落默认。",
            kind.display_name()
        ));
    }
    if stored.effort.is_none()
        && let Some(default_effort) = profile_defaults.default_effort()
        && !capabilities.has_effort(default_effort)
    {
        notices.push(format!(
            "机器人默认思考强度 `{default_effort}` 对 {} 不可用，新会话将回落默认。",
            kind.display_name()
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
        return CommandOutcome::reply(format!("重置失败：{err}"));
    }
    let mut reply = format!(
        "✓ 会话 agent 已切换为 {}（上下文已清空，下一次运行生效）",
        kind.display_name()
    );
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

pub(super) async fn best_effort_apply_opencode(
    bridge: &Arc<CoreRuntime>,
    scope: &str,
    settings: &larkline_contract::model::settings::EffectiveSessionSettings,
    model: Option<&str>,
    effort: Option<&str>,
) {
    if settings.agent != AgentKind::Opencode {
        return;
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
        return;
    };
    if let Err(error) = bridge
        .agent_registry()
        .apply_session_config(settings.agent, &session_id, &settings.cwd, model, effort)
        .await
    {
        tracing::warn!(
            error = %error,
            "best-effort OpenCode apply_session_config failed; saved for next run"
        );
    }
}

pub(super) async fn handle_session_model(
    bridge: &Arc<CoreRuntime>,
    scope: &str,
    raw: &str,
) -> CommandOutcome {
    let effective = bridge.resolve_effective_settings(scope, false).await;
    let capabilities = bridge
        .agent_registry()
        .capabilities(effective.agent, Some(effective.cwd.as_path()))
        .await;
    let requested = normalize_selection_value(raw);
    let validated = match validate_selection(&capabilities, requested.as_deref(), None) {
        Ok(validated) => validated,
        Err(error) => return CommandOutcome::reply(format!("无法修改模型：{error}")),
    };
    if let Err(err) = update_scope_settings(bridge, scope, |settings| {
        settings.model = validated.model.clone();
    })
    .await
    {
        return CommandOutcome::reply(err);
    }
    let stored = bridge
        .scope_settings_store()
        .get(scope)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    best_effort_apply_opencode(
        bridge,
        scope,
        &effective,
        stored.model.as_deref(),
        stored.effort.as_deref(),
    )
    .await;
    let label = validated.model.as_deref().unwrap_or("跟随默认");
    CommandOutcome::applied(
        format!("✓ 会话模型已更新为 `{label}`（下一次运行生效，未中断当前任务）"),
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
) -> CommandOutcome {
    let effective = bridge.resolve_effective_settings(scope, false).await;
    let capabilities = bridge
        .agent_registry()
        .capabilities(effective.agent, Some(effective.cwd.as_path()))
        .await;
    let requested = normalize_selection_value(raw);
    let validated = match validate_selection(&capabilities, None, requested.as_deref()) {
        Ok(validated) => validated,
        Err(error) => return CommandOutcome::reply(format!("无法修改思考强度：{error}")),
    };
    if let Err(err) = update_scope_settings(bridge, scope, |settings| {
        settings.effort = validated.effort.clone();
    })
    .await
    {
        return CommandOutcome::reply(err);
    }
    let stored = bridge
        .scope_settings_store()
        .get(scope)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    best_effort_apply_opencode(
        bridge,
        scope,
        &effective,
        stored.model.as_deref(),
        stored.effort.as_deref(),
    )
    .await;
    let label = validated.effort.as_deref().unwrap_or("跟随默认");
    CommandOutcome::applied(
        format!("✓ 会话思考强度已更新为 `{label}`（下一次运行生效，未中断当前任务）"),
        CommandEffect::SessionEffortChanged {
            scope: scope.to_string(),
            effort: validated.effort,
        },
    )
}

// ---------------------------------------------------------------------------
// /account
// ---------------------------------------------------------------------------

/// `/session` usage text.
pub const SESSION_USAGE: &str = "用法：`/session [show|project <名称|路径>|agent <claude|codex|opencode|pi|omp>|model <模型|default>|effort <思考强度|default>]`";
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
