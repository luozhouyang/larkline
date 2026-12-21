use super::*;

pub(super) async fn handle_account(bridge: &Arc<Bridge>, args: &str) -> CommandOutcome {
    match parse_account(args) {
        AccountCommand::Show => {
            let profile = bridge.live_profile();
            let app = profile.app();
            let app_id = app.map(|app| app.id.as_str()).unwrap_or("(未配置)");
            let app_id = if app_id == "(未配置)" {
                app_id.to_string()
            } else {
                format!("`{}`", mask_app_id(app_id))
            };
            let tenant = app
                .map(|app| tenant_label(app.tenant))
                .unwrap_or("(未配置)");
            CommandOutcome::reply(format!(
                "📋 当前应用\n\
                 App ID: {app_id}\n\
                 Bot 名: {}\n\
                 Tenant: {tenant}\n\
                 profile: {}",
                bridge.bot_name.as_deref().unwrap_or("(未知)"),
                bridge.app_paths().profile,
            ))
        }
        AccountCommand::Change => CommandOutcome::reply(ACCOUNT_CHANGE_GUIDANCE),
        AccountCommand::Usage => CommandOutcome::reply("用法：`/account` 或 `/account change`"),
    }
}

/// Mask an app id the way `src/card/account-cards.ts` does.
pub fn mask_app_id(id: &str) -> String {
    let chars: Vec<char> = id.chars().collect();
    if chars.len() < 12 {
        return id.to_string();
    }
    let prefix: String = chars.iter().take(13).collect();
    let suffix: String = chars.iter().skip(chars.len() - 2).collect();
    format!("{prefix}****{suffix}")
}

// ---------------------------------------------------------------------------
// /doctor
// ---------------------------------------------------------------------------

pub(super) async fn handle_doctor(
    bridge: &Arc<Bridge>,
    message: &NormalizedMessage,
) -> CommandOutcome {
    let profile = bridge.live_profile();
    let paths = bridge.app_paths();
    let scope = scope_key(message);
    let effective = bridge.resolve_effective_settings(&scope, false).await;
    let availability = bridge.agent_registry().availability(effective.agent).await;
    let stored_session_id = {
        let sessions = bridge.sessions.lock().await;
        sessions
            .raw(&scope)
            .and_then(|entry| entry.session_id.clone())
    };
    let capabilities = bridge
        .agent_registry()
        .capabilities(effective.agent, Some(effective.cwd.as_path()))
        .await;
    let snapshot = bridge.agent_registry().runtime_snapshot(
        effective.agent,
        Some(effective.cwd.as_path()),
        stored_session_id.as_deref(),
    );

    let workspace = format!(
        "workspace: {} ({})",
        effective.cwd.display(),
        if effective.cwd.is_dir() {
            "ok"
        } else {
            "missing"
        }
    );
    let workspace_default = if profile_default_workspace(&profile).is_some() {
        "set"
    } else {
        "missing"
    };
    let app = match profile.app() {
        Some(app) => format!("app id: {} (tenant: {})", app.id, tenant_label(app.tenant)),
        None => "app id: (未配置)".to_string(),
    };
    let keystore = Keystore::new(paths.secrets_file.clone(), paths.keystore_salt_file.clone());
    let owner = bridge.owner_state().await;
    let limiter = bridge.run_limiter();
    let agent_binary = if availability.available {
        format!(
            "agent binary: {} (found)",
            availability
                .binary
                .as_deref()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| "(default)".to_string())
        )
    } else {
        format!(
            "agent binary: (missing) {}",
            availability.reason.as_deref().unwrap_or("unavailable")
        )
    };

    CommandOutcome::reply(
        [
            "self-check: ok".to_string(),
            format!("profile: {}", paths.profile),
            format!(
                "agent: {} ({})",
                effective.agent.display_name(),
                agent_kind_label(effective.agent)
            ),
            format!(
                "agent available: {}",
                if availability.available { "yes" } else { "no" }
            ),
            format!(
                "project: {}",
                effective.project_name.as_deref().unwrap_or("(未设置)")
            ),
            app,
            secret_status(&profile).to_string(),
            format!(
                "keystore: {} ({})",
                if keystore.exists() {
                    "present"
                } else {
                    "missing"
                },
                keystore.secrets_file().display()
            ),
            agent_binary,
            format!(
                "agent version: {}",
                snapshot.version.as_deref().unwrap_or("未探测")
            ),
            format!(
                "runtime: {}",
                runtime_status_label(snapshot.runtime_started)
            ),
            format!(
                "session: {} (cwd: {})",
                stored_session_id
                    .as_deref()
                    .map(short_session_id)
                    .unwrap_or_else(|| "(无)".to_string()),
                short_path_label(&effective.cwd, 60)
            ),
            format!(
                "model/effort: {} / {}",
                effective.model.as_deref().unwrap_or("跟随默认"),
                effective.effort.as_deref().unwrap_or("跟随默认")
            ),
            format!("model options: {}", format_options(&capabilities.models)),
            format!("effort options: {}", format_options(&capabilities.efforts)),
            format!("config options: {}", config_options_label(&snapshot)),
            workspace,
            format!("workspace default: {workspace_default}"),
            "admin: yes".to_string(),
            format!(
                "owner API: {} owner={}",
                owner.state.as_str(),
                if owner.owner_id.is_some() {
                    "present"
                } else {
                    "missing"
                }
            ),
            format!("run slots: {}/{} active", limiter.active(), limiter.cap()),
            "connection: unknown (lark-channel 0.6 exposes no connection status)".to_string(),
            "agent echo check: skipped (not implemented in this build)".to_string(),
        ]
        .join("\n"),
    )
}

pub(super) fn secret_status(profile: &ProfileConfig) -> &'static str {
    let Some(app) = profile.app() else {
        return "app secret: missing";
    };
    if !app.secret.is_set() {
        return "app secret: missing";
    }
    match &app.secret {
        SecretInput::Plain(_) => "app secret: configured (plaintext)",
        SecretInput::Reference(_) => "app secret: configured (keystore reference)",
    }
}

pub(super) fn agent_kind_label(kind: AgentKind) -> &'static str {
    match kind {
        AgentKind::Claude => "claude",
        AgentKind::Codex => "codex",
        AgentKind::Opencode => "opencode",
    }
}

pub(super) fn tenant_label(tenant: TenantBrand) -> &'static str {
    match tenant {
        TenantBrand::Feishu => "feishu",
        TenantBrand::Lark => "lark",
    }
}

// ---------------------------------------------------------------------------
// /exit and /reconnect — process control guidance
// ---------------------------------------------------------------------------

/// Pure `/exit` parser: the target, or `None` for the usage reply.
pub fn parse_exit_target(args: &str) -> Option<String> {
    let target = args.trim();
    (!target.is_empty()).then(|| target.to_string())
}

pub(super) fn handle_exit(args: &str) -> CommandOutcome {
    match parse_exit_target(args) {
        None => CommandOutcome::reply(format!("用法：`/exit <id|#>`\n\n{EXIT_UNAVAILABLE}")),
        Some(target) => CommandOutcome::reply(format!(
            "⚠️ 当前构建不能从聊天内关闭进程 `{target}`。\n\
             请在工作机上执行 `larkline kill {target}`（先用 `larkline ps` 查看），\
             或 `larkline stop` 停止托管服务。"
        )),
    }
}

/// Pure `/reconnect` parser. `--wait` exists in the TS command; this build
/// cannot reconnect at all, so the flag only changes the wording.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReconnectRequest {
    pub wait: bool,
}

pub fn parse_reconnect(args: &str) -> ReconnectRequest {
    ReconnectRequest {
        wait: args.split_whitespace().any(|token| token == "--wait"),
    }
}

pub(super) fn handle_reconnect(args: &str) -> CommandOutcome {
    let request = parse_reconnect(args);
    let mut reply = String::from(RECONNECT_UNAVAILABLE);
    if request.wait {
        reply.push_str("\n（`--wait` 在当前构建中不生效：没有可挂起的重连流程。）");
    }
    CommandOutcome::reply(reply)
}

// ---------------------------------------------------------------------------
// /ps
// ---------------------------------------------------------------------------

pub(super) fn handle_ps(bridge: &Arc<Bridge>) -> CommandOutcome {
    let active = bridge.active_scope_list();
    let queued = bridge.queued_scope_list();
    let queue: BTreeMap<&str, usize> = queued
        .iter()
        .map(|(scope, count)| (scope.as_str(), *count))
        .collect();
    let limiter = bridge.run_limiter();
    let profile = bridge.app_paths().profile.clone();

    let mut lines = vec![
        format!("🧭 Bridge 运行状态（profile: {profile}）"),
        String::new(),
        format!("运行槽：{}/{} active", limiter.active(), limiter.cap()),
    ];

    if active.is_empty() && queued.is_empty() {
        lines.push("当前没有正在运行或排队的任务。".to_string());
    } else if !active.is_empty() {
        lines.push(String::new());
        lines.push("活动运行：".to_string());
        for scope in &active {
            lines.push(format!(
                "- `{scope}`（排队 {} 条）",
                queue.get(scope.as_str()).copied().unwrap_or(0)
            ));
        }
    }

    let idle: Vec<&(String, usize)> = queued
        .iter()
        .filter(|(scope, _)| !active.iter().any(|active_scope| active_scope == scope))
        .collect();
    if !idle.is_empty() {
        lines.push(String::new());
        lines.push("排队中（尚未运行）：".to_string());
        for (scope, count) in idle {
            lines.push(format!("- `{scope}`：{count} 条"));
        }
    }

    lines.push(String::new());
    lines.push("用 `/stop <scope>` 中断指定运行（需管理员）。".to_string());
    lines.push(
        "本构建不支持从聊天内关闭进程；请在工作机执行 `larkline ps` / `larkline kill <id|#>`。"
            .to_string(),
    );
    CommandOutcome::reply(lines.join("\n"))
}

// ---------------------------------------------------------------------------
// /invite and /remove — access lists
// ---------------------------------------------------------------------------

/// One access-list target extracted from a message mention.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandTarget {
    pub open_id: String,
    pub name: Option<String>,
}

impl CommandTarget {
    fn label(&self) -> String {
        self.name
            .clone()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| self.open_id.clone())
    }
}

/// Access-list kind addressed by `/invite` and `/remove`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessKind {
    User,
    Admin,
    Group,
}

impl AccessKind {
    fn label(self) -> &'static str {
        match self {
            AccessKind::User => "用户白名单",
            AccessKind::Admin => "管理员",
            AccessKind::Group => "响应群名单",
        }
    }
}

/// Parsed `/invite` form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InviteCommand {
    /// `/invite all group`
    AllGroups,
    /// `/invite group`
    Group,
    /// `/invite user|admin @…`
    Targets {
        kind: AccessKind,
        targets: Vec<CommandTarget>,
    },
    /// Missing or unknown kind.
    Usage,
}

/// Parsed `/remove` form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoveCommand {
    Group,
    Targets {
        kind: AccessKind,
        targets: Vec<CommandTarget>,
    },
    Usage,
}

pub(super) fn lower_tokens(args: &str) -> Vec<String> {
    args.split_whitespace()
        .map(|token| token.to_ascii_lowercase())
        .collect()
}

pub(super) fn kind_from_tokens(tokens: &[String]) -> Option<AccessKind> {
    tokens.iter().find_map(|token| match token.as_str() {
        "user" => Some(AccessKind::User),
        "admin" => Some(AccessKind::Admin),
        "group" => Some(AccessKind::Group),
        _ => None,
    })
}

/// Pure `/invite` parser. Mentions are resolved by the caller because only a
/// [`NormalizedMessage`] knows them.
pub fn parse_invite(args: &str, targets: Vec<CommandTarget>) -> InviteCommand {
    let tokens = lower_tokens(args);
    if tokens.iter().any(|token| token == "all") && tokens.iter().any(|token| token == "group") {
        return InviteCommand::AllGroups;
    }
    match kind_from_tokens(&tokens) {
        None => InviteCommand::Usage,
        Some(AccessKind::Group) => InviteCommand::Group,
        Some(kind) => InviteCommand::Targets { kind, targets },
    }
}

/// Pure `/remove` parser.
pub fn parse_remove(args: &str, targets: Vec<CommandTarget>) -> RemoveCommand {
    let tokens = lower_tokens(args);
    match kind_from_tokens(&tokens) {
        None => RemoveCommand::Usage,
        Some(AccessKind::Group) => RemoveCommand::Group,
        Some(kind) => RemoveCommand::Targets { kind, targets },
    }
}

/// Human-visible mentions on a message, excluding the bot itself.
pub(super) fn mention_targets(message: &NormalizedMessage) -> Vec<CommandTarget> {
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

/// Validate a target id before it enters a persisted access list.
pub(super) fn normalize_target_id(raw: &str) -> Option<String> {
    let id = raw.trim();
    if id.is_empty()
        || id.chars().count() > 128
        || id.chars().any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return None;
    }
    Some(id.to_string())
}

pub(super) async fn handle_invite(
    bridge: &Arc<Bridge>,
    message: &NormalizedMessage,
    args: &str,
) -> CommandOutcome {
    match parse_invite(args, mention_targets(message)) {
        InviteCommand::AllGroups => CommandOutcome::reply(INVITE_ALL_GROUPS_UNAVAILABLE),
        InviteCommand::Usage => CommandOutcome::reply(INVITE_USAGE),
        InviteCommand::Group => invite_current_group(bridge, message).await,
        InviteCommand::Targets { kind, targets } => invite_targets(bridge, kind, targets).await,
    }
}

pub(super) async fn invite_current_group(
    bridge: &Arc<Bridge>,
    message: &NormalizedMessage,
) -> CommandOutcome {
    if message.chat_type == MessageChatType::P2p {
        return CommandOutcome::reply(
            "❌ `/invite group` 只能在群里发，在私聊里没有 chat_id 可以加。",
        );
    }
    let chat_id = message.chat_id.clone();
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

pub(super) async fn invite_targets(
    bridge: &Arc<Bridge>,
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

pub(super) async fn handle_remove(
    bridge: &Arc<Bridge>,
    message: &NormalizedMessage,
    args: &str,
) -> CommandOutcome {
    match parse_remove(args, mention_targets(message)) {
        RemoveCommand::Usage => CommandOutcome::reply(REMOVE_USAGE),
        RemoveCommand::Group => remove_current_group(bridge, message).await,
        RemoveCommand::Targets { kind, targets } => remove_targets(bridge, kind, targets).await,
    }
}

pub(super) async fn remove_current_group(
    bridge: &Arc<Bridge>,
    message: &NormalizedMessage,
) -> CommandOutcome {
    if message.chat_type == MessageChatType::P2p {
        return CommandOutcome::reply("`/remove group` 请在要移除的群里发，私聊里没有可移除的群。");
    }
    let chat_id = message.chat_id.clone();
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

pub(super) async fn remove_targets(
    bridge: &Arc<Bridge>,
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

pub(super) fn access_targets_reply(label: &str, added: &[String], already: &[String]) -> String {
    let mut parts: Vec<String> = Vec::new();
    if !added.is_empty() {
        parts.push(format!("✅ 已把 {} 加入{label}。", added.join("、")));
    }
    if !already.is_empty() {
        parts.push(format!("_{} 已经在{label}里，跳过。_", already.join("、")));
    }
    if parts.is_empty() {
        "未做任何修改。".to_string()
    } else {
        parts.join("\n")
    }
}

pub(super) fn access_remove_reply(label: &str, removed: &[String], not_there: &[String]) -> String {
    let mut parts: Vec<String> = Vec::new();
    if !removed.is_empty() {
        parts.push(format!("✅ 已把 {} 移出{label}。", removed.join("、")));
    }
    if !not_there.is_empty() {
        parts.push(format!(
            "{} 本来就不在{label}里，无需移除。",
            not_there.join("、")
        ));
    }
    if parts.is_empty() {
        "未做任何修改。".to_string()
    } else {
        parts.join("\n")
    }
}

pub(super) fn kind_name(kind: AccessKind) -> &'static str {
    match kind {
        AccessKind::User => "user",
        AccessKind::Admin => "admin",
        AccessKind::Group => "group",
    }
}

pub(super) fn dedupe(list: &[String]) -> Vec<String> {
    let mut unique: Vec<String> = Vec::with_capacity(list.len());
    for id in list {
        if !unique.iter().any(|existing| existing == id) {
            unique.push(id.clone());
        }
    }
    unique
}

/// Mutate the profile access lists under the config lock, then reload the live
/// profile. Mirrors `saveAccessConfig` in `src/config/config-ops.ts`.
pub(super) fn mutate_access(
    bridge: &Arc<Bridge>,
    mutate: impl FnOnce(&mut Access),
) -> Result<CommandEffect, String> {
    let paths = bridge.app_paths();
    let config_file = paths.config_file.clone();
    let profile_name = paths.profile.clone();
    store::with_config_lock(&config_file, |root| {
        let profile = root.profiles.get_mut(&profile_name).ok_or_else(|| {
            larkline_core::CoreError::Message(format!(
                "profile {profile_name} not found in {}",
                config_file.display()
            ))
        })?;
        let access = profile.access.get_or_insert_with(Access::default);
        mutate(access);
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

pub(super) fn access_effect(bridge: &Bridge) -> CommandEffect {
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

/// Parsed `/resume` form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResumeCommand {
    /// List recent sessions. The port cannot list history, but the limit is
    /// still parsed so `/resume 3` behaves like the TS list form.
    List { limit: usize },
    /// Apply a known session id.
    Use { session_id: String },
}

/// Pure `/resume` parser.
///
/// TS only applies a session for `/resume use <nonce>`; the Rust port also
/// accepts `/resume <session-id>` because that is the documented recovery path
/// here. Numeric arguments keep the TS list semantics (1-20, else 5).
pub fn parse_resume(args: &str) -> ResumeCommand {
    let mut parts = args.split_whitespace();
    let sub = parts.next().unwrap_or_default();
    let rest = parts.collect::<Vec<_>>().join(" ");
    if sub == "use" {
        if !rest.trim().is_empty() {
            return ResumeCommand::Use {
                session_id: rest.trim().to_string(),
            };
        }
        return ResumeCommand::List { limit: 5 };
    }
    match sub.parse::<u32>() {
        Ok(n) if (1..=20).contains(&n) => ResumeCommand::List { limit: n as usize },
        Ok(_) => ResumeCommand::List { limit: 5 },
        Err(_) if !sub.is_empty() => ResumeCommand::Use {
            session_id: sub.to_string(),
        },
        Err(_) => ResumeCommand::List { limit: 5 },
    }
}

pub(super) async fn handle_resume(
    bridge: &Arc<Bridge>,
    message: &NormalizedMessage,
    args: &str,
) -> CommandOutcome {
    match parse_resume(args) {
        ResumeCommand::Use { session_id } => apply_resume(bridge, message, &session_id).await,
        ResumeCommand::List { limit } => list_resume(bridge, message, limit).await,
    }
}

pub(super) async fn apply_resume(
    bridge: &Arc<Bridge>,
    message: &NormalizedMessage,
    raw_session_id: &str,
) -> CommandOutcome {
    let scope = scope_key(message);
    let effective = bridge.resolve_effective_settings(&scope, false).await;
    let agent = effective.agent;
    if agent == AgentKind::Codex {
        return CommandOutcome::reply(
            "⚠️ 本构建未实现 Codex thread 历史与恢复（会话目录未移植）。\
请直接发送消息开始新的 Codex 会话。",
        );
    }

    let session_id = match normalize_session_id(raw_session_id) {
        Ok(id) => id,
        Err(message) => return CommandOutcome::reply(message),
    };
    let cwd = effective.cwd.to_string_lossy().into_owned();
    if let Err(err) = validate_cd_target(&cwd) {
        return CommandOutcome::reply(format!("工作目录不可用：{err}"));
    }

    // Persist the effective cwd string, not a recanonicalized spelling: the
    // run flow compares the session entry against the same effective cwd, so
    // storing a different spelling would make the session unresumable. A live
    // run owns the old session; abort it so the next message starts in the
    // resumed one. Queued messages stay queued (TS interrupts the run without
    // cancelling its pending batch).
    bridge.interrupt_scope(&scope);
    // Any finishing run from before this resume must not overwrite the
    // explicitly chosen session.
    bridge.bump_scope_generation(&scope);
    if let Err(err) = bridge
        .sessions
        .lock()
        .await
        .set_agent(&scope, agent, &session_id, &cwd)
    {
        return CommandOutcome::reply(format!("保存会话失败：{err}"));
    }
    CommandOutcome::applied(
        RESUME_APPLIED_REPLY,
        CommandEffect::SessionResumed {
            scope,
            session_id,
            cwd,
        },
    )
}

pub(super) async fn list_resume(
    bridge: &Arc<Bridge>,
    message: &NormalizedMessage,
    limit: usize,
) -> CommandOutcome {
    let scope = scope_key(message);
    let effective = bridge.resolve_effective_settings(&scope, false).await;
    let agent = effective.agent;
    let cwd = effective.cwd.to_string_lossy().into_owned();
    if message.chat_type != MessageChatType::P2p {
        return CommandOutcome::reply(
            "群聊中不展示历史会话详情。请私聊 bot 使用 `/resume` 查看和选择历史会话。",
        );
    }

    if agent == AgentKind::Codex {
        return CommandOutcome::reply(
            "⚠️ 本构建未实现 Codex thread 历史与恢复（会话目录未移植）。\
请直接发送消息开始新的 Codex 会话。",
        );
    }
    if agent == AgentKind::Opencode {
        let current = bridge
            .sessions
            .lock()
            .await
            .raw(&scope)
            .and_then(|entry| entry.session_id.clone());
        let current = match current {
            Some(id) => format!("`{}…`", id.chars().take(8).collect::<String>()),
            None => "(无)".to_string(),
        };
        let mut lines = vec![
            "📚 历史会话".to_string(),
            format!("当前 agent：{}", agent.display_name()),
            format!("当前 cwd：`{cwd}`"),
            format!("当前 session：{current}"),
        ];
        match bridge
            .agent_registry()
            .list_sessions(agent, Path::new(&cwd))
            .await
        {
            Ok(mut candidates) => {
                candidates.sort_by(|left, right| match (left.updated_at, right.updated_at) {
                    (Some(a), Some(b)) => b.cmp(&a),
                    (Some(_), None) => std::cmp::Ordering::Less,
                    (None, Some(_)) => std::cmp::Ordering::Greater,
                    (None, None) => left.id.cmp(&right.id),
                });
                let shown = candidates.len().min(limit);
                if shown == 0 {
                    lines.push("没有找到该工作目录下的最近会话。".to_string());
                } else {
                    lines.push(format!("最近 {shown} 个会话："));
                    for (index, session) in candidates.into_iter().take(limit).enumerate() {
                        let title = session
                            .title
                            .as_deref()
                            .map(sanitize_session_title)
                            .filter(|title| !title.is_empty())
                            .unwrap_or_else(|| "(无标题)".to_string());
                        let updated = session
                            .updated_at
                            .map(format_session_time)
                            .unwrap_or_else(|| "时间未知".to_string());
                        lines.push(format!(
                            "{}. `{}` — {title} · {updated}",
                            index + 1,
                            session.id
                        ));
                    }
                }
            }
            Err(err) => lines.push(format!("无法列出历史会话：{err}")),
        }
        lines.push("用 `/resume use <session-id>` 恢复已知会话。".to_string());
        return CommandOutcome::reply(lines.join("\n"));
    }

    let current = {
        let sessions = bridge.sessions.lock().await;
        sessions
            .raw(&scope)
            .filter(|entry| {
                entry.agent_id == Some(agent) && entry.cwd.as_deref() == Some(cwd.as_str())
            })
            .and_then(|entry| entry.session_id.clone())
    };
    let current = match current {
        Some(id) => format!("`{}…`", id.chars().take(8).collect::<String>()),
        None => "(无)".to_string(),
    };
    CommandOutcome::reply(format!(
        "📚 历史会话\n\
         当前 agent：{}\n\
         当前 cwd：`{cwd}`\n\
         当前 session：{current}\n\
         本构建没有移植历史会话读取，无法列出最近 {limit} 个会话。\n\
         用 `/resume use <session-id>` 恢复已知会话。",
        agent.display_name()
    ))
}

pub(super) fn sanitize_session_title(title: &str) -> String {
    let collapsed = title.split_whitespace().collect::<Vec<_>>().join(" ");
    larkline_agent::types::truncate_chars(&larkline_agent::acp::mask_emails(&collapsed), 80)
}

pub(super) fn format_session_time(millis: i64) -> String {
    chrono::DateTime::from_timestamp_millis(millis)
        .map(|timestamp| {
            timestamp
                .with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_else(|| "时间未知".to_string())
}

pub(super) fn normalize_session_id(raw: &str) -> Result<String, String> {
    let id = raw.trim();
    if id.is_empty() {
        return Err("用法：`/resume use <session-id>`".to_string());
    }
    if id.chars().count() > 256
        || id.starts_with('-')
        || id.chars().any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err(format!("无效的 session id：`{id}`"));
    }
    Ok(id.to_string())
}

// ---------------------------------------------------------------------------
// /timeout
// ---------------------------------------------------------------------------

/// Parsed `/timeout` request, including the scope it targets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimeoutRequest {
    pub scope: String,
    /// Empty means "show the effective value"; otherwise `off`, `default` or
    /// a minute count.
    pub value: String,
    /// True when the request named an explicit `comment:<hash>` scope.
    pub targeted: bool,
}

/// Pure `/timeout` parser, a direct port of `parseTimeoutTarget`.
pub fn parse_timeout(args: &str, current_scope: &str) -> TimeoutRequest {
    let input = args.trim().to_ascii_lowercase();
    let parts: Vec<&str> = input.split_whitespace().collect();
    let first = parts.first().copied().unwrap_or_default();
    if first.starts_with("comment:") {
        return TimeoutRequest {
            scope: first.to_string(),
            value: parts[1..].join(" "),
            targeted: true,
        };
    }
    TimeoutRequest {
        scope: current_scope.to_string(),
        value: input,
        targeted: false,
    }
}

pub(super) async fn handle_timeout(
    bridge: &Arc<Bridge>,
    message: &NormalizedMessage,
    args: &str,
) -> CommandOutcome {
    let current_scope = scope_key(message);
    let parsed = parse_timeout(args, &current_scope);
    if parsed.targeted
        && !bridge
            .can_run_admin_command(message_sender_id(message))
            .await
    {
        tracing::info!(command = "/timeout", target = %parsed.scope, "admin-deny");
        return CommandOutcome::reply("❌ 指定 scope 设置 timeout 仅管理员可用。");
    }

    let profile = bridge.live_profile();
    let global_minutes = global_idle_timeout_minutes(&profile);
    let global_text = if global_minutes > 0 {
        format!("{global_minutes} 分钟")
    } else {
        "未启用".to_string()
    };

    // Display mode: effective value + source.
    if parsed.value.is_empty() {
        let scope_minutes = bridge
            .sessions
            .lock()
            .await
            .idle_timeout_minutes(&parsed.scope);
        let label = if parsed.targeted {
            format!(" ({})", parsed.scope)
        } else {
            String::new()
        };
        return CommandOutcome::reply(match scope_minutes {
            Some(minutes) => {
                let effective = if minutes > 0 {
                    format!("{minutes} 分钟")
                } else {
                    "已关闭（当前 session）".to_string()
                };
                format!(
                    "⏱ 当前 session{label} 探活:{effective}\n全局默认:{global_text}{TIMEOUT_USAGE}"
                )
            }
            None => format!("⏱ 当前 session{label} 探活:跟随全局({global_text}){TIMEOUT_USAGE}"),
        });
    }

    if parsed.value == "default" {
        let cleared = match bridge
            .sessions
            .lock()
            .await
            .clear_idle_timeout_override(&parsed.scope)
        {
            Ok(cleared) => cleared,
            Err(err) => return CommandOutcome::reply(format!("保存 timeout 失败：{err}")),
        };
        let reply = if cleared {
            format!("✅ 已清除 session 覆盖,回退到全局({global_text})。")
        } else {
            format!("当前 session 本来就没设过覆盖,跟随全局({global_text})。")
        };
        return if cleared {
            CommandOutcome::applied(
                reply,
                CommandEffect::TimeoutOverride {
                    scope: parsed.scope,
                    minutes: None,
                },
            )
        } else {
            CommandOutcome::reply(reply)
        };
    }

    if parsed.value == "off" || parsed.value == "0" {
        if let Err(err) = bridge
            .sessions
            .lock()
            .await
            .set_idle_timeout_minutes(&parsed.scope, 0)
        {
            return CommandOutcome::reply(format!("保存 timeout 失败：{err}"));
        }
        return CommandOutcome::applied(
            "✅ 已关闭当前 session 的探活。",
            CommandEffect::TimeoutOverride {
                scope: parsed.scope,
                minutes: Some(0),
            },
        );
    }

    let minutes = parsed.value.parse::<u64>().ok();
    match minutes {
        Some(n) if (1..=120).contains(&n) => {
            if let Err(err) = bridge
                .sessions
                .lock()
                .await
                .set_idle_timeout_minutes(&parsed.scope, n)
            {
                return CommandOutcome::reply(format!("保存 timeout 失败：{err}"));
            }
            CommandOutcome::applied(
                format!("✅ 当前 session 探活已设为 {n} 分钟。"),
                CommandEffect::TimeoutOverride {
                    scope: parsed.scope,
                    minutes: Some(n),
                },
            )
        }
        _ => CommandOutcome::reply(
            "❌ 用法:`/timeout <1-120>` / `/timeout off` / `/timeout default`",
        ),
    }
}

pub(super) fn global_idle_timeout_minutes(profile: &ProfileConfig) -> u64 {
    profile
        .preferences
        .as_ref()
        .and_then(|preferences| preferences.run_idle_timeout_minutes)
        .filter(|minutes| *minutes > 0)
        .map(|minutes| minutes.clamp(1, 120))
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// /ws and /work — named workspaces
// ---------------------------------------------------------------------------

/// Parsed `/ws` form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WsCommand {
    List,
    Save(String),
    Use(String),
    Remove(String),
    Usage,
}

/// Pure `/ws` parser, port of `handleWs`.
pub fn parse_ws(args: &str) -> WsCommand {
    let mut parts = args.split_whitespace();
    let sub = parts.next().unwrap_or_default();
    let name = parts.collect::<Vec<_>>().join(" ");
    match sub {
        "" | "list" => WsCommand::List,
        "save" => WsCommand::Save(name),
        "use" => WsCommand::Use(name),
        "remove" | "rm" => WsCommand::Remove(name),
        _ => WsCommand::Usage,
    }
}

pub(super) async fn handle_ws(
    bridge: &Arc<Bridge>,
    message: &NormalizedMessage,
    invoked: &str,
    args: &str,
) -> CommandOutcome {
    let scope = scope_key(message);
    match parse_ws(args) {
        WsCommand::List => list_workspaces(bridge, &scope, invoked).await,
        WsCommand::Save(name) => save_workspace(bridge, message, invoked, &name).await,
        WsCommand::Use(name) => use_workspace(bridge, message, invoked, &name).await,
        WsCommand::Remove(name) => remove_workspace(bridge, &scope, invoked, &name).await,
        WsCommand::Usage => CommandOutcome::reply(format!(
            "用法：`{invoked} [list|save <name>|use <name>|remove <name>]`"
        )),
    }
}

pub(super) async fn list_workspaces(
    bridge: &Arc<Bridge>,
    scope: &str,
    invoked: &str,
) -> CommandOutcome {
    let profile = bridge.app_paths().profile.clone();
    let current = bridge
        .resolve_effective_settings(scope, false)
        .await
        .cwd
        .to_string_lossy()
        .to_string();
    let named = {
        let store = bridge.workspace_store().lock().await;
        let mut scoped: BTreeMap<String, String> = BTreeMap::new();
        // Aliases are scoped by profile + scope. The owner segment is kept for
        // file compatibility with the TypeScript store, but is not part of the
        // Rust lookup: `botOwnerId` is resolved lazily here (and not at all
        // for configured admins), so requiring one exact owner segment would
        // hide aliases after a refresh.
        for (key, cwd) in store.list_named() {
            if let Some(name) = scoped_alias_name(&profile, scope, &key) {
                scoped.insert(name.to_string(), cwd);
            }
        }
        // Legacy aliases (saved before per-profile/scope scoping, or by the
        // TypeScript bridge) have no separator; they stay visible to everyone.
        for (key, cwd) in store.list_named() {
            if !key.contains(WORKSPACE_NAME_SEPARATOR) && !scoped.contains_key(&key) {
                scoped.insert(key, cwd);
            }
        }
        scoped
    };
    let projects: Vec<(String, String)> = bridge
        .projects_store()
        .lock()
        .await
        .list()
        .into_iter()
        .map(|entry| (entry.name.clone(), entry.realpath.clone()))
        .collect();

    let mut lines = vec![
        "📂 工作目录".to_string(),
        format!("当前 cwd：`{current}`"),
        String::new(),
    ];
    if named.is_empty() {
        lines.push("暂无命名工作目录。".to_string());
    } else {
        for (name, cwd) in &named {
            let marker = if current == *cwd { "  ← 当前" } else { "" };
            lines.push(format!("**{name}** → `{cwd}`{marker}"));
        }
    }
    if !projects.is_empty() {
        lines.push(String::new());
        lines.push("已保存项目:".to_string());
        for (name, realpath) in &projects {
            let marker = if current == *realpath {
                "  ← 当前"
            } else {
                ""
            };
            lines.push(format!("- **{name}** → `{realpath}`{marker}"));
        }
    }
    lines.push(String::new());
    lines.push(format!(
        "💡 发送 `{invoked} save <name>` 把当前 cwd 存为命名工作目录"
    ));
    CommandOutcome::reply(lines.join("\n"))
}

pub(super) async fn save_workspace(
    bridge: &Arc<Bridge>,
    message: &NormalizedMessage,
    invoked: &str,
    name: &str,
) -> CommandOutcome {
    if name.trim().is_empty() {
        return CommandOutcome::reply(format!("用法：`{invoked} save <name>`"));
    }
    if name.contains(WORKSPACE_NAME_SEPARATOR) {
        return CommandOutcome::reply("工作目录别名不能包含控制字符。");
    }
    if let Err(err) = validate_project_name(name) {
        return CommandOutcome::reply(format!("项目名称无效：{err}"));
    }
    let scope = scope_key(message);
    let effective_cwd = bridge.resolve_effective_settings(&scope, false).await.cwd;
    // Canonicalize when the directory exists; otherwise keep the resolved
    // absolute path so legacy aliases still save before a workspace is created.
    let canonical = validate_cd_target(&effective_cwd.to_string_lossy())
        .unwrap_or_else(|_| effective_cwd.clone());
    let cwd = canonical.to_string_lossy().to_string();
    let previous_project = bridge.projects_store().lock().await.get(name).cloned();
    if let Some(entry) = &previous_project
        && entry.realpath != cwd
    {
        return CommandOutcome::reply(format!(
            "项目名 `{name}` 已被其他路径占用（{}），请换一个名称。",
            entry.realpath
        ));
    }
    let owner = bridge.owner_state().await.owner_id;
    let profile = bridge.app_paths().profile.clone();
    let key = scoped_workspace_key(&profile, owner.as_deref(), &scope, name);
    let previous_alias = bridge
        .workspace_store()
        .lock()
        .await
        .get_named(&key)
        .map(str::to_string);
    let alias_saved = bridge
        .workspace_store()
        .lock()
        .await
        .save_named(&key, &canonical);
    if let Err(err) = alias_saved {
        restore_named_alias(bridge, &key, previous_alias).await;
        return CommandOutcome::reply(format!("保存工作目录别名失败：{err}"));
    }
    let now = larkline_core::session::now_ms();
    let project_saved = bridge
        .projects_store()
        .lock()
        .await
        .upsert(name, &cwd, &cwd, now);
    if let Err(err) = project_saved {
        restore_named_alias(bridge, &key, previous_alias).await;
        restore_project(bridge, name, previous_project).await;
        return CommandOutcome::reply(format!("保存项目失败：{err}"));
    }
    CommandOutcome::applied(
        format!("✓ 工作目录别名已保存：`{name}` → {cwd}"),
        CommandEffect::WorkspaceAliasSaved {
            name: name.to_string(),
            cwd,
        },
    )
}

pub(super) async fn use_workspace(
    bridge: &Arc<Bridge>,
    message: &NormalizedMessage,
    invoked: &str,
    name: &str,
) -> CommandOutcome {
    if name.trim().is_empty() {
        return CommandOutcome::reply(format!("用法：`{invoked} use <name>`"));
    }
    let scope = scope_key(message);
    let owner = bridge.owner_state().await.owner_id;
    let profile = bridge.app_paths().profile.clone();
    let cwd = {
        let store = bridge.workspace_store().lock().await;
        scoped_alias_keys(&store, &profile, owner.as_deref(), &scope, name)
            .iter()
            .find_map(|key| store.get_named(key))
            .or_else(|| store.get_named(name))
            .map(str::to_string)
    };
    let Some(cwd) = cwd else {
        return CommandOutcome::reply(format!("未找到工作目录别名：`{name}`"));
    };
    let canonical = match validate_cd_target(&cwd) {
        Ok(path) => path,
        Err(reply) => return CommandOutcome::reply(reply),
    };
    // Persist before interrupting/resetting so a write failure leaves the
    // live run and old context untouched.
    if let Err(err) = apply_scope_location(bridge, &scope, &canonical, None).await {
        return CommandOutcome::reply(err);
    }
    bridge.interrupt_scope(&scope);
    bridge.bump_scope_generation(&scope);
    let reply = format!(
        "✓ 已切换到 `{name}` ({})\n（session 已重置）",
        canonical.display()
    );
    if let Err(err) = bridge.reset_scope_session(&scope).await {
        return CommandOutcome::applied(
            format!("{reply}\n⚠️ session 重置失败：{err}"),
            CommandEffect::WorkspaceCwd {
                scope,
                cwd: canonical.display().to_string(),
            },
        );
    }
    CommandOutcome::applied(
        reply,
        CommandEffect::WorkspaceCwd {
            scope,
            cwd: canonical.display().to_string(),
        },
    )
}

pub(super) async fn remove_workspace(
    bridge: &Arc<Bridge>,
    scope: &str,
    invoked: &str,
    name: &str,
) -> CommandOutcome {
    if name.trim().is_empty() {
        return CommandOutcome::reply(format!("用法：`{invoked} remove <name>`"));
    }
    let owner = bridge.owner_state().await.owner_id;
    let profile = bridge.app_paths().profile.clone();
    let aliases_to_remove: Vec<(String, Option<String>)> = {
        let store = bridge.workspace_store().lock().await;
        let keys = scoped_alias_keys(&store, &profile, owner.as_deref(), scope, name);
        let mut found: Vec<(String, Option<String>)> = keys
            .into_iter()
            .filter_map(|key| {
                store
                    .get_named(&key)
                    .map(|cwd| (key, Some(cwd.to_string())))
            })
            .collect();
        if found.is_empty()
            && let Some(cwd) = store.get_named(name)
        {
            found.push((name.to_string(), Some(cwd.to_string())));
        }
        found
    };
    if aliases_to_remove.is_empty() {
        // Only an alias owned by this scope may be removed; never delete a
        // global ProjectStore entry for a scoped /ws remove that found nothing.
        return CommandOutcome::reply(format!("未找到工作目录别名：`{name}`"));
    }

    let previous_project = bridge.projects_store().lock().await.get(name).cloned();
    let should_remove_project = if previous_project.is_some() {
        let remaining_alias = {
            let store = bridge.workspace_store().lock().await;
            store.list_named().iter().any(|(key, _)| {
                if aliases_to_remove.iter().any(|(removed, _)| removed == key) {
                    return false;
                }
                key == name
                    || key
                        .rsplit_once(WORKSPACE_NAME_SEPARATOR)
                        .is_some_and(|(_, alias)| alias == name)
            })
        };
        let referenced_by_other_scope = {
            let scopes = bridge.scope_settings_store().lock().await;
            scopes.entries().iter().any(|(entry_scope, settings)| {
                entry_scope != scope && settings.project_name.as_deref() == Some(name)
            })
        };
        let referenced_by_default = bridge.live_profile().default_project() == Some(name);
        !remaining_alias && !referenced_by_other_scope && !referenced_by_default
    } else {
        false
    };

    let workspace_error = {
        let mut store = bridge.workspace_store().lock().await;
        let mut error = None;
        for (key, _) in &aliases_to_remove {
            if let Err(err) = store.remove_named(key) {
                error = Some(err.to_string());
                break;
            }
        }
        error
    };
    if let Some(err) = workspace_error {
        for (key, previous) in &aliases_to_remove {
            restore_named_alias(bridge, key, previous.clone()).await;
        }
        return CommandOutcome::reply(format!("删除工作目录别名失败：{err}"));
    }
    if should_remove_project {
        let project_removed = bridge.projects_store().lock().await.remove(name);
        if let Err(err) = project_removed {
            for (key, previous) in &aliases_to_remove {
                restore_named_alias(bridge, key, previous.clone()).await;
            }
            restore_project(bridge, name, previous_project).await;
            return CommandOutcome::reply(format!("删除项目失败：{err}"));
        }
    }
    CommandOutcome::applied(
        format!("✓ 已删除工作目录别名：`{name}`"),
        CommandEffect::WorkspaceAliasRemoved {
            name: name.to_string(),
        },
    )
}

/// The name part of a scoped alias key (`profile\x1fowner\x1fscope\x1fname`).
pub(super) fn scoped_alias_name<'a>(profile: &str, scope: &str, key: &'a str) -> Option<&'a str> {
    let rest = key.strip_prefix(profile)?;
    let rest = rest.strip_prefix(WORKSPACE_NAME_SEPARATOR)?;
    let (_owner, rest) = rest.split_once(WORKSPACE_NAME_SEPARATOR)?;
    let (key_scope, name) = rest.split_once(WORKSPACE_NAME_SEPARATOR)?;
    (key_scope == scope && !name.is_empty()).then_some(name)
}

/// Candidate keys for one scoped alias.
///
/// The exact owner-scoped key is preferred, then the `owner-unknown` key, then
/// any other owner segment for the same profile/scope/name. The last case keeps
/// aliases saved by the TypeScript bridge (which always knows `botOwnerId`)
/// resolvable here, where the owner is resolved lazily.
pub(super) fn scoped_alias_keys(
    store: &larkline_core::WorkspaceStore,
    profile: &str,
    owner: Option<&str>,
    scope: &str,
    name: &str,
) -> Vec<String> {
    let mut keys = vec![
        scoped_workspace_key(profile, owner, scope, name),
        scoped_workspace_key(profile, None, scope, name),
    ];
    keys.dedup();
    for key in store.list_named().keys() {
        if scoped_alias_name(profile, scope, key) == Some(name) && !keys.contains(key) {
            keys.push(key.clone());
        }
    }
    keys
}

pub(super) fn scoped_workspace_prefix(profile: &str, owner: Option<&str>, scope: &str) -> String {
    format!(
        "{profile}{WORKSPACE_NAME_SEPARATOR}{}{WORKSPACE_NAME_SEPARATOR}{scope}{WORKSPACE_NAME_SEPARATOR}",
        owner.unwrap_or("owner-unknown")
    )
}

pub(super) fn scoped_workspace_key(
    profile: &str,
    owner: Option<&str>,
    scope: &str,
    name: &str,
) -> String {
    format!("{}{name}", scoped_workspace_prefix(profile, owner, scope))
}
