use super::*;
use crate::commands::admin_gate::can_admin;
pub(crate) async fn handle_plan(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    args: &str,
) -> CommandOutcome {
    let scope = scope_key(message);
    let locale = bridge.localizer_for_scope(&scope).await;
    let trimmed = args.trim().to_ascii_lowercase();
    if trimmed.is_empty() || trimmed == "show" || trimmed == "status" {
        let enabled = bridge.plan_mode_enabled(&scope);
        return CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.session.plan.status",
            enabled = if enabled { "on" } else { "off" }
        ));
    }
    if !can_admin(bridge, message).await {
        return CommandOutcome::reply(locale.t(crate::commands::ADMIN_DENIED_KEY, &[]));
    }
    let enabled = match trimmed.as_str() {
        "on" | "true" | "enable" | "1" => true,
        "off" | "false" | "disable" | "0" => false,
        _ => {
            return CommandOutcome::reply(locale.t("commands.session.plan.usage", &[]));
        }
    };
    bridge.set_plan_mode(&scope, enabled);
    CommandOutcome::applied(
        locale.t(
            if enabled {
                "commands.session.plan.enabled"
            } else {
                "commands.session.plan.disabled"
            },
            &[],
        ),
        CommandEffect::PlanModeChanged { scope, enabled },
    )
}
