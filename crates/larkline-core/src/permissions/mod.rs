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

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use larkline_contract::ports::time::{Clock, SystemClock};
use larkline_kernel::domain::interaction::{
    InteractionPayload, InteractionResponse, InteractionStatus, PendingInteraction,
    PermissionDecision, PermissionKind, PermissionOption, PermissionRequest, QuestionRequest,
    QuestionResponse, UserQuestion,
};
use larkline_kernel::domain::permission::PermissionOptionKind;
use larkline_kernel::domain::{
    AgentSessionRecordId, InteractionId, ProviderId, SessionId, TurnId, TurnStatus,
};

use larkline_contract::ports::durable::{
    DurableTransactionPort, InteractionRepository, TurnTransition,
};
use larkline_contract::ports::owner::AdminPolicy;
use larkline_contract::ports::repositories::RepositoryError;

/// Default lifetime of a pending permission / question interaction.
pub const DEFAULT_INTERACTION_TIMEOUT_SECS: i64 = 5 * 60;

/// Locale key for the reminder attached to every `AllowAlways` decision.
///
/// `AllowAlways` is scoped to the provider, session and resource; it is never
/// an implicit global permanent grant.
pub const ALLOW_ALWAYS_SCOPE_NOTE_KEY: &str = "permissions.allow_always_scope_note";

/// Localized reminder attached to every `AllowAlways` decision.
pub fn allow_always_scope_note(locale: larkline_i18n::Localizer) -> String {
    locale.t(ALLOW_ALWAYS_SCOPE_NOTE_KEY, &[])
}

mod types;
pub use types::*;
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
struct InteractionAudit<'a> {
    action: &'a str,
    operator: Option<String>,
    at: DateTime<Utc>,
    original_option_id: Option<String>,
    unified_option_id: Option<String>,
    decision: Option<PermissionDecision>,
    result: &'a str,
    reason: Option<String>,
    source: InteractionSource,
    allow_always_scope: Option<String>,
}

/// Maximum audit events retained in memory (ring buffer).
const MAX_IN_MEMORY_AUDIT_EVENTS: usize = 2048;

pub struct PermissionManager {
    repository: Arc<dyn InteractionRepository>,
    transactions: Option<Arc<dyn DurableTransactionPort>>,
    clock: Arc<dyn Clock>,
    admin_policy: Option<Arc<dyn AdminPolicy>>,
    dm_policy: Option<Arc<dyn DmApprovalPolicy>>,
    audit_sink: Option<Arc<dyn InteractionAuditSink>>,
    audit_events: Arc<Mutex<VecDeque<PermissionAuditEvent>>>,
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
            audit_events: Arc::new(Mutex::new(VecDeque::new())),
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
            .map(|events| events.iter().cloned().collect())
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
            provider_id: request.provider_id,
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
            provider_id: Some(request.provider_id),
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
            provider_id: request.provider_id,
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
            provider_id: Some(request.provider_id),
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
                InteractionAudit {
                    action: "rejected",
                    operator: Some(responder_user_id.to_string()),
                    at: now,
                    original_option_id: None,
                    unified_option_id: None,
                    decision: None,
                    result: "wrong_interaction_kind",
                    reason: Some("wrong_interaction_kind".to_string()),
                    source,
                    allow_always_scope: None,
                },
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
                InteractionAudit {
                    action: "rejected",
                    operator: Some(responder_user_id.to_string()),
                    at: now,
                    original_option_id: None,
                    unified_option_id: None,
                    decision: None,
                    result: "duplicate",
                    reason: Some("already_resolved".to_string()),
                    source,
                    allow_always_scope: None,
                },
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
                InteractionAudit {
                    action: "expired",
                    operator: None,
                    at: now,
                    original_option_id: deny_option.clone(),
                    unified_option_id: unified.clone(),
                    decision: Some(deny_decision.clone()),
                    result: "expired",
                    reason: Some("expired".to_string()),
                    source: InteractionSource::Timeout,
                    allow_always_scope: None,
                },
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
                InteractionAudit {
                    action: "rejected",
                    operator: Some(responder_user_id.to_string()),
                    at: now,
                    original_option_id: None,
                    unified_option_id: None,
                    decision: None,
                    result: "rejected",
                    reason: Some("missing_initiator".to_string()),
                    source,
                    allow_always_scope: None,
                },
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
                InteractionAudit {
                    action: "rejected",
                    operator: Some(responder_user_id.to_string()),
                    at: now,
                    original_option_id: None,
                    unified_option_id: None,
                    decision: None,
                    result: "rejected",
                    reason: Some("wrong_responder".to_string()),
                    source,
                    allow_always_scope: None,
                },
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
                    InteractionAudit {
                        action: "rejected",
                        operator: Some(responder_user_id.to_string()),
                        at: now,
                        original_option_id: None,
                        unified_option_id: None,
                        decision: Some(decision.clone()),
                        result: "rejected",
                        reason: Some(reason.as_str().to_string()),
                        source,
                        allow_always_scope: None,
                    },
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
                InteractionAudit {
                    action: "rejected",
                    operator: Some(responder_user_id.to_string()),
                    at: now,
                    original_option_id: choice.provider_option_id.clone(),
                    unified_option_id: choice.unified_option_id.clone(),
                    decision: Some(choice.decision.clone()),
                    result: "duplicate",
                    reason: Some("already_resolved".to_string()),
                    source,
                    allow_always_scope: choice.allow_always_scope.clone(),
                },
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
            InteractionAudit {
                action: "resolved",
                operator: Some(responder_user_id.to_string()),
                at: now,
                original_option_id: choice.provider_option_id.clone(),
                unified_option_id: choice.unified_option_id.clone(),
                decision: Some(choice.decision.clone()),
                result: &result,
                reason: None,
                source,
                allow_always_scope: choice.allow_always_scope.clone(),
            },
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
                InteractionAudit {
                    action: "rejected",
                    operator: Some(responder_user_id.to_string()),
                    at: now,
                    original_option_id: None,
                    unified_option_id: None,
                    decision: None,
                    result: "wrong_interaction_kind",
                    reason: Some("wrong_interaction_kind".to_string()),
                    source,
                    allow_always_scope: None,
                },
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
                InteractionAudit {
                    action: "rejected",
                    operator: Some(responder_user_id.to_string()),
                    at: now,
                    original_option_id: None,
                    unified_option_id: None,
                    decision: None,
                    result: "duplicate",
                    reason: Some("already_resolved".to_string()),
                    source,
                    allow_always_scope: None,
                },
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
                InteractionAudit {
                    action: "expired",
                    operator: None,
                    at: now,
                    original_option_id: None,
                    unified_option_id: None,
                    decision: None,
                    result: "expired",
                    reason: Some("expired".to_string()),
                    source: InteractionSource::Timeout,
                    allow_always_scope: None,
                },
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
                InteractionAudit {
                    action: "rejected",
                    operator: Some(responder_user_id.to_string()),
                    at: now,
                    original_option_id: None,
                    unified_option_id: None,
                    decision: None,
                    result: "rejected",
                    reason: Some("missing_initiator".to_string()),
                    source,
                    allow_always_scope: None,
                },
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
                InteractionAudit {
                    action: "rejected",
                    operator: Some(responder_user_id.to_string()),
                    at: now,
                    original_option_id: None,
                    unified_option_id: None,
                    decision: None,
                    result: "rejected",
                    reason: Some("wrong_responder".to_string()),
                    source,
                    allow_always_scope: None,
                },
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
                InteractionAudit {
                    action: "rejected",
                    operator: Some(responder_user_id.to_string()),
                    at: now,
                    original_option_id: None,
                    unified_option_id: None,
                    decision: None,
                    result: "rejected",
                    reason: Some(reason.as_str().to_string()),
                    source,
                    allow_always_scope: None,
                },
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
                InteractionAudit {
                    action: "rejected",
                    operator: Some(responder_user_id.to_string()),
                    at: now,
                    original_option_id: None,
                    unified_option_id: None,
                    decision: None,
                    result: "duplicate",
                    reason: Some("already_resolved".to_string()),
                    source,
                    allow_always_scope: None,
                },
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
            InteractionAudit {
                action: "resolved",
                operator: Some(responder_user_id.to_string()),
                at: now,
                original_option_id: None,
                unified_option_id: None,
                decision: None,
                result: "answered",
                reason: None,
                source,
                allow_always_scope: None,
            },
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
                InteractionAudit {
                    action: "cancelled",
                    operator: None,
                    at: now,
                    original_option_id: None,
                    unified_option_id: None,
                    decision: None,
                    result: "cancelled",
                    reason: Some(reason.to_string()),
                    source,
                    allow_always_scope: None,
                },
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
                InteractionAudit {
                    action: "cancelled",
                    operator: None,
                    at: now,
                    original_option_id: None,
                    unified_option_id: None,
                    decision: None,
                    result: "cancelled",
                    reason: Some(reason.to_string()),
                    source: InteractionSource::Cancellation,
                    allow_always_scope: None,
                },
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
                InteractionAudit {
                    action: "expired",
                    operator: None,
                    at: now,
                    original_option_id: option_id.filter(|value| !value.is_empty()),
                    unified_option_id: unified_id,
                    decision: decision.clone(),
                    result: "expired",
                    reason: Some("expired".to_string()),
                    source: InteractionSource::Timeout,
                    allow_always_scope: None,
                },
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
                InteractionAudit {
                    action: "cancelled",
                    operator: None,
                    at: now,
                    original_option_id: None,
                    unified_option_id: None,
                    decision: None,
                    result: "cancelled",
                    reason: Some(reason.to_string()),
                    source: InteractionSource::Cancellation,
                    allow_always_scope: None,
                },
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
        // Register initiator context BEFORE persisting to the repository so a
        // callback racing right behind the DB commit never observes
        // `MissingInitiator`. Roll back on insert error.
        let interaction_id = pending.id.clone();
        self.contexts
            .lock()
            .map(|mut contexts| {
                contexts.insert(
                    interaction_id.clone(),
                    StoredContext {
                        context,
                        requires_dm,
                    },
                );
            })
            .ok();
        let persist_result = if let Some(transactions) = &self.transactions {
            let transition = TurnTransition {
                turn_id: pending.turn_id.clone(),
                expected: TurnStatus::Running,
                next: waiting_status_for_payload(&pending.payload),
                error: None,
            };
            transactions
                .insert_interaction_with_turn_transition(&pending, Some(&transition))
                .await
                .map(|_| ())
        } else {
            self.repository.insert(&pending).await
        };
        if let Err(error) = persist_result {
            self.contexts
                .lock()
                .map(|mut contexts| contexts.remove(&interaction_id))
                .ok();
            return Err(error.into());
        }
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
            if events.len() >= MAX_IN_MEMORY_AUDIT_EVENTS {
                events.pop_front();
            }
            events.push_back(event.clone());
        }
        if let Some(sink) = self.audit_sink.as_ref() {
            sink.record(&event);
        }
    }

    fn audit_from_interaction(
        &self,
        interaction: &PendingInteraction,
        audit: InteractionAudit<'_>,
    ) {
        let stored = self.context_for(&interaction.id);
        self.audit_from_interaction_with_context(interaction, &stored, audit);
    }

    fn audit_from_interaction_with_context(
        &self,
        interaction: &PendingInteraction,
        stored: &Option<StoredContext>,
        audit: InteractionAudit<'_>,
    ) {
        let InteractionAudit {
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
        } = audit;
        let interaction_kind = match interaction.payload {
            InteractionPayload::Permission(_) => "permission",
            InteractionPayload::Question(_) => "question",
        };
        self.audit(PermissionAuditEvent {
            interaction_id: interaction.id.clone(),
            session_id: Some(interaction.session_id.clone()),
            turn_id: Some(interaction.turn_id.clone()),
            provider_id: Some(interaction.provider_id),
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
mod tests;
