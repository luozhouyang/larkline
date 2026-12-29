use super::inspect_support::*;
use super::*;
pub(crate) async fn handle_agents(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    args: &str,
) -> CommandOutcome {
    let scope = scope_key(message);
    let locale = bridge.localizer_for_scope(&scope).await;
    let profile = bridge.live_profile();
    let effective = bridge.resolve_effective_settings(&scope, false).await;
    let registry = bridge.agent_registry();
    let tokens: Vec<&str> = args.split_whitespace().collect();
    match tokens.as_slice() {
        [] | ["list"] => {
            let mut lines = vec![
                locale.t("commands.agent.list_title", &[]),
                larkline_i18n::tr!(
                    locale,
                    "commands.agent.current",
                    name = effective.agent.display_name()
                ),
                larkline_i18n::tr!(
                    locale,
                    "commands.agent.default",
                    name = profile.default_agent().display_name()
                ),
            ];
            for kind in profile.enabled_agents() {
                let availability = registry.availability(kind).await;
                let capabilities = registry
                    .capabilities(kind, Some(effective.cwd.as_path()), locale)
                    .await;
                lines.push(format!(
                    "- {} (`{}`) · transport={} · available={} · subagents={}",
                    kind.display_name(),
                    kind.binary_name(),
                    provider_transport_label(bridge, kind),
                    if availability.available { "yes" } else { "no" },
                    if capabilities.subagents { "yes" } else { "no" }
                ));
            }
            lines.push(locale.t("commands.agent.list_tip", &[]));
            CommandOutcome::reply(lines.join("\n"))
        }
        ["show", raw] => {
            let Some(kind) = crate::commands::parse_provider_id(raw) else {
                return CommandOutcome::reply(larkline_i18n::tr!(
                    locale,
                    "commands.agent.unknown_agent",
                    raw = raw
                ));
            };
            let availability = registry.availability(kind).await;
            let capabilities = registry
                .capabilities(kind, Some(effective.cwd.as_path()), locale)
                .await;
            let snapshot = registry
                .runtime_snapshot(kind, Some(effective.cwd.as_path()), None)
                .await;
            let mut lines = vec![
                format!("{} (`{}`)", kind.display_name(), kind.binary_name()),
                format!("transport: {}", provider_transport_label(bridge, kind)),
                format!(
                    "available: {}{}",
                    if availability.available { "yes" } else { "no" },
                    availability
                        .reason
                        .as_deref()
                        .map(|reason| format!(" ({reason})"))
                        .unwrap_or_default()
                ),
                format!(
                    "binary: {}",
                    availability
                        .binary
                        .as_deref()
                        .map(|path| path.display().to_string())
                        .unwrap_or_else(|| "(default)".to_string())
                ),
                format!(
                    "models: {}",
                    larkline_kernel::domain::capabilities::format_options(
                        &capabilities.models,
                        locale
                    )
                ),
                format!(
                    "efforts: {}",
                    larkline_kernel::domain::capabilities::format_options(
                        &capabilities.efforts,
                        locale
                    )
                ),
                format!(
                    "native subagents: {}",
                    if capabilities.subagents {
                        "supported"
                    } else {
                        "unsupported"
                    }
                ),
                format!(
                    "runtime: {}",
                    super::runtime_status_label(locale, snapshot.runtime_started)
                ),
            ];
            if !capabilities.native_extensions.is_empty() {
                lines.push(format!(
                    "native extensions: {}",
                    capabilities.native_extensions.join(", ")
                ));
            }
            CommandOutcome::reply(lines.join("\n"))
        }
        _ => CommandOutcome::reply(locale.t("commands.agent.agents_usage", &[])),
    }
}
