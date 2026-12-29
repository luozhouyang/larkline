use std::path::PathBuf;

use super::inspect_support::*;
use super::*;
pub(crate) async fn handle_mcp(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
) -> CommandOutcome {
    let scope = scope_key(message);
    let locale = bridge.localizer_for_scope(&scope).await;
    let effective = bridge.resolve_effective_settings(&scope, false).await;
    if !inspect_supported_provider(effective.agent) {
        return CommandOutcome::reply(format!("unsupported for provider {}", effective.agent));
    }
    let home = home();
    let mut candidates: Vec<PathBuf> = vec![
        effective.cwd.join(".mcp.json"),
        effective.cwd.join("opencode.json"),
        effective.cwd.join(".codex/config.toml"),
    ];
    if let Some(home) = home.as_deref() {
        candidates.extend([
            home.join(".claude.json"),
            home.join(".claude/settings.json"),
            home.join(".codex/config.toml"),
            home.join(".config/opencode/opencode.json"),
            home.join(".pi/agent/settings.json"),
        ]);
    }
    let mut lines = vec![
        larkline_i18n::tr!(
            locale,
            "commands.agent.mcp_header",
            name = effective.agent.display_name()
        ),
        locale.t("commands.agent.mcp_intro", &[]),
    ];
    let mut found = false;
    for path in candidates {
        if !path.is_file() {
            continue;
        }
        found = true;
        let names = mcp_entries(&path);
        let label = home
            .as_deref()
            .and_then(|home| {
                path.strip_prefix(home)
                    .ok()
                    .map(|rest| format!("~/{}", rest.display()))
            })
            .unwrap_or_else(|| path.display().to_string());
        if names.is_empty() {
            lines.push(larkline_i18n::tr!(
                locale,
                "commands.agent.mcp_unparsed",
                label = label
            ));
        } else {
            lines.push(larkline_i18n::tr!(
                locale,
                "commands.agent.labeled_entries",
                label = label,
                entries = names.join(", ")
            ));
        }
    }
    if !found {
        lines.push(locale.t("commands.agent.mcp_none", &[]));
    }
    CommandOutcome::reply(lines.join("\n"))
}
