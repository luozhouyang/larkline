//! `/new` session creation: argument parsing, the two-step wizard
//! state machine, server-side revalidation, group provisioning and
//! ScopeSettings/WorkspaceStore/ProjectStore writes.
//!
//! Commands wiring lives in Task 7. This module exposes the Bridge methods it
//! needs:
//!
//! * `Bridge::open_new_session_wizard(context)` sends step 1 of the wizard;
//! * `Bridge::create_new_session(request)` validates and creates directly
//!   (used by `/new <args>`);
//! * `Bridge::handle_new_session_callback(...)` is called by
//!   `run.rs::handle_card_action` for signed `new_session:*` callbacks.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use lark_channel::Card;
use lark_channel::event::CardActionContext;
use lark_channel::message::NormalizedMessage;
use larkline_core::{AgentKind, ScopeSettings, is_valid_project_name, validate_project_name};
use serde_json::Value;

use crate::render::{
    NewSessionCardButton, NewSessionErrorCardInput, NewSessionStep1CardInput,
    NewSessionStep2CardInput, NewSessionSummaryCardInput, new_session_cancelled_card,
    new_session_committed_error_card, new_session_created_card, new_session_error_card,
    new_session_step1_card, new_session_step2_card, new_session_welcome_card,
};
use crate::run::{Bridge, message_sender_id, scope_key, validate_cd_target};
use larkline_agent::agent_settings::{
    AgentOption, default_option, normalize_selection_value, validate_selection,
};
use larkline_core::domain::settings::SettingsSources;
use larkline_lark::chat_provisioner::CreatedChat;
use larkline_lark::reply;

/// Prefix of every wizard card callback action.
pub const NEW_SESSION_ACTION_PREFIX: &str = "new_session:";
/// Stable usage hint shown by the parser and command errors.
pub const NEW_SESSION_USAGE: &str = "用法：/new [群名] [--project <项目名|路径>] [--agent <claude|codex|opencode>] [--model <模型>] [--effort <思考强度>]";
/// Maximum group-name length accepted by the wizard/parser.
pub const MAX_GROUP_NAME_CHARS: usize = 64;
/// Selection action value meaning "follow the agent default".
pub(crate) const DEFAULT_OPTION_ACTION_VALUE: &str = "__default__";

static NEXT_WIZARD_ID: AtomicU64 = AtomicU64::new(1);

fn next_request_id() -> String {
    let id = NEXT_WIZARD_ID.fetch_add(1, Ordering::Relaxed);
    format!("ns{id}")
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// Whether a card action belongs to the `/new` wizard.
pub fn is_new_session_action(action: &str) -> bool {
    action.starts_with(NEW_SESSION_ACTION_PREFIX)
}

/// Parsed `/new` arguments. `None` fields mean "use the wizard/default
/// value"; a model/effort explicitly set to `default` stays `Some("default")`
/// so creation can distinguish it from an omitted flag.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NewSessionArgs {
    pub name: Option<String>,
    pub project: Option<String>,
    pub agent: Option<AgentKind>,
    pub model: Option<String>,
    pub effort: Option<String>,
}

/// Parse `/new` arguments supporting quoted names/paths and
/// `--project`/`--agent`/`--model`/`--effort`.
pub fn parse_new_session_args(input: &str) -> Result<NewSessionArgs, String> {
    let tokens = tokenize_new_session_args(input)?;
    let mut args = NewSessionArgs::default();
    let mut index = 0;
    while index < tokens.len() {
        let token = &tokens[index];
        if token.starts_with("--") {
            let (flag, inline_value) = match token.split_once('=') {
                Some((flag, value)) => (flag, Some(value.to_string())),
                None => (token.as_str(), None),
            };
            if !matches!(flag, "--project" | "--agent" | "--model" | "--effort") {
                return Err(format!(
                    "未知参数 `{flag}`。
{NEW_SESSION_USAGE}"
                ));
            }
            let value = if let Some(value) = inline_value {
                value
            } else {
                index += 1;
                let Some(next) = tokens.get(index) else {
                    return Err(format!(
                        "参数 `{flag}` 缺少值。
{NEW_SESSION_USAGE}"
                    ));
                };
                if next.starts_with("--") {
                    return Err(format!(
                        "参数 `{flag}` 缺少值。
{NEW_SESSION_USAGE}"
                    ));
                }
                next.clone()
            };
            let value = value.trim().to_string();
            if value.is_empty() {
                return Err(format!(
                    "参数 `{flag}` 的值不能为空。
{NEW_SESSION_USAGE}"
                ));
            }
            match flag {
                "--project" => set_flag_once(&mut args.project, value, flag)?,
                "--agent" => {
                    if args.agent.is_some() {
                        return Err(format!(
                            "参数 `--agent` 不能重复指定。
{NEW_SESSION_USAGE}"
                        ));
                    }
                    let parsed = parse_agent_value(&value)?;
                    args.agent = Some(parsed);
                }
                "--model" => set_flag_once(&mut args.model, value, flag)?,
                "--effort" => set_flag_once(&mut args.effort, value, flag)?,
                _ => unreachable!(),
            }
        } else {
            if args.name.is_some() {
                return Err(format!(
                    "只能指定一个会话名称（多余参数：`{token}`）。
{NEW_SESSION_USAGE}"
                ));
            }
            let name = validate_group_name(token).map_err(|error| {
                format!(
                    "{error}
{NEW_SESSION_USAGE}"
                )
            })?;
            args.name = Some(name);
        }
        index += 1;
    }
    Ok(args)
}

fn set_flag_once(slot: &mut Option<String>, value: String, flag: &str) -> Result<(), String> {
    if slot.is_some() {
        return Err(format!(
            "参数 `{flag}` 不能重复指定。
{NEW_SESSION_USAGE}"
        ));
    }
    if value.chars().any(char::is_control) {
        return Err(format!(
            "参数 `{flag}` 的值包含控制字符。
{NEW_SESSION_USAGE}"
        ));
    }
    *slot = Some(value);
    Ok(())
}

fn tokenize_new_session_args(input: &str) -> Result<Vec<String>, String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    for ch in input.chars() {
        match quote {
            Some(active) => {
                if ch == active {
                    quote = None;
                } else {
                    current.push(ch);
                }
            }
            None => {
                if ch == '"' || ch == '\'' {
                    quote = Some(ch);
                    in_token = true;
                } else if ch.is_whitespace() {
                    if in_token {
                        tokens.push(std::mem::take(&mut current));
                        in_token = false;
                    }
                } else {
                    current.push(ch);
                    in_token = true;
                }
            }
        }
    }
    if let Some(active) = quote {
        return Err(format!(
            "参数中的引号（`{active}`）未闭合。
{NEW_SESSION_USAGE}"
        ));
    }
    if in_token {
        tokens.push(current);
    }
    Ok(tokens)
}

fn parse_agent_value(raw: &str) -> Result<AgentKind, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "claude" | "claude-code" | "claude_code" => Ok(AgentKind::Claude),
        "codex" => Ok(AgentKind::Codex),
        "opencode" | "open-code" => Ok(AgentKind::Opencode),
        other => Err(format!(
            "未知的 agent `{other}`；可选：claude、codex、opencode。
{NEW_SESSION_USAGE}"
        )),
    }
}

fn agent_action_value(kind: AgentKind) -> &'static str {
    match kind {
        AgentKind::Claude => "claude",
        AgentKind::Codex => "codex",
        AgentKind::Opencode => "opencode",
    }
}

fn validate_group_name(input: &str) -> Result<String, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("群名不能为空。".to_string());
    }
    if trimmed.chars().count() > MAX_GROUP_NAME_CHARS {
        return Err(format!("群名过长（最多 {MAX_GROUP_NAME_CHARS} 个字符）。"));
    }
    if trimmed.chars().any(char::is_control) {
        return Err("群名不能包含控制字符或换行。".to_string());
    }
    Ok(trimmed.to_string())
}

fn default_group_name(project_label: &str, agent: AgentKind) -> String {
    let raw_base = Path::new(project_label)
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.trim().is_empty())
        .unwrap_or(project_label)
        .trim();
    let base = if raw_base.is_empty() {
        "新会话"
    } else {
        raw_base
    };
    let combined = format!("{base}-{}", agent.binary_name());
    let sanitized: String = combined
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let trimmed = sanitized.trim();
    if trimmed.chars().count() <= MAX_GROUP_NAME_CHARS {
        trimmed.to_string()
    } else {
        trimmed.chars().take(MAX_GROUP_NAME_CHARS).collect()
    }
}

/// A parsed wizard callback action. The action string embeds the operation,
/// request id and selected value, and is bound by the callback token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WizardAction {
    Next { request_id: String },
    Back { request_id: String },
    Cancel { request_id: String },
    Confirm { request_id: String },
    Retry { request_id: String },
    SelectProject { request_id: String, value: String },
    SelectAgent { request_id: String, value: String },
    SelectModel { request_id: String, value: String },
    SelectEffort { request_id: String, value: String },
}

impl WizardAction {
    pub fn request_id(&self) -> &str {
        match self {
            Self::Next { request_id }
            | Self::Back { request_id }
            | Self::Cancel { request_id }
            | Self::Confirm { request_id }
            | Self::Retry { request_id }
            | Self::SelectProject { request_id, .. }
            | Self::SelectAgent { request_id, .. }
            | Self::SelectModel { request_id, .. }
            | Self::SelectEffort { request_id, .. } => request_id,
        }
    }

    pub fn encode(&self) -> String {
        let (op, request_id, value) = match self {
            Self::Next { request_id } => ("next", request_id, None),
            Self::Back { request_id } => ("back", request_id, None),
            Self::Cancel { request_id } => ("cancel", request_id, None),
            Self::Confirm { request_id } => ("confirm", request_id, None),
            Self::Retry { request_id } => ("retry", request_id, None),
            Self::SelectProject { request_id, value } => {
                ("select_project", request_id, Some(value))
            }
            Self::SelectAgent { request_id, value } => ("select_agent", request_id, Some(value)),
            Self::SelectModel { request_id, value } => ("select_model", request_id, Some(value)),
            Self::SelectEffort { request_id, value } => ("select_effort", request_id, Some(value)),
        };
        match value {
            Some(value) => format!("new_session:{op}:{request_id}:{value}"),
            None => format!("new_session:{op}:{request_id}"),
        }
    }

    pub fn parse(action: &str) -> Option<Self> {
        let rest = action.strip_prefix(NEW_SESSION_ACTION_PREFIX)?;
        let mut parts = rest.splitn(3, ':');
        let op = parts.next()?;
        let request_id = parts.next()?.to_string();
        if request_id.is_empty() {
            return None;
        }
        let value = parts.next();
        match op {
            "next" if value.is_none() => Some(Self::Next { request_id }),
            "back" if value.is_none() => Some(Self::Back { request_id }),
            "cancel" if value.is_none() => Some(Self::Cancel { request_id }),
            "confirm" if value.is_none() => Some(Self::Confirm { request_id }),
            "retry" if value.is_none() => Some(Self::Retry { request_id }),
            "select_project" => {
                value
                    .filter(|value| !value.is_empty())
                    .map(|value| Self::SelectProject {
                        request_id,
                        value: value.to_string(),
                    })
            }
            "select_agent" => {
                value
                    .filter(|value| !value.is_empty())
                    .map(|value| Self::SelectAgent {
                        request_id,
                        value: value.to_string(),
                    })
            }
            "select_model" => {
                value
                    .filter(|value| !value.is_empty())
                    .map(|value| Self::SelectModel {
                        request_id,
                        value: value.to_string(),
                    })
            }
            "select_effort" => {
                value
                    .filter(|value| !value.is_empty())
                    .map(|value| Self::SelectEffort {
                        request_id,
                        value: value.to_string(),
                    })
            }
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WizardStep {
    Step1,
    Step2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WizardState {
    Pending,
    Creating,
    Done,
    Failed,
    /// The group chat was created successfully but a later settings persistence
    /// step failed. Terminal: never retried and never calls create_group again.
    Committed,
}

/// Pending wizard record stored by request id.
#[derive(Debug, Clone)]
pub struct PendingWizard {
    pub request_id: String,
    pub operator: String,
    pub scope: String,
    pub chat_id: String,
    pub source_message_id: Option<String>,
    pub step: WizardStep,
    /// Display label: a saved project name or a canonical path.
    pub selected_project: Option<String>,
    /// Canonical validated directory for the selected project.
    pub selected_cwd: Option<String>,
    /// Optional name to save a custom path as in ProjectStore.
    pub save_project_name: Option<String>,
    pub selected_agent: AgentKind,
    pub selected_model: Option<String>,
    pub selected_effort: Option<String>,
    /// Custom group name; `None` derives the default from project/agent.
    pub group_name: Option<String>,
    pub state: WizardState,
    pub error: Option<String>,
    pub created_chat: Option<CreatedChat>,
    pub card_message_id: Option<String>,
}

/// Atomic rejection reasons for wizard state transitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrokerRejection {
    NotFound,
    Mismatch,
    Creating,
    Done,
    WrongStep,
}

/// In-memory wizard broker held by the Bridge. State transitions run under
/// one lock so repeated confirm clicks observe `creating`/`done` atomically.
#[derive(Debug, Default)]
pub struct NewSessionBroker {
    wizards: StdMutex<HashMap<String, PendingWizard>>,
}

impl NewSessionBroker {
    pub fn insert(&self, wizard: PendingWizard) {
        self.lock().insert(wizard.request_id.clone(), wizard);
    }

    pub fn get(&self, request_id: &str) -> Option<PendingWizard> {
        self.lock().get(request_id).cloned()
    }

    pub fn pending_len(&self) -> usize {
        self.lock().len()
    }

    pub fn set_card_message_id(&self, request_id: &str, message_id: String) {
        if let Some(wizard) = self.lock().get_mut(request_id) {
            wizard.card_message_id = Some(message_id);
        }
    }

    pub fn remove_any(&self, request_id: &str) -> Option<PendingWizard> {
        self.lock().remove(request_id)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, PendingWizard>> {
        self.wizards
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn identity_matches(
        wizard: &PendingWizard,
        operator: &str,
        scope: &str,
        chat_id: &str,
    ) -> bool {
        wizard.operator == operator && wizard.scope == scope && wizard.chat_id == chat_id
    }

    pub fn snapshot(
        &self,
        request_id: &str,
        operator: &str,
        scope: &str,
        chat_id: &str,
    ) -> Result<PendingWizard, BrokerRejection> {
        let guard = self.lock();
        let wizard = guard.get(request_id).ok_or(BrokerRejection::NotFound)?;
        if !Self::identity_matches(wizard, operator, scope, chat_id) {
            return Err(BrokerRejection::Mismatch);
        }
        Ok(wizard.clone())
    }

    /// Mutate an editable (`pending`/`failed`) wizard atomically.
    pub fn update_editable<F>(
        &self,
        request_id: &str,
        operator: &str,
        scope: &str,
        chat_id: &str,
        update: F,
    ) -> Result<PendingWizard, BrokerRejection>
    where
        F: FnOnce(&mut PendingWizard) -> Result<(), String>,
    {
        let mut guard = self.lock();
        let wizard = guard.get_mut(request_id).ok_or(BrokerRejection::NotFound)?;
        if !Self::identity_matches(wizard, operator, scope, chat_id) {
            return Err(BrokerRejection::Mismatch);
        }
        match wizard.state {
            WizardState::Creating => return Err(BrokerRejection::Creating),
            WizardState::Done | WizardState::Committed => return Err(BrokerRejection::Done),
            WizardState::Pending | WizardState::Failed => {}
        }
        update(wizard).map_err(|_| BrokerRejection::Mismatch)?;
        Ok(wizard.clone())
    }

    /// Atomically transition `pending`/`failed` -> `creating`. Only one
    /// caller can win; repeated clicks get `Creating`/`Done`.
    pub fn begin_create(
        &self,
        request_id: &str,
        operator: &str,
        scope: &str,
        chat_id: &str,
    ) -> Result<PendingWizard, BrokerRejection> {
        let mut guard = self.lock();
        let wizard = guard.get_mut(request_id).ok_or(BrokerRejection::NotFound)?;
        if !Self::identity_matches(wizard, operator, scope, chat_id) {
            return Err(BrokerRejection::Mismatch);
        }
        match wizard.state {
            WizardState::Creating => return Err(BrokerRejection::Creating),
            WizardState::Done | WizardState::Committed => return Err(BrokerRejection::Done),
            WizardState::Pending | WizardState::Failed => {}
        }
        if wizard.step != WizardStep::Step2 {
            return Err(BrokerRejection::WrongStep);
        }
        wizard.state = WizardState::Creating;
        wizard.error = None;
        Ok(wizard.clone())
    }

    /// Record that the group chat was created successfully. This is terminal
    /// for provisioning: no later state can call `create_group` again.
    pub fn mark_committed(&self, request_id: &str, created: CreatedChat) -> Option<PendingWizard> {
        let mut guard = self.lock();
        let wizard = guard.get_mut(request_id)?;
        if wizard.state != WizardState::Creating {
            return None;
        }
        wizard.state = WizardState::Committed;
        wizard.error = None;
        wizard.created_chat = Some(created);
        Some(wizard.clone())
    }

    /// Attach a terminal persistence error to an already-committed wizard.
    pub fn set_committed_error(&self, request_id: &str, error: String) -> Option<PendingWizard> {
        let mut guard = self.lock();
        let wizard = guard.get_mut(request_id)?;
        if wizard.state != WizardState::Committed {
            return None;
        }
        wizard.error = Some(error);
        Some(wizard.clone())
    }

    pub fn mark_failed(&self, request_id: &str, error: String) -> Option<PendingWizard> {
        let mut guard = self.lock();
        let wizard = guard.get_mut(request_id)?;
        if wizard.state != WizardState::Creating {
            return None;
        }
        wizard.state = WizardState::Failed;
        wizard.error = Some(error);
        Some(wizard.clone())
    }

    pub fn mark_done(&self, request_id: &str, created: CreatedChat) -> Option<PendingWizard> {
        let mut guard = self.lock();
        let wizard = guard.get_mut(request_id)?;
        if !matches!(wizard.state, WizardState::Creating | WizardState::Committed) {
            return None;
        }
        wizard.state = WizardState::Done;
        wizard.error = None;
        wizard.created_chat = Some(created);
        Some(wizard.clone())
    }

    pub fn cancel(
        &self,
        request_id: &str,
        operator: &str,
        scope: &str,
        chat_id: &str,
    ) -> Result<PendingWizard, BrokerRejection> {
        let mut guard = self.lock();
        let Some(wizard) = guard.get(request_id) else {
            return Err(BrokerRejection::NotFound);
        };
        if !Self::identity_matches(wizard, operator, scope, chat_id) {
            return Err(BrokerRejection::Mismatch);
        }
        match wizard.state {
            WizardState::Creating => return Err(BrokerRejection::Creating),
            WizardState::Done | WizardState::Committed => return Err(BrokerRejection::Done),
            WizardState::Pending | WizardState::Failed => {}
        }
        guard.remove(request_id).ok_or(BrokerRejection::NotFound)
    }
}

/// Source-session context for opening a wizard or creating directly.
#[derive(Debug, Clone)]
pub struct NewSessionContext {
    /// Source scope (`chatId` or `chatId:threadId`).
    pub scope: String,
    /// Source chat id (card carrier chat).
    pub chat_id: String,
    pub source_message_id: Option<String>,
    pub operator: String,
}

impl NewSessionContext {
    pub fn from_message(message: &NormalizedMessage) -> Self {
        Self {
            scope: scope_key(message),
            chat_id: message.chat_id.clone(),
            source_message_id: (!message.message_id.is_empty()).then(|| message.message_id.clone()),
            operator: message_sender_id(message).to_string(),
        }
    }
}

/// Direct creation request (used by `/new <args>`).
#[derive(Debug, Clone, Default)]
pub struct NewSessionRequest {
    pub operator: String,
    pub scope: String,
    pub chat_id: String,
    pub source_message_id: Option<String>,
    pub group_name: Option<String>,
    /// Saved project name or absolute/`~` path.
    pub project: Option<String>,
    pub save_project_name: Option<String>,
    pub agent: Option<AgentKind>,
    pub model: Option<String>,
    pub effort: Option<String>,
}

impl NewSessionRequest {
    pub fn from_context(context: &NewSessionContext) -> Self {
        Self {
            operator: context.operator.clone(),
            scope: context.scope.clone(),
            chat_id: context.chat_id.clone(),
            source_message_id: context.source_message_id.clone(),
            ..Self::default()
        }
    }

    pub fn with_args(mut self, args: NewSessionArgs) -> Self {
        self.group_name = args.name;
        self.project = args.project;
        self.agent = args.agent;
        self.model = args.model;
        self.effort = args.effort;
        self
    }
}

/// Sent-wizard handle returned to the command layer.
#[derive(Debug, Clone)]
pub struct NewSessionOpened {
    pub request_id: String,
    pub message_id: String,
}

/// Result of a successful session creation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewSessionCreated {
    pub chat_id: String,
    pub group_name: String,
    pub project_name: Option<String>,
    pub project_label: String,
    pub cwd: PathBuf,
    pub agent: AgentKind,
    pub model: Option<String>,
    pub effort: Option<String>,
}

#[derive(Debug, Clone)]
struct EffectiveDefaults {
    project_name: Option<String>,
    cwd: PathBuf,
    agent: AgentKind,
    model: Option<String>,
    effort: Option<String>,
}

#[derive(Debug, Clone)]
struct ProjectSave {
    name: String,
    path: String,
    realpath: String,
}

#[derive(Debug, Clone)]
struct ResolvedProject {
    name: Option<String>,
    label: String,
    canonical: PathBuf,
    save: Option<ProjectSave>,
}

#[derive(Debug, Clone)]
struct ResolvedNewSession {
    operator: String,
    source_scope: String,
    source_chat_id: String,
    source_message_id: Option<String>,
    group_name: String,
    project: ResolvedProject,
    agent: AgentKind,
    model: Option<String>,
    effort: Option<String>,
}

/// Validate a user-supplied project path, reusing the `/cd` path rules.
fn validate_project_path(input: &str) -> Result<PathBuf, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("项目路径不能为空。".to_string());
    }
    match validate_cd_target(trimmed) {
        Ok(path) => Ok(path),
        Err(error) => {
            if error.contains("/cd") {
                Err(format!(
                    "项目路径无效：请使用绝对路径或 `~/子路径`（`{trimmed}`）。"
                ))
            } else {
                Err(format!("项目路径无效：{error}"))
            }
        }
    }
}

fn broker_rejection_message(rejection: BrokerRejection) -> String {
    match rejection {
        BrokerRejection::NotFound => "该向导已失效，请重新发送 /new 打开创建向导。".to_string(),
        BrokerRejection::Mismatch | BrokerRejection::WrongStep => {
            "操作已失效，请重新发起。".to_string()
        }
        BrokerRejection::Creating => "正在创建会话，请稍候。".to_string(),
        BrokerRejection::Done => "已创建，请勿重复操作。".to_string(),
    }
}

fn blocked_state_message(state: WizardState) -> Option<String> {
    match state {
        WizardState::Creating => Some("正在创建会话，请稍候。".to_string()),
        WizardState::Done => Some("会话已创建，请勿重复操作。".to_string()),
        WizardState::Committed => {
            Some("群聊已创建，请勿重复创建或修改；会话设置保存失败，请检查错误信息。".to_string())
        }
        WizardState::Pending | WizardState::Failed => None,
    }
}

fn option_label(options: &[AgentOption], selected: Option<&str>) -> String {
    options
        .iter()
        .find(|option| option.id.as_deref() == selected)
        .map(|option| option.label.clone())
        .or_else(|| selected.map(str::to_string))
        .unwrap_or_else(|| "跟随默认".to_string())
}

#[allow(clippy::too_many_arguments)]
fn persistence_failure_message(
    resolved: &ResolvedNewSession,
    chat_id: &str,
    failed_detail: &str,
    project_expected: bool,
    preexisting: &[&'static str],
    written: &[&'static str],
    rollback_notes: &[String],
    skipped_notes: &[String],
) -> String {
    let mut saved: Vec<&str> = Vec::new();
    for label in preexisting.iter().chain(written.iter()) {
        if !saved.contains(label) {
            saved.push(label);
        }
    }
    let mut not_saved: Vec<&str> = Vec::new();
    if project_expected && !saved.contains(&"项目记录") {
        not_saved.push("项目记录");
    }
    if !saved.contains(&"会话设置") {
        not_saved.push("会话设置");
    }
    if !saved.contains(&"工作目录") {
        not_saved.push("工作目录");
    }
    let chat_display = if chat_id.trim().is_empty() {
        "未知"
    } else {
        chat_id.trim()
    };
    let saved_text = if saved.is_empty() {
        "无".to_string()
    } else {
        saved.join("、")
    };
    let not_saved_text = if not_saved.is_empty() {
        "无".to_string()
    } else {
        not_saved.join("、")
    };
    let mut message = format!(
        "群聊「{}」已创建（群 ID：{chat_display}），但保存会话设置失败：{failed_detail}。已保存：{saved_text}；未保存：{not_saved_text}。",
        resolved.group_name,
    );
    if !rollback_notes.is_empty() {
        message.push_str(&format!("回滚：{}。", rollback_notes.join("；")));
    }
    if !skipped_notes.is_empty() {
        message.push_str(&format!("{}。", skipped_notes.join("；")));
    }
    message
        .push_str("群聊已创建，请勿重复创建；可在该群使用 /session 手动配置或检查存储权限后修复。");
    message
}

impl Bridge {
    /// Open the two-step wizard in the source conversation.
    pub async fn open_new_session_wizard(
        &self,
        context: NewSessionContext,
    ) -> Result<NewSessionOpened, String> {
        let operator = context.operator.trim().to_string();
        let scope = context.scope.trim().to_string();
        let chat_id = context.chat_id.trim().to_string();
        if operator.is_empty() || scope.is_empty() || chat_id.is_empty() {
            return Err("无法确定会话发起人或来源会话，不能打开创建向导。".to_string());
        }
        let defaults = self.effective_defaults(&scope).await;
        let default_project = self
            .resolve_default_project(defaults.project_name.as_deref(), &defaults.cwd)
            .await
            .ok();
        let request_id = next_request_id();
        let pending = PendingWizard {
            request_id: request_id.clone(),
            operator,
            scope: scope.clone(),
            chat_id: chat_id.clone(),
            source_message_id: context.source_message_id.clone(),
            step: WizardStep::Step1,
            selected_project: default_project
                .as_ref()
                .map(|project| project.label.clone()),
            selected_cwd: default_project
                .as_ref()
                .map(|project| project.canonical.to_string_lossy().to_string()),
            save_project_name: None,
            selected_agent: defaults.agent,
            selected_model: defaults.model,
            selected_effort: defaults.effort,
            group_name: None,
            state: WizardState::Pending,
            error: None,
            created_chat: None,
            card_message_id: None,
        };
        self.new_session_broker().insert(pending.clone());
        let card_value = match self.render_wizard_step1_card(&pending, None).await {
            Ok(card) => card,
            Err(error) => {
                self.new_session_broker().remove_any(&request_id);
                return Err(error);
            }
        };
        let card =
            Card::from_value(card_value).map_err(|error| format!("创建向导卡片无效：{error}"))?;
        let sent = reply::send_card(
            &*self.transport,
            &scope,
            &chat_id,
            context.source_message_id.as_deref(),
            &card,
        )
        .await;
        match sent {
            Ok(message_id) => {
                self.new_session_broker()
                    .set_card_message_id(&request_id, message_id.0.clone());
                Ok(NewSessionOpened {
                    request_id,
                    message_id: message_id.0,
                })
            }
            Err(error) => {
                self.new_session_broker().remove_any(&request_id);
                Err(format!("发送创建向导卡片失败：{error}"))
            }
        }
    }

    /// Validate and create a session directly from parsed `/new` arguments.
    ///
    /// On success this writes the new scope's settings, sends the welcome card
    /// to the new group and replies in the source conversation. Provisioning or
    /// validation failures write nothing and return the error. If the group was
    /// created but persisting settings failed, the returned error describes the
    /// committed group, the partial state and any rollback; callers must not
    /// retry creation automatically.
    pub async fn create_new_session(
        &self,
        request: NewSessionRequest,
    ) -> Result<NewSessionCreated, String> {
        let resolved = self.resolve_request_selection(&request).await?;
        let provisioned = self.provision_new_session_group(&resolved).await?;
        let created = self.new_session_created_value(&resolved, &provisioned.chat_id);
        self.persist_new_session_stores(&resolved, &created.chat_id)
            .await?;
        self.send_new_session_success_effects(&resolved, &created)
            .await;
        Ok(created)
    }

    /// Handle a signed `new_session:*` callback. Called from
    /// `run.rs::handle_card_action` and available for tests.
    pub async fn handle_new_session_callback(
        &self,
        action_value: &Value,
        card_context: Option<&CardActionContext>,
        clicker: &str,
    ) -> Option<String> {
        self.handle_new_session_callback_with_form(action_value, None, card_context, clicker)
            .await
    }

    pub(crate) async fn handle_new_session_callback_with_form(
        &self,
        action_value: &Value,
        form_value: Option<&Value>,
        card_context: Option<&CardActionContext>,
        clicker: &str,
    ) -> Option<String> {
        let value = action_value.as_object()?;
        let action_name = value.get("action")?.as_str()?;
        if !is_new_session_action(action_name) {
            return None;
        }
        let scope = value
            .get("scope")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let operator = value
            .get("operator")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let request_id = value
            .get("request_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let token = value
            .get("token")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if scope.is_empty() || operator.is_empty() || request_id.is_empty() {
            return Some("操作已失效，请重新发起。".to_string());
        }
        if !self.callback_tokens().verify(scope, action_name, token) {
            tracing::warn!(
                scope,
                action_name,
                "rejected new-session wizard callback with bad token"
            );
            return Some("操作已失效，请重新发起。".to_string());
        }
        let Some(action) = WizardAction::parse(action_name) else {
            return Some("操作已失效，请重新发起。".to_string());
        };
        if action.request_id() != request_id {
            return Some("操作已失效，请重新发起。".to_string());
        }
        if clicker.is_empty() || clicker != operator {
            return Some("只有发起本次会话创建的用户可以操作。".to_string());
        }
        let clicked_chat = card_context
            .and_then(|context| context.open_chat_id.as_deref())
            .unwrap_or_default();
        let Some(snapshot) = self.new_session_broker().get(request_id) else {
            return Some("该向导已失效，请重新发送 /new 打开创建向导。".to_string());
        };
        if snapshot.operator != operator || snapshot.scope != scope {
            return Some("操作已失效，请重新发起。".to_string());
        }
        if clicked_chat.is_empty() || clicked_chat != snapshot.chat_id {
            tracing::warn!(
                scope,
                clicked_chat,
                expected_chat = %snapshot.chat_id,
                "rejected new-session wizard callback from another chat"
            );
            return Some("操作已失效，请重新发起。".to_string());
        }
        if let Some(blocked) = blocked_state_message(snapshot.state) {
            return Some(blocked);
        }

        match action {
            WizardAction::Next { .. } => {
                self.handle_wizard_next(
                    request_id,
                    operator,
                    scope,
                    &snapshot,
                    form_value,
                    card_context,
                )
                .await
            }
            WizardAction::SelectProject { value, .. } => {
                self.handle_wizard_select_project(
                    request_id,
                    operator,
                    scope,
                    &snapshot,
                    &value,
                    card_context,
                )
                .await
            }
            WizardAction::SelectAgent { value, .. } => {
                self.handle_wizard_select_agent(
                    request_id,
                    operator,
                    scope,
                    &snapshot,
                    &value,
                    card_context,
                )
                .await
            }
            WizardAction::SelectModel { value, .. } => {
                self.handle_wizard_select_model(
                    request_id,
                    operator,
                    scope,
                    &snapshot,
                    &value,
                    card_context,
                )
                .await
            }
            WizardAction::SelectEffort { value, .. } => {
                self.handle_wizard_select_effort(
                    request_id,
                    operator,
                    scope,
                    &snapshot,
                    &value,
                    card_context,
                )
                .await
            }
            WizardAction::Back { .. } => {
                self.handle_wizard_back(request_id, operator, scope, &snapshot, card_context)
                    .await
            }
            WizardAction::Cancel { .. } => {
                self.handle_wizard_cancel(request_id, operator, scope, &snapshot, card_context)
                    .await
            }
            WizardAction::Confirm { .. } | WizardAction::Retry { .. } => {
                self.handle_wizard_confirm(request_id, operator, scope, &snapshot, card_context)
                    .await
            }
        }
    }

    async fn effective_defaults(&self, scope: &str) -> EffectiveDefaults {
        let profile = self.live_profile();
        let effective = {
            let workspaces = self.workspace_store().lock().await;
            let projects = self.projects_store().lock().await;
            let scope_settings = self.scope_settings_store().lock().await;
            let sources = SettingsSources::new(
                &profile,
                &workspaces,
                &projects,
                &scope_settings,
                &self.app_paths().default_workspace_dir,
            );
            sources.resolve(scope, false, None)
        };
        EffectiveDefaults {
            project_name: effective.project_name,
            cwd: effective.cwd,
            agent: effective.agent,
            model: effective.model,
            effort: effective.effort,
        }
    }

    async fn resolve_default_project(
        &self,
        project_name: Option<&str>,
        cwd: &Path,
    ) -> Result<ResolvedProject, String> {
        if let Some(name) = project_name.filter(|name| !name.trim().is_empty()) {
            let exists = self.projects_store().lock().await.get(name).is_some();
            if exists {
                return self.resolve_project_input(name, None).await;
            }
        }
        let cwd_text = cwd.to_string_lossy().to_string();
        if validate_project_path(&cwd_text).is_ok() {
            return self.resolve_project_input(&cwd_text, None).await;
        }
        if cwd.is_absolute() && std::fs::create_dir_all(cwd).is_ok() {
            return self.resolve_project_input(&cwd_text, None).await;
        }
        Err(format!("默认工作目录不可用：`{}`", cwd.display()))
    }

    async fn resolve_project_input(
        &self,
        input: &str,
        explicit_save_name: Option<&str>,
    ) -> Result<ResolvedProject, String> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err("项目路径不能为空。".to_string());
        }
        let saved_entry = self.projects_store().lock().await.get(trimmed).cloned();
        if let Some(entry) = saved_entry {
            let canonical = validate_project_path(&entry.realpath)
                .map_err(|error| format!("项目 `{}` 的路径不可用：{error}", entry.name))?;
            return Ok(ResolvedProject {
                name: Some(entry.name.clone()),
                label: entry.name.clone(),
                canonical,
                save: None,
            });
        }
        let canonical = validate_project_path(trimmed)?;
        let canonical_text = canonical.to_string_lossy().to_string();
        let existing_match = {
            let projects = self.projects_store().lock().await;
            projects
                .entries()
                .values()
                .find(|entry| {
                    validate_project_path(&entry.realpath).ok().as_deref()
                        == Some(canonical.as_path())
                        || entry.realpath == canonical_text
                })
                .cloned()
        };
        if let Some(entry) = existing_match {
            return Ok(ResolvedProject {
                name: Some(entry.name.clone()),
                label: entry.name.clone(),
                canonical,
                save: None,
            });
        }

        let explicit = explicit_save_name
            .map(str::trim)
            .filter(|name| !name.is_empty());
        if let Some(name) = explicit {
            validate_project_name(name).map_err(|error| format!("项目名无效：{error}"))?;
        }
        let derived = canonical
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::trim)
            .filter(|name| is_valid_project_name(name))
            .map(str::to_string);
        let candidate = explicit.map(str::to_string).or(derived);
        let mut name = None;
        let mut label = canonical_text.clone();
        let mut save = None;
        if let Some(candidate) = candidate {
            let existing = self.projects_store().lock().await.get(&candidate).cloned();
            match existing {
                Some(entry) if entry.realpath == canonical_text => {
                    name = Some(candidate.clone());
                    label = candidate;
                }
                Some(_) if explicit.is_some() => {
                    return Err(format!(
                        "项目名 `{candidate}` 已被其他路径占用，请换一个名称。"
                    ));
                }
                Some(_) => {}
                None => {
                    name = Some(candidate.clone());
                    label = candidate.clone();
                    save = Some(ProjectSave {
                        name: candidate,
                        path: trimmed.to_string(),
                        realpath: canonical_text.clone(),
                    });
                }
            }
        }
        Ok(ResolvedProject {
            name,
            label,
            canonical,
            save,
        })
    }

    async fn resolve_pending_project(
        &self,
        wizard: &PendingWizard,
    ) -> Result<ResolvedProject, String> {
        if let Some(project) = wizard
            .selected_project
            .as_deref()
            .filter(|value| !value.trim().is_empty())
        {
            let saved = self.projects_store().lock().await.get(project).is_some();
            if saved {
                return self.resolve_project_input(project, None).await;
            }
        }
        if let Some(cwd) = wizard
            .selected_cwd
            .as_deref()
            .filter(|value| !value.trim().is_empty())
        {
            return self
                .resolve_project_input(cwd, wizard.save_project_name.as_deref())
                .await;
        }
        if let Some(project) = wizard
            .selected_project
            .as_deref()
            .filter(|value| !value.trim().is_empty())
        {
            return self
                .resolve_project_input(project, wizard.save_project_name.as_deref())
                .await;
        }
        Err("请选择项目或填写项目路径。".to_string())
    }

    async fn revalidate_wizard_selection(
        &self,
        wizard: &PendingWizard,
    ) -> Result<ResolvedNewSession, String> {
        let project = self.resolve_pending_project(wizard).await?;
        let caps = self
            .agent_registry()
            .capabilities(wizard.selected_agent, Some(project.canonical.as_path()))
            .await;
        let validated = validate_selection(
            &caps,
            wizard.selected_model.as_deref(),
            wizard.selected_effort.as_deref(),
        )
        .map_err(|error| error.to_string())?;
        let group_name = match wizard
            .group_name
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            Some(name) => validate_group_name(name)?,
            None => default_group_name(&project.label, validated.agent),
        };
        Ok(ResolvedNewSession {
            operator: wizard.operator.trim().to_string(),
            source_scope: wizard.scope.clone(),
            source_chat_id: wizard.chat_id.clone(),
            source_message_id: wizard.source_message_id.clone(),
            group_name,
            project,
            agent: validated.agent,
            model: validated.model,
            effort: validated.effort,
        })
    }

    async fn resolve_request_selection(
        &self,
        request: &NewSessionRequest,
    ) -> Result<ResolvedNewSession, String> {
        let operator = request.operator.trim().to_string();
        if operator.is_empty() {
            return Err("无法确定会话发起人，无法创建群聊。".to_string());
        }
        let scope = request.scope.trim().to_string();
        let chat_id = request.chat_id.trim().to_string();
        if scope.is_empty() || chat_id.is_empty() {
            return Err("无法确定来源会话。".to_string());
        }
        let defaults = self.effective_defaults(&scope).await;
        let project = match request
            .project
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            Some(project) => {
                self.resolve_project_input(project, request.save_project_name.as_deref())
                    .await?
            }
            None => {
                self.resolve_default_project(defaults.project_name.as_deref(), &defaults.cwd)
                    .await?
            }
        };
        let agent = request.agent.unwrap_or(defaults.agent);
        let caps = self
            .agent_registry()
            .capabilities(agent, Some(project.canonical.as_path()))
            .await;
        if !caps.available {
            let error = validate_selection(&caps, None, None)
                .err()
                .map(|error| error.to_string())
                .unwrap_or_else(|| format!("{} 当前不可用", agent.display_name()));
            return Err(error);
        }
        let explicit_model = request.model.as_deref().map(normalize_selection_value);
        let explicit_effort = request.effort.as_deref().map(normalize_selection_value);
        let desired_model = match explicit_model {
            Some(value) => value,
            None => defaults.model.filter(|model| caps.has_model(model)),
        };
        let desired_effort = match explicit_effort {
            Some(value) => value,
            None => defaults.effort.filter(|effort| caps.has_effort(effort)),
        };
        let validated =
            validate_selection(&caps, desired_model.as_deref(), desired_effort.as_deref())
                .map_err(|error| error.to_string())?;
        let group_name = match request
            .group_name
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            Some(name) => validate_group_name(name)?,
            None => default_group_name(&project.label, validated.agent),
        };
        Ok(ResolvedNewSession {
            operator,
            source_scope: scope,
            source_chat_id: chat_id,
            source_message_id: request.source_message_id.clone(),
            group_name,
            project,
            agent: validated.agent,
            model: validated.model,
            effort: validated.effort,
        })
    }

    /// Provision only: create the Feishu group chat. Errors here mean no group
    /// exists, so callers may treat them as retryable.
    async fn provision_new_session_group(
        &self,
        resolved: &ResolvedNewSession,
    ) -> Result<CreatedChat, String> {
        let operator = resolved.operator.trim();
        if operator.is_empty() {
            return Err("无法确定会话发起人 open_id，无法创建群聊。".to_string());
        }
        let provisioner = self.chat_provisioner();
        let created = provisioner
            .create_group(&resolved.group_name, &[operator.to_string()])
            .await?;
        Ok(CreatedChat {
            chat_id: created.chat_id.trim().to_string(),
            name: if created.name.trim().is_empty() {
                resolved.group_name.clone()
            } else {
                created.name.trim().to_string()
            },
        })
    }

    fn new_session_created_value(
        &self,
        resolved: &ResolvedNewSession,
        chat_id: &str,
    ) -> NewSessionCreated {
        NewSessionCreated {
            chat_id: chat_id.to_string(),
            group_name: resolved.group_name.clone(),
            project_name: resolved.project.name.clone(),
            project_label: resolved.project.label.clone(),
            cwd: resolved.project.canonical.clone(),
            agent: resolved.agent,
            model: resolved.model.clone(),
            effort: resolved.effort.clone(),
        }
    }

    async fn rollback_project_save(
        &self,
        save: Option<&ProjectSave>,
        written: &mut Vec<&'static str>,
        rollback_notes: &mut Vec<String>,
    ) {
        if !written.contains(&"项目记录") {
            return;
        }
        let Some(save) = save else {
            written.retain(|label| *label != "项目记录");
            return;
        };
        let mut projects = self.projects_store().lock().await;
        match projects.remove(&save.name) {
            Ok(_) => {
                written.retain(|label| *label != "项目记录");
                rollback_notes.push("项目记录已回滚".to_string());
            }
            Err(error) => rollback_notes.push(format!("项目记录回滚失败：{error}")),
        }
    }

    async fn rollback_scope_save(
        &self,
        chat_id: &str,
        previous: Option<ScopeSettings>,
        written: &mut Vec<&'static str>,
        rollback_notes: &mut Vec<String>,
    ) {
        if !written.contains(&"会话设置") {
            return;
        }
        let mut store = self.scope_settings_store().lock().await;
        let result = match previous {
            Some(previous) => store.set(chat_id, previous),
            None => store.remove(chat_id).map(|_| ()),
        };
        match result {
            Ok(()) => {
                written.retain(|label| *label != "会话设置");
                rollback_notes.push("会话设置已回滚".to_string());
            }
            Err(error) => rollback_notes.push(format!("会话设置回滚失败：{error}")),
        }
    }

    /// Persist the new scope's settings with best-effort compensation for
    /// earlier successful writes. The caller has already created the group;
    /// any error returned here describes a committed group with partial/rolled
    /// back persistence and must be treated as terminal (never retried).
    async fn persist_new_session_stores(
        &self,
        resolved: &ResolvedNewSession,
        chat_id: &str,
    ) -> Result<(), String> {
        let chat_id = chat_id.trim();
        let project_expected = resolved.project.save.is_some();
        let mut preexisting: Vec<&'static str> = Vec::new();
        let mut written: Vec<&'static str> = Vec::new();
        let mut rollback_notes: Vec<String> = Vec::new();
        let mut skipped_notes: Vec<String> = Vec::new();
        if chat_id.is_empty() {
            return Err(persistence_failure_message(
                resolved,
                chat_id,
                "飞书返回的 chat_id 为空，无法写入会话设置",
                project_expected,
                &preexisting,
                &written,
                &rollback_notes,
                &skipped_notes,
            ));
        }
        let now = now_millis();
        let cwd_text = resolved.project.canonical.to_string_lossy().to_string();
        let settings = ScopeSettings {
            project_name: resolved.project.name.clone(),
            cwd: Some(cwd_text),
            agent_id: Some(resolved.agent),
            model: resolved.model.clone(),
            effort: resolved.effort.clone(),
            created_at: Some(now),
            created_by: Some(resolved.operator.clone()),
        };

        // 1. Project record (optional custom-path save).
        if let Some(save) = &resolved.project.save {
            enum ProjectAction {
                Already,
                Conflict,
                Write,
            }
            let action = {
                let projects = self.projects_store().lock().await;
                match projects.get(&save.name) {
                    Some(entry) if entry.realpath == save.realpath => ProjectAction::Already,
                    Some(_) => ProjectAction::Conflict,
                    None => ProjectAction::Write,
                }
            };
            match action {
                ProjectAction::Already => preexisting.push("项目记录"),
                ProjectAction::Conflict => skipped_notes.push(format!(
                    "项目名「{}」已被其他路径占用，未保存项目记录",
                    save.name
                )),
                ProjectAction::Write => {
                    let mut projects = self.projects_store().lock().await;
                    if let Err(error) = projects.upsert(&save.name, &save.path, &save.realpath, now)
                    {
                        let rollback = projects.remove(&save.name);
                        if let Err(rollback_error) = rollback {
                            tracing::warn!(
                                error = %rollback_error,
                                project = %save.name,
                                "failed to clear in-memory project after write failure"
                            );
                        }
                        drop(projects);
                        return Err(persistence_failure_message(
                            resolved,
                            chat_id,
                            &format!("写入项目记录失败：{error}"),
                            project_expected,
                            &preexisting,
                            &written,
                            &rollback_notes,
                            &skipped_notes,
                        ));
                    }
                    written.push("项目记录");
                }
            }
        }

        // 2. Scope settings under the new chat id.
        let previous_scope = self
            .scope_settings_store()
            .lock()
            .await
            .get(chat_id)
            .cloned();
        let scope_result = {
            let mut store = self.scope_settings_store().lock().await;
            store.set(chat_id, settings)
        };
        if let Err(error) = scope_result {
            {
                let mut store = self.scope_settings_store().lock().await;
                let cleanup = match previous_scope.clone() {
                    Some(previous) => store.set(chat_id, previous),
                    None => store.remove(chat_id).map(|_| ()),
                };
                if let Err(cleanup_error) = cleanup {
                    tracing::warn!(
                        error = %cleanup_error,
                        chat_id,
                        "failed to clear in-memory scope settings after write failure"
                    );
                }
            }
            self.rollback_project_save(
                resolved.project.save.as_ref(),
                &mut written,
                &mut rollback_notes,
            )
            .await;
            return Err(persistence_failure_message(
                resolved,
                chat_id,
                &format!("写入会话设置失败：{error}"),
                project_expected,
                &preexisting,
                &written,
                &rollback_notes,
                &skipped_notes,
            ));
        }
        written.push("会话设置");

        // 3. Workspace cwd mirror (existing compatibility store).
        let previous_workspace = self
            .workspace_store()
            .lock()
            .await
            .cwd_for(chat_id)
            .map(str::to_string);
        let workspace_result = {
            let mut store = self.workspace_store().lock().await;
            store.set(chat_id, &resolved.project.canonical)
        };
        if let Err(error) = workspace_result {
            {
                let mut store = self.workspace_store().lock().await;
                let cleanup = match previous_workspace {
                    Some(previous) => store.set(chat_id, PathBuf::from(previous)),
                    None => store.clear(chat_id).map(|_| ()),
                };
                if let Err(cleanup_error) = cleanup {
                    tracing::warn!(
                        error = %cleanup_error,
                        chat_id,
                        "failed to clear in-memory workspace after write failure"
                    );
                }
            }
            self.rollback_scope_save(
                chat_id,
                previous_scope.clone(),
                &mut written,
                &mut rollback_notes,
            )
            .await;
            self.rollback_project_save(
                resolved.project.save.as_ref(),
                &mut written,
                &mut rollback_notes,
            )
            .await;
            return Err(persistence_failure_message(
                resolved,
                chat_id,
                &format!("写入工作目录失败：{error}"),
                project_expected,
                &preexisting,
                &written,
                &rollback_notes,
                &skipped_notes,
            ));
        }
        written.push("工作目录");
        Ok(())
    }

    async fn send_new_session_success_effects(
        &self,
        resolved: &ResolvedNewSession,
        created: &NewSessionCreated,
    ) {
        let cwd_text = created.cwd.to_string_lossy().to_string();
        let model_label = created.model.as_deref().unwrap_or("跟随默认");
        let effort_label = created.effort.as_deref().unwrap_or("跟随默认");
        let summary = NewSessionSummaryCardInput {
            group_name: &created.group_name,
            chat_id: &created.chat_id,
            project: &created.project_label,
            cwd: &cwd_text,
            agent: created.agent.display_name(),
            model: model_label,
            effort: effort_label,
        };
        let welcome_value = new_session_welcome_card(&summary);
        match Card::from_value(welcome_value) {
            Ok(card) => {
                if let Err(error) = reply::send_card(
                    &*self.transport,
                    &created.chat_id,
                    &created.chat_id,
                    None,
                    &card,
                )
                .await
                {
                    tracing::warn!(
                        error = %error,
                        chat_id = %created.chat_id,
                        "cannot send welcome card to new session group"
                    );
                }
            }
            Err(error) => tracing::warn!(error = %error, "invalid welcome card"),
        }
        let source_text = format!(
            "✅ 已创建新会话「{}」（群 ID：{}）\n项目：{}\nAgent：{}\n模型：{}\n思考强度：{}",
            created.group_name,
            created.chat_id,
            created.project_label,
            created.agent.display_name(),
            model_label,
            effort_label,
        );
        if let Err(error) = reply::send_text(
            &*self.transport,
            &resolved.source_scope,
            &resolved.source_chat_id,
            resolved.source_message_id.as_deref(),
            source_text,
        )
        .await
        {
            tracing::warn!(error = %error, "cannot send new-session success reply");
        }
    }

    fn wizard_button(
        &self,
        wizard: &PendingWizard,
        label: impl Into<String>,
        action: WizardAction,
        selected: bool,
        disabled: bool,
        note: Option<String>,
    ) -> NewSessionCardButton {
        let action_name = action.encode();
        let token = self.callback_tokens().sign(&wizard.scope, &action_name);
        NewSessionCardButton::new(label, action_name, token)
            .selected(selected)
            .disabled(disabled, note)
    }

    async fn render_wizard_step1_card(
        &self,
        wizard: &PendingWizard,
        error: Option<&str>,
    ) -> Result<Value, String> {
        let project_entries = {
            let projects = self.projects_store().lock().await;
            projects.list().into_iter().cloned().collect::<Vec<_>>()
        };
        let project_buttons: Vec<NewSessionCardButton> = project_entries
            .iter()
            .map(|entry| {
                let selected = wizard.selected_project.as_deref() == Some(entry.name.as_str());
                let action = WizardAction::SelectProject {
                    request_id: wizard.request_id.clone(),
                    value: entry.name.clone(),
                };
                self.wizard_button(wizard, entry.name.clone(), action, selected, false, None)
            })
            .collect();
        let profile = self.live_profile();
        let mut kinds = profile.enabled_agents();
        if kinds.is_empty() {
            kinds = AgentKind::ALL.to_vec();
        }
        if !kinds.contains(&wizard.selected_agent) {
            kinds.insert(0, wizard.selected_agent);
        }
        let cwd_path = wizard.selected_cwd.as_deref().map(PathBuf::from);
        let mut agent_buttons = Vec::new();
        for kind in kinds {
            let caps = self
                .agent_registry()
                .capabilities(kind, cwd_path.as_deref())
                .await;
            let available = caps.available;
            let note = if available {
                None
            } else {
                Some(
                    caps.unavailable_reason
                        .clone()
                        .filter(|reason| !reason.trim().is_empty())
                        .unwrap_or_else(|| "当前不可用".to_string()),
                )
            };
            let action = WizardAction::SelectAgent {
                request_id: wizard.request_id.clone(),
                value: agent_action_value(kind).to_string(),
            };
            agent_buttons.push(self.wizard_button(
                wizard,
                kind.display_name(),
                action,
                kind == wizard.selected_agent,
                !available,
                note,
            ));
        }
        let project_label = wizard
            .selected_project
            .clone()
            .unwrap_or_else(|| "新会话".to_string());
        let current_group = wizard
            .group_name
            .clone()
            .unwrap_or_else(|| default_group_name(&project_label, wizard.selected_agent));
        let next_action = WizardAction::Next {
            request_id: wizard.request_id.clone(),
        }
        .encode();
        let next_token = self.callback_tokens().sign(&wizard.scope, &next_action);
        let cancel_action = WizardAction::Cancel {
            request_id: wizard.request_id.clone(),
        }
        .encode();
        let cancel_token = self.callback_tokens().sign(&wizard.scope, &cancel_action);
        Ok(new_session_step1_card(&NewSessionStep1CardInput {
            scope: &wizard.scope,
            operator: &wizard.operator,
            request_id: &wizard.request_id,
            group_name: wizard.group_name.as_deref().unwrap_or(""),
            group_name_placeholder: &current_group,
            selected_project: wizard.selected_project.as_deref(),
            selected_cwd: wizard.selected_cwd.as_deref(),
            projects: &project_buttons,
            agents: &agent_buttons,
            next_action: &next_action,
            next_token: &next_token,
            cancel_action: &cancel_action,
            cancel_token: &cancel_token,
            error,
        }))
    }

    async fn render_wizard_step2_card(
        &self,
        wizard: &PendingWizard,
        error: Option<&str>,
    ) -> Result<Value, String> {
        let cwd_path = wizard.selected_cwd.as_deref().map(PathBuf::from);
        let caps = self
            .agent_registry()
            .capabilities(wizard.selected_agent, cwd_path.as_deref())
            .await;
        let mut model_options = caps.models.clone();
        if model_options.is_empty() {
            model_options.push(default_option());
        }
        if !model_options.iter().any(|option| option.is_default) {
            model_options.insert(0, default_option());
        }
        let model_buttons: Vec<NewSessionCardButton> = model_options
            .iter()
            .map(|option| {
                let value = option
                    .id
                    .clone()
                    .unwrap_or_else(|| DEFAULT_OPTION_ACTION_VALUE.to_string());
                let action = WizardAction::SelectModel {
                    request_id: wizard.request_id.clone(),
                    value,
                };
                self.wizard_button(
                    wizard,
                    option.label.clone(),
                    action,
                    option.id.as_deref() == wizard.selected_model.as_deref(),
                    false,
                    None,
                )
            })
            .collect();
        let mut effort_options = caps.efforts.clone();
        if !effort_options.is_empty() && !effort_options.iter().any(|option| option.is_default) {
            effort_options.insert(0, default_option());
        }
        let effort_buttons: Vec<NewSessionCardButton> =
            if effort_options.is_empty() || effort_options.iter().all(|option| option.is_default) {
                Vec::new()
            } else {
                effort_options
                    .iter()
                    .map(|option| {
                        let value = option
                            .id
                            .clone()
                            .unwrap_or_else(|| DEFAULT_OPTION_ACTION_VALUE.to_string());
                        let action = WizardAction::SelectEffort {
                            request_id: wizard.request_id.clone(),
                            value,
                        };
                        self.wizard_button(
                            wizard,
                            option.label.clone(),
                            action,
                            option.id.as_deref() == wizard.selected_effort.as_deref(),
                            false,
                            None,
                        )
                    })
                    .collect()
            };
        let project_label = wizard.selected_project.as_deref().unwrap_or("未选择");
        let cwd_text = wizard.selected_cwd.as_deref().unwrap_or("未选择");
        let group_name = wizard
            .group_name
            .clone()
            .unwrap_or_else(|| default_group_name(project_label, wizard.selected_agent));
        let model_label = option_label(&model_options, wizard.selected_model.as_deref());
        let effort_label = if effort_options.is_empty() {
            "跟随默认".to_string()
        } else {
            option_label(&effort_options, wizard.selected_effort.as_deref())
        };
        let summary = format!(
            "**摘要**\n- 群名：{group_name}\n- 项目：{project_label}\n- 工作目录：`{cwd_text}`\n- Agent：{}\n- 模型：{model_label}\n- 思考强度：{effort_label}",
            wizard.selected_agent.display_name()
        );
        let confirm_action = WizardAction::Confirm {
            request_id: wizard.request_id.clone(),
        }
        .encode();
        let confirm_token = self.callback_tokens().sign(&wizard.scope, &confirm_action);
        let back_action = WizardAction::Back {
            request_id: wizard.request_id.clone(),
        }
        .encode();
        let back_token = self.callback_tokens().sign(&wizard.scope, &back_action);
        let cancel_action = WizardAction::Cancel {
            request_id: wizard.request_id.clone(),
        }
        .encode();
        let cancel_token = self.callback_tokens().sign(&wizard.scope, &cancel_action);
        Ok(new_session_step2_card(&NewSessionStep2CardInput {
            scope: &wizard.scope,
            operator: &wizard.operator,
            request_id: &wizard.request_id,
            summary: &summary,
            models: &model_buttons,
            efforts: &effort_buttons,
            confirm_action: &confirm_action,
            confirm_token: &confirm_token,
            back_action: &back_action,
            back_token: &back_token,
            cancel_action: &cancel_action,
            cancel_token: &cancel_token,
            error,
        }))
    }

    fn render_wizard_error_card(&self, wizard: &PendingWizard, error: &str) -> Value {
        let retry_action = WizardAction::Retry {
            request_id: wizard.request_id.clone(),
        }
        .encode();
        let retry_token = self.callback_tokens().sign(&wizard.scope, &retry_action);
        let back_action = WizardAction::Back {
            request_id: wizard.request_id.clone(),
        }
        .encode();
        let back_token = self.callback_tokens().sign(&wizard.scope, &back_action);
        let cancel_action = WizardAction::Cancel {
            request_id: wizard.request_id.clone(),
        }
        .encode();
        let cancel_token = self.callback_tokens().sign(&wizard.scope, &cancel_action);
        new_session_error_card(&NewSessionErrorCardInput {
            scope: &wizard.scope,
            operator: &wizard.operator,
            request_id: &wizard.request_id,
            error,
            retry_action: &retry_action,
            retry_token: &retry_token,
            back_action: &back_action,
            back_token: &back_token,
            cancel_action: &cancel_action,
            cancel_token: &cancel_token,
        })
    }

    fn render_wizard_committed_error_card(
        &self,
        created: &NewSessionCreated,
        error: &str,
    ) -> Value {
        let cwd_text = created.cwd.to_string_lossy().to_string();
        let summary = NewSessionSummaryCardInput {
            group_name: &created.group_name,
            chat_id: if created.chat_id.trim().is_empty() {
                "未知"
            } else {
                created.chat_id.as_str()
            },
            project: &created.project_label,
            cwd: &cwd_text,
            agent: created.agent.display_name(),
            model: created.model.as_deref().unwrap_or("跟随默认"),
            effort: created.effort.as_deref().unwrap_or("跟随默认"),
        };
        new_session_committed_error_card(&summary, error)
    }

    fn render_wizard_created_card(&self, created: &NewSessionCreated) -> Value {
        let cwd_text = created.cwd.to_string_lossy().to_string();
        let summary = NewSessionSummaryCardInput {
            group_name: &created.group_name,
            chat_id: &created.chat_id,
            project: &created.project_label,
            cwd: &cwd_text,
            agent: created.agent.display_name(),
            model: created.model.as_deref().unwrap_or("跟随默认"),
            effort: created.effort.as_deref().unwrap_or("跟随默认"),
        };
        new_session_created_card(&summary)
    }

    async fn update_wizard_card(
        &self,
        wizard: &PendingWizard,
        card_context: Option<&CardActionContext>,
        card_value: Value,
    ) {
        let Ok(card) = Card::from_value(card_value) else {
            tracing::warn!(
                request_id = %wizard.request_id,
                "invalid new-session wizard card"
            );
            return;
        };
        let message_id = card_context
            .and_then(|context| context.open_message_id.as_deref())
            .filter(|id| !id.is_empty());
        if let Some(message_id) = message_id {
            match self.transport.update_card_message(message_id, &card).await {
                Ok(()) => return,
                Err(error) => tracing::warn!(
                    error = %error,
                    message_id,
                    "cannot update new-session wizard card; sending a new card"
                ),
            }
        }
        match reply::send_card(
            &*self.transport,
            &wizard.scope,
            &wizard.chat_id,
            wizard.source_message_id.as_deref(),
            &card,
        )
        .await
        {
            Ok(message_id) => self
                .new_session_broker()
                .set_card_message_id(&wizard.request_id, message_id.0),
            Err(error) => tracing::warn!(
                error = %error,
                "cannot send new-session wizard card"
            ),
        }
    }

    async fn show_step1_error(
        &self,
        wizard: &PendingWizard,
        card_context: Option<&CardActionContext>,
        error: &str,
    ) {
        if let Ok(card) = self.render_wizard_step1_card(wizard, Some(error)).await {
            self.update_wizard_card(wizard, card_context, card).await;
        }
    }

    async fn show_step2_error(
        &self,
        wizard: &PendingWizard,
        card_context: Option<&CardActionContext>,
        error: &str,
    ) {
        if let Ok(card) = self.render_wizard_step2_card(wizard, Some(error)).await {
            self.update_wizard_card(wizard, card_context, card).await;
        }
    }

    async fn fail_wizard(
        &self,
        wizard: &PendingWizard,
        card_context: Option<&CardActionContext>,
        error: String,
    ) {
        let updated = self
            .new_session_broker()
            .mark_failed(&wizard.request_id, error.clone())
            .unwrap_or_else(|| wizard.clone());
        let text = format!("❌ 创建会话失败：{error}");
        if let Err(send_error) = reply::send_text(
            &*self.transport,
            &updated.scope,
            &updated.chat_id,
            updated.source_message_id.as_deref(),
            text,
        )
        .await
        {
            tracing::warn!(
                error = %send_error,
                "cannot send new-session failure reply"
            );
        }
        let card = self.render_wizard_error_card(&updated, &error);
        self.update_wizard_card(&updated, card_context, card).await;
    }

    async fn handle_wizard_next(
        &self,
        request_id: &str,
        operator: &str,
        scope: &str,
        snapshot: &PendingWizard,
        form_value: Option<&Value>,
        card_context: Option<&CardActionContext>,
    ) -> Option<String> {
        if snapshot.step != WizardStep::Step1 {
            return Some("操作已失效，请重新发起。".to_string());
        }
        let form = form_value.and_then(Value::as_object);
        let group_input = form
            .and_then(|form| form.get("group_name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let project_input = form
            .and_then(|form| form.get("project"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let save_project_input = form
            .and_then(|form| form.get("project_name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let new_group_name = match group_input.as_deref() {
            Some(name) => match validate_group_name(name) {
                Ok(name) => Some(name),
                Err(error) => {
                    self.show_step1_error(snapshot, card_context, &error).await;
                    return Some(error);
                }
            },
            None => snapshot.group_name.clone(),
        };
        let resolved_project = match project_input.as_deref() {
            Some(project) => {
                match self
                    .resolve_project_input(project, save_project_input.as_deref())
                    .await
                {
                    Ok(project) => project,
                    Err(error) => {
                        self.show_step1_error(snapshot, card_context, &error).await;
                        return Some(error);
                    }
                }
            }
            None => match self.resolve_pending_project(snapshot).await {
                Ok(project) => project,
                Err(error) => {
                    self.show_step1_error(snapshot, card_context, &error).await;
                    return Some(error);
                }
            },
        };
        let caps = self
            .agent_registry()
            .capabilities(
                snapshot.selected_agent,
                Some(resolved_project.canonical.as_path()),
            )
            .await;
        if !caps.available {
            let error = validate_selection(&caps, None, None)
                .err()
                .map(|error| error.to_string())
                .unwrap_or_else(|| {
                    format!("{} 当前不可用", snapshot.selected_agent.display_name())
                });
            self.show_step1_error(snapshot, card_context, &error).await;
            return Some(error);
        }
        let model = snapshot
            .selected_model
            .clone()
            .filter(|model| caps.has_model(model));
        let effort = snapshot
            .selected_effort
            .clone()
            .filter(|effort| caps.has_effort(effort));
        let project_label = resolved_project.label.clone();
        let cwd_text = resolved_project.canonical.to_string_lossy().to_string();
        let save_name = resolved_project.save.as_ref().map(|save| save.name.clone());
        let updated = match self.new_session_broker().update_editable(
            request_id,
            operator,
            scope,
            &snapshot.chat_id,
            move |wizard| {
                wizard.selected_project = Some(project_label);
                wizard.selected_cwd = Some(cwd_text);
                wizard.save_project_name = save_name;
                wizard.group_name = new_group_name;
                wizard.selected_model = model;
                wizard.selected_effort = effort;
                wizard.step = WizardStep::Step2;
                wizard.state = WizardState::Pending;
                wizard.error = None;
                Ok(())
            },
        ) {
            Ok(wizard) => wizard,
            Err(rejection) => return Some(broker_rejection_message(rejection)),
        };
        match self.render_wizard_step2_card(&updated, None).await {
            Ok(card) => self.update_wizard_card(&updated, card_context, card).await,
            Err(error) => {
                self.show_step1_error(snapshot, card_context, &error).await;
                return Some(error);
            }
        }
        Some("请选择模型与思考强度。".to_string())
    }

    async fn handle_wizard_select_project(
        &self,
        request_id: &str,
        operator: &str,
        scope: &str,
        snapshot: &PendingWizard,
        value: &str,
        card_context: Option<&CardActionContext>,
    ) -> Option<String> {
        if snapshot.step != WizardStep::Step1 {
            return Some("操作已失效，请重新发起。".to_string());
        }
        let project = match self.resolve_project_input(value, None).await {
            Ok(project) => project,
            Err(error) => {
                self.show_step1_error(snapshot, card_context, &error).await;
                return Some(error);
            }
        };
        let caps = self
            .agent_registry()
            .capabilities(snapshot.selected_agent, Some(project.canonical.as_path()))
            .await;
        let model = snapshot
            .selected_model
            .clone()
            .filter(|model| caps.has_model(model));
        let effort = snapshot
            .selected_effort
            .clone()
            .filter(|effort| caps.has_effort(effort));
        let label = project.label.clone();
        let cwd_text = project.canonical.to_string_lossy().to_string();
        let save_name = project.save.as_ref().map(|save| save.name.clone());
        let updated = match self.new_session_broker().update_editable(
            request_id,
            operator,
            scope,
            &snapshot.chat_id,
            move |wizard| {
                wizard.selected_project = Some(label);
                wizard.selected_cwd = Some(cwd_text);
                wizard.save_project_name = save_name;
                wizard.selected_model = model;
                wizard.selected_effort = effort;
                wizard.state = WizardState::Pending;
                wizard.error = None;
                Ok(())
            },
        ) {
            Ok(wizard) => wizard,
            Err(rejection) => return Some(broker_rejection_message(rejection)),
        };
        match self.render_wizard_step1_card(&updated, None).await {
            Ok(card) => self.update_wizard_card(&updated, card_context, card).await,
            Err(error) => return Some(error),
        }
        Some(format!(
            "已选择项目「{}」。",
            updated.selected_project.as_deref().unwrap_or(value)
        ))
    }

    async fn handle_wizard_select_agent(
        &self,
        request_id: &str,
        operator: &str,
        scope: &str,
        snapshot: &PendingWizard,
        value: &str,
        card_context: Option<&CardActionContext>,
    ) -> Option<String> {
        if snapshot.step != WizardStep::Step1 {
            return Some("操作已失效，请重新发起。".to_string());
        }
        let Some(kind) = AgentKind::ALL
            .into_iter()
            .find(|kind| agent_action_value(*kind) == value)
        else {
            return Some("操作已失效，请重新发起。".to_string());
        };
        let cwd_path = snapshot.selected_cwd.as_deref().map(PathBuf::from);
        let caps = self
            .agent_registry()
            .capabilities(kind, cwd_path.as_deref())
            .await;
        if !caps.available {
            let error = validate_selection(&caps, None, None)
                .err()
                .map(|error| error.to_string())
                .unwrap_or_else(|| format!("{} 当前不可用", kind.display_name()));
            self.show_step1_error(snapshot, card_context, &error).await;
            return Some(error);
        }
        let model = snapshot
            .selected_model
            .clone()
            .filter(|model| caps.has_model(model));
        let effort = snapshot
            .selected_effort
            .clone()
            .filter(|effort| caps.has_effort(effort));
        let updated = match self.new_session_broker().update_editable(
            request_id,
            operator,
            scope,
            &snapshot.chat_id,
            move |wizard| {
                wizard.selected_agent = kind;
                wizard.selected_model = model;
                wizard.selected_effort = effort;
                wizard.state = WizardState::Pending;
                wizard.error = None;
                Ok(())
            },
        ) {
            Ok(wizard) => wizard,
            Err(rejection) => return Some(broker_rejection_message(rejection)),
        };
        match self.render_wizard_step1_card(&updated, None).await {
            Ok(card) => self.update_wizard_card(&updated, card_context, card).await,
            Err(error) => return Some(error),
        }
        Some(format!("已选择 {}。", kind.display_name()))
    }

    async fn handle_wizard_select_model(
        &self,
        request_id: &str,
        operator: &str,
        scope: &str,
        snapshot: &PendingWizard,
        value: &str,
        card_context: Option<&CardActionContext>,
    ) -> Option<String> {
        if snapshot.step != WizardStep::Step2 {
            return Some("操作已失效，请重新发起。".to_string());
        }
        let selected = if value == DEFAULT_OPTION_ACTION_VALUE {
            None
        } else {
            normalize_selection_value(value)
        };
        let cwd_path = snapshot.selected_cwd.as_deref().map(PathBuf::from);
        let caps = self
            .agent_registry()
            .capabilities(snapshot.selected_agent, cwd_path.as_deref())
            .await;
        if !caps.available {
            let error = validate_selection(&caps, None, None)
                .err()
                .map(|error| error.to_string())
                .unwrap_or_else(|| {
                    format!("{} 当前不可用", snapshot.selected_agent.display_name())
                });
            self.show_step2_error(snapshot, card_context, &error).await;
            return Some(error);
        }
        if let Some(model) = selected.as_deref()
            && !caps.has_model(model)
        {
            let error = format!(
                "{} 不支持模型 `{model}`。",
                snapshot.selected_agent.display_name()
            );
            self.show_step2_error(snapshot, card_context, &error).await;
            return Some(error);
        }
        let updated = match self.new_session_broker().update_editable(
            request_id,
            operator,
            scope,
            &snapshot.chat_id,
            move |wizard| {
                wizard.selected_model = selected;
                wizard.state = WizardState::Pending;
                wizard.error = None;
                Ok(())
            },
        ) {
            Ok(wizard) => wizard,
            Err(rejection) => return Some(broker_rejection_message(rejection)),
        };
        match self.render_wizard_step2_card(&updated, None).await {
            Ok(card) => self.update_wizard_card(&updated, card_context, card).await,
            Err(error) => return Some(error),
        }
        Some("已选择模型。".to_string())
    }

    async fn handle_wizard_select_effort(
        &self,
        request_id: &str,
        operator: &str,
        scope: &str,
        snapshot: &PendingWizard,
        value: &str,
        card_context: Option<&CardActionContext>,
    ) -> Option<String> {
        if snapshot.step != WizardStep::Step2 {
            return Some("操作已失效，请重新发起。".to_string());
        }
        let selected = if value == DEFAULT_OPTION_ACTION_VALUE {
            None
        } else {
            normalize_selection_value(value)
        };
        let cwd_path = snapshot.selected_cwd.as_deref().map(PathBuf::from);
        let caps = self
            .agent_registry()
            .capabilities(snapshot.selected_agent, cwd_path.as_deref())
            .await;
        if !caps.available {
            let error = validate_selection(&caps, None, None)
                .err()
                .map(|error| error.to_string())
                .unwrap_or_else(|| {
                    format!("{} 当前不可用", snapshot.selected_agent.display_name())
                });
            self.show_step2_error(snapshot, card_context, &error).await;
            return Some(error);
        }
        if let Some(effort) = selected.as_deref()
            && !caps.has_effort(effort)
        {
            let error = format!(
                "{} 不支持思考强度 `{effort}`。",
                snapshot.selected_agent.display_name()
            );
            self.show_step2_error(snapshot, card_context, &error).await;
            return Some(error);
        }
        let updated = match self.new_session_broker().update_editable(
            request_id,
            operator,
            scope,
            &snapshot.chat_id,
            move |wizard| {
                wizard.selected_effort = selected;
                wizard.state = WizardState::Pending;
                wizard.error = None;
                Ok(())
            },
        ) {
            Ok(wizard) => wizard,
            Err(rejection) => return Some(broker_rejection_message(rejection)),
        };
        match self.render_wizard_step2_card(&updated, None).await {
            Ok(card) => self.update_wizard_card(&updated, card_context, card).await,
            Err(error) => return Some(error),
        }
        Some("已选择思考强度。".to_string())
    }

    async fn handle_wizard_back(
        &self,
        request_id: &str,
        operator: &str,
        scope: &str,
        snapshot: &PendingWizard,
        card_context: Option<&CardActionContext>,
    ) -> Option<String> {
        let updated = match self.new_session_broker().update_editable(
            request_id,
            operator,
            scope,
            &snapshot.chat_id,
            |wizard| {
                wizard.step = WizardStep::Step1;
                wizard.state = WizardState::Pending;
                wizard.error = None;
                Ok(())
            },
        ) {
            Ok(wizard) => wizard,
            Err(rejection) => return Some(broker_rejection_message(rejection)),
        };
        match self.render_wizard_step1_card(&updated, None).await {
            Ok(card) => self.update_wizard_card(&updated, card_context, card).await,
            Err(error) => return Some(error),
        }
        Some("已返回上一步。".to_string())
    }

    async fn handle_wizard_cancel(
        &self,
        request_id: &str,
        operator: &str,
        scope: &str,
        snapshot: &PendingWizard,
        card_context: Option<&CardActionContext>,
    ) -> Option<String> {
        match self
            .new_session_broker()
            .cancel(request_id, operator, scope, &snapshot.chat_id)
        {
            Ok(removed) => {
                let card = new_session_cancelled_card("未创建任何会话，也未写入设置。");
                self.update_wizard_card(&removed, card_context, card).await;
                Some("已取消创建会话。".to_string())
            }
            Err(BrokerRejection::Creating) => Some("正在创建会话，请稍候。".to_string()),
            Err(BrokerRejection::Done) => Some("会话已创建，无法取消。".to_string()),
            Err(rejection) => Some(broker_rejection_message(rejection)),
        }
    }

    async fn handle_wizard_confirm(
        &self,
        request_id: &str,
        operator: &str,
        scope: &str,
        snapshot: &PendingWizard,
        card_context: Option<&CardActionContext>,
    ) -> Option<String> {
        let wizard = match self.new_session_broker().begin_create(
            request_id,
            operator,
            scope,
            &snapshot.chat_id,
        ) {
            Ok(wizard) => wizard,
            Err(rejection) => return Some(broker_rejection_message(rejection)),
        };
        let resolved = match self.revalidate_wizard_selection(&wizard).await {
            Ok(resolved) => resolved,
            Err(error) => {
                self.fail_wizard(&wizard, card_context, error.clone()).await;
                return Some(format!("创建会话失败：{error}"));
            }
        };
        let provisioned = match self.provision_new_session_group(&resolved).await {
            Ok(created) => created,
            Err(error) => {
                self.fail_wizard(&wizard, card_context, error.clone()).await;
                return Some(format!("创建会话失败：{error}"));
            }
        };
        // The group exists now: transition to the terminal committed state
        // before any persistence work so no retry (or concurrent click) can
        // ever call create_group again, even if a store write fails.
        let created_chat = CreatedChat {
            chat_id: provisioned.chat_id.clone(),
            name: provisioned.name.clone(),
        };
        let committed = self
            .new_session_broker()
            .mark_committed(&wizard.request_id, created_chat.clone())
            .unwrap_or_else(|| {
                let mut wizard = wizard.clone();
                wizard.state = WizardState::Committed;
                wizard.created_chat = Some(created_chat.clone());
                wizard
            });
        let created = self.new_session_created_value(&resolved, &created_chat.chat_id);
        match self
            .persist_new_session_stores(&resolved, &created.chat_id)
            .await
        {
            Ok(()) => {
                let updated = self
                    .new_session_broker()
                    .mark_done(&wizard.request_id, created_chat)
                    .unwrap_or_else(|| {
                        let mut wizard = committed.clone();
                        wizard.state = WizardState::Done;
                        wizard
                    });
                self.send_new_session_success_effects(&resolved, &created)
                    .await;
                let card = self.render_wizard_created_card(&created);
                self.update_wizard_card(&updated, card_context, card).await;
                Some("会话已创建。".to_string())
            }
            Err(error) => {
                let updated = self
                    .new_session_broker()
                    .set_committed_error(&wizard.request_id, error.clone())
                    .unwrap_or_else(|| {
                        let mut wizard = committed.clone();
                        wizard.error = Some(error.clone());
                        wizard
                    });
                let text = format!("⚠️ {error}");
                if let Err(send_error) = reply::send_text(
                    &*self.transport,
                    &updated.scope,
                    &updated.chat_id,
                    updated.source_message_id.as_deref(),
                    text,
                )
                .await
                {
                    tracing::warn!(
                        error = %send_error,
                        "cannot send new-session persistence failure reply"
                    );
                }
                let card = self.render_wizard_committed_error_card(&created, &error);
                self.update_wizard_card(&updated, card_context, card).await;
                Some(error)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wizard(request_id: &str, step: WizardStep) -> PendingWizard {
        PendingWizard {
            request_id: request_id.to_string(),
            operator: "ou_1".to_string(),
            scope: "oc_1".to_string(),
            chat_id: "oc_1".to_string(),
            source_message_id: Some("om_1".to_string()),
            step,
            selected_project: Some("/work/repo".to_string()),
            selected_cwd: Some("/work/repo".to_string()),
            save_project_name: None,
            selected_agent: AgentKind::Claude,
            selected_model: None,
            selected_effort: None,
            group_name: None,
            state: WizardState::Pending,
            error: None,
            created_chat: None,
            card_message_id: None,
        }
    }

    #[test]
    fn parser_handles_quotes_paths_and_all_flags() {
        let args = parse_new_session_args(
            "  \"refactor chat\" --project \"/Users/me/My Repo\" --agent opencode --model anthropic/claude-sonnet-5 --effort high  ",
        )
        .expect("args");
        assert_eq!(
            args,
            NewSessionArgs {
                name: Some("refactor chat".to_string()),
                project: Some("/Users/me/My Repo".to_string()),
                agent: Some(AgentKind::Opencode),
                model: Some("anthropic/claude-sonnet-5".to_string()),
                effort: Some("high".to_string()),
            }
        );

        let inline =
            parse_new_session_args("ops --project='/tmp/a b' --agent=claude-code --model=default")
                .expect("inline args");
        assert_eq!(inline.name.as_deref(), Some("ops"));
        assert_eq!(inline.project.as_deref(), Some("/tmp/a b"));
        assert_eq!(inline.agent, Some(AgentKind::Claude));
        assert_eq!(inline.model.as_deref(), Some("default"));
        assert_eq!(inline.effort, None);

        assert_eq!(
            parse_new_session_args("   ").expect("defaults"),
            NewSessionArgs::default()
        );
        let quoted_join = parse_new_session_args("\"a b\"c").expect("joined token");
        assert_eq!(quoted_join.name.as_deref(), Some("a bc"));
        let single = parse_new_session_args("'single name'").expect("single quotes");
        assert_eq!(single.name.as_deref(), Some("single name"));
    }

    #[test]
    fn parser_reports_missing_duplicate_and_invalid_arguments_with_usage() {
        for (input, needle) in [
            ("--project", "缺少值"),
            ("--project --agent claude", "缺少值"),
            ("--model", "缺少值"),
            ("--effort=", "不能为空"),
            ("--project a --project b", "不能重复"),
            ("--agent claude --agent codex", "不能重复"),
            ("--model a --model b", "不能重复"),
            ("--effort high --effort low", "不能重复"),
            ("--unknown x", "未知参数"),
            ("\"unterminated", "未闭合"),
            ("one two", "只能指定一个"),
            ("--agent nope", "未知的 agent"),
            ("\"\"", "群名不能为空"),
            ("--project \"\"", "不能为空"),
        ] {
            let error = parse_new_session_args(input).expect_err(input);
            assert!(error.contains(needle), "{input}: {error}");
            assert!(error.contains(NEW_SESSION_USAGE), "{input}: {error}");
        }
        let long = "x".repeat(MAX_GROUP_NAME_CHARS + 1);
        let error = parse_new_session_args(&long).expect_err("too long");
        assert!(error.contains("群名过长"), "{error}");
    }

    #[test]
    fn wizard_actions_round_trip_and_reject_malformed_forms() {
        let actions = [
            WizardAction::Next {
                request_id: "ns1".into(),
            },
            WizardAction::Back {
                request_id: "ns1".into(),
            },
            WizardAction::Cancel {
                request_id: "ns1".into(),
            },
            WizardAction::Confirm {
                request_id: "ns1".into(),
            },
            WizardAction::Retry {
                request_id: "ns1".into(),
            },
            WizardAction::SelectProject {
                request_id: "ns1".into(),
                value: "repo".into(),
            },
            WizardAction::SelectAgent {
                request_id: "ns1".into(),
                value: "codex".into(),
            },
            WizardAction::SelectModel {
                request_id: "ns1".into(),
                value: "anthropic/claude-sonnet-5".into(),
            },
            WizardAction::SelectEffort {
                request_id: "ns1".into(),
                value: "high".into(),
            },
            WizardAction::SelectProject {
                request_id: "ns1".into(),
                value: "/tmp/a:b".into(),
            },
        ];
        for action in actions {
            let encoded = action.encode();
            assert!(is_new_session_action(&encoded), "{encoded}");
            assert_eq!(WizardAction::parse(&encoded), Some(action), "{encoded}");
        }
        for bad in [
            "",
            "other:next:ns1",
            "new_session:next",
            "new_session:next:",
            "new_session:next:ns1:extra",
            "new_session:select_model:ns1:",
            "new_session:unknown:ns1",
        ] {
            assert_eq!(WizardAction::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn default_group_name_uses_project_basename_and_bounds_length() {
        assert_eq!(
            default_group_name("/Users/me/My Repo", AgentKind::Claude),
            "My Repo-claude"
        );
        assert_eq!(default_group_name("saved", AgentKind::Codex), "saved-codex");
        assert_eq!(
            default_group_name("", AgentKind::Opencode),
            "新会话-opencode"
        );
        let long = "a".repeat(200);
        let name = default_group_name(&long, AgentKind::Claude);
        assert_eq!(name.chars().count(), MAX_GROUP_NAME_CHARS);
        assert!(validate_group_name("  ops  ").unwrap() == "ops");
        assert!(validate_group_name("   ").is_err());
        assert!(validate_group_name("bad\nname").is_err());
    }

    #[test]
    fn broker_transitions_are_atomic_and_single_winner() {
        let broker = NewSessionBroker::default();
        broker.insert(wizard("ns1", WizardStep::Step2));
        assert_eq!(broker.pending_len(), 1);
        assert!(matches!(
            broker.snapshot("ns1", "ou_other", "oc_1", "oc_1"),
            Err(BrokerRejection::Mismatch)
        ));
        assert!(matches!(
            broker.snapshot("missing", "ou_1", "oc_1", "oc_1"),
            Err(BrokerRejection::NotFound)
        ));

        let creating = broker
            .begin_create("ns1", "ou_1", "oc_1", "oc_1")
            .expect("first confirm wins");
        assert_eq!(creating.state, WizardState::Creating);
        assert!(matches!(
            broker.begin_create("ns1", "ou_1", "oc_1", "oc_1"),
            Err(BrokerRejection::Creating)
        ));
        assert!(matches!(
            broker.update_editable("ns1", "ou_1", "oc_1", "oc_1", |_| Ok(())),
            Err(BrokerRejection::Creating)
        ));
        assert!(matches!(
            broker.cancel("ns1", "ou_1", "oc_1", "oc_1"),
            Err(BrokerRejection::Creating)
        ));

        let failed = broker
            .mark_failed("ns1", "missing im:chat".to_string())
            .expect("creating -> failed");
        assert_eq!(failed.state, WizardState::Failed);
        assert_eq!(failed.error.as_deref(), Some("missing im:chat"));
        assert!(broker.mark_failed("ns1", "again".to_string()).is_none());

        let retried = broker
            .begin_create("ns1", "ou_1", "oc_1", "oc_1")
            .expect("failed -> creating retry");
        assert_eq!(retried.state, WizardState::Creating);
        let done = broker
            .mark_done(
                "ns1",
                CreatedChat {
                    chat_id: "oc_new".to_string(),
                    name: "repo-claude".to_string(),
                },
            )
            .expect("creating -> done");
        assert_eq!(done.state, WizardState::Done);
        assert!(done.created_chat.is_some());
        assert!(matches!(
            broker.begin_create("ns1", "ou_1", "oc_1", "oc_1"),
            Err(BrokerRejection::Done)
        ));
        assert!(matches!(
            broker.cancel("ns1", "ou_1", "oc_1", "oc_1"),
            Err(BrokerRejection::Done)
        ));

        broker.insert(wizard("ns3", WizardStep::Step2));
        assert!(
            broker
                .mark_committed(
                    "ns3",
                    CreatedChat {
                        chat_id: "oc_pre".to_string(),
                        name: "pre".to_string(),
                    }
                )
                .is_none(),
            "pending wizard cannot be committed before creating"
        );
        let creating3 = broker
            .begin_create("ns3", "ou_1", "oc_1", "oc_1")
            .expect("creating");
        assert_eq!(creating3.state, WizardState::Creating);
        let committed = broker
            .mark_committed(
                "ns3",
                CreatedChat {
                    chat_id: "oc_committed".to_string(),
                    name: "committed".to_string(),
                },
            )
            .expect("creating -> committed");
        assert_eq!(committed.state, WizardState::Committed);
        assert_eq!(
            committed
                .created_chat
                .as_ref()
                .map(|chat| chat.chat_id.as_str()),
            Some("oc_committed")
        );
        assert!(broker.mark_failed("ns3", "late".to_string()).is_none());
        assert!(matches!(
            broker.begin_create("ns3", "ou_1", "oc_1", "oc_1"),
            Err(BrokerRejection::Done)
        ));
        assert!(matches!(
            broker.update_editable("ns3", "ou_1", "oc_1", "oc_1", |_| Ok(())),
            Err(BrokerRejection::Done)
        ));
        assert!(matches!(
            broker.cancel("ns3", "ou_1", "oc_1", "oc_1"),
            Err(BrokerRejection::Done)
        ));
        let committed_error = broker
            .set_committed_error("ns3", "persist failed".to_string())
            .expect("committed error recorded");
        assert_eq!(committed_error.state, WizardState::Committed);
        assert_eq!(committed_error.error.as_deref(), Some("persist failed"));
        let done3 = broker
            .mark_done(
                "ns3",
                CreatedChat {
                    chat_id: "oc_committed".to_string(),
                    name: "committed".to_string(),
                },
            )
            .expect("committed -> done when persistence succeeds");
        assert_eq!(done3.state, WizardState::Done);

        broker.insert(wizard("ns2", WizardStep::Step1));
        assert!(matches!(
            broker.begin_create("ns2", "ou_1", "oc_1", "oc_1"),
            Err(BrokerRejection::WrongStep)
        ));
        let cancelled = broker
            .cancel("ns2", "ou_1", "oc_1", "oc_1")
            .expect("pending cancel");
        assert_eq!(cancelled.request_id, "ns2");
        assert_eq!(broker.pending_len(), 2);
        assert!(matches!(
            broker.cancel("ns2", "ou_1", "oc_1", "oc_1"),
            Err(BrokerRejection::NotFound)
        ));
    }
}
