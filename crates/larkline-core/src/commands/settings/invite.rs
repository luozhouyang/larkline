use super::access::{mention_targets, mutate_access};
use super::*;
use larkline_i18n::Localizer;
pub(crate) async fn handle_invite(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    args: &str,
) -> CommandOutcome {
    let scope = scope_key(message);
    let locale = bridge.localizer_for_scope(&scope).await;
    match parse_invite(args, mention_targets(message)) {
        InviteCommand::AllGroups => {
            CommandOutcome::reply(locale.t(INVITE_ALL_GROUPS_UNAVAILABLE_KEY, &[]))
        }
        InviteCommand::Usage => CommandOutcome::reply(locale.t(INVITE_USAGE_KEY, &[])),
        InviteCommand::Group => invite_current_group(bridge, message, locale).await,
        InviteCommand::Targets { kind, targets } => {
            invite_targets(bridge, kind, targets, locale).await
        }
    }
}

pub(crate) async fn invite_current_group(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    locale: Localizer,
) -> CommandOutcome {
    if message.chat_type == ChatType::P2p {
        return CommandOutcome::reply(locale.t("commands.settings.invite_group_p2p", &[]));
    }
    let chat_id = message.chat_id.0.clone();
    let mut already = false;
    let result = mutate_access(bridge, locale, |access| {
        let mut chats = dedupe(&access.allowed_chats);
        already = chats.iter().any(|id| id == &chat_id);
        if !already {
            chats.push(chat_id.clone());
        }
        access.allowed_chats = chats;
    });
    match result {
        Ok(effect) => {
            let reply = if already {
                locale.t("commands.settings.invite_group_already", &[])
            } else {
                larkline_i18n::tr!(
                    locale,
                    "commands.settings.invite_group_added",
                    chat_id = chat_id
                )
            };
            CommandOutcome::applied(reply, effect)
        }
        Err(err) => CommandOutcome::reply(err),
    }
}

pub(crate) async fn invite_targets(
    bridge: &Arc<CoreRuntime>,
    kind: AccessKind,
    targets: Vec<CommandTarget>,
    locale: Localizer,
) -> CommandOutcome {
    if targets.is_empty() {
        return CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.settings.invite_missing_mention",
            kind = kind_name(kind)
        ));
    }

    let mut added: Vec<String> = Vec::new();
    let mut already: Vec<String> = Vec::new();
    let result = mutate_access(bridge, locale, |access| {
        let list = match kind {
            AccessKind::User => &mut access.allowed_users,
            AccessKind::Admin => &mut access.admins,
            AccessKind::Group => unreachable!("group invites are handled separately"),
        };
        let mut current = dedupe(list);
        for target in &targets {
            if current.iter().any(|id| id == &target.open_id) {
                already.push(target.label());
            } else {
                current.push(target.open_id.clone());
                added.push(target.label());
            }
        }
        *list = current;
    });

    match result {
        Ok(effect) => CommandOutcome::applied(
            access_targets_reply(locale, &kind.label(locale), &added, &already),
            effect,
        ),
        Err(err) => CommandOutcome::reply(err),
    }
}
