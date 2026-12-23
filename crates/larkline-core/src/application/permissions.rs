//! Unified permission / user-question interaction manager.
//!
//! The manager is provider agnostic: it consumes the unified kernel
//! interaction model (`PermissionRequest` / `QuestionRequest`) and persists
//! pending interactions through [`InteractionRepository`]. Provider drivers
//! only ask questions and consume the resulting unified decisions; no provider
//! or OS sandbox rule is evaluated or bypassed here.
//!
//! Security invariants:
//!
//! * only the interaction initiator may respond by default; an optional admin
//!   policy can *extend* that set when a request explicitly allows it, but it
//!   can never replace the initiator check with an unauthenticated hook;
//! * missing, unknown, wrong-user, expired and duplicate callbacks fail closed
//!   (the caller never re-authorizes an already resolved interaction);
//! * expiration is a deny by default (a `DenyOnce` permission response or a
//!   cancelled question);
//! * turn/session/process teardown explicitly cancels pending interactions;
//! * every decision records operator, time, original provider option, result
//!   and source as a structured audit record.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use larkline_kernel::domain::interaction::{
    InteractionPayload, InteractionResponse, InteractionStatus, PendingInteraction,
    PermissionDecision, PermissionKind, PermissionOption, PermissionRequest, QuestionRequest,
    QuestionResponse, UserQuestion,
};
use larkline_kernel::domain::permission::PermissionOptionKind;
use larkline_kernel::domain::{
    AgentSessionRecordId, InteractionId, ProviderId, SessionId, TurnId, TurnStatus,
};
use larkline_kernel::ports::{Clock, SystemClock};

use crate::ports::durable::{DurableTransactionPort, InteractionRepository, TurnTransition};
use crate::ports::owner::AdminPolicy;
use crate::ports::repositories::RepositoryError;

/// Default lifetime of a pending permission / question interaction.
pub const DEFAULT_INTERACTION_TIMEOUT_SECS: i64 = 5 * 60;

/// Human-readable reminder attached to every `AllowAlways` decision.
///
/// `AllowAlways` is scoped to the provider, session and resource; it is never
/// an implicit global permanent grant.
pub const ALLOW_ALWAYS_SCOPE_NOTE: &str =
    "仅对当前 Provider / 会话 / 资源生效，不等同于全局永久授权";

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

    fn denied(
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

    fn denied(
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

fn waiting_status_for_payload(payload: &InteractionPayload) -> TurnStatus {
    match payload {
        InteractionPayload::Permission(_) => TurnStatus::WaitingForPermission,
        InteractionPayload::Question(_) => TurnStatus::WaitingForUserInput,
    }
}

#[derive(Debug, Clone)]
struct StoredContext {
    context: InteractionContext,
    requires_dm: bool,
}

#[derive(Debug, Clone)]
struct ResolvedChoice {
    decision: PermissionDecision,
    provider_option_id: Option<String>,
    unified_option_id: Option<String>,
    allow_always_scope: Option<String>,
}

/// Unified permission / question manager.
#[derive(Clone)]
pub struct PermissionManager {
    repository: Arc<dyn InteractionRepository>,
    transactions: Option<Arc<dyn DurableTransactionPort>>,
    clock: Arc<dyn Clock>,
    admin_policy: Option<Arc<dyn AdminPolicy>>,
    dm_policy: Option<Arc<dyn DmApprovalPolicy>>,
    audit_sink: Option<Arc<dyn InteractionAuditSink>>,
    audit_events: Arc<Mutex<Vec<PermissionAuditEvent>>>,
    contexts: Arc<Mutex<HashMap<InteractionId, StoredContext>>>,
    default_timeout: Duration,
}

impl fmt::Debug for PermissionManager {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PermissionManager")
            .field("has_admin_policy", &self.admin_policy.is_some())
            .field("has_dm_policy", &self.dm_policy.is_some())
            .field("has_audit_sink", &self.audit_sink.is_some())
            .field("default_timeout_secs", &self.default_timeout.num_seconds())
            .finish_non_exhaustive()
    }
}

impl PermissionManager {
    pub fn new(repository: Arc<dyn InteractionRepository>) -> Self {
        Self {
            repository,
            transactions: None,
            clock: Arc::new(SystemClock),
            admin_policy: None,
            dm_policy: None,
            audit_sink: None,
            audit_events: Arc::new(Mutex::new(Vec::new())),
            contexts: Arc::new(Mutex::new(HashMap::new())),
            default_timeout: Duration::seconds(DEFAULT_INTERACTION_TIMEOUT_SECS),
        }
    }

    pub fn with_transactions(mut self, transactions: Arc<dyn DurableTransactionPort>) -> Self {
        self.transactions = Some(transactions);
        self
    }

    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Enable the optional admin extension. The extension only applies when an
    /// interaction was created with `allow_admin_response`; the initiator check
    /// always remains in force.
    pub fn with_admin_policy(mut self, policy: Arc<dyn AdminPolicy>) -> Self {
        self.admin_policy = Some(policy);
        self
    }

    pub fn with_dm_policy(mut self, policy: Arc<dyn DmApprovalPolicy>) -> Self {
        self.dm_policy = Some(policy);
        self
    }

    pub fn with_audit_sink(mut self, sink: Arc<dyn InteractionAuditSink>) -> Self {
        self.audit_sink = Some(sink);
        self
    }

    /// Override the default pending-interaction lifetime.
    pub fn with_default_timeout_secs(mut self, seconds: i64) -> Self {
        self.default_timeout = Duration::seconds(seconds.max(0));
        self
    }

    pub fn default_timeout(&self) -> Duration {
        self.default_timeout
    }

    /// All audit records collected in memory, oldest first.
    pub fn audit_events(&self) -> Vec<PermissionAuditEvent> {
        self.audit_events
            .lock()
            .map(|events| events.clone())
            .unwrap_or_default()
    }

    /// Create and persist a pending permission interaction.
    pub async fn create_permission(
        &self,
        request: PermissionRequest,
        initiator_user_id: impl Into<String>,
    ) -> Result<InteractionView, PermissionError> {
        self.create_permission_with_context(
            request,
            InteractionContext::initiator(initiator_user_id),
        )
        .await
    }

    /// Create and persist a pending permission interaction with full context.
    pub async fn create_permission_with_context(
        &self,
        mut request: PermissionRequest,
        context: InteractionContext,
    ) -> Result<InteractionView, PermissionError> {
        if context.initiator_user_id.trim().is_empty() {
            return Err(PermissionError::Invalid(
                "permission interaction requires an initiator".to_string(),
            ));
        }
        let now = self.now();
        // Provider-supplied deadlines are advisory: clamp them to the
        // configured local timeout so a far-future/missing deadline cannot
        // make a pending permission linger indefinitely.
        let local_deadline = now + self.default_timeout;
        let expires_at = Some(
            request
                .expires_at
                .map_or(local_deadline, |provider| provider.min(local_deadline)),
        );
        request.expires_at = expires_at;
        let requires_dm = self
            .dm_policy
            .as_ref()
            .is_some_and(|policy| policy.requires_dm(&request));
        let pending = PendingInteraction {
            id: request.id.clone(),
            session_id: request.session_id.clone(),
            agent_session_id: request.agent_session_id.clone(),
            turn_id: request.turn_id.clone(),
            provider_id: request.provider_id.clone(),
            payload: InteractionPayload::Permission(request.clone()),
            status: InteractionStatus::Pending,
            requested_at: now,
            expires_at,
            responded_at: None,
            responder_user_id: None,
            response: None,
        };
        self.insert_pending(pending.clone(), context.clone(), requires_dm)
            .await?;
        self.audit(PermissionAuditEvent {
            interaction_id: request.id.clone(),
            session_id: Some(request.session_id.clone()),
            turn_id: Some(request.turn_id.clone()),
            provider_id: Some(request.provider_id.clone()),
            interaction_kind: "permission".to_string(),
            action: "created".to_string(),
            operator: None,
            initiator_user_id: Some(context.initiator_user_id.clone()),
            at: now,
            original_option_id: None,
            unified_option_id: None,
            decision: None,
            result: "created".to_string(),
            reason: None,
            source: InteractionSource::Provider,
            allow_always_scope: None,
        });
        Ok(InteractionView::from_pending(
            &pending,
            Some(&context),
            requires_dm,
        ))
    }

    /// Create and persist a pending user-question interaction.
    pub async fn create_question(
        &self,
        request: QuestionRequest,
        initiator_user_id: impl Into<String>,
    ) -> Result<InteractionView, PermissionError> {
        self.create_question_with_context(request, InteractionContext::initiator(initiator_user_id))
            .await
    }

    /// Create and persist a pending user-question interaction with context.
    pub async fn create_question_with_context(
        &self,
        mut request: QuestionRequest,
        context: InteractionContext,
    ) -> Result<InteractionView, PermissionError> {
        if context.initiator_user_id.trim().is_empty() {
            return Err(PermissionError::Invalid(
                "question interaction requires an initiator".to_string(),
            ));
        }
        let now = self.now();
        let local_deadline = now + self.default_timeout;
        let expires_at = Some(
            request
                .expires_at
                .map_or(local_deadline, |provider| provider.min(local_deadline)),
        );
        request.expires_at = expires_at;
        let pending = PendingInteraction {
            id: request.id.clone(),
            session_id: request.session_id.clone(),
            agent_session_id: request.agent_session_id.clone(),
            turn_id: request.turn_id.clone(),
            provider_id: request.provider_id.clone(),
            payload: InteractionPayload::Question(request.clone()),
            status: InteractionStatus::Pending,
            requested_at: now,
            expires_at,
            responded_at: None,
            responder_user_id: None,
            response: None,
        };
        self.insert_pending(pending.clone(), context.clone(), false)
            .await?;
        self.audit(PermissionAuditEvent {
            interaction_id: request.id.clone(),
            session_id: Some(request.session_id.clone()),
            turn_id: Some(request.turn_id.clone()),
            provider_id: Some(request.provider_id.clone()),
            interaction_kind: "question".to_string(),
            action: "created".to_string(),
            operator: None,
            initiator_user_id: Some(context.initiator_user_id.clone()),
            at: now,
            original_option_id: None,
            unified_option_id: None,
            decision: None,
            result: "created".to_string(),
            reason: None,
            source: InteractionSource::Provider,
            allow_always_scope: None,
        });
        Ok(InteractionView::from_pending(
            &pending,
            Some(&context),
            false,
        ))
    }

    /// Compatibility alias for callers that use "save".
    pub async fn save_permission(
        &self,
        request: PermissionRequest,
        initiator_user_id: impl Into<String>,
    ) -> Result<InteractionView, PermissionError> {
        self.create_permission(request, initiator_user_id).await
    }

    /// Compatibility alias for callers that use "save".
    pub async fn save_question(
        &self,
        request: QuestionRequest,
        initiator_user_id: impl Into<String>,
    ) -> Result<InteractionView, PermissionError> {
        self.create_question(request, initiator_user_id).await
    }

    pub async fn get_interaction(
        &self,
        id: &InteractionId,
    ) -> Result<Option<PendingInteraction>, PermissionError> {
        Ok(self.repository.get(id).await?)
    }

    pub async fn interaction_view(
        &self,
        id: &InteractionId,
    ) -> Result<Option<InteractionView>, PermissionError> {
        let Some(pending) = self.repository.get(id).await? else {
            return Ok(None);
        };
        let stored = self.context_for(id);
        Ok(Some(InteractionView::from_pending(
            &pending,
            stored.as_ref().map(|stored| &stored.context),
            stored.as_ref().is_some_and(|stored| stored.requires_dm),
        )))
    }

    pub async fn list_pending(&self) -> Result<Vec<PendingInteraction>, PermissionError> {
        Ok(self.repository.list_pending().await?)
    }

    pub async fn list_by_turn(
        &self,
        turn_id: &TurnId,
    ) -> Result<Vec<PendingInteraction>, PermissionError> {
        Ok(self.repository.list_by_turn(turn_id).await?)
    }

    /// Resolve a permission interaction from a validated callback.
    ///
    /// Duplicate callbacks are idempotent: the repository conditional update
    /// only succeeds once, and any later callback returns `applied == false`
    /// with a non-allowing `DenyOnce` decision.
    pub async fn resolve_permission(
        &self,
        id: &InteractionId,
        responder_user_id: &str,
        decision: PermissionDecision,
        provider_option_id: Option<&str>,
    ) -> Result<PermissionResolution, PermissionError> {
        self.resolve_permission_with_source(
            id,
            responder_user_id,
            decision,
            provider_option_id,
            InteractionSource::Card,
        )
        .await
    }

    pub async fn submit_permission(
        &self,
        submission: PermissionSubmission,
    ) -> Result<PermissionResolution, PermissionError> {
        self.resolve_permission_with_source(
            &submission.interaction_id,
            &submission.responder_user_id,
            submission.decision,
            submission.provider_option_id.as_deref(),
            submission.source,
        )
        .await
    }

    pub async fn resolve_permission_with_source(
        &self,
        id: &InteractionId,
        responder_user_id: &str,
        decision: PermissionDecision,
        provider_option_id: Option<&str>,
        source: InteractionSource,
    ) -> Result<PermissionResolution, PermissionError> {
        let now = self.now();
        let Some(interaction) = self.repository.get(id).await? else {
            self.audit_unknown(
                id,
                "permission",
                responder_user_id,
                now,
                source,
                "unknown_interaction",
            );
            return Ok(PermissionResolution::denied(
                id.clone(),
                InteractionStatus::Cancelled,
                ResolutionDenialReason::UnknownInteraction,
            ));
        };
        let InteractionPayload::Permission(request) = interaction.payload.clone() else {
            self.audit_from_interaction(
                &interaction,
                "permission",
                "rejected",
                Some(responder_user_id.to_string()),
                now,
                None,
                None,
                None,
                "wrong_interaction_kind",
                Some("wrong_interaction_kind".to_string()),
                source,
                None,
            );
            return Ok(PermissionResolution::denied(
                id.clone(),
                interaction.status,
                ResolutionDenialReason::WrongInteractionKind,
            ));
        };
        let stored = self.context_for(id);

        if interaction.status != InteractionStatus::Pending {
            self.audit_from_interaction(
                &interaction,
                "permission",
                "rejected",
                Some(responder_user_id.to_string()),
                now,
                None,
                None,
                None,
                "duplicate",
                Some("already_resolved".to_string()),
                source,
                None,
            );
            return Ok(PermissionResolution::denied(
                id.clone(),
                interaction.status,
                ResolutionDenialReason::AlreadyResolved,
            ));
        }

        let deadline = interaction_deadline(&interaction);
        if deadline.is_none_or(|deadline| now >= deadline) {
            let (deny_decision, deny_option, unified) = deny_fallback(&request);
            let response = InteractionResponse::Permission {
                decision: deny_decision.clone(),
                provider_option_id: deny_option.clone(),
            };
            let applied = self
                .resolve_repository(
                    &interaction,
                    InteractionStatus::Expired,
                    None,
                    Some(&response),
                    now,
                )
                .await?;
            self.audit_from_interaction_with_context(
                &interaction,
                &stored,
                "expired",
                None,
                now,
                deny_option.clone(),
                unified.clone(),
                Some(deny_decision.clone()),
                "expired",
                Some("expired".to_string()),
                InteractionSource::Timeout,
                None,
            );
            self.contexts
                .lock()
                .map(|mut contexts| contexts.remove(id))
                .ok();
            return Ok(PermissionResolution {
                interaction_id: id.clone(),
                applied,
                status: if applied {
                    InteractionStatus::Expired
                } else {
                    interaction.status
                },
                decision: deny_decision,
                original_option_id: deny_option.clone(),
                provider_option_id: deny_option,
                unified_option_id: unified,
                allow_always_scope: None,
                denial_reason: Some(if applied {
                    ResolutionDenialReason::Expired
                } else {
                    ResolutionDenialReason::AlreadyResolved
                }),
            });
        }

        let Some(stored_ref) = stored.as_ref() else {
            self.audit_from_interaction_with_context(
                &interaction,
                &stored,
                "rejected",
                Some(responder_user_id.to_string()),
                now,
                None,
                None,
                None,
                "rejected",
                Some("missing_initiator".to_string()),
                source,
                None,
            );
            return Ok(PermissionResolution::denied(
                id.clone(),
                interaction.status,
                ResolutionDenialReason::MissingInitiator,
            ));
        };

        if !self.is_authorized(&stored_ref.context, responder_user_id) {
            self.audit_from_interaction(
                &interaction,
                "permission",
                "rejected",
                Some(responder_user_id.to_string()),
                now,
                None,
                None,
                None,
                "rejected",
                Some("wrong_responder".to_string()),
                source,
                None,
            );
            return Ok(PermissionResolution::denied(
                id.clone(),
                interaction.status,
                ResolutionDenialReason::WrongResponder,
            ));
        }

        let choice = match resolve_permission_choice(&request, &decision, provider_option_id) {
            Ok(choice) => choice,
            Err(reason) => {
                self.audit_from_interaction(
                    &interaction,
                    "permission",
                    "rejected",
                    Some(responder_user_id.to_string()),
                    now,
                    None,
                    None,
                    Some(decision.clone()),
                    "rejected",
                    Some(reason.as_str().to_string()),
                    source,
                    None,
                );
                return Ok(PermissionResolution::denied(
                    id.clone(),
                    interaction.status,
                    reason,
                ));
            }
        };

        let response = InteractionResponse::Permission {
            decision: choice.decision.clone(),
            provider_option_id: choice.provider_option_id.clone(),
        };
        let applied = self
            .resolve_repository(
                &interaction,
                InteractionStatus::Responded,
                Some(responder_user_id),
                Some(&response),
                now,
            )
            .await?;
        if !applied {
            let status = self
                .repository
                .get(id)
                .await?
                .map(|interaction| interaction.status)
                .unwrap_or(interaction.status);
            self.audit_from_interaction_with_context(
                &interaction,
                &stored,
                "rejected",
                Some(responder_user_id.to_string()),
                now,
                choice.provider_option_id.clone(),
                choice.unified_option_id.clone(),
                Some(choice.decision.clone()),
                "duplicate",
                Some("already_resolved".to_string()),
                source,
                choice.allow_always_scope.clone(),
            );
            return Ok(PermissionResolution::denied(
                id.clone(),
                status,
                ResolutionDenialReason::AlreadyResolved,
            ));
        }

        let result = match &choice.decision {
            PermissionDecision::AllowOnce => "allowed",
            PermissionDecision::AllowAlways => "allowed_always",
            PermissionDecision::DenyOnce => "denied",
            PermissionDecision::DenyAlways => "denied_always",
            PermissionDecision::ProviderOption { .. } => "provider_option",
        }
        .to_string();
        // Build the audit record before removing the stored initiator context.
        self.audit_from_interaction_with_context(
            &interaction,
            &stored,
            "resolved",
            Some(responder_user_id.to_string()),
            now,
            choice.provider_option_id.clone(),
            choice.unified_option_id.clone(),
            Some(choice.decision.clone()),
            &result,
            None,
            source,
            choice.allow_always_scope.clone(),
        );
        self.contexts
            .lock()
            .map(|mut contexts| contexts.remove(id))
            .ok();
        Ok(PermissionResolution {
            interaction_id: id.clone(),
            applied: true,
            status: InteractionStatus::Responded,
            decision: choice.decision,
            original_option_id: choice.provider_option_id.clone(),
            provider_option_id: choice.provider_option_id,
            unified_option_id: choice.unified_option_id,
            allow_always_scope: choice.allow_always_scope,
            denial_reason: None,
        })
    }

    /// Resolve a user-question interaction from a validated callback.
    pub async fn resolve_question(
        &self,
        id: &InteractionId,
        responder_user_id: &str,
        response: QuestionResponse,
    ) -> Result<QuestionResolution, PermissionError> {
        self.resolve_question_with_source(id, responder_user_id, response, InteractionSource::Card)
            .await
    }

    pub async fn submit_question(
        &self,
        submission: QuestionSubmission,
    ) -> Result<QuestionResolution, PermissionError> {
        self.resolve_question_with_source(
            &submission.interaction_id,
            &submission.responder_user_id,
            submission.response,
            submission.source,
        )
        .await
    }

    pub async fn resolve_question_with_source(
        &self,
        id: &InteractionId,
        responder_user_id: &str,
        response: QuestionResponse,
        source: InteractionSource,
    ) -> Result<QuestionResolution, PermissionError> {
        let now = self.now();
        let Some(interaction) = self.repository.get(id).await? else {
            self.audit_unknown(
                id,
                "question",
                responder_user_id,
                now,
                source,
                "unknown_interaction",
            );
            return Ok(QuestionResolution::denied(
                id.clone(),
                InteractionStatus::Cancelled,
                ResolutionDenialReason::UnknownInteraction,
            ));
        };
        let InteractionPayload::Question(request) = interaction.payload.clone() else {
            self.audit_from_interaction(
                &interaction,
                "question",
                "rejected",
                Some(responder_user_id.to_string()),
                now,
                None,
                None,
                None,
                "wrong_interaction_kind",
                Some("wrong_interaction_kind".to_string()),
                source,
                None,
            );
            return Ok(QuestionResolution::denied(
                id.clone(),
                interaction.status,
                ResolutionDenialReason::WrongInteractionKind,
            ));
        };
        let stored = self.context_for(id);

        if interaction.status != InteractionStatus::Pending {
            self.audit_from_interaction(
                &interaction,
                "question",
                "rejected",
                Some(responder_user_id.to_string()),
                now,
                None,
                None,
                None,
                "duplicate",
                Some("already_resolved".to_string()),
                source,
                None,
            );
            return Ok(QuestionResolution::denied(
                id.clone(),
                interaction.status,
                ResolutionDenialReason::AlreadyResolved,
            ));
        }

        let deadline = interaction_deadline(&interaction);
        if deadline.is_none_or(|deadline| now >= deadline) {
            let expired = InteractionResponse::Cancelled {
                reason: "expired".to_string(),
            };
            let applied = self
                .resolve_repository(
                    &interaction,
                    InteractionStatus::Expired,
                    None,
                    Some(&expired),
                    now,
                )
                .await?;
            self.audit_from_interaction_with_context(
                &interaction,
                &stored,
                "expired",
                None,
                now,
                None,
                None,
                None,
                "expired",
                Some("expired".to_string()),
                InteractionSource::Timeout,
                None,
            );
            self.contexts
                .lock()
                .map(|mut contexts| contexts.remove(id))
                .ok();
            return Ok(QuestionResolution {
                interaction_id: id.clone(),
                applied,
                status: if applied {
                    InteractionStatus::Expired
                } else {
                    interaction.status
                },
                response: None,
                denial_reason: Some(if applied {
                    ResolutionDenialReason::Expired
                } else {
                    ResolutionDenialReason::AlreadyResolved
                }),
            });
        }

        let Some(stored_ref) = stored.as_ref() else {
            self.audit_from_interaction_with_context(
                &interaction,
                &stored,
                "rejected",
                Some(responder_user_id.to_string()),
                now,
                None,
                None,
                None,
                "rejected",
                Some("missing_initiator".to_string()),
                source,
                None,
            );
            return Ok(QuestionResolution::denied(
                id.clone(),
                interaction.status,
                ResolutionDenialReason::MissingInitiator,
            ));
        };

        if !self.is_authorized(&stored_ref.context, responder_user_id) {
            self.audit_from_interaction(
                &interaction,
                "question",
                "rejected",
                Some(responder_user_id.to_string()),
                now,
                None,
                None,
                None,
                "rejected",
                Some("wrong_responder".to_string()),
                source,
                None,
            );
            return Ok(QuestionResolution::denied(
                id.clone(),
                interaction.status,
                ResolutionDenialReason::WrongResponder,
            ));
        }

        if let Err(reason) = validate_question_response(&request, &response) {
            self.audit_from_interaction(
                &interaction,
                "question",
                "rejected",
                Some(responder_user_id.to_string()),
                now,
                None,
                None,
                None,
                "rejected",
                Some(reason.as_str().to_string()),
                source,
                None,
            );
            return Ok(QuestionResolution::denied(
                id.clone(),
                interaction.status,
                reason,
            ));
        }

        let repo_response = InteractionResponse::Question(response.clone());
        let applied = self
            .resolve_repository(
                &interaction,
                InteractionStatus::Responded,
                Some(responder_user_id),
                Some(&repo_response),
                now,
            )
            .await?;
        if !applied {
            let status = self
                .repository
                .get(id)
                .await?
                .map(|interaction| interaction.status)
                .unwrap_or(interaction.status);
            self.audit_from_interaction_with_context(
                &interaction,
                &stored,
                "rejected",
                Some(responder_user_id.to_string()),
                now,
                None,
                None,
                None,
                "duplicate",
                Some("already_resolved".to_string()),
                source,
                None,
            );
            return Ok(QuestionResolution::denied(
                id.clone(),
                status,
                ResolutionDenialReason::AlreadyResolved,
            ));
        }
        // Build the audit record before removing the stored initiator context.
        self.audit_from_interaction_with_context(
            &interaction,
            &stored,
            "resolved",
            Some(responder_user_id.to_string()),
            now,
            None,
            None,
            None,
            "answered",
            None,
            source,
            None,
        );
        self.contexts
            .lock()
            .map(|mut contexts| contexts.remove(id))
            .ok();
        Ok(QuestionResolution {
            interaction_id: id.clone(),
            applied: true,
            status: InteractionStatus::Responded,
            response: Some(response),
            denial_reason: None,
        })
    }

    /// Explicitly cancel one pending interaction (for example a withdrawn
    /// provider request or a stopped turn).
    pub async fn cancel(
        &self,
        id: &InteractionId,
        reason: &str,
        source: InteractionSource,
    ) -> Result<CancelResolution, PermissionError> {
        let now = self.now();
        let Some(interaction) = self.repository.get(id).await? else {
            return Ok(CancelResolution {
                interaction_id: id.clone(),
                cancelled: false,
                status: InteractionStatus::Cancelled,
            });
        };
        if interaction.status.is_terminal() {
            return Ok(CancelResolution {
                interaction_id: id.clone(),
                cancelled: false,
                status: interaction.status,
            });
        }
        let response = InteractionResponse::Cancelled {
            reason: reason.to_string(),
        };
        let cancelled = self
            .resolve_repository(
                &interaction,
                InteractionStatus::Cancelled,
                None,
                Some(&response),
                now,
            )
            .await?;
        let stored = self.context_for(id);
        if cancelled {
            self.contexts
                .lock()
                .map(|mut contexts| contexts.remove(id))
                .ok();
            self.audit_from_interaction_with_context(
                &interaction,
                &stored,
                "cancelled",
                None,
                now,
                None,
                None,
                None,
                "cancelled",
                Some(reason.to_string()),
                source,
                None,
            );
        }
        Ok(CancelResolution {
            interaction_id: id.clone(),
            cancelled,
            status: if cancelled {
                InteractionStatus::Cancelled
            } else {
                interaction.status
            },
        })
    }

    /// Cancel every pending interaction attached to a turn.
    pub async fn cancel_for_turn(
        &self,
        turn_id: &TurnId,
        reason: &str,
    ) -> Result<usize, PermissionError> {
        let now = self.now();
        let pending = self.repository.list_by_turn(turn_id).await?;
        let cancelled = self.repository.cancel_for_turn(turn_id, reason).await?;
        for interaction in pending
            .into_iter()
            .filter(|interaction| !interaction.status.is_terminal())
        {
            let stored = self.context_for(&interaction.id);
            self.contexts
                .lock()
                .map(|mut contexts| contexts.remove(&interaction.id))
                .ok();
            self.audit_from_interaction_with_context(
                &interaction,
                &stored,
                "cancelled",
                None,
                now,
                None,
                None,
                None,
                "cancelled",
                Some(reason.to_string()),
                InteractionSource::Cancellation,
                None,
            );
        }
        Ok(cancelled)
    }

    /// Cancel every pending interaction attached to a session.
    pub async fn cancel_for_session(
        &self,
        session_id: &SessionId,
        reason: &str,
    ) -> Result<usize, PermissionError> {
        self.cancel_matching(reason, |interaction| interaction.session_id == *session_id)
            .await
    }

    /// Cancel every pending interaction attached to an agent session record.
    pub async fn cancel_for_agent_session(
        &self,
        agent_session_id: &AgentSessionRecordId,
        reason: &str,
    ) -> Result<usize, PermissionError> {
        self.cancel_matching(reason, |interaction| {
            interaction.agent_session_id == *agent_session_id
        })
        .await
    }

    /// Cancel every pending interaction, e.g. when a provider process exits.
    pub async fn on_process_ended(&self, reason: &str) -> Result<usize, PermissionError> {
        self.cancel_matching(reason, |_| true).await
    }

    /// Alias for [`Self::on_process_ended`].
    pub async fn cancel_all(&self, reason: &str) -> Result<usize, PermissionError> {
        self.on_process_ended(reason).await
    }

    /// Expire every overdue pending interaction, defaulting permissions to
    /// deny and cancelling questions.
    pub async fn expire_due(&self) -> Result<usize, PermissionError> {
        let now = self.now();
        let pending = self.repository.list_pending().await?;
        let mut expired_count = 0usize;
        for interaction in pending {
            if interaction.status.is_terminal() {
                continue;
            }
            let deadline = interaction_deadline(&interaction);
            if deadline.is_some_and(|deadline| now < deadline) {
                continue;
            }
            let response = expiry_response_for(&interaction);
            let (decision, option_id, unified_id) = match &interaction.payload {
                InteractionPayload::Permission(request) => {
                    let (decision, option_id, unified_id) = deny_fallback(request);
                    (Some(decision), option_id, unified_id)
                }
                InteractionPayload::Question(_) => (None, None, None),
            };
            let applied = self
                .resolve_repository(
                    &interaction,
                    InteractionStatus::Expired,
                    None,
                    Some(&response),
                    now,
                )
                .await?;
            if !applied {
                continue;
            }
            expired_count += 1;
            let stored = self.context_for(&interaction.id);
            self.contexts
                .lock()
                .map(|mut contexts| contexts.remove(&interaction.id))
                .ok();
            self.audit_from_interaction_with_context(
                &interaction,
                &stored,
                "expired",
                None,
                now,
                option_id.filter(|value| !value.is_empty()),
                unified_id,
                decision.clone(),
                "expired",
                Some("expired".to_string()),
                InteractionSource::Timeout,
                None,
            );
        }
        Ok(expired_count)
    }

    async fn cancel_matching(
        &self,
        reason: &str,
        matches: impl Fn(&PendingInteraction) -> bool,
    ) -> Result<usize, PermissionError> {
        let now = self.now();
        let pending = self.repository.list_pending().await?;
        let mut count = 0usize;
        for interaction in pending
            .into_iter()
            .filter(|interaction| !interaction.status.is_terminal() && matches(interaction))
        {
            let response = InteractionResponse::Cancelled {
                reason: reason.to_string(),
            };
            let cancelled = self
                .resolve_repository(
                    &interaction,
                    InteractionStatus::Cancelled,
                    None,
                    Some(&response),
                    now,
                )
                .await?;
            if !cancelled {
                continue;
            }
            count += 1;
            let stored = self.context_for(&interaction.id);
            self.contexts
                .lock()
                .map(|mut contexts| contexts.remove(&interaction.id))
                .ok();
            self.audit_from_interaction_with_context(
                &interaction,
                &stored,
                "cancelled",
                None,
                now,
                None,
                None,
                None,
                "cancelled",
                Some(reason.to_string()),
                InteractionSource::Cancellation,
                None,
            );
        }
        Ok(count)
    }

    async fn insert_pending(
        &self,
        pending: PendingInteraction,
        context: InteractionContext,
        requires_dm: bool,
    ) -> Result<(), PermissionError> {
        if self.repository.get(&pending.id).await?.is_some() {
            return Err(PermissionError::InteractionExists(pending.id));
        }
        if let Some(transactions) = &self.transactions {
            let transition = TurnTransition {
                turn_id: pending.turn_id.clone(),
                expected: TurnStatus::Running,
                next: waiting_status_for_payload(&pending.payload),
                error: None,
            };
            transactions
                .insert_interaction_with_turn_transition(&pending, Some(&transition))
                .await?;
        } else {
            self.repository.insert(&pending).await?;
        }
        self.contexts
            .lock()
            .map(|mut contexts| {
                contexts.insert(
                    pending.id.clone(),
                    StoredContext {
                        context,
                        requires_dm,
                    },
                );
            })
            .ok();
        Ok(())
    }

    async fn resolve_repository(
        &self,
        interaction: &PendingInteraction,
        status: InteractionStatus,
        responder_user_id: Option<&str>,
        response: Option<&InteractionResponse>,
        responded_at: DateTime<Utc>,
    ) -> Result<bool, PermissionError> {
        if let Some(transactions) = &self.transactions {
            let transition = TurnTransition {
                turn_id: interaction.turn_id.clone(),
                expected: waiting_status_for_payload(&interaction.payload),
                next: TurnStatus::Running,
                error: None,
            };
            let result = transactions
                .resolve_interaction_with_turn_transition(
                    &interaction.id,
                    status,
                    responder_user_id,
                    response,
                    responded_at,
                    Some(&transition),
                )
                .await?;
            Ok(result.changed)
        } else {
            Ok(self
                .repository
                .resolve(
                    &interaction.id,
                    status,
                    responder_user_id,
                    response,
                    responded_at,
                )
                .await?)
        }
    }

    fn now(&self) -> DateTime<Utc> {
        DateTime::from_timestamp_millis(self.clock.now_ms()).unwrap_or_else(Utc::now)
    }

    fn context_for(&self, id: &InteractionId) -> Option<StoredContext> {
        self.contexts
            .lock()
            .ok()
            .and_then(|contexts| contexts.get(id).cloned())
    }

    fn is_authorized(&self, context: &InteractionContext, responder_user_id: &str) -> bool {
        let responder = responder_user_id.trim();
        if responder.is_empty() || context.initiator_user_id.trim().is_empty() {
            return false;
        }
        if responder == context.initiator_user_id {
            return true;
        }
        if context.allow_admin_response
            && let Some(policy) = self.admin_policy.as_ref()
        {
            return policy.is_admin(responder, context.owner_user_id.as_deref());
        }
        false
    }

    fn audit(&self, event: PermissionAuditEvent) {
        if let Ok(mut events) = self.audit_events.lock() {
            events.push(event.clone());
        }
        if let Some(sink) = self.audit_sink.as_ref() {
            sink.record(&event);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn audit_from_interaction(
        &self,
        interaction: &PendingInteraction,
        interaction_kind: &str,
        action: &str,
        operator: Option<String>,
        at: DateTime<Utc>,
        original_option_id: Option<String>,
        unified_option_id: Option<String>,
        decision: Option<PermissionDecision>,
        result: &str,
        reason: Option<String>,
        source: InteractionSource,
        allow_always_scope: Option<String>,
    ) {
        let stored = self.context_for(&interaction.id);
        self.audit_from_interaction_with_context(
            interaction,
            &stored,
            action,
            operator,
            at,
            original_option_id,
            unified_option_id,
            decision,
            result,
            reason,
            source,
            allow_always_scope,
        );
        let _ = interaction_kind;
    }

    #[allow(clippy::too_many_arguments)]
    fn audit_from_interaction_with_context(
        &self,
        interaction: &PendingInteraction,
        stored: &Option<StoredContext>,
        action: &str,
        operator: Option<String>,
        at: DateTime<Utc>,
        original_option_id: Option<String>,
        unified_option_id: Option<String>,
        decision: Option<PermissionDecision>,
        result: &str,
        reason: Option<String>,
        source: InteractionSource,
        allow_always_scope: Option<String>,
    ) {
        let interaction_kind = match interaction.payload {
            InteractionPayload::Permission(_) => "permission",
            InteractionPayload::Question(_) => "question",
        };
        self.audit(PermissionAuditEvent {
            interaction_id: interaction.id.clone(),
            session_id: Some(interaction.session_id.clone()),
            turn_id: Some(interaction.turn_id.clone()),
            provider_id: Some(interaction.provider_id.clone()),
            interaction_kind: interaction_kind.to_string(),
            action: action.to_string(),
            operator,
            initiator_user_id: stored
                .as_ref()
                .map(|stored| stored.context.initiator_user_id.clone()),
            at,
            original_option_id,
            unified_option_id,
            decision,
            result: result.to_string(),
            reason,
            source,
            allow_always_scope,
        });
    }

    fn audit_unknown(
        &self,
        id: &InteractionId,
        kind: &str,
        responder_user_id: &str,
        at: DateTime<Utc>,
        source: InteractionSource,
        reason: &str,
    ) {
        self.audit(PermissionAuditEvent {
            interaction_id: id.clone(),
            session_id: None,
            turn_id: None,
            provider_id: None,
            interaction_kind: kind.to_string(),
            action: "rejected".to_string(),
            operator: Some(responder_user_id.to_string()),
            initiator_user_id: None,
            at,
            original_option_id: None,
            unified_option_id: None,
            decision: None,
            result: "rejected".to_string(),
            reason: Some(reason.to_string()),
            source,
            allow_always_scope: None,
        });
    }
}

fn find_option<'a>(
    request: &'a PermissionRequest,
    option_id: &str,
) -> Option<&'a PermissionOption> {
    request.options.iter().find(|option| {
        option.id == option_id || option.provider_option_id.as_deref() == Some(option_id)
    })
}

fn option_matches_decision(option: &PermissionOption, decision: &PermissionDecision) -> bool {
    match decision {
        PermissionDecision::AllowOnce => option.kind == PermissionOptionKind::AllowOnce,
        PermissionDecision::AllowAlways => option.kind == PermissionOptionKind::AllowAlways,
        PermissionDecision::DenyOnce => option.kind == PermissionOptionKind::RejectOnce,
        PermissionDecision::DenyAlways => option.kind == PermissionOptionKind::RejectAlways,
        PermissionDecision::ProviderOption { .. } => true,
    }
}

fn option_for_decision<'a>(
    request: &'a PermissionRequest,
    decision: &PermissionDecision,
) -> Option<&'a PermissionOption> {
    match decision {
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
            .find(|option| option.kind == PermissionOptionKind::RejectOnce),
        PermissionDecision::DenyAlways => request
            .options
            .iter()
            .find(|option| option.kind == PermissionOptionKind::RejectAlways),
        PermissionDecision::ProviderOption { option_id } => find_option(request, option_id),
    }
}

fn resolve_permission_choice(
    request: &PermissionRequest,
    decision: &PermissionDecision,
    explicit_provider_option_id: Option<&str>,
) -> Result<ResolvedChoice, ResolutionDenialReason> {
    let explicit = explicit_provider_option_id
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let by_decision = match decision {
        PermissionDecision::ProviderOption { option_id } => {
            Some(find_option(request, option_id).ok_or_else(|| {
                ResolutionDenialReason::IllegalOption(format!("unknown option id {option_id}"))
            })?)
        }
        _ => None,
    };
    let by_explicit = explicit
        .map(|option_id| {
            find_option(request, option_id).ok_or_else(|| {
                ResolutionDenialReason::IllegalOption(format!("unknown option id {option_id}"))
            })
        })
        .transpose()?;
    if let (Some(left), Some(right)) = (by_decision, by_explicit)
        && left.id != right.id
    {
        return Err(ResolutionDenialReason::IllegalOption(
            "provider_option_id does not identify the same option as the decision".to_string(),
        ));
    }
    let selected = by_explicit.or(by_decision).or_else(|| {
        if matches!(decision, PermissionDecision::ProviderOption { .. }) {
            None
        } else {
            option_for_decision(request, decision)
        }
    });
    if matches!(decision, PermissionDecision::ProviderOption { .. }) && selected.is_none() {
        return Err(ResolutionDenialReason::IllegalOption(
            "provider option decision requires a known option".to_string(),
        ));
    }
    if let Some(option) = selected
        && !matches!(decision, PermissionDecision::ProviderOption { .. })
        && !option_matches_decision(option, decision)
    {
        return Err(ResolutionDenialReason::IllegalOption(format!(
            "decision does not match option kind for {}",
            option.id
        )));
    }
    if selected.is_none() && decision.allows() {
        return Err(ResolutionDenialReason::IllegalOption(format!(
            "no legal option for allowing decision in interaction {}",
            request.id
        )));
    }

    let provider_option_id = selected.map(provider_option_id_for);
    let unified_option_id = selected.map(|option| option.id.clone());
    let effective_decision = match (decision, selected) {
        (PermissionDecision::ProviderOption { .. }, Some(option)) => {
            PermissionDecision::ProviderOption {
                option_id: provider_option_id_for(option),
            }
        }
        _ => decision.clone(),
    };
    let allow_always_scope = if matches!(effective_decision, PermissionDecision::AllowAlways)
        || selected.is_some_and(|option| option.kind == PermissionOptionKind::AllowAlways)
    {
        Some(allow_always_scope(request))
    } else {
        None
    };
    Ok(ResolvedChoice {
        decision: effective_decision,
        provider_option_id,
        unified_option_id,
        allow_always_scope,
    })
}

/// Effective local deadline for a persisted interaction. Rows created before
/// local-deadline enforcement may lack a stored deadline; callers fail closed
/// by treating `None` as immediately expired.
pub(crate) fn interaction_deadline(interaction: &PendingInteraction) -> Option<DateTime<Utc>> {
    let payload_deadline = match &interaction.payload {
        InteractionPayload::Permission(request) => request.expires_at,
        InteractionPayload::Question(request) => request.expires_at,
    };
    match (interaction.expires_at, payload_deadline) {
        (Some(stored), Some(payload)) => Some(stored.min(payload)),
        (Some(stored), None) => Some(stored),
        (None, Some(payload)) => Some(payload),
        (None, None) => None,
    }
}

/// Default-deny/cancel response persisted when an interaction expires.
pub(crate) fn expiry_response_for(interaction: &PendingInteraction) -> InteractionResponse {
    match &interaction.payload {
        InteractionPayload::Permission(request) => {
            let (decision, provider_option_id, _) = deny_fallback(request);
            InteractionResponse::Permission {
                decision,
                provider_option_id,
            }
        }
        InteractionPayload::Question(_) => InteractionResponse::Cancelled {
            reason: "expired".to_string(),
        },
    }
}

fn deny_fallback(
    request: &PermissionRequest,
) -> (PermissionDecision, Option<String>, Option<String>) {
    let reject_once = request
        .options
        .iter()
        .find(|option| option.kind == PermissionOptionKind::RejectOnce);
    let reject_any = reject_once.or_else(|| {
        request
            .options
            .iter()
            .find(|option| option.kind == PermissionOptionKind::RejectAlways)
    });
    match reject_any {
        Some(option) => (
            PermissionDecision::DenyOnce,
            Some(provider_option_id_for(option)),
            Some(option.id.clone()),
        ),
        None => (PermissionDecision::DenyOnce, None, None),
    }
}

fn validate_question_response(
    request: &QuestionRequest,
    response: &QuestionResponse,
) -> Result<(), ResolutionDenialReason> {
    if response.id != request.id {
        return Err(ResolutionDenialReason::IllegalQuestion(
            "response id does not match interaction id".to_string(),
        ));
    }
    if !request.questions.is_empty() && response.answers.is_empty() {
        return Err(ResolutionDenialReason::IllegalQuestion(
            "question response has no answers".to_string(),
        ));
    }
    let find_question = |id: &str| -> Option<&UserQuestion> {
        request.questions.iter().find(|question| question.id == id)
    };
    let mut seen = std::collections::HashSet::new();
    for answer in &response.answers {
        let Some(question) = find_question(&answer.question_id) else {
            return Err(ResolutionDenialReason::IllegalQuestion(format!(
                "unknown question id {}",
                answer.question_id
            )));
        };
        if !seen.insert(answer.question_id.as_str()) {
            return Err(ResolutionDenialReason::IllegalQuestion(format!(
                "duplicate answer for question {}",
                answer.question_id
            )));
        }
        if !question.multi_select && answer.answers.len() > 1 {
            return Err(ResolutionDenialReason::IllegalQuestion(format!(
                "question {} is single-select",
                answer.question_id
            )));
        }
        if !question.options.is_empty() && !question.is_other {
            for value in &answer.answers {
                if !question.options.iter().any(|option| option.label == *value) {
                    return Err(ResolutionDenialReason::IllegalQuestion(format!(
                        "answer `{value}` is not an option of question {}",
                        answer.question_id
                    )));
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicI64, Ordering};

    use async_trait::async_trait;
    use chrono::{Duration, Utc};

    use larkline_kernel::domain::interaction::{
        PermissionOption, QuestionAnswer, QuestionOption, QuestionRequest, UserQuestion,
    };
    use larkline_kernel::domain::permission::PermissionOptionKind;
    use larkline_kernel::domain::{InteractionStatus, PendingInteraction};

    use crate::ports::durable::InteractionRepository;
    use crate::ports::owner::AdminPolicy;
    use crate::ports::repositories::RepositoryError;

    const BASE_MS: i64 = 1_700_000_000_000;

    struct TestClock {
        now_ms: AtomicI64,
    }

    impl TestClock {
        fn new(now_ms: i64) -> Self {
            Self {
                now_ms: AtomicI64::new(now_ms),
            }
        }

        fn advance_ms(&self, delta: i64) {
            self.now_ms.fetch_add(delta, Ordering::SeqCst);
        }
    }

    impl Clock for TestClock {
        fn now_ms(&self) -> i64 {
            self.now_ms.load(Ordering::SeqCst)
        }
    }

    #[derive(Default)]
    struct FakeRepo {
        rows: Mutex<HashMap<InteractionId, PendingInteraction>>,
    }

    impl FakeRepo {
        fn get_row(&self, id: &InteractionId) -> Option<PendingInteraction> {
            self.rows.lock().unwrap().get(id).cloned()
        }
    }

    #[async_trait]
    impl InteractionRepository for FakeRepo {
        async fn insert(&self, interaction: &PendingInteraction) -> Result<(), RepositoryError> {
            let mut rows = self.rows.lock().unwrap();
            if rows.contains_key(&interaction.id) {
                return Err(RepositoryError("duplicate interaction".into()));
            }
            rows.insert(interaction.id.clone(), interaction.clone());
            Ok(())
        }

        async fn get(
            &self,
            id: &InteractionId,
        ) -> Result<Option<PendingInteraction>, RepositoryError> {
            Ok(self.get_row(id))
        }

        async fn list_pending(&self) -> Result<Vec<PendingInteraction>, RepositoryError> {
            Ok(self
                .rows
                .lock()
                .unwrap()
                .values()
                .filter(|row| !row.status.is_terminal())
                .cloned()
                .collect())
        }

        async fn list_by_turn(
            &self,
            turn_id: &TurnId,
        ) -> Result<Vec<PendingInteraction>, RepositoryError> {
            Ok(self
                .rows
                .lock()
                .unwrap()
                .values()
                .filter(|row| row.turn_id == *turn_id)
                .cloned()
                .collect())
        }

        async fn resolve(
            &self,
            id: &InteractionId,
            status: InteractionStatus,
            responder_user_id: Option<&str>,
            response: Option<&InteractionResponse>,
            responded_at: chrono::DateTime<Utc>,
        ) -> Result<bool, RepositoryError> {
            let mut rows = self.rows.lock().unwrap();
            let Some(row) = rows.get_mut(id) else {
                return Ok(false);
            };
            if row.status.is_terminal() || !status.is_terminal() {
                return Ok(false);
            }
            row.status = status;
            row.responder_user_id = responder_user_id.map(str::to_string);
            row.response = response.cloned();
            row.responded_at = Some(responded_at);
            Ok(true)
        }

        async fn cancel_for_turn(
            &self,
            turn_id: &TurnId,
            reason: &str,
        ) -> Result<usize, RepositoryError> {
            let mut rows = self.rows.lock().unwrap();
            let mut count = 0;
            for row in rows.values_mut() {
                if row.turn_id == *turn_id && !row.status.is_terminal() {
                    row.status = InteractionStatus::Cancelled;
                    row.response = Some(InteractionResponse::Cancelled {
                        reason: reason.to_string(),
                    });
                    row.responded_at = Some(Utc::now());
                    count += 1;
                }
            }
            Ok(count)
        }

        async fn expire_due(&self, now: chrono::DateTime<Utc>) -> Result<usize, RepositoryError> {
            let mut rows = self.rows.lock().unwrap();
            let mut count = 0;
            for row in rows.values_mut() {
                if !row.status.is_terminal() && row.is_expired(now) {
                    row.status = InteractionStatus::Expired;
                    row.responded_at = Some(now);
                    count += 1;
                }
            }
            Ok(count)
        }
    }

    struct AllowList(Vec<&'static str>);

    impl AdminPolicy for AllowList {
        fn is_admin(&self, sender_open_id: &str, _owner_open_id: Option<&str>) -> bool {
            self.0.contains(&sender_open_id)
        }
    }

    fn permission_options() -> Vec<PermissionOption> {
        vec![
            PermissionOption {
                id: "allow".into(),
                label: "允许一次".into(),
                kind: PermissionOptionKind::AllowOnce,
                provider_option_id: Some("prov-allow".into()),
                description: None,
            },
            PermissionOption {
                id: "allow-always".into(),
                label: "始终允许".into(),
                kind: PermissionOptionKind::AllowAlways,
                provider_option_id: Some("prov-always".into()),
                description: None,
            },
            PermissionOption {
                id: "deny".into(),
                label: "拒绝".into(),
                kind: PermissionOptionKind::RejectOnce,
                provider_option_id: Some("prov-deny".into()),
                description: None,
            },
            PermissionOption {
                id: "custom".into(),
                label: "自定义".into(),
                kind: PermissionOptionKind::Other,
                provider_option_id: Some("prov-custom".into()),
                description: None,
            },
        ]
    }

    fn permission_request(
        id: &str,
        turn: &str,
        kind: PermissionKind,
        expires_at: Option<DateTime<Utc>>,
    ) -> PermissionRequest {
        PermissionRequest {
            id: InteractionId::new(id),
            session_id: SessionId::new("session-1"),
            agent_session_id: AgentSessionRecordId::new("agent-session-1"),
            turn_id: TurnId::new(turn),
            provider_id: ProviderId::new("opencode"),
            kind,
            title: "Run shell command".into(),
            description: Some("execute a command".into()),
            resource: Some("/work/repo".into()),
            command: Some("cargo test".into()),
            options: permission_options(),
            expires_at,
        }
    }

    fn question_request(id: &str, turn: &str) -> QuestionRequest {
        QuestionRequest {
            id: InteractionId::new(id),
            session_id: SessionId::new("session-1"),
            agent_session_id: AgentSessionRecordId::new("agent-session-1"),
            turn_id: TurnId::new(turn),
            provider_id: ProviderId::new("claude"),
            title: "Choose an option".into(),
            questions: vec![UserQuestion {
                id: "q1".into(),
                header: Some("选择".into()),
                question: "选哪个？".into(),
                options: vec![
                    QuestionOption {
                        label: "A".into(),
                        description: None,
                    },
                    QuestionOption {
                        label: "B".into(),
                        description: None,
                    },
                ],
                multi_select: false,
                is_other: false,
                is_secret: false,
            }],
            expires_at: None,
        }
    }

    fn base_time() -> DateTime<Utc> {
        DateTime::from_timestamp_millis(BASE_MS).unwrap()
    }

    #[tokio::test]
    async fn initiator_restriction_and_optional_admin_extension() {
        let repo = Arc::new(FakeRepo::default());
        let clock = Arc::new(TestClock::new(BASE_MS));
        let manager = PermissionManager::new(repo.clone())
            .with_clock(clock.clone())
            .with_admin_policy(Arc::new(AllowList(vec!["admin"])));

        let request = permission_request("p-1", "turn-1", PermissionKind::Command, None);
        let view = manager
            .create_permission(request.clone(), "initiator")
            .await
            .unwrap();
        assert_eq!(view.initiator_user_id.as_deref(), Some("initiator"));
        assert_eq!(view.status, InteractionStatus::Pending);
        assert_eq!(view.expires_at, Some(base_time() + Duration::seconds(300)));

        // Wrong user (even an admin) is denied while the request stays open.
        let denied = manager
            .resolve_permission(&request.id, "admin", PermissionDecision::AllowOnce, None)
            .await
            .unwrap();
        assert!(!denied.applied);
        assert!(!denied.is_allowed());
        assert_eq!(
            denied.denial_reason,
            Some(ResolutionDenialReason::WrongResponder)
        );
        assert_eq!(
            repo.get_row(&request.id).unwrap().status,
            InteractionStatus::Pending
        );
        // Wrong user never consumed the request: the initiator can still answer.
        let allowed = manager
            .resolve_permission(
                &request.id,
                "initiator",
                PermissionDecision::AllowOnce,
                None,
            )
            .await
            .unwrap();
        assert!(allowed.applied);
        assert!(allowed.is_allowed());

        // Optional admin extension: only when the interaction explicitly opts in.
        let request2 = permission_request("p-2", "turn-2", PermissionKind::Command, None);
        manager
            .create_permission_with_context(
                request2.clone(),
                InteractionContext::initiator("initiator").allow_admin(),
            )
            .await
            .unwrap();
        let by_admin = manager
            .resolve_permission(&request2.id, "admin", PermissionDecision::AllowOnce, None)
            .await
            .unwrap();
        assert!(by_admin.applied);
        assert!(by_admin.is_allowed());
    }

    #[tokio::test]
    async fn duplicate_callback_never_reauthorizes() {
        let repo = Arc::new(FakeRepo::default());
        let clock = Arc::new(TestClock::new(BASE_MS));
        let manager = PermissionManager::new(repo.clone()).with_clock(clock.clone());
        let request = permission_request("p-dup", "turn-dup", PermissionKind::Command, None);
        manager
            .create_permission(request.clone(), "initiator")
            .await
            .unwrap();

        let first = manager
            .resolve_permission(
                &request.id,
                "initiator",
                PermissionDecision::AllowAlways,
                None,
            )
            .await
            .unwrap();
        assert!(first.applied);
        assert!(first.is_allowed());
        assert!(first.allow_always_scope.is_some());
        assert_eq!(first.decision, PermissionDecision::AllowAlways);

        let second = manager
            .resolve_permission(
                &request.id,
                "initiator",
                PermissionDecision::AllowAlways,
                None,
            )
            .await
            .unwrap();
        assert!(!second.applied);
        assert!(!second.is_allowed());
        assert!(second.is_duplicate());
        assert_eq!(second.decision, PermissionDecision::DenyOnce);

        // The persisted decision is the original one, not re-authorized.
        let row = repo.get_row(&request.id).unwrap();
        assert_eq!(row.status, InteractionStatus::Responded);
        assert!(matches!(
            row.response,
            Some(InteractionResponse::Permission {
                decision: PermissionDecision::AllowAlways,
                ..
            })
        ));

        // Audit records captured both attempts with operator, result and scope.
        let audits = manager.audit_events();
        let resolved = audits
            .iter()
            .find(|event| event.action == "resolved")
            .expect("resolved audit event");
        assert_eq!(resolved.operator.as_deref(), Some("initiator"));
        assert_eq!(
            resolved.initiator_user_id.as_deref(),
            Some("initiator"),
            "resolved audit must preserve the initiator context"
        );
        assert_eq!(resolved.result, "allowed_always");
        assert_eq!(resolved.original_option_id.as_deref(), Some("prov-always"));
        assert!(resolved.allow_always_scope.is_some());
        assert!(audits.iter().any(|event| event.result == "duplicate"
            && event.reason.as_deref() == Some("already_resolved")));
    }

    #[tokio::test]
    async fn timeout_defaults_to_deny_and_expire_due_closes_interactions() {
        let repo = Arc::new(FakeRepo::default());
        let clock = Arc::new(TestClock::new(BASE_MS));
        let manager = PermissionManager::new(repo.clone()).with_clock(clock.clone());
        let request = permission_request("p-exp", "turn-exp", PermissionKind::Command, None);
        manager
            .create_permission(request.clone(), "initiator")
            .await
            .unwrap();
        clock.advance_ms(301_000);

        let resolution = manager
            .resolve_permission(
                &request.id,
                "initiator",
                PermissionDecision::AllowOnce,
                None,
            )
            .await
            .unwrap();
        assert!(resolution.applied);
        assert!(!resolution.is_allowed());
        assert!(resolution.is_expired());
        assert_eq!(resolution.status, InteractionStatus::Expired);
        assert_eq!(resolution.decision, PermissionDecision::DenyOnce);
        let row = repo.get_row(&request.id).unwrap();
        assert_eq!(row.status, InteractionStatus::Expired);
        assert!(matches!(
            row.response,
            Some(InteractionResponse::Permission {
                decision: PermissionDecision::DenyOnce,
                ..
            })
        ));

        // expire_due denies a permission and cancels a question.
        let clock2 = Arc::new(TestClock::new(BASE_MS));
        let repo2 = Arc::new(FakeRepo::default());
        let manager2 = PermissionManager::new(repo2.clone())
            .with_clock(clock2.clone())
            .with_default_timeout_secs(10);
        let permission = permission_request("p-due", "turn-due", PermissionKind::Command, None);
        let question = question_request("q-due", "turn-due");
        manager2
            .create_permission(permission.clone(), "initiator")
            .await
            .unwrap();
        manager2
            .create_question(question.clone(), "initiator")
            .await
            .unwrap();
        clock2.advance_ms(11_000);
        assert_eq!(manager2.expire_due().await.unwrap(), 2);
        let permission_row = repo2.get_row(&permission.id).unwrap();
        assert_eq!(permission_row.status, InteractionStatus::Expired);
        assert!(matches!(
            permission_row.response,
            Some(InteractionResponse::Permission {
                decision: PermissionDecision::DenyOnce,
                ..
            })
        ));
        let question_row = repo2.get_row(&question.id).unwrap();
        assert_eq!(question_row.status, InteractionStatus::Expired);
        assert!(matches!(
            question_row.response,
            Some(InteractionResponse::Cancelled { .. })
        ));
    }

    #[tokio::test]
    async fn question_flow_answers_and_rejects_wrong_user_or_illegal_answer() {
        let repo = Arc::new(FakeRepo::default());
        let clock = Arc::new(TestClock::new(BASE_MS));
        let manager = PermissionManager::new(repo.clone()).with_clock(clock.clone());
        let request = question_request("q-1", "turn-q");
        let view = manager
            .create_question(request.clone(), "initiator")
            .await
            .unwrap();
        assert!(view.is_question());

        let wrong_user = manager
            .resolve_question(
                &request.id,
                "intruder",
                QuestionResponse {
                    id: request.id.clone(),
                    answers: vec![QuestionAnswer {
                        question_id: "q1".into(),
                        answers: vec!["A".into()],
                    }],
                },
            )
            .await
            .unwrap();
        assert!(!wrong_user.applied);
        assert_eq!(
            wrong_user.denial_reason,
            Some(ResolutionDenialReason::WrongResponder)
        );

        let invalid = manager
            .resolve_question(
                &request.id,
                "initiator",
                QuestionResponse {
                    id: request.id.clone(),
                    answers: vec![QuestionAnswer {
                        question_id: "q1".into(),
                        answers: vec!["C".into()],
                    }],
                },
            )
            .await
            .unwrap();
        assert!(!invalid.applied);
        assert!(matches!(
            invalid.denial_reason,
            Some(ResolutionDenialReason::IllegalQuestion(_))
        ));

        let answered = manager
            .resolve_question(
                &request.id,
                "initiator",
                QuestionResponse {
                    id: request.id.clone(),
                    answers: vec![QuestionAnswer {
                        question_id: "q1".into(),
                        answers: vec!["B".into()],
                    }],
                },
            )
            .await
            .unwrap();
        assert!(answered.applied);
        assert_eq!(answered.status, InteractionStatus::Responded);
        let response = answered.response.expect("question response");
        assert_eq!(response.id, request.id);
        assert_eq!(response.answers[0].answers, vec!["B".to_string()]);

        // Duplicate answer is not applied again.
        let duplicate = manager
            .resolve_question(
                &request.id,
                "initiator",
                QuestionResponse {
                    id: request.id.clone(),
                    answers: vec![QuestionAnswer {
                        question_id: "q1".into(),
                        answers: vec!["A".into()],
                    }],
                },
            )
            .await
            .unwrap();
        assert!(!duplicate.applied);
        assert!(duplicate.is_duplicate());
        let audits = manager.audit_events();
        assert!(audits.iter().any(|event| {
            event.interaction_kind == "question"
                && event.result == "answered"
                && event.operator.as_deref() == Some("initiator")
                && event.initiator_user_id.as_deref() == Some("initiator")
        }));
    }

    #[tokio::test]
    async fn provider_option_id_is_preserved_and_audited() {
        let repo = Arc::new(FakeRepo::default());
        let clock = Arc::new(TestClock::new(BASE_MS));
        let manager = PermissionManager::new(repo.clone()).with_clock(clock.clone());

        let request = permission_request("p-prov", "turn-prov", PermissionKind::Command, None);
        manager
            .create_permission(request.clone(), "initiator")
            .await
            .unwrap();
        let standard = manager
            .resolve_permission(
                &request.id,
                "initiator",
                PermissionDecision::AllowOnce,
                None,
            )
            .await
            .unwrap();
        assert!(standard.applied);
        assert_eq!(standard.provider_option_id.as_deref(), Some("prov-allow"));
        assert_eq!(standard.original_option_id.as_deref(), Some("prov-allow"));
        assert_eq!(standard.unified_option_id.as_deref(), Some("allow"));

        let request2 = permission_request("p-custom", "turn-custom", PermissionKind::Other, None);
        manager
            .create_permission(request2.clone(), "initiator")
            .await
            .unwrap();
        let custom = manager
            .resolve_permission(
                &request2.id,
                "initiator",
                PermissionDecision::ProviderOption {
                    option_id: "prov-custom".into(),
                },
                None,
            )
            .await
            .unwrap();
        assert!(custom.applied);
        assert_eq!(
            custom.decision,
            PermissionDecision::ProviderOption {
                option_id: "prov-custom".into()
            }
        );
        assert_eq!(custom.provider_option_id.as_deref(), Some("prov-custom"));
        assert_eq!(custom.unified_option_id.as_deref(), Some("custom"));

        let request3 =
            permission_request("p-illegal", "turn-illegal", PermissionKind::Command, None);
        manager
            .create_permission(request3.clone(), "initiator")
            .await
            .unwrap();
        let illegal = manager
            .resolve_permission(
                &request3.id,
                "initiator",
                PermissionDecision::AllowOnce,
                Some("not-an-option"),
            )
            .await
            .unwrap();
        assert!(!illegal.applied);
        assert!(matches!(
            illegal.denial_reason,
            Some(ResolutionDenialReason::IllegalOption(_))
        ));
        assert_eq!(
            repo.get_row(&request3.id).unwrap().status,
            InteractionStatus::Pending
        );

        let audits = manager.audit_events();
        let custom_audit = audits
            .iter()
            .find(|event| event.interaction_id == request2.id && event.action == "resolved")
            .expect("custom audit event");
        assert_eq!(
            custom_audit.original_option_id.as_deref(),
            Some("prov-custom")
        );
        assert_eq!(custom_audit.operator.as_deref(), Some("initiator"));
        assert_eq!(custom_audit.result, "provider_option");
        assert_eq!(custom_audit.source, InteractionSource::Card);
    }

    #[tokio::test]
    async fn explicit_cancellation_closes_turn_session_and_process_interactions() {
        let repo = Arc::new(FakeRepo::default());
        let clock = Arc::new(TestClock::new(BASE_MS));
        let manager = PermissionManager::new(repo.clone()).with_clock(clock.clone());

        let turn_permission =
            permission_request("p-turn", "turn-stop", PermissionKind::Command, None);
        let mut turn_question = question_request("q-turn", "turn-stop");
        turn_question.session_id = SessionId::new("session-stop");
        manager
            .create_permission(turn_permission.clone(), "initiator")
            .await
            .unwrap();
        manager
            .create_question(turn_question.clone(), "initiator")
            .await
            .unwrap();
        assert_eq!(
            manager
                .cancel_for_turn(&TurnId::new("turn-stop"), "stopped")
                .await
                .unwrap(),
            2
        );
        for id in [&turn_permission.id, &turn_question.id] {
            let row = repo.get_row(id).unwrap();
            assert_eq!(row.status, InteractionStatus::Cancelled);
            assert!(matches!(
                row.response,
                Some(InteractionResponse::Cancelled { .. })
            ));
        }
        let after_cancel = manager
            .resolve_permission(
                &turn_permission.id,
                "initiator",
                PermissionDecision::AllowOnce,
                None,
            )
            .await
            .unwrap();
        assert!(!after_cancel.applied);
        assert!(!after_cancel.is_allowed());

        let mut session_question = question_request("q-session", "turn-session");
        session_question.session_id = SessionId::new("session-stop");
        manager
            .create_question(session_question.clone(), "initiator")
            .await
            .unwrap();
        assert_eq!(
            manager
                .cancel_for_session(&SessionId::new("session-stop"), "session ended")
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            repo.get_row(&session_question.id).unwrap().status,
            InteractionStatus::Cancelled
        );

        let process_permission =
            permission_request("p-process", "turn-process", PermissionKind::Command, None);
        manager
            .create_permission(process_permission.clone(), "initiator")
            .await
            .unwrap();
        assert_eq!(
            manager.on_process_ended("provider crashed").await.unwrap(),
            1
        );
        assert_eq!(
            repo.get_row(&process_permission.id).unwrap().status,
            InteractionStatus::Cancelled
        );

        // Explicit single cancel.
        let single = permission_request("p-single", "turn-single", PermissionKind::Command, None);
        manager
            .create_permission(single.clone(), "initiator")
            .await
            .unwrap();
        let cancelled = manager
            .cancel(&single.id, "withdrawn", InteractionSource::Provider)
            .await
            .unwrap();
        assert!(cancelled.cancelled);
        assert_eq!(cancelled.status, InteractionStatus::Cancelled);
    }

    #[tokio::test]
    async fn unknown_interactions_default_to_deny() {
        let repo = Arc::new(FakeRepo::default());
        let clock = Arc::new(TestClock::new(BASE_MS));
        let manager = PermissionManager::new(repo.clone()).with_clock(clock.clone());
        let id = InteractionId::new("missing");
        let permission = manager
            .resolve_permission(&id, "initiator", PermissionDecision::AllowOnce, None)
            .await
            .unwrap();
        assert!(!permission.applied);
        assert!(!permission.is_allowed());
        assert_eq!(
            permission.denial_reason,
            Some(ResolutionDenialReason::UnknownInteraction)
        );
        assert_eq!(permission.decision, PermissionDecision::DenyOnce);

        let question = manager
            .resolve_question(
                &id,
                "initiator",
                QuestionResponse {
                    id: id.clone(),
                    answers: Vec::new(),
                },
            )
            .await
            .unwrap();
        assert!(!question.applied);
        assert_eq!(
            question.denial_reason,
            Some(ResolutionDenialReason::UnknownInteraction)
        );
    }

    #[tokio::test]
    async fn dm_policy_hook_marks_sensitive_requests_without_weakening_initiator_check() {
        let repo = Arc::new(FakeRepo::default());
        let clock = Arc::new(TestClock::new(BASE_MS));
        let manager = PermissionManager::new(repo.clone())
            .with_clock(clock.clone())
            .with_dm_policy(Arc::new(SensitivePermissionDmPolicy));

        let sensitive = permission_request("p-dm", "turn-dm", PermissionKind::Command, None);
        let view = manager
            .create_permission(sensitive.clone(), "initiator")
            .await
            .unwrap();
        assert!(view.requires_dm);
        assert_eq!(view.delivery, InteractionDelivery::DirectMessage);

        let ordinary = permission_request("p-read", "turn-read", PermissionKind::FileRead, None);
        let view = manager
            .create_permission(ordinary, "initiator")
            .await
            .unwrap();
        assert!(!view.requires_dm);
        assert_eq!(view.delivery, InteractionDelivery::Channel);

        let denied = manager
            .resolve_permission(&sensitive.id, "other", PermissionDecision::AllowOnce, None)
            .await
            .unwrap();
        assert!(!denied.is_allowed());
    }

    #[tokio::test]
    async fn provider_deadline_is_clamped_to_local_default_and_earlier_wins() {
        let repo = Arc::new(FakeRepo::default());
        let clock = Arc::new(TestClock::new(BASE_MS));
        let manager = PermissionManager::new(repo.clone())
            .with_clock(clock.clone())
            .with_default_timeout_secs(50);
        let now = base_time();

        let far_future = permission_request("p-far", "turn-far", PermissionKind::Command, None);
        let far_future = PermissionRequest {
            expires_at: Some(now + Duration::seconds(3_600)),
            ..far_future
        };
        let view = manager
            .create_permission(far_future, "initiator")
            .await
            .unwrap();
        assert_eq!(view.expires_at, Some(now + Duration::seconds(50)));
        let stored = repo.get_row(&InteractionId::new("p-far")).unwrap();
        assert_eq!(stored.expires_at, Some(now + Duration::seconds(50)));

        let earlier =
            permission_request("p-earlier", "turn-earlier", PermissionKind::Command, None);
        let earlier = PermissionRequest {
            expires_at: Some(now + Duration::seconds(5)),
            ..earlier
        };
        let view = manager
            .create_permission(earlier, "initiator")
            .await
            .unwrap();
        assert_eq!(view.expires_at, Some(now + Duration::seconds(5)));

        let question = question_request("q-far", "turn-q-far");
        let question = QuestionRequest {
            expires_at: Some(now + Duration::seconds(3_600)),
            ..question
        };
        let view = manager
            .create_question(question, "initiator")
            .await
            .unwrap();
        assert_eq!(view.expires_at, Some(now + Duration::seconds(50)));
    }

    #[tokio::test]
    async fn missing_deadline_and_resolving_rows_fail_closed() {
        let repo = Arc::new(FakeRepo::default());
        let clock = Arc::new(TestClock::new(BASE_MS));
        let manager = PermissionManager::new(repo.clone()).with_clock(clock.clone());

        // A legacy row with no local or payload deadline is treated as expired.
        let missing =
            permission_request("p-missing", "turn-missing", PermissionKind::Command, None);
        let mut row = PendingInteraction {
            id: missing.id.clone(),
            session_id: missing.session_id.clone(),
            agent_session_id: missing.agent_session_id.clone(),
            turn_id: missing.turn_id.clone(),
            provider_id: missing.provider_id.clone(),
            payload: InteractionPayload::Permission(missing.clone()),
            status: InteractionStatus::Pending,
            requested_at: base_time(),
            expires_at: None,
            responded_at: None,
            responder_user_id: None,
            response: None,
        };
        row.requested_at = base_time();
        repo.insert(&row).await.unwrap();
        let resolution = manager
            .resolve_permission(
                &missing.id,
                "initiator",
                PermissionDecision::AllowOnce,
                None,
            )
            .await
            .unwrap();
        assert!(resolution.applied);
        assert!(resolution.is_expired());
        assert!(!resolution.is_allowed());
        assert_eq!(resolution.decision, PermissionDecision::DenyOnce);
        let stored = repo.get_row(&missing.id).unwrap();
        assert_eq!(stored.status, InteractionStatus::Expired);
        assert!(matches!(
            stored.response,
            Some(InteractionResponse::Permission {
                decision: PermissionDecision::DenyOnce,
                ..
            })
        ));

        // Resolving rows are non-terminal: callbacks are rejected, but
        // expire_due still closes them with a default-deny response.
        let mut resolving = permission_request(
            "p-resolving",
            "turn-resolving",
            PermissionKind::Command,
            None,
        );
        resolving.expires_at = Some(base_time() + Duration::seconds(10));
        let mut row = PendingInteraction {
            id: resolving.id.clone(),
            session_id: resolving.session_id.clone(),
            agent_session_id: resolving.agent_session_id.clone(),
            turn_id: resolving.turn_id.clone(),
            provider_id: resolving.provider_id.clone(),
            payload: InteractionPayload::Permission(resolving.clone()),
            status: InteractionStatus::Resolving,
            requested_at: base_time(),
            expires_at: resolving.expires_at,
            responded_at: None,
            responder_user_id: None,
            response: None,
        };
        row.expires_at = resolving.expires_at;
        repo.insert(&row).await.unwrap();

        let rejected = manager
            .resolve_permission(
                &resolving.id,
                "initiator",
                PermissionDecision::AllowOnce,
                None,
            )
            .await
            .unwrap();
        assert!(!rejected.applied);
        assert_eq!(
            rejected.denial_reason,
            Some(ResolutionDenialReason::AlreadyResolved)
        );
        clock.advance_ms(11_000);
        assert_eq!(manager.expire_due().await.unwrap(), 1);
        let stored = repo.get_row(&resolving.id).unwrap();
        assert_eq!(stored.status, InteractionStatus::Expired);
        assert!(matches!(
            &stored.response,
            Some(InteractionResponse::Permission {
                decision: PermissionDecision::DenyOnce,
                provider_option_id: Some(id),
                ..
            }) if id == "prov-deny"
        ));

        // Missing-deadline rows are also closed by expire_due.
        let missing_q = question_request("q-missing", "turn-missing-q");
        let mut row = PendingInteraction {
            id: missing_q.id.clone(),
            session_id: missing_q.session_id.clone(),
            agent_session_id: missing_q.agent_session_id.clone(),
            turn_id: missing_q.turn_id.clone(),
            provider_id: missing_q.provider_id.clone(),
            payload: InteractionPayload::Question(missing_q.clone()),
            status: InteractionStatus::Pending,
            requested_at: base_time(),
            expires_at: None,
            responded_at: None,
            responder_user_id: None,
            response: None,
        };
        row.expires_at = None;
        repo.insert(&row).await.unwrap();
        assert_eq!(manager.expire_due().await.unwrap(), 1);
        let stored = repo.get_row(&missing_q.id).unwrap();
        assert_eq!(stored.status, InteractionStatus::Expired);
        assert!(matches!(
            stored.response,
            Some(InteractionResponse::Cancelled { .. })
        ));
    }

    #[tokio::test]
    async fn allow_once_never_pairs_with_allow_always_provider_option() {
        let repo = Arc::new(FakeRepo::default());
        let clock = Arc::new(TestClock::new(BASE_MS));
        let manager = PermissionManager::new(repo.clone()).with_clock(clock.clone());
        let request = permission_request("p-mix", "turn-mix", PermissionKind::Command, None);
        manager
            .create_permission(request.clone(), "initiator")
            .await
            .unwrap();
        let resolution = manager
            .resolve_permission(
                &request.id,
                "initiator",
                PermissionDecision::AllowOnce,
                Some("prov-always"),
            )
            .await
            .unwrap();
        assert!(!resolution.applied);
        assert!(matches!(
            resolution.denial_reason,
            Some(ResolutionDenialReason::IllegalOption(_))
        ));
        assert_eq!(
            repo.get_row(&request.id).unwrap().status,
            InteractionStatus::Pending
        );
    }

    #[tokio::test]
    async fn transactional_permission_and_question_track_waiting_turn_states() {
        use crate::ports::durable::{
            DurableTransactionPort, InteractionRepository, TurnRepository,
        };
        use crate::test_support::TestDurableStore;
        use larkline_kernel::domain::Turn;

        let store = Arc::new(TestDurableStore::default());
        let turn = Turn {
            id: TurnId::new("turn-wait"),
            session_id: SessionId::new("session-1"),
            agent_session_id: AgentSessionRecordId::new("agent-session-1"),
            sequence: 1,
            status: TurnStatus::Running,
            idempotency_key: "key-wait".to_string(),
            started_at: None,
            completed_at: None,
            error: None,
        };
        TurnRepository::insert(store.as_ref(), &turn).await.unwrap();
        let transactions: Arc<dyn DurableTransactionPort> = store.clone();
        let manager = PermissionManager::new(store.clone() as Arc<dyn InteractionRepository>)
            .with_transactions(transactions)
            .with_clock(Arc::new(TestClock::new(BASE_MS)));

        let request = permission_request("p-wait", "turn-wait", PermissionKind::Command, None);
        manager
            .create_permission(request.clone(), "initiator")
            .await
            .unwrap();
        assert_eq!(
            TurnRepository::get(store.as_ref(), &turn.id)
                .await
                .unwrap()
                .unwrap()
                .status,
            TurnStatus::WaitingForPermission
        );
        let resolution = manager
            .resolve_permission(
                &request.id,
                "initiator",
                PermissionDecision::AllowOnce,
                None,
            )
            .await
            .unwrap();
        assert!(resolution.applied);
        assert_eq!(
            TurnRepository::get(store.as_ref(), &turn.id)
                .await
                .unwrap()
                .unwrap()
                .status,
            TurnStatus::Running
        );

        let question = question_request("q-wait", "turn-wait");
        manager
            .create_question(question.clone(), "initiator")
            .await
            .unwrap();
        assert_eq!(
            TurnRepository::get(store.as_ref(), &turn.id)
                .await
                .unwrap()
                .unwrap()
                .status,
            TurnStatus::WaitingForUserInput
        );
        let cancelled = manager
            .cancel(
                &question.id,
                "test cancellation",
                InteractionSource::Cancellation,
            )
            .await
            .unwrap();
        assert!(cancelled.cancelled);
        assert_eq!(
            TurnRepository::get(store.as_ref(), &turn.id)
                .await
                .unwrap()
                .unwrap()
                .status,
            TurnStatus::Running
        );
    }
}
