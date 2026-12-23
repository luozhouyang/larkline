//! Unified human-in-the-loop interaction model.
//!
//! Permission requests and user questions are deliberately distinct. Both
//! keep the provider's original option identifiers so a UI choice can be
//! mapped back without guessing from localized labels.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::domain::ids::{AgentSessionRecordId, InteractionId, ProviderId, SessionId, TurnId};
use crate::domain::permission::PermissionOptionKind;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionKind {
    Tool,
    FileRead,
    FileWrite,
    Command,
    Network,
    Mcp,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionOption {
    pub id: String,
    pub label: String,
    pub kind: PermissionOptionKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_option_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionRequest {
    pub id: InteractionId,
    pub session_id: SessionId,
    pub agent_session_id: AgentSessionRecordId,
    pub turn_id: TurnId,
    pub provider_id: ProviderId,
    pub kind: PermissionKind,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    pub options: Vec<PermissionOption>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionDecision {
    AllowOnce,
    AllowAlways,
    DenyOnce,
    DenyAlways,
    /// The provider exposes an option that cannot be losslessly represented
    /// by the four standard decisions above.
    ProviderOption {
        option_id: String,
    },
}

impl PermissionDecision {
    pub fn from_option_id(option_id: &str) -> Option<Self> {
        match option_id {
            "allow_once" => Some(Self::AllowOnce),
            "allow_always" => Some(Self::AllowAlways),
            "deny_once" | "reject_once" => Some(Self::DenyOnce),
            "deny_always" | "reject_always" => Some(Self::DenyAlways),
            _ => None,
        }
    }

    pub fn allows(&self) -> bool {
        matches!(self, Self::AllowOnce | Self::AllowAlways)
    }

    pub fn default_option_id(&self, options: &[PermissionOption]) -> Option<String> {
        let wanted = |kind: PermissionOptionKind| {
            options
                .iter()
                .find(|option| option.kind == kind)
                .map(|option| {
                    option
                        .provider_option_id
                        .clone()
                        .unwrap_or_else(|| option.id.clone())
                })
        };
        match self {
            Self::AllowOnce => wanted(PermissionOptionKind::AllowOnce),
            Self::AllowAlways => wanted(PermissionOptionKind::AllowAlways),
            Self::DenyOnce => wanted(PermissionOptionKind::RejectOnce),
            Self::DenyAlways => wanted(PermissionOptionKind::RejectAlways),
            Self::ProviderOption { option_id } => Some(option_id.clone()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionOption {
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserQuestion {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<String>,
    pub question: String,
    #[serde(default)]
    pub options: Vec<QuestionOption>,
    #[serde(default)]
    pub multi_select: bool,
    #[serde(default)]
    pub is_other: bool,
    #[serde(default)]
    pub is_secret: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionRequest {
    pub id: InteractionId,
    pub session_id: SessionId,
    pub agent_session_id: AgentSessionRecordId,
    pub turn_id: TurnId,
    pub provider_id: ProviderId,
    pub title: String,
    pub questions: Vec<UserQuestion>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionResponse {
    pub id: InteractionId,
    pub answers: Vec<QuestionAnswer>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionAnswer {
    pub question_id: String,
    pub answers: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InteractionStatus {
    Pending,
    Resolving,
    Responded,
    Expired,
    Cancelled,
    Failed,
}

impl InteractionStatus {
    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::Pending | Self::Resolving)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InteractionPayload {
    Permission(PermissionRequest),
    Question(QuestionRequest),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingInteraction {
    pub id: InteractionId,
    pub session_id: SessionId,
    pub agent_session_id: AgentSessionRecordId,
    pub turn_id: TurnId,
    pub provider_id: ProviderId,
    pub payload: InteractionPayload,
    pub status: InteractionStatus,
    pub requested_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub responded_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub responder_user_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response: Option<InteractionResponse>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InteractionResponse {
    Permission {
        decision: PermissionDecision,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_option_id: Option<String>,
    },
    Question(QuestionResponse),
    Cancelled {
        reason: String,
    },
}

impl PendingInteraction {
    pub fn is_expired(&self, now: DateTime<Utc>) -> bool {
        self.expires_at.is_some_and(|expires_at| now >= expires_at)
    }
}

// ---------------------------------------------------------------------------
// Card callback action contracts (shared by core signer and platform adapter)
// ---------------------------------------------------------------------------

pub const PERMISSION_ACTION_PREFIX: &str = "permission:";
pub const QUESTION_ACTION_PREFIX: &str = "answer:";

/// Signed action name for one unified permission option button.
pub fn permission_action(
    option_index: usize,
    run_id: u64,
    request_id: &str,
    operator: &str,
) -> String {
    format!("{PERMISSION_ACTION_PREFIX}{option_index}:{run_id}:{request_id}:{operator}")
}

/// Whether a callback action addresses a unified permission interaction.
pub fn is_permission_action(action: &str) -> bool {
    action.starts_with(PERMISSION_ACTION_PREFIX)
}

pub struct ParsedPermissionAction<'a> {
    pub option_index: usize,
    pub run_id: u64,
    pub request_id: &'a str,
    pub operator: &'a str,
}

pub fn parse_permission_action(action: &str) -> Option<ParsedPermissionAction<'_>> {
    let rest = action.strip_prefix(PERMISSION_ACTION_PREFIX)?;
    let mut parts = rest.splitn(4, ':');
    let option_index = parts.next()?.parse().ok()?;
    let run_id = parts.next()?.parse().ok()?;
    let request_id = parts.next()?;
    let operator = parts.next()?;
    if request_id.is_empty() || operator.is_empty() {
        return None;
    }
    Some(ParsedPermissionAction {
        option_index,
        run_id,
        request_id,
        operator,
    })
}

/// Signed action name for one unified question option/submit button.
pub fn question_action(
    request_id: &str,
    question_index: usize,
    option_index: usize,
    submit: bool,
    operator: &str,
    run_id: u64,
) -> String {
    format!(
        "{QUESTION_ACTION_PREFIX}{request_id}:{question_index}:{option_index}:{}:{operator}:{run_id}",
        if submit { "submit" } else { "option" }
    )
}

pub fn is_question_action(action: &str) -> bool {
    action.starts_with(QUESTION_ACTION_PREFIX)
}

pub struct ParsedQuestionAction<'a> {
    pub request_id: &'a str,
    pub question_index: usize,
    pub option_index: usize,
    pub submit: bool,
    pub operator: &'a str,
    pub run_id: u64,
}

pub fn parse_question_action(action: &str) -> Option<ParsedQuestionAction<'_>> {
    let rest = action.strip_prefix(QUESTION_ACTION_PREFIX)?;
    let mut parts = rest.splitn(6, ':');
    let request_id = parts.next()?;
    let question_index = parts.next()?.parse().ok()?;
    let option_index = parts.next()?.parse().ok()?;
    let kind = parts.next()?;
    let operator = parts.next()?;
    let run_id = parts.next()?.parse().ok()?;
    let submit = match kind {
        "submit" => true,
        "option" => false,
        _ => return None,
    };
    if request_id.is_empty() || operator.is_empty() {
        return None;
    }
    Some(ParsedQuestionAction {
        request_id,
        question_index,
        option_index,
        submit,
        operator,
        run_id,
    })
}
