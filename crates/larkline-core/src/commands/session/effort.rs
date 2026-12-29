use super::*;
use super::{handle_session_effort, require_admin};
pub(crate) async fn handle_effort(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    args: &str,
) -> CommandOutcome {
    let scope = scope_key(message);
    let trimmed = args.trim();
    if trimmed.is_empty() {
        let effective = bridge.resolve_effective_settings(&scope, false).await;
        let capabilities = bridge
            .agent_registry()
            .capabilities(effective.agent, Some(effective.cwd.as_path()))
            .await;
        let options = larkline_kernel::domain::capabilities::format_options(&capabilities.efforts);
        return CommandOutcome::reply(format!(
            "⚙️ 当前思考强度: {}\n可选: {options}\n用 `/effort <强度|default>` 修改。",
            effective.effort.as_deref().unwrap_or("跟随默认")
        ));
    }
    if !require_admin(bridge, message).await {
        return CommandOutcome::reply(ADMIN_DENIED_REPLY);
    }
    handle_session_effort(bridge, &scope, trimmed).await
}
