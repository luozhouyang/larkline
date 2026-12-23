//! Feishu/Lark adapter for the unified permission / question model.
//!
//! The adapter is pure: it turns unified `PermissionRequest` /
//! `QuestionRequest` values into approval / question card models and validates
//! callback payloads back into unified decisions. No network call is made
//! here. Signing uses the existing [`CallbackTokenPort`] so action names stay
//! compatible with the bridge's process-local callback token contract.
//!
//! Callback validation fails closed on:
//!
//! * interaction id / kind mismatch;
//! * profile mismatch (when a profile is bound into the card);
//! * expiry (`expires_at` from the pending interaction or request);
//! * operator mismatch (the clicker must be the initiating operator);
//! * tampered action fields or invalid callback token;
//! * illegal option / question indices or choices.

use std::fmt;

use serde_json::{Map, Value, json};

use larkline_core::application::interactions::policy::redact_sensitive_text;
use larkline_core::application::permissions::{
    DEFAULT_INTERACTION_TIMEOUT_SECS, decision_for_option, provider_option_id_for,
};
use larkline_core::application::presentation::acp_permission_option_label;
use larkline_core::application::presentation::cards::{
    AcpPermissionCardInput, AcpPermissionCardOption, QuestionCardInput, QuestionCardQuestion,
    QuestionHybridCardInput, QuestionOptionButton, QuestionTextCardInput,
};
use larkline_core::domain::interaction::acp_permission_action;
use larkline_core::ports::CallbackTokenPort;
use larkline_kernel::domain::card::RenderedCard;
use larkline_kernel::domain::event::{
    UserQuestion as LegacyUserQuestion, UserQuestionOption as LegacyUserQuestionOption,
};
use larkline_kernel::domain::ids::InteractionId;
use larkline_kernel::domain::interaction::{
    InteractionPayload, InteractionStatus, PendingInteraction, PermissionDecision,
    PermissionOption, PermissionRequest, QuestionAnswer, QuestionRequest, QuestionResponse,
};
use larkline_kernel::domain::permission::PermissionOptionKind;

use crate::cards::render;

/// Callback action prefix for unified permission option buttons.
pub const PERMISSION_ACTION_PREFIX: &str = "acp_permission:";
/// Callback action prefix for unified question option/submit buttons.
pub const QUESTION_ACTION_PREFIX: &str = "answer:";
/// Legacy approval action prefix (`approval:<decision>:<request>:<operator>:<run>`).
pub const APPROVAL_ACTION_PREFIX: &str = "approval:";

/// Default timeout shown on cards (5 minutes, matching core's unified default).
pub const DEFAULT_TIMEOUT_MINUTES: u64 = (DEFAULT_INTERACTION_TIMEOUT_SECS / 60) as u64;

/// Build the signed action name for one unified permission option button.
///
/// Compatible with the existing `acp_permission` callback action contract:
/// `acp_permission:<option_index>:<run_id>:<request_id>:<operator>`.
pub fn permission_option_action(
    run_id: u64,
    request_id: &str,
    option_index: usize,
    operator: &str,
) -> String {
    acp_permission_action(run_id, request_id, option_index, operator)
}

/// New provider-neutral permission action name.
///
/// `permission:<option_index>:<run_id>:<request_id>:<operator>`.
pub fn permission_action(
    run_id: u64,
    request_id: &str,
    option_index: usize,
    operator: &str,
) -> String {
    format!("permission:{option_index}:{run_id}:{request_id}:{operator}")
}

/// Legacy approval action name (`approval:<decision>:<request>:<operator>:<run_id>`).
pub fn approval_action(decision: &str, request_id: &str, operator: &str, run_id: u64) -> String {
    format!("approval:{decision}:{request_id}:{operator}:{run_id}")
}

/// Build the signed action name for one question option/submit button.
///
/// Compatible with the existing `answer:` action contract:
/// `answer:<request_id>:<question_index>:<option_index>:<option|submit>:<operator>:<run_id>`.
pub fn question_action(
    request_id: &str,
    question_index: usize,
    option_index: usize,
    submit: bool,
    operator: &str,
    run_id: u64,
) -> String {
    format!(
        "answer:{request_id}:{question_index}:{option_index}:{}:{operator}:{run_id}",
        if submit { "submit" } else { "option" }
    )
}

pub fn question_option_action(
    request_id: &str,
    question_index: usize,
    option_index: usize,
    operator: &str,
    run_id: u64,
) -> String {
    question_action(
        request_id,
        question_index,
        option_index,
        false,
        operator,
        run_id,
    )
}

pub fn question_submit_action(request_id: &str, operator: &str, run_id: u64) -> String {
    question_action(request_id, 0, 0, true, operator, run_id)
}

/// Binding context for a rendered card (scope, operator, run and profile).
#[derive(Debug, Clone)]
pub struct CardBinding<'a> {
    pub scope: &'a str,
    pub operator: &'a str,
    pub run_id: u64,
    pub profile_id: Option<&'a str>,
    pub timeout_minutes: u64,
}

impl<'a> CardBinding<'a> {
    pub fn new(scope: &'a str, operator: &'a str, run_id: u64) -> Self {
        Self {
            scope,
            operator,
            run_id,
            profile_id: None,
            timeout_minutes: DEFAULT_TIMEOUT_MINUTES,
        }
    }

    pub fn with_profile(mut self, profile_id: &'a str) -> Self {
        self.profile_id = Some(profile_id);
        self
    }

    pub fn with_timeout_minutes(mut self, timeout_minutes: u64) -> Self {
        self.timeout_minutes = timeout_minutes;
        self
    }
}

/// One unified permission option rendered as a signed button.
#[derive(Debug, Clone, PartialEq)]
pub struct PermissionCardButton {
    /// Index in the original unified request option list.
    pub option_index: usize,
    pub option_id: String,
    pub provider_option_id: Option<String>,
    pub label: String,
    pub kind: PermissionOptionKind,
    pub action: String,
    pub token: String,
}

/// Approval card model derived from a unified permission request.
#[derive(Debug, Clone, PartialEq)]
pub struct PermissionCardModel {
    pub interaction_id: InteractionId,
    pub provider_id: String,
    pub title: String,
    pub description: Option<String>,
    pub preview: String,
    pub kind_label: String,
    pub scope: String,
    pub operator: String,
    pub run_id: u64,
    pub profile_id: Option<String>,
    pub timeout_minutes: u64,
    pub expires_at_ms: Option<i64>,
    pub buttons: Vec<PermissionCardButton>,
}

impl PermissionCardModel {
    /// Render the Feishu CardKit 2.0 JSON document.
    pub fn to_card(&self) -> Value {
        let options: Vec<AcpPermissionCardOption> = self
            .buttons
            .iter()
            .map(|button| AcpPermissionCardOption {
                option_index: button.option_index,
                name: button.option_id.clone(),
                kind: button.kind,
                action: button.action.clone(),
                token: button.token.clone(),
            })
            .collect();
        let context = format!("{} · {}", self.provider_id, self.kind_label);
        let mut card = render::acp_permission_card(&AcpPermissionCardInput {
            scope: &self.scope,
            operator: &self.operator,
            run_id: self.run_id,
            request_id: self.interaction_id.as_str(),
            tool_title: &self.title,
            tool_kind: Some(&self.kind_label),
            preview: &self.preview,
            context: Some(&context),
            options: &options,
            timeout_minutes: self.timeout_minutes,
        });
        inject_profile_id(&mut card, self.profile_id.as_deref());
        card
    }

    pub fn to_rendered_card(&self) -> Result<RenderedCard, String> {
        RenderedCard::from_value(self.to_card()).map_err(|error| error.to_string())
    }
}

/// One question option rendered as a signed button.
#[derive(Debug, Clone, PartialEq)]
pub struct QuestionCardOption {
    pub option_index: usize,
    pub label: String,
    pub description: Option<String>,
    pub action: String,
    pub token: String,
}

/// One question in the rendered card model.
#[derive(Debug, Clone, PartialEq)]
pub struct QuestionCardItem {
    pub question_id: String,
    pub header: Option<String>,
    pub question: String,
    pub multi_select: bool,
    pub is_other: bool,
    pub is_secret: bool,
    pub options: Vec<QuestionCardOption>,
}

/// Question card model derived from a unified question request.
#[derive(Debug, Clone, PartialEq)]
pub struct QuestionCardModel {
    pub interaction_id: InteractionId,
    pub provider_id: String,
    pub title: String,
    pub scope: String,
    pub operator: String,
    pub run_id: u64,
    pub profile_id: Option<String>,
    pub timeout_minutes: u64,
    pub expires_at_ms: Option<i64>,
    pub questions: Vec<QuestionCardItem>,
    pub submit_action: String,
    pub submit_token: String,
}

impl QuestionCardModel {
    fn legacy_questions(&self) -> Vec<LegacyUserQuestion> {
        self.questions
            .iter()
            .map(|question| LegacyUserQuestion {
                id: question.question_id.clone(),
                header: question.header.clone().unwrap_or_default(),
                question: question.question.clone(),
                options: question
                    .options
                    .iter()
                    .map(|option| LegacyUserQuestionOption {
                        label: option.label.clone(),
                        description: option.description.clone().unwrap_or_default(),
                    })
                    .collect(),
                multi_select: question.multi_select,
                is_other: question.is_other,
                is_secret: question.is_secret,
            })
            .collect()
    }

    /// Render the Feishu CardKit 2.0 JSON document using the existing card
    /// renderers (plain option card, hybrid options+text form, or text form).
    pub fn to_card(&self) -> Value {
        let legacy = self.legacy_questions();
        let all_clickable = self
            .questions
            .iter()
            .all(|question| !question.options.is_empty() && !question.is_other);
        let any_multi = self.questions.iter().any(|question| question.multi_select);
        let mut card = if all_clickable {
            let questions: Vec<QuestionCardQuestion> = self
                .questions
                .iter()
                .map(|question| QuestionCardQuestion {
                    header: question.header.clone().unwrap_or_default(),
                    question: question.question.clone(),
                    options: question
                        .options
                        .iter()
                        .map(|option| QuestionOptionButton {
                            label: option.label.clone(),
                            description: option.description.clone().unwrap_or_default(),
                            action: option.action.clone(),
                            token: option.token.clone(),
                        })
                        .collect(),
                    selected: Vec::new(),
                    multi_select: question.multi_select,
                    locked: false,
                })
                .collect();
            let submit =
                any_multi.then_some((self.submit_action.as_str(), self.submit_token.as_str()));
            render::question_card(&QuestionCardInput {
                scope: &self.scope,
                operator: &self.operator,
                run_id: self.run_id,
                request_id: self.interaction_id.as_str(),
                questions: &questions,
                submit_action: submit,
                timeout_minutes: self.timeout_minutes,
            })
        } else if self
            .questions
            .iter()
            .any(|question| !question.options.is_empty())
        {
            let selected = vec![Vec::new(); self.questions.len()];
            let option_actions: Vec<Vec<(String, String)>> = self
                .questions
                .iter()
                .map(|question| {
                    question
                        .options
                        .iter()
                        .map(|option| (option.action.clone(), option.token.clone()))
                        .collect()
                })
                .collect();
            render::question_hybrid_card(&QuestionHybridCardInput {
                scope: &self.scope,
                operator: &self.operator,
                run_id: self.run_id,
                request_id: self.interaction_id.as_str(),
                questions: &legacy,
                selected: &selected,
                option_actions: &option_actions,
                submit_action: &self.submit_action,
                submit_token: &self.submit_token,
                timeout_minutes: self.timeout_minutes,
            })
        } else {
            render::question_text_card(&QuestionTextCardInput {
                scope: &self.scope,
                operator: &self.operator,
                run_id: self.run_id,
                request_id: self.interaction_id.as_str(),
                questions: &legacy,
                submit_action: &self.submit_action,
                submit_token: &self.submit_token,
                timeout_minutes: self.timeout_minutes,
            })
        };
        inject_profile_id(&mut card, self.profile_id.as_deref());
        card
    }

    pub fn to_rendered_card(&self) -> Result<RenderedCard, String> {
        RenderedCard::from_value(self.to_card()).map_err(|error| error.to_string())
    }
}

fn permission_kind_label(kind: &larkline_kernel::domain::interaction::PermissionKind) -> String {
    use larkline_kernel::domain::interaction::PermissionKind::*;
    match kind {
        Tool => "tool",
        FileRead => "file_read",
        FileWrite => "file_write",
        Command => "command",
        Network => "network",
        Mcp => "mcp",
        Other => "other",
    }
    .to_string()
}

fn permission_preview(request: &PermissionRequest) -> String {
    let mut parts = Vec::new();
    if let Some(command) = request
        .command
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        parts.push(format!("$ {}", redact_sensitive_text(command)));
    }
    if let Some(resource) = request
        .resource
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        parts.push(format!("资源：{}", redact_sensitive_text(resource)));
    }
    if let Some(description) = request
        .description
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        parts.push(redact_sensitive_text(description));
    }
    if parts.is_empty() {
        redact_sensitive_text(&request.title)
    } else {
        redact_sensitive_text(&parts.join("\n"))
    }
}

/// Convert a unified permission request into a signed Feishu approval card
/// model (pure; no network call).
pub fn build_permission_card(
    request: &PermissionRequest,
    binding: &CardBinding<'_>,
    tokens: &dyn CallbackTokenPort,
) -> PermissionCardModel {
    let mut buttons = Vec::new();
    for (option_index, option) in request.options.iter().enumerate() {
        let Some(label) = acp_permission_option_label(option.kind, &option.label) else {
            // An `Other` option with no label cannot be presented legally.
            continue;
        };
        let action = permission_option_action(
            binding.run_id,
            request.id.as_str(),
            option_index,
            binding.operator,
        );
        let token = tokens.sign(binding.scope, &action);
        buttons.push(PermissionCardButton {
            option_index,
            option_id: option.id.clone(),
            provider_option_id: Some(provider_option_id_for(option)),
            label,
            kind: option.kind,
            action,
            token,
        });
    }
    PermissionCardModel {
        interaction_id: request.id.clone(),
        provider_id: request.provider_id.to_string(),
        title: redact_sensitive_text(&request.title),
        description: request.description.as_deref().map(redact_sensitive_text),
        preview: permission_preview(request),
        kind_label: permission_kind_label(&request.kind),
        scope: binding.scope.to_string(),
        operator: binding.operator.to_string(),
        run_id: binding.run_id,
        profile_id: binding.profile_id.map(str::to_string),
        timeout_minutes: binding.timeout_minutes,
        expires_at_ms: request
            .expires_at
            .map(|expires_at| expires_at.timestamp_millis()),
        buttons,
    }
}

/// Convert a unified question request into a signed Feishu question card
/// model (pure; no network call).
pub fn build_question_card(
    request: &QuestionRequest,
    binding: &CardBinding<'_>,
    tokens: &dyn CallbackTokenPort,
) -> QuestionCardModel {
    let submit_action =
        question_submit_action(request.id.as_str(), binding.operator, binding.run_id);
    let submit_token = tokens.sign(binding.scope, &submit_action);
    let questions = request
        .questions
        .iter()
        .enumerate()
        .map(|(question_index, question)| {
            let options = question
                .options
                .iter()
                .enumerate()
                .map(|(option_index, option)| {
                    let action = question_option_action(
                        request.id.as_str(),
                        question_index,
                        option_index,
                        binding.operator,
                        binding.run_id,
                    );
                    let token = tokens.sign(binding.scope, &action);
                    QuestionCardOption {
                        option_index,
                        label: option.label.clone(),
                        description: option.description.clone(),
                        action,
                        token,
                    }
                })
                .collect();
            QuestionCardItem {
                question_id: question.id.clone(),
                header: question.header.clone(),
                question: question.question.clone(),
                multi_select: question.multi_select,
                is_other: question.is_other,
                is_secret: question.is_secret,
                options,
            }
        })
        .collect();
    QuestionCardModel {
        interaction_id: request.id.clone(),
        provider_id: request.provider_id.to_string(),
        title: request.title.clone(),
        scope: binding.scope.to_string(),
        operator: binding.operator.to_string(),
        run_id: binding.run_id,
        profile_id: binding.profile_id.map(str::to_string),
        timeout_minutes: binding.timeout_minutes,
        expires_at_ms: request
            .expires_at
            .map(|expires_at| expires_at.timestamp_millis()),
        questions,
        submit_action,
        submit_token,
    }
}

fn inject_profile_id(value: &mut Value, profile_id: Option<&str>) {
    let Some(profile_id) = profile_id.filter(|profile| !profile.is_empty()) else {
        return;
    };
    match value {
        Value::Object(object) => {
            if let Some(Value::Object(callback)) = object.get_mut("value")
                && callback
                    .get("__bridge_cb")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
            {
                callback.insert("profile_id".to_string(), json!(profile_id));
            }
            for child in object.values_mut() {
                inject_profile_id(child, Some(profile_id));
            }
        }
        Value::Array(items) => {
            for item in items {
                inject_profile_id(item, Some(profile_id));
            }
        }
        _ => {}
    }
}

/// Failure while parsing or validating a card callback.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CallbackValidationError {
    #[error("malformed callback: {0}")]
    Malformed(String),
    #[error("callback interaction id does not match")]
    InteractionMismatch,
    #[error("callback targets the wrong interaction kind")]
    WrongInteractionKind,
    #[error("callback profile does not match")]
    ProfileMismatch,
    #[error("callback scope does not match")]
    ScopeMismatch,
    #[error("interaction has expired")]
    Expired,
    #[error("interaction has no local deadline")]
    MissingDeadline,
    #[error("interaction has already been resolved")]
    AlreadyResolved,
    #[error("only the initiating operator can respond")]
    UnauthorizedOperator,
    #[error("callback token was rejected")]
    TokenRejected,
    #[error("callback action is invalid")]
    InvalidAction,
    #[error("permission option is invalid: {0}")]
    IllegalOption(String),
    #[error("question answer is invalid: {0}")]
    IllegalQuestion(String),
}

impl CallbackValidationError {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Malformed(_) => "malformed",
            Self::InteractionMismatch => "interaction_mismatch",
            Self::WrongInteractionKind => "wrong_interaction_kind",
            Self::ProfileMismatch => "profile_mismatch",
            Self::ScopeMismatch => "scope_mismatch",
            Self::Expired => "expired",
            Self::MissingDeadline => "missing_deadline",
            Self::AlreadyResolved => "already_resolved",
            Self::UnauthorizedOperator => "unauthorized_operator",
            Self::TokenRejected => "token_rejected",
            Self::InvalidAction => "invalid_action",
            Self::IllegalOption(_) => "illegal_option",
            Self::IllegalQuestion(_) => "illegal_question",
        }
    }
}

/// Parsed Feishu card callback button value.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CallbackPayload {
    pub action: String,
    pub token: String,
    pub scope: String,
    pub operator: String,
    pub request_id: String,
    pub run_id: Option<u64>,
    pub option_index: Option<usize>,
    pub question_index: Option<usize>,
    pub question_count: Option<usize>,
    pub submit: Option<bool>,
    pub option_id: Option<String>,
    pub provider_option_id: Option<String>,
    pub decision: Option<String>,
    pub profile_id: Option<String>,
    pub form_value: Option<Value>,
}

fn string_field(map: &Map<String, Value>, key: &str) -> Option<String> {
    map.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn usize_field(map: &Map<String, Value>, key: &str) -> Option<usize> {
    map.get(key)
        .and_then(Value::as_u64)
        .map(|value| value as usize)
}

impl CallbackPayload {
    pub fn from_map(map: &Map<String, Value>) -> Result<Self, CallbackValidationError> {
        let action = string_field(map, "action")
            .ok_or_else(|| CallbackValidationError::Malformed("missing action".into()))?;
        let token = string_field(map, "token")
            .or_else(|| string_field(map, "bridge_token"))
            .unwrap_or_default();
        let scope = string_field(map, "scope").unwrap_or_default();
        let operator = string_field(map, "operator").unwrap_or_default();
        let request_id = string_field(map, "request_id")
            .or_else(|| string_field(map, "interaction_id"))
            .ok_or_else(|| CallbackValidationError::Malformed("missing request_id".into()))?;
        let form_value = map
            .get("form_value")
            .or_else(|| map.get("form"))
            .or_else(|| map.get("answers"))
            .cloned();
        Ok(Self {
            action,
            token,
            scope,
            operator,
            request_id,
            run_id: map.get("run_id").and_then(Value::as_u64),
            option_index: usize_field(map, "option_index"),
            question_index: usize_field(map, "question_index"),
            question_count: usize_field(map, "question_count"),
            submit: map.get("submit").and_then(Value::as_bool),
            option_id: string_field(map, "option_id"),
            provider_option_id: string_field(map, "provider_option_id"),
            decision: string_field(map, "decision"),
            profile_id: string_field(map, "profile_id"),
            form_value,
        })
    }

    pub fn from_value(value: &Value) -> Result<Self, CallbackValidationError> {
        let Some(map) = value.as_object() else {
            return Err(CallbackValidationError::Malformed(
                "callback value must be an object".into(),
            ));
        };
        Self::from_map(map)
    }
}

/// Trusted context supplied by the callback router (not the card payload).
#[derive(Debug, Clone)]
pub struct CallbackValidationContext<'a> {
    /// Open id of the user who actually clicked.
    pub clicker_open_id: &'a str,
    /// Scope the card was delivered to (bound into the token).
    pub scope: &'a str,
    /// Profile of the current routing context.
    pub profile_id: Option<&'a str>,
    /// Profile expected by the pending interaction / sender.
    pub expected_profile_id: Option<&'a str>,
    /// Initiator stored with the pending interaction, when available.
    pub expected_initiator: Option<&'a str>,
    /// Expiry override (Unix milliseconds) when no pending row is passed.
    pub expires_at_ms: Option<i64>,
    pub now_ms: i64,
    pub is_direct_message: bool,
}

impl<'a> CallbackValidationContext<'a> {
    pub fn new(clicker_open_id: &'a str, scope: &'a str, now_ms: i64) -> Self {
        Self {
            clicker_open_id,
            scope,
            profile_id: None,
            expected_profile_id: None,
            expected_initiator: None,
            expires_at_ms: None,
            now_ms,
            is_direct_message: false,
        }
    }

    pub fn with_profile(mut self, profile_id: &'a str) -> Self {
        self.profile_id = Some(profile_id);
        self
    }

    pub fn with_expected_profile(mut self, profile_id: &'a str) -> Self {
        self.expected_profile_id = Some(profile_id);
        self
    }

    pub fn with_expected_initiator(mut self, initiator: &'a str) -> Self {
        self.expected_initiator = Some(initiator);
        self
    }

    pub fn with_expires_at_ms(mut self, expires_at_ms: i64) -> Self {
        self.expires_at_ms = Some(expires_at_ms);
        self
    }

    pub fn direct_message(mut self) -> Self {
        self.is_direct_message = true;
        self
    }
}

/// Validated unified permission callback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedPermissionCallback {
    pub interaction_id: InteractionId,
    pub decision: PermissionDecision,
    /// Provider option id to send back to the agent.
    pub provider_option_id: Option<String>,
    /// Original provider option id (same as `provider_option_id`).
    pub original_option_id: Option<String>,
    /// Unified option id selected in the card, when selected by index/id.
    pub unified_option_id: Option<String>,
    pub option_index: Option<usize>,
    pub operator: String,
}

/// Validated unified question callback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedQuestionCallback {
    pub interaction_id: InteractionId,
    pub response: QuestionResponse,
    pub operator: String,
}

fn validate_common(
    interaction_id: &InteractionId,
    expected_kind: bool, // true = permission, false = question
    pending: Option<&PendingInteraction>,
    expires_at_ms: Option<i64>,
    payload: &CallbackPayload,
    context: &CallbackValidationContext<'_>,
    tokens: Option<&dyn CallbackTokenPort>,
) -> Result<(), CallbackValidationError> {
    if payload.request_id != interaction_id.as_str() {
        return Err(CallbackValidationError::InteractionMismatch);
    }
    if let Some(pending) = pending {
        if pending.id != *interaction_id || payload.request_id != pending.id.as_str() {
            return Err(CallbackValidationError::InteractionMismatch);
        }
        let matches_kind = match (&pending.payload, expected_kind) {
            (InteractionPayload::Permission(request), true) => request.id == *interaction_id,
            (InteractionPayload::Question(request), false) => request.id == *interaction_id,
            _ => false,
        };
        if !matches_kind {
            return Err(CallbackValidationError::WrongInteractionKind);
        }
        // A callback may only resolve a still-pending row. Resolving means a
        // decision is already in flight; terminal states must never re-enter.
        if pending.status != InteractionStatus::Pending {
            return Err(CallbackValidationError::AlreadyResolved);
        }
    }
    if payload.action.is_empty() {
        return Err(CallbackValidationError::Malformed(
            "missing callback action".into(),
        ));
    }
    if context.scope.trim().is_empty() || payload.scope.is_empty() || payload.scope != context.scope
    {
        return Err(CallbackValidationError::ScopeMismatch);
    }
    if payload.operator.is_empty() || context.clicker_open_id.trim().is_empty() {
        return Err(CallbackValidationError::UnauthorizedOperator);
    }
    if payload.operator != context.clicker_open_id {
        return Err(CallbackValidationError::UnauthorizedOperator);
    }
    let expected_initiator = context
        .expected_initiator
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or(CallbackValidationError::UnauthorizedOperator)?;
    if payload.operator != expected_initiator {
        return Err(CallbackValidationError::UnauthorizedOperator);
    }
    let expected_profile = context
        .expected_profile_id
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or(CallbackValidationError::ProfileMismatch)?;
    if payload.profile_id.as_deref() != Some(expected_profile) {
        return Err(CallbackValidationError::ProfileMismatch);
    }
    if let Some(actual) = context.profile_id
        && actual != expected_profile
    {
        return Err(CallbackValidationError::ProfileMismatch);
    }

    let pending_expiry_ms = pending.and_then(|pending| {
        let payload_expiry = match &pending.payload {
            InteractionPayload::Permission(request) => request.expires_at,
            InteractionPayload::Question(request) => request.expires_at,
        };
        match (pending.expires_at, payload_expiry) {
            (Some(stored), Some(payload)) => Some(stored.min(payload)),
            (Some(stored), None) => Some(stored),
            (None, Some(payload)) => Some(payload),
            (None, None) => None,
        }
        .map(|expires_at| expires_at.timestamp_millis())
    });
    // Fail closed on the earliest known deadline: no deadline is not allowed.
    let effective_expiry = [pending_expiry_ms, expires_at_ms, context.expires_at_ms]
        .into_iter()
        .flatten()
        .min()
        .ok_or(CallbackValidationError::MissingDeadline)?;
    if context.now_ms >= effective_expiry {
        return Err(CallbackValidationError::Expired);
    }

    let Some(tokens) = tokens else {
        return Err(CallbackValidationError::TokenRejected);
    };
    if payload.token.is_empty() || !tokens.verify(context.scope, &payload.action, &payload.token) {
        return Err(CallbackValidationError::TokenRejected);
    }
    Ok(())
}

enum ParsedPermissionAction {
    OptionIndex(usize),
    LegacyDecision(String),
}

fn parse_permission_action(
    request_id: &InteractionId,
    payload: &CallbackPayload,
) -> Result<ParsedPermissionAction, CallbackValidationError> {
    if let Some(rest) = payload.action.strip_prefix(PERMISSION_ACTION_PREFIX) {
        let mut parts = rest.split(':');
        let index = parts
            .next()
            .and_then(|value| value.parse::<usize>().ok())
            .ok_or(CallbackValidationError::InvalidAction)?;
        let run_id = parts
            .next()
            .and_then(|value| value.parse::<u64>().ok())
            .ok_or(CallbackValidationError::InvalidAction)?;
        if let Some(payload_run) = payload.run_id
            && payload_run != run_id
        {
            return Err(CallbackValidationError::InvalidAction);
        }
        if let Some(payload_index) = payload.option_index
            && payload_index != index
        {
            return Err(CallbackValidationError::InvalidAction);
        }
        let expected =
            permission_option_action(run_id, request_id.as_str(), index, &payload.operator);
        if expected != payload.action {
            return Err(CallbackValidationError::InvalidAction);
        }
        return Ok(ParsedPermissionAction::OptionIndex(index));
    }
    if let Some(rest) = payload.action.strip_prefix("permission:") {
        let mut parts = rest.split(':');
        let index = parts
            .next()
            .and_then(|value| value.parse::<usize>().ok())
            .ok_or(CallbackValidationError::InvalidAction)?;
        let run_id = parts
            .next()
            .and_then(|value| value.parse::<u64>().ok())
            .ok_or(CallbackValidationError::InvalidAction)?;
        if let Some(payload_run) = payload.run_id
            && payload_run != run_id
        {
            return Err(CallbackValidationError::InvalidAction);
        }
        if let Some(payload_index) = payload.option_index
            && payload_index != index
        {
            return Err(CallbackValidationError::InvalidAction);
        }
        let expected = permission_action(run_id, request_id.as_str(), index, &payload.operator);
        if expected != payload.action {
            return Err(CallbackValidationError::InvalidAction);
        }
        return Ok(ParsedPermissionAction::OptionIndex(index));
    }
    if let Some(rest) = payload.action.strip_prefix(APPROVAL_ACTION_PREFIX) {
        let mut parts = rest.splitn(4, ':');
        let decision = parts
            .next()
            .filter(|value| !value.is_empty())
            .ok_or(CallbackValidationError::InvalidAction)?;
        let _request = parts.next().ok_or(CallbackValidationError::InvalidAction)?;
        let _operator = parts.next().ok_or(CallbackValidationError::InvalidAction)?;
        let run_id = parts
            .next()
            .and_then(|value| value.parse::<u64>().ok())
            .ok_or(CallbackValidationError::InvalidAction)?;
        if let Some(payload_run) = payload.run_id
            && payload_run != run_id
        {
            return Err(CallbackValidationError::InvalidAction);
        }
        let expected = approval_action(decision, request_id.as_str(), &payload.operator, run_id);
        if expected != payload.action {
            return Err(CallbackValidationError::InvalidAction);
        }
        if let Some(payload_decision) = payload.decision.as_deref()
            && payload_decision != decision
        {
            return Err(CallbackValidationError::InvalidAction);
        }
        return Ok(ParsedPermissionAction::LegacyDecision(decision.to_string()));
    }
    Err(CallbackValidationError::InvalidAction)
}

fn normalize_decision(value: &str) -> Option<PermissionDecision> {
    match value {
        "allow" | "allow_once" => Some(PermissionDecision::AllowOnce),
        "allow_session" | "allow_always" => Some(PermissionDecision::AllowAlways),
        "deny" | "deny_once" => Some(PermissionDecision::DenyOnce),
        "deny_always" => Some(PermissionDecision::DenyAlways),
        _ => None,
    }
}

fn decision_matches_option(decision: &PermissionDecision, option: &PermissionOption) -> bool {
    match decision {
        PermissionDecision::AllowOnce => option.kind == PermissionOptionKind::AllowOnce,
        PermissionDecision::AllowAlways => option.kind == PermissionOptionKind::AllowAlways,
        PermissionDecision::DenyOnce => option.kind == PermissionOptionKind::RejectOnce,
        PermissionDecision::DenyAlways => option.kind == PermissionOptionKind::RejectAlways,
        PermissionDecision::ProviderOption { option_id } => {
            option.id == *option_id
                || option.provider_option_id.as_deref() == Some(option_id.as_str())
        }
    }
}

/// Validate a Feishu permission card callback against the unified request.
///
/// Pure: no network or clock access; `context.now_ms`, token verification and
/// the expected profile/initiator/scope are required and fail closed.
///
/// When `pending` is supplied it must be `Pending` (terminal/resolving rows
/// are rejected). The stateless fallback (`pending = None`) cannot check
/// single-use itself: callers MUST pass the result to an atomic repository
/// `InteractionRepository::resolve` and treat a `false` return as a duplicate.
pub fn validate_permission_callback(
    request: &PermissionRequest,
    pending: Option<&PendingInteraction>,
    payload: &CallbackPayload,
    context: &CallbackValidationContext<'_>,
    tokens: Option<&dyn CallbackTokenPort>,
) -> Result<ValidatedPermissionCallback, CallbackValidationError> {
    let expires_at_ms = request
        .expires_at
        .map(|expires_at| expires_at.timestamp_millis());
    validate_common(
        &request.id,
        true,
        pending,
        expires_at_ms,
        payload,
        context,
        tokens,
    )?;
    let parsed_action = parse_permission_action(&request.id, payload)?;
    let action_index = match &parsed_action {
        ParsedPermissionAction::OptionIndex(index) => Some(*index),
        ParsedPermissionAction::LegacyDecision(_) => None,
    };
    let action_decision = match &parsed_action {
        ParsedPermissionAction::LegacyDecision(decision) => Some(decision.as_str()),
        ParsedPermissionAction::OptionIndex(_) => None,
    };
    let option_index = payload.option_index.or(action_index);
    if let (Some(payload_index), Some(action_index)) = (payload.option_index, action_index)
        && payload_index != action_index
    {
        return Err(CallbackValidationError::InvalidAction);
    }

    let explicit_decision = payload
        .decision
        .as_deref()
        .or(action_decision)
        .map(str::to_string);
    let explicit_option_id = payload
        .provider_option_id
        .as_deref()
        .or(payload.option_id.as_deref());
    let mut explicit_decision_value = None;
    if let Some(raw) = explicit_decision.as_deref() {
        if let Some(decision) = normalize_decision(raw) {
            explicit_decision_value = Some(decision);
        } else if raw != "provider_option" && !raw.starts_with("provider:") {
            return Err(CallbackValidationError::IllegalOption(format!(
                "unknown decision {raw}"
            )));
        }
    }

    let selected: Option<(&PermissionOption, PermissionDecision)> = if let Some(index) =
        option_index
    {
        let option = request.options.get(index).ok_or_else(|| {
            CallbackValidationError::IllegalOption(format!("option index {index} out of range"))
        })?;
        if let Some(option_id) = explicit_option_id
            && option.id != option_id
            && option.provider_option_id.as_deref() != Some(option_id)
        {
            return Err(CallbackValidationError::IllegalOption(format!(
                "option id {option_id} does not match index {index}"
            )));
        }
        let decision = decision_for_option(option);
        if let Some(explicit) = &explicit_decision_value
            && !decision_matches_option(explicit, option)
        {
            return Err(CallbackValidationError::IllegalOption(format!(
                "decision {explicit:?} does not match option index {index}"
            )));
        }
        Some((option, decision))
    } else if let Some(option_id) = explicit_option_id {
        let option = request
            .options
            .iter()
            .find(|option| {
                option.id == option_id || option.provider_option_id.as_deref() == Some(option_id)
            })
            .ok_or_else(|| {
                CallbackValidationError::IllegalOption(format!("unknown option id {option_id}"))
            })?;
        let decision = decision_for_option(option);
        if let Some(explicit) = &explicit_decision_value
            && !decision_matches_option(explicit, option)
        {
            return Err(CallbackValidationError::IllegalOption(format!(
                "decision {explicit:?} does not match option {option_id}"
            )));
        }
        Some((option, decision))
    } else if let Some(decision) = &explicit_decision_value {
        let option = match decision {
            PermissionDecision::AllowOnce => request
                .options
                .iter()
                .find(|option| option.kind == PermissionOptionKind::AllowOnce),
            PermissionDecision::AllowAlways => request
                .options
                .iter()
                .find(|option| option.kind == PermissionOptionKind::AllowAlways),
            PermissionDecision::DenyOnce => request
                .options
                .iter()
                .find(|option| option.kind == PermissionOptionKind::RejectOnce)
                .or_else(|| {
                    request
                        .options
                        .iter()
                        .find(|option| option.kind == PermissionOptionKind::RejectAlways)
                }),
            PermissionDecision::DenyAlways => request
                .options
                .iter()
                .find(|option| option.kind == PermissionOptionKind::RejectAlways),
            PermissionDecision::ProviderOption { .. } => None,
        };
        match option {
            Some(option) => Some((option, decision.clone())),
            None if !decision.allows() => None,
            None => {
                return Err(CallbackValidationError::IllegalOption(format!(
                    "no legal option for decision {decision:?}"
                )));
            }
        }
    } else {
        return Err(CallbackValidationError::IllegalOption(
            "callback carries no option selection".to_string(),
        ));
    };

    let (decision, provider_option_id, unified_option_id, selected_index) = match selected {
        Some((option, decision)) => (
            decision,
            Some(provider_option_id_for(option)),
            Some(option.id.clone()),
            Some(
                request
                    .options
                    .iter()
                    .position(|candidate| std::ptr::eq(candidate, option))
                    .unwrap_or(0),
            ),
        ),
        None => {
            let decision = explicit_decision_value.unwrap_or(PermissionDecision::DenyOnce);
            (decision, None, None, None)
        }
    };
    Ok(ValidatedPermissionCallback {
        interaction_id: request.id.clone(),
        decision,
        original_option_id: provider_option_id.clone(),
        provider_option_id,
        unified_option_id,
        option_index: selected_index.or(option_index),
        operator: payload.operator.clone(),
    })
}

fn parse_question_action(
    request_id: &InteractionId,
    payload: &CallbackPayload,
) -> Result<(usize, usize, bool), CallbackValidationError> {
    let rest = payload
        .action
        .strip_prefix(QUESTION_ACTION_PREFIX)
        .ok_or(CallbackValidationError::InvalidAction)?;
    let mut parts = rest.splitn(6, ':');
    let request = parts.next().ok_or(CallbackValidationError::InvalidAction)?;
    if request != request_id.as_str() {
        return Err(CallbackValidationError::InvalidAction);
    }
    let question_index = parts
        .next()
        .and_then(|value| value.parse::<usize>().ok())
        .ok_or(CallbackValidationError::InvalidAction)?;
    let option_index = parts
        .next()
        .and_then(|value| value.parse::<usize>().ok())
        .ok_or(CallbackValidationError::InvalidAction)?;
    let kind = parts.next().ok_or(CallbackValidationError::InvalidAction)?;
    let submit = match kind {
        "option" => false,
        "submit" => true,
        _ => return Err(CallbackValidationError::InvalidAction),
    };
    let operator = parts.next().ok_or(CallbackValidationError::InvalidAction)?;
    if operator != payload.operator {
        return Err(CallbackValidationError::UnauthorizedOperator);
    }
    let run_id = parts
        .next()
        .and_then(|value| value.parse::<u64>().ok())
        .ok_or(CallbackValidationError::InvalidAction)?;
    if let Some(payload_run) = payload.run_id
        && payload_run != run_id
    {
        return Err(CallbackValidationError::InvalidAction);
    }
    let question_index = payload.question_index.unwrap_or(question_index);
    let option_index = payload.option_index.unwrap_or(option_index);
    let submit = payload.submit.unwrap_or(submit);
    let expected = question_action(
        request_id.as_str(),
        question_index,
        option_index,
        submit,
        &payload.operator,
        run_id,
    );
    if expected != payload.action {
        return Err(CallbackValidationError::InvalidAction);
    }
    Ok((question_index, option_index, submit))
}

fn value_to_answers(value: &Value) -> Vec<String> {
    match value {
        Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                Vec::new()
            } else {
                vec![trimmed.to_string()]
            }
        }
        Value::Array(items) => items
            .iter()
            .filter_map(|item| match item {
                Value::String(text) => {
                    let trimmed = text.trim();
                    (!trimmed.is_empty()).then(|| trimmed.to_string())
                }
                Value::Number(number) => Some(number.to_string()),
                Value::Bool(flag) => Some(flag.to_string()),
                _ => None,
            })
            .collect(),
        Value::Number(number) => vec![number.to_string()],
        Value::Bool(flag) => vec![flag.to_string()],
        _ => Vec::new(),
    }
}

/// Validate a Feishu question card callback against the unified request.
///
/// Like [`validate_permission_callback`], token, profile, initiator and scope
/// are required; a supplied `pending` row must still be `Pending`, and
/// stateless callers must enforce single-use through the repository result.
pub fn validate_question_callback(
    request: &QuestionRequest,
    pending: Option<&PendingInteraction>,
    payload: &CallbackPayload,
    context: &CallbackValidationContext<'_>,
    tokens: Option<&dyn CallbackTokenPort>,
) -> Result<ValidatedQuestionCallback, CallbackValidationError> {
    let expires_at_ms = request
        .expires_at
        .map(|expires_at| expires_at.timestamp_millis());
    validate_common(
        &request.id,
        false,
        pending,
        expires_at_ms,
        payload,
        context,
        tokens,
    )?;
    if let Some(count) = payload.question_count
        && count != request.questions.len()
    {
        return Err(CallbackValidationError::IllegalQuestion(
            "question_count does not match request".to_string(),
        ));
    }
    let (question_index, option_index, submit) = parse_question_action(&request.id, payload)?;
    let mut answers = Vec::new();
    if submit {
        let Some(form) = payload.form_value.as_ref().and_then(Value::as_object) else {
            return Err(CallbackValidationError::IllegalQuestion(
                "submission is missing form values".to_string(),
            ));
        };
        for (index, question) in request.questions.iter().enumerate() {
            let value = form
                .get(&question.id)
                .or_else(|| form.get(&format!("q_{index}")));
            let Some(value) = value else {
                continue;
            };
            let values = value_to_answers(value);
            if values.is_empty() {
                continue;
            }
            validate_question_choice(question, &values)?;
            answers.push(QuestionAnswer {
                question_id: question.id.clone(),
                answers: values,
            });
        }
        if answers.is_empty() {
            return Err(CallbackValidationError::IllegalQuestion(
                "submission contains no answers".to_string(),
            ));
        }
    } else {
        let question = request.questions.get(question_index).ok_or_else(|| {
            CallbackValidationError::IllegalQuestion(format!(
                "question index {question_index} out of range"
            ))
        })?;
        let option = question.options.get(option_index).ok_or_else(|| {
            CallbackValidationError::IllegalQuestion(format!(
                "option index {option_index} out of range"
            ))
        })?;
        let values = vec![option.label.clone()];
        validate_question_choice(question, &values)?;
        answers.push(QuestionAnswer {
            question_id: question.id.clone(),
            answers: values,
        });
    }
    Ok(ValidatedQuestionCallback {
        interaction_id: request.id.clone(),
        response: QuestionResponse {
            id: request.id.clone(),
            answers,
        },
        operator: payload.operator.clone(),
    })
}

fn validate_question_choice(
    question: &larkline_kernel::domain::interaction::UserQuestion,
    values: &[String],
) -> Result<(), CallbackValidationError> {
    if !question.multi_select && values.len() > 1 {
        return Err(CallbackValidationError::IllegalQuestion(format!(
            "question {} is single-select",
            question.id
        )));
    }
    if !question.options.is_empty() && !question.is_other {
        for value in values {
            if !question.options.iter().any(|option| option.label == *value) {
                return Err(CallbackValidationError::IllegalQuestion(format!(
                    "answer `{value}` is not an option of question {}",
                    question.id
                )));
            }
        }
    }
    Ok(())
}

/// Stateless Feishu permission / question adapter facade.
#[derive(Debug, Clone, Copy, Default)]
pub struct FeishuPermissionAdapter;

/// Alias matching the module name.
pub type PermissionAdapter = FeishuPermissionAdapter;

impl FeishuPermissionAdapter {
    pub fn permission_card(
        request: &PermissionRequest,
        binding: &CardBinding<'_>,
        tokens: &dyn CallbackTokenPort,
    ) -> PermissionCardModel {
        build_permission_card(request, binding, tokens)
    }

    pub fn question_card(
        request: &QuestionRequest,
        binding: &CardBinding<'_>,
        tokens: &dyn CallbackTokenPort,
    ) -> QuestionCardModel {
        build_question_card(request, binding, tokens)
    }

    pub fn validate_permission_callback(
        request: &PermissionRequest,
        pending: Option<&PendingInteraction>,
        payload: &CallbackPayload,
        context: &CallbackValidationContext<'_>,
        tokens: Option<&dyn CallbackTokenPort>,
    ) -> Result<ValidatedPermissionCallback, CallbackValidationError> {
        validate_permission_callback(request, pending, payload, context, tokens)
    }

    pub fn validate_question_callback(
        request: &QuestionRequest,
        pending: Option<&PendingInteraction>,
        payload: &CallbackPayload,
        context: &CallbackValidationContext<'_>,
        tokens: Option<&dyn CallbackTokenPort>,
    ) -> Result<ValidatedQuestionCallback, CallbackValidationError> {
        validate_question_callback(request, pending, payload, context, tokens)
    }
}

impl fmt::Display for CardBinding<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "scope={} operator={} run={}",
            self.scope, self.operator, self.run_id
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    use larkline_kernel::domain::interaction::{PermissionKind, QuestionOption, UserQuestion};

    const BASE_MS: i64 = 1_700_000_000_000;

    struct TestTokens;

    impl CallbackTokenPort for TestTokens {
        fn sign(&self, scope: &str, action: &str) -> String {
            format!("{scope}|{action}")
        }

        fn verify(&self, scope: &str, action: &str, token: &str) -> bool {
            token == self.sign(scope, action)
        }
    }

    fn permission_request() -> PermissionRequest {
        PermissionRequest {
            id: InteractionId::new("p-1"),
            session_id: larkline_kernel::domain::SessionId::new("session-1"),
            agent_session_id: larkline_kernel::domain::AgentSessionRecordId::new("agent-session-1"),
            turn_id: larkline_kernel::domain::TurnId::new("turn-1"),
            provider_id: larkline_kernel::domain::ProviderId::new("opencode"),
            kind: PermissionKind::Command,
            title: "Run shell command".into(),
            description: Some("execute a command".into()),
            resource: Some("/work/repo".into()),
            command: Some("cargo test".into()),
            options: vec![
                PermissionOption {
                    id: "allow".into(),
                    label: "Allow once".into(),
                    kind: PermissionOptionKind::AllowOnce,
                    provider_option_id: Some("prov-allow".into()),
                    description: None,
                },
                PermissionOption {
                    id: "allow-always".into(),
                    label: "Allow always".into(),
                    kind: PermissionOptionKind::AllowAlways,
                    provider_option_id: Some("prov-always".into()),
                    description: None,
                },
                PermissionOption {
                    id: "deny".into(),
                    label: "Deny".into(),
                    kind: PermissionOptionKind::RejectOnce,
                    provider_option_id: Some("prov-deny".into()),
                    description: None,
                },
                PermissionOption {
                    id: "custom".into(),
                    label: "Custom provider choice".into(),
                    kind: PermissionOptionKind::Other,
                    provider_option_id: Some("prov-custom".into()),
                    description: None,
                },
            ],
            expires_at: None,
        }
    }

    fn question_request() -> QuestionRequest {
        QuestionRequest {
            id: InteractionId::new("q-1"),
            session_id: larkline_kernel::domain::SessionId::new("session-1"),
            agent_session_id: larkline_kernel::domain::AgentSessionRecordId::new("agent-session-1"),
            turn_id: larkline_kernel::domain::TurnId::new("turn-1"),
            provider_id: larkline_kernel::domain::ProviderId::new("claude"),
            title: "Need more info".into(),
            questions: vec![
                UserQuestion {
                    id: "q1".into(),
                    header: Some("Choose".into()),
                    question: "Pick one".into(),
                    options: vec![
                        QuestionOption {
                            label: "A".into(),
                            description: Some("first".into()),
                        },
                        QuestionOption {
                            label: "B".into(),
                            description: None,
                        },
                    ],
                    multi_select: false,
                    is_other: false,
                    is_secret: false,
                },
                UserQuestion {
                    id: "q2".into(),
                    header: Some("Explain".into()),
                    question: "Why?".into(),
                    options: Vec::new(),
                    multi_select: false,
                    is_other: true,
                    is_secret: false,
                },
            ],
            expires_at: None,
        }
    }

    fn binding() -> CardBinding<'static> {
        CardBinding::new("oc_chat", "ou_initiator", 42).with_profile("profile-1")
    }

    fn collect_callback_values(value: &Value, out: &mut Vec<Value>) {
        match value {
            Value::Object(object) => {
                if object.get("__bridge_cb").and_then(Value::as_bool) == Some(true) {
                    out.push(value.clone());
                }
                for child in object.values() {
                    collect_callback_values(child, out);
                }
            }
            Value::Array(items) => {
                for item in items {
                    collect_callback_values(item, out);
                }
            }
            _ => {}
        }
    }

    fn callback_values(card: &Value) -> Vec<Value> {
        let mut values = Vec::new();
        collect_callback_values(card, &mut values);
        values
    }

    fn context() -> CallbackValidationContext<'static> {
        CallbackValidationContext::new("ou_initiator", "oc_chat", BASE_MS)
            .with_expected_profile("profile-1")
            .with_expected_initiator("ou_initiator")
            .with_expires_at_ms(BASE_MS + 60_000)
    }

    #[test]
    fn action_helpers_match_existing_callback_token_contracts() {
        assert_eq!(
            permission_option_action(7, "req", 0, "ou_1"),
            "acp_permission:0:7:req:ou_1"
        );
        assert_eq!(
            permission_action(7, "req", 2, "ou_1"),
            "permission:2:7:req:ou_1"
        );
        assert_eq!(
            question_option_action("req", 1, 2, "ou_1", 7),
            "answer:req:1:2:option:ou_1:7"
        );
        assert_eq!(
            question_submit_action("req", "ou_1", 7),
            "answer:req:0:0:submit:ou_1:7"
        );
        assert_eq!(
            approval_action("allow", "req", "ou_1", 7),
            "approval:allow:req:ou_1:7"
        );
    }

    #[test]
    fn permission_card_maps_options_and_preserves_provider_options() {
        let request = permission_request();
        let tokens = TestTokens;
        let model = build_permission_card(&request, &binding(), &tokens);
        assert_eq!(model.buttons.len(), 4);
        assert_eq!(model.buttons[0].option_index, 0);
        assert_eq!(
            model.buttons[0].provider_option_id.as_deref(),
            Some("prov-allow")
        );
        assert_eq!(model.buttons[0].label, "允许一次");
        assert_eq!(
            model.buttons[0].action,
            permission_option_action(42, "p-1", 0, "ou_initiator")
        );
        assert_eq!(
            model.buttons[0].token,
            tokens.sign("oc_chat", &model.buttons[0].action)
        );
        assert_eq!(model.buttons[3].label, "Custom provider choice");

        let card = model.to_card();
        assert_eq!(card["schema"], "2.0");
        let text = card.to_string();
        assert!(text.contains("需要授权：Run shell command"), "{text}");
        assert!(text.contains("工具类型：command"), "{text}");
        assert!(text.contains("opencode · command"), "{text}");
        assert!(
            text.contains("acp_permission:0:42:p-1:ou_initiator"),
            "{text}"
        );
        assert!(text.contains("\"profile_id\":\"profile-1\""), "{text}");
        assert!(!text.contains("prov-allow"), "{text}");
        assert!(!text.contains("prov-custom"), "{text}");

        let values = callback_values(&card);
        assert_eq!(values.len(), 4);
        assert_eq!(values[0]["request_id"], "p-1");
        assert_eq!(values[0]["operator"], "ou_initiator");
        assert_eq!(values[0]["option_index"], 0);
        assert_eq!(values[0]["profile_id"], "profile-1");
    }

    #[test]
    fn permission_callbacks_convert_to_unified_decisions() {
        let request = permission_request();
        let tokens = TestTokens;
        let model = build_permission_card(&request, &binding(), &tokens);
        let card = model.to_card();
        let values = callback_values(&card);
        let valid_context = context();

        let allow_payload = CallbackPayload::from_value(&values[0]).unwrap();
        let allow = validate_permission_callback(
            &request,
            None,
            &allow_payload,
            &valid_context,
            Some(&tokens),
        )
        .unwrap();
        assert_eq!(allow.decision, PermissionDecision::AllowOnce);
        assert_eq!(allow.provider_option_id.as_deref(), Some("prov-allow"));
        assert_eq!(allow.original_option_id.as_deref(), Some("prov-allow"));
        assert_eq!(allow.unified_option_id.as_deref(), Some("allow"));
        assert_eq!(allow.option_index, Some(0));
        assert_eq!(allow.operator, "ou_initiator");

        let allow_always_payload = CallbackPayload::from_value(&values[1]).unwrap();
        let allow_always = validate_permission_callback(
            &request,
            None,
            &allow_always_payload,
            &valid_context,
            Some(&tokens),
        )
        .unwrap();
        assert_eq!(allow_always.decision, PermissionDecision::AllowAlways);
        assert_eq!(
            allow_always.provider_option_id.as_deref(),
            Some("prov-always")
        );

        // Non-standard provider option keeps the original provider option id.
        let custom_payload = CallbackPayload::from_value(&values[3]).unwrap();
        let custom = validate_permission_callback(
            &request,
            None,
            &custom_payload,
            &valid_context,
            Some(&tokens),
        )
        .unwrap();
        assert_eq!(
            custom.decision,
            PermissionDecision::ProviderOption {
                option_id: "prov-custom".into()
            }
        );
        assert_eq!(custom.provider_option_id.as_deref(), Some("prov-custom"));
        assert_eq!(custom.unified_option_id.as_deref(), Some("custom"));

        // Legacy approval action still maps to a legal option decision.
        let legacy_action = approval_action("allow", "p-1", "ou_initiator", 42);
        let legacy_payload = CallbackPayload {
            action: legacy_action.clone(),
            token: tokens.sign("oc_chat", &legacy_action),
            scope: "oc_chat".into(),
            operator: "ou_initiator".into(),
            request_id: "p-1".into(),
            run_id: Some(42),
            decision: Some("allow".into()),
            profile_id: Some("profile-1".into()),
            ..CallbackPayload::default()
        };
        let legacy = validate_permission_callback(
            &request,
            None,
            &legacy_payload,
            &valid_context,
            Some(&tokens),
        )
        .unwrap();
        assert_eq!(legacy.decision, PermissionDecision::AllowOnce);
        assert_eq!(legacy.provider_option_id.as_deref(), Some("prov-allow"));
    }

    #[test]
    fn permission_callback_validation_rejects_bad_inputs() {
        let request = permission_request();
        let tokens = TestTokens;
        let model = build_permission_card(&request, &binding(), &tokens);
        let card = model.to_card();
        let values = callback_values(&card);
        let payload = CallbackPayload::from_value(&values[0]).unwrap();
        let valid_context = context();

        // Wrong clicker / initiator.
        let wrong_user = CallbackValidationContext::new("ou_other", "oc_chat", BASE_MS);
        assert_eq!(
            validate_permission_callback(&request, None, &payload, &wrong_user, Some(&tokens))
                .unwrap_err(),
            CallbackValidationError::UnauthorizedOperator
        );
        let wrong_expected = CallbackValidationContext::new("ou_other", "oc_chat", BASE_MS)
            .with_expected_profile("profile-1")
            .with_expected_initiator("ou_other")
            .with_expires_at_ms(BASE_MS + 60_000);
        let mut tampered_operator = payload.clone();
        tampered_operator.operator = "ou_other".into();
        assert_eq!(
            validate_permission_callback(
                &request,
                None,
                &tampered_operator,
                &wrong_expected,
                Some(&tokens)
            )
            .unwrap_err(),
            CallbackValidationError::InvalidAction
        );

        // Interaction id mismatch.
        let mut mismatched = payload.clone();
        mismatched.request_id = "other-request".into();
        assert_eq!(
            validate_permission_callback(
                &request,
                None,
                &mismatched,
                &valid_context,
                Some(&tokens)
            )
            .unwrap_err(),
            CallbackValidationError::InteractionMismatch
        );

        // Profile mismatch.
        let wrong_profile = CallbackValidationContext::new("ou_initiator", "oc_chat", BASE_MS)
            .with_expected_profile("profile-2")
            .with_expected_initiator("ou_initiator")
            .with_expires_at_ms(BASE_MS + 60_000);
        assert_eq!(
            validate_permission_callback(&request, None, &payload, &wrong_profile, Some(&tokens))
                .unwrap_err(),
            CallbackValidationError::ProfileMismatch
        );

        // Expired.
        let expired = CallbackValidationContext::new("ou_initiator", "oc_chat", BASE_MS)
            .with_expected_profile("profile-1")
            .with_expected_initiator("ou_initiator")
            .with_expires_at_ms(BASE_MS - 1);
        assert_eq!(
            validate_permission_callback(&request, None, &payload, &expired, Some(&tokens))
                .unwrap_err(),
            CallbackValidationError::Expired
        );

        // Token tampering.
        let mut bad_token = payload.clone();
        bad_token.token = "forged".into();
        assert_eq!(
            validate_permission_callback(&request, None, &bad_token, &valid_context, Some(&tokens))
                .unwrap_err(),
            CallbackValidationError::TokenRejected
        );

        // Tampered option index breaks the signed action binding.
        let mut tampered_index = payload.clone();
        tampered_index.option_index = Some(2);
        assert_eq!(
            validate_permission_callback(
                &request,
                None,
                &tampered_index,
                &valid_context,
                Some(&tokens)
            )
            .unwrap_err(),
            CallbackValidationError::InvalidAction
        );

        // A correctly signed callback with an out-of-range option is illegal.
        let bad_action = permission_option_action(42, "p-1", 99, "ou_initiator");
        let bad_option = CallbackPayload {
            action: bad_action.clone(),
            token: tokens.sign("oc_chat", &bad_action),
            scope: "oc_chat".into(),
            operator: "ou_initiator".into(),
            request_id: "p-1".into(),
            run_id: Some(42),
            option_index: Some(99),
            profile_id: Some("profile-1".into()),
            ..CallbackPayload::default()
        };
        assert_eq!(
            validate_permission_callback(
                &request,
                None,
                &bad_option,
                &valid_context,
                Some(&tokens)
            )
            .unwrap_err(),
            CallbackValidationError::IllegalOption("option index 99 out of range".into())
        );

        // A decision that contradicts the selected option is illegal.
        let mut conflicting = payload.clone();
        conflicting.decision = Some("deny".into());
        assert!(matches!(
            validate_permission_callback(
                &request,
                None,
                &conflicting,
                &valid_context,
                Some(&tokens)
            )
            .unwrap_err(),
            CallbackValidationError::IllegalOption(_)
        ));
    }

    #[test]
    fn question_card_maps_questions_and_callbacks_produce_answers() {
        let request = question_request();
        let tokens = TestTokens;
        let model = build_question_card(&request, &binding(), &tokens);
        assert_eq!(model.questions.len(), 2);
        assert_eq!(model.questions[0].options.len(), 2);
        assert_eq!(
            model.questions[0].options[0].action,
            question_option_action("q-1", 0, 0, "ou_initiator", 42)
        );
        assert_eq!(
            model.submit_action,
            question_submit_action("q-1", "ou_initiator", 42)
        );
        let card = model.to_card();
        assert_eq!(card["schema"], "2.0");
        let text = card.to_string();
        assert!(
            text.contains("Need more info") || text.contains("选择") || text.contains("Pick one")
        );
        assert!(text.contains("\"profile_id\":\"profile-1\""), "{text}");
        assert!(
            text.contains("answer:q-1:0:0:option:ou_initiator:42"),
            "{text}"
        );
        assert!(text.contains("q_1"), "{text}");

        let values = callback_values(&card);
        let option_value = values
            .iter()
            .find(|value| value["action"] == "answer:q-1:0:0:option:ou_initiator:42")
            .expect("question option button");
        let option_payload = CallbackPayload::from_value(option_value).unwrap();
        let validated =
            validate_question_callback(&request, None, &option_payload, &context(), Some(&tokens))
                .unwrap();
        assert_eq!(validated.response.id, request.id);
        assert_eq!(validated.response.answers.len(), 1);
        assert_eq!(validated.response.answers[0].question_id, "q1");
        assert_eq!(validated.response.answers[0].answers, vec!["A".to_string()]);

        // Free-text submission through the hybrid form.
        let submit_payload = CallbackPayload {
            action: model.submit_action.clone(),
            token: model.submit_token.clone(),
            scope: "oc_chat".into(),
            operator: "ou_initiator".into(),
            request_id: "q-1".into(),
            run_id: Some(42),
            question_index: Some(0),
            option_index: Some(0),
            question_count: Some(2),
            submit: Some(true),
            profile_id: Some("profile-1".into()),
            form_value: Some(json!({ "q_1": "because it is safer" })),
            ..CallbackPayload::default()
        };
        let submitted =
            validate_question_callback(&request, None, &submit_payload, &context(), Some(&tokens))
                .unwrap();
        assert_eq!(submitted.response.answers.len(), 1);
        assert_eq!(submitted.response.answers[0].question_id, "q2");
        assert_eq!(
            submitted.response.answers[0].answers,
            vec!["because it is safer".to_string()]
        );

        // Illegal question option index.
        let bad_action = question_option_action("q-1", 0, 99, "ou_initiator", 42);
        let bad_payload = CallbackPayload {
            action: bad_action.clone(),
            token: tokens.sign("oc_chat", &bad_action),
            scope: "oc_chat".into(),
            operator: "ou_initiator".into(),
            request_id: "q-1".into(),
            run_id: Some(42),
            question_index: Some(0),
            option_index: Some(99),
            profile_id: Some("profile-1".into()),
            ..CallbackPayload::default()
        };
        assert!(matches!(
            validate_question_callback(&request, None, &bad_payload, &context(), Some(&tokens))
                .unwrap_err(),
            CallbackValidationError::IllegalQuestion(_)
        ));

        // Wrong operator and expiry on questions also fail closed.
        let wrong_user = CallbackValidationContext::new("ou_other", "oc_chat", BASE_MS);
        assert_eq!(
            validate_question_callback(&request, None, &option_payload, &wrong_user, Some(&tokens))
                .unwrap_err(),
            CallbackValidationError::UnauthorizedOperator
        );
        let expired = context().with_expires_at_ms(BASE_MS - 1);
        assert_eq!(
            validate_question_callback(&request, None, &option_payload, &expired, Some(&tokens))
                .unwrap_err(),
            CallbackValidationError::Expired
        );
    }

    fn dated_context(now_ms: i64, expires_at_ms: i64) -> CallbackValidationContext<'static> {
        CallbackValidationContext::new("ou_initiator", "oc_chat", now_ms)
            .with_expected_profile("profile-1")
            .with_expected_initiator("ou_initiator")
            .with_expires_at_ms(expires_at_ms)
    }

    /// Build a request with a concrete RFC3339 deadline through serde so the
    /// test does not need a direct chrono dependency.
    fn request_with_expires_at(rfc3339: &str) -> PermissionRequest {
        let mut value = serde_json::to_value(permission_request()).unwrap();
        value["expires_at"] = json!(rfc3339);
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn callback_validation_fails_closed_without_token_context_or_deadline() {
        let request = permission_request();
        let tokens = TestTokens;
        let model = build_permission_card(&request, &binding(), &tokens);
        let payload = CallbackPayload::from_value(&callback_values(&model.to_card())[0]).unwrap();

        // Missing token port is never treated as "skip verification".
        assert_eq!(
            validate_permission_callback(&request, None, &payload, &context(), None).unwrap_err(),
            CallbackValidationError::TokenRejected
        );

        // Missing expected profile / initiator are rejected.
        let no_initiator = CallbackValidationContext::new("ou_initiator", "oc_chat", BASE_MS)
            .with_expected_profile("profile-1")
            .with_expires_at_ms(BASE_MS + 60_000);
        assert_eq!(
            validate_permission_callback(&request, None, &payload, &no_initiator, Some(&tokens))
                .unwrap_err(),
            CallbackValidationError::UnauthorizedOperator
        );
        let no_profile = CallbackValidationContext::new("ou_initiator", "oc_chat", BASE_MS)
            .with_expected_initiator("ou_initiator")
            .with_expires_at_ms(BASE_MS + 60_000);
        assert_eq!(
            validate_permission_callback(&request, None, &payload, &no_profile, Some(&tokens))
                .unwrap_err(),
            CallbackValidationError::ProfileMismatch
        );
        let empty_scope = CallbackValidationContext::new("ou_initiator", "", BASE_MS)
            .with_expected_profile("profile-1")
            .with_expected_initiator("ou_initiator")
            .with_expires_at_ms(BASE_MS + 60_000);
        assert_eq!(
            validate_permission_callback(&request, None, &payload, &empty_scope, Some(&tokens))
                .unwrap_err(),
            CallbackValidationError::ScopeMismatch
        );

        // No local deadline at all is rejected.
        let no_deadline = CallbackValidationContext::new("ou_initiator", "oc_chat", BASE_MS)
            .with_expected_profile("profile-1")
            .with_expected_initiator("ou_initiator");
        assert_eq!(
            validate_permission_callback(&request, None, &payload, &no_deadline, Some(&tokens))
                .unwrap_err(),
            CallbackValidationError::MissingDeadline
        );

        // Earliest deadline wins: request deadline precedes context deadline.
        let short_request = request_with_expires_at("2023-11-14T22:13:21Z");
        assert_eq!(
            validate_permission_callback(
                &short_request,
                None,
                &payload,
                &dated_context(BASE_MS + 2_000, BASE_MS + 60_000),
                Some(&tokens)
            )
            .unwrap_err(),
            CallbackValidationError::Expired
        );
    }

    #[test]
    fn callbacks_require_pending_row_and_reject_allow_once_allow_always_pairing() {
        let request = permission_request();
        let tokens = TestTokens;
        let model = build_permission_card(&request, &binding(), &tokens);
        let payload = CallbackPayload::from_value(&callback_values(&model.to_card())[0]).unwrap();

        let pending_request = request_with_expires_at("2023-11-14T22:14:20Z");
        let deadline = pending_request.expires_at;
        let pending = |status| PendingInteraction {
            id: pending_request.id.clone(),
            session_id: pending_request.session_id.clone(),
            agent_session_id: pending_request.agent_session_id.clone(),
            turn_id: pending_request.turn_id.clone(),
            provider_id: pending_request.provider_id.clone(),
            payload: InteractionPayload::Permission(pending_request.clone()),
            status,
            requested_at: deadline.expect("deadline present"),
            expires_at: deadline,
            responded_at: None,
            responder_user_id: None,
            response: None,
        };
        assert!(
            validate_permission_callback(
                &request,
                Some(&pending(InteractionStatus::Pending)),
                &payload,
                &context(),
                Some(&tokens)
            )
            .is_ok()
        );
        for status in [
            InteractionStatus::Responded,
            InteractionStatus::Expired,
            InteractionStatus::Cancelled,
            InteractionStatus::Resolving,
        ] {
            assert_eq!(
                validate_permission_callback(
                    &request,
                    Some(&pending(status)),
                    &payload,
                    &context(),
                    Some(&tokens)
                )
                .unwrap_err(),
                CallbackValidationError::AlreadyResolved,
                "status {status:?} must not resolve"
            );
        }

        // Explicit allow_once paired with the provider's allow_always id must
        // be rejected rather than silently escalating the permanent grant.
        let legacy_action = approval_action("allow", "p-1", "ou_initiator", 42);
        let mixed = CallbackPayload {
            action: legacy_action.clone(),
            token: tokens.sign("oc_chat", &legacy_action),
            scope: "oc_chat".into(),
            operator: "ou_initiator".into(),
            request_id: "p-1".into(),
            run_id: Some(42),
            decision: Some("allow".into()),
            provider_option_id: Some("prov-always".into()),
            profile_id: Some("profile-1".into()),
            ..CallbackPayload::default()
        };
        assert!(matches!(
            validate_permission_callback(&request, None, &mixed, &context(), Some(&tokens))
                .unwrap_err(),
            CallbackValidationError::IllegalOption(_)
        ));
    }

    #[test]
    fn permission_card_previews_and_descriptions_redact_secrets() {
        let mut request = permission_request();
        request.command = Some(
            "curl -H 'Authorization: Bearer super-secret-token' https://example.com".to_string(),
        );
        request.description = Some("password=hunter2 user=alice".to_string());
        let tokens = TestTokens;
        let model = build_permission_card(&request, &binding(), &tokens);
        assert!(
            !model.preview.contains("super-secret-token"),
            "{}",
            model.preview
        );
        assert!(!model.preview.contains("hunter2"), "{}", model.preview);
        assert!(model.preview.contains("[REDACTED]"), "{}", model.preview);
        assert!(model.preview.contains("alice"), "{}", model.preview);
        assert_eq!(
            model.description.as_deref(),
            Some("password=[REDACTED] user=alice")
        );
        let card = model.to_card().to_string();
        assert!(!card.contains("super-secret-token"), "{card}");
        assert!(!card.contains("hunter2"), "{card}");
    }
}
