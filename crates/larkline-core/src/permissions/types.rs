use super::*;

/// Error returned by persistence-backed manager operations.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PermissionError {
    #[error("interaction {0} already exists")]
    InteractionExists(InteractionId),
    #[error("interaction {0} was not found")]
    InteractionNotFound(InteractionId),
    #[error("interaction {0} is not of the expected kind")]
    WrongInteractionKind(InteractionId),
    #[error("invalid interaction: {0}")]
    Invalid(String),
    #[error("interaction repository error: {0}")]
    Repository(#[from] RepositoryError),
}

/// Where a decision or cancellation originated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InteractionSource {
    Provider,
    Card,
    Callback,
    Timeout,
    Cancellation,
    System,
}

impl InteractionSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Provider => "provider",
            Self::Card => "card",
            Self::Callback => "callback",
            Self::Timeout => "timeout",
            Self::Cancellation => "cancellation",
            Self::System => "system",
        }
    }
}

impl fmt::Display for InteractionSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Structured audit record emitted for every interaction lifecycle step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionAuditEvent {
    pub interaction_id: InteractionId,
    pub session_id: Option<SessionId>,
    pub turn_id: Option<TurnId>,
    pub provider_id: Option<ProviderId>,
    /// `permission` or `question`.
    pub interaction_kind: String,
    /// `created`, `resolved`, `expired`, `cancelled` or `rejected`.
    pub action: String,
    /// Operator (responder / canceller) if any.
    pub operator: Option<String>,
    /// The user who initiated the interaction, when known.
    pub initiator_user_id: Option<String>,
    pub at: DateTime<Utc>,
    /// Provider option id mapped back to the agent (the "original" option).
    pub original_option_id: Option<String>,
    /// Unified option id selected by the UI, when distinct.
    pub unified_option_id: Option<String>,
    /// Unified decision for permission interactions.
    pub decision: Option<PermissionDecision>,
    /// Stable outcome (`allowed`, `denied`, `expired`, `cancelled`,
    /// `answered`, `created`, `rejected`, `duplicate`, ...).
    pub result: String,
    /// Machine-readable denial/duplication reason, when relevant.
    pub reason: Option<String>,
    pub source: InteractionSource,
    /// Present for `AllowAlways`, describing the bounded scope.
    pub allow_always_scope: Option<String>,
}

/// Optional hook receiving every audit event (for example a logger/outbox).
pub trait InteractionAuditSink: Send + Sync {
    fn record(&self, event: &PermissionAuditEvent);
}

/// Context known when an interaction is created.
///
/// The initiator is mandatory: callbacks without a known initiator fail
/// closed rather than falling back to "any user".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InteractionContext {
    pub initiator_user_id: String,
    /// Owner used by the optional admin extension policy.
    pub owner_user_id: Option<String>,
    /// Whether an admin policy may extend responders beyond the initiator.
    pub allow_admin_response: bool,
    /// Whether the originating conversation is a direct message.
    pub is_direct_message: bool,
}

impl InteractionContext {
    pub fn initiator(initiator_user_id: impl Into<String>) -> Self {
        Self {
            initiator_user_id: initiator_user_id.into(),
            owner_user_id: None,
            allow_admin_response: false,
            is_direct_message: false,
        }
    }

    pub fn with_owner(mut self, owner_user_id: impl Into<String>) -> Self {
        self.owner_user_id = Some(owner_user_id.into());
        self
    }

    pub fn allow_admin(mut self) -> Self {
        self.allow_admin_response = true;
        self
    }

    pub fn direct_message(mut self) -> Self {
        self.is_direct_message = true;
        self
    }
}

/// Where a card should be delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InteractionDelivery {
    /// Deliver to the originating conversation.
    Channel,
    /// Deliver privately (direct message) because the request is sensitive.
    DirectMessage,
}

/// Optional policy hook deciding when a permission request must be approved
/// in a private DM instead of a group conversation.
pub trait DmApprovalPolicy: Send + Sync {
    fn requires_dm(&self, request: &PermissionRequest) -> bool;
}

/// Require DM approval for sensitive permission kinds (commands, writes,
/// network and file writes) by default.
#[derive(Debug, Clone, Copy, Default)]
pub struct SensitivePermissionDmPolicy;

impl DmApprovalPolicy for SensitivePermissionDmPolicy {
    fn requires_dm(&self, request: &PermissionRequest) -> bool {
        matches!(
            request.kind,
            PermissionKind::Command | PermissionKind::FileWrite | PermissionKind::Network
        )
    }
}

/// View/event info produced after persisting a pending interaction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InteractionView {
    pub id: InteractionId,
    pub session_id: SessionId,
    pub agent_session_id: AgentSessionRecordId,
    pub turn_id: TurnId,
    pub provider_id: ProviderId,
    pub payload: InteractionPayload,
    pub status: InteractionStatus,
    pub requested_at: DateTime<Utc>,
    pub expires_at: Option<DateTime<Utc>>,
    pub initiator_user_id: Option<String>,
    pub requires_dm: bool,
    pub delivery: InteractionDelivery,
}

impl InteractionView {
    pub fn from_pending(
        pending: &PendingInteraction,
        context: Option<&InteractionContext>,
        requires_dm: bool,
    ) -> Self {
        let delivery = if requires_dm {
            InteractionDelivery::DirectMessage
        } else {
            InteractionDelivery::Channel
        };
        Self {
            id: pending.id.clone(),
            session_id: pending.session_id.clone(),
            agent_session_id: pending.agent_session_id.clone(),
            turn_id: pending.turn_id.clone(),
            provider_id: pending.provider_id.clone(),
            payload: pending.payload.clone(),
            status: pending.status,
            requested_at: pending.requested_at,
            expires_at: pending.expires_at,
            initiator_user_id: context.map(|context| context.initiator_user_id.clone()),
            requires_dm,
            delivery,
        }
    }

    pub fn is_permission(&self) -> bool {
        matches!(self.payload, InteractionPayload::Permission(_))
    }

    pub fn is_question(&self) -> bool {
        matches!(self.payload, InteractionPayload::Question(_))
    }
}

/// Why a callback/response was not applied.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolutionDenialReason {
    UnknownInteraction,
    WrongInteractionKind,
    AlreadyResolved,
    Expired,
    WrongResponder,
    MissingInitiator,
    IllegalOption(String),
    IllegalQuestion(String),
    Cancelled,
}

impl ResolutionDenialReason {
    pub fn as_str(&self) -> &str {
        match self {
            Self::UnknownInteraction => "unknown_interaction",
            Self::WrongInteractionKind => "wrong_interaction_kind",
            Self::AlreadyResolved => "already_resolved",
            Self::Expired => "expired",
            Self::WrongResponder => "wrong_responder",
            Self::MissingInitiator => "missing_initiator",
            Self::IllegalOption(reason) => reason.as_str(),
            Self::IllegalQuestion(reason) => reason.as_str(),
            Self::Cancelled => "cancelled",
        }
    }
}

/// Result of attempting to resolve a permission interaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionResolution {
    pub interaction_id: InteractionId,
    pub applied: bool,
    pub status: InteractionStatus,
    /// The effective decision. Non-applied paths are always `DenyOnce` so a
    /// duplicate or unauthorized callback can never re-authorize a tool.
    pub decision: PermissionDecision,
    pub provider_option_id: Option<String>,
    pub original_option_id: Option<String>,
    pub unified_option_id: Option<String>,
    pub allow_always_scope: Option<String>,
    pub denial_reason: Option<ResolutionDenialReason>,
}

impl PermissionResolution {
    pub fn is_allowed(&self) -> bool {
        self.applied && self.decision.allows()
    }

    pub fn is_duplicate(&self) -> bool {
        matches!(
            self.denial_reason,
            Some(ResolutionDenialReason::AlreadyResolved)
        )
    }

    pub fn is_expired(&self) -> bool {
        matches!(self.denial_reason, Some(ResolutionDenialReason::Expired))
    }

    pub(super) fn denied(
        interaction_id: InteractionId,
        status: InteractionStatus,
        reason: ResolutionDenialReason,
    ) -> Self {
        Self {
            interaction_id,
            applied: false,
            status,
            decision: PermissionDecision::DenyOnce,
            provider_option_id: None,
            original_option_id: None,
            unified_option_id: None,
            allow_always_scope: None,
            denial_reason: Some(reason),
        }
    }
}

/// Result of attempting to resolve a user-question interaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuestionResolution {
    pub interaction_id: InteractionId,
    pub applied: bool,
    pub status: InteractionStatus,
    pub response: Option<QuestionResponse>,
    pub denial_reason: Option<ResolutionDenialReason>,
}

impl QuestionResolution {
    pub fn is_duplicate(&self) -> bool {
        matches!(
            self.denial_reason,
            Some(ResolutionDenialReason::AlreadyResolved)
        )
    }

    pub(super) fn denied(
        interaction_id: InteractionId,
        status: InteractionStatus,
        reason: ResolutionDenialReason,
    ) -> Self {
        Self {
            interaction_id,
            applied: false,
            status,
            response: None,
            denial_reason: Some(reason),
        }
    }
}

/// Outcome of explicitly cancelling one interaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CancelResolution {
    pub interaction_id: InteractionId,
    pub cancelled: bool,
    pub status: InteractionStatus,
}

/// Input for a provider-agnostic permission callback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionSubmission {
    pub interaction_id: InteractionId,
    pub responder_user_id: String,
    pub decision: PermissionDecision,
    pub provider_option_id: Option<String>,
    pub source: InteractionSource,
}

/// Input for a provider-agnostic user-question callback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuestionSubmission {
    pub interaction_id: InteractionId,
    pub responder_user_id: String,
    pub response: QuestionResponse,
    pub source: InteractionSource,
}

/// Map a unified option to the provider's original option id.
pub fn provider_option_id_for(option: &PermissionOption) -> String {
    option
        .provider_option_id
        .clone()
        .unwrap_or_else(|| option.id.clone())
}

/// Standard decision implied by a unified option kind.
///
/// `Other` options cannot be represented losslessly by the four standard
/// decisions, so they become `PermissionDecision::ProviderOption`.
pub fn decision_for_option(option: &PermissionOption) -> PermissionDecision {
    match option.kind {
        PermissionOptionKind::AllowOnce => PermissionDecision::AllowOnce,
        PermissionOptionKind::AllowAlways => PermissionDecision::AllowAlways,
        PermissionOptionKind::RejectOnce => PermissionDecision::DenyOnce,
        PermissionOptionKind::RejectAlways => PermissionDecision::DenyAlways,
        PermissionOptionKind::Other => PermissionDecision::ProviderOption {
            option_id: provider_option_id_for(option),
        },
    }
}

/// Bounded scope recorded for `AllowAlways` decisions.
pub fn allow_always_scope(request: &PermissionRequest) -> String {
    let resource = request
        .resource
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(request.title.trim());
    format!(
        "provider:{};session:{};resource:{}",
        request.provider_id, request.session_id, resource
    )
}
