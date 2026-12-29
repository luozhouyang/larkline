use super::access::{mention_targets, mutate_access};
use super::*;
pub(crate) async fn handle_invite(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    args: &str,
) -> CommandOutcome {
    match parse_invite(args, mention_targets(message)) {
        InviteCommand::AllGroups => CommandOutcome::reply(INVITE_ALL_GROUPS_UNAVAILABLE),
        InviteCommand::Usage => CommandOutcome::reply(INVITE_USAGE),
        InviteCommand::Group => invite_current_group(bridge, message).await,
        InviteCommand::Targets { kind, targets } => invite_targets(bridge, kind, targets).await,
    }
}

pub(crate) async fn invite_current_group(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
) -> CommandOutcome {
    if message.chat_type == ChatType::P2p {
        return CommandOutcome::reply(
            "❌ `/invite group` 只能在群里发，在私聊里没有 chat_id 可以加。",
        );
    }
    let chat_id = message.chat_id.0.clone();
    let mut already = false;
    let result = mutate_access(bridge, |access| {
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
                "✅ 当前群已在白名单里，无需重复添加。".to_string()
            } else {
                format!("✅ 已把当前群（`{chat_id}`）加入响应群名单。")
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
) -> CommandOutcome {
    if targets.is_empty() {
        return CommandOutcome::reply(format!(
            "❌ 没检测到 @ 的用户。请像这样发：`/invite {} @某人`（注意 @ 用户不是 @ bot）。",
            kind_name(kind)
        ));
    }

    let mut added: Vec<String> = Vec::new();
    let mut already: Vec<String> = Vec::new();
    let result = mutate_access(bridge, |access| {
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
        Ok(effect) => {
            CommandOutcome::applied(access_targets_reply(kind.label(), &added, &already), effect)
        }
        Err(err) => CommandOutcome::reply(err),
    }
}
