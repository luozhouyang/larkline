use super::*;
use super::{handle_session_model, require_admin};
pub(crate) async fn handle_model(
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
        let options = larkline_kernel::domain::capabilities::format_options(&capabilities.models);
        return CommandOutcome::reply(format!(
            "🧠 当前模型: {}\n可选: {options}\n用 `/model <模型|default>` 修改。",
            effective.model.as_deref().unwrap_or("跟随默认")
        ));
    }
    if !require_admin(bridge, message).await {
        return CommandOutcome::reply(ADMIN_DENIED_REPLY);
    }
    handle_session_model(bridge, &scope, trimmed).await
}
