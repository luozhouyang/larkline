use super::*;
use larkline_contract::ports::agent::SessionOperation;

/// Shared handler for provider-native `/undo`, `/redo` and `/rewind`.
///
/// Only advertised/verified provider operations are used; the bridge never
/// simulates filesystem rollback.
pub(crate) async fn handle_native_rollback(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    command: &str,
    args: &str,
) -> CommandOutcome {
    let scope = scope_key(message);
    let locale = bridge.localizer_for_scope(&scope).await;
    if bridge.is_scope_active(&scope) {
        return CommandOutcome::reply(locale.t("commands.session.undo.active_task", &[]));
    }
    let effective = bridge.resolve_effective_settings(&scope, false).await;
    let profile = bridge.live_profile();
    let cwd_text = effective.cwd.to_string_lossy().to_string();
    let session_id = bridge
        .sessions
        .raw(&scope)
        .await
        .ok()
        .flatten()
        .and_then(|entry| {
            entry
                .resume_for_agent(effective.agent, &cwd_text)
                .map(str::to_string)
        });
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
        .any(|item| item.name.eq_ignore_ascii_case(command));
    if advertised {
        let Some(session_id) = session_id.as_deref() else {
            return CommandOutcome::reply(locale.t("commands.session.undo.no_session", &[]));
        };
        let outcome = bridge
            .agent_registry()
            .session_operation(
                effective.agent,
                effective.cwd.as_path(),
                Some(session_id),
                effective.model.as_deref(),
                SessionOperation::ProviderCommand {
                    name: command.to_string(),
                    args: args.trim().to_string(),
                },
            )
            .await;
        return match outcome {
            Ok(outcome) => CommandOutcome::reply(format!("✓ {}", outcome.message)),
            Err(error)
                if error.kind == Some(larkline_kernel::domain::AgentErrorKind::Unsupported) =>
            {
                unsupported_rollback(locale, &profile, effective.agent, command)
            }
            Err(error) => CommandOutcome::reply(larkline_i18n::tr!(
                locale,
                "commands.session.undo.failed",
                error = error.message
            )),
        };
    }
    if command == "undo" {
        match bridge
            .agent_registry()
            .session_operation(
                effective.agent,
                effective.cwd.as_path(),
                session_id.as_deref(),
                effective.model.as_deref(),
                SessionOperation::Undo,
            )
            .await
        {
            Ok(outcome) => return CommandOutcome::reply(format!("✓ {}", outcome.message)),
            Err(error)
                if error.kind == Some(larkline_kernel::domain::AgentErrorKind::Unsupported)
                    || error.message.to_ascii_lowercase().contains("unsupported") => {}
            Err(error) => {
                return CommandOutcome::reply(larkline_i18n::tr!(
                    locale,
                    "commands.session.undo.failed",
                    error = error.message
                ));
            }
        }
    }
    unsupported_rollback(locale, &profile, effective.agent, command)
}

fn unsupported_rollback(
    locale: larkline_i18n::Localizer,
    profile: &crate::config::ProfileConfig,
    agent: ProviderId,
    command: &str,
) -> CommandOutcome {
    let name = crate::commands::provider_display_name(profile, agent);
    if command == "undo" {
        return CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.session.undo.unsupported",
            agent = name
        ));
    }
    CommandOutcome::reply(larkline_i18n::tr!(
        locale,
        "commands.session.undo.unsupported_command",
        command = command,
        agent = name
    ))
}
