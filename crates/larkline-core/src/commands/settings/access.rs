use larkline_i18n::Localizer;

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
/// Mutate the profile access lists under the config lock, then reload the live
/// profile. Mirrors `saveAccessConfig` in `src/config/config-ops.ts`.
pub(crate) fn mutate_access(
    bridge: &Arc<CoreRuntime>,
    locale: Localizer,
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
        .map_err(|err| {
            larkline_i18n::tr!(locale, "commands.settings.access_save_failed", error = err)
        })?;
    if let Err(err) = bridge.reload_profile() {
        return Err(larkline_i18n::tr!(
            locale,
            "commands.settings.access_reload_failed",
            error = err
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

/// One access-list target extracted from a message mention.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandTarget {
    pub open_id: String,
    pub name: Option<String>,
}

impl CommandTarget {
    pub fn label(&self) -> String {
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
    pub fn label_key(self) -> &'static str {
        match self {
            AccessKind::User => "commands.settings.access_kind_user",
            AccessKind::Admin => "commands.settings.access_kind_admin",
            AccessKind::Group => "commands.settings.access_kind_group",
        }
    }

    pub fn label(self, locale: Localizer) -> String {
        locale.t(self.label_key(), &[])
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

pub fn lower_tokens(args: &str) -> Vec<String> {
    args.split_whitespace()
        .map(|token| token.to_ascii_lowercase())
        .collect()
}

pub fn kind_from_tokens(tokens: &[String]) -> Option<AccessKind> {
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

/// Validate a target id before it enters a persisted access list.
pub fn normalize_target_id(raw: &str) -> Option<String> {
    let id = raw.trim();
    if id.is_empty()
        || id.chars().count() > 128
        || id.chars().any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return None;
    }
    Some(id.to_string())
}

pub fn access_targets_reply(
    locale: Localizer,
    label: &str,
    added: &[String],
    already: &[String],
) -> String {
    let separator = locale.t("commands.settings.list_separator", &[]);
    let mut parts: Vec<String> = Vec::new();
    if !added.is_empty() {
        parts.push(larkline_i18n::tr!(
            locale,
            "commands.settings.access_added",
            names = added.join(&separator),
            label = label
        ));
    }
    if !already.is_empty() {
        parts.push(larkline_i18n::tr!(
            locale,
            "commands.settings.access_already",
            names = already.join(&separator),
            label = label
        ));
    }
    if parts.is_empty() {
        locale.t("commands.settings.access_unchanged", &[])
    } else {
        parts.join("\n")
    }
}

pub fn access_remove_reply(
    locale: Localizer,
    label: &str,
    removed: &[String],
    not_there: &[String],
) -> String {
    let separator = locale.t("commands.settings.list_separator", &[]);
    let mut parts: Vec<String> = Vec::new();
    if !removed.is_empty() {
        parts.push(larkline_i18n::tr!(
            locale,
            "commands.settings.access_removed",
            names = removed.join(&separator),
            label = label
        ));
    }
    if !not_there.is_empty() {
        parts.push(larkline_i18n::tr!(
            locale,
            "commands.settings.access_not_there",
            names = not_there.join(&separator),
            label = label
        ));
    }
    if parts.is_empty() {
        locale.t("commands.settings.access_unchanged", &[])
    } else {
        parts.join("\n")
    }
}

pub fn kind_name(kind: AccessKind) -> &'static str {
    match kind {
        AccessKind::User => "user",
        AccessKind::Admin => "admin",
        AccessKind::Group => "group",
    }
}

pub fn dedupe(list: &[String]) -> Vec<String> {
    let mut unique: Vec<String> = Vec::with_capacity(list.len());
    for id in list {
        if !unique.iter().any(|existing| existing == id) {
            unique.push(id.clone());
        }
    }
    unique
}
