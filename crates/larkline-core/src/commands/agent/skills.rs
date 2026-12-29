use std::path::PathBuf;

use super::inspect_support::*;
use super::*;
pub(crate) async fn handle_skills(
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
        larkline_i18n::tr!(
            locale,
            "commands.agent.skills_header",
            name = effective.agent.display_name()
        ),
        locale.t("commands.agent.skills_intro", &[]),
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
        lines.push(larkline_i18n::tr!(
            locale,
            "commands.agent.labeled_entries",
            label = label,
            entries = names.join(", ")
        ));
    }
    if found == 0 {
        lines.push(locale.t("commands.agent.skills_none", &[]));
    }
    CommandOutcome::reply(lines.join("\n"))
}
