//! In-chat commands that the Rust bridge previously did not implement.
//!
//! This module is a port of the handlers in `src/commands/index.ts` that need
//! the command dispatcher (admin gating / session resets), plus the commands
//! that were missing from the original port. `/pwd`, `/status`, `/config`,
//! `/stop` and `/help` stay in [`crate::chat`]; `/meeting` is
//! claimed by the CLI composition root and routed to the meeting context.
//!
//! | command | TypeScript handler | Rust behaviour |
//! | --- | --- | --- |
//! | `/account` | `handleAccount` | current app/profile; credential changes are guidance only (no CardKit form) |
//! | `/cd` | `handleCd` | admin-only; expands `~`, interrupts the live run, resets the scope session |
//! | `/doc` | `handleDoc` | exact TS reply |
//! | `/doctor` | `handleDoctor` | in-process self-check summary; `/doctor echo` runs an opt-in bounded agent probe |
//! | `/exit` | `handleExit` | CLI guidance (`larkline kill` / `larkline stop`); never fakes a shutdown |
//! | `/invite` | `handleInvite` | access-list mutation under the config lock; `all group` is guidance only |
//! | `/ps` | `handlePs` | live run scopes and queued batches from bridge state |
//! | `/clear`, `/reset` | `handleNew` | interrupts the live run, bumps the scope session generation, clears the context while keeping settings |
//! | `/new` | `handleNewChat` | opens the session-creation wizard or creates a group from arguments; `/new chat` is a compatibility alias |
//! | `/agent` | — | lists providers, shows the active provider/capabilities, and switches provider |
//! | `/session` | — | shows or changes the scope's effective project/agent/model/effort |
//! | `/reconnect` | `handleReconnect` | host connection-control request or guidance |
//! | `/remove` | `handleRemove` | access-list mutation under the config lock |
//! | `/resume` | `handleResume` | `/resume use <id>` (and `/resume <id>`) persist a session for the scope |
//! | `/timeout` | `handleTimeout` | per-scope idle timeout in `sessions.json` |
//! | `/ws`, `/work` | `handleWs` | named workspace aliases through [`crate::WorkspaceStore`] |
//!
//! Everything user-visible is a text reply, routed by `run.rs` through the
//! topic-aware [`crate::presentation::reply`] helpers. Commands never call the network:
//! `all group` needs the chat-list API the port does not have, `/doctor`'s
//! agent echo probe is not ported, and process control (`/exit`) belongs to
//! the CLI. Those cases return explicit guidance instead of pretending to
//! succeed.
//!
//! # Gating
//!
//! The TypeScript dispatcher marks `/account`, `/config`, `/ps`, `/exit`,
//! `/reconnect`, `/doctor`, `/cd`, `/ws`, `/invite`, `/remove` and `/meeting`
//! as admin commands. The handlers that stayed in `run.rs` keep their own
//! gates; this module gates its admin-only commands (including `/cd`) with the
//! same
//! [`crate::chat::owner::can_run_admin_command`] check used by `/meeting` and
//! `/config set` (configured admins, the legacy allowed-users fallback while
//! the admin list is empty, and the runtime app owner). `/timeout` is open to
//! everyone for the current scope and admin-only when it targets an explicit
//! `comment:<hash>` scope, exactly like the TS handler.

pub(crate) mod admin_gate;
pub mod agent;
pub mod coding;
pub mod common;
pub(crate) mod help;
pub mod ops;
pub mod registry;
pub mod router;
pub mod session;
pub mod settings;
pub mod workspace;

pub use common::*;
pub(crate) use common::{COMMAND_TIMEOUT, DIFF_LIMIT, OUTPUT_LIMIT, truncate_output};

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use crate::config::{Access, ProviderId};
use larkline_contract::model::ScopeSettings;
use larkline_contract::model::project::validate_project_name;
use larkline_kernel::domain::message::{ChatType, InboundMessage, MessageSenderType};

use crate::chat::{CoreRuntime, message_sender_id, profile_default_workspace, scope_key};
use larkline_kernel::domain::capabilities::{
    format_options, normalize_selection_value, resolve_selection_with_fallback, validate_selection,
};

/// Effective run permissions for one scope: profile policy plus the
/// persisted scope override, clamped by the profile's `maxAccess`.
pub(crate) async fn run_permissions_for_scope(
    bridge: &CoreRuntime,
    scope: &str,
    profile: &crate::config::ProfileConfig,
) -> larkline_kernel::domain::permission::RunPermissions {
    let mode = bridge
        .scope_settings_store()
        .get(scope)
        .await
        .ok()
        .flatten()
        .and_then(|settings| settings.permission_mode);
    larkline_kernel::domain::permission::RunPermissions::from_profile(profile)
        .with_default_access(mode)
}

/// Run permissions for a task/subagent spawned from a chat scope. Persisted
/// plan mode forces read-only permissions just like interactive runs.
pub(crate) async fn task_run_permissions(
    bridge: &CoreRuntime,
    scope: &str,
    profile: &crate::config::ProfileConfig,
) -> larkline_kernel::domain::permission::RunPermissions {
    let mut permissions = run_permissions_for_scope(bridge, scope, profile).await;
    let plan_mode = bridge
        .resolve_effective_settings(scope, false)
        .await
        .plan_mode
        || bridge.plan_mode_enabled(scope);
    if plan_mode {
        permissions = larkline_kernel::domain::permission::RunPermissions {
            default_access: larkline_kernel::domain::permission::AccessMode::ReadOnly,
            max_access: larkline_kernel::domain::permission::AccessMode::ReadOnly,
            claude_permission_mode: Some(
                larkline_kernel::domain::permission::ClaudePermissionMode::Plan,
            ),
        };
    }
    permissions
}

/// Key for the reply used for a denied admin command.
pub const ADMIN_DENIED_KEY: &str = "commands.common.admin_denied";

/// Key for the `/doc` reply.
pub const DOC_REPLY_KEY: &str = "commands.common.doc_reply";

/// Key for the reply after `/resume use <id>` applied a session.
pub const RESUME_APPLIED_KEY: &str = "commands.common.resume_applied";

/// Key for the `/timeout` usage note appended to display-mode replies.
pub const TIMEOUT_USAGE_KEY: &str = "commands.common.timeout_usage";

/// Key for `/invite` usage text.
pub const INVITE_USAGE_KEY: &str = "commands.common.invite_usage";

/// Key for `/remove` usage text.
pub const REMOVE_USAGE_KEY: &str = "commands.common.remove_usage";

/// Key for `/invite all group`: the port has no chat-list API.
pub const INVITE_ALL_GROUPS_UNAVAILABLE_KEY: &str = "commands.common.invite_all_groups_unavailable";

/// Key for `/account change` and form submissions the port cannot serve.
pub const ACCOUNT_CHANGE_GUIDANCE_KEY: &str = "commands.common.account_change_guidance";

/// Key for `/exit` when this command handler cannot stop the process.
pub const EXIT_UNAVAILABLE_KEY: &str = "commands.common.exit_unavailable";

/// Key for `/reconnect` when the embedding host did not inject connection control.
pub const RECONNECT_UNAVAILABLE_KEY: &str = "commands.common.reconnect_unavailable";

/// Guard against a copied separator in a user-supplied alias.
#[cfg(test)]
pub(crate) use workspace::{WORKSPACE_NAME_SEPARATOR, scoped_workspace_key};

/// A user-visible reply plus the bridge state mutation it caused.
///
/// `effect` is `None` for pure reads and for commands that can only return
/// guidance. The caller (`run.rs`) logs non-trivial effects; tests use them to
/// assert that a command really mutated live state instead of only replying.
#[derive(Debug, Clone)]
pub struct CommandOutcome {
    pub reply: String,
    pub effect: CommandEffect,
    pub card: Option<larkline_kernel::domain::card::RenderedCard>,
}

impl CommandOutcome {
    /// A reply with no state change.
    pub fn reply(reply: impl Into<String>) -> Self {
        Self {
            reply: reply.into(),
            effect: CommandEffect::None,
            card: None,
        }
    }

    /// A reply plus the state change it applied.
    pub fn applied(reply: impl Into<String>, effect: CommandEffect) -> Self {
        Self {
            reply: reply.into(),
            effect,
            card: None,
        }
    }

    /// An outcome where the command already sent its own user-visible output
    /// (for example the `/new` wizard card) and `run.rs` must not send a
    /// duplicate text reply.
    pub fn silent(effect: CommandEffect) -> Self {
        Self {
            reply: String::new(),
            effect,
            card: None,
        }
    }

    /// Whether the command produced no text that still needs to be sent.
    pub fn is_silent(&self) -> bool {
        self.reply.is_empty()
    }

    /// The text to send back to the chat (empty when the command already
    /// replied through a card or another side effect).
    pub fn with_card(mut self, card: larkline_kernel::domain::card::RenderedCard) -> Self {
        self.card = Some(card);
        self
    }

    pub fn into_reply(self) -> String {
        self.reply
    }
}

/// Live state changed by a command.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum CommandEffect {
    /// Read-only reply or deliberate guidance; nothing changed.
    #[default]
    None,
    /// `/resume use <id>` pinned a session for this scope.
    SessionResumed {
        scope: String,
        session_id: String,
        cwd: String,
    },
    /// `/clear` / `/reset` interrupted the live run and cleared the context
    /// while keeping scope settings, projects and timeout overrides.
    SessionReset { scope: String },
    /// `/new` created a new group chat and wrote its session settings.
    SessionCreated { scope: String, chat_id: String },
    /// No-argument `/new` sent the creation wizard card.
    SessionWizardOpened { scope: String, request_id: String },
    /// `/session project`, `/cd` or `/ws use` changed the scope location.
    SessionProjectChanged {
        scope: String,
        cwd: String,
        project_name: Option<String>,
    },
    /// `/session agent` switched the scope's agent and cleared its context.
    SessionAgentChanged { scope: String, agent: ProviderId },
    /// `/session model` changed the scope's model without clearing context.
    SessionModelChanged {
        scope: String,
        model: Option<String>,
    },
    /// `/session effort` changed the scope's effort without clearing context.
    SessionEffortChanged {
        scope: String,
        effort: Option<String>,
    },
    /// `/timeout …` wrote (`Some`) or cleared (`None`) an override.
    TimeoutOverride { scope: String, minutes: Option<u64> },
    /// `/ws use` moved a scope to another cwd and reset its session.
    WorkspaceCwd { scope: String, cwd: String },
    /// `/ws save` created/replaced a named alias.
    WorkspaceAliasSaved { name: String, cwd: String },
    /// `/ws remove` deleted a named alias.
    WorkspaceAliasRemoved { name: String },
    /// `/invite` or `/remove` rewrote the profile access lists.
    AccessLists {
        allowed_users: Vec<String>,
        allowed_chats: Vec<String>,
        admins: Vec<String>,
    },
    /// `/lang` changed the display language for one scope.
    LanguageChanged {
        scope: String,
        locale: larkline_i18n::DisplayLocale,
    },
    /// `/plan` toggled read-only planning mode for one scope.
    PlanModeChanged { scope: String, enabled: bool },
    /// `/fork` switched one scope to a provider-native forked session.
    SessionForked { scope: String, session_id: String },
    /// `/init confirm` wrote a project instruction file.
    ProjectInitialized { scope: String, path: String },
    /// `/rename` changed the local session title for a scope.
    SessionRenamed {
        scope: String,
        title: Option<String>,
    },
    /// `/delete` removed the local session binding for a scope.
    SessionDeleted { scope: String },
    /// `/permissions set ...` changed the scope access override.
    PermissionModeChanged {
        scope: String,
        mode: Option<larkline_kernel::domain::permission::AccessMode>,
    },
    /// `/approvals <mode>` switched a provider-native session mode.
    ApprovalModeChanged { scope: String, mode: String },
}

/// Dispatch one command owned by this module.
///
/// Returns `None` for a command `run.rs` still handles inline, so unknown
/// slash text keeps falling through to the agent.
pub async fn handle(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    command: &str,
    args: &str,
) -> Option<CommandOutcome> {
    // `/work` is an alias for `/ws`; the usage text follows the spelling the
    // user actually sent.
    let invoked = command;
    let canonical = canonical_command(command);
    if !is_owned_command(canonical) {
        return None;
    }

    // Admin gate first, exactly like the TS dispatcher: a denied command gets
    // the generic reply and never reaches its handler. `/timeout` is not in
    // this set because only its explicit-scope form is admin-only.
    if is_admin_command(canonical)
        && !bridge
            .can_run_admin_command(message_sender_id(message))
            .await
    {
        tracing::info!(command = canonical, "admin-deny");
        let scope = scope_key(message);
        let locale = bridge.localizer_for_scope(&scope).await;
        return Some(CommandOutcome::reply(locale.t(ADMIN_DENIED_KEY, &[])));
    }

    let outcome = match canonical {
        "/account" => settings::account::handle_account(bridge, message, args).await,
        "/agent" => agent::handle_agent(bridge, message, args).await,
        "/cd" => workspace::cd::handle_cd(bridge, message, args).await,
        "/doc" => {
            let scope = scope_key(message);
            let locale = bridge.localizer_for_scope(&scope).await;
            CommandOutcome::reply(locale.t(DOC_REPLY_KEY, &[]))
        }
        "/doctor" => ops::doctor::handle_doctor(bridge, message, args).await,
        "/exit" => ops::exit::handle_exit(bridge, message, args).await,
        "/invite" => settings::invite::handle_invite(bridge, message, args).await,
        "/clear" => session::clear::handle_clear(bridge, message).await,
        "/new" => session::new::handle_new_session_command(bridge, message, args).await,
        "/ps" => ops::ps::handle_ps(bridge, message).await,
        "/reconnect" => ops::reconnect::handle_reconnect(bridge, message, args).await,
        "/remove" => settings::remove::handle_remove(bridge, message, args).await,
        "/resume" => session::resume::handle_resume(bridge, message, args).await,
        "/sessions" => session::resume::handle_sessions(bridge, message).await,
        "/continue" => session::resume::handle_continue(bridge, message).await,
        "/rename" => session::rename::handle_rename(bridge, message, args).await,
        "/delete" => session::delete::handle_delete(bridge, message, args).await,
        "/session" => session::handle_session(bridge, message, args).await,
        "/timeout" => session::timeout::handle_timeout(bridge, message, args).await,
        "/lang" => settings::language::handle(bridge, message, args).await,
        "/ws" => workspace::handle_ws(bridge, message, invoked, args).await,
        "/task" => {
            let task_args = if invoked == "/tasks" && args.trim().is_empty() {
                "list"
            } else {
                args
            };
            coding::task::handle_task(bridge, message, task_args).await
        }
        "/review" => coding::review::handle_review(bridge, message, args).await,
        "/security-review" => coding::review::handle_security_review(bridge, message, args).await,
        "/commit" => coding::commit::handle_commit(bridge, message, args).await,
        "/diff" => coding::diff::handle_diff(bridge, message).await,
        "/project" => coding::project::handle_project(bridge, message).await,
        "/test" | "/build" | "/lint" => {
            coding::checks::handle_tool_command(bridge, message, canonical.trim_start_matches('/'))
                .await
        }
        "/pr" => coding::pr::handle_pr(bridge, message, args).await,
        "/ci" => coding::ci::handle_ci(bridge, message).await,
        "/model" => session::model::handle_model(bridge, message, args).await,
        "/effort" => session::effort::handle_effort(bridge, message, args).await,
        "/context" => session::context::handle_context(bridge, message).await,
        "/usage" => session::usage::handle_usage(bridge, message).await,
        "/compact" => session::compact::handle_compact(bridge, message, args).await,
        "/permissions" => agent::permissions::handle_permissions(bridge, message, args).await,
        "/approvals" => agent::permissions::handle_approvals(bridge, message, args).await,
        "/mcp" => agent::mcp::handle_mcp(bridge, message, args).await,
        "/skills" => agent::skills::handle_skills(bridge, message, args).await,
        "/memory" => agent::memory::handle_memory(bridge, message, args).await,
        "/agents" => agent::agents::handle_agents(bridge, message, args).await,
        "/providers" => agent::providers::handle_providers(bridge, message, args).await,
        "/commands" => agent::commands::handle_commands(bridge, message, args).await,
        "/tools" => agent::commands::handle_tools(bridge, message).await,
        "/native" => agent::commands::handle_native(bridge, message, args).await,
        "/init" => coding::init::handle_init(bridge, message, args).await,
        "/export" => session::export::handle_export(bridge, message, args).await,
        "/plan" => session::plan::handle_plan(bridge, message, args).await,
        "/fork" => session::fork::handle_fork(bridge, message).await,
        "/undo" => session::undo::handle_native_rollback(bridge, message, "undo", args).await,
        "/redo" => session::undo::handle_native_rollback(bridge, message, "redo", args).await,
        "/rewind" => session::undo::handle_native_rollback(bridge, message, "rewind", args).await,
        _ => return None,
    };
    Some(outcome)
}

/// Feishu standard-icon token for a slash command result card.
///
/// Tokens come from the official Feishu icon library and are rendered through
/// the card header's `icon` field, never as emoji inside localized text.
pub(crate) fn command_card_icon_token(command: &str) -> &'static str {
    match command {
        "/undo" => "undo_outlined",
        _ => "command_outlined",
    }
}

/// Locale key for the card title of a slash command result card. This is
/// only used for the card preview/summary; command output remains in the
/// body.
pub(crate) fn command_card_title_key(command: &str) -> &'static str {
    registry::card_title_key(command)
}

// ---------------------------------------------------------------------------
// Scope settings helpers shared by /cd, /ws, /session and /clear
// ---------------------------------------------------------------------------

/// Read-modify-write one scope's persisted settings, preserving every field
/// the caller does not explicitly change. On a save error the in-memory entry
/// is restored to its previous value so a failed write never leaves a partial
/// settings change visible.
async fn update_scope_settings(
    bridge: &CoreRuntime,
    scope: &str,
    edit: impl FnOnce(&mut ScopeSettings),
) -> Result<(), String> {
    let store = bridge.scope_settings_store();
    let locale = bridge.localizer_for_scope(scope).await;
    let previous = match store.get(scope).await {
        Ok(value) => value,
        Err(err) => {
            return Err(larkline_i18n::tr!(
                locale,
                "commands.common.save_session_settings_failed",
                err = err
            ));
        }
    };
    let mut entry = previous.clone().unwrap_or_default();
    edit(&mut entry);
    if let Err(err) = store.set(scope, entry).await {
        let _ = match previous {
            Some(prev) => store.set(scope, prev).await,
            None => store.remove(scope).await.map(|_| ()),
        };
        return Err(larkline_i18n::tr!(
            locale,
            "commands.common.save_session_settings_failed",
            err = err
        ));
    }
    Ok(())
}

async fn restore_scope_settings(
    bridge: &CoreRuntime,
    scope: &str,
    previous: Option<ScopeSettings>,
) {
    let store = bridge.scope_settings_store();
    let result = match previous {
        Some(prev) => store.set(scope, prev).await,
        None => store.remove(scope).await.map(|_| ()),
    };
    if let Err(err) = result {
        tracing::warn!(
            scope,
            error = %err,
            "cannot persist rolled-back scope settings; in-memory state restored"
        );
    }
}

async fn restore_workspace_cwd(bridge: &CoreRuntime, scope: &str, previous: Option<String>) {
    let store = bridge.workspace_store();
    let result = match previous {
        Some(cwd) => store.set(scope, &cwd).await,
        None => store.clear(scope).await.map(|_| ()),
    };
    if let Err(err) = result {
        tracing::warn!(
            scope,
            error = %err,
            "cannot persist rolled-back workspace cwd; in-memory state restored"
        );
    }
}

async fn restore_named_alias(bridge: &CoreRuntime, key: &str, previous: Option<String>) {
    let store = bridge.workspace_store();
    let result = match previous {
        Some(cwd) => store.save_named(key, &cwd).await,
        None => store.remove_named(key).await.map(|_| ()),
    };
    if let Err(err) = result {
        tracing::warn!(
            key,
            error = %err,
            "cannot persist rolled-back workspace alias; in-memory state restored"
        );
    }
}

async fn restore_project(
    bridge: &CoreRuntime,
    name: &str,
    previous: Option<larkline_contract::model::ProjectEntry>,
) {
    let store = bridge.projects_store();
    let result = match previous {
        Some(entry) => store
            .upsert(&entry.name, &entry.path, &entry.realpath, entry.updated_at)
            .await
            .map(|_| ()),
        None => store.remove(name).await.map(|_| ()),
    };
    if let Err(err) = result {
        tracing::warn!(
            name,
            error = %err,
            "cannot persist rolled-back project entry; in-memory state restored"
        );
    }
}

/// Persist a scope location to both `ScopeSettings` and the legacy
/// `WorkspaceStore` so older state readers and the effective resolver agree.
/// If the second write fails, the first store is compensated (both in memory
/// and on disk when the path is writable) before returning the error.
async fn apply_scope_location(
    bridge: &CoreRuntime,
    scope: &str,
    canonical: &Path,
    project_name: Option<String>,
) -> Result<(), String> {
    let previous_settings = bridge
        .scope_settings_store()
        .get(scope)
        .await
        .ok()
        .flatten();
    let previous_workspace = bridge.workspace_store().cwd_for(scope).await;
    let cwd_text = canonical.to_string_lossy().to_string();
    update_scope_settings(bridge, scope, |settings| {
        settings.cwd = Some(cwd_text.clone());
        settings.project_name = project_name;
    })
    .await?;
    let workspace_saved = bridge.workspace_store().set(scope, &cwd_text).await;
    if let Err(err) = workspace_saved {
        restore_scope_settings(bridge, scope, previous_settings).await;
        restore_workspace_cwd(bridge, scope, previous_workspace).await;
        let locale = bridge.localizer_for_scope(scope).await;
        return Err(larkline_i18n::tr!(
            locale,
            "commands.common.save_workspace_failed",
            err = err
        ));
    }
    Ok(())
}

fn short_session_id(id: &str) -> String {
    let short: String = id.chars().take(8).collect();
    format!("{short}…")
}

/// Human-readable shared-runtime state for `/status` / `/doctor`.
pub(crate) fn runtime_status_label(
    locale: larkline_i18n::Localizer,
    started: Option<bool>,
) -> String {
    match started {
        Some(true) => locale.t("commands.common.runtime_started", &[]),
        Some(false) => locale.t("commands.common.runtime_not_started", &[]),
        None => locale.t("commands.common.runtime_not_applicable", &[]),
    }
}

/// Render cached config options (`id=current`) for `/status` / `/doctor`.
pub(crate) fn config_options_label(
    locale: larkline_i18n::Localizer,
    snapshot: &larkline_contract::ports::agent::AgentRuntimeSnapshot,
) -> String {
    if snapshot.config_options.is_empty() {
        return locale.t("commands.common.not_cached", &[]);
    }
    snapshot
        .config_options
        .iter()
        .map(|option| format!("{}={}", option.id, option.current.as_deref().unwrap_or("?")))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Render the runtime's current model/effort selection for status replies.
pub(crate) fn runtime_config_label(
    locale: larkline_i18n::Localizer,
    snapshot: &larkline_contract::ports::agent::AgentRuntimeSnapshot,
) -> String {
    let mut parts = Vec::new();
    if let Some(model) = snapshot.current_model.as_deref() {
        parts.push(format!("model={model}"));
    }
    if let Some(effort) = snapshot.current_effort.as_deref() {
        parts.push(format!("effort={effort}"));
    }
    if parts.is_empty() {
        locale.t("commands.common.not_cached", &[])
    } else {
        parts.join(", ")
    }
}

pub(crate) fn short_path_label(path: &Path, max_chars: usize) -> String {
    larkline_kernel::domain::text::truncate_chars(&path.to_string_lossy(), max_chars)
}

async fn context_status(bridge: &CoreRuntime, scope: &str, agent: ProviderId, cwd: &str) -> String {
    let locale = bridge.localizer_for_scope(scope).await;
    let Ok(Some(entry)) = bridge.sessions.raw(scope).await else {
        return locale.t("commands.common.none", &[]);
    };
    let Some(id) = entry.session_id.as_deref() else {
        return locale.t("commands.common.none", &[]);
    };
    let short = short_session_id(id);
    if entry.agent_id == Some(agent) && entry.cwd.as_deref() == Some(cwd) {
        larkline_i18n::tr!(locale, "commands.common.session_resumable", short = short)
    } else {
        larkline_i18n::tr!(
            locale,
            "commands.common.session_saved_mismatch",
            short = short
        )
    }
}

// ---------------------------------------------------------------------------
// /cd and /clear
// ---------------------------------------------------------------------------

pub use agent::{
    AGENT_USAGE_KEY, AgentCommand, agent_kind_label, agent_transport,
    agent_transport_is_configured, agent_usage_text, available_providers_text, parse_agent,
    parse_provider_id, parse_session_agent, provider_display_name, resolve_provider_for_profile,
};
pub(crate) use coding::checks::detect_tool_command;
pub use ops::exit::parse_exit_target;
pub use ops::reconnect::parse_reconnect;
pub use router::{canonical_command, is_admin_command, is_owned_command, preserves_pending};
pub use session::new::new_chat_alias_args;
#[cfg(test)]
pub(crate) use session::resume::build_resume_page_filtered;
pub(crate) use session::resume::handle_resume_card_action;
pub use session::resume::{ResumeCommand, normalize_session_id, parse_resume};
pub use session::timeout::{TimeoutRequest, global_idle_timeout_minutes, parse_timeout};
pub use session::{SESSION_USAGE, SessionCommand, parse_session};
pub use settings::access::{
    AccessKind, CommandTarget, InviteCommand, RemoveCommand, access_remove_reply,
    access_targets_reply, dedupe, kind_from_tokens, kind_name, lower_tokens, normalize_target_id,
    parse_invite, parse_remove,
};
pub use settings::account::mask_app_id;
pub use settings::account::{AccountCommand, parse_account};
pub use settings::config::{CONFIG_USAGE_KEY, PreferenceEdit, parse_config_set};
pub use workspace::{WsCommand, parse_ws};

#[cfg(test)]
mod tests;
