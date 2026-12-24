//! `/new` argument parsing and wizard state machine (platform-agnostic).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::config::AgentKind;
use crate::domain::capabilities::AgentOption;
use crate::domain::chat::CreatedChat;
use crate::domain::path::validate_cd_target;

/// Prefix of every wizard card callback action.
pub const NEW_SESSION_ACTION_PREFIX: &str = "new_session:";
/// Form-submit button name used by the step 1 card. Form buttons in CardKit
/// 2.0 submit through `form_action_type=submit` and omit the callback value,
/// so the handler routes by this name plus the card message id.
pub const NEW_SESSION_FORM_NEXT_BUTTON: &str = "new_session_next";
/// Stable usage hint shown by the parser and command errors.
pub const NEW_SESSION_USAGE: &str = "用法：/new [群名] [--project <项目名|路径>] [--agent <claude|codex|opencode>] [--model <模型>] [--effort <思考强度>]";
/// Maximum group-name length accepted by the wizard/parser.
pub const MAX_GROUP_NAME_CHARS: usize = 64;
/// Selection action value meaning "follow the agent default".
pub const DEFAULT_OPTION_ACTION_VALUE: &str = "__default__";

static NEXT_WIZARD_ID: AtomicU64 = AtomicU64::new(1);

pub fn next_request_id() -> String {
    let id = NEXT_WIZARD_ID.fetch_add(1, Ordering::Relaxed);
    format!("ns{id}")
}

pub fn now_millis() -> u64 {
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
        "pi" | "pi-coding-agent" => Ok(AgentKind::Pi),
        "omp" | "oh-my-pi" => Ok(AgentKind::Omp),
        other => Err(format!(
            "未知的 agent `{other}`；可选：claude、codex、opencode、pi、omp。
{NEW_SESSION_USAGE}"
        )),
    }
}

pub fn agent_action_value(kind: AgentKind) -> &'static str {
    match kind {
        AgentKind::Claude => "claude",
        AgentKind::Codex => "codex",
        AgentKind::Opencode => "opencode",
        AgentKind::Pi => "pi",
        AgentKind::Omp => "omp",
    }
}

pub fn validate_group_name(input: &str) -> Result<String, String> {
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

pub fn default_group_name(project_label: &str, agent: AgentKind) -> String {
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

    pub fn find_pending_by_card(
        &self,
        message_id: &str,
        operator: &str,
        chat_id: &str,
    ) -> Option<PendingWizard> {
        self.lock()
            .values()
            .find(|wizard| {
                wizard.card_message_id.as_deref() == Some(message_id)
                    && wizard.operator == operator
                    && wizard.chat_id == chat_id
                    && matches!(wizard.state, WizardState::Pending | WizardState::Failed)
            })
            .cloned()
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
    pub fn new(
        scope: String,
        chat_id: String,
        source_message_id: Option<String>,
        operator: String,
    ) -> Self {
        Self {
            scope,
            chat_id,
            source_message_id,
            operator,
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

/// Validate a user-supplied project path, reusing the `/cd` path rules.
pub fn validate_project_path(input: &str) -> Result<PathBuf, String> {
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

pub fn broker_rejection_message(rejection: BrokerRejection) -> String {
    match rejection {
        BrokerRejection::NotFound => "该向导已失效，请重新发送 /new 打开创建向导。".to_string(),
        BrokerRejection::Mismatch | BrokerRejection::WrongStep => {
            "操作已失效，请重新发起。".to_string()
        }
        BrokerRejection::Creating => "正在创建会话，请稍候。".to_string(),
        BrokerRejection::Done => "已创建，请勿重复操作。".to_string(),
    }
}

pub fn blocked_state_message(state: WizardState) -> Option<String> {
    match state {
        WizardState::Creating => Some("正在创建会话，请稍候。".to_string()),
        WizardState::Done => Some("会话已创建，请勿重复操作。".to_string()),
        WizardState::Committed => {
            Some("群聊已创建，请勿重复创建或修改；会话设置保存失败，请检查错误信息。".to_string())
        }
        WizardState::Pending | WizardState::Failed => None,
    }
}

pub fn option_label(options: &[AgentOption], selected: Option<&str>) -> String {
    options
        .iter()
        .find(|option| option.id.as_deref() == selected)
        .map(|option| option.label.clone())
        .or_else(|| selected.map(str::to_string))
        .unwrap_or_else(|| "跟随默认".to_string())
}
