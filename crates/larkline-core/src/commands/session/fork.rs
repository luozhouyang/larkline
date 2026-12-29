use super::*;
use larkline_contract::ports::agent::SessionOperation;
pub(crate) async fn handle_fork(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
) -> CommandOutcome {
    let scope = scope_key(message);
    if bridge.is_scope_active(&scope) {
        return CommandOutcome::reply("当前有任务运行，请先 `/stop` 或等待完成后再 `/fork`。");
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
        return CommandOutcome::reply("当前会话还没有 native session，无法 fork。");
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
                return CommandOutcome::reply("provider 返回了 fork 结果，但没有新的 session id。");
            };
            if let Err(error) = bridge.reset_scope_session(&scope).await {
                return CommandOutcome::reply(format!("fork 已创建，但切换会话失败：{error}"));
            }
            bridge
                .save_scope_session_for_host(&scope, effective.agent, new_session_id, &cwd_text)
                .await;
            CommandOutcome::applied(
                format!(
                    "✓ 已 fork 会话并切换当前 scope 到新分支：`{}`\n原会话仍保留在 provider 历史中。",
                    new_session_id
                ),
                CommandEffect::SessionForked {
                    scope,
                    session_id: new_session_id.to_string(),
                },
            )
        }
        Err(error) if error.kind == Some(larkline_kernel::domain::AgentErrorKind::Unsupported) => {
            CommandOutcome::reply(format!(
                "⚠️ {} 当前 transport 不支持 bridge 侧 `/fork`；不会改动当前会话。",
                effective.agent.display_name()
            ))
        }
        Err(error) => CommandOutcome::reply(format!("fork 失败：{}", error.message)),
    }
}
