use super::*;
use larkline_contract::ports::agent::SessionOperation;
/// `/clear` (and legacy `/reset`): interrupt the live run and clear the
/// scope's agent context while keeping scope settings, projects and timeout.
///
/// The run generation is bumped before the clear, so the finishing run cannot
/// save the session it just lost (`save_scope_session_if_current`).
pub(crate) async fn handle_clear(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
) -> CommandOutcome {
    let scope = scope_key(message);
    let locale = bridge.localizer_for_scope(&scope).await;
    let was_running = bridge.interrupt_scope(&scope);
    let effective = bridge.resolve_effective_settings(&scope, false).await;
    let cwd_text = effective.cwd.to_string_lossy().to_string();
    let native_session = bridge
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
    if let Some(native_session) = native_session.as_deref()
        && let Err(error) = bridge
            .agent_registry()
            .session_operation(
                effective.agent,
                effective.cwd.as_path(),
                Some(native_session),
                effective.model.as_deref(),
                SessionOperation::Close,
            )
            .await
        && error.kind != Some(larkline_kernel::domain::AgentErrorKind::Unsupported)
    {
        tracing::warn!(
            scope = %scope,
            error = %error.message,
            "failed to close native provider session during clear"
        );
    }
    match bridge.reset_scope_session(&scope).await {
        Ok(()) => CommandOutcome::applied(
            locale.t(
                if was_running {
                    "commands.session.clear.interrupted"
                } else {
                    "commands.session.clear.cleared"
                },
                &[],
            ),
            CommandEffect::SessionReset { scope },
        ),
        Err(err) => CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.session.reset_failed",
            err = err
        )),
    }
}
