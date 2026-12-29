use super::*;
use larkline_contract::ports::agent::SessionOperation;

pub(crate) async fn handle_commands(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    args: &str,
) -> CommandOutcome {
    let scope = scope_key(message);
    let locale = bridge.localizer_for_scope(&scope).await;
    if !args.trim().is_empty() {
        return CommandOutcome::reply(locale.t("commands.agent.commands_usage", &[]));
    }
    let effective = bridge.resolve_effective_settings(&scope, false).await;
    let profile = bridge.live_profile();
    let snapshot = crate::commands::session::command_snapshot(
        bridge,
        &scope,
        effective.agent,
        effective.cwd.as_path(),
    )
    .await;
    let mut lines = vec![larkline_i18n::tr!(
        locale,
        "commands.agent.commands_header",
        name = crate::commands::provider_display_name(&profile, effective.agent)
    )];
    if snapshot.available_commands.is_empty() {
        lines.push(locale.t("commands.agent.commands_none", &[]));
    } else {
        for command in &snapshot.available_commands {
            let input = command
                .input_hint
                .as_deref()
                .filter(|hint| !hint.trim().is_empty())
                .map(|hint| format!(" <{hint}>"))
                .unwrap_or_default();
            let kind = match command.kind {
                larkline_kernel::domain::ProviderCommandKind::Skill => "skill",
                larkline_kernel::domain::ProviderCommandKind::Command => "command",
            };
            lines.push(format!(
                "- `/{}{}` · {kind} · {}",
                command.name, input, command.description
            ));
        }
        lines.push(locale.t("commands.agent.commands_hint", &[]));
    }
    CommandOutcome::reply(lines.join("\n"))
}

pub(crate) async fn handle_native(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    args: &str,
) -> CommandOutcome {
    let scope = scope_key(message);
    let locale = bridge.localizer_for_scope(&scope).await;
    let trimmed = args.trim();
    if trimmed.is_empty() {
        return CommandOutcome::reply(locale.t("commands.agent.native_usage", &[]));
    }
    let (raw_name, rest) = match trimmed.find(char::is_whitespace) {
        Some(index) => (&trimmed[..index], trimmed[index..].trim()),
        None => (trimmed, ""),
    };
    let name = raw_name.trim_start_matches('/');
    let effective = bridge.resolve_effective_settings(&scope, false).await;
    let session_id = current_session_id(bridge, &scope, effective.agent, &effective.cwd).await;
    let snapshot = crate::commands::session::command_snapshot(
        bridge,
        &scope,
        effective.agent,
        effective.cwd.as_path(),
    )
    .await;
    let advertised = snapshot
        .available_commands
        .iter()
        .any(|command| command.name.eq_ignore_ascii_case(name));
    if !advertised {
        return CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.agent.native_not_advertised",
            name = name
        ));
    }
    let Some(session_id) = session_id else {
        return CommandOutcome::reply(locale.t("commands.agent.native_no_session", &[]));
    };
    match bridge
        .agent_registry()
        .session_operation(
            effective.agent,
            effective.cwd.as_path(),
            Some(&session_id),
            effective.model.as_deref(),
            SessionOperation::ProviderCommand {
                name: name.to_string(),
                args: rest.to_string(),
            },
        )
        .await
    {
        Ok(outcome) => CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.agent.native_completed",
            name = name,
            message = outcome.message
        )),
        Err(error) if error.kind == Some(larkline_kernel::domain::AgentErrorKind::Unsupported) => {
            CommandOutcome::reply(larkline_i18n::tr!(
                locale,
                "commands.agent.native_unsupported",
                name =
                    crate::commands::provider_display_name(&bridge.live_profile(), effective.agent)
            ))
        }
        Err(error) => CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.agent.native_failed",
            name = name,
            error = error.message
        )),
    }
}

async fn current_session_id(
    bridge: &Arc<CoreRuntime>,
    scope: &str,
    agent: ProviderId,
    cwd: &Path,
) -> Option<String> {
    let cwd = cwd.to_string_lossy();
    bridge
        .sessions
        .raw(scope)
        .await
        .ok()
        .flatten()
        .and_then(|entry| entry.resume_for_agent(agent, &cwd).map(str::to_string))
}

pub(crate) async fn handle_tools(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
) -> CommandOutcome {
    let scope = scope_key(message);
    let locale = bridge.localizer_for_scope(&scope).await;
    let effective = bridge.resolve_effective_settings(&scope, false).await;
    let profile = bridge.live_profile();
    CommandOutcome::reply(larkline_i18n::tr!(
        locale,
        "commands.agent.tools_unsupported",
        name = crate::commands::provider_display_name(&profile, effective.agent)
    ))
}
