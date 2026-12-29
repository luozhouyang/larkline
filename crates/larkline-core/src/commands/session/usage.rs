use super::*;
use super::{provider_stats, usage_line};
pub(crate) async fn handle_usage(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
) -> CommandOutcome {
    let scope = scope_key(message);
    let locale = bridge.localizer_for_scope(&scope).await;
    let effective = bridge.resolve_effective_settings(&scope, false).await;
    let stats = provider_stats(
        bridge,
        &scope,
        effective.agent,
        effective.cwd.as_path(),
        effective.model.as_deref(),
    )
    .await;
    let provider_usage = stats.as_ref().and_then(|value| value.usage.clone());
    let usage = provider_usage
        .clone()
        .or_else(|| bridge.scope_usage(&scope));
    let Some(usage) = usage else {
        return CommandOutcome::reply(locale.t("commands.session.usage.no_data", &[]));
    };
    let source = if provider_usage.is_some() {
        "provider"
    } else {
        "bridge"
    };
    let total = usage
        .input_tokens
        .unwrap_or(0)
        .saturating_add(usage.output_tokens.unwrap_or(0));
    let mut reply = larkline_i18n::tr!(
        locale,
        "commands.session.usage.latest",
        usage = usage_line(locale, &usage),
        total = total
    );
    reply.push('\n');
    reply.push_str(&larkline_i18n::tr!(
        locale,
        "commands.session.usage.source",
        source = source
    ));
    CommandOutcome::reply(reply)
}
