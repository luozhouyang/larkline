use super::inspect_support::*;
use super::*;

pub(crate) async fn handle_memory(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    args: &str,
) -> CommandOutcome {
    let scope = scope_key(message);
    let locale = bridge.localizer_for_scope(&scope).await;
    let effective = bridge.resolve_effective_settings(&scope, false).await;
    let profile = bridge.live_profile();
    let trimmed = args.trim();
    if !trimmed.is_empty()
        && !trimmed.eq_ignore_ascii_case("show")
        && !trimmed.eq_ignore_ascii_case("refresh")
    {
        return CommandOutcome::reply(locale.t("commands.agent.memory_usage", &[]));
    }
    let Some(spec) =
        inspector_spec(&profile, effective.agent).filter(|spec| !spec.memory_files.is_empty())
    else {
        return CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.agent.inspect_unsupported",
            name = crate::commands::provider_display_name(&profile, effective.agent)
        ));
    };
    let home = home();
    let paths = resolve_paths(&spec.memory_files, &effective.cwd, home.as_deref());
    let mut lines = vec![
        larkline_i18n::tr!(
            locale,
            "commands.agent.memory_title",
            name = crate::commands::provider_display_name(&profile, effective.agent)
        ),
        format!("cwd: `{}`", effective.cwd.display()),
        locale.t("commands.agent.memory_project_files", &[]),
    ];
    let existing: Vec<_> = paths
        .iter()
        .filter(|path| path.is_file())
        .map(|path| home_label(path, home.as_deref()))
        .collect();
    if existing.is_empty() {
        lines.push(locale.t("commands.agent.memory_project_none", &[]));
    } else {
        for label in existing {
            lines.push(format!("- `{label}`"));
        }
    }
    lines.push(locale.t("commands.agent.memory_init_hint", &[]));
    CommandOutcome::reply(lines.join("\n"))
}
