use super::*;

pub(crate) async fn handle_rename(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    args: &str,
) -> CommandOutcome {
    let scope = scope_key(message);
    let locale = bridge.localizer_for_scope(&scope).await;
    let trimmed = args.trim();
    if trimmed.is_empty() {
        return CommandOutcome::reply(locale.t("commands.session.rename.usage", &[]));
    }
    let title = if trimmed.eq_ignore_ascii_case("clear")
        || trimmed.eq_ignore_ascii_case("reset")
        || trimmed.eq_ignore_ascii_case("none")
    {
        None
    } else {
        Some(trimmed)
    };
    if let Err(error) = bridge.sessions.set_title(&scope, title).await {
        return CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.session.rename.failed",
            error = error
        ));
    }
    let reply = match title {
        Some(title) => larkline_i18n::tr!(locale, "commands.session.rename.renamed", title = title),
        None => locale.t("commands.session.rename.cleared", &[]),
    };
    CommandOutcome::applied(
        reply,
        CommandEffect::SessionRenamed {
            scope,
            title: title.map(str::to_string),
        },
    )
}
