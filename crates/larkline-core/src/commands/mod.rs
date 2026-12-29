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
pub mod router;
pub mod session;
pub mod settings;
pub mod workspace;

pub use common::*;
pub(crate) use common::{COMMAND_TIMEOUT, DIFF_LIMIT, OUTPUT_LIMIT, truncate_output};

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use crate::config::{Access, AgentKind};
use larkline_contract::model::ScopeSettings;
use larkline_contract::model::project::validate_project_name;
use larkline_kernel::domain::message::{ChatType, InboundMessage, MessageSenderType};

use crate::chat::{
    CoreRuntime, message_sender_id, profile_default_workspace, scope_key, validate_cd_target,
};
use larkline_kernel::domain::capabilities::{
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

/// `/reconnect` when the embedding host did not inject connection control.
const RECONNECT_UNAVAILABLE: &str = "⚠️ 当前宿主没有提供进程内连接控制接口；`/reconnect` 仅在 `larkline run` 的长连接进程中可用。\n\
请在工作机上执行 `larkline restart`（托管服务），或停止前台进程后重新运行 `larkline run`。";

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
        return Some(CommandOutcome::reply(ADMIN_DENIED_REPLY));
    }

    let outcome = match canonical {
        "/account" => settings::account::handle_account(bridge, args).await,
        "/agent" => agent::handle_agent(bridge, message, args).await,
        "/cd" => workspace::cd::handle_cd(bridge, message, args).await,
        "/doc" => CommandOutcome::reply(DOC_REPLY),
        "/doctor" => ops::doctor::handle_doctor(bridge, message, args).await,
        "/exit" => ops::exit::handle_exit(args),
        "/invite" => settings::invite::handle_invite(bridge, message, args).await,
        "/clear" | "/reset" => session::clear::handle_clear(bridge, message).await,
        "/new" => session::new::handle_new_session_command(bridge, message, args).await,
        "/ps" => ops::ps::handle_ps(bridge),
        "/reconnect" => ops::reconnect::handle_reconnect(bridge, args),
        "/remove" => settings::remove::handle_remove(bridge, message, args).await,
        "/resume" => session::resume::handle_resume(bridge, message, args).await,
        "/session" => session::handle_session(bridge, message, args).await,
        "/timeout" => session::timeout::handle_timeout(bridge, message, args).await,
        "/lang" => settings::language::handle(bridge, message, args).await,
        "/ws" => workspace::handle_ws(bridge, message, invoked, args).await,
        "/task" => coding::task::handle_task(bridge, message, args).await,
        "/review" => coding::review::handle_review(bridge, message, args).await,
        "/diff" => coding::diff::handle_diff(bridge, message).await,
        "/project" => coding::project::handle_project(bridge, message).await,
        "/test" | "/build" | "/lint" => {
            coding::checks::handle_tool_command(bridge, message, canonical.trim_start_matches('/'))
                .await
        }
        "/pr" => coding::pr::handle_pr(bridge, message, args).await,
        "/ci" => coding::ci::handle_ci(bridge, message).await,
        "/model" | "/models" => session::model::handle_model(bridge, message, args).await,
        "/effort" => session::effort::handle_effort(bridge, message, args).await,
        "/context" => session::context::handle_context(bridge, message).await,
        "/usage" => session::usage::handle_usage(bridge, message).await,
        "/compact" => session::compact::handle_compact(bridge, message, args).await,
        "/permissions" => agent::permissions::handle_permissions(bridge, message).await,
        "/mcp" => agent::mcp::handle_mcp(bridge, message).await,
        "/skills" => agent::skills::handle_skills(bridge, message).await,
        "/memory" => agent::memory::handle_memory(bridge, message).await,
        "/agents" => agent::agents::handle_agents(bridge, message, args).await,
        "/init" => coding::init::handle_init(bridge, message, args).await,
        "/export" => session::export::handle_export(bridge, message, args).await,
        "/plan" => session::plan::handle_plan(bridge, message, args).await,
        "/fork" => session::fork::handle_fork(bridge, message).await,
        "/undo" => session::undo::handle_undo(bridge, message).await,
        _ => return None,
    };
    Some(outcome)
}

/// Human-facing card title for a slash command result card. This is only
/// used for the card preview/summary; command output remains in the body.
pub(crate) fn command_card_title(command: &str) -> &'static str {
    match command {
        "/help" => "📖 命令帮助",
        "/status" => "📊 当前状态",
        "/session" => "⚙️ 会话设置",
        "/pwd" => "📁 当前目录",
        "/cd" => "📁 切换目录",
        "/clear" | "/reset" => "🧹 会话已清理",
        "/new" => "🆕 新建会话",
        "/agent" => "🤖 Agent",
        "/resume" => "📚 历史会话",
        "/task" => "📋 后台任务",
        "/diff" => "🧾 Diff 摘要",
        "/project" => "📦 项目上下文",
        "/test" => "🧪 测试",
        "/build" => "🏗️ 构建",
        "/lint" => "🧹 代码检查",
        "/pr" => "🔀 Pull Request",
        "/ci" => "✅ CI 状态",
        "/ws" | "/work" => "📁 工作目录别名",
        "/timeout" => "⏱️ 探活超时",
        "/config" => "⚙️ 配置",
        "/doctor" => "🩺 自检结果",
        "/account" => "👤 当前应用",
        "/ps" => "🧭 运行状态",
        "/exit" => "🚪 退出指引",
        "/reconnect" => "🔌 重连指引",
        "/doc" => "📄 云文档评论",
        "/invite" | "/remove" => "👥 访问名单",
        "/stop" => "⏹️ 停止任务",
        "/meeting" => "📝 会议",
        "/lang" | "/language" => "🌐 展示语言",
        "/model" | "/models" => "🧠 模型",
        "/effort" => "⚙️ 思考强度",
        "/context" => "📐 当前上下文",
        "/usage" => "📊 用量",
        "/compact" => "🗜️ 上下文压缩",
        "/review" => "🔎 代码审查",
        "/init" => "📝 项目初始化",
        "/permissions" => "🔐 运行权限",
        "/mcp" => "🔌 MCP",
        "/skills" => "🧩 Skills",
        "/memory" => "🧠 Memory / 规则",
        "/export" => "📤 会话导出",
        "/plan" => "🧭 Plan mode",
        "/fork" => "🌿 Fork 会话",
        "/undo" => "↩️ 撤销",
        "/agents" => "🤖 Agent 概览",
        _ => "✨ 命令结果",
    }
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
    let previous = match store.get(scope).await {
        Ok(value) => value,
        Err(err) => return Err(format!("保存会话设置失败：{err}")),
    };
    let mut entry = previous.clone().unwrap_or_default();
    edit(&mut entry);
    if let Err(err) = store.set(scope, entry).await {
        let _ = match previous {
            Some(prev) => store.set(scope, prev).await,
            None => store.remove(scope).await.map(|_| ()),
        };
        return Err(format!("保存会话设置失败：{err}"));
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
    snapshot: &larkline_contract::ports::agent::AgentRuntimeSnapshot,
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
        "(未缓存)".to_string()
    } else {
        parts.join(", ")
    }
}

pub(crate) fn short_path_label(path: &Path, max_chars: usize) -> String {
    larkline_kernel::domain::text::truncate_chars(&path.to_string_lossy(), max_chars)
}

async fn context_status(bridge: &CoreRuntime, scope: &str, agent: AgentKind, cwd: &str) -> String {
    let Ok(Some(entry)) = bridge.sessions.raw(scope).await else {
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

pub use agent::{
    AGENT_USAGE, AgentCommand, agent_kind_label, agent_transport, agent_transport_is_configured,
    parse_agent, parse_provider_id, parse_session_agent,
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
pub use settings::config::{CONFIG_USAGE, PreferenceEdit, parse_config_set};
pub use workspace::{WsCommand, parse_ws};

#[cfg(test)]
mod tests;
