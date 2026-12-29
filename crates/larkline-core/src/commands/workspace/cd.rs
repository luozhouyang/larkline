use super::*;
/// `/cd <absolute|~/subpath>`: admin-gated cwd change that resets the session.
///
/// Port of the TS `handleCd`: validate first (never interrupt on a bad path),
/// interrupt the live run, persist the scope cwd to both stores, clear the
/// session, then reply with the TS text including the session-reset note.
pub(crate) async fn handle_cd(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    args: &str,
) -> CommandOutcome {
    let scope = scope_key(message);
    let locale = bridge.localizer_for_scope(&scope).await;
    let path = match crate::chat::path::validate_cd_target_with_locale(args, locale) {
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
    let mut reply = larkline_i18n::tr!(
        locale,
        "commands.workspace.cd_switched",
        path = path.display()
    );
    if let Err(err) = bridge.reset_scope_session(&scope).await {
        reply.push('\n');
        reply.push_str(&larkline_i18n::tr!(
            locale,
            "commands.workspace.session_reset_failed",
            error = err
        ));
    }
    CommandOutcome::applied(
        reply,
        CommandEffect::WorkspaceCwd {
            scope,
            cwd: path.display().to_string(),
        },
    )
}
