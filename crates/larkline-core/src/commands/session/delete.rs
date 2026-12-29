use super::*;
use larkline_contract::ports::agent::SessionOperation;

pub(crate) async fn handle_delete(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    args: &str,
) -> CommandOutcome {
    let scope = scope_key(message);
    let locale = bridge.localizer_for_scope(&scope).await;
    let trimmed = args.trim();
    let close_native = match trimmed {
        "" => false,
        "--native" => true,
        _ => return CommandOutcome::reply(locale.t("commands.session.delete.usage", &[])),
    };
    let effective = bridge.resolve_effective_settings(&scope, false).await;
    let cwd_text = effective.cwd.to_string_lossy().to_string();
    let entry = bridge.sessions.raw(&scope).await.ok().flatten();
    let session_id = entry.as_ref().and_then(|entry| {
        entry
            .resume_for_agent(effective.agent, &cwd_text)
            .map(str::to_string)
    });
    let had_state = entry.is_some() || session_id.is_some();
    if !had_state {
        return CommandOutcome::reply(locale.t("commands.session.delete.none", &[]));
    }
    if close_native && let Some(session_id) = session_id.as_deref() {
        let _ = bridge
            .agent_registry()
            .session_operation(
                effective.agent,
                effective.cwd.as_path(),
                Some(session_id),
                effective.model.as_deref(),
                SessionOperation::Close,
            )
            .await;
    }
    bridge.interrupt_scope(&scope);
    match bridge.reset_scope_session(&scope).await {
        Ok(()) => {
            if let Err(error) = bridge.sessions.set_title(&scope, None).await {
                tracing::warn!(%error, scope = %scope, "failed to clear session title after delete");
            }
            CommandOutcome::applied(
                if close_native {
                    locale.t("commands.session.delete.deleted_native", &[])
                } else {
                    locale.t("commands.session.delete.deleted", &[])
                },
                CommandEffect::SessionDeleted { scope },
            )
        }
        Err(error) => CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.session.delete.failed",
            error = error
        )),
    }
}
