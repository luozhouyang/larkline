use super::*;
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
