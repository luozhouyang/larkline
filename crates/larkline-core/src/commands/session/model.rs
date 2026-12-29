use super::*;
use super::{handle_session_model, require_admin};
pub(crate) async fn handle_model(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    args: &str,
) -> CommandOutcome {
    let scope = scope_key(message);
    let locale = bridge.localizer_for_scope(&scope).await;
    let trimmed = args.trim();
    if trimmed.is_empty() {
        let effective = bridge.resolve_effective_settings(&scope, false).await;
        let capabilities = super::capabilities_with_snapshot(
            bridge,
            &scope,
            effective.agent,
            effective.cwd.as_path(),
            locale,
        )
        .await;
        let options =
            larkline_kernel::domain::capabilities::format_options(&capabilities.models, locale);
        let current = effective
            .model
            .as_deref()
            .map(str::to_string)
            .unwrap_or_else(|| locale.t("commands.session.follow_default", &[]));
        return CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.session.model.current",
            model = current,
            options = options
        ));
    }
    if !require_admin(bridge, message).await {
        return CommandOutcome::reply(locale.t(crate::commands::ADMIN_DENIED_KEY, &[]));
    }
    handle_session_model(bridge, &scope, trimmed, locale).await
}
