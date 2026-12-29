use super::git::git_output;
use super::*;
use larkline_contract::presentation::cards::PanelCardInput;
pub(crate) async fn project_status_lines(cwd: &Path) -> Vec<String> {
    let mut lines = Vec::new();
    match git_output(cwd, &["rev-parse", "--abbrev-ref", "HEAD"]).await {
        Ok(branch) => lines.push(format!("git branch: {branch}")),
        Err(_) => lines.push("git: unavailable or not a repository".to_string()),
    }
    if let Ok(root) = git_output(cwd, &["rev-parse", "--show-toplevel"]).await {
        lines.push(format!("git root: {root}"));
    }
    if let Ok(status) = git_output(cwd, &["status", "--short"]).await {
        let changed = status.lines().count();
        lines.push(format!("changed files: {changed}"));
    }
    let mut markers = Vec::new();
    for marker in [
        "AGENTS.md",
        "Cargo.toml",
        "package.json",
        "pyproject.toml",
        "go.mod",
    ] {
        if cwd.join(marker).exists() {
            markers.push(marker);
        }
    }
    if !markers.is_empty() {
        lines.push(format!("project markers: {}", markers.join(", ")));
    }
    if let Some((program, args)) = detect_tool_command("test", cwd).await {
        lines.push(format!("test command: {program} {}", args.join(" ")));
    }
    lines
}

pub(crate) async fn handle_project(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
) -> CommandOutcome {
    let scope = scope_key(message);
    let locale = bridge.localizer_for_scope(&scope).await;
    let effective = bridge.resolve_effective_settings(&scope, false).await;
    let mut lines = vec![larkline_i18n::tr!(
        locale,
        "commands.coding.project.header",
        cwd = effective.cwd.display()
    )];
    lines.extend(project_status_lines(&effective.cwd).await);
    let reply = lines.join("\n");
    let card = bridge.cards.panel_card(&PanelCardInput {
        locale,
        title: &locale.t("commands.coding.project.card_title", &[]),
        markdown: &reply,
        buttons: &[],
    });
    CommandOutcome::reply(reply).with_card(card)
}
