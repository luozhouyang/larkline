use super::inspect_support::*;
use super::*;
pub(crate) async fn handle_memory(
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
        locale.t("commands.agent.memory_title", &[]),
        format!("cwd: `{}`", effective.cwd.display()),
        locale.t("commands.agent.memory_project_files", &[]),
    ];
    let project = path_lines(&effective.cwd, &project_files);
    if project.is_empty() {
        lines.push(locale.t("commands.agent.memory_project_none", &[]));
    } else {
        lines.extend(project);
    }
    lines.push(locale.t("commands.agent.memory_global_files", &[]));
    let global = home
        .as_deref()
        .map(|home| path_lines(home, &global_files))
        .unwrap_or_default();
    if global.is_empty() {
        lines.push(locale.t("commands.agent.memory_global_none", &[]));
    } else {
        lines.extend(global);
    }
    lines.push(locale.t("commands.agent.memory_init_hint", &[]));
    CommandOutcome::reply(lines.join("\n"))
}
