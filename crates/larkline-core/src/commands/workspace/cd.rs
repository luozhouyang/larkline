use super::*;
/// `/cd <absolute|~/subpath>`: admin-gated cwd change that resets the session.
///
/// Port of the TS `handleCd`: validate first (never interrupt on a bad path),
/// interrupt the live run, persist the scope cwd to both stores, clear the
/// session, then reply with the TS text including "session 已重置".
pub(crate) async fn handle_cd(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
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
