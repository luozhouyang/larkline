use super::inspect_support::*;
use super::*;

pub(crate) async fn handle_skills(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    args: &str,
) -> CommandOutcome {
    let scope = scope_key(message);
    let locale = bridge.localizer_for_scope(&scope).await;
    let effective = bridge.resolve_effective_settings(&scope, false).await;
    let profile = bridge.live_profile();
    let trimmed = args.trim();
    if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("refresh") {
        return CommandOutcome::reply(locale.t("commands.agent.skills_usage", &[]));
    }
    let spec = inspector_spec(&profile, effective.agent);
    let declared = spec
        .as_ref()
        .is_some_and(|spec| !spec.skill_roots.is_empty());
    let home = home();
    let roots = spec
        .as_ref()
        .map(|spec| resolve_paths(&spec.skill_roots, &effective.cwd, home.as_deref()))
        .unwrap_or_default();
    let snapshot = crate::commands::session::command_snapshot(
        bridge,
        &scope,
        effective.agent,
        effective.cwd.as_path(),
    )
    .await;
    let advertised: Vec<_> = snapshot
        .available_commands
        .into_iter()
        .filter(|command| {
            command.kind == larkline_kernel::domain::ProviderCommandKind::Skill
                || command.name.eq_ignore_ascii_case("skill")
        })
        .collect();
    if !declared && advertised.is_empty() {
        return CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.agent.inspect_unsupported",
            name = crate::commands::provider_display_name(&profile, effective.agent)
        ));
    }
    let mut lines = vec![
        larkline_i18n::tr!(
            locale,
            "commands.agent.skills_header",
            name = crate::commands::provider_display_name(&profile, effective.agent)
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
        lines.push(larkline_i18n::tr!(
            locale,
            "commands.agent.labeled_entries",
            label = home_label(&root, home.as_deref()),
            entries = names.join(", ")
        ));
    }
    if !advertised.is_empty() {
        found += advertised.len();
        let names = advertised
            .iter()
            .map(|command| format!("/{}", command.name))
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(larkline_i18n::tr!(
            locale,
            "commands.agent.labeled_entries",
            label = "provider",
            entries = names
        ));
    }
    if found == 0 {
        lines.push(locale.t("commands.agent.skills_none", &[]));
    }
    CommandOutcome::reply(lines.join("\n"))
}
