//! In-chat commands that the Rust bridge previously did not implement.
//!
//! This module is a port of the handlers in `src/commands/index.ts` that need
//! the command dispatcher (admin gating / session resets), plus the commands
//! that were missing from the original port. `/pwd`, `/status`, `/config`,
//! `/stop`, `/meeting` and `/help` stay in [`crate::run`].
//!
//! | command | TypeScript handler | Rust behaviour |
//! | --- | --- | --- |
//! | `/account` | `handleAccount` | current app/profile; credential changes are guidance only (no CardKit form) |
//! | `/cd` | `handleCd` | admin-only; expands `~`, interrupts the live run, resets the scope session |
//! | `/doc` | `handleDoc` | exact TS reply |
//! | `/doctor` | `handleDoctor` | in-process self-check summary; no agent echo probe |
//! | `/exit` | `handleExit` | CLI guidance (`larkline kill` / `larkline stop`); never fakes a shutdown |
//! | `/invite` | `handleInvite` | access-list mutation under the config lock; `all group` is guidance only |
//! | `/ps` | `handlePs` | live run scopes and queued batches from bridge state |
//! | `/clear`, `/reset` | `handleNew` | interrupts the live run, bumps the scope session generation, clears the context while keeping settings |
//! | `/new` | `handleNewChat` | opens the session-creation wizard or creates a group from arguments; `/new chat` is a compatibility alias |
//! | `/session` | — | shows or changes the scope's effective project/agent/model/effort |
//! | `/reconnect` | `handleReconnect` | guidance (the SDK exposes no reconnect handle) |
//! | `/remove` | `handleRemove` | access-list mutation under the config lock |
//! | `/resume` | `handleResume` | `/resume use <id>` (and `/resume <id>`) persist a session for the scope |
//! | `/timeout` | `handleTimeout` | per-scope idle timeout in `sessions.json` |
//! | `/ws`, `/work` | `handleWs` | named workspace aliases through [`larkline_core::WorkspaceStore`] |
//!
//! Everything user-visible is a text reply, routed by `run.rs` through the
//! topic-aware [`larkline_lark::reply`] helpers. Commands never call the network:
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
//! [`larkline_lark::owner::can_run_admin_command`] check used by `/meeting` and
//! `/config set` (configured admins, the legacy allowed-users fallback while
//! the admin list is empty, and the runtime app owner). `/timeout` is open to
//! everyone for the current scope and admin-only when it targets an explicit
//! `comment:<hash>` scope, exactly like the TS handler.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use lark_channel::message::{MessageChatType, MessageSenderType, NormalizedMessage};
use larkline_core::config::{Access, AgentKind, ProfileConfig, SecretInput, TenantBrand};
use larkline_core::{Keystore, ScopeSettings, store, validate_project_name};

use crate::new_session::{NewSessionContext, NewSessionRequest, parse_new_session_args};
use crate::run::{
    Bridge, message_sender_id, profile_default_workspace, scope_key, validate_cd_target,
};
use larkline_agent::agent_settings::{
    format_options, normalize_selection_value, resolve_selection_with_fallback, validate_selection,
};

/// Reply used for a denied admin command (same text as
/// `src/commands/index.ts` and [`crate::meeting::MEETING_DENIED_REPLY`]).
pub const ADMIN_DENIED_REPLY: &str = "❌ 此命令仅管理员可用。";

/// `/doc` reply, copied verbatim from the TypeScript handler.
pub const DOC_REPLY: &str =
    "云文档评论现在不需要绑定工作区；在支持的文档评论里 @bot 即可触发回复。";

/// Reply after `/resume use <id>` applied a session (TS `RESUME_APPLIED_REPLY`).
pub const RESUME_APPLIED_REPLY: &str = "已完成，请继续发送下一条消息。";

/// Reply for `/timeout` display mode, copied from the TS handler with the
/// note updated for the new command semantics: `/clear` keeps the override.
const TIMEOUT_USAGE: &str = "\n\n用法:\n\
- `/timeout 15` 当前 session 设 15 分钟\n\
- `/timeout off` 当前 session 关闭探活\n\
- `/timeout default` 清除 session 覆盖,回退全局\n\
- `/timeout comment:<scopeHash> 15` 管理员设置 comment scope\n\
\n\
_注:`/clear` 清空上下文时会保留当前 session 的探活覆盖_";

const INVITE_USAGE: &str = "用法：\n\
• `/invite user @某人` — 加入允许私聊\n\
• `/invite admin @某人` — 加入管理员\n\
• `/invite group` — 把当前群加入响应群名单\n\
• `/invite all group` — 把 bot 所在的所有群一键加入";

const REMOVE_USAGE: &str = "用法：\n\
• `/remove user @某人` — 移出用户白名单\n\
• `/remove admin @某人` — 移出管理员\n\
• `/remove group` — 把当前群移出响应群名单";

/// Reply for `/invite all group`: the port has no chat-list API.
const INVITE_ALL_GROUPS_UNAVAILABLE: &str = "⚠️ 本构建没有移植「列出 bot 所在群」的接口（`im/v1/chats`），无法一键加入所有群。\n\
请在每个群里发送 `/invite group`，或在工作机上把这些群 id 加到 `config.json` 的 \
`access.allowedChats`。";

/// Reply for `/account change` and the form submits the port cannot serve.
const ACCOUNT_CHANGE_GUIDANCE: &str = "更换凭据需要走扫码/onboard 流程，本构建不支持在会话内修改凭据。\n\
请在工作机上执行：\n\
- `larkline onboard --name <新 profile>`（扫码创建新应用）\n\
- `larkline profile use <新 profile>`（切换并重启 bot）\n\
当前 profile 的凭据不会被聊天消息修改。";

/// `/exit` cannot stop this process from inside a command handler.
const EXIT_UNAVAILABLE: &str = "当前构建不能从聊天内关闭进程；请在工作机上执行 `larkline kill <id|#>`\
（先用 `larkline ps` 查看），或 `larkline stop` 停止托管服务。";

/// `/reconnect`: the SDK has no force-reconnect handle (see
/// [`crate::keepalive::KEEPALIVE_GAPS`]).
const RECONNECT_UNAVAILABLE: &str = "⚠️ 当前构建无法在进程内重连：`lark-channel` 0.6 没有暴露 WebSocket 重连接口，\
保活看门狗也未启动。\n\
请在工作机上执行 `larkline restart`（托管服务），或停止前台进程后重新运行 `larkline run`。";

/// Guard against a copied separator in a user-supplied alias.
const WORKSPACE_NAME_SEPARATOR: char = '\u{1f}';

/// A user-visible reply plus the bridge state mutation it caused.
///
/// `effect` is `None` for pure reads and for commands that can only return
/// guidance. The caller (`run.rs`) logs non-trivial effects; tests use them to
/// assert that a command really mutated live state instead of only replying.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutcome {
    pub reply: String,
    pub effect: CommandEffect,
}

impl CommandOutcome {
    /// A reply with no state change.
    pub fn reply(reply: impl Into<String>) -> Self {
        Self {
            reply: reply.into(),
            effect: CommandEffect::None,
        }
    }

    /// A reply plus the state change it applied.
    pub fn applied(reply: impl Into<String>, effect: CommandEffect) -> Self {
        Self {
            reply: reply.into(),
            effect,
        }
    }

    /// An outcome where the command already sent its own user-visible output
    /// (for example the `/new` wizard card) and `run.rs` must not send a
    /// duplicate text reply.
    pub fn silent(effect: CommandEffect) -> Self {
        Self {
            reply: String::new(),
            effect,
        }
    }

    /// Whether the command produced no text that still needs to be sent.
    pub fn is_silent(&self) -> bool {
        self.reply.is_empty()
    }

    /// The text to send back to the chat (empty when the command already
    /// replied through a card or another side effect).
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
    SessionAgentChanged { scope: String, agent: AgentKind },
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
}

/// Dispatch one command owned by this module.
///
/// Returns `None` for a command `run.rs` still handles inline, so unknown
/// slash text keeps falling through to the agent.
pub async fn handle(
    bridge: &Arc<Bridge>,
    message: &NormalizedMessage,
    command: &str,
    args: &str,
) -> Option<CommandOutcome> {
    // `/work` is an alias for `/ws`; the usage text follows the spelling the
    // user actually sent.
    let invoked = command;
    let canonical = match command {
        "/work" => "/ws",
        other => other,
    };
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
        return Some(CommandOutcome::reply(ADMIN_DENIED_REPLY));
    }

    let outcome = match canonical {
        "/account" => handle_account(bridge, args).await,
        "/cd" => handle_cd(bridge, message, args).await,
        "/doc" => CommandOutcome::reply(DOC_REPLY),
        "/doctor" => handle_doctor(bridge, message).await,
        "/exit" => handle_exit(args),
        "/invite" => handle_invite(bridge, message, args).await,
        "/clear" | "/reset" => handle_clear(bridge, message).await,
        "/new" => handle_new_session_command(bridge, message, args).await,
        "/ps" => handle_ps(bridge),
        "/reconnect" => handle_reconnect(args),
        "/remove" => handle_remove(bridge, message, args).await,
        "/resume" => handle_resume(bridge, message, args).await,
        "/session" => handle_session(bridge, message, args).await,
        "/timeout" => handle_timeout(bridge, message, args).await,
        "/ws" => handle_ws(bridge, message, invoked, args).await,
        _ => return None,
    };
    Some(outcome)
}

/// Commands this module dispatches.
fn is_owned_command(command: &str) -> bool {
    matches!(
        command,
        "/account"
            | "/cd"
            | "/clear"
            | "/doc"
            | "/doctor"
            | "/exit"
            | "/invite"
            | "/new"
            | "/ps"
            | "/reconnect"
            | "/remove"
            | "/reset"
            | "/resume"
            | "/session"
            | "/timeout"
            | "/ws"
    )
}

/// Whether the TypeScript dispatcher gates `command` as an admin command.
fn is_admin_command(command: &str) -> bool {
    matches!(
        command,
        "/account"
            | "/cd"
            | "/doctor"
            | "/exit"
            | "/invite"
            | "/ps"
            | "/reconnect"
            | "/remove"
            | "/ws"
    )
}

/// `/session` usage text.
const SESSION_USAGE: &str = "用法：`/session [show|project <名称|路径>|agent <claude|codex|opencode>|model <模型|default>|effort <思考强度|default>]`";

/// Migration hint for the legacy `/new chat` compatibility alias.
const NEW_CHAT_ALIAS_NOTE: &str =
    "提示：`/new chat` 已迁移为 `/new`（保留兼容别名），后续请直接使用 `/new`。";

// ---------------------------------------------------------------------------
// Scope settings helpers shared by /cd, /ws, /session and /clear
// ---------------------------------------------------------------------------

/// Read-modify-write one scope's persisted settings, preserving every field
/// the caller does not explicitly change. On a save error the in-memory entry
/// is restored to its previous value so a failed write never leaves a partial
/// settings change visible.
async fn update_scope_settings(
    bridge: &Bridge,
    scope: &str,
    edit: impl FnOnce(&mut ScopeSettings),
) -> Result<(), String> {
    let mut store = bridge.scope_settings_store().lock().await;
    let previous = store.get(scope).cloned();
    let mut entry = previous.clone().unwrap_or_default();
    edit(&mut entry);
    if let Err(err) = store.set(scope, entry) {
        let _ = match previous {
            Some(prev) => store.set(scope, prev),
            None => store.remove(scope).map(|_| ()),
        };
        return Err(format!("保存会话设置失败：{err}"));
    }
    Ok(())
}

async fn restore_scope_settings(bridge: &Bridge, scope: &str, previous: Option<ScopeSettings>) {
    let mut store = bridge.scope_settings_store().lock().await;
    let result = match previous {
        Some(prev) => store.set(scope, prev),
        None => store.remove(scope).map(|_| ()),
    };
    if let Err(err) = result {
        tracing::warn!(
            scope,
            error = %err,
            "cannot persist rolled-back scope settings; in-memory state restored"
        );
    }
}

async fn restore_workspace_cwd(bridge: &Bridge, scope: &str, previous: Option<String>) {
    let mut store = bridge.workspace_store().lock().await;
    let result = match previous {
        Some(cwd) => store.set(scope, &cwd),
        None => store.clear(scope).map(|_| ()),
    };
    if let Err(err) = result {
        tracing::warn!(
            scope,
            error = %err,
            "cannot persist rolled-back workspace cwd; in-memory state restored"
        );
    }
}

async fn restore_named_alias(bridge: &Bridge, key: &str, previous: Option<String>) {
    let mut store = bridge.workspace_store().lock().await;
    let result = match previous {
        Some(cwd) => store.save_named(key, &cwd),
        None => store.remove_named(key).map(|_| ()),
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
    bridge: &Bridge,
    name: &str,
    previous: Option<larkline_core::ProjectEntry>,
) {
    let mut store = bridge.projects_store().lock().await;
    let result = match previous {
        Some(entry) => store.upsert(&entry.name, &entry.path, &entry.realpath, entry.updated_at),
        None => store.remove(name).map(|_| ()),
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
    bridge: &Bridge,
    scope: &str,
    canonical: &Path,
    project_name: Option<String>,
) -> Result<(), String> {
    let previous_settings = bridge
        .scope_settings_store()
        .lock()
        .await
        .get(scope)
        .cloned();
    let previous_workspace = bridge
        .workspace_store()
        .lock()
        .await
        .entry(scope)
        .map(|entry| entry.cwd.clone());
    let cwd_text = canonical.to_string_lossy().to_string();
    update_scope_settings(bridge, scope, |settings| {
        settings.cwd = Some(cwd_text);
        settings.project_name = project_name;
    })
    .await?;
    let workspace_saved = bridge.workspace_store().lock().await.set(scope, canonical);
    if let Err(err) = workspace_saved {
        restore_scope_settings(bridge, scope, previous_settings).await;
        restore_workspace_cwd(bridge, scope, previous_workspace).await;
        return Err(format!("保存工作目录失败：{err}"));
    }
    Ok(())
}

fn short_session_id(id: &str) -> String {
    let short: String = id.chars().take(8).collect();
    format!("{short}…")
}

/// Human-readable shared-runtime state for `/status` / `/doctor`.
pub(crate) fn runtime_status_label(started: Option<bool>) -> &'static str {
    match started {
        Some(true) => "running",
        Some(false) => "未启动",
        None => "不适用（CLI 按次启动）",
    }
}

/// Render cached config options (`id=current`) for `/status` / `/doctor`.
pub(crate) fn config_options_label(
    snapshot: &larkline_agent::agent_registry::AgentRuntimeSnapshot,
) -> String {
    if snapshot.config_options.is_empty() {
        return "(未缓存)".to_string();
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
    snapshot: &larkline_agent::agent_registry::AgentRuntimeSnapshot,
) -> String {
    let mut parts = Vec::new();
    if let Some(model) = snapshot.current_model.as_deref() {
        parts.push(format!("model={model}"));
    }
    if let Some(effort) = snapshot.current_effort.as_deref() {
        parts.push(format!("effort={effort}"));
    }
    if parts.is_empty() {
        "(未缓存)".to_string()
    } else {
        parts.join(", ")
    }
}

pub(crate) fn short_path_label(path: &Path, max_chars: usize) -> String {
    larkline_agent::types::truncate_chars(&path.to_string_lossy(), max_chars)
}

async fn context_status(bridge: &Bridge, scope: &str, agent: AgentKind, cwd: &str) -> String {
    let sessions = bridge.sessions.lock().await;
    let Some(entry) = sessions.raw(scope) else {
        return "无".to_string();
    };
    let Some(id) = entry.session_id.as_deref() else {
        return "无".to_string();
    };
    let short = short_session_id(id);
    if entry.agent_id == Some(agent) && entry.cwd.as_deref() == Some(cwd) {
        format!("可恢复（{short}）")
    } else {
        format!("已保存但当前不匹配（{short}）")
    }
}

// ---------------------------------------------------------------------------
// /cd and /clear
// ---------------------------------------------------------------------------

/// `/cd <absolute|~/subpath>`: admin-gated cwd change that resets the session.
///
/// Port of the TS `handleCd`: validate first (never interrupt on a bad path),
/// interrupt the live run, persist the scope cwd to both stores, clear the
/// session, then reply with the TS text including "session 已重置".
async fn handle_cd(
    bridge: &Arc<Bridge>,
    message: &NormalizedMessage,
    args: &str,
) -> CommandOutcome {
    let scope = scope_key(message);
    let path = match validate_cd_target(args) {
        Ok(path) => path,
        Err(reply) => return CommandOutcome::reply(reply),
    };
    // Persist first: a failed settings/workspace write must not interrupt the
    // live run or clear the current context.
    if let Err(err) = apply_scope_location(bridge, &scope, &path, None).await {
        return CommandOutcome::reply(err);
    }
    bridge.interrupt_scope(&scope);
    // Bump before the reset so an old run finalizing in between cannot save its
    // session back under the new cwd.
    bridge.bump_scope_generation(&scope);
    let mut reply = format!("✓ 已切换 cwd 到 `{}`\n（session 已重置）", path.display());
    if let Err(err) = bridge.reset_scope_session(&scope).await {
        reply.push_str(&format!("\n⚠️ session 重置失败：{err}"));
    }
    CommandOutcome::applied(
        reply,
        CommandEffect::WorkspaceCwd {
            scope,
            cwd: path.display().to_string(),
        },
    )
}

/// `/clear` (and legacy `/reset`): interrupt the live run and clear the
/// scope's agent context while keeping scope settings, projects and timeout.
///
/// The run generation is bumped before the clear, so the finishing run cannot
/// save the session it just lost (`save_scope_session_if_current`).
async fn handle_clear(bridge: &Arc<Bridge>, message: &NormalizedMessage) -> CommandOutcome {
    let scope = scope_key(message);
    let was_running = bridge.interrupt_scope(&scope);
    match bridge.reset_scope_session(&scope).await {
        Ok(()) => CommandOutcome::applied(
            if was_running {
                "已中断当前任务并清空上下文，会话设置已保留。"
            } else {
                "已清空上下文，会话设置已保留。"
            },
            CommandEffect::SessionReset { scope },
        ),
        Err(err) => CommandOutcome::reply(format!("重置失败：{err}")),
    }
}

// ---------------------------------------------------------------------------
// /new
// ---------------------------------------------------------------------------

/// Rewrite the legacy `/new chat ...` alias to `/new ...` argument text.
///
/// Returns `None` when the first token is not exactly `chat` (so a group name
/// such as `chatroom` is still parsed as a name).
pub fn new_chat_alias_args(args: &str) -> Option<&str> {
    let trimmed = args.trim_start();
    let rest = trimmed.strip_prefix("chat")?;
    if rest.is_empty() {
        Some("")
    } else if rest.starts_with(char::is_whitespace) {
        Some(rest.trim_start())
    } else {
        None
    }
}

fn with_new_chat_note(reply: impl Into<String>, aliased: bool) -> String {
    let reply = reply.into();
    if !aliased {
        return reply;
    }
    if reply.is_empty() {
        NEW_CHAT_ALIAS_NOTE.to_string()
    } else {
        format!("{reply}\n{NEW_CHAT_ALIAS_NOTE}")
    }
}

/// `/new [群名] [--project ...] [--agent ...] [--model ...] [--effort ...]`.
///
/// With no arguments this opens the Task 6 two-step wizard card (the wizard
/// sends the card itself, so the command outcome is silent). With arguments
/// it validates and creates the new group chat directly; `create_new_session`
/// sends the success reply to the source chat, so success is silent here too.
/// Legacy `/new chat ...` is rewritten before parsing and appends a migration
/// hint to the reply.
async fn handle_new_session_command(
    bridge: &Arc<Bridge>,
    message: &NormalizedMessage,
    args: &str,
) -> CommandOutcome {
    let aliased = new_chat_alias_args(args).is_some();
    let rewritten = new_chat_alias_args(args).unwrap_or(args.trim());
    let scope = scope_key(message);
    if rewritten.trim().is_empty() {
        let context = NewSessionContext::from_message(message);
        return match bridge.open_new_session_wizard(context).await {
            Ok(opened) => CommandOutcome::applied(
                with_new_chat_note("", aliased),
                CommandEffect::SessionWizardOpened {
                    scope,
                    request_id: opened.request_id,
                },
            ),
            Err(error) => CommandOutcome::reply(with_new_chat_note(error, aliased)),
        };
    }
    let parsed = match parse_new_session_args(rewritten) {
        Ok(parsed) => parsed,
        Err(error) => return CommandOutcome::reply(with_new_chat_note(error, aliased)),
    };
    let context = NewSessionContext::from_message(message);
    let request = NewSessionRequest::from_context(&context).with_args(parsed);
    match bridge.create_new_session(request).await {
        Ok(created) => CommandOutcome::applied(
            with_new_chat_note("", aliased),
            CommandEffect::SessionCreated {
                scope,
                chat_id: created.chat_id,
            },
        ),
        Err(error) => CommandOutcome::reply(with_new_chat_note(error, aliased)),
    }
}

// ---------------------------------------------------------------------------
// /session
// ---------------------------------------------------------------------------

/// Parsed `/session` subcommand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionCommand {
    Show,
    Project(String),
    Agent(String),
    Model(String),
    Effort(String),
    Usage,
}

/// Pure `/session` parser. Values (project names/paths, models) keep their
/// internal whitespace; missing values or unknown subcommands return `Usage`.
pub fn parse_session(args: &str) -> SessionCommand {
    let trimmed = args.trim();
    if trimmed.is_empty() {
        return SessionCommand::Show;
    }
    let (sub, rest) = match trimmed.find(char::is_whitespace) {
        Some(index) => (&trimmed[..index], trimmed[index..].trim()),
        None => (trimmed, ""),
    };
    match (sub, rest.is_empty()) {
        ("show", true) => SessionCommand::Show,
        ("show", false) => SessionCommand::Usage,
        ("project", false) => SessionCommand::Project(rest.to_string()),
        ("agent", false) => SessionCommand::Agent(rest.to_string()),
        ("model", false) => SessionCommand::Model(rest.to_string()),
        ("effort", false) => SessionCommand::Effort(rest.to_string()),
        _ => SessionCommand::Usage,
    }
}

/// Whether a handled command should keep the scope's pending queue.
///
/// `/session show|model|effort` (and usage) are read/non-interrupting
/// settings commands: they never reset context or stop the live run, so queued
/// messages stay queued. Boundary/location commands (`/clear`, `/cd`,
/// `/session project|agent`, `/ws use`, `/new`, ...) keep the existing
/// behavior and discard the scope's pending queue.
pub fn preserves_pending(command: &str, args: &str) -> bool {
    match command {
        "/session" => matches!(
            parse_session(args),
            SessionCommand::Show
                | SessionCommand::Model(_)
                | SessionCommand::Effort(_)
                | SessionCommand::Usage
        ),
        _ => false,
    }
}

/// Parse an agent id/name accepted by `/session agent`.
pub fn parse_session_agent(raw: &str) -> Option<AgentKind> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "claude" | "claude-code" | "claude code" => Some(AgentKind::Claude),
        "codex" => Some(AgentKind::Codex),
        "opencode" | "open-code" => Some(AgentKind::Opencode),
        _ => None,
    }
}

async fn handle_session(
    bridge: &Arc<Bridge>,
    message: &NormalizedMessage,
    args: &str,
) -> CommandOutcome {
    let parsed = parse_session(args);
    let modifying = !matches!(parsed, SessionCommand::Show | SessionCommand::Usage);
    if modifying
        && !bridge
            .can_run_admin_command(message_sender_id(message))
            .await
    {
        tracing::info!(command = "/session", "admin-deny");
        return CommandOutcome::reply(ADMIN_DENIED_REPLY);
    }
    let scope = scope_key(message);
    match parsed {
        SessionCommand::Show => handle_session_show(bridge, &scope).await,
        SessionCommand::Project(value) => handle_session_project(bridge, &scope, &value).await,
        SessionCommand::Agent(value) => handle_session_agent(bridge, &scope, &value).await,
        SessionCommand::Model(value) => handle_session_model(bridge, &scope, &value).await,
        SessionCommand::Effort(value) => handle_session_effort(bridge, &scope, &value).await,
        SessionCommand::Usage => CommandOutcome::reply(SESSION_USAGE),
    }
}

async fn handle_session_show(bridge: &Arc<Bridge>, scope: &str) -> CommandOutcome {
    let effective = bridge.resolve_effective_settings(scope, false).await;
    let cwd_text = effective.cwd.to_string_lossy().to_string();
    let context = context_status(bridge, scope, effective.agent, &cwd_text).await;
    let profile = bridge.live_profile();
    let default_agent = profile.default_agent();
    let enabled_agents = profile
        .enabled_agents()
        .iter()
        .map(|agent| agent.display_name())
        .collect::<Vec<_>>()
        .join(", ");
    let session_id = {
        let sessions = bridge.sessions.lock().await;
        sessions
            .raw(scope)
            .filter(|entry| {
                entry.agent_id == Some(effective.agent)
                    && entry.cwd.as_deref() == Some(cwd_text.as_str())
            })
            .and_then(|entry| entry.session_id.clone())
    };
    let capabilities = bridge
        .agent_registry()
        .capabilities(effective.agent, Some(effective.cwd.as_path()))
        .await;
    let snapshot = bridge.agent_registry().runtime_snapshot(
        effective.agent,
        Some(effective.cwd.as_path()),
        session_id.as_deref(),
    );
    let mut lines = vec![
        "📋 当前会话设置".to_string(),
        format!(
            "项目: {}",
            effective.project_name.as_deref().unwrap_or("(未设置)")
        ),
        format!("cwd: {}", effective.cwd.display()),
        format!(
            "agent: {} (`{}`)",
            effective.agent.display_name(),
            effective.agent.binary_name()
        ),
        format!(
            "model: {}",
            effective.model.as_deref().unwrap_or("跟随默认")
        ),
        format!(
            "effort: {}",
            effective.effort.as_deref().unwrap_or("跟随默认")
        ),
        format!("上下文: {context}"),
        format!(
            "runtime: {}",
            runtime_status_label(snapshot.runtime_started)
        ),
        format!("model 可选: {}", format_options(&capabilities.models)),
        format!("effort 可选: {}", format_options(&capabilities.efforts)),
        format!("config options: {}", config_options_label(&snapshot)),
        format!(
            "机器人默认: agent {} / model {} / effort {}",
            default_agent.display_name(),
            profile.default_model().unwrap_or("跟随默认"),
            profile.default_effort().unwrap_or("跟随默认"),
        ),
        format!("可用 agents: {enabled_agents}"),
    ];
    for notice in &effective.notices {
        lines.push(format!("提示：{notice}"));
    }
    CommandOutcome::reply(lines.join("\n"))
}

async fn handle_session_project(bridge: &Arc<Bridge>, scope: &str, input: &str) -> CommandOutcome {
    let input = input.trim();
    if input.is_empty() {
        return CommandOutcome::reply(SESSION_USAGE);
    }
    let saved = bridge.projects_store().lock().await.get(input).cloned();
    let (canonical, project_name) = match saved {
        Some(entry) => match validate_cd_target(&entry.realpath) {
            Ok(path) => (path, Some(entry.name)),
            Err(error) => {
                return CommandOutcome::reply(format!("项目 `{}` 路径不可用：{error}", entry.name));
            }
        },
        None => match validate_cd_target(input) {
            Ok(path) => {
                let cwd_text = path.to_string_lossy().to_string();
                let matching_name = bridge
                    .projects_store()
                    .lock()
                    .await
                    .list()
                    .iter()
                    .find(|entry| entry.realpath == cwd_text || entry.path == input)
                    .map(|entry| entry.name.clone());
                (path, matching_name)
            }
            Err(error) => return CommandOutcome::reply(error),
        },
    };
    // Persist before interrupting/resetting so a write failure preserves the
    // running task and old context.
    if let Err(err) = apply_scope_location(bridge, scope, &canonical, project_name.clone()).await {
        return CommandOutcome::reply(err);
    }
    bridge.interrupt_scope(scope);
    bridge.bump_scope_generation(scope);
    let mut reply = format!(
        "✓ 会话项目已切换：{} ({})\n（上下文已清空）",
        project_name.as_deref().unwrap_or("自定义路径"),
        canonical.display()
    );
    if let Err(err) = bridge.reset_scope_session(scope).await {
        reply.push_str(&format!("\n⚠️ session 重置失败：{err}"));
    }
    CommandOutcome::applied(
        reply,
        CommandEffect::SessionProjectChanged {
            scope: scope.to_string(),
            cwd: canonical.display().to_string(),
            project_name,
        },
    )
}

async fn handle_session_agent(bridge: &Arc<Bridge>, scope: &str, raw: &str) -> CommandOutcome {
    let Some(kind) = parse_session_agent(raw) else {
        return CommandOutcome::reply(format!(
            "未知 agent：`{raw}`。可选：claude、codex、opencode。\n{SESSION_USAGE}"
        ));
    };
    if let Err(error) = bridge.agent_registry().get(kind) {
        return CommandOutcome::reply(format!("{} 当前不可用：{error}", kind.display_name()));
    }
    let availability = bridge.agent_registry().availability(kind).await;
    if !availability.available {
        let reason = availability
            .reason
            .unwrap_or_else(|| "二进制不可用".to_string());
        return CommandOutcome::reply(format!("{} 当前不可用：{reason}", kind.display_name()));
    }
    let effective = bridge.resolve_effective_settings(scope, false).await;
    let capabilities = bridge
        .agent_registry()
        .capabilities(kind, Some(effective.cwd.as_path()))
        .await;
    let stored = bridge
        .scope_settings_store()
        .lock()
        .await
        .get(scope)
        .cloned()
        .unwrap_or_default();
    if !capabilities.available {
        let reason = capabilities
            .unavailable_reason
            .unwrap_or_else(|| "不可用".to_string());
        return CommandOutcome::reply(format!("{} 当前不可用：{reason}", kind.display_name()));
    }
    let fallback = resolve_selection_with_fallback(
        &capabilities,
        stored.model.as_deref(),
        stored.effort.as_deref(),
    );
    let mut notices = fallback.notices.clone();
    let profile_defaults = bridge.live_profile();
    if stored.model.is_none()
        && let Some(default_model) = profile_defaults.default_model()
        && !capabilities.has_model(default_model)
    {
        notices.push(format!(
            "机器人默认模型 `{default_model}` 对 {} 不可用，新会话将回落默认。",
            kind.display_name()
        ));
    }
    if stored.effort.is_none()
        && let Some(default_effort) = profile_defaults.default_effort()
        && !capabilities.has_effort(default_effort)
    {
        notices.push(format!(
            "机器人默认思考强度 `{default_effort}` 对 {} 不可用，新会话将回落默认。",
            kind.display_name()
        ));
    }
    // Persist the new selection before any destructive step: a settings write
    // failure leaves the old agent/context and live run untouched.
    let previous_settings = bridge
        .scope_settings_store()
        .lock()
        .await
        .get(scope)
        .cloned();
    if let Err(err) = update_scope_settings(bridge, scope, |settings| {
        settings.agent_id = Some(kind);
        settings.model = fallback.selection.model.clone();
        settings.effort = fallback.selection.effort.clone();
    })
    .await
    {
        return CommandOutcome::reply(err);
    }
    bridge.interrupt_scope(scope);
    if let Err(err) = bridge.reset_scope_session(scope).await {
        restore_scope_settings(bridge, scope, previous_settings).await;
        return CommandOutcome::reply(format!("重置失败：{err}"));
    }
    let mut reply = format!(
        "✓ 会话 agent 已切换为 {}（上下文已清空，下一次运行生效）",
        kind.display_name()
    );
    for notice in &notices {
        reply.push_str(&format!("\n提示：{notice}"));
    }
    CommandOutcome::applied(
        reply,
        CommandEffect::SessionAgentChanged {
            scope: scope.to_string(),
            agent: kind,
        },
    )
}

async fn best_effort_apply_opencode(
    bridge: &Arc<Bridge>,
    scope: &str,
    settings: &larkline_core::domain::settings::EffectiveSessionSettings,
    model: Option<&str>,
    effort: Option<&str>,
) {
    if settings.agent != AgentKind::Opencode {
        return;
    }
    let cwd_text = settings.cwd.to_string_lossy();
    let session_id = {
        let sessions = bridge.sessions.lock().await;
        sessions
            .raw(scope)
            .filter(|entry| {
                entry.agent_id == Some(settings.agent)
                    && entry.cwd.as_deref() == Some(cwd_text.as_ref())
            })
            .and_then(|entry| entry.session_id.clone())
    };
    let Some(session_id) = session_id else {
        return;
    };
    let adapter = match bridge.agent_registry().get(settings.agent) {
        Ok(adapter) => adapter,
        Err(error) => {
            tracing::warn!(
                error = %error,
                "cannot apply /session config to OpenCode session"
            );
            return;
        }
    };
    if let Err(error) = adapter
        .apply_session_config(&session_id, &settings.cwd, model, effort)
        .await
    {
        tracing::warn!(
            error = %error,
            "best-effort OpenCode apply_session_config failed; saved for next run"
        );
    }
}

async fn handle_session_model(bridge: &Arc<Bridge>, scope: &str, raw: &str) -> CommandOutcome {
    let effective = bridge.resolve_effective_settings(scope, false).await;
    let capabilities = bridge
        .agent_registry()
        .capabilities(effective.agent, Some(effective.cwd.as_path()))
        .await;
    let requested = normalize_selection_value(raw);
    let validated = match validate_selection(&capabilities, requested.as_deref(), None) {
        Ok(validated) => validated,
        Err(error) => return CommandOutcome::reply(format!("无法修改模型：{error}")),
    };
    if let Err(err) = update_scope_settings(bridge, scope, |settings| {
        settings.model = validated.model.clone();
    })
    .await
    {
        return CommandOutcome::reply(err);
    }
    let stored = bridge
        .scope_settings_store()
        .lock()
        .await
        .get(scope)
        .cloned()
        .unwrap_or_default();
    best_effort_apply_opencode(
        bridge,
        scope,
        &effective,
        stored.model.as_deref(),
        stored.effort.as_deref(),
    )
    .await;
    let label = validated.model.as_deref().unwrap_or("跟随默认");
    CommandOutcome::applied(
        format!("✓ 会话模型已更新为 `{label}`（下一次运行生效，未中断当前任务）"),
        CommandEffect::SessionModelChanged {
            scope: scope.to_string(),
            model: validated.model,
        },
    )
}

async fn handle_session_effort(bridge: &Arc<Bridge>, scope: &str, raw: &str) -> CommandOutcome {
    let effective = bridge.resolve_effective_settings(scope, false).await;
    let capabilities = bridge
        .agent_registry()
        .capabilities(effective.agent, Some(effective.cwd.as_path()))
        .await;
    let requested = normalize_selection_value(raw);
    let validated = match validate_selection(&capabilities, None, requested.as_deref()) {
        Ok(validated) => validated,
        Err(error) => return CommandOutcome::reply(format!("无法修改思考强度：{error}")),
    };
    if let Err(err) = update_scope_settings(bridge, scope, |settings| {
        settings.effort = validated.effort.clone();
    })
    .await
    {
        return CommandOutcome::reply(err);
    }
    let stored = bridge
        .scope_settings_store()
        .lock()
        .await
        .get(scope)
        .cloned()
        .unwrap_or_default();
    best_effort_apply_opencode(
        bridge,
        scope,
        &effective,
        stored.model.as_deref(),
        stored.effort.as_deref(),
    )
    .await;
    let label = validated.effort.as_deref().unwrap_or("跟随默认");
    CommandOutcome::applied(
        format!("✓ 会话思考强度已更新为 `{label}`（下一次运行生效，未中断当前任务）"),
        CommandEffect::SessionEffortChanged {
            scope: scope.to_string(),
            effort: validated.effort,
        },
    )
}

// ---------------------------------------------------------------------------
// /account
// ---------------------------------------------------------------------------

/// Parsed `/account` form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountCommand {
    Show,
    Change,
    Usage,
}

/// Pure `/account` parser. The TS handler is case-sensitive.
pub fn parse_account(args: &str) -> AccountCommand {
    match args.split_whitespace().next().unwrap_or_default() {
        "" => AccountCommand::Show,
        // `submit`/`cancel` only exist for the CardKit form, which this build
        // does not render; treat them as "change" so the caller sees honest
        // onboarding guidance rather than silence.
        "change" | "submit" | "cancel" => AccountCommand::Change,
        _ => AccountCommand::Usage,
    }
}

async fn handle_account(bridge: &Arc<Bridge>, args: &str) -> CommandOutcome {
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

async fn handle_doctor(bridge: &Arc<Bridge>, message: &NormalizedMessage) -> CommandOutcome {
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

fn secret_status(profile: &ProfileConfig) -> &'static str {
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

fn agent_kind_label(kind: AgentKind) -> &'static str {
    match kind {
        AgentKind::Claude => "claude",
        AgentKind::Codex => "codex",
        AgentKind::Opencode => "opencode",
    }
}

fn tenant_label(tenant: TenantBrand) -> &'static str {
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

fn handle_exit(args: &str) -> CommandOutcome {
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

fn handle_reconnect(args: &str) -> CommandOutcome {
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

fn handle_ps(bridge: &Arc<Bridge>) -> CommandOutcome {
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

fn lower_tokens(args: &str) -> Vec<String> {
    args.split_whitespace()
        .map(|token| token.to_ascii_lowercase())
        .collect()
}

fn kind_from_tokens(tokens: &[String]) -> Option<AccessKind> {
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
fn mention_targets(message: &NormalizedMessage) -> Vec<CommandTarget> {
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
fn normalize_target_id(raw: &str) -> Option<String> {
    let id = raw.trim();
    if id.is_empty()
        || id.chars().count() > 128
        || id.chars().any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return None;
    }
    Some(id.to_string())
}

async fn handle_invite(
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

async fn invite_current_group(bridge: &Arc<Bridge>, message: &NormalizedMessage) -> CommandOutcome {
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

async fn invite_targets(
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

async fn handle_remove(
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

async fn remove_current_group(bridge: &Arc<Bridge>, message: &NormalizedMessage) -> CommandOutcome {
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

async fn remove_targets(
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

fn access_targets_reply(label: &str, added: &[String], already: &[String]) -> String {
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

fn access_remove_reply(label: &str, removed: &[String], not_there: &[String]) -> String {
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

fn kind_name(kind: AccessKind) -> &'static str {
    match kind {
        AccessKind::User => "user",
        AccessKind::Admin => "admin",
        AccessKind::Group => "group",
    }
}

fn dedupe(list: &[String]) -> Vec<String> {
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
fn mutate_access(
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

fn access_effect(bridge: &Bridge) -> CommandEffect {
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

async fn handle_resume(
    bridge: &Arc<Bridge>,
    message: &NormalizedMessage,
    args: &str,
) -> CommandOutcome {
    match parse_resume(args) {
        ResumeCommand::Use { session_id } => apply_resume(bridge, message, &session_id).await,
        ResumeCommand::List { limit } => list_resume(bridge, message, limit).await,
    }
}

async fn apply_resume(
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

async fn list_resume(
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

fn sanitize_session_title(title: &str) -> String {
    let collapsed = title.split_whitespace().collect::<Vec<_>>().join(" ");
    larkline_agent::types::truncate_chars(&larkline_agent::acp::mask_emails(&collapsed), 80)
}

fn format_session_time(millis: i64) -> String {
    chrono::DateTime::from_timestamp_millis(millis)
        .map(|timestamp| {
            timestamp
                .with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_else(|| "时间未知".to_string())
}

fn normalize_session_id(raw: &str) -> Result<String, String> {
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

async fn handle_timeout(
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

fn global_idle_timeout_minutes(profile: &ProfileConfig) -> u64 {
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

async fn handle_ws(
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

async fn list_workspaces(bridge: &Arc<Bridge>, scope: &str, invoked: &str) -> CommandOutcome {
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

async fn save_workspace(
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

async fn use_workspace(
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

async fn remove_workspace(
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
fn scoped_alias_name<'a>(profile: &str, scope: &str, key: &'a str) -> Option<&'a str> {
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
fn scoped_alias_keys(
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

fn scoped_workspace_prefix(profile: &str, owner: Option<&str>, scope: &str) -> String {
    format!(
        "{profile}{WORKSPACE_NAME_SEPARATOR}{}{WORKSPACE_NAME_SEPARATOR}{scope}{WORKSPACE_NAME_SEPARATOR}",
        owner.unwrap_or("owner-unknown")
    )
}

fn scoped_workspace_key(profile: &str, owner: Option<&str>, scope: &str, name: &str) -> String {
    format!("{}{name}", scoped_workspace_prefix(profile, owner, scope))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;
    use std::time::Duration;

    use larkline_core::config::{Access, Preferences};
    use larkline_core::{AppPaths, ProfileConfig, RootConfig, SecretInput, TenantBrand};
    use larkline_lark::Channel;
    use serde_json::json;

    use super::*;

    fn admin_profile() -> ProfileConfig {
        ProfileConfig {
            access: Some(Access {
                admins: vec!["ou_admin".into()],
                ..Access::default()
            }),
            ..ProfileConfig::default()
        }
    }

    fn app_admin_profile(app_id: &str) -> ProfileConfig {
        let mut profile = ProfileConfig::new(
            AgentKind::Claude,
            app_id,
            SecretInput::Plain("secret".into()),
            TenantBrand::Feishu,
        );
        profile.access = Some(Access {
            admins: vec!["ou_admin".into()],
            ..Access::default()
        });
        profile
    }

    /// No admins, no app id: the admin gate fails closed without any network.
    fn plain_profile() -> ProfileConfig {
        ProfileConfig {
            access: Some(Access::default()),
            ..ProfileConfig::default()
        }
    }

    fn test_bridge(root: &Path, profile: ProfileConfig) -> Arc<Bridge> {
        let paths = AppPaths::resolve(root, "test").expect("app paths");
        let channel = Channel::new("cli_test_app", "secret", TenantBrand::Feishu);
        Arc::new(
            Bridge::new(
                channel,
                profile,
                root.join("nonexistent-agent"),
                root.join("workspace"),
                None,
                None,
                paths,
                None,
            )
            .expect("bridge"),
        )
    }

    fn fake_executable(path: &Path) {
        fs::write(path, "#!/bin/sh\nexit 0\n").expect("write fake executable");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o755))
                .expect("chmod fake executable");
        }
    }

    /// Replace a state file with a directory so the store's next atomic rename
    /// fails deterministically (the store is already loaded in memory).
    fn sabotage_store_file(path: &Path) {
        if path.is_dir() {
            fs::remove_dir_all(path).expect("remove sabotage dir");
        } else if path.exists() {
            fs::remove_file(path).expect("remove state file");
        }
        fs::create_dir_all(path).expect("create sabotage directory");
    }

    /// Write a root config so access-list edits have a profile to land in.
    fn seed_config(root: &Path, profile: &ProfileConfig) {
        let paths = AppPaths::resolve(root, "test").expect("app paths");
        let mut config = RootConfig {
            active_profile: "test".into(),
            ..RootConfig::default()
        };
        config.profiles.insert("test".into(), profile.clone());
        larkline_core::store::save_root(&paths.config_file, &config).expect("seed config");
    }

    fn persisted_access(root: &Path) -> Access {
        let paths = AppPaths::resolve(root, "test").expect("app paths");
        larkline_core::store::load_root(&paths.config_file)
            .expect("load config")
            .expect("config exists")
            .profile("test")
            .expect("profile")
            .access
            .clone()
            .expect("access")
    }

    fn message(chat_type: &str, chat_id: &str, sender: &str, text: &str) -> NormalizedMessage {
        serde_json::from_value(json!({
            "message_id": "om_test",
            "chat_id": chat_id,
            "chat_type": chat_type,
            "sender_id": sender,
            "sender": { "open_id": sender, "sender_type": "user" },
            "text": text,
        }))
        .expect("normalized message fixture")
    }

    fn group(text: &str) -> NormalizedMessage {
        message("group", "oc_1", "ou_admin", text)
    }

    fn p2p(text: &str) -> NormalizedMessage {
        message("p2p", "oc_1", "ou_admin", text)
    }

    fn with_mentions(
        mut message: NormalizedMessage,
        mentions: &[(&str, &str, bool)],
    ) -> NormalizedMessage {
        message.mentions = mentions
            .iter()
            .enumerate()
            .map(|(index, (id, name, is_bot))| {
                serde_json::from_value(json!({
                    "key": format!("@_user_{index}"),
                    "open_id": id,
                    "name": name,
                    "mentioned_type": if *is_bot { "bot" } else { "user" },
                }))
                .expect("mention fixture")
            })
            .collect();
        message
    }

    async fn dispatch(
        bridge: &Arc<Bridge>,
        message: &NormalizedMessage,
        text: &str,
    ) -> CommandOutcome {
        let command = text.split_whitespace().next().expect("command");
        let args = text.get(command.len()..).unwrap_or_default().trim();
        handle(bridge, message, command, args)
            .await
            .expect("command belongs to this module")
    }

    /// Every admin-only command answers with the shared denial reply.
    async fn assert_admin_denied(root: &Path, text: &str) {
        let bridge = test_bridge(root, plain_profile());
        let message = message("group", "oc_1", "ou_visitor", text);
        let outcome = dispatch(&bridge, &message, text).await;
        assert_eq!(outcome.reply, ADMIN_DENIED_REPLY);
        assert_eq!(outcome.effect, CommandEffect::None);
    }

    #[test]
    fn parsers_match_the_typescript_shapes() {
        assert_eq!(parse_account(""), AccountCommand::Show);
        assert_eq!(parse_account("change"), AccountCommand::Change);
        assert_eq!(parse_account("submit"), AccountCommand::Change);
        assert_eq!(parse_account("nope"), AccountCommand::Usage);

        assert_eq!(mask_app_id("short"), "short");
        assert_eq!(mask_app_id("cli_1234567890abcdef"), "cli_123456789****ef");

        assert_eq!(parse_ws(""), WsCommand::List);
        assert_eq!(parse_ws("list"), WsCommand::List);
        assert_eq!(
            parse_ws("save main work"),
            WsCommand::Save("main work".into())
        );
        assert_eq!(parse_ws("use main"), WsCommand::Use("main".into()));
        assert_eq!(parse_ws("rm main"), WsCommand::Remove("main".into()));
        assert_eq!(parse_ws("nope"), WsCommand::Usage);

        assert_eq!(parse_resume(""), ResumeCommand::List { limit: 5 });
        assert_eq!(parse_resume("3"), ResumeCommand::List { limit: 3 });
        assert_eq!(parse_resume("99"), ResumeCommand::List { limit: 5 });
        assert_eq!(
            parse_resume("use sess-1"),
            ResumeCommand::Use {
                session_id: "sess-1".into()
            }
        );
        assert_eq!(parse_resume("use"), ResumeCommand::List { limit: 5 });
        assert_eq!(
            parse_resume("sess-direct"),
            ResumeCommand::Use {
                session_id: "sess-direct".into()
            }
        );

        let current = parse_timeout("", "oc_1");
        assert_eq!(current.scope, "oc_1");
        assert_eq!(current.value, "");
        assert!(!current.targeted);
        let targeted = parse_timeout("COMMENT:AbC 15", "oc_1");
        assert_eq!(targeted.scope, "comment:abc");
        assert_eq!(targeted.value, "15");
        assert!(targeted.targeted);

        assert_eq!(
            parse_invite("all group", Vec::new()),
            InviteCommand::AllGroups
        );
        assert_eq!(parse_invite("group", Vec::new()), InviteCommand::Group);
        assert_eq!(parse_invite("", Vec::new()), InviteCommand::Usage);
        assert_eq!(
            parse_remove("remove user @x", Vec::new()),
            RemoveCommand::Targets {
                kind: AccessKind::User,
                targets: Vec::new()
            }
        );

        assert_eq!(parse_exit_target("  #2 ").as_deref(), Some("#2"));
        assert!(!parse_reconnect("").wait);
        assert!(parse_reconnect("--wait").wait);

        assert_eq!(parse_session(""), SessionCommand::Show);
        assert_eq!(parse_session("show"), SessionCommand::Show);
        assert_eq!(parse_session("show extra"), SessionCommand::Usage);
        assert_eq!(
            parse_session("project repo one"),
            SessionCommand::Project("repo one".into())
        );
        assert_eq!(
            parse_session("project /tmp/a b"),
            SessionCommand::Project("/tmp/a b".into())
        );
        assert_eq!(
            parse_session("agent codex"),
            SessionCommand::Agent("codex".into())
        );
        assert_eq!(
            parse_session("model claude-sonnet-5"),
            SessionCommand::Model("claude-sonnet-5".into())
        );
        assert_eq!(
            parse_session("effort default"),
            SessionCommand::Effort("default".into())
        );
        assert_eq!(parse_session("project"), SessionCommand::Usage);
        assert_eq!(parse_session("agent"), SessionCommand::Usage);
        assert_eq!(parse_session("nope"), SessionCommand::Usage);
        assert_eq!(parse_session_agent("claude"), Some(AgentKind::Claude));
        assert_eq!(parse_session_agent("CODEX"), Some(AgentKind::Codex));
        assert_eq!(parse_session_agent("opencode"), Some(AgentKind::Opencode));
        assert_eq!(parse_session_agent("bogus"), None);

        assert_eq!(new_chat_alias_args("chat"), Some(""));
        assert_eq!(new_chat_alias_args("chat my group"), Some("my group"));
        assert_eq!(
            new_chat_alias_args("chat --project /tmp/x"),
            Some("--project /tmp/x")
        );
        assert_eq!(new_chat_alias_args("chatroom"), None);
        assert_eq!(new_chat_alias_args("my group"), None);

        assert!(preserves_pending("/session", ""));
        assert!(preserves_pending("/session", "show"));
        assert!(preserves_pending("/session", "model claude-sonnet-5"));
        assert!(preserves_pending("/session", "effort high"));
        assert!(!preserves_pending("/session", "project repo"));
        assert!(!preserves_pending("/session", "agent codex"));
        assert!(!preserves_pending("/clear", ""));
        assert!(!preserves_pending("/cd", "/tmp"));
        assert!(!preserves_pending("/ws", "use main"));
    }

    #[tokio::test]
    async fn account_shows_the_app_and_guides_credential_changes() {
        let root = tempfile::tempdir().unwrap();
        let bridge = test_bridge(root.path(), app_admin_profile("cli_1234567890abcdef"));
        let message = group("/account");

        let outcome = dispatch(&bridge, &message, "/account").await;
        assert_eq!(outcome.effect, CommandEffect::None);
        assert!(outcome.reply.contains("当前应用"), "{}", outcome.reply);
        assert!(
            outcome.reply.contains("cli_123456789****ef"),
            "{}",
            outcome.reply
        );
        assert!(outcome.reply.contains("profile: test"), "{}", outcome.reply);

        let change = dispatch(&bridge, &message, "/account change").await;
        assert!(change.reply.contains("onboard"), "{}", change.reply);
        assert!(
            change.reply.contains("不会被聊天消息修改"),
            "{}",
            change.reply
        );

        let cancel = dispatch(&bridge, &message, "/account cancel").await;
        assert_eq!(cancel.reply, ACCOUNT_CHANGE_GUIDANCE);

        let usage = dispatch(&bridge, &message, "/account nope").await;
        assert_eq!(usage.reply, "用法：`/account` 或 `/account change`");

        assert_admin_denied(root.path(), "/account").await;
    }

    #[tokio::test]
    async fn doc_returns_the_verbatim_typescript_reply_without_a_gate() {
        let root = tempfile::tempdir().unwrap();
        let bridge = test_bridge(root.path(), plain_profile());
        let message = message("group", "oc_1", "ou_visitor", "/doc anything");

        let outcome = dispatch(&bridge, &message, "/doc anything").await;
        assert_eq!(outcome.reply, DOC_REPLY);
        assert_eq!(
            outcome.reply,
            "云文档评论现在不需要绑定工作区；在支持的文档评论里 @bot 即可触发回复。"
        );
        assert_eq!(outcome.effect, CommandEffect::None);
    }

    #[tokio::test]
    async fn doctor_summarizes_in_process_facts() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("workspace")).unwrap();
        let profile = app_admin_profile("cli_doctor");
        let bridge = test_bridge(root.path(), profile);
        let message = group("/doctor");

        let outcome = dispatch(&bridge, &message, "/doctor").await;
        let reply = &outcome.reply;
        assert!(reply.contains("self-check: ok"), "{reply}");
        assert!(reply.contains("profile: test"), "{reply}");
        assert!(reply.contains("agent: Claude Code (claude)"), "{reply}");
        assert!(reply.contains("app id: cli_doctor"), "{reply}");
        assert!(
            reply.contains("app secret: configured (plaintext)"),
            "{reply}"
        );
        assert!(reply.contains("keystore: missing"), "{reply}");
        assert!(reply.contains("(missing)"), "{reply}");
        assert!(
            reply.contains("workspace: ") && reply.contains("(ok)"),
            "{reply}"
        );
        assert!(reply.contains("workspace default: missing"), "{reply}");
        assert!(reply.contains("admin: yes"), "{reply}");
        assert!(
            reply.contains("owner API: unknown owner=missing"),
            "{reply}"
        );
        assert!(reply.contains("run slots: 0/10 active"), "{reply}");
        assert!(
            reply.contains("connection: unknown (lark-channel 0.6"),
            "{reply}"
        );
        assert!(reply.contains("agent echo check: skipped"), "{reply}");
        assert_eq!(outcome.effect, CommandEffect::None);

        assert_admin_denied(root.path(), "/doctor").await;
    }

    #[tokio::test]
    async fn exit_returns_cli_guidance_and_never_claims_a_shutdown() {
        let root = tempfile::tempdir().unwrap();
        let bridge = test_bridge(root.path(), admin_profile());
        let message = group("/exit");

        let usage = dispatch(&bridge, &message, "/exit").await;
        assert!(
            usage.reply.contains("用法：`/exit <id|#>`"),
            "{}",
            usage.reply
        );
        assert!(
            usage.reply.contains("larkline kill <id|#>"),
            "{}",
            usage.reply
        );
        assert!(usage.reply.contains("larkline stop"), "{}", usage.reply);

        let targeted = dispatch(&bridge, &message, "/exit #2").await;
        assert!(
            targeted.reply.contains("关闭进程 `#2`"),
            "{}",
            targeted.reply
        );
        assert!(
            targeted.reply.contains("larkline kill #2"),
            "{}",
            targeted.reply
        );
        assert!(!targeted.reply.contains("已关闭 bot"), "{}", targeted.reply);
        assert_eq!(targeted.effect, CommandEffect::None);

        assert_admin_denied(root.path(), "/exit").await;
    }

    #[tokio::test]
    async fn invite_mutates_access_lists_under_the_config_lock() {
        let root = tempfile::tempdir().unwrap();
        let mut profile = admin_profile();
        profile.access = Some(Access {
            admins: vec!["ou_admin".into()],
            allowed_users: vec!["ou_user".into()],
            ..Access::default()
        });
        seed_config(root.path(), &profile);
        let bridge = test_bridge(root.path(), profile);

        // Existing user + a bot mention: the bot is ignored, the user is
        // reported as already present.
        let message = with_mentions(
            group("/invite user @User"),
            &[("ou_user", "User", false), ("ou_bot", "Bot", true)],
        );
        let already = dispatch(&bridge, &message, "/invite user @User").await;
        assert!(
            already.reply.contains("已经在用户白名单里，跳过"),
            "{}",
            already.reply
        );
        assert!(matches!(already.effect, CommandEffect::AccessLists { .. }));
        assert_eq!(
            persisted_access(root.path()).allowed_users,
            vec!["ou_user".to_string()]
        );

        // New user: added, config and live profile both updated.
        let message = with_mentions(group("/invite user @New"), &[("ou_new", "New", false)]);
        let added = dispatch(&bridge, &message, "/invite user @New").await;
        assert!(
            added.reply.contains("✅ 已把 New 加入用户白名单。"),
            "{}",
            added.reply
        );
        assert_eq!(
            persisted_access(root.path()).allowed_users,
            vec!["ou_user".to_string(), "ou_new".to_string()]
        );
        assert_eq!(
            bridge.live_profile().access.unwrap().allowed_users,
            vec!["ou_user".to_string(), "ou_new".to_string()]
        );

        // Admin target.
        let message = with_mentions(group("/invite admin @Boss"), &[("ou_boss", "Boss", false)]);
        let added = dispatch(&bridge, &message, "/invite admin @Boss").await;
        assert!(added.reply.contains("Boss 加入管理员"), "{}", added.reply);
        assert!(
            persisted_access(root.path())
                .admins
                .contains(&"ou_boss".to_string())
        );

        // A DM cannot add a group chat.
        let dm = with_mentions(p2p("/invite group"), &[]);
        let denied = dispatch(&bridge, &dm, "/invite group").await;
        assert_eq!(
            denied.reply,
            "❌ `/invite group` 只能在群里发，在私聊里没有 chat_id 可以加。"
        );

        // Group add, persisted, idempotent.
        let group_message = group("/invite group");
        let added = dispatch(&bridge, &group_message, "/invite group").await;
        assert!(
            added.reply.contains("已把当前群（`oc_1`）加入响应群名单"),
            "{}",
            added.reply
        );
        assert!(
            persisted_access(root.path())
                .allowed_chats
                .contains(&"oc_1".to_string())
        );
        let again = dispatch(&bridge, &group_message, "/invite group").await;
        assert!(
            again.reply.contains("当前群已在白名单里"),
            "{}",
            again.reply
        );

        // `all group` needs the chat-list API; the reply says so.
        let all = dispatch(&bridge, &group("/invite all group"), "/invite all group").await;
        assert!(
            all.reply.contains("没有移植「列出 bot 所在群」的接口"),
            "{}",
            all.reply
        );

        // Missing mentions / unknown kind.
        let none = dispatch(&bridge, &group("/invite user"), "/invite user").await;
        assert!(none.reply.contains("没检测到 @ 的用户"), "{}", none.reply);
        let usage = dispatch(&bridge, &group("/invite nope"), "/invite nope").await;
        assert_eq!(usage.reply, INVITE_USAGE);

        assert_admin_denied(root.path(), "/invite user @x").await;
    }

    #[tokio::test]
    async fn ps_lists_active_scopes_and_queued_batches() {
        let root = tempfile::tempdir().unwrap();
        let bridge = test_bridge(root.path(), admin_profile());

        // `spawn_tracked` registers a run but does not take a global slot;
        // hold one so `/ps` reports a realistic in-use slot.
        let _permit = bridge.run_limiter().try_acquire().expect("run slot");
        let active = bridge.spawn_tracked("oc_live", std::future::pending::<()>());
        bridge.queue_blocked_for_test(message("group", "oc_queued", "ou_admin", "queued message"));

        let outcome = dispatch(&bridge, &group("/ps"), "/ps").await;
        let reply = &outcome.reply;
        assert!(reply.contains("Bridge 运行状态"), "{reply}");
        assert!(reply.contains("运行槽：1/10 active"), "{reply}");
        assert!(reply.contains("活动运行"), "{reply}");
        assert!(reply.contains("`oc_live`"), "{reply}");
        assert!(reply.contains("排队中（尚未运行）"), "{reply}");
        assert!(reply.contains("`oc_queued`：1 条"), "{reply}");
        assert!(reply.contains("larkline ps"), "{reply}");
        assert_eq!(outcome.effect, CommandEffect::None);

        assert!(bridge.stop_scope("oc_live").0);
        let error = tokio::time::timeout(Duration::from_secs(2), active)
            .await
            .expect("aborted task finishes")
            .expect_err("abort yields JoinError");
        assert!(error.is_cancelled());

        assert_admin_denied(root.path(), "/ps").await;
    }

    #[tokio::test]
    async fn ps_reports_an_idle_bridge() {
        let root = tempfile::tempdir().unwrap();
        let bridge = test_bridge(root.path(), admin_profile());
        let outcome = dispatch(&bridge, &group("/ps"), "/ps").await;
        assert!(
            outcome.reply.contains("当前没有正在运行或排队的任务"),
            "{}",
            outcome.reply
        );
    }

    #[tokio::test]
    async fn reconnect_returns_guidance_instead_of_faking_a_restart() {
        let root = tempfile::tempdir().unwrap();
        let bridge = test_bridge(root.path(), admin_profile());

        let outcome = dispatch(&bridge, &group("/reconnect"), "/reconnect").await;
        assert!(
            outcome.reply.contains("无法在进程内重连"),
            "{}",
            outcome.reply
        );
        assert!(
            outcome.reply.contains("larkline restart"),
            "{}",
            outcome.reply
        );
        assert!(!outcome.reply.contains("已重连"), "{}", outcome.reply);
        assert_eq!(outcome.effect, CommandEffect::None);

        let wait = dispatch(&bridge, &group("/reconnect --wait"), "/reconnect --wait").await;
        assert!(wait.reply.contains("`--wait`"), "{}", wait.reply);
        assert!(parse_reconnect("--wait").wait);

        assert_admin_denied(root.path(), "/reconnect").await;
    }

    #[tokio::test]
    async fn remove_mutates_access_lists_under_the_config_lock() {
        let root = tempfile::tempdir().unwrap();
        let mut profile = admin_profile();
        profile.access = Some(Access {
            admins: vec!["ou_admin".into()],
            allowed_users: vec!["ou_old".into(), "ou_keep".into()],
            allowed_chats: vec!["oc_1".into(), "oc_2".into()],
            ..Access::default()
        });
        seed_config(root.path(), &profile);
        let bridge = test_bridge(root.path(), profile);

        let message = with_mentions(group("/remove user @Old"), &[("ou_old", "Old", false)]);
        let removed = dispatch(&bridge, &message, "/remove user @Old").await;
        assert!(
            removed.reply.contains("✅ 已把 Old 移出用户白名单。"),
            "{}",
            removed.reply
        );
        assert_eq!(
            persisted_access(root.path()).allowed_users,
            vec!["ou_keep".to_string()]
        );
        assert!(matches!(removed.effect, CommandEffect::AccessLists { .. }));

        let missing = with_mentions(group("/remove user @Old"), &[("ou_old", "Old", false)]);
        let not_there = dispatch(&bridge, &missing, "/remove user @Old").await;
        assert!(
            not_there.reply.contains("Old 本来就不在用户白名单里"),
            "{}",
            not_there.reply
        );

        // Group removal only works from a group.
        let dm = p2p("/remove group");
        let denied = dispatch(&bridge, &dm, "/remove group").await;
        assert_eq!(
            denied.reply,
            "`/remove group` 请在要移除的群里发，私聊里没有可移除的群。"
        );

        let group_message = group("/remove group");
        let removed = dispatch(&bridge, &group_message, "/remove group").await;
        assert_eq!(removed.reply, "✅ 已把当前群移出响应群名单。");
        assert_eq!(
            persisted_access(root.path()).allowed_chats,
            vec!["oc_2".to_string()]
        );
        let again = dispatch(&bridge, &group_message, "/remove group").await;
        assert!(
            again.reply.contains("本来就不在响应名单里"),
            "{}",
            again.reply
        );

        let none = dispatch(&bridge, &group("/remove user"), "/remove user").await;
        assert!(none.reply.contains("请 @ 上要移除的人"), "{}", none.reply);
        let usage = dispatch(&bridge, &group("/remove nope"), "/remove nope").await;
        assert_eq!(usage.reply, REMOVE_USAGE);

        assert_admin_denied(root.path(), "/remove user @x").await;
    }

    #[tokio::test]
    async fn resume_use_persists_the_session_and_interrupts_the_live_run() {
        let root = tempfile::tempdir().unwrap();
        let bridge = test_bridge(root.path(), admin_profile());
        let cwd = root.path().join("resume-workspace");
        std::fs::create_dir_all(&cwd).unwrap();
        bridge
            .workspace_store()
            .lock()
            .await
            .set("oc_1", &cwd)
            .unwrap();
        let live = bridge.spawn_tracked("oc_1", std::future::pending::<()>());

        let outcome = dispatch(
            &bridge,
            &group("/resume use sess-abc"),
            "/resume use sess-abc",
        )
        .await;
        assert_eq!(outcome.reply, RESUME_APPLIED_REPLY);
        assert_eq!(
            bridge
                .sessions
                .lock()
                .await
                .resume_for("oc_1", &cwd.to_string_lossy()),
            Some("sess-abc")
        );
        match outcome.effect {
            CommandEffect::SessionResumed {
                ref scope,
                ref session_id,
                cwd: ref effect_cwd,
            } => {
                assert_eq!(scope, "oc_1");
                assert_eq!(session_id, "sess-abc");
                assert_eq!(effect_cwd, &cwd.to_string_lossy());
            }
            other => panic!("unexpected effect: {other:?}"),
        }
        let error = tokio::time::timeout(Duration::from_secs(2), live)
            .await
            .expect("aborted live run finishes")
            .expect_err("abort yields JoinError");
        assert!(error.is_cancelled());
        assert!(!bridge.is_scope_active("oc_1"));

        // Direct `<session-id>` form documented by the Rust port.
        let direct = dispatch(
            &bridge,
            &group("/resume sess-direct"),
            "/resume sess-direct",
        )
        .await;
        assert_eq!(direct.reply, RESUME_APPLIED_REPLY);
        assert_eq!(
            bridge
                .sessions
                .lock()
                .await
                .resume_for("oc_1", &cwd.to_string_lossy()),
            Some("sess-direct")
        );

        // List mode is p2p-only and cannot read history in this build.
        let group_list = dispatch(&bridge, &group("/resume"), "/resume").await;
        assert!(
            group_list.reply.contains("群聊中不展示历史会话详情"),
            "{}",
            group_list.reply
        );
        let p2p_list = dispatch(&bridge, &p2p("/resume 3"), "/resume 3").await;
        assert!(p2p_list.reply.contains("当前 cwd"), "{}", p2p_list.reply);
        assert!(
            p2p_list.reply.contains("无法列出最近 3 个会话"),
            "{}",
            p2p_list.reply
        );
        assert!(p2p_list.reply.contains("sess-dir"), "{}", p2p_list.reply);

        // A missing cwd is rejected before a session is written.
        bridge
            .workspace_store()
            .lock()
            .await
            .set("oc_1", root.path().join("missing-dir"))
            .unwrap();
        let bad = dispatch(&bridge, &group("/resume use sess-x"), "/resume use sess-x").await;
        assert!(bad.reply.contains("工作目录不可用"), "{}", bad.reply);
        assert_eq!(bad.effect, CommandEffect::None);

        // Invalid ids never reach the session store.
        let invalid = dispatch(&bridge, &group("/resume use --evil"), "/resume use --evil").await;
        assert!(
            invalid.reply.contains("无效的 session id"),
            "{}",
            invalid.reply
        );
        assert_eq!(invalid.effect, CommandEffect::None);

        // No admin gate: an ordinary profile can resume (fresh state so no
        // migrated ScopeSettings cwd is present).
        let root2 = tempfile::tempdir().unwrap();
        let ordinary_cwd = root2.path().join("resume-workspace");
        fs::create_dir_all(&ordinary_cwd).unwrap();
        let ordinary = test_bridge(root2.path(), plain_profile());
        ordinary
            .workspace_store()
            .lock()
            .await
            .set("oc_1", &ordinary_cwd)
            .unwrap();
        let outcome = dispatch(
            &ordinary,
            &message("group", "oc_1", "ou_visitor", "/resume use sess-user"),
            "/resume use sess-user",
        )
        .await;
        assert_eq!(outcome.reply, RESUME_APPLIED_REPLY);
    }

    #[tokio::test]
    async fn cd_is_admin_gated_and_resets_the_scope_session() {
        let root = tempfile::tempdir().unwrap();
        let bridge = test_bridge(root.path(), admin_profile());
        let cwd = root.path().join("old-cwd");
        fs::create_dir_all(&cwd).unwrap();
        let target = root.path().join("new-cwd");
        fs::create_dir_all(&target).unwrap();
        let old_cwd = cwd.to_string_lossy().into_owned();
        bridge
            .sessions
            .lock()
            .await
            .set("oc_1", "sess-old", &old_cwd)
            .unwrap();
        bridge
            .scope_settings_store()
            .lock()
            .await
            .set(
                "oc_1",
                ScopeSettings {
                    project_name: Some("old-project".into()),
                    cwd: Some(old_cwd.clone()),
                    agent_id: Some(AgentKind::Claude),
                    model: Some("claude-sonnet-5".into()),
                    effort: Some("high".into()),
                    ..Default::default()
                },
            )
            .unwrap();

        // A live run is interrupted before the cwd/session swap.
        let live = bridge.spawn_tracked("oc_1", std::future::pending::<()>());
        let text = format!("/cd {}", target.display());
        let outcome = dispatch(&bridge, &group(&text), &text).await;

        let canonical = target.canonicalize().unwrap();
        assert!(
            outcome.reply.contains("session 已重置"),
            "{}",
            outcome.reply
        );
        assert!(
            outcome
                .reply
                .contains(&format!("`{}`", canonical.display())),
            "{}",
            outcome.reply
        );
        match outcome.effect {
            CommandEffect::WorkspaceCwd { ref scope, ref cwd } => {
                assert_eq!(scope, "oc_1");
                assert_eq!(cwd, &canonical.to_string_lossy());
            }
            other => panic!("unexpected effect: {other:?}"),
        }
        assert_eq!(
            bridge
                .workspace_store()
                .lock()
                .await
                .cwd_for("oc_1")
                .map(str::to_string),
            Some(canonical.to_string_lossy().into_owned())
        );
        let synced = bridge
            .scope_settings_store()
            .lock()
            .await
            .get("oc_1")
            .cloned()
            .expect("scope settings");
        assert_eq!(
            synced.cwd.as_deref(),
            Some(canonical.to_string_lossy().as_ref())
        );
        assert_eq!(synced.project_name, None);
        assert_eq!(synced.agent_id, Some(AgentKind::Claude));
        assert_eq!(synced.model.as_deref(), Some("claude-sonnet-5"));
        assert_eq!(synced.effort.as_deref(), Some("high"));
        assert_eq!(
            bridge.resolve_effective_settings("oc_1", false).await.cwd,
            canonical
        );
        assert_eq!(
            bridge
                .sessions
                .lock()
                .await
                .resume_for("oc_1", &canonical.to_string_lossy()),
            None,
            "the cwd swap must reset the session"
        );
        let error = tokio::time::timeout(Duration::from_secs(2), live)
            .await
            .expect("interrupted run finishes")
            .expect_err("interrupt aborts a tracked run");
        assert!(error.is_cancelled());
    }

    #[tokio::test]
    async fn cd_denies_non_admins_before_touching_state() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("admin-only");
        fs::create_dir_all(&target).unwrap();
        assert_admin_denied(root.path(), &format!("/cd {}", target.display())).await;
    }

    #[tokio::test]
    async fn clear_and_reset_interrupt_clear_context_and_keep_settings() {
        let root = tempfile::tempdir().unwrap();
        let bridge = test_bridge(root.path(), plain_profile());
        let cwd = root.path().join("new-cwd");
        fs::create_dir_all(&cwd).unwrap();
        let cwd = cwd.to_string_lossy().into_owned();
        bridge
            .sessions
            .lock()
            .await
            .set("oc_1", "sess-live", &cwd)
            .unwrap();
        bridge
            .sessions
            .lock()
            .await
            .set_idle_timeout_minutes("oc_1", 15)
            .unwrap();
        let saved_settings = ScopeSettings {
            project_name: Some("saved".into()),
            cwd: Some(cwd.clone()),
            agent_id: Some(AgentKind::Claude),
            model: Some("claude-sonnet-5".into()),
            effort: Some("high".into()),
            created_at: Some(42),
            created_by: Some("ou_admin".into()),
        };
        bridge
            .scope_settings_store()
            .lock()
            .await
            .set("oc_1", saved_settings.clone())
            .unwrap();
        let generation = bridge.scope_generation("oc_1");

        let live = bridge.spawn_tracked("oc_1", std::future::pending::<()>());
        let outcome = dispatch(&bridge, &group("/clear"), "/clear").await;
        assert_eq!(
            outcome.reply,
            "已中断当前任务并清空上下文，会话设置已保留。"
        );
        assert!(matches!(
            outcome.effect,
            CommandEffect::SessionReset { ref scope } if scope == "oc_1"
        ));
        let error = tokio::time::timeout(Duration::from_secs(2), live)
            .await
            .expect("interrupted run finishes")
            .expect_err("interrupt aborts a tracked run");
        assert!(error.is_cancelled());
        assert_eq!(bridge.sessions.lock().await.resume_for("oc_1", &cwd), None);
        assert_eq!(
            bridge.sessions.lock().await.idle_timeout_minutes("oc_1"),
            Some(15)
        );
        assert_eq!(
            bridge.scope_settings_store().lock().await.get("oc_1"),
            Some(&saved_settings)
        );

        // A run that started before `/clear` finishes later: its save is
        // rejected because the scope generation moved on.
        assert!(
            !bridge
                .save_scope_session_if_current(
                    "oc_1",
                    AgentKind::Claude,
                    "sess-late",
                    &cwd,
                    generation,
                )
                .await
        );
        assert_eq!(
            bridge.sessions.lock().await.resume_for("oc_1", &cwd),
            None,
            "a finished run must not resurrect the cleared session"
        );

        // `/reset` is the legacy alias for the same clear-context operation.
        bridge
            .sessions
            .lock()
            .await
            .set_agent("oc_1", AgentKind::Claude, "sess-reset", &cwd)
            .unwrap();
        let idle = dispatch(&bridge, &group("/reset"), "/reset").await;
        assert_eq!(idle.reply, "已清空上下文，会话设置已保留。");
        assert!(matches!(
            idle.effect,
            CommandEffect::SessionReset { ref scope } if scope == "oc_1"
        ));
        assert_eq!(bridge.sessions.lock().await.resume_for("oc_1", &cwd), None);
        assert_eq!(
            bridge.scope_settings_store().lock().await.get("oc_1"),
            Some(&saved_settings)
        );
    }

    #[tokio::test]
    async fn resume_refuses_codex_threads_with_guidance() {
        let root = tempfile::tempdir().unwrap();
        let profile = ProfileConfig {
            agent_kind: AgentKind::Codex,
            access: Some(Access {
                admins: vec!["ou_admin".into()],
                ..Access::default()
            }),
            ..ProfileConfig::default()
        };
        let bridge = test_bridge(root.path(), profile);
        let cwd = root.path().join("workspace");
        std::fs::create_dir_all(&cwd).unwrap();
        // The store canonicalizes paths; compare against the same form
        // (`/private/var` on macOS, a verbatim prefix on Windows).
        let cwd = std::fs::canonicalize(&cwd).unwrap();
        bridge
            .workspace_store()
            .lock()
            .await
            .set("oc_1", &cwd)
            .unwrap();

        let outcome = dispatch(
            &bridge,
            &group("/resume use thread-1"),
            "/resume use thread-1",
        )
        .await;
        assert!(
            outcome.reply.contains("未实现 Codex thread"),
            "{}",
            outcome.reply
        );
        assert_eq!(outcome.effect, CommandEffect::None);
        assert_eq!(
            bridge
                .sessions
                .lock()
                .await
                .resume_for("oc_1", &cwd.to_string_lossy()),
            None
        );
    }

    #[tokio::test]
    async fn timeout_display_set_off_default_and_targeted_scope() {
        let root = tempfile::tempdir().unwrap();
        let mut profile = admin_profile();
        profile
            .preferences
            .get_or_insert_with(Preferences::default)
            .run_idle_timeout_minutes = Some(30);
        let bridge = test_bridge(root.path(), profile);

        let shown = dispatch(&bridge, &group("/timeout"), "/timeout").await;
        assert!(
            shown.reply.contains("探活:跟随全局(30 分钟)"),
            "{}",
            shown.reply
        );
        assert!(shown.reply.contains("用法:"), "{}", shown.reply);

        let set = dispatch(&bridge, &group("/timeout 15"), "/timeout 15").await;
        assert!(set.reply.contains("已设为 15 分钟"), "{}", set.reply);
        assert_eq!(
            bridge.sessions.lock().await.idle_timeout_minutes("oc_1"),
            Some(15)
        );
        assert_eq!(
            set.effect,
            CommandEffect::TimeoutOverride {
                scope: "oc_1".into(),
                minutes: Some(15)
            }
        );

        let shown = dispatch(&bridge, &group("/timeout"), "/timeout").await;
        assert!(shown.reply.contains("探活:15 分钟"), "{}", shown.reply);

        let off = dispatch(&bridge, &group("/timeout off"), "/timeout off").await;
        assert!(
            off.reply.contains("已关闭当前 session 的探活"),
            "{}",
            off.reply
        );
        assert_eq!(
            bridge.sessions.lock().await.idle_timeout_minutes("oc_1"),
            Some(0)
        );

        let shown = dispatch(&bridge, &group("/timeout"), "/timeout").await;
        assert!(
            shown.reply.contains("已关闭（当前 session）"),
            "{}",
            shown.reply
        );

        let cleared = dispatch(&bridge, &group("/timeout default"), "/timeout default").await;
        assert!(
            cleared
                .reply
                .contains("已清除 session 覆盖,回退到全局(30 分钟)"),
            "{}",
            cleared.reply
        );
        assert_eq!(
            bridge.sessions.lock().await.idle_timeout_minutes("oc_1"),
            None
        );
        let nothing = dispatch(&bridge, &group("/timeout default"), "/timeout default").await;
        assert!(
            nothing.reply.contains("本来就没设过覆盖"),
            "{}",
            nothing.reply
        );

        let invalid = dispatch(&bridge, &group("/timeout 999"), "/timeout 999").await;
        assert_eq!(
            invalid.reply,
            "❌ 用法:`/timeout <1-120>` / `/timeout off` / `/timeout default`"
        );
        assert_eq!(
            bridge.sessions.lock().await.idle_timeout_minutes("oc_1"),
            None
        );

        // Explicit comment scopes are admin-only.
        let comment = dispatch(
            &bridge,
            &group("/timeout comment:abc 2"),
            "/timeout comment:abc 2",
        )
        .await;
        assert!(comment.reply.contains("已设为 2 分钟"), "{}", comment.reply);
        assert_eq!(
            bridge
                .sessions
                .lock()
                .await
                .idle_timeout_minutes("comment:abc"),
            Some(2)
        );

        let outsider_root = tempfile::tempdir().unwrap();
        let outsider = test_bridge(outsider_root.path(), plain_profile());
        let denied = dispatch(
            &outsider,
            &message("group", "oc_1", "ou_visitor", "/timeout comment:abc 2"),
            "/timeout comment:abc 2",
        )
        .await;
        assert_eq!(denied.reply, "❌ 指定 scope 设置 timeout 仅管理员可用。");
        assert_eq!(
            outsider
                .sessions
                .lock()
                .await
                .idle_timeout_minutes("comment:abc"),
            None
        );
    }

    #[tokio::test]
    async fn ws_manages_named_aliases_for_the_scope_and_work_is_an_alias() {
        let root = tempfile::tempdir().unwrap();
        let bridge = test_bridge(root.path(), admin_profile());
        let cwd = root.path().join("workspace");
        std::fs::create_dir_all(&cwd).unwrap();
        // Match the canonical form the store persists (`/private/var` on
        // macOS, a verbatim prefix on Windows).
        let cwd = std::fs::canonicalize(&cwd).unwrap();
        bridge
            .workspace_store()
            .lock()
            .await
            .set("oc_1", &cwd)
            .unwrap();

        let saved = dispatch(&bridge, &group("/ws save main"), "/ws save main").await;
        assert!(
            saved.reply.contains("工作目录别名已保存：`main`"),
            "{}",
            saved.reply
        );
        {
            let projects = bridge.projects_store().lock().await;
            let entry = projects.get("main").expect("project synced from /ws save");
            assert_eq!(entry.realpath, cwd.to_string_lossy());
            assert_eq!(entry.path, cwd.to_string_lossy());
        }
        match saved.effect {
            CommandEffect::WorkspaceAliasSaved {
                ref name,
                cwd: ref saved_cwd,
            } => {
                assert_eq!(name, "main");
                assert_eq!(saved_cwd, &cwd.to_string_lossy());
            }
            other => panic!("unexpected effect: {other:?}"),
        }
        let keys = bridge.workspace_store().lock().await.list_named();
        let key = keys.keys().next().expect("scoped alias");
        assert!(key.contains(WORKSPACE_NAME_SEPARATOR), "{key}");
        assert!(key.contains("test"), "{key}");
        assert!(key.contains("oc_1"), "{key}");

        let listed = dispatch(&bridge, &group("/ws list"), "/ws list").await;
        assert!(listed.reply.contains("当前 cwd："), "{}", listed.reply);
        assert!(listed.reply.contains("**main**"), "{}", listed.reply);
        assert!(listed.reply.contains("已保存项目"), "{}", listed.reply);
        assert!(listed.reply.contains("← 当前"), "{}", listed.reply);
        assert_eq!(listed.effect, CommandEffect::None);

        // `/ws use` validates and canonicalizes the target, resets state.
        bridge
            .workspace_store()
            .lock()
            .await
            .set("oc_1", root.path().join("elsewhere"))
            .unwrap();
        bridge
            .sessions
            .lock()
            .await
            .set("oc_1", "old-session", &cwd.to_string_lossy())
            .unwrap();
        let used = dispatch(&bridge, &group("/ws use main"), "/ws use main").await;
        assert!(used.reply.contains("已切换到 `main`"), "{}", used.reply);
        assert_eq!(
            bridge.workspace_store().lock().await.cwd_for("oc_1"),
            Some(cwd.to_string_lossy().as_ref())
        );
        {
            let scopes = bridge.scope_settings_store().lock().await;
            let scoped = scopes.get("oc_1").expect("scope settings synced");
            assert_eq!(scoped.cwd.as_deref(), Some(cwd.to_string_lossy().as_ref()));
            assert_eq!(scoped.project_name, None);
        }
        assert_eq!(
            bridge
                .sessions
                .lock()
                .await
                .resume_for("oc_1", &cwd.to_string_lossy()),
            None
        );

        // Aliases saved under another owner segment (the TypeScript bridge
        // always knows the real bot owner) stay resolvable.
        let foreign_key = scoped_workspace_key("test", Some("ou_owner"), "oc_1", "shared");
        bridge
            .workspace_store()
            .lock()
            .await
            .save_named(&foreign_key, &cwd)
            .unwrap();
        let shared_use = dispatch(&bridge, &group("/ws use shared"), "/ws use shared").await;
        assert!(
            shared_use.reply.contains("已切换到 `shared`"),
            "{}",
            shared_use.reply
        );
        let shared_list = dispatch(&bridge, &group("/ws"), "/ws").await;
        assert!(
            shared_list.reply.contains("**shared**"),
            "{}",
            shared_list.reply
        );

        // Legacy (unscoped) aliases remain resolvable.
        bridge
            .workspace_store()
            .lock()
            .await
            .save_named("legacy", &cwd)
            .unwrap();
        let legacy_use = dispatch(&bridge, &group("/ws use legacy"), "/ws use legacy").await;
        assert!(
            legacy_use.reply.contains("已切换到 `legacy`"),
            "{}",
            legacy_use.reply
        );
        let legacy_list = dispatch(&bridge, &group("/ws"), "/ws").await;
        assert!(
            legacy_list.reply.contains("**legacy**"),
            "{}",
            legacy_list.reply
        );

        // `/work` is the same command with its own usage spelling.
        let work_list = dispatch(&bridge, &group("/work list"), "/work list").await;
        assert!(
            work_list.reply.contains("📂 工作目录"),
            "{}",
            work_list.reply
        );
        let work_usage = dispatch(&bridge, &group("/work nope"), "/work nope").await;
        assert!(
            work_usage.reply.contains("`/work ["),
            "{}",
            work_usage.reply
        );
        let work_save = dispatch(&bridge, &group("/work save second"), "/work save second").await;
        assert!(work_save.reply.contains("`second`"), "{}", work_save.reply);

        let removed = dispatch(&bridge, &group("/ws remove main"), "/ws remove main").await;
        assert!(
            removed.reply.contains("已删除工作目录别名"),
            "{}",
            removed.reply
        );
        assert!(
            !bridge
                .workspace_store()
                .lock()
                .await
                .list_named()
                .contains_key(key)
        );
        assert!(bridge.projects_store().lock().await.get("main").is_none());
        let missing = dispatch(&bridge, &group("/ws use missing"), "/ws use missing").await;
        assert!(
            missing.reply.contains("未找到工作目录别名"),
            "{}",
            missing.reply
        );
        let usage = dispatch(&bridge, &group("/ws save"), "/ws save").await;
        assert_eq!(usage.reply, "用法：`/ws save <name>`");

        assert_admin_denied(root.path(), "/ws").await;
    }

    #[tokio::test]
    async fn session_show_is_open_but_modifications_require_admin() {
        let root = tempfile::tempdir().unwrap();
        let bridge = test_bridge(root.path(), plain_profile());
        let cwd = root.path().join("show-ws");
        fs::create_dir_all(&cwd).unwrap();
        let cwd_text = cwd.canonicalize().unwrap().to_string_lossy().to_string();
        let settings = ScopeSettings {
            project_name: Some("demo".into()),
            cwd: Some(cwd_text.clone()),
            agent_id: Some(AgentKind::Claude),
            model: Some("claude-sonnet-5".into()),
            effort: Some("high".into()),
            ..Default::default()
        };
        bridge
            .scope_settings_store()
            .lock()
            .await
            .set("oc_1", settings.clone())
            .unwrap();
        bridge
            .projects_store()
            .lock()
            .await
            .upsert("demo", &cwd_text, &cwd_text, 1)
            .unwrap();
        bridge
            .sessions
            .lock()
            .await
            .set_agent("oc_1", AgentKind::Claude, "sess-123456789", &cwd_text)
            .unwrap();

        let shown = dispatch(&bridge, &group("/session"), "/session").await;
        assert_eq!(shown.effect, CommandEffect::None);
        for expected in [
            "当前会话设置",
            "项目: demo",
            "agent: Claude Code",
            "model: claude-sonnet-5",
            "effort: high",
            "上下文: 可恢复（sess-123…）",
            "机器人默认: agent",
            "可用 agents:",
        ] {
            assert!(
                shown.reply.contains(expected),
                "{expected}: {}",
                shown.reply
            );
        }
        assert!(!shown.reply.contains("sess-123456789"), "{}", shown.reply);

        for text in [
            "/session project /tmp",
            "/session model default",
            "/session effort default",
            "/session agent codex",
        ] {
            let outcome = dispatch(&bridge, &group(text), text).await;
            assert_eq!(outcome.reply, ADMIN_DENIED_REPLY, "{text}");
            assert_eq!(outcome.effect, CommandEffect::None, "{text}");
        }
        assert_eq!(
            bridge.scope_settings_store().lock().await.get("oc_1"),
            Some(&settings)
        );
    }

    #[tokio::test]
    async fn session_project_switches_location_and_clears_context() {
        let root = tempfile::tempdir().unwrap();
        let bridge = test_bridge(root.path(), admin_profile());
        let old = root.path().join("old-project");
        let new = root.path().join("new-project");
        fs::create_dir_all(&old).unwrap();
        fs::create_dir_all(&new).unwrap();
        let old_text = old.canonicalize().unwrap().to_string_lossy().to_string();
        let new_canonical = new.canonicalize().unwrap();
        let new_text = new_canonical.to_string_lossy().to_string();
        let initial = ScopeSettings {
            project_name: Some("old".into()),
            cwd: Some(old_text.clone()),
            agent_id: Some(AgentKind::Claude),
            model: Some("claude-sonnet-5".into()),
            effort: Some("high".into()),
            ..Default::default()
        };
        bridge
            .scope_settings_store()
            .lock()
            .await
            .set("oc_1", initial.clone())
            .unwrap();
        bridge
            .sessions
            .lock()
            .await
            .set_agent("oc_1", AgentKind::Claude, "sess-old", &old_text)
            .unwrap();

        let text = format!("/session project {}", new.display());
        let live = bridge.spawn_tracked("oc_1", std::future::pending::<()>());
        let changed = dispatch(&bridge, &group(&text), &text).await;
        assert!(
            changed.reply.contains("会话项目已切换"),
            "{}",
            changed.reply
        );
        assert!(changed.reply.contains("上下文已清空"), "{}", changed.reply);
        match changed.effect {
            CommandEffect::SessionProjectChanged {
                ref scope,
                ref cwd,
                project_name: None,
            } => {
                assert_eq!(scope, "oc_1");
                assert_eq!(cwd, &new_text);
            }
            other => panic!("unexpected effect: {other:?}"),
        }
        let stored = bridge
            .scope_settings_store()
            .lock()
            .await
            .get("oc_1")
            .cloned()
            .expect("synced settings");
        assert_eq!(stored.cwd.as_deref(), Some(new_text.as_str()));
        assert_eq!(stored.project_name, None);
        assert_eq!(stored.agent_id, Some(AgentKind::Claude));
        assert_eq!(stored.model.as_deref(), Some("claude-sonnet-5"));
        assert_eq!(stored.effort.as_deref(), Some("high"));
        assert_eq!(
            bridge.workspace_store().lock().await.cwd_for("oc_1"),
            Some(new_text.as_str())
        );
        assert_eq!(
            bridge.resolve_effective_settings("oc_1", false).await.cwd,
            new_canonical
        );
        assert_eq!(
            bridge
                .sessions
                .lock()
                .await
                .raw("oc_1")
                .and_then(|e| e.session_id.clone()),
            None
        );
        let error = tokio::time::timeout(Duration::from_secs(2), live)
            .await
            .expect("interrupted run finishes")
            .expect_err("interrupt aborts a tracked run");
        assert!(error.is_cancelled());

        // A saved project name resolves through ProjectStore and keeps its name.
        bridge
            .projects_store()
            .lock()
            .await
            .upsert("repo", &new_text, &new_text, 1)
            .unwrap();
        let by_name = dispatch(
            &bridge,
            &group("/session project repo"),
            "/session project repo",
        )
        .await;
        assert!(by_name.reply.contains("repo"), "{}", by_name.reply);
        match by_name.effect {
            CommandEffect::SessionProjectChanged {
                project_name: Some(ref name),
                ref cwd,
                ..
            } => {
                assert_eq!(name, "repo");
                assert_eq!(cwd, &new_text);
            }
            other => panic!("unexpected effect: {other:?}"),
        }
        let stored = bridge
            .scope_settings_store()
            .lock()
            .await
            .get("oc_1")
            .cloned()
            .expect("synced settings");
        assert_eq!(stored.project_name.as_deref(), Some("repo"));
        assert_eq!(stored.cwd.as_deref(), Some(new_text.as_str()));

        // Invalid targets fail before touching settings or interrupting a run.
        let live = bridge.spawn_tracked("oc_1", std::future::pending::<()>());
        let invalid = dispatch(
            &bridge,
            &group("/session project relative-path"),
            "/session project relative-path",
        )
        .await;
        assert!(invalid.reply.contains("绝对路径"), "{}", invalid.reply);
        assert_eq!(invalid.effect, CommandEffect::None);
        assert_eq!(
            bridge.scope_settings_store().lock().await.get("oc_1"),
            Some(&stored)
        );
        assert!(!live.is_finished());
        live.abort();
        let _ = live.await;
    }

    #[tokio::test]
    async fn session_agent_validates_and_resets_invalid_options() {
        let root = tempfile::tempdir().unwrap();
        fake_executable(&root.path().join("nonexistent-agent"));
        let codex_binary = root.path().join("codex-bin");
        fake_executable(&codex_binary);
        let mut profile = admin_profile();
        profile.agents = Some(larkline_core::AgentsConfig {
            enabled: Some(vec![AgentKind::Claude, AgentKind::Codex]),
            binaries: Some(BTreeMap::from([(
                AgentKind::Codex,
                codex_binary.to_string_lossy().to_string(),
            )])),
        });
        let bridge = test_bridge(root.path(), profile);
        let cwd = root.path().join("agent-ws");
        fs::create_dir_all(&cwd).unwrap();
        let cwd_text = cwd.canonicalize().unwrap().to_string_lossy().to_string();
        let initial = ScopeSettings {
            project_name: None,
            cwd: Some(cwd_text.clone()),
            agent_id: Some(AgentKind::Claude),
            model: Some("claude-sonnet-5".into()),
            effort: Some("high".into()),
            ..Default::default()
        };
        bridge
            .scope_settings_store()
            .lock()
            .await
            .set("oc_1", initial.clone())
            .unwrap();
        bridge
            .sessions
            .lock()
            .await
            .set_agent("oc_1", AgentKind::Claude, "sess-old", &cwd_text)
            .unwrap();
        let live = bridge.spawn_tracked("oc_1", std::future::pending::<()>());

        let unknown = dispatch(
            &bridge,
            &group("/session agent bogus"),
            "/session agent bogus",
        )
        .await;
        assert!(unknown.reply.contains("未知 agent"), "{}", unknown.reply);
        assert_eq!(unknown.effect, CommandEffect::None);
        let disabled = dispatch(
            &bridge,
            &group("/session agent opencode"),
            "/session agent opencode",
        )
        .await;
        assert!(disabled.reply.contains("OpenCode"), "{}", disabled.reply);
        assert!(disabled.reply.contains("不可用"), "{}", disabled.reply);
        assert_eq!(disabled.effect, CommandEffect::None);
        assert_eq!(
            bridge.scope_settings_store().lock().await.get("oc_1"),
            Some(&initial)
        );
        assert!(!live.is_finished());

        let switched = dispatch(
            &bridge,
            &group("/session agent codex"),
            "/session agent codex",
        )
        .await;
        assert!(switched.reply.contains("Codex"), "{}", switched.reply);
        assert!(
            switched.reply.contains("上下文已清空"),
            "{}",
            switched.reply
        );
        assert!(
            switched.reply.contains("claude-sonnet-5"),
            "{}",
            switched.reply
        );
        assert!(switched.reply.contains("回落默认"), "{}", switched.reply);
        match switched.effect {
            CommandEffect::SessionAgentChanged { ref scope, agent } => {
                assert_eq!(scope, "oc_1");
                assert_eq!(agent, AgentKind::Codex);
            }
            other => panic!("unexpected effect: {other:?}"),
        }
        let stored = bridge
            .scope_settings_store()
            .lock()
            .await
            .get("oc_1")
            .cloned()
            .expect("synced settings");
        assert_eq!(stored.agent_id, Some(AgentKind::Codex));
        assert_eq!(stored.model, None);
        assert_eq!(stored.effort.as_deref(), Some("high"));
        assert_eq!(stored.cwd.as_deref(), Some(cwd_text.as_str()));
        assert_eq!(
            bridge
                .sessions
                .lock()
                .await
                .raw("oc_1")
                .and_then(|e| e.session_id.clone()),
            None
        );
        let error = tokio::time::timeout(Duration::from_secs(2), live)
            .await
            .expect("interrupted run finishes")
            .expect_err("interrupt aborts a tracked run");
        assert!(error.is_cancelled());

        // Unavailable agent (missing binary) keeps settings and does not interrupt.
        let root2 = tempfile::tempdir().unwrap();
        fake_executable(&root2.path().join("nonexistent-agent"));
        let mut profile2 = admin_profile();
        profile2.agents = Some(larkline_core::AgentsConfig {
            enabled: Some(vec![AgentKind::Claude, AgentKind::Codex]),
            binaries: Some(BTreeMap::from([(
                AgentKind::Codex,
                root2
                    .path()
                    .join("missing-codex")
                    .to_string_lossy()
                    .to_string(),
            )])),
        });
        let bridge2 = test_bridge(root2.path(), profile2);
        let cwd2 = root2.path().join("ws");
        fs::create_dir_all(&cwd2).unwrap();
        let cwd2_text = cwd2.canonicalize().unwrap().to_string_lossy().to_string();
        let initial2 = ScopeSettings {
            project_name: None,
            cwd: Some(cwd2_text.clone()),
            agent_id: Some(AgentKind::Claude),
            model: None,
            effort: None,
            ..Default::default()
        };
        bridge2
            .scope_settings_store()
            .lock()
            .await
            .set("oc_1", initial2.clone())
            .unwrap();
        let live2 = bridge2.spawn_tracked("oc_1", std::future::pending::<()>());
        let unavailable = dispatch(
            &bridge2,
            &group("/session agent codex"),
            "/session agent codex",
        )
        .await;
        assert!(unavailable.reply.contains("Codex"), "{}", unavailable.reply);
        assert!(
            unavailable.reply.contains("不可用"),
            "{}",
            unavailable.reply
        );
        assert_eq!(unavailable.effect, CommandEffect::None);
        assert_eq!(
            bridge2.scope_settings_store().lock().await.get("oc_1"),
            Some(&initial2)
        );
        assert!(!live2.is_finished());
        live2.abort();
        let _ = live2.await;
    }

    #[tokio::test]
    async fn session_model_and_effort_validate_without_interrupting() {
        let root = tempfile::tempdir().unwrap();
        fake_executable(&root.path().join("nonexistent-agent"));
        let bridge = test_bridge(root.path(), admin_profile());
        let cwd = root.path().join("model-ws");
        fs::create_dir_all(&cwd).unwrap();
        let cwd_text = cwd.canonicalize().unwrap().to_string_lossy().to_string();
        let initial = ScopeSettings {
            project_name: None,
            cwd: Some(cwd_text.clone()),
            agent_id: Some(AgentKind::Claude),
            model: Some("claude-sonnet-5".into()),
            effort: Some("high".into()),
            ..Default::default()
        };
        bridge
            .scope_settings_store()
            .lock()
            .await
            .set("oc_1", initial.clone())
            .unwrap();
        bridge
            .sessions
            .lock()
            .await
            .set_agent("oc_1", AgentKind::Claude, "sess-keep", &cwd_text)
            .unwrap();
        let generation = bridge.scope_generation("oc_1");
        let live = bridge.spawn_tracked("oc_1", std::future::pending::<()>());

        let bad_model = dispatch(
            &bridge,
            &group("/session model no-such-model"),
            "/session model no-such-model",
        )
        .await;
        assert!(
            bad_model.reply.contains("不支持模型"),
            "{}",
            bad_model.reply
        );
        assert_eq!(bad_model.effect, CommandEffect::None);
        let bad_effort = dispatch(
            &bridge,
            &group("/session effort turbo"),
            "/session effort turbo",
        )
        .await;
        assert!(
            bad_effort.reply.contains("不支持思考强度"),
            "{}",
            bad_effort.reply
        );
        assert_eq!(bad_effort.effect, CommandEffect::None);
        assert_eq!(
            bridge.scope_settings_store().lock().await.get("oc_1"),
            Some(&initial)
        );
        assert!(!live.is_finished());

        let model = dispatch(
            &bridge,
            &group("/session model claude-opus-4-8"),
            "/session model claude-opus-4-8",
        )
        .await;
        assert!(model.reply.contains("claude-opus-4-8"), "{}", model.reply);
        assert!(model.reply.contains("未中断当前任务"), "{}", model.reply);
        assert!(matches!(
            model.effect,
            CommandEffect::SessionModelChanged { ref scope, model: Some(ref value) }
                if scope == "oc_1" && value == "claude-opus-4-8"
        ));
        {
            let store = bridge.scope_settings_store().lock().await;
            let stored = store.get("oc_1").expect("settings");
            assert_eq!(stored.model.as_deref(), Some("claude-opus-4-8"));
            assert_eq!(stored.effort.as_deref(), Some("high"));
            assert_eq!(stored.agent_id, Some(AgentKind::Claude));
        }
        assert!(!live.is_finished());
        assert_eq!(
            bridge
                .sessions
                .lock()
                .await
                .resume_for_agent("oc_1", AgentKind::Claude, &cwd_text)
                .map(str::to_string),
            Some("sess-keep".to_string())
        );
        assert_eq!(bridge.scope_generation("oc_1"), generation);

        let default_model = dispatch(
            &bridge,
            &group("/session model default"),
            "/session model default",
        )
        .await;
        assert!(matches!(
            default_model.effect,
            CommandEffect::SessionModelChanged { model: None, .. }
        ));
        assert_eq!(
            bridge
                .scope_settings_store()
                .lock()
                .await
                .get("oc_1")
                .unwrap()
                .model,
            None
        );

        let effort = dispatch(
            &bridge,
            &group("/session effort max"),
            "/session effort max",
        )
        .await;
        assert!(effort.reply.contains("max"), "{}", effort.reply);
        assert!(matches!(
            effort.effect,
            CommandEffect::SessionEffortChanged { ref scope, effort: Some(ref value) }
                if scope == "oc_1" && value == "max"
        ));
        assert_eq!(
            bridge
                .scope_settings_store()
                .lock()
                .await
                .get("oc_1")
                .unwrap()
                .effort
                .as_deref(),
            Some("max")
        );
        assert!(!live.is_finished());
        assert_eq!(
            bridge
                .sessions
                .lock()
                .await
                .resume_for_agent("oc_1", AgentKind::Claude, &cwd_text)
                .map(str::to_string),
            Some("sess-keep".to_string())
        );
        assert_eq!(bridge.scope_generation("oc_1"), generation);

        let default_effort = dispatch(
            &bridge,
            &group("/session effort default"),
            "/session effort default",
        )
        .await;
        assert!(matches!(
            default_effort.effect,
            CommandEffect::SessionEffortChanged { effort: None, .. }
        ));
        assert_eq!(
            bridge
                .scope_settings_store()
                .lock()
                .await
                .get("oc_1")
                .unwrap()
                .effort,
            None
        );
        assert!(!live.is_finished());
        live.abort();
        let _ = live.await;
    }

    #[tokio::test]
    async fn resume_uses_the_effective_agent_for_use_and_list() {
        let root = tempfile::tempdir().unwrap();
        let bridge = test_bridge(root.path(), admin_profile());
        let cwd = root.path().join("resume-eff");
        fs::create_dir_all(&cwd).unwrap();
        let cwd_text = cwd.canonicalize().unwrap().to_string_lossy().to_string();
        bridge
            .scope_settings_store()
            .lock()
            .await
            .set(
                "oc_1",
                ScopeSettings {
                    project_name: None,
                    cwd: Some(cwd_text.clone()),
                    agent_id: Some(AgentKind::Codex),
                    model: None,
                    effort: None,
                    ..Default::default()
                },
            )
            .unwrap();
        let codex = dispatch(
            &bridge,
            &group("/resume use thread-1"),
            "/resume use thread-1",
        )
        .await;
        assert!(
            codex.reply.contains("未实现 Codex thread"),
            "{}",
            codex.reply
        );
        assert_eq!(codex.effect, CommandEffect::None);
        let codex_list = dispatch(&bridge, &p2p("/resume"), "/resume").await;
        assert!(codex_list.reply.contains("Codex"), "{}", codex_list.reply);

        {
            let mut store = bridge.scope_settings_store().lock().await;
            let mut settings = store.get("oc_1").cloned().expect("settings");
            settings.agent_id = Some(AgentKind::Claude);
            store.set("oc_1", settings).unwrap();
        }
        let claude = dispatch(
            &bridge,
            &group("/resume use sess-claude"),
            "/resume use sess-claude",
        )
        .await;
        assert_eq!(claude.reply, RESUME_APPLIED_REPLY);
        assert!(matches!(
            claude.effect,
            CommandEffect::SessionResumed { ref scope, ref session_id, ref cwd }
                if scope == "oc_1" && session_id == "sess-claude" && cwd == &cwd_text
        ));
        let sessions = bridge.sessions.lock().await;
        assert_eq!(
            sessions.raw("oc_1").and_then(|entry| entry.agent_id),
            Some(AgentKind::Claude)
        );
        assert_eq!(
            sessions.resume_for_agent("oc_1", AgentKind::Claude, &cwd_text),
            Some("sess-claude")
        );
        drop(sessions);
        let claude_list = dispatch(&bridge, &p2p("/resume 3"), "/resume 3").await;
        assert!(
            claude_list.reply.contains("当前 agent：Claude Code"),
            "{}",
            claude_list.reply
        );
        assert!(
            claude_list.reply.contains("无法列出最近 3 个会话"),
            "{}",
            claude_list.reply
        );
    }

    #[tokio::test]
    async fn new_chat_alias_and_parse_errors_are_reported_without_network() {
        let root = tempfile::tempdir().unwrap();
        let bridge = test_bridge(root.path(), plain_profile());
        let plain = dispatch(&bridge, &group("/new --nope"), "/new --nope").await;
        assert!(plain.reply.contains("未知参数"), "{}", plain.reply);
        assert!(!plain.reply.contains("迁移"), "{}", plain.reply);
        assert_eq!(plain.effect, CommandEffect::None);
        let alias = dispatch(&bridge, &group("/new chat --nope"), "/new chat --nope").await;
        assert!(alias.reply.contains("未知参数"), "{}", alias.reply);
        assert!(alias.reply.contains("迁移"), "{}", alias.reply);
        assert!(alias.reply.contains("/new"), "{}", alias.reply);
        assert_eq!(alias.effect, CommandEffect::None);
    }

    #[tokio::test]
    async fn doctor_reports_effective_agent_project_and_registry_availability() {
        let root = tempfile::tempdir().unwrap();
        let codex_binary = root.path().join("codex-doctor");
        fake_executable(&codex_binary);
        let target = root.path().join("effective-workspace");
        fs::create_dir_all(&target).unwrap();
        let canonical = target.canonicalize().unwrap();
        let canonical_text = canonical.to_string_lossy().to_string();
        let mut profile = admin_profile();
        profile.agents = Some(larkline_core::AgentsConfig {
            enabled: Some(vec![AgentKind::Claude, AgentKind::Codex]),
            binaries: Some(BTreeMap::from([(
                AgentKind::Codex,
                codex_binary.to_string_lossy().to_string(),
            )])),
        });
        let bridge = test_bridge(root.path(), profile);
        bridge
            .projects_store()
            .lock()
            .await
            .upsert("demo", &canonical_text, &canonical_text, 1)
            .unwrap();
        bridge
            .scope_settings_store()
            .lock()
            .await
            .set(
                "oc_1",
                ScopeSettings {
                    project_name: Some("demo".into()),
                    cwd: None,
                    agent_id: Some(AgentKind::Codex),
                    ..Default::default()
                },
            )
            .unwrap();

        let outcome = dispatch(&bridge, &group("/doctor"), "/doctor").await;
        let reply = &outcome.reply;
        assert!(reply.contains("agent: Codex (codex)"), "{reply}");
        assert!(reply.contains("agent available: yes"), "{reply}");
        assert!(!reply.contains("agent: Claude Code"), "{reply}");
        assert!(reply.contains("project: demo"), "{reply}");
        assert!(
            reply.contains(&format!("workspace: {} (ok)", canonical.display())),
            "{reply}"
        );
        assert!(reply.contains("(found)"), "{reply}");
        assert_eq!(outcome.effect, CommandEffect::None);
    }

    #[tokio::test]
    async fn migrated_scope_ws_use_and_session_project_override_legacy_cwd() {
        let root = tempfile::tempdir().unwrap();
        let legacy_dir = root.path().join("legacy-work");
        let alias_target = root.path().join("alias-target");
        let session_target = root.path().join("session-target");
        for dir in [&legacy_dir, &alias_target, &session_target] {
            fs::create_dir_all(dir).unwrap();
        }
        let legacy_text = legacy_dir.to_string_lossy().to_string();
        let paths = AppPaths::resolve(root.path(), "test").expect("paths");
        fs::create_dir_all(&paths.profile_dir).unwrap();
        fs::write(
            &paths.workspaces_file,
            serde_json::to_vec(&json!({
                "chats": { "oc_1": { "cwd": legacy_text } },
                "named": {}
            }))
            .unwrap(),
        )
        .unwrap();
        let bridge = test_bridge(root.path(), admin_profile());
        assert_eq!(
            bridge
                .scope_settings_store()
                .lock()
                .await
                .get("oc_1")
                .and_then(|settings| settings.cwd.clone()),
            Some(legacy_text)
        );

        let alias_canonical = alias_target.canonicalize().unwrap();
        let alias_text = alias_canonical.to_string_lossy().to_string();
        bridge
            .workspace_store()
            .lock()
            .await
            .save_named("migrated-alias", &alias_canonical)
            .unwrap();
        let used = dispatch(
            &bridge,
            &group("/ws use migrated-alias"),
            "/ws use migrated-alias",
        )
        .await;
        assert!(used.reply.contains("已切换到"), "{}", used.reply);
        {
            let scopes = bridge.scope_settings_store().lock().await;
            let scoped = scopes.get("oc_1").expect("scope settings");
            assert_eq!(scoped.cwd.as_deref(), Some(alias_text.as_str()));
            assert_eq!(scoped.project_name, None);
        }
        assert_eq!(
            bridge.resolve_effective_settings("oc_1", false).await.cwd,
            alias_canonical
        );
        assert_eq!(
            bridge.workspace_store().lock().await.cwd_for("oc_1"),
            Some(alias_text.as_str())
        );

        let session_canonical = session_target.canonicalize().unwrap();
        let session_text = session_canonical.to_string_lossy().to_string();
        let text = format!("/session project {}", session_target.display());
        let changed = dispatch(&bridge, &group(&text), &text).await;
        assert!(
            changed.reply.contains("会话项目已切换"),
            "{}",
            changed.reply
        );
        {
            let scopes = bridge.scope_settings_store().lock().await;
            let scoped = scopes.get("oc_1").expect("scope settings");
            assert_eq!(scoped.cwd.as_deref(), Some(session_text.as_str()));
            assert_eq!(scoped.project_name, None);
        }
        assert_eq!(
            bridge.resolve_effective_settings("oc_1", false).await.cwd,
            session_canonical
        );
        assert_eq!(
            bridge.workspace_store().lock().await.cwd_for("oc_1"),
            Some(session_text.as_str())
        );
    }

    #[tokio::test]
    async fn session_agent_write_failure_preserves_old_state_and_live_run() {
        let root = tempfile::tempdir().unwrap();
        fake_executable(&root.path().join("nonexistent-agent"));
        let codex_binary = root.path().join("codex-bin");
        fake_executable(&codex_binary);
        let mut profile = admin_profile();
        profile.agents = Some(larkline_core::AgentsConfig {
            enabled: Some(vec![AgentKind::Claude, AgentKind::Codex]),
            binaries: Some(BTreeMap::from([(
                AgentKind::Codex,
                codex_binary.to_string_lossy().to_string(),
            )])),
        });
        let bridge = test_bridge(root.path(), profile);
        let cwd = root.path().join("agent-failure-ws");
        fs::create_dir_all(&cwd).unwrap();
        let cwd_text = cwd.canonicalize().unwrap().to_string_lossy().to_string();
        let initial = ScopeSettings {
            project_name: None,
            cwd: Some(cwd_text.clone()),
            agent_id: Some(AgentKind::Claude),
            model: Some("claude-sonnet-5".into()),
            effort: Some("high".into()),
            ..Default::default()
        };
        bridge
            .scope_settings_store()
            .lock()
            .await
            .set("oc_1", initial.clone())
            .unwrap();
        bridge
            .sessions
            .lock()
            .await
            .set_agent("oc_1", AgentKind::Claude, "sess-old", &cwd_text)
            .unwrap();
        let generation = bridge.scope_generation("oc_1");
        let live = bridge.spawn_tracked("oc_1", std::future::pending::<()>());
        let paths = AppPaths::resolve(root.path(), "test").expect("paths");
        sabotage_store_file(&paths.scope_settings_file);

        let outcome = dispatch(
            &bridge,
            &group("/session agent codex"),
            "/session agent codex",
        )
        .await;
        assert!(
            outcome.reply.contains("保存会话设置失败"),
            "{}",
            outcome.reply
        );
        assert_eq!(outcome.effect, CommandEffect::None);
        assert_eq!(
            bridge.scope_settings_store().lock().await.get("oc_1"),
            Some(&initial)
        );
        assert_eq!(
            bridge
                .sessions
                .lock()
                .await
                .raw("oc_1")
                .and_then(|entry| entry.session_id.clone()),
            Some("sess-old".to_string())
        );
        assert_eq!(bridge.scope_generation("oc_1"), generation);
        assert!(
            !live.is_finished(),
            "write failure must not interrupt the run"
        );
        live.abort();
        let _ = live.await;
    }

    #[tokio::test]
    async fn location_commands_roll_back_settings_when_workspace_save_fails() {
        for kind in ["cd", "session_project", "ws_use"] {
            let root = tempfile::tempdir().unwrap();
            let old = root.path().join("old-location");
            let new = root.path().join("new-location");
            fs::create_dir_all(&old).unwrap();
            fs::create_dir_all(&new).unwrap();
            let old_canonical = old.canonicalize().unwrap();
            let old_text = old_canonical.to_string_lossy().to_string();
            let new_canonical = new.canonicalize().unwrap();
            let bridge = test_bridge(root.path(), admin_profile());
            let initial = ScopeSettings {
                project_name: Some("old-project".into()),
                cwd: Some(old_text.clone()),
                agent_id: Some(AgentKind::Claude),
                model: Some("claude-sonnet-5".into()),
                effort: Some("high".into()),
                ..Default::default()
            };
            bridge
                .scope_settings_store()
                .lock()
                .await
                .set("oc_1", initial.clone())
                .unwrap();
            bridge
                .workspace_store()
                .lock()
                .await
                .set("oc_1", &old_canonical)
                .unwrap();
            bridge
                .sessions
                .lock()
                .await
                .set_agent("oc_1", AgentKind::Claude, "sess-old", &old_text)
                .unwrap();
            if kind == "ws_use" {
                bridge
                    .workspace_store()
                    .lock()
                    .await
                    .save_named("main", &new_canonical)
                    .unwrap();
            }
            let live = bridge.spawn_tracked("oc_1", std::future::pending::<()>());
            let paths = AppPaths::resolve(root.path(), "test").expect("paths");
            sabotage_store_file(&paths.workspaces_file);

            let text = match kind {
                "cd" => format!("/cd {}", new.display()),
                "session_project" => format!("/session project {}", new.display()),
                _ => "/ws use main".to_string(),
            };
            let outcome = dispatch(&bridge, &group(&text), &text).await;
            assert!(
                outcome.reply.contains("保存工作目录失败"),
                "{kind}: {}",
                outcome.reply
            );
            assert_eq!(outcome.effect, CommandEffect::None, "{kind}");
            assert_eq!(
                bridge.scope_settings_store().lock().await.get("oc_1"),
                Some(&initial),
                "{kind} must roll back scope settings"
            );
            assert_eq!(
                bridge.workspace_store().lock().await.cwd_for("oc_1"),
                Some(old_text.as_str()),
                "{kind} must keep the old workspace cwd"
            );
            assert_eq!(
                bridge
                    .sessions
                    .lock()
                    .await
                    .raw("oc_1")
                    .and_then(|entry| entry.session_id.clone()),
                Some("sess-old".to_string()),
                "{kind} must preserve the session context"
            );
            assert!(
                !live.is_finished(),
                "{kind} persistence failure must not interrupt the run"
            );
            live.abort();
            let _ = live.await;
        }
    }

    #[tokio::test]
    async fn ws_save_and_remove_roll_back_on_store_failures() {
        // /ws save: project write fails after alias write; alias is rolled back.
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().join("ws-save-cwd");
        fs::create_dir_all(&cwd).unwrap();
        let bridge = test_bridge(root.path(), admin_profile());
        bridge
            .workspace_store()
            .lock()
            .await
            .set("oc_1", cwd.canonicalize().unwrap())
            .unwrap();
        let paths = AppPaths::resolve(root.path(), "test").expect("paths");
        sabotage_store_file(&paths.projects_file);
        let outcome = dispatch(&bridge, &group("/ws save main"), "/ws save main").await;
        assert!(outcome.reply.contains("保存项目失败"), "{}", outcome.reply);
        assert_eq!(outcome.effect, CommandEffect::None);
        let key = scoped_workspace_key("test", None, "oc_1", "main");
        assert!(
            bridge
                .workspace_store()
                .lock()
                .await
                .get_named(&key)
                .is_none()
        );
        assert!(bridge.projects_store().lock().await.get("main").is_none());

        // /ws save: workspace alias write fails first; project store untouched.
        let root2 = tempfile::tempdir().unwrap();
        let cwd2 = root2.path().join("ws-save-cwd2");
        fs::create_dir_all(&cwd2).unwrap();
        let bridge2 = test_bridge(root2.path(), admin_profile());
        bridge2
            .workspace_store()
            .lock()
            .await
            .set("oc_1", cwd2.canonicalize().unwrap())
            .unwrap();
        let paths2 = AppPaths::resolve(root2.path(), "test").expect("paths");
        sabotage_store_file(&paths2.workspaces_file);
        let outcome2 = dispatch(&bridge2, &group("/ws save main"), "/ws save main").await;
        assert!(
            outcome2.reply.contains("保存工作目录别名失败"),
            "{}",
            outcome2.reply
        );
        assert_eq!(outcome2.effect, CommandEffect::None);
        assert!(bridge2.projects_store().lock().await.get("main").is_none());
        assert!(
            bridge2
                .workspace_store()
                .lock()
                .await
                .get_named(&key)
                .is_none()
        );

        // /ws remove: alias removed, then project removal fails; alias restored.
        let root3 = tempfile::tempdir().unwrap();
        let cwd3 = root3.path().join("ws-remove-cwd");
        fs::create_dir_all(&cwd3).unwrap();
        let bridge3 = test_bridge(root3.path(), admin_profile());
        bridge3
            .workspace_store()
            .lock()
            .await
            .set("oc_1", cwd3.canonicalize().unwrap())
            .unwrap();
        let saved = dispatch(&bridge3, &group("/ws save main"), "/ws save main").await;
        assert!(saved.reply.contains("已保存"), "{}", saved.reply);
        let paths3 = AppPaths::resolve(root3.path(), "test").expect("paths");
        sabotage_store_file(&paths3.projects_file);
        let removed = dispatch(&bridge3, &group("/ws remove main"), "/ws remove main").await;
        assert!(removed.reply.contains("删除项目失败"), "{}", removed.reply);
        assert_eq!(removed.effect, CommandEffect::None);
        assert!(
            bridge3
                .workspace_store()
                .lock()
                .await
                .get_named(&key)
                .is_some()
        );
        assert!(bridge3.projects_store().lock().await.get("main").is_some());
    }

    #[tokio::test]
    async fn ws_save_collision_and_remove_ownership_checks() {
        let root = tempfile::tempdir().unwrap();
        let p1 = root.path().join("project-one");
        let p2 = root.path().join("project-two");
        fs::create_dir_all(&p1).unwrap();
        fs::create_dir_all(&p2).unwrap();
        let p1 = p1.canonicalize().unwrap();
        let p2 = p2.canonicalize().unwrap();
        let p1_text = p1.to_string_lossy().to_string();
        let bridge = test_bridge(root.path(), admin_profile());

        bridge
            .workspace_store()
            .lock()
            .await
            .set("oc_a", &p1)
            .unwrap();
        let saved_a = dispatch(
            &bridge,
            &message("group", "oc_a", "ou_admin", "/ws save shared"),
            "/ws save shared",
        )
        .await;
        assert!(saved_a.reply.contains("已保存"), "{}", saved_a.reply);
        assert_eq!(
            bridge
                .projects_store()
                .lock()
                .await
                .get("shared")
                .map(|entry| entry.realpath.clone()),
            Some(p1_text.clone())
        );
        let key_a = scoped_workspace_key("test", None, "oc_a", "shared");
        let key_b = scoped_workspace_key("test", None, "oc_b", "shared");
        let key_c = scoped_workspace_key("test", None, "oc_c", "shared");
        assert!(
            bridge
                .workspace_store()
                .lock()
                .await
                .get_named(&key_a)
                .is_some()
        );

        // Same name at a different path from another scope is rejected.
        bridge
            .workspace_store()
            .lock()
            .await
            .set("oc_b", &p2)
            .unwrap();
        let conflict = dispatch(
            &bridge,
            &message("group", "oc_b", "ou_admin", "/ws save shared"),
            "/ws save shared",
        )
        .await;
        assert!(
            conflict.reply.contains("已被其他路径占用"),
            "{}",
            conflict.reply
        );
        assert_eq!(conflict.effect, CommandEffect::None);
        assert!(
            bridge
                .workspace_store()
                .lock()
                .await
                .get_named(&key_b)
                .is_none()
        );
        assert_eq!(
            bridge
                .projects_store()
                .lock()
                .await
                .get("shared")
                .map(|entry| entry.realpath.clone()),
            Some(p1_text.clone())
        );

        // Same name at the same path is idempotent for another scope.
        bridge
            .workspace_store()
            .lock()
            .await
            .set("oc_b", &p1)
            .unwrap();
        let idempotent = dispatch(
            &bridge,
            &message("group", "oc_b", "ou_admin", "/ws save shared"),
            "/ws save shared",
        )
        .await;
        assert!(idempotent.reply.contains("已保存"), "{}", idempotent.reply);
        assert!(
            bridge
                .workspace_store()
                .lock()
                .await
                .get_named(&key_b)
                .is_some()
        );

        // Removing from a scope without an alias must not delete the global project.
        bridge
            .workspace_store()
            .lock()
            .await
            .set("oc_c", &p2)
            .unwrap();
        let foreign_remove = dispatch(
            &bridge,
            &message("group", "oc_c", "ou_admin", "/ws remove shared"),
            "/ws remove shared",
        )
        .await;
        assert!(
            foreign_remove.reply.contains("未找到工作目录别名"),
            "{}",
            foreign_remove.reply
        );
        assert_eq!(foreign_remove.effect, CommandEffect::None);
        assert!(
            bridge
                .workspace_store()
                .lock()
                .await
                .get_named(&key_c)
                .is_none()
        );
        assert!(bridge.projects_store().lock().await.get("shared").is_some());

        // Removing one scope keeps the project while another scope still has the alias.
        let remove_a = dispatch(
            &bridge,
            &message("group", "oc_a", "ou_admin", "/ws remove shared"),
            "/ws remove shared",
        )
        .await;
        assert!(
            remove_a.reply.contains("已删除工作目录别名"),
            "{}",
            remove_a.reply
        );
        assert!(
            bridge
                .workspace_store()
                .lock()
                .await
                .get_named(&key_a)
                .is_none()
        );
        assert!(
            bridge
                .workspace_store()
                .lock()
                .await
                .get_named(&key_b)
                .is_some()
        );
        assert!(bridge.projects_store().lock().await.get("shared").is_some());

        // A project referenced by another scope's settings is kept on alias removal.
        bridge
            .scope_settings_store()
            .lock()
            .await
            .set(
                "oc_ref",
                ScopeSettings {
                    project_name: Some("shared".into()),
                    cwd: Some(p1_text.clone()),
                    ..Default::default()
                },
            )
            .unwrap();
        let remove_b = dispatch(
            &bridge,
            &message("group", "oc_b", "ou_admin", "/ws remove shared"),
            "/ws remove shared",
        )
        .await;
        assert!(
            remove_b.reply.contains("已删除工作目录别名"),
            "{}",
            remove_b.reply
        );
        assert!(
            bridge
                .workspace_store()
                .lock()
                .await
                .get_named(&key_b)
                .is_none()
        );
        assert!(bridge.projects_store().lock().await.get("shared").is_some());
    }

    use async_trait::async_trait;

    struct FakeOpenCodeAdapter {
        sessions: Vec<larkline_agent::agent_registry::AgentSessionSummary>,
        list_error: Option<String>,
        snapshot: larkline_agent::agent_registry::AgentRuntimeSnapshot,
    }

    #[async_trait]
    impl larkline_agent::agent_registry::AgentAdapter for FakeOpenCodeAdapter {
        fn kind(&self) -> AgentKind {
            AgentKind::Opencode
        }

        async fn availability(&self) -> larkline_agent::agent_registry::AgentAvailability {
            larkline_agent::agent_registry::AgentAvailability::available(std::path::PathBuf::from(
                "/fake/opencode",
            ))
        }

        async fn capabilities(
            &self,
            _project: Option<&Path>,
        ) -> larkline_agent::agent_settings::AgentCapabilities {
            let mut capabilities =
                larkline_agent::agent_settings::static_capabilities(AgentKind::Opencode);
            capabilities.models = vec![
                larkline_agent::agent_settings::default_option(),
                larkline_agent::agent_settings::option("p/m2", "Model 2"),
            ];
            capabilities.efforts = vec![
                larkline_agent::agent_settings::default_option(),
                larkline_agent::agent_settings::option("high", "High"),
            ];
            capabilities
        }

        async fn start_run(
            &self,
            _request: larkline_agent::agent_registry::AgentRunRequest,
        ) -> anyhow::Result<larkline_agent::agent_runner::AgentProcess> {
            Err(anyhow::anyhow!("unused fake adapter start_run"))
        }

        async fn list_sessions(
            &self,
            _cwd: &Path,
        ) -> anyhow::Result<Vec<larkline_agent::agent_registry::AgentSessionSummary>> {
            if let Some(error) = self.list_error.as_deref() {
                return Err(anyhow::anyhow!(error.to_string()));
            }
            Ok(self.sessions.clone())
        }

        fn runtime_snapshot(
            &self,
            _project: Option<&Path>,
            _session_id: Option<&str>,
        ) -> larkline_agent::agent_registry::AgentRuntimeSnapshot {
            self.snapshot.clone()
        }

        async fn close(&self) -> anyhow::Result<()> {
            Ok(())
        }
    }

    fn fake_summary(
        id: &str,
        title: Option<&str>,
        updated_at: Option<i64>,
    ) -> larkline_agent::agent_registry::AgentSessionSummary {
        larkline_agent::agent_registry::AgentSessionSummary {
            id: id.to_string(),
            title: title.map(str::to_string),
            updated_at,
        }
    }

    fn fake_runtime_snapshot(
        running: bool,
    ) -> larkline_agent::agent_registry::AgentRuntimeSnapshot {
        larkline_agent::agent_registry::AgentRuntimeSnapshot {
            runtime_started: Some(running),
            version: Some("opencode test 1.2.3".into()),
            current_model: Some("p/m2".into()),
            current_effort: Some("high".into()),
            config_options: vec![
                larkline_agent::agent_registry::AgentConfigOptionView {
                    id: "model".into(),
                    name: "Model".into(),
                    current: Some("p/m2".into()),
                },
                larkline_agent::agent_registry::AgentConfigOptionView {
                    id: "effort".into(),
                    name: "Effort".into(),
                    current: Some("high".into()),
                },
            ],
        }
    }

    #[tokio::test]
    async fn resume_list_and_use_work_for_opencode_history() {
        let root = tempfile::tempdir().unwrap();
        let bridge = test_bridge(root.path(), admin_profile());
        let cwd = root.path().join("oc-history");
        fs::create_dir_all(&cwd).unwrap();
        let cwd_text = cwd.canonicalize().unwrap().to_string_lossy().to_string();
        bridge
            .scope_settings_store()
            .lock()
            .await
            .set(
                "oc_1",
                ScopeSettings {
                    project_name: None,
                    cwd: Some(cwd_text.clone()),
                    agent_id: Some(AgentKind::Opencode),
                    model: None,
                    effort: None,
                    ..Default::default()
                },
            )
            .unwrap();
        bridge
            .agent_registry()
            .register(Arc::new(FakeOpenCodeAdapter {
                sessions: vec![
                    fake_summary("ses_b", Some("Beta  title"), Some(1_000)),
                    fake_summary("ses_a", Some("Alpha"), Some(2_000)),
                    fake_summary("ses_c", None, None),
                ],
                list_error: None,
                snapshot: fake_runtime_snapshot(false),
            }));

        let listed = dispatch(&bridge, &p2p("/resume 2"), "/resume 2").await;
        assert!(
            listed.reply.contains("当前 agent：OpenCode"),
            "{}",
            listed.reply
        );
        assert!(listed.reply.contains("最近 2 个会话"), "{}", listed.reply);
        assert!(
            listed.reply.contains("1. `ses_a` — Alpha"),
            "{}",
            listed.reply
        );
        assert!(
            listed.reply.contains("2. `ses_b` — Beta title"),
            "{}",
            listed.reply
        );
        assert!(!listed.reply.contains("ses_c"), "{}", listed.reply);

        let group_list = dispatch(&bridge, &group("/resume"), "/resume").await;
        assert!(
            group_list.reply.contains("群聊中不展示历史会话详情"),
            "{}",
            group_list.reply
        );

        let applied = dispatch(&bridge, &group("/resume use ses_c"), "/resume use ses_c").await;
        assert_eq!(applied.reply, RESUME_APPLIED_REPLY);
        assert_eq!(
            bridge
                .sessions
                .lock()
                .await
                .resume_for_agent("oc_1", AgentKind::Opencode, &cwd_text),
            Some("ses_c")
        );
    }

    #[tokio::test]
    async fn resume_list_for_opencode_surfaces_adapter_errors() {
        let root = tempfile::tempdir().unwrap();
        let bridge = test_bridge(root.path(), admin_profile());
        let cwd = root.path().join("oc-history-error");
        fs::create_dir_all(&cwd).unwrap();
        let cwd_text = cwd.canonicalize().unwrap().to_string_lossy().to_string();
        bridge
            .scope_settings_store()
            .lock()
            .await
            .set(
                "oc_1",
                ScopeSettings {
                    project_name: None,
                    cwd: Some(cwd_text),
                    agent_id: Some(AgentKind::Opencode),
                    model: None,
                    effort: None,
                    ..Default::default()
                },
            )
            .unwrap();
        bridge
            .agent_registry()
            .register(Arc::new(FakeOpenCodeAdapter {
                sessions: Vec::new(),
                list_error: Some("OpenCode 不可用：missing binary".into()),
                snapshot: fake_runtime_snapshot(false),
            }));
        let listed = dispatch(&bridge, &p2p("/resume"), "/resume").await;
        assert!(
            listed.reply.contains("无法列出历史会话"),
            "{}",
            listed.reply
        );
        assert!(listed.reply.contains("missing binary"), "{}", listed.reply);
    }

    #[tokio::test]
    async fn session_show_model_validation_and_doctor_expose_dynamic_options_and_runtime_status() {
        let root = tempfile::tempdir().unwrap();
        let bridge = test_bridge(root.path(), admin_profile());
        let cwd = root.path().join("oc-status");
        fs::create_dir_all(&cwd).unwrap();
        let cwd_text = cwd.canonicalize().unwrap().to_string_lossy().to_string();
        bridge
            .scope_settings_store()
            .lock()
            .await
            .set(
                "oc_1",
                ScopeSettings {
                    project_name: None,
                    cwd: Some(cwd_text.clone()),
                    agent_id: Some(AgentKind::Opencode),
                    model: Some("p/m2".into()),
                    effort: Some("high".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        bridge
            .sessions
            .lock()
            .await
            .set_agent("oc_1", AgentKind::Opencode, "sess-123456789", &cwd_text)
            .unwrap();
        bridge
            .agent_registry()
            .register(Arc::new(FakeOpenCodeAdapter {
                sessions: Vec::new(),
                list_error: None,
                snapshot: fake_runtime_snapshot(true),
            }));

        let shown = dispatch(&bridge, &group("/session"), "/session").await;
        for expected in [
            "runtime: running",
            "model 可选: 跟随默认（不指定）, `p/m2`",
            "effort 可选: 跟随默认（不指定）, `high`",
            "config options: model=p/m2, effort=high",
        ] {
            assert!(
                shown.reply.contains(expected),
                "{expected}: {}",
                shown.reply
            );
        }
        assert!(!shown.reply.contains("sess-123456789"));

        let changed = dispatch(
            &bridge,
            &group("/session model p/m2"),
            "/session model p/m2",
        )
        .await;
        assert!(
            changed.reply.contains("会话模型已更新为"),
            "{}",
            changed.reply
        );
        let rejected = dispatch(
            &bridge,
            &group("/session model unknown"),
            "/session model unknown",
        )
        .await;
        assert!(
            rejected.reply.contains("无法修改模型"),
            "{}",
            rejected.reply
        );
        assert!(
            rejected.reply.contains("OpenCode 不支持模型"),
            "{}",
            rejected.reply
        );

        let doctor = dispatch(&bridge, &group("/doctor"), "/doctor").await;
        for expected in [
            "agent: OpenCode (opencode)",
            "agent version: opencode test 1.2.3",
            "runtime: running",
            "session: sess-123… (cwd:",
            "model/effort: p/m2 / high",
            "model options:",
            "config options: model=p/m2, effort=high",
        ] {
            assert!(
                doctor.reply.contains(expected),
                "{expected}: {}",
                doctor.reply
            );
        }
    }
}
