use super::inspect_support::*;
use super::*;
pub(crate) async fn handle_agents(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    args: &str,
) -> CommandOutcome {
    let scope = scope_key(message);
    let profile = bridge.live_profile();
    let effective = bridge.resolve_effective_settings(&scope, false).await;
    let registry = bridge.agent_registry();
    let tokens: Vec<&str> = args.split_whitespace().collect();
    match tokens.as_slice() {
        [] | ["list"] => {
            let mut lines = vec![
                "🤖 可用 Agent".to_string(),
                format!("当前: {}", effective.agent.display_name()),
                format!("默认: {}", profile.default_agent().display_name()),
            ];
            for kind in profile.enabled_agents() {
                let availability = registry.availability(kind).await;
                let capabilities = registry
                    .capabilities(kind, Some(effective.cwd.as_path()))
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
            lines.push(
                "使用 `/agents show <provider>` 查看详情；`/task` 提供 Larkline 侧多Agent编排。"
                    .to_string(),
            );
            CommandOutcome::reply(lines.join("\n"))
        }
        ["show", raw] => {
            let Some(kind) = crate::commands::parse_provider_id(raw) else {
                return CommandOutcome::reply(format!(
                    "未知 agent：`{raw}`。可用：claude、codex、opencode、pi、omp"
                ));
            };
            let availability = registry.availability(kind).await;
            let capabilities = registry
                .capabilities(kind, Some(effective.cwd.as_path()))
                .await;
            let snapshot = registry
                .runtime_snapshot(kind, Some(effective.cwd.as_path()), None)
                .await;
            let mut lines = vec![
                format!("🤖 {} (`{}`)", kind.display_name(), kind.binary_name()),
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
                    larkline_kernel::domain::capabilities::format_options(&capabilities.models)
                ),
                format!(
                    "efforts: {}",
                    larkline_kernel::domain::capabilities::format_options(&capabilities.efforts)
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
                    super::runtime_status_label(snapshot.runtime_started)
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
        _ => CommandOutcome::reply("用法：`/agents [list]` 或 `/agents show <provider>`"),
    }
}
