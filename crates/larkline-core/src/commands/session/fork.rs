use super::*;
use larkline_contract::ports::agent::SessionOperation;
pub(crate) async fn handle_fork(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
) -> CommandOutcome {
    let scope = scope_key(message);
    let locale = bridge.localizer_for_scope(&scope).await;
    if bridge.is_scope_active(&scope) {
        return CommandOutcome::reply(locale.t("commands.session.fork.active_task", &[]));
    }
    let effective = bridge.resolve_effective_settings(&scope, false).await;
    let cwd_text = effective.cwd.to_string_lossy().to_string();
    let Some(session_id) = bridge
        .sessions
        .raw(&scope)
        .await
        .ok()
        .flatten()
        .and_then(|entry| {
            entry
                .resume_for_agent(effective.agent, &cwd_text)
                .map(str::to_string)
        })
    else {
        return CommandOutcome::reply(locale.t("commands.session.fork.no_session", &[]));
    };
    match bridge
        .agent_registry()
        .session_operation(
            effective.agent,
            effective.cwd.as_path(),
            Some(&session_id),
            effective.model.as_deref(),
            SessionOperation::Fork,
        )
        .await
    {
        Ok(outcome) => {
            let Some(new_session_id) = outcome.native_session_id.as_deref() else {
                return CommandOutcome::reply(
                    locale.t("commands.session.fork.no_new_session", &[]),
                );
            };
            if let Err(error) = bridge.reset_scope_session(&scope).await {
                return CommandOutcome::reply(larkline_i18n::tr!(
                    locale,
                    "commands.session.fork.switch_failed",
                    error = error
                ));
            }
            bridge
                .save_scope_session_for_host(&scope, effective.agent, new_session_id, &cwd_text)
                .await;
            CommandOutcome::applied(
                larkline_i18n::tr!(
                    locale,
                    "commands.session.fork.forked",
                    session_id = new_session_id
                ),
                CommandEffect::SessionForked {
                    scope,
                    session_id: new_session_id.to_string(),
                },
            )
        }
        Err(error) if error.kind == Some(larkline_kernel::domain::AgentErrorKind::Unsupported) => {
            CommandOutcome::reply(larkline_i18n::tr!(
                locale,
                "commands.session.fork.unsupported",
                agent = effective.agent.display_name()
            ))
        }
        Err(error) => CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.session.fork.failed",
            message = error.message
        )),
    }
}
