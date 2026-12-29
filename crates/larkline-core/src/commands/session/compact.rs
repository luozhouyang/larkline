use super::latest_session_id;
use super::*;
use larkline_contract::ports::agent::SessionOperation;
pub(crate) async fn handle_compact(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    args: &str,
) -> CommandOutcome {
    let scope = scope_key(message);
    let locale = bridge.localizer_for_scope(&scope).await;
    if bridge.is_scope_active(&scope) {
        return CommandOutcome::reply(locale.t("commands.session.compact.active_task", &[]));
    }
    let effective = bridge.resolve_effective_settings(&scope, false).await;
    let cwd_text = effective.cwd.to_string_lossy().to_string();
    let Some(session_id) = latest_session_id(bridge, &scope, effective.agent, &cwd_text).await
    else {
        return CommandOutcome::reply(locale.t("commands.session.compact.no_session", &[]));
    };
    let instructions = (!args.trim().is_empty()).then(|| args.trim().to_string());
    let snapshot = crate::commands::session::command_snapshot(
        bridge,
        &scope,
        effective.agent,
        effective.cwd.as_path(),
    )
    .await;
    let advertised_compact = snapshot
        .available_commands
        .iter()
        .any(|command| command.name.eq_ignore_ascii_case("compact"));
    let operation = if advertised_compact {
        SessionOperation::ProviderCommand {
            name: "compact".to_string(),
            args: args.trim().to_string(),
        }
    } else {
        SessionOperation::Compact { instructions }
    };
    match bridge
        .agent_registry()
        .session_operation(
            effective.agent,
            effective.cwd.as_path(),
            Some(&session_id),
            effective.model.as_deref(),
            operation,
        )
        .await
    {
        Ok(outcome) => {
            let before = outcome
                .metadata
                .get("tokens_before")
                .and_then(serde_json::Value::as_u64);
            let after = outcome
                .metadata
                .get("estimated_tokens_after")
                .and_then(serde_json::Value::as_u64);
            let message = match (before, after) {
                (Some(before), Some(after)) => larkline_i18n::tr!(
                    locale,
                    "commands.session.compact.completed_tokens",
                    before = before,
                    after = after
                ),
                _ => locale.t("commands.session.compact.completed_simple", &[]),
            };
            CommandOutcome::reply(larkline_i18n::tr!(
                locale,
                "commands.session.compact.completed",
                message = message
            ))
        }
        Err(error)
            if error.kind == Some(larkline_kernel::domain::AgentErrorKind::Unsupported)
                || error.message.to_ascii_lowercase().contains("unsupported") =>
        {
            CommandOutcome::reply(larkline_i18n::tr!(
                locale,
                "commands.session.compact.unsupported",
                agent = effective.agent.display_name()
            ))
        }
        Err(error) => CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.session.compact.failed",
            message = error.message
        )),
    }
}
