use super::*;
use larkline_i18n::Localizer;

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
    let locale = bridge.localizer_for_scope(&scope).await;
    match parse_ws(args) {
        WsCommand::List => list_workspaces(bridge, &scope, invoked, locale).await,
        WsCommand::Save(name) => save_workspace(bridge, message, invoked, &name, locale).await,
        WsCommand::Use(name) => use_workspace(bridge, message, invoked, &name, locale).await,
        WsCommand::Remove(name) => remove_workspace(bridge, &scope, invoked, &name, locale).await,
        WsCommand::Usage => CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.workspace.usage",
            invoked = invoked
        )),
    }
}

pub(crate) async fn list_workspaces(
    bridge: &Arc<CoreRuntime>,
    scope: &str,
    invoked: &str,
    locale: Localizer,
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

    let current_marker = locale.t("commands.workspace.current_marker", &[]);
    let mut lines = vec![
        locale.t("commands.workspace.list_title", &[]),
        larkline_i18n::tr!(locale, "commands.workspace.current_cwd", cwd = current),
        String::new(),
    ];
    if named.is_empty() {
        lines.push(locale.t("commands.workspace.no_named", &[]));
    } else {
        for (name, cwd) in &named {
            let marker = if current == *cwd {
                current_marker.as_str()
            } else {
                ""
            };
            lines.push(format!("**{name}** → `{cwd}`{marker}"));
        }
    }
    if !projects.is_empty() {
        lines.push(String::new());
        lines.push(locale.t("commands.workspace.saved_projects", &[]));
        for (name, realpath) in &projects {
            let marker = if current == *realpath {
                current_marker.as_str()
            } else {
                ""
            };
            lines.push(format!("- **{name}** → `{realpath}`{marker}"));
        }
    }
    lines.push(String::new());
    lines.push(larkline_i18n::tr!(
        locale,
        "commands.workspace.save_hint",
        invoked = invoked
    ));
    CommandOutcome::reply(lines.join("\n"))
}

pub(crate) async fn save_workspace(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    invoked: &str,
    name: &str,
    locale: Localizer,
) -> CommandOutcome {
    if name.trim().is_empty() {
        return CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.workspace.usage_save",
            invoked = invoked
        ));
    }
    if name.contains(WORKSPACE_NAME_SEPARATOR) {
        return CommandOutcome::reply(locale.t("commands.workspace.alias_no_control", &[]));
    }
    if let Err(err) = validate_project_name(name) {
        return CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.workspace.invalid_project_name",
            error = err
        ));
    }
    let scope = scope_key(message);
    let effective_cwd = bridge.resolve_effective_settings(&scope, false).await.cwd;
    // Canonicalize when the directory exists; otherwise keep the resolved
    // absolute path so legacy aliases still save before a workspace is created.
    let canonical =
        crate::chat::path::validate_cd_target_with_locale(&effective_cwd.to_string_lossy(), locale)
            .unwrap_or_else(|_| effective_cwd.clone());
    let cwd = canonical.to_string_lossy().to_string();
    let previous_project = bridge.projects_store().get(name).await.ok().flatten();
    if let Some(entry) = &previous_project
        && entry.realpath != cwd
    {
        return CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.workspace.project_name_taken",
            name = name,
            path = entry.realpath
        ));
    }
    let owner = bridge.owner_state().await.owner_id;
    let profile = bridge.profile_name.clone();
    let key = scoped_workspace_key(&profile, owner.as_deref(), &scope, name);
    let previous_alias = bridge.workspace_store().get_named(&key).await;
    let alias_saved = bridge.workspace_store().save_named(&key, &cwd).await;
    if let Err(err) = alias_saved {
        restore_named_alias(bridge, &key, previous_alias).await;
        return CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.workspace.alias_save_failed",
            error = err
        ));
    }
    let now = chrono::Utc::now().timestamp_millis() as u64;
    let project_saved = bridge.projects_store().upsert(name, &cwd, &cwd, now).await;
    if let Err(err) = project_saved {
        restore_named_alias(bridge, &key, previous_alias).await;
        restore_project(bridge, name, previous_project).await;
        return CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.workspace.project_save_failed",
            error = err
        ));
    }
    CommandOutcome::applied(
        larkline_i18n::tr!(
            locale,
            "commands.workspace.alias_saved",
            name = name,
            cwd = cwd
        ),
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
    locale: Localizer,
) -> CommandOutcome {
    if name.trim().is_empty() {
        return CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.workspace.usage_use",
            invoked = invoked
        ));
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
        return CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.workspace.alias_not_found",
            name = name
        ));
    };
    let canonical = match crate::chat::path::validate_cd_target_with_locale(&cwd, locale) {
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
    let reply = larkline_i18n::tr!(
        locale,
        "commands.workspace.switched",
        name = name,
        path = canonical.display()
    );
    if let Err(err) = bridge.reset_scope_session(&scope).await {
        return CommandOutcome::applied(
            format!(
                "{reply}\n{}",
                larkline_i18n::tr!(
                    locale,
                    "commands.workspace.session_reset_failed",
                    error = err
                )
            ),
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
    locale: Localizer,
) -> CommandOutcome {
    if name.trim().is_empty() {
        return CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.workspace.usage_remove",
            invoked = invoked
        ));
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
        return CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.workspace.alias_not_found",
            name = name
        ));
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
        return CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.workspace.alias_remove_failed",
            error = err
        ));
    }
    if should_remove_project {
        let project_removed = bridge.projects_store().remove(name).await;
        if let Err(err) = project_removed {
            for (key, previous) in &aliases_to_remove {
                restore_named_alias(bridge, key, previous.clone()).await;
            }
            restore_project(bridge, name, previous_project).await;
            return CommandOutcome::reply(larkline_i18n::tr!(
                locale,
                "commands.workspace.project_remove_failed",
                error = err
            ));
        }
    }
    CommandOutcome::applied(
        larkline_i18n::tr!(locale, "commands.workspace.alias_removed", name = name),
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
