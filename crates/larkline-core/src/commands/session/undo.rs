use super::*;
use larkline_contract::ports::agent::SessionOperation;
pub(crate) async fn handle_undo(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
) -> CommandOutcome {
    let scope = scope_key(message);
    let locale = bridge.localizer_for_scope(&scope).await;
    if bridge.is_scope_active(&scope) {
        return CommandOutcome::reply(locale.t("commands.session.undo.active_task", &[]));
    }
    let effective = bridge.resolve_effective_settings(&scope, false).await;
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
        Ok(outcome) => CommandOutcome::reply(format!("✓ {}", outcome.message)),
        Err(error)
            if error.kind == Some(larkline_kernel::domain::AgentErrorKind::Unsupported)
                || error.message.to_ascii_lowercase().contains("unsupported") =>
        {
            CommandOutcome::reply(larkline_i18n::tr!(
                locale,
                "commands.session.undo.unsupported",
                agent = effective.agent.display_name()
            ))
        }
        Err(error) => CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.session.undo.failed",
            error = error.message
        )),
    }
}
