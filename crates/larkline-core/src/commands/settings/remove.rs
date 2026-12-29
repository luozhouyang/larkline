use super::access::{mention_targets, mutate_access};
use super::*;
use larkline_i18n::Localizer;
pub(crate) async fn handle_remove(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    args: &str,
) -> CommandOutcome {
    let scope = scope_key(message);
    let locale = bridge.localizer_for_scope(&scope).await;
    match parse_remove(args, mention_targets(message)) {
        RemoveCommand::Usage => CommandOutcome::reply(locale.t(REMOVE_USAGE_KEY, &[])),
        RemoveCommand::Group => remove_current_group(bridge, message, locale).await,
        RemoveCommand::Targets { kind, targets } => {
            remove_targets(bridge, kind, targets, locale).await
        }
    }
}

pub(crate) async fn remove_current_group(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    locale: Localizer,
) -> CommandOutcome {
    if message.chat_type == ChatType::P2p {
        return CommandOutcome::reply(locale.t("commands.settings.remove_group_p2p", &[]));
    }
    let chat_id = message.chat_id.0.clone();
    let mut missing = false;
    let result = mutate_access(bridge, locale, |access| {
        let mut chats = dedupe(&access.allowed_chats);
        missing = !chats.iter().any(|id| id == &chat_id);
        chats.retain(|id| id != &chat_id);
        access.allowed_chats = chats;
    });
    match result {
        Ok(effect) => {
            let reply = if missing {
                locale.t("commands.settings.remove_group_missing", &[])
            } else {
                locale.t("commands.settings.remove_group_removed", &[])
            };
            CommandOutcome::applied(reply, effect)
        }
        Err(err) => CommandOutcome::reply(err),
    }
}

pub(crate) async fn remove_targets(
    bridge: &Arc<CoreRuntime>,
    kind: AccessKind,
    targets: Vec<CommandTarget>,
    locale: Localizer,
) -> CommandOutcome {
    if targets.is_empty() {
        return CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.settings.remove_missing_mention",
            kind = kind_name(kind)
        ));
    }

    let mut removed: Vec<String> = Vec::new();
    let mut not_there: Vec<String> = Vec::new();
    let result = mutate_access(bridge, locale, |access| {
        let list = match kind {
            AccessKind::User => &mut access.allowed_users,
            AccessKind::Admin => &mut access.admins,
            AccessKind::Group => unreachable!("group removals are handled separately"),
        };
        let mut current = dedupe(list);
        for target in &targets {
            if current.iter().any(|id| id == &target.open_id) {
                current.retain(|id| id != &target.open_id);
                removed.push(target.label());
            } else {
                not_there.push(target.label());
            }
        }
        *list = current;
    });

    match result {
        Ok(effect) => CommandOutcome::applied(
            access_remove_reply(locale, &kind.label(locale), &removed, &not_there),
            effect,
        ),
        Err(err) => CommandOutcome::reply(err),
    }
}
