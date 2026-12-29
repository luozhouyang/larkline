//! `/new` session creation: argument parsing, the two-step wizard
//! state machine, server-side revalidation, group provisioning and
//! ScopeSettings/WorkspaceStore/ProjectStore writes.
//!
//! The command handler lives in `command.rs`; this module exposes the CoreRuntime
//! methods it needs:
//!
//! * `CoreRuntime::open_new_session_wizard(context)` sends step 1 of the wizard;
//! * `CoreRuntime::create_new_session(request)` validates and creates directly
//!   (used by `/new <args>`);
//! * `CoreRuntime::handle_new_session_callback(...)` is called by
//!   `run.rs::handle_card_action` for signed `new_session:*` callbacks.

mod command;
mod state;
mod wizard;

use wizard::WizardActionContext;

pub(crate) use command::handle_new_session_command;
pub use command::new_chat_alias_args;

use std::path::{Path, PathBuf};

use larkline_contract::model::action::CardActionContext;

use larkline_kernel::domain::card::RenderedCard;

use larkline_kernel::domain::message::InboundMessage;

use larkline_contract::model::ScopeSettings;
use larkline_contract::model::project::{is_valid_project_name, validate_project_name};
use larkline_kernel::config::AgentKind;

use serde_json::Value;

use larkline_contract::presentation::{
    NEW_SESSION_FORM_NEXT_BUTTON, NewSessionCardButton, NewSessionErrorCardInput,
    NewSessionStep1CardInput, NewSessionStep2CardInput, NewSessionSummaryCardInput,
};

use crate::presentation::reply;

use crate::chat::{CoreRuntime, message_sender_id, scope_key};

use larkline_kernel::domain::capabilities::{
    default_option, normalize_selection_value, validate_selection,
};

use larkline_contract::model::chat::CreatedChat;

pub use state::{
    BrokerRejection, DEFAULT_OPTION_ACTION_VALUE, MAX_GROUP_NAME_CHARS, NEW_SESSION_ACTION_PREFIX,
    NEW_SESSION_USAGE, NewSessionArgs, NewSessionBroker, PendingWizard, WizardAction, WizardState,
    WizardStep, agent_action_value, default_group_name, is_new_session_action, next_request_id,
    now_millis, validate_group_name,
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
                    crate::commands::parse_provider_id(&next.value)
            {
                chosen = Some(kind);
                replacements.push((next.start, next.end, "claude"));
            }
            index += 2;
            continue;
        }
        if let Some(raw) = token.value.strip_prefix("--agent=")
            && let Some(kind @ (AgentKind::Pi | AgentKind::Omp)) =
                crate::commands::parse_provider_id(raw)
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
    parse_new_session_args_localized(input, larkline_i18n::Localizer::zh())
}

/// Parse `/new` arguments with localized validation errors.
pub fn parse_new_session_args_localized(
    input: &str,
    locale: larkline_i18n::Localizer,
) -> Result<NewSessionArgs, String> {
    let (rewritten, provider) = rewrite_new_provider_agent_args(input);
    let mut args = state::parse_new_session_args(&rewritten, locale)?;
    if let Some(kind) = provider
        && args.agent == Some(AgentKind::Claude)
    {
        args.agent = Some(kind);
    }
    Ok(args)
}

pub use state::{
    NewSessionContext, NewSessionCreated, NewSessionOpened, NewSessionRequest,
    blocked_state_message, broker_rejection_message, option_label, validate_project_path,
};

/// Clear rejection for a provider that the active profile has not enabled.
fn ensure_agent_enabled(
    profile: &crate::config::ProfileConfig,
    agent: AgentKind,
    locale: larkline_i18n::Localizer,
) -> Result<(), String> {
    if profile.enabled_agents().contains(&agent) {
        Ok(())
    } else {
        Err(larkline_i18n::tr!(
            locale,
            "commands.session.new.agent_not_enabled",
            name = agent.display_name(),
            binary = agent.binary_name()
        ))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PersistedPart {
    ProjectRecord,
    ScopeSettings,
    Workspace,
}

impl PersistedPart {
    fn label(self, locale: larkline_i18n::Localizer) -> String {
        locale.t(
            match self {
                Self::ProjectRecord => "commands.session.new.label_project_record",
                Self::ScopeSettings => "commands.session.new.label_scope_settings",
                Self::Workspace => "commands.session.new.label_workspace",
            },
            &[],
        )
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

struct PersistenceFailure<'a> {
    locale: larkline_i18n::Localizer,
    resolved: &'a ResolvedNewSession,
    chat_id: &'a str,
    failed_detail: &'a str,
    project_expected: bool,
    preexisting: &'a [PersistedPart],
    written: &'a [PersistedPart],
    rollback_notes: &'a [String],
    skipped_notes: &'a [String],
}

fn persistence_failure_message(failure: PersistenceFailure<'_>) -> String {
    let PersistenceFailure {
        locale,
        resolved,
        chat_id,
        failed_detail,
        project_expected,
        preexisting,
        written,
        rollback_notes,
        skipped_notes,
    } = failure;
    let mut saved: Vec<PersistedPart> = Vec::new();
    for part in preexisting.iter().chain(written.iter()) {
        if !saved.contains(part) {
            saved.push(*part);
        }
    }
    let mut not_saved: Vec<PersistedPart> = Vec::new();
    if project_expected && !saved.contains(&PersistedPart::ProjectRecord) {
        not_saved.push(PersistedPart::ProjectRecord);
    }
    if !saved.contains(&PersistedPart::ScopeSettings) {
        not_saved.push(PersistedPart::ScopeSettings);
    }
    if !saved.contains(&PersistedPart::Workspace) {
        not_saved.push(PersistedPart::Workspace);
    }
    let chat_display = if chat_id.trim().is_empty() {
        locale.t("commands.session.new.unknown", &[])
    } else {
        chat_id.trim().to_string()
    };
    let separator = locale.t("commands.session.new.list_separator", &[]);
    let none_label = locale.t("commands.session.none", &[]);
    let saved_text = if saved.is_empty() {
        none_label.clone()
    } else {
        saved
            .iter()
            .map(|part| part.label(locale))
            .collect::<Vec<_>>()
            .join(&separator)
    };
    let not_saved_text = if not_saved.is_empty() {
        none_label
    } else {
        not_saved
            .iter()
            .map(|part| part.label(locale))
            .collect::<Vec<_>>()
            .join(&separator)
    };
    let mut message = larkline_i18n::tr!(
        locale,
        "commands.session.new.persistence_failure",
        group = resolved.group_name,
        chat_id = chat_display,
        detail = failed_detail,
        saved = saved_text,
        not_saved = not_saved_text
    );
    let note_separator = locale.t("commands.session.new.semicolon_separator", &[]);
    if !rollback_notes.is_empty() {
        message.push_str(&larkline_i18n::tr!(
            locale,
            "commands.session.new.rollback_prefix",
            notes = rollback_notes.join(&note_separator)
        ));
    }
    if !skipped_notes.is_empty() {
        message.push_str(&larkline_i18n::tr!(
            locale,
            "commands.session.new.note_suffix",
            notes = skipped_notes.join(&note_separator)
        ));
    }
    message.push_str(&locale.t("commands.session.new.committed_followup", &[]));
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
        let locale = self.localizer_for_scope(&scope).await;
        if operator.is_empty() || scope.is_empty() || chat_id.is_empty() {
            return Err(locale.t("commands.session.new.missing_context_wizard", &[]));
        }
        let defaults = self.effective_defaults(&scope).await;
        let default_project = self
            .resolve_default_project(locale, defaults.project_name.as_deref(), &defaults.cwd)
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
        let card = match self.render_wizard_step1_card(&pending, None, locale).await {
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
                Err(larkline_i18n::tr!(
                    locale,
                    "commands.session.new.send_card_failed",
                    error = error
                ))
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
        let locale = self.localizer_for_scope(&request.scope).await;
        let resolved = self.resolve_request_selection(&request, locale).await?;
        let provisioned = self.provision_new_session_group(&resolved, locale).await?;
        let created = self.new_session_created_value(&resolved, &provisioned.chat_id);
        self.persist_new_session_stores(&resolved, &created.chat_id, locale)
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
        let locale = self.localizer_for_scope(scope).await;
        if scope.is_empty() || operator.is_empty() || request_id.is_empty() {
            return Some(locale.t("commands.session.new.action_invalid", &[]));
        }
        if !self.callback_tokens().verify(scope, action_name, token) {
            tracing::warn!(
                scope,
                action_name,
                "rejected new-session wizard callback with bad token"
            );
            return Some(locale.t("commands.session.new.action_invalid", &[]));
        }
        let Some(action) = WizardAction::parse(action_name) else {
            return Some(locale.t("commands.session.new.action_invalid", &[]));
        };
        if action.request_id() != request_id {
            return Some(locale.t("commands.session.new.action_invalid", &[]));
        }
        if clicker.is_empty() || clicker != operator {
            return Some(locale.t("commands.session.new.only_operator", &[]));
        }
        let clicked_chat = card_context
            .and_then(|context| context.open_chat_id.as_deref())
            .unwrap_or_default();
        let Some(snapshot) = self.new_session_broker().get(request_id) else {
            return Some(locale.t("commands.session.new.wizard_expired", &[]));
        };
        if snapshot.operator != operator || snapshot.scope != scope {
            return Some(locale.t("commands.session.new.action_invalid", &[]));
        }
        if clicked_chat.is_empty() || clicked_chat != snapshot.chat_id {
            tracing::warn!(
                scope,
                clicked_chat,
                expected_chat = %snapshot.chat_id,
                "rejected new-session wizard callback from another chat"
            );
            return Some(locale.t("commands.session.new.action_invalid", &[]));
        }
        if let Some(blocked) = blocked_state_message(snapshot.state, locale) {
            return Some(blocked);
        }

        let context = WizardActionContext {
            request_id,
            operator,
            scope,
            snapshot: &snapshot,
            card_context,
            locale,
        };
        match action {
            WizardAction::Next { .. } => self.handle_wizard_next(&context, form_value).await,
            WizardAction::SelectProject { value, .. } => {
                self.handle_wizard_select_project(&context, &value).await
            }
            WizardAction::SelectAgent { value, .. } => {
                self.handle_wizard_select_agent(&context, &value).await
            }
            WizardAction::SelectModel { value, .. } => {
                self.handle_wizard_select_model(&context, &value).await
            }
            WizardAction::SelectEffort { value, .. } => {
                self.handle_wizard_select_effort(&context, &value).await
            }
            WizardAction::Back { .. } => self.handle_wizard_back(&context).await,
            WizardAction::Cancel { .. } => self.handle_wizard_cancel(&context).await,
            WizardAction::Confirm { .. } | WizardAction::Retry { .. } => {
                self.handle_wizard_confirm(
                    request_id,
                    operator,
                    scope,
                    &snapshot,
                    card_context,
                    locale,
                )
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
        let locale = self
            .localizer_for_scope(
                card_context
                    .and_then(|context| context.open_chat_id.as_deref())
                    .unwrap_or_default(),
            )
            .await;
        let Some(context) = card_context else {
            return Some(locale.t("commands.session.new.action_invalid", &[]));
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
            return Some(locale.t("commands.session.new.action_invalid", &[]));
        }
        let Some(snapshot) = self
            .new_session_broker()
            .find_pending_by_card(message_id, clicker, chat_id)
        else {
            return Some(locale.t("commands.session.new.wizard_expired", &[]));
        };
        if snapshot.step != WizardStep::Step1 {
            return Some(locale.t("commands.session.new.action_invalid", &[]));
        }
        if let Some(blocked) = blocked_state_message(snapshot.state, locale) {
            return Some(blocked);
        }
        let context = WizardActionContext {
            request_id: &snapshot.request_id,
            operator: &snapshot.operator,
            scope: &snapshot.scope,
            snapshot: &snapshot,
            card_context,
            locale,
        };
        self.handle_wizard_next(&context, form_value).await
    }

    /// Render the current wizard card to attach to the immediate callback
    /// response. CardKit callbacks happen before the ACK; a PATCH issued while
    /// handling the callback can be ignored or reverted by the client, so the
    /// updated card must travel in the callback response. This applies to form
    /// submits and every `/new` wizard action (project/agent/model/effort/back).
    pub async fn followup_card_for_wizard_callback(
        &self,
        action: &larkline_contract::model::action::CardActionEvent,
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
        let locale = self.localizer_for_scope(&snapshot.scope).await;
        match snapshot.step {
            WizardStep::Step1 => self
                .render_wizard_step1_card(&snapshot, None, locale)
                .await
                .ok(),
            WizardStep::Step2 => self
                .render_wizard_step2_card(&snapshot, None, locale)
                .await
                .ok(),
        }
    }

    /// Backwards-compatible helper for the form-submit callback path.
    pub async fn followup_card_for_form_submit(
        &self,
        action: &larkline_contract::model::action::CardActionEvent,
    ) -> Option<RenderedCard> {
        self.followup_card_for_wizard_callback(action).await
    }

    async fn effective_defaults(&self, scope: &str) -> EffectiveDefaults {
        let profile = self.live_profile();
        let workspaces = self.workspace_store();
        let projects = self.projects_store();
        let scope_settings = self.scope_settings_store();
        let effective = crate::settings::resolve_effective_settings(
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
        locale: larkline_i18n::Localizer,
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
                return self.resolve_project_input(locale, name, None).await;
            }
        }
        let cwd_text = cwd.to_string_lossy().to_string();
        if validate_project_path(&cwd_text, locale).is_ok() {
            return self.resolve_project_input(locale, &cwd_text, None).await;
        }
        if cwd.is_absolute() && std::fs::create_dir_all(cwd).is_ok() {
            return self.resolve_project_input(locale, &cwd_text, None).await;
        }
        Err(larkline_i18n::tr!(
            locale,
            "commands.session.new.default_cwd_unavailable",
            cwd = cwd.display()
        ))
    }

    async fn resolve_project_input(
        &self,
        locale: larkline_i18n::Localizer,
        input: &str,
        explicit_save_name: Option<&str>,
    ) -> Result<ResolvedProject, String> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err(locale.t("commands.session.new.project_path_empty", &[]));
        }
        let saved_entry = self.projects_store().get(trimmed).await.ok().flatten();
        if let Some(entry) = saved_entry {
            let canonical = validate_project_path(&entry.realpath, locale).map_err(|error| {
                larkline_i18n::tr!(
                    locale,
                    "commands.session.new.project_entry_unavailable",
                    name = entry.name,
                    error = error
                )
            })?;
            return Ok(ResolvedProject {
                name: Some(entry.name.clone()),
                label: entry.name.clone(),
                canonical,
                save: None,
            });
        }
        let canonical = validate_project_path(trimmed, locale)?;
        let canonical_text = canonical.to_string_lossy().to_string();
        let existing_match = self
            .projects_store()
            .list()
            .await
            .unwrap_or_default()
            .into_iter()
            .find(|entry| {
                validate_project_path(&entry.realpath, locale)
                    .ok()
                    .as_deref()
                    == Some(canonical.as_path())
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
            validate_project_name(name).map_err(|error| {
                larkline_i18n::tr!(
                    locale,
                    "commands.session.new.project_name_invalid",
                    error = error
                )
            })?;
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
                    return Err(larkline_i18n::tr!(
                        locale,
                        "commands.session.new.project_name_taken",
                        candidate = candidate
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
        locale: larkline_i18n::Localizer,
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
                return self.resolve_project_input(locale, project, None).await;
            }
        }
        if let Some(cwd) = wizard
            .selected_cwd
            .as_deref()
            .filter(|value| !value.trim().is_empty())
        {
            return self
                .resolve_project_input(locale, cwd, wizard.save_project_name.as_deref())
                .await;
        }
        if let Some(project) = wizard
            .selected_project
            .as_deref()
            .filter(|value| !value.trim().is_empty())
        {
            return self
                .resolve_project_input(locale, project, wizard.save_project_name.as_deref())
                .await;
        }
        Err(locale.t("commands.session.new.select_project_required", &[]))
    }

    async fn revalidate_wizard_selection(
        &self,
        wizard: &PendingWizard,
        locale: larkline_i18n::Localizer,
    ) -> Result<ResolvedNewSession, String> {
        let project = self.resolve_pending_project(locale, wizard).await?;
        let caps = self
            .agent_registry()
            .capabilities(
                wizard.selected_agent,
                Some(project.canonical.as_path()),
                locale,
            )
            .await;
        let validated = validate_selection(
            &caps,
            wizard.selected_model.as_deref(),
            wizard.selected_effort.as_deref(),
        )
        .map_err(|error| error.localized(locale))?;
        let group_name = match wizard
            .group_name
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            Some(name) => validate_group_name(name, locale)?,
            None => default_group_name(&project.label, validated.agent, locale),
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
        locale: larkline_i18n::Localizer,
    ) -> Result<ResolvedNewSession, String> {
        let operator = request.operator.trim().to_string();
        if operator.is_empty() {
            return Err(locale.t("commands.session.new.missing_operator_create", &[]));
        }
        let scope = request.scope.trim().to_string();
        let chat_id = request.chat_id.trim().to_string();
        if scope.is_empty() || chat_id.is_empty() {
            return Err(locale.t("commands.session.new.missing_source_scope", &[]));
        }
        let defaults = self.effective_defaults(&scope).await;
        let project = match request
            .project
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            Some(project) => {
                self.resolve_project_input(locale, project, request.save_project_name.as_deref())
                    .await?
            }
            None => {
                self.resolve_default_project(
                    locale,
                    defaults.project_name.as_deref(),
                    &defaults.cwd,
                )
                .await?
            }
        };
        let agent = request.agent.unwrap_or(defaults.agent);
        ensure_agent_enabled(&self.live_profile(), agent, locale)?;
        let caps = self
            .agent_registry()
            .capabilities(agent, Some(project.canonical.as_path()), locale)
            .await;
        if !caps.available {
            let error = validate_selection(&caps, None, None)
                .err()
                .map(|error| error.localized(locale))
                .unwrap_or_else(|| {
                    larkline_i18n::tr!(
                        locale,
                        "commands.session.new.agent_unavailable",
                        agent = agent.display_name()
                    )
                });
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
                .map_err(|error| error.localized(locale))?;
        let group_name = match request
            .group_name
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            Some(name) => validate_group_name(name, locale)?,
            None => default_group_name(&project.label, validated.agent, locale),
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
        locale: larkline_i18n::Localizer,
    ) -> Result<CreatedChat, String> {
        let operator = resolved.operator.trim();
        if operator.is_empty() {
            return Err(locale.t("commands.session.new.missing_operator_provision", &[]));
        }
        let provisioner = self.chat_provisioner();
        let created = provisioner
            .create_group(&resolved.group_name, &[operator.to_string()], locale)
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
        locale: larkline_i18n::Localizer,
        save: Option<&ProjectSave>,
        written: &mut Vec<PersistedPart>,
        rollback_notes: &mut Vec<String>,
    ) {
        if !written.contains(&PersistedPart::ProjectRecord) {
            return;
        }
        let Some(save) = save else {
            written.retain(|part| *part != PersistedPart::ProjectRecord);
            return;
        };
        match self.projects_store().remove(&save.name).await {
            Ok(_) => {
                written.retain(|part| *part != PersistedPart::ProjectRecord);
                rollback_notes.push(locale.t("commands.session.new.rollback_project_record", &[]));
            }
            Err(error) => rollback_notes.push(larkline_i18n::tr!(
                locale,
                "commands.session.new.rollback_project_record_failed",
                error = error
            )),
        }
    }

    async fn rollback_scope_save(
        &self,
        locale: larkline_i18n::Localizer,
        chat_id: &str,
        previous: Option<ScopeSettings>,
        written: &mut Vec<PersistedPart>,
        rollback_notes: &mut Vec<String>,
    ) {
        if !written.contains(&PersistedPart::ScopeSettings) {
            return;
        }
        let store = self.scope_settings_store();
        let result = match previous {
            Some(previous) => store.set(chat_id, previous).await,
            None => store.remove(chat_id).await.map(|_| ()),
        };
        match result {
            Ok(()) => {
                written.retain(|part| *part != PersistedPart::ScopeSettings);
                rollback_notes.push(locale.t("commands.session.new.rollback_scope_settings", &[]));
            }
            Err(error) => rollback_notes.push(larkline_i18n::tr!(
                locale,
                "commands.session.new.rollback_scope_settings_failed",
                error = error
            )),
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
        locale: larkline_i18n::Localizer,
    ) -> Result<(), String> {
        let chat_id = chat_id.trim();
        let project_expected = resolved.project.save.is_some();
        let mut preexisting: Vec<PersistedPart> = Vec::new();
        let mut written: Vec<PersistedPart> = Vec::new();
        let mut rollback_notes: Vec<String> = Vec::new();
        let mut skipped_notes: Vec<String> = Vec::new();
        if chat_id.is_empty() {
            return Err(persistence_failure_message(PersistenceFailure {
                locale,
                resolved,
                chat_id,
                failed_detail: &locale.t("commands.session.new.chat_id_empty", &[]),
                project_expected,
                preexisting: &preexisting,
                written: &written,
                rollback_notes: &rollback_notes,
                skipped_notes: &skipped_notes,
            }));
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
                ProjectAction::Already => preexisting.push(PersistedPart::ProjectRecord),
                ProjectAction::Conflict => skipped_notes.push(larkline_i18n::tr!(
                    locale,
                    "commands.session.new.project_name_conflict_skipped",
                    name = save.name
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
                        return Err(persistence_failure_message(PersistenceFailure {
                            locale,
                            resolved,
                            chat_id,
                            failed_detail: &larkline_i18n::tr!(
                                locale,
                                "commands.session.new.write_project_record_failed",
                                error = error
                            ),
                            project_expected,
                            preexisting: &preexisting,
                            written: &written,
                            rollback_notes: &rollback_notes,
                            skipped_notes: &skipped_notes,
                        }));
                    }
                    written.push(PersistedPart::ProjectRecord);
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
                locale,
                resolved.project.save.as_ref(),
                &mut written,
                &mut rollback_notes,
            )
            .await;
            return Err(persistence_failure_message(PersistenceFailure {
                locale,
                resolved,
                chat_id,
                failed_detail: &larkline_i18n::tr!(
                    locale,
                    "commands.session.new.write_scope_settings_failed",
                    error = error
                ),
                project_expected,
                preexisting: &preexisting,
                written: &written,
                rollback_notes: &rollback_notes,
                skipped_notes: &skipped_notes,
            }));
        }
        written.push(PersistedPart::ScopeSettings);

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
                locale,
                chat_id,
                previous_scope.clone(),
                &mut written,
                &mut rollback_notes,
            )
            .await;
            self.rollback_project_save(
                locale,
                resolved.project.save.as_ref(),
                &mut written,
                &mut rollback_notes,
            )
            .await;
            return Err(persistence_failure_message(PersistenceFailure {
                locale,
                resolved,
                chat_id,
                failed_detail: &larkline_i18n::tr!(
                    locale,
                    "commands.session.new.write_workspace_failed",
                    error = error
                ),
                project_expected,
                preexisting: &preexisting,
                written: &written,
                rollback_notes: &rollback_notes,
                skipped_notes: &skipped_notes,
            }));
        }
        written.push(PersistedPart::Workspace);
        Ok(())
    }

    async fn send_new_session_success_effects(
        &self,
        resolved: &ResolvedNewSession,
        created: &NewSessionCreated,
    ) {
        let cwd_text = created.cwd.to_string_lossy().to_string();
        let locale = self.localizer_for_scope(&created.chat_id).await;
        let follow_default = locale.t("commands.session.follow_default", &[]);
        let model_label = created.model.as_deref().unwrap_or(&follow_default);
        let effort_label = created.effort.as_deref().unwrap_or(&follow_default);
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
        let source_locale = self.localizer_for_scope(&resolved.source_scope).await;
        let source_follow_default = source_locale.t("commands.session.follow_default", &[]);
        let source_model = created.model.as_deref().unwrap_or(&source_follow_default);
        let source_effort = created.effort.as_deref().unwrap_or(&source_follow_default);
        let source_text = larkline_i18n::tr!(
            source_locale,
            "commands.session.new.created_reply",
            group = created.group_name,
            chat_id = created.chat_id,
            project = created.project_label,
            agent = created.agent.display_name(),
            model = source_model,
            effort = source_effort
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
