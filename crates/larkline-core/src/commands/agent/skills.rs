use std::path::PathBuf;

use super::inspect_support::*;
use super::*;
pub(crate) async fn handle_skills(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
) -> CommandOutcome {
    let scope = scope_key(message);
    let effective = bridge.resolve_effective_settings(&scope, false).await;
    let home = home();
    let mut roots: Vec<PathBuf> = vec![
        effective.cwd.join(".claude/skills"),
        effective.cwd.join(".agents/skills"),
        effective.cwd.join(".opencode/skills"),
        effective.cwd.join(".pi/skills"),
    ];
    if let Some(home) = home.as_deref() {
        roots.extend([
            home.join(".claude/skills"),
            home.join(".agents/skills"),
            home.join(".config/opencode/skills"),
            home.join(".pi/agent/skills"),
        ]);
    }
    let mut lines = vec![
        format!(
            "🧩 Skills（当前 agent: {}）",
            effective.agent.display_name()
        ),
        "Larkline 只读扫描常见 skills 目录，不修改 provider 配置。".to_string(),
    ];
    let mut found = 0usize;
    for root in roots {
        let names = skill_names(&root);
        if names.is_empty() {
            continue;
        }
        found += names.len();
        let label = home
            .as_deref()
            .and_then(|home| {
                root.strip_prefix(home)
                    .ok()
                    .map(|rest| format!("~/{}", rest.display()))
            })
            .filter(|_| !root.starts_with(&effective.cwd))
            .unwrap_or_else(|| root.display().to_string());
        lines.push(format!("- `{label}`：{}", names.join(", ")));
    }
    if found == 0 {
        lines.push("未发现 skills 目录（常见路径：`.claude/skills`、`.agents/skills`、`~/.claude/skills`）。".to_string());
    }
    CommandOutcome::reply(lines.join("\n"))
}
