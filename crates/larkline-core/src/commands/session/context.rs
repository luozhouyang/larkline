use super::*;
use super::{latest_session_id, provider_stats, short_session_id, usage_line};
pub(crate) async fn handle_context(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
) -> CommandOutcome {
    let scope = scope_key(message);
    let locale = bridge.localizer_for_scope(&scope).await;
    let effective = bridge.resolve_effective_settings(&scope, false).await;
    let cwd_text = effective.cwd.to_string_lossy().to_string();
    let session_id = latest_session_id(bridge, &scope, effective.agent, &cwd_text).await;
    let capabilities = bridge
        .agent_registry()
        .capabilities(effective.agent, Some(effective.cwd.as_path()), locale)
        .await;
    let stats = provider_stats(
        bridge,
        &scope,
        effective.agent,
        effective.cwd.as_path(),
        effective.model.as_deref(),
    )
    .await;
    let context_used = stats.as_ref().and_then(|value| value.context_used);
    let context_size = stats.as_ref().and_then(|value| value.context_size);
    let usage = stats
        .as_ref()
        .and_then(|value| value.usage.clone())
        .or_else(|| bridge.scope_usage(&scope));
    let follow_default = locale.t("commands.session.follow_default", &[]);
    let mut lines = vec![
        locale.t("commands.session.context.heading", &[]),
        format!("agent: {}", effective.agent.display_name()),
        format!("cwd: {}", effective.cwd.display()),
        format!(
            "session: {}",
            session_id
                .as_deref()
                .map(short_session_id)
                .unwrap_or_else(|| locale.t("commands.session.none", &[]))
        ),
        format!(
            "model: {} / effort: {}",
            effective.model.as_deref().unwrap_or(&follow_default),
            effective.effort.as_deref().unwrap_or(&follow_default)
        ),
        format!(
            "plan mode: {}",
            if effective.plan_mode || bridge.plan_mode_enabled(&scope) {
                locale.t("commands.session.context.plan_on", &[])
            } else {
                "off".to_string()
            }
        ),
    ];
    match (context_used, context_size) {
        (Some(used), Some(size)) => lines.push(format!(
            "context: {used} / {size} tokens ({:.1}%)",
            if size == 0 {
                0.0
            } else {
                used as f64 * 100.0 / size as f64
            }
        )),
        (Some(used), None) => lines.push(format!("context: {used} tokens")),
        _ => {
            lines.push(locale.t("commands.session.context.window_unreported", &[]));
            lines.push(locale.t("commands.session.context.source_bridge", &[]));
        }
    }
    if stats.is_some() {
        lines.push(locale.t("commands.session.context.source_provider", &[]));
    }
    if let Some(usage) = usage.as_ref() {
        lines.push(larkline_i18n::tr!(
            locale,
            "commands.session.context.recent_usage",
            usage = usage_line(locale, usage)
        ));
    } else {
        lines.push(locale.t("commands.session.context.recent_usage_none", &[]));
    }
    lines.push(larkline_i18n::tr!(
        locale,
        "commands.session.context.provider_caps",
        usage = if capabilities.usage { "yes" } else { "no" },
        resume = if capabilities.session_resume {
            "yes"
        } else {
            "no"
        },
        thinking = if capabilities.thinking.is_available() {
            "supported"
        } else {
            "unsupported"
        }
    ));
    CommandOutcome::reply(lines.join("\n"))
}
