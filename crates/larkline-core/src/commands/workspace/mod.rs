use super::*;

pub mod cd;

use std::collections::BTreeMap;

// ---------------------------------------------------------------------------
// /ws and /work — named workspaces
// ---------------------------------------------------------------------------

pub(crate) async fn handle_ws(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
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

pub(crate) async fn list_workspaces(
    bridge: &Arc<CoreRuntime>,
    scope: &str,
    invoked: &str,
) -> CommandOutcome {
    let profile = bridge.profile_name.clone();
    let current = bridge
        .resolve_effective_settings(scope, false)
        .await
        .cwd
        .to_string_lossy()
        .to_string();
    let named_store = bridge
        .workspace_store()
        .list_named()
        .await
        .unwrap_or_default();
    let named = {
        let mut scoped: BTreeMap<String, String> = BTreeMap::new();
        // Aliases are scoped by profile + scope. The owner segment is kept for
        // file compatibility with the TypeScript store, but is not part of the
        // Rust lookup: `botOwnerId` is resolved lazily here (and not at all
        // for configured admins), so requiring one exact owner segment would
        // hide aliases after a refresh.
        for (key, cwd) in &named_store {
            if let Some(name) = scoped_alias_name(&profile, scope, key) {
                scoped.insert(name.to_string(), cwd.clone());
            }
        }
        // Legacy aliases (saved before per-profile/scope scoping, or by the
        // TypeScript bridge) have no separator; they stay visible to everyone.
        for (key, cwd) in &named_store {
            if !key.contains(WORKSPACE_NAME_SEPARATOR) && !scoped.contains_key(key) {
                scoped.insert(key.clone(), cwd.clone());
            }
        }
        scoped
    };
    let projects: Vec<(String, String)> = bridge
        .projects_store()
        .list()
        .await
        .unwrap_or_default()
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

pub(crate) async fn save_workspace(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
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
    let previous_project = bridge.projects_store().get(name).await.ok().flatten();
    if let Some(entry) = &previous_project
        && entry.realpath != cwd
    {
        return CommandOutcome::reply(format!(
            "项目名 `{name}` 已被其他路径占用（{}），请换一个名称。",
            entry.realpath
        ));
    }
    let owner = bridge.owner_state().await.owner_id;
    let profile = bridge.profile_name.clone();
    let key = scoped_workspace_key(&profile, owner.as_deref(), &scope, name);
    let previous_alias = bridge.workspace_store().get_named(&key).await;
    let alias_saved = bridge.workspace_store().save_named(&key, &cwd).await;
    if let Err(err) = alias_saved {
        restore_named_alias(bridge, &key, previous_alias).await;
        return CommandOutcome::reply(format!("保存工作目录别名失败：{err}"));
    }
    let now = chrono::Utc::now().timestamp_millis() as u64;
    let project_saved = bridge.projects_store().upsert(name, &cwd, &cwd, now).await;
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

pub(crate) async fn use_workspace(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    invoked: &str,
    name: &str,
) -> CommandOutcome {
    if name.trim().is_empty() {
        return CommandOutcome::reply(format!("用法：`{invoked} use <name>`"));
    }
    let scope = scope_key(message);
    let owner = bridge.owner_state().await.owner_id;
    let profile = bridge.profile_name.clone();
    let named = bridge
        .workspace_store()
        .list_named()
        .await
        .unwrap_or_default();
    let cwd = scoped_alias_keys(&named, &profile, owner.as_deref(), &scope, name)
        .iter()
        .find_map(|key| named.get(key).cloned())
        .or_else(|| named.get(name).cloned());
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

pub(crate) async fn remove_workspace(
    bridge: &Arc<CoreRuntime>,
    scope: &str,
    invoked: &str,
    name: &str,
) -> CommandOutcome {
    if name.trim().is_empty() {
        return CommandOutcome::reply(format!("用法：`{invoked} remove <name>`"));
    }
    let owner = bridge.owner_state().await.owner_id;
    let profile = bridge.profile_name.clone();
    let named = bridge
        .workspace_store()
        .list_named()
        .await
        .unwrap_or_default();
    let aliases_to_remove: Vec<(String, Option<String>)> = {
        let mut found: Vec<(String, Option<String>)> =
            scoped_alias_keys(&named, &profile, owner.as_deref(), scope, name)
                .into_iter()
                .filter_map(|key| named.get(&key).map(|cwd| (key, Some(cwd.clone()))))
                .collect();
        if found.is_empty()
            && let Some(cwd) = named.get(name)
        {
            found.push((name.to_string(), Some(cwd.clone())));
        }
        found
    };
    if aliases_to_remove.is_empty() {
        // Only an alias owned by this scope may be removed; never delete a
        // global ProjectStore entry for a scoped /ws remove that found nothing.
        return CommandOutcome::reply(format!("未找到工作目录别名：`{name}`"));
    }

    let previous_project = bridge.projects_store().get(name).await.ok().flatten();
    let should_remove_project = if previous_project.is_some() {
        let remaining_alias = bridge
            .workspace_store()
            .list_named()
            .await
            .unwrap_or_default()
            .iter()
            .any(|(key, _)| {
                if aliases_to_remove.iter().any(|(removed, _)| removed == key) {
                    return false;
                }
                key == name
                    || key
                        .rsplit_once(WORKSPACE_NAME_SEPARATOR)
                        .is_some_and(|(_, alias)| alias == name)
            });
        let referenced_by_other_scope = bridge
            .scope_settings_store()
            .entries()
            .await
            .unwrap_or_default()
            .iter()
            .any(|(entry_scope, settings)| {
                entry_scope != scope && settings.project_name.as_deref() == Some(name)
            });
        let referenced_by_default = bridge.live_profile().default_project() == Some(name);
        !remaining_alias && !referenced_by_other_scope && !referenced_by_default
    } else {
        false
    };

    let workspace_error = {
        let store = bridge.workspace_store();
        let mut error = None;
        for (key, _) in &aliases_to_remove {
            if let Err(err) = store.remove_named(key).await {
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
        let project_removed = bridge.projects_store().remove(name).await;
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

/// Separator used inside scoped alias keys (`profile\x1fowner\x1fscope\x1fname`).
pub const WORKSPACE_NAME_SEPARATOR: char = '\u{1f}';

pub fn scoped_alias_name<'a>(profile: &str, scope: &str, key: &'a str) -> Option<&'a str> {
    let rest = key.strip_prefix(profile)?;
    let rest = rest.strip_prefix(WORKSPACE_NAME_SEPARATOR)?;
    let (_owner, rest) = rest.split_once(WORKSPACE_NAME_SEPARATOR)?;
    let (key_scope, name) = rest.split_once(WORKSPACE_NAME_SEPARATOR)?;
    (key_scope == scope && !name.is_empty()).then_some(name)
}

pub fn scoped_workspace_prefix(profile: &str, owner: Option<&str>, scope: &str) -> String {
    format!(
        "{profile}{WORKSPACE_NAME_SEPARATOR}{}{WORKSPACE_NAME_SEPARATOR}{scope}{WORKSPACE_NAME_SEPARATOR}",
        owner.unwrap_or("owner-unknown")
    )
}

pub fn scoped_workspace_key(profile: &str, owner: Option<&str>, scope: &str, name: &str) -> String {
    format!("{}{name}", scoped_workspace_prefix(profile, owner, scope))
}

/// Candidate keys for one scoped alias, given the named-alias map.
pub fn scoped_alias_keys(
    named: &BTreeMap<String, String>,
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
    for key in named.keys() {
        if scoped_alias_name(profile, scope, key.as_str()) == Some(name) && !keys.contains(key) {
            keys.push(key.clone());
        }
    }
    keys
}
