use super::*;

/// `/cd <absolute|~/subpath>`: admin-gated cwd change that resets the session.
///
/// Port of the TS `handleCd`: validate first (never interrupt on a bad path),
/// interrupt the live run, persist the scope cwd to both stores, clear the
/// session, then reply with the TS text including "session 已重置".
pub(super) async fn handle_cd(
    bridge: &Arc<Bridge>,
    message: &NormalizedMessage,
    args: &str,
) -> CommandOutcome {
    let scope = scope_key(message);
    let path = match validate_cd_target(args) {
        Ok(path) => path,
        Err(reply) => return CommandOutcome::reply(reply),
    };
    // Persist first: a failed settings/workspace write must not interrupt the
    // live run or clear the current context.
    if let Err(err) = apply_scope_location(bridge, &scope, &path, None).await {
        return CommandOutcome::reply(err);
    }
    bridge.interrupt_scope(&scope);
    // Bump before the reset so an old run finalizing in between cannot save its
    // session back under the new cwd.
    bridge.bump_scope_generation(&scope);
    let mut reply = format!("✓ 已切换 cwd 到 `{}`\n（session 已重置）", path.display());
    if let Err(err) = bridge.reset_scope_session(&scope).await {
        reply.push_str(&format!("\n⚠️ session 重置失败：{err}"));
    }
    CommandOutcome::applied(
        reply,
        CommandEffect::WorkspaceCwd {
            scope,
            cwd: path.display().to_string(),
        },
    )
}

/// `/clear` (and legacy `/reset`): interrupt the live run and clear the
/// scope's agent context while keeping scope settings, projects and timeout.
///
/// The run generation is bumped before the clear, so the finishing run cannot
/// save the session it just lost (`save_scope_session_if_current`).
pub(super) async fn handle_clear(
    bridge: &Arc<Bridge>,
    message: &NormalizedMessage,
) -> CommandOutcome {
    let scope = scope_key(message);
    let was_running = bridge.interrupt_scope(&scope);
    match bridge.reset_scope_session(&scope).await {
        Ok(()) => CommandOutcome::applied(
            if was_running {
                "已中断当前任务并清空上下文，会话设置已保留。"
            } else {
                "已清空上下文，会话设置已保留。"
            },
            CommandEffect::SessionReset { scope },
        ),
        Err(err) => CommandOutcome::reply(format!("重置失败：{err}")),
    }
}

// ---------------------------------------------------------------------------
// /new
// ---------------------------------------------------------------------------

/// Rewrite the legacy `/new chat ...` alias to `/new ...` argument text.
///
/// Returns `None` when the first token is not exactly `chat` (so a group name
/// such as `chatroom` is still parsed as a name).
pub fn new_chat_alias_args(args: &str) -> Option<&str> {
    let trimmed = args.trim_start();
    let rest = trimmed.strip_prefix("chat")?;
    if rest.is_empty() {
        Some("")
    } else if rest.starts_with(char::is_whitespace) {
        Some(rest.trim_start())
    } else {
        None
    }
}

pub(super) fn with_new_chat_note(reply: impl Into<String>, aliased: bool) -> String {
    let reply = reply.into();
    if !aliased {
        return reply;
    }
    if reply.is_empty() {
        NEW_CHAT_ALIAS_NOTE.to_string()
    } else {
        format!("{reply}\n{NEW_CHAT_ALIAS_NOTE}")
    }
}

/// `/new [群名] [--project ...] [--agent ...] [--model ...] [--effort ...]`.
///
/// With no arguments this opens the Task 6 two-step wizard card (the wizard
/// sends the card itself, so the command outcome is silent). With arguments
/// it validates and creates the new group chat directly; `create_new_session`
/// sends the success reply to the source chat, so success is silent here too.
/// Legacy `/new chat ...` is rewritten before parsing and appends a migration
/// hint to the reply.
pub(super) async fn handle_new_session_command(
    bridge: &Arc<Bridge>,
    message: &NormalizedMessage,
    args: &str,
) -> CommandOutcome {
    let aliased = new_chat_alias_args(args).is_some();
    let rewritten = new_chat_alias_args(args).unwrap_or(args.trim());
    let scope = scope_key(message);
    if rewritten.trim().is_empty() {
        let context = NewSessionContext::from_message(message);
        return match bridge.open_new_session_wizard(context).await {
            Ok(opened) => CommandOutcome::applied(
                with_new_chat_note("", aliased),
                CommandEffect::SessionWizardOpened {
                    scope,
                    request_id: opened.request_id,
                },
            ),
            Err(error) => CommandOutcome::reply(with_new_chat_note(error, aliased)),
        };
    }
    let parsed = match parse_new_session_args(rewritten) {
        Ok(parsed) => parsed,
        Err(error) => return CommandOutcome::reply(with_new_chat_note(error, aliased)),
    };
    let context = NewSessionContext::from_message(message);
    let request = NewSessionRequest::from_context(&context).with_args(parsed);
    match bridge.create_new_session(request).await {
        Ok(created) => CommandOutcome::applied(
            with_new_chat_note("", aliased),
            CommandEffect::SessionCreated {
                scope,
                chat_id: created.chat_id,
            },
        ),
        Err(error) => CommandOutcome::reply(with_new_chat_note(error, aliased)),
    }
}

// ---------------------------------------------------------------------------
// /session
// ---------------------------------------------------------------------------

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

/// Pure `/session` parser. Values (project names/paths, models) keep their
/// internal whitespace; missing values or unknown subcommands return `Usage`.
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

/// Whether a handled command should keep the scope's pending queue.
///
/// `/session show|model|effort` (and usage) are read/non-interrupting
/// settings commands: they never reset context or stop the live run, so queued
/// messages stay queued. Boundary/location commands (`/clear`, `/cd`,
/// `/session project|agent`, `/ws use`, `/new`, ...) keep the existing
/// behavior and discard the scope's pending queue.
pub fn preserves_pending(command: &str, args: &str) -> bool {
    match command {
        "/session" => matches!(
            parse_session(args),
            SessionCommand::Show
                | SessionCommand::Model(_)
                | SessionCommand::Effort(_)
                | SessionCommand::Usage
        ),
        _ => false,
    }
}

/// Parse an agent id/name accepted by `/session agent`.
pub fn parse_session_agent(raw: &str) -> Option<AgentKind> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "claude" | "claude-code" | "claude code" => Some(AgentKind::Claude),
        "codex" => Some(AgentKind::Codex),
        "opencode" | "open-code" => Some(AgentKind::Opencode),
        _ => None,
    }
}

pub(super) async fn handle_session(
    bridge: &Arc<Bridge>,
    message: &NormalizedMessage,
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

pub(super) async fn handle_session_show(bridge: &Arc<Bridge>, scope: &str) -> CommandOutcome {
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
    let session_id = {
        let sessions = bridge.sessions.lock().await;
        sessions
            .raw(scope)
            .filter(|entry| {
                entry.agent_id == Some(effective.agent)
                    && entry.cwd.as_deref() == Some(cwd_text.as_str())
            })
            .and_then(|entry| entry.session_id.clone())
    };
    let capabilities = bridge
        .agent_registry()
        .capabilities(effective.agent, Some(effective.cwd.as_path()))
        .await;
    let snapshot = bridge.agent_registry().runtime_snapshot(
        effective.agent,
        Some(effective.cwd.as_path()),
        session_id.as_deref(),
    );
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
    bridge: &Arc<Bridge>,
    scope: &str,
    input: &str,
) -> CommandOutcome {
    let input = input.trim();
    if input.is_empty() {
        return CommandOutcome::reply(SESSION_USAGE);
    }
    let saved = bridge.projects_store().lock().await.get(input).cloned();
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
                    .lock()
                    .await
                    .list()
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
    bridge: &Arc<Bridge>,
    scope: &str,
    raw: &str,
) -> CommandOutcome {
    let Some(kind) = parse_session_agent(raw) else {
        return CommandOutcome::reply(format!(
            "未知 agent：`{raw}`。可选：claude、codex、opencode。\n{SESSION_USAGE}"
        ));
    };
    if let Err(error) = bridge.agent_registry().get(kind) {
        return CommandOutcome::reply(format!("{} 当前不可用：{error}", kind.display_name()));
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
        .lock()
        .await
        .get(scope)
        .cloned()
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
        .lock()
        .await
        .get(scope)
        .cloned();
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
    bridge: &Arc<Bridge>,
    scope: &str,
    settings: &larkline_core::domain::settings::EffectiveSessionSettings,
    model: Option<&str>,
    effort: Option<&str>,
) {
    if settings.agent != AgentKind::Opencode {
        return;
    }
    let cwd_text = settings.cwd.to_string_lossy();
    let session_id = {
        let sessions = bridge.sessions.lock().await;
        sessions
            .raw(scope)
            .filter(|entry| {
                entry.agent_id == Some(settings.agent)
                    && entry.cwd.as_deref() == Some(cwd_text.as_ref())
            })
            .and_then(|entry| entry.session_id.clone())
    };
    let Some(session_id) = session_id else {
        return;
    };
    let adapter = match bridge.agent_registry().get(settings.agent) {
        Ok(adapter) => adapter,
        Err(error) => {
            tracing::warn!(
                error = %error,
                "cannot apply /session config to OpenCode session"
            );
            return;
        }
    };
    if let Err(error) = adapter
        .apply_session_config(&session_id, &settings.cwd, model, effort)
        .await
    {
        tracing::warn!(
            error = %error,
            "best-effort OpenCode apply_session_config failed; saved for next run"
        );
    }
}

pub(super) async fn handle_session_model(
    bridge: &Arc<Bridge>,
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
        .lock()
        .await
        .get(scope)
        .cloned()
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
    bridge: &Arc<Bridge>,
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
        .lock()
        .await
        .get(scope)
        .cloned()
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

/// Parsed `/account` form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountCommand {
    Show,
    Change,
    Usage,
}

/// Pure `/account` parser. The TS handler is case-sensitive.
pub fn parse_account(args: &str) -> AccountCommand {
    match args.split_whitespace().next().unwrap_or_default() {
        "" => AccountCommand::Show,
        // `submit`/`cancel` only exist for the CardKit form, which this build
        // does not render; treat them as "change" so the caller sees honest
        // onboarding guidance rather than silence.
        "change" | "submit" | "cancel" => AccountCommand::Change,
        _ => AccountCommand::Usage,
    }
}
