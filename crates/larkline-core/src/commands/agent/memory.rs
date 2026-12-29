use super::inspect_support::*;
use super::*;
pub(crate) async fn handle_memory(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
) -> CommandOutcome {
    let scope = scope_key(message);
    let effective = bridge.resolve_effective_settings(&scope, false).await;
    let home = home();
    let mut project_files = vec![
        effective.cwd.join("AGENTS.md"),
        effective.cwd.join("CLAUDE.md"),
        effective.cwd.join(".claude/CLAUDE.md"),
        effective.cwd.join(".cursorrules"),
    ];
    let mut global_files = Vec::new();
    if let Some(home) = home.as_deref() {
        global_files.extend([
            home.join(".claude/CLAUDE.md"),
            home.join(".codex/AGENTS.md"),
            home.join(".pi/agent/AGENTS.md"),
        ]);
    }
    project_files.sort();
    project_files.dedup();
    let mut lines = vec![
        "🧠 Memory / 项目规则（只读）".to_string(),
        format!("cwd: `{}`", effective.cwd.display()),
        "项目文件:".to_string(),
    ];
    let project = path_lines(&effective.cwd, &project_files);
    if project.is_empty() {
        lines.push("  未发现 AGENTS.md / CLAUDE.md 等规则文件".to_string());
    } else {
        lines.extend(project);
    }
    lines.push("全局文件:".to_string());
    let global = home
        .as_deref()
        .map(|home| path_lines(home, &global_files))
        .unwrap_or_default();
    if global.is_empty() {
        lines.push("  未发现全局规则文件".to_string());
    } else {
        lines.extend(global);
    }
    lines.push("可用 `/init` 预览并生成项目说明文件。".to_string());
    CommandOutcome::reply(lines.join("\n"))
}
