use super::latest_session_id;
use super::*;
use larkline_contract::ports::agent::SessionOperation;
pub(crate) async fn handle_compact(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    args: &str,
) -> CommandOutcome {
    let scope = scope_key(message);
    if bridge.is_scope_active(&scope) {
        return CommandOutcome::reply(
            "当前有任务运行，请先 `/stop` 或等待完成后执行 `/compact`。".to_string(),
        );
    }
    let effective = bridge.resolve_effective_settings(&scope, false).await;
    let cwd_text = effective.cwd.to_string_lossy().to_string();
    let Some(session_id) = latest_session_id(bridge, &scope, effective.agent, &cwd_text).await
    else {
        return CommandOutcome::reply(
            "当前会话还没有可压缩的 provider session；请先发送一条消息。".to_string(),
        );
    };
    let instructions = (!args.trim().is_empty()).then(|| args.trim().to_string());
    match bridge
        .agent_registry()
        .session_operation(
            effective.agent,
            effective.cwd.as_path(),
            Some(&session_id),
            effective.model.as_deref(),
            SessionOperation::Compact { instructions },
        )
        .await
    {
        Ok(outcome) => CommandOutcome::reply(format!(
            "✅ {}\n继续在当前会话发送消息即可。",
            outcome.message
        )),
        Err(error)
            if error.kind == Some(larkline_kernel::domain::AgentErrorKind::Unsupported)
                || error.message.to_ascii_lowercase().contains("unsupported") =>
        {
            CommandOutcome::reply(format!(
                "⚠️ {} 当前 transport 不支持 bridge 侧 `/compact`。\n可改用 `/clear` 开始新上下文；当前会话设置和目录会保留。",
                effective.agent.display_name()
            ))
        }
        Err(error) => CommandOutcome::reply(format!("压缩失败：{}", error.message)),
    }
}
