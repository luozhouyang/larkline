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
    let was_running = bridge.interrupt_scope(&scope);
    match bridge.reset_scope_session(&scope).await {
        Ok(()) => CommandOutcome::applied(
            if was_running {
                "已中断当前任务并清空上下文，会话设置已保留。"
            } else {
                "已清空上下文，会话设置已保留。"
            },
            CommandEffect::SessionReset { scope },
        ),
        Err(err) => CommandOutcome::reply(format!("重置失败：{err}")),
    }
}
