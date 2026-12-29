use super::*;

/// Human-visible mentions on a message, excluding the bot itself.
pub(crate) fn mention_targets(message: &InboundMessage) -> Vec<CommandTarget> {
    message
        .mentions
        .iter()
        .filter(|mention| mention.mentioned_type != MessageSenderType::Bot)
        .filter_map(|mention| {
            normalize_target_id(&mention.open_id).map(|open_id| CommandTarget {
                open_id,
                name: mention.name.clone().filter(|name| !name.trim().is_empty()),
            })
        })
        .collect()
}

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

pub(crate) async fn handle_remove(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    args: &str,
) -> CommandOutcome {
    match parse_remove(args, mention_targets(message)) {
        RemoveCommand::Usage => CommandOutcome::reply(REMOVE_USAGE),
        RemoveCommand::Group => remove_current_group(bridge, message).await,
        RemoveCommand::Targets { kind, targets } => remove_targets(bridge, kind, targets).await,
    }
}

pub(crate) async fn remove_current_group(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
) -> CommandOutcome {
    if message.chat_type == ChatType::P2p {
        return CommandOutcome::reply("`/remove group` 请在要移除的群里发，私聊里没有可移除的群。");
    }
    let chat_id = message.chat_id.0.clone();
    let mut missing = false;
    let result = mutate_access(bridge, |access| {
        let mut chats = dedupe(&access.allowed_chats);
        missing = !chats.iter().any(|id| id == &chat_id);
        chats.retain(|id| id != &chat_id);
        access.allowed_chats = chats;
    });
    match result {
        Ok(effect) => {
            let reply = if missing {
                "✅ 当前群本来就不在响应名单里，无需移除。".to_string()
            } else {
                "✅ 已把当前群移出响应群名单。".to_string()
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
) -> CommandOutcome {
    if targets.is_empty() {
        return CommandOutcome::reply(format!(
            "请 @ 上要移除的人，例如：`/remove {} @某人`。",
            kind_name(kind)
        ));
    }

    let mut removed: Vec<String> = Vec::new();
    let mut not_there: Vec<String> = Vec::new();
    let result = mutate_access(bridge, |access| {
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
            access_remove_reply(kind.label(), &removed, &not_there),
            effect,
        ),
        Err(err) => CommandOutcome::reply(err),
    }
}

/// Mutate the profile access lists under the config lock, then reload the live
/// profile. Mirrors `saveAccessConfig` in `src/config/config-ops.ts`.
pub(crate) fn mutate_access(
    bridge: &Arc<CoreRuntime>,
    mutate: impl FnOnce(&mut Access),
) -> Result<CommandEffect, String> {
    let profile_name = bridge.profile_repo.profile_name();
    let mut mutate = Some(mutate);
    bridge
        .profile_repo
        .with_config_lock(&mut |root| {
            let profile = root.profiles.get_mut(&profile_name).ok_or_else(|| {
                let message = match bridge.profile_repo.config_path() {
                    Some(path) => format!("profile {profile_name} not found in {}", path.display()),
                    None => format!("profile {profile_name} not found in configuration"),
                };
                larkline_contract::ports::repositories::RepositoryError::new(message)
            })?;
            let access = profile.access.get_or_insert_with(Access::default);
            if let Some(mutate) = mutate.take() {
                mutate(access);
            }
            Ok(())
        })
        .map_err(|err| format!("保存访问名单失败：{err}"))?;
    if let Err(err) = bridge.reload_profile() {
        return Err(format!(
            "访问名单已写入，但重新加载 profile 失败：{err}（重启 bot 后生效）"
        ));
    }
    Ok(access_effect(bridge))
}

pub(crate) fn access_effect(bridge: &CoreRuntime) -> CommandEffect {
    let profile = bridge.live_profile();
    let access = profile.access.unwrap_or_default();
    CommandEffect::AccessLists {
        allowed_users: access.allowed_users,
        allowed_chats: access.allowed_chats,
        admins: access.admins,
    }
}

// ---------------------------------------------------------------------------
// /resume
// ---------------------------------------------------------------------------
