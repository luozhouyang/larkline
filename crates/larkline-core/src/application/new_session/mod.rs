//! `/new` session creation: argument parsing, the two-step wizard
//! state machine, server-side revalidation, group provisioning and
//! ScopeSettings/WorkspaceStore/ProjectStore writes.
//!
//! Commands wiring lives in Task 7. This module exposes the CoreRuntime methods it
//! needs:
//!
//! * `CoreRuntime::open_new_session_wizard(context)` sends step 1 of the wizard;
//! * `CoreRuntime::create_new_session(request)` validates and creates directly
//!   (used by `/new <args>`);
//! * `CoreRuntime::handle_new_session_callback(...)` is called by
//!   `run.rs::handle_card_action` for signed `new_session:*` callbacks.

use std::path::{Path, PathBuf};

use crate::domain::action::CardActionContext;
use crate::domain::card::RenderedCard;
use crate::domain::message::InboundMessage;
use crate::{AgentKind, ScopeSettings, is_valid_project_name, validate_project_name};
use serde_json::Value;

use crate::application::presentation::{
    NewSessionCardButton, NewSessionErrorCardInput, NewSessionStep1CardInput,
    NewSessionStep2CardInput, NewSessionSummaryCardInput,
};
use crate::application::reply;
use crate::application::run::{CoreRuntime, message_sender_id, scope_key};
use crate::domain::capabilities::{default_option, normalize_selection_value, validate_selection};
use crate::domain::chat::CreatedChat;

pub use crate::domain::new_session::{
    BrokerRejection, DEFAULT_OPTION_ACTION_VALUE, MAX_GROUP_NAME_CHARS, NEW_SESSION_ACTION_PREFIX,
    NEW_SESSION_FORM_NEXT_BUTTON, NEW_SESSION_USAGE, NewSessionArgs, NewSessionBroker,
    PendingWizard, WizardAction, WizardState, WizardStep, agent_action_value, default_group_name,
    is_new_session_action, next_request_id, now_millis, validate_group_name,
};

/// One raw argument token span plus its unquoted value.
struct RawArgToken {
    start: usize,
    end: usize,
    value: String,
}

fn scan_raw_arg_tokens(input: &str) -> Vec<RawArgToken> {
    let mut tokens = Vec::new();
    let mut quote: Option<char> = None;
    let mut start: Option<usize> = None;
    let mut token_end = 0usize;
    let mut value = String::new();
    for (index, ch) in input.char_indices() {
        match quote {
            Some(active) => {
                if ch == active {
                    quote = None;
                } else {
                    value.push(ch);
                }
                token_end = index + ch.len_utf8();
            }
            None => {
                if ch == '"' || ch == '\'' {
                    if start.is_none() {
                        start = Some(index);
                    }
                    quote = Some(ch);
                    token_end = index + ch.len_utf8();
                } else if ch.is_whitespace() {
                    if let Some(token_start) = start.take() {
                        tokens.push(RawArgToken {
                            start: token_start,
                            end: token_end,
                            value: std::mem::take(&mut value),
                        });
                    }
                    token_end = index + ch.len_utf8();
                } else {
                    if start.is_none() {
                        start = Some(index);
                    }
                    value.push(ch);
                    token_end = index + ch.len_utf8();
                }
            }
        }
    }
    if let Some(token_start) = start {
        tokens.push(RawArgToken {
            start: token_start,
            end: token_end,
            value,
        });
    }
    tokens
}

/// Rewrite `--agent pi` / `--agent omp` (which the pure domain parser does
/// not know yet) to a placeholder parsed provider, returning the real kind.
fn rewrite_new_provider_agent_args(input: &str) -> (String, Option<AgentKind>) {
    let tokens = scan_raw_arg_tokens(input);
    let mut replacements: Vec<(usize, usize, &'static str)> = Vec::new();
    let mut chosen = None;
    let mut index = 0;
    while index < tokens.len() {
        let token = &tokens[index];
        if token.value == "--agent" {
            if let Some(next) = tokens.get(index + 1)
                && let Some(kind @ (AgentKind::Pi | AgentKind::Omp)) =
                    crate::domain::command::parse_provider_id(&next.value)
            {
                chosen = Some(kind);
                replacements.push((next.start, next.end, "claude"));
            }
            index += 2;
            continue;
        }
        if let Some(raw) = token.value.strip_prefix("--agent=")
            && let Some(kind @ (AgentKind::Pi | AgentKind::Omp)) =
                crate::domain::command::parse_provider_id(raw)
        {
            chosen = Some(kind);
            replacements.push((token.start, token.end, "--agent=claude"));
        }
        index += 1;
    }
    if replacements.is_empty() {
        return (input.to_string(), None);
    }
    let mut rewritten = String::with_capacity(input.len());
    let mut cursor = 0;
    for (start, end, replacement) in replacements {
        if start < cursor {
            continue;
        }
        rewritten.push_str(&input[cursor..start]);
        rewritten.push_str(replacement);
        cursor = end;
    }
    rewritten.push_str(&input[cursor..]);
    (rewritten, chosen)
}

/// Parse `/new` arguments, accepting every stable provider id (`claude`,
/// `codex`, `opencode`, `pi`, `omp`) plus the legacy aliases.
pub fn parse_new_session_args(input: &str) -> Result<NewSessionArgs, String> {
    let (rewritten, provider) = rewrite_new_provider_agent_args(input);
    let mut args = crate::domain::new_session::parse_new_session_args(&rewritten)?;
    if let Some(kind) = provider
        && args.agent == Some(AgentKind::Claude)
    {
        args.agent = Some(kind);
    }
    Ok(args)
}

pub use crate::domain::new_session::{
    NewSessionContext, NewSessionCreated, NewSessionOpened, NewSessionRequest,
    blocked_state_message, broker_rejection_message, option_label, validate_project_path,
};

/// Clear rejection for a provider that the active profile has not enabled.
fn ensure_agent_enabled(
    profile: &crate::config::ProfileConfig,
    agent: AgentKind,
) -> Result<(), String> {
    if profile.enabled_agents().contains(&agent) {
        Ok(())
    } else {
        Err(format!(
            "{} (`{}`) 未在当前 Profile 启用；请在 `agents.enabled` / `agents.providers` 中启用。",
            agent.display_name(),
            agent.binary_name()
        ))
    }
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

impl CoreRuntime {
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
        let card = match self.render_wizard_step1_card(&pending, None).await {
            Ok(card) => card,
            Err(error) => {
                self.new_session_broker().remove_any(&request_id);
                return Err(error);
            }
        };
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

    /// Handle a CardKit 2.0 form submit callback. Form-contained buttons do
    /// not carry `behaviors`, so Feishu omits `action.value` and only sends
    /// `action.name` plus `form_value`. Route by the stable button name and
    /// look up the wizard by its card message id + operator + chat.
    pub(crate) async fn handle_new_session_form_submit(
        &self,
        form_name: &str,
        form_value: Option<&Value>,
        card_context: Option<&CardActionContext>,
        clicker: &str,
    ) -> Option<String> {
        if form_name != NEW_SESSION_FORM_NEXT_BUTTON {
            return None;
        }
        let Some(context) = card_context else {
            return Some("操作已失效，请重新发起。".to_string());
        };
        let message_id = context
            .open_message_id
            .as_deref()
            .filter(|value| !value.is_empty())
            .unwrap_or_default();
        let chat_id = context
            .open_chat_id
            .as_deref()
            .filter(|value| !value.is_empty())
            .unwrap_or_default();
        if message_id.is_empty() || chat_id.is_empty() || clicker.trim().is_empty() {
            return Some("操作已失效，请重新发起。".to_string());
        }
        let Some(snapshot) = self
            .new_session_broker()
            .find_pending_by_card(message_id, clicker, chat_id)
        else {
            return Some("该向导已失效，请重新发送 /new 打开创建向导。".to_string());
        };
        if snapshot.step != WizardStep::Step1 {
            return Some("操作已失效，请重新发起。".to_string());
        }
        if let Some(blocked) = blocked_state_message(snapshot.state) {
            return Some(blocked);
        }
        self.handle_wizard_next(
            &snapshot.request_id,
            &snapshot.operator,
            &snapshot.scope,
            &snapshot,
            form_value,
            card_context,
        )
        .await
    }

    /// Render the current wizard card to attach to the immediate callback
    /// response. CardKit callbacks happen before the ACK; a PATCH issued while
    /// handling the callback can be ignored or reverted by the client, so the
    /// updated card must travel in the callback response. This applies to form
    /// submits and every `/new` wizard action (project/agent/model/effort/back).
    pub async fn followup_card_for_wizard_callback(
        &self,
        action: &crate::domain::action::CardActionEvent,
    ) -> Option<RenderedCard> {
        let raw_name = action.action.raw.get("name").and_then(Value::as_str);
        let value_action = action.action.value.get("action").and_then(Value::as_str);
        let is_form_next = raw_name == Some(NEW_SESSION_FORM_NEXT_BUTTON);
        let is_wizard_action = value_action.is_some_and(is_new_session_action);
        if !is_form_next && !is_wizard_action {
            return None;
        }
        let operator = action.operator.open_id.as_deref()?;
        let context = action.card_context.as_ref()?;
        let message_id = context.open_message_id.as_deref()?;
        let chat_id = context.open_chat_id.as_deref()?;
        let snapshot = self
            .new_session_broker()
            .find_pending_by_card(message_id, operator, chat_id)?;
        match snapshot.step {
            WizardStep::Step1 => self.render_wizard_step1_card(&snapshot, None).await.ok(),
            WizardStep::Step2 => self.render_wizard_step2_card(&snapshot, None).await.ok(),
        }
    }

    /// Backwards-compatible helper for the form-submit callback path.
    pub async fn followup_card_for_form_submit(
        &self,
        action: &crate::domain::action::CardActionEvent,
    ) -> Option<RenderedCard> {
        self.followup_card_for_wizard_callback(action).await
    }

    async fn effective_defaults(&self, scope: &str) -> EffectiveDefaults {
        let profile = self.live_profile();
        let workspaces = self.workspace_store();
        let projects = self.projects_store();
        let scope_settings = self.scope_settings_store();
        let effective = crate::application::settings::resolve_effective_settings(
            &profile,
            scope,
            false,
            &self.default_workspace_dir,
            &*workspaces,
            &*projects,
            &*scope_settings,
        )
        .await;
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
            let exists = self
                .projects_store()
                .get(name)
                .await
                .ok()
                .flatten()
                .is_some();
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
        let saved_entry = self.projects_store().get(trimmed).await.ok().flatten();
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
        let existing_match = self
            .projects_store()
            .list()
            .await
            .unwrap_or_default()
            .into_iter()
            .find(|entry| {
                validate_project_path(&entry.realpath).ok().as_deref() == Some(canonical.as_path())
                    || entry.realpath == canonical_text
            });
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
            let existing = self.projects_store().get(&candidate).await.ok().flatten();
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
            let saved = self
                .projects_store()
                .get(project)
                .await
                .ok()
                .flatten()
                .is_some();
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
        ensure_agent_enabled(&self.live_profile(), agent)?;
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
            .await
            .map_err(|error| error.to_string())?;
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
        match self.projects_store().remove(&save.name).await {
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
        let store = self.scope_settings_store();
        let result = match previous {
            Some(previous) => store.set(chat_id, previous).await,
            None => store.remove(chat_id).await.map(|_| ()),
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
            display_locale: None,
        };

        // 1. Project record (optional custom-path save).
        if let Some(save) = &resolved.project.save {
            enum ProjectAction {
                Already,
                Conflict,
                Write,
            }
            let action = match self.projects_store().get(&save.name).await.ok().flatten() {
                Some(entry) if entry.realpath == save.realpath => ProjectAction::Already,
                Some(_) => ProjectAction::Conflict,
                None => ProjectAction::Write,
            };
            match action {
                ProjectAction::Already => preexisting.push("项目记录"),
                ProjectAction::Conflict => skipped_notes.push(format!(
                    "项目名「{}」已被其他路径占用，未保存项目记录",
                    save.name
                )),
                ProjectAction::Write => {
                    let projects = self.projects_store();
                    if let Err(error) = projects
                        .upsert(&save.name, &save.path, &save.realpath, now)
                        .await
                    {
                        let rollback = projects.remove(&save.name).await;
                        if let Err(rollback_error) = rollback {
                            tracing::warn!(
                                error = %rollback_error,
                                project = %save.name,
                                "failed to clear in-memory project after write failure"
                            );
                        }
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
            .get(chat_id)
            .await
            .ok()
            .flatten();
        let scope_result = self.scope_settings_store().set(chat_id, settings).await;
        if let Err(error) = scope_result {
            {
                let store = self.scope_settings_store();
                let cleanup = match previous_scope.clone() {
                    Some(previous) => store.set(chat_id, previous).await,
                    None => store.remove(chat_id).await.map(|_| ()),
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
        let previous_workspace = self.workspace_store().cwd_for(chat_id).await;
        let workspace_result = self
            .workspace_store()
            .set(chat_id, &resolved.project.canonical.to_string_lossy())
            .await;
        if let Err(error) = workspace_result {
            {
                let store = self.workspace_store();
                let cleanup = match previous_workspace {
                    Some(previous) => store.set(chat_id, &previous).await,
                    None => store.clear(chat_id).await.map(|_| ()),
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
        let locale = self.display_locale_for_scope(&created.chat_id).await;
        let model_label = created.model.as_deref().unwrap_or("跟随默认");
        let effort_label = created.effort.as_deref().unwrap_or("跟随默认");
        let summary = NewSessionSummaryCardInput {
            locale,
            group_name: &created.group_name,
            chat_id: &created.chat_id,
            project: &created.project_label,
            cwd: &cwd_text,
            agent: created.agent.display_name(),
            model: model_label,
            effort: effort_label,
        };
        let card = self.cards.new_session_welcome_card(&summary);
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
        let source_locale = self.display_locale_for_scope(&resolved.source_scope).await;
        let source_text = larkline_i18n::localize_text(
            source_locale,
            &format!(
                "✅ 已创建新会话「{}」（群 ID：{}）\n项目：{}\nAgent：{}\n模型：{}\n思考强度：{}",
                created.group_name,
                created.chat_id,
                created.project_label,
                created.agent.display_name(),
                model_label,
                effort_label,
            ),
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
    ) -> Result<RenderedCard, String> {
        let project_entries = self.projects_store().list().await.unwrap_or_default();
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
        let locale = self.display_locale_for_scope(&wizard.scope).await;
        Ok(self
            .cards
            .new_session_step1_card(&NewSessionStep1CardInput {
                locale,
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
    ) -> Result<RenderedCard, String> {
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
        let locale = self.display_locale_for_scope(&wizard.scope).await;
        Ok(self
            .cards
            .new_session_step2_card(&NewSessionStep2CardInput {
                locale,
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

    async fn render_wizard_error_card(&self, wizard: &PendingWizard, error: &str) -> RenderedCard {
        let locale = self.display_locale_for_scope(&wizard.scope).await;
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
        self.cards
            .new_session_error_card(&NewSessionErrorCardInput {
                locale,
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

    async fn render_wizard_committed_error_card(
        &self,
        created: &NewSessionCreated,
        error: &str,
    ) -> RenderedCard {
        let locale = self.display_locale_for_scope(&created.chat_id).await;
        let cwd_text = created.cwd.to_string_lossy().to_string();
        let summary = NewSessionSummaryCardInput {
            locale,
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
        self.cards.new_session_committed_error_card(&summary, error)
    }

    async fn render_wizard_created_card(&self, created: &NewSessionCreated) -> RenderedCard {
        let locale = self.display_locale_for_scope(&created.chat_id).await;
        let cwd_text = created.cwd.to_string_lossy().to_string();
        let summary = NewSessionSummaryCardInput {
            locale,
            group_name: &created.group_name,
            chat_id: &created.chat_id,
            project: &created.project_label,
            cwd: &cwd_text,
            agent: created.agent.display_name(),
            model: created.model.as_deref().unwrap_or("跟随默认"),
            effort: created.effort.as_deref().unwrap_or("跟随默认"),
        };
        self.cards.new_session_created_card(&summary)
    }

    async fn update_wizard_card(
        &self,
        wizard: &PendingWizard,
        card_context: Option<&CardActionContext>,
        card: RenderedCard,
    ) {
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
        let text = larkline_i18n::localize_text(
            self.display_locale_for_scope(&updated.scope).await,
            &format!("❌ 创建会话失败：{error}"),
        );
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
        let card = self.render_wizard_error_card(&updated, &error).await;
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
        if let Err(error) = ensure_agent_enabled(&self.live_profile(), kind) {
            self.show_step1_error(snapshot, card_context, &error).await;
            return Some(error);
        }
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
                let locale = self.display_locale_for_scope(&removed.scope).await;
                let card = self
                    .cards
                    .new_session_cancelled_card(locale, "未创建任何会话，也未写入设置。");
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
                let card = self.render_wizard_created_card(&created).await;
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
                let text = larkline_i18n::localize_text(
                    self.display_locale_for_scope(&updated.scope).await,
                    &format!("⚠️ {error}"),
                );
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
                let card = self
                    .render_wizard_committed_error_card(&created, &error)
                    .await;
                self.update_wizard_card(&updated, card_context, card).await;
                Some(error)
            }
        }
    }
}

pub(crate) fn new_session_context_from_message(message: &InboundMessage) -> NewSessionContext {
    NewSessionContext::new(
        scope_key(message),
        message.chat_id.0.clone(),
        (!message.message_id.0.is_empty()).then(|| message.message_id.0.clone()),
        message_sender_id(message).to_string(),
    )
}

#[cfg(test)]
mod tests;
