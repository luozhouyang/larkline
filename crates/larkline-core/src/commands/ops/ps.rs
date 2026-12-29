use super::*;
// ---------------------------------------------------------------------------
// /ps
// ---------------------------------------------------------------------------

pub(crate) async fn handle_ps(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
) -> CommandOutcome {
    let scope = scope_key(message);
    let locale = bridge.localizer_for_scope(&scope).await;
    let active = bridge.active_scope_list();
    let queued = bridge.queued_scope_list();
    let queue: BTreeMap<&str, usize> = queued
        .iter()
        .map(|(scope, count)| (scope.as_str(), *count))
        .collect();
    let limiter = bridge.run_limiter();
    let profile = bridge.profile_name.clone();

    let mut lines = vec![
        larkline_i18n::tr!(locale, "commands.ops.ps_header", profile = profile),
        String::new(),
        larkline_i18n::tr!(
            locale,
            "commands.ops.ps_run_slots",
            active = limiter.active(),
            cap = limiter.cap()
        ),
        bridge.metrics.format_line(),
    ];

    if active.is_empty() && queued.is_empty() {
        lines.push(locale.t("commands.ops.ps_idle", &[]));
    } else if !active.is_empty() {
        lines.push(String::new());
        lines.push(locale.t("commands.ops.ps_active_header", &[]));
        for scope in &active {
            lines.push(larkline_i18n::tr!(
                locale,
                "commands.ops.ps_active_item",
                scope = scope,
                count = queue.get(scope.as_str()).copied().unwrap_or(0)
            ));
        }
    }

    let idle: Vec<&(String, usize)> = queued
        .iter()
        .filter(|(scope, _)| !active.iter().any(|active_scope| active_scope == scope))
        .collect();
    if !idle.is_empty() {
        lines.push(String::new());
        lines.push(locale.t("commands.ops.ps_queued_header", &[]));
        for (scope, count) in idle {
            lines.push(larkline_i18n::tr!(
                locale,
                "commands.ops.ps_queued_item",
                scope = scope,
                count = count
            ));
        }
    }

    lines.push(String::new());
    lines.push(locale.t("commands.ops.ps_stop_hint", &[]));
    lines.push(locale.t("commands.ops.ps_host_hint", &[]));
    CommandOutcome::reply(lines.join("\n"))
}
