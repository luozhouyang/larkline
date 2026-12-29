use super::*;
use crate::commands::admin_gate::can_admin;
pub(crate) async fn handle_plan(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    args: &str,
) -> CommandOutcome {
    let scope = scope_key(message);
    let trimmed = args.trim().to_ascii_lowercase();
    if trimmed.is_empty() || trimmed == "show" || trimmed == "status" {
        let enabled = bridge.plan_mode_enabled(&scope);
        return CommandOutcome::reply(format!(
            "🧭 Plan mode: {}\n用法：`/plan on`（只读规划，下一轮生效）、`/plan off`。\n规划模式会限制工具为只读并向 agent 注入规划指令；进程重启后自动关闭。",
            if enabled { "on" } else { "off" }
        ));
    }
    if !can_admin(bridge, message).await {
        return CommandOutcome::reply(ADMIN_DENIED_REPLY);
    }
    let enabled = match trimmed.as_str() {
        "on" | "true" | "enable" | "1" => true,
        "off" | "false" | "disable" | "0" => false,
        _ => {
            return CommandOutcome::reply("用法：`/plan [show|on|off]`");
        }
    };
    bridge.set_plan_mode(&scope, enabled);
    CommandOutcome::applied(
        if enabled {
            "✓ 已开启 Plan mode（只读规划，下一轮运行生效）。".to_string()
        } else {
            "✓ 已关闭 Plan mode。".to_string()
        },
        CommandEffect::PlanModeChanged { scope, enabled },
    )
}
