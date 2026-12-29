use super::inspect_support::*;
use super::*;

pub(crate) async fn handle_mcp(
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
        return CommandOutcome::reply(locale.t("commands.agent.mcp_usage", &[]));
    }
    let Some(spec) =
        inspector_spec(&profile, effective.agent).filter(|spec| !spec.mcp_files.is_empty())
    else {
        return CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.agent.inspect_unsupported",
            name = crate::commands::provider_display_name(&profile, effective.agent)
        ));
    };
    let home = home();
    let candidates = resolve_paths(&spec.mcp_files, &effective.cwd, home.as_deref());
    let mut lines = vec![
        larkline_i18n::tr!(
            locale,
            "commands.agent.mcp_header",
            name = crate::commands::provider_display_name(&profile, effective.agent)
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
        let label = home_label(&path, home.as_deref());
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
