use std::path::PathBuf;

use super::inspect_support::*;
use super::*;
pub(crate) async fn handle_mcp(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
) -> CommandOutcome {
    let scope = scope_key(message);
    let effective = bridge.resolve_effective_settings(&scope, false).await;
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
        format!("🔌 MCP（当前 agent: {}）", effective.agent.display_name()),
        "配置由各 provider CLI 管理；Larkline 只读展示发现的配置。".to_string(),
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
            lines.push(format!("- `{label}`：未解析到 mcpServers 条目"));
        } else {
            lines.push(format!("- `{label}`：{}", names.join(", ")));
        }
    }
    if !found {
        lines.push("未发现 MCP 配置文件。可在 provider CLI 中配置 MCP server。".to_string());
    }
    CommandOutcome::reply(lines.join("\n"))
}
