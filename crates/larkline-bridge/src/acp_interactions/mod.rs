//! ACP permission policy, interactive approval cards, and callback broker.
//!
//! The adapter routes SDK `session/request_permission` requests here (through
//! `AcpInteractionHandler`) when a run has an IM interaction handler. Pure
//! policy decisions (full / read-only / workspace / headless) run first; only
//! requests that genuinely need a human produce a Feishu approval card. Card
//! buttons are signed with the bridge's process-local `CallbackTokens` and
//! resolved atomically against the server-side pending request, so a click can
//! never forge an option id or replay after the request was decided.
//!
//! Elicitation forms use the same broker: supported flat schemas render
//! interactive Feishu form cards, server-side validation merges submissions,
//! and unsupported schemas / headless runs cancel immediately without a card.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, SystemTime};

#[cfg(test)]
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use lark_channel::Card;
use lark_channel::event::CardActionContext;
#[cfg(test)]
use larkline_agent::acp::schema::parse_elicitation_form;
use larkline_agent::acp::schema::{
    ElicitationForm, FieldError, FormFieldKind, validate_elicitation,
};
#[cfg(test)]
use larkline_agent::acp_interaction::sdk::ElicitationSchema;
use larkline_agent::acp_interaction::sdk::{
    ElicitationAcceptAction, ElicitationAction, ElicitationContentValue, PermissionOption,
    PermissionOptionKind, RequestPermissionOutcome, SelectedPermissionOutcome, ToolCallUpdate,
};
use tokio::sync::oneshot;

use crate::render::{
    AcpElicitationCardInput, AcpPermissionCardInput, AcpPermissionCardOption, acp_elicitation_card,
    acp_elicitation_decided_card, acp_permission_card, acp_permission_decided_card,
    acp_permission_option_label,
};
#[cfg(test)]
use larkline_core::domain::permission::AccessMode;
use larkline_lark::callback::CallbackTokens;
use larkline_lark::reply;
use larkline_lark::transport::BridgeTransport;

/// Prefix of every ACP permission callback action name.
pub const ACP_PERMISSION_ACTION_PREFIX: &str = "acp_permission:";
/// Prefix of every ACP elicitation callback action name.
pub const ACP_ELICITATION_ACTION_PREFIX: &str = "acp_elicitation:";
/// Callback action types for elicitation form cards.
pub const ACP_ELICITATION_SUBMIT: &str = "submit";
pub const ACP_ELICITATION_DECLINE: &str = "decline";
pub const ACP_ELICITATION_CANCEL: &str = "cancel";
/// Default time a pending ACP approval card waits before auto-rejection.
pub const ACP_INTERACTION_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// Maximum number of resolved tombstones kept for duplicate-click responses.
const MAX_RESOLVED_TOMBSTONES: usize = 256;

/// Build the signed action name for one ACP permission button.
///
/// The full action string binds every security-relevant field (run id,
/// request id, option index, operator), so swapping any unsigned field in the
/// card value makes the reconstructed action differ from the token scope.
pub fn acp_permission_action(
    run_id: u64,
    request_id: &str,
    option_index: usize,
    operator: &str,
) -> String {
    format!("{ACP_PERMISSION_ACTION_PREFIX}{option_index}:{run_id}:{request_id}:{operator}")
}

/// Whether a callback action belongs to an ACP permission card.
pub fn is_acp_permission_action(action: &str) -> bool {
    action.starts_with(ACP_PERMISSION_ACTION_PREFIX)
}

/// Build the signed action name for one ACP elicitation button.
///
/// The action binds the action type (submit/decline/cancel), run id, request
/// id, and initiating operator. Swapping any unsigned card field makes the
/// reconstructed action differ from the token scope.
pub fn acp_elicitation_action(
    action_type: &str,
    run_id: u64,
    request_id: &str,
    operator: &str,
) -> String {
    format!("{ACP_ELICITATION_ACTION_PREFIX}{action_type}:{run_id}:{request_id}:{operator}")
}

/// Whether a callback action belongs to an ACP elicitation card.
pub fn is_acp_elicitation_action(action: &str) -> bool {
    action.starts_with(ACP_ELICITATION_ACTION_PREFIX)
}

// Compatibility re-exports for interaction contract types now owned by larkline-agent.
pub use larkline_agent::acp_interaction::{
    AcpInteractionHandler, AcpRunContext, AcpRunInteraction, ElicitationOutcome,
    ElicitationRequest, ElicitationRequestRejection, PermissionOutcome, PermissionPolicyDecision,
    PermissionRequest, ToolCategory, auto_reject_outcome, classify_tool_call, permission_preview,
    policy_outcome, select_permission_decision, tool_call_title, tool_kind_label,
};

/// Asynchronous admin gate injected into callback resolution.
#[async_trait]
pub trait AcpAdminChecker: Send + Sync {
    async fn is_admin(&self, sender_id: &str) -> bool;
}

/// State machine for one pending approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InteractionState {
    Pending,
    Resolving,
    Resolved,
}

struct PendingPermission {
    ctx: AcpRunContext,
    request: PermissionRequest,
    state: InteractionState,
    waiter: Option<oneshot::Sender<PermissionOutcome>>,
    card_message_id: Option<String>,
    resolved_at: Option<SystemTime>,
    resolved_summary: Option<String>,
    /// Serializes all card updates for this interaction so a validation-error
    /// card can never overwrite a terminal decided/expired card.
    card_lock: Arc<tokio::sync::Mutex<()>>,
}

struct PendingElicitation {
    ctx: AcpRunContext,
    request: ElicitationRequest,
    form: ElicitationForm,
    state: InteractionState,
    waiter: Option<oneshot::Sender<ElicitationOutcome>>,
    card_message_id: Option<String>,
    resolved_at: Option<SystemTime>,
    resolved_summary: Option<String>,
    card_lock: Arc<tokio::sync::Mutex<()>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct InteractionKey {
    scope: String,
    run_id: u64,
    request_id: String,
}

impl InteractionKey {
    fn for_ctx(ctx: &AcpRunContext, request_id: &str) -> Self {
        Self {
            scope: ctx.scope.clone(),
            run_id: ctx.run_id,
            request_id: request_id.to_string(),
        }
    }
}

struct ResolutionParts {
    key: InteractionKey,
    ctx: AcpRunContext,
    request: PermissionRequest,
    card_message_id: Option<String>,
    waiter: Option<oneshot::Sender<PermissionOutcome>>,
    card_lock: Arc<tokio::sync::Mutex<()>>,
}

struct ElicitationResolutionParts {
    key: InteractionKey,
    ctx: AcpRunContext,
    request: ElicitationRequest,
    card_message_id: Option<String>,
    waiter: Option<oneshot::Sender<ElicitationOutcome>>,
    card_lock: Arc<tokio::sync::Mutex<()>>,
}

enum BeginError {
    Missing,
    NotPending,
}

/// Bridge-owned ACP interaction broker.
pub struct AcpInteractions {
    transport: Arc<dyn BridgeTransport>,
    tokens: Arc<CallbackTokens>,
    timeout: Duration,
    pending: StdMutex<HashMap<InteractionKey, PendingPermission>>,
    pending_elicitations: StdMutex<HashMap<InteractionKey, PendingElicitation>>,
    cancelled_runs: StdMutex<VecDeque<(String, u64)>>,
}

impl fmt::Debug for AcpInteractions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AcpInteractions")
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

fn lock<T>(mutex: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn local_time_string() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

fn scope_belongs_to_chat(scope: &str, chat_id: &str) -> bool {
    scope == chat_id
        || scope
            .strip_prefix(chat_id)
            .is_some_and(|rest| rest.starts_with(':'))
}

fn audit_policy_decision(
    ctx: &AcpRunContext,
    request: &PermissionRequest,
    decision: &PermissionPolicyDecision,
    headless: bool,
) {
    let (selected_option_id, outcome) = match decision {
        PermissionPolicyDecision::Selected { option_index, .. } => (
            request
                .options
                .get(*option_index)
                .map(|option| option.option_id.0.to_string())
                .unwrap_or_default(),
            "selected",
        ),
        PermissionPolicyDecision::Cancelled { .. } => (String::new(), "cancelled"),
        PermissionPolicyDecision::RequiresApproval { .. } => (String::new(), "requires-approval"),
    };
    tracing::info!(
        scope = %ctx.scope,
        run_id = ctx.run_id,
        session_id = %request.session_id,
        request_id = %request.request_id,
        tool_title = %tool_call_title(&request.tool_call),
        tool_kind = tool_kind_label(request.tool_call.fields.kind),
        option_id = %selected_option_id,
        outcome,
        headless,
        reason = decision.reason(),
        "ACP permission policy decision"
    );
}

fn option_click_status(option: &PermissionOption) -> String {
    let label = acp_permission_option_label(option.kind, &option.name)
        .unwrap_or_else(|| option.name.clone());
    match option.kind {
        PermissionOptionKind::AllowOnce | PermissionOptionKind::AllowAlways => {
            format!("✅ 已允许：{label}")
        }
        PermissionOptionKind::RejectOnce | PermissionOptionKind::RejectAlways => {
            format!("⛔ 已拒绝：{label}")
        }
        _ => format!("已选择：{label}"),
    }
}

impl AcpInteractions {
    /// Create a broker sharing the bridge's transport and callback token key.
    pub fn new(
        transport: Arc<dyn BridgeTransport>,
        tokens: Arc<CallbackTokens>,
        timeout: Duration,
    ) -> Self {
        Self {
            transport,
            tokens,
            timeout,
            pending: StdMutex::new(HashMap::new()),
            pending_elicitations: StdMutex::new(HashMap::new()),
            cancelled_runs: StdMutex::new(VecDeque::new()),
        }
    }

    /// Configured timeout for a pending approval card.
    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    fn run_is_cancelled(&self, scope: &str, run_id: u64) -> bool {
        lock(&self.cancelled_runs)
            .iter()
            .any(|(cancelled_scope, cancelled_run)| {
                cancelled_scope == scope && *cancelled_run == run_id
            })
    }

    fn mark_run_cancelled(&self, scope: &str, run_id: u64) {
        let mut cancelled = lock(&self.cancelled_runs);
        if cancelled.iter().any(|(cancelled_scope, cancelled_run)| {
            cancelled_scope == scope && *cancelled_run == run_id
        }) {
            return;
        }
        if cancelled.len() >= 1024 {
            cancelled.pop_front();
        }
        cancelled.push_back((scope.to_string(), run_id));
    }

    /// Audit and return the pure policy decision for one request, without
    /// showing a card. Useful for headless adapters and tests.
    pub fn decide_with_policy(
        ctx: &AcpRunContext,
        request: &PermissionRequest,
        headless: bool,
    ) -> PermissionPolicyDecision {
        let decision = select_permission_decision(
            ctx.access,
            &ctx.cwd,
            &request.tool_call,
            &request.options,
            headless,
        );
        audit_policy_decision(ctx, request, &decision, headless);
        decision
    }

    /// Handle one permission request for an interactive IM run.
    pub async fn handle_permission_request(
        &self,
        ctx: &AcpRunContext,
        request: PermissionRequest,
    ) -> PermissionOutcome {
        if self.run_is_cancelled(&ctx.scope, ctx.run_id) {
            tracing::info!(
                scope = %ctx.scope,
                run_id = ctx.run_id,
                session_id = %request.session_id,
                request_id = %request.request_id,
                tool_title = %tool_call_title(&request.tool_call),
                tool_kind = tool_kind_label(request.tool_call.fields.kind),
                reason = "run_cancelled",
                "ACP permission cancelled: run already cancelled or ended"
            );
            return RequestPermissionOutcome::Cancelled;
        }
        let decision = select_permission_decision(
            ctx.access,
            &ctx.cwd,
            &request.tool_call,
            &request.options,
            false,
        );
        audit_policy_decision(ctx, &request, &decision, false);
        match decision {
            PermissionPolicyDecision::Selected { option_index, .. } => {
                // Linearize the auto-allow with cancel_run's marker: keeping
                // the cancelled-runs lock through the return means a cancel
                // can never land between the check and the allow outcome.
                let cancelled = lock(&self.cancelled_runs);
                if cancelled
                    .iter()
                    .any(|(scope, run_id)| scope == &ctx.scope && *run_id == ctx.run_id)
                {
                    tracing::info!(
                        scope = %ctx.scope,
                        run_id = ctx.run_id,
                        session_id = %request.session_id,
                        request_id = %request.request_id,
                        reason = "run_cancelled",
                        "ACP permission auto-allow suppressed: run cancelled"
                    );
                    return RequestPermissionOutcome::Cancelled;
                }
                let Some(option) = request.options.get(option_index) else {
                    return RequestPermissionOutcome::Cancelled;
                };
                return RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
                    option.option_id.clone(),
                ));
            }
            PermissionPolicyDecision::Cancelled { .. } => {
                return RequestPermissionOutcome::Cancelled;
            }
            PermissionPolicyDecision::RequiresApproval { .. } => {}
        }

        // No card can be answered safely without an operator or options.
        if ctx.operator.trim().is_empty() || request.options.is_empty() {
            let outcome = {
                let cancelled = lock(&self.cancelled_runs);
                if cancelled
                    .iter()
                    .any(|(scope, run_id)| scope == &ctx.scope && *run_id == ctx.run_id)
                {
                    return RequestPermissionOutcome::Cancelled;
                }
                auto_reject_outcome(&request.options)
            };
            tracing::warn!(
                scope = %ctx.scope,
                run_id = ctx.run_id,
                request_id = %request.request_id,
                "ACP permission has no eligible operator/options; rejected automatically"
            );
            return outcome;
        }

        let key = InteractionKey::for_ctx(ctx, &request.request_id);
        let (tx, mut rx) = oneshot::channel();
        {
            let mut pending = lock(&self.pending);
            if self.run_is_cancelled(&ctx.scope, ctx.run_id) {
                return RequestPermissionOutcome::Cancelled;
            }
            pending.insert(
                key.clone(),
                PendingPermission {
                    ctx: ctx.clone(),
                    request: request.clone(),
                    state: InteractionState::Pending,
                    waiter: Some(tx),
                    card_message_id: None,
                    resolved_at: None,
                    resolved_summary: None,
                    card_lock: Arc::new(tokio::sync::Mutex::new(())),
                },
            );
        }

        let card_value = match Card::from_value(self.permission_card(ctx, &request)) {
            Ok(card) => card,
            Err(err) => {
                tracing::warn!(error = %err, "cannot build ACP permission card");
                return self
                    .finish_unshown_failure(&key, "cannot build approval card")
                    .await;
            }
        };
        let sent = reply::send_card(
            &*self.transport,
            &ctx.scope,
            &ctx.chat_id,
            ctx.source_message_id.as_deref(),
            &card_value,
        )
        .await;
        let message_id = match sent {
            Ok(message_id) => message_id.0,
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    scope = %ctx.scope,
                    request_id = %request.request_id,
                    "cannot send ACP permission card"
                );
                return self
                    .finish_unshown_failure(&key, "cannot send approval card")
                    .await;
            }
        };
        let (late_status, card_lock) = {
            let mut pending = lock(&self.pending);
            match pending.get_mut(&key) {
                Some(entry) if entry.state == InteractionState::Pending => {
                    entry.card_message_id = Some(message_id.clone());
                    (None, None)
                }
                Some(entry) => (
                    Some(
                        entry
                            .resolved_summary
                            .clone()
                            .unwrap_or_else(|| "⏹ 已失效".to_string()),
                    ),
                    Some(Arc::clone(&entry.card_lock)),
                ),
                None => (Some("⏹ 已失效".to_string()), None),
            }
        };
        if let Some(status) = late_status {
            // Cleanup won the race while the card was being posted; the
            // message id was not known then, so invalidate the delivered card
            // after any in-flight card update for this interaction.
            let _card_guard = match card_lock {
                Some(card_lock) => Some(card_lock.lock_owned().await),
                None => None,
            };
            self.update_permission_card(
                Some(&message_id),
                &request.tool_call,
                Some("系统"),
                &status,
            )
            .await;
        }

        let sleep = tokio::time::sleep(self.timeout);
        tokio::pin!(sleep);
        tokio::select! {
            response = &mut rx => match response {
                Ok(outcome) => outcome,
                Err(_) => RequestPermissionOutcome::Cancelled,
            },
            _ = &mut sleep => {
                match self.begin_resolution(&key) {
                    Ok(parts) => {
                        let outcome = auto_reject_outcome(&parts.request.options);
                        let status = if matches!(outcome, RequestPermissionOutcome::Selected(_)) {
                            "⌛ 超时自动拒绝"
                        } else {
                            "⌛ 超时已取消"
                        };
                        self.complete_resolution(parts, outcome.clone(), None, status, None).await;
                        outcome
                    }
                    Err(_) => match rx.await {
                        Ok(outcome) => outcome,
                        Err(_) => RequestPermissionOutcome::Cancelled,
                    },
                }
            }
        }
    }

    async fn finish_unshown_failure(
        &self,
        key: &InteractionKey,
        reason: &str,
    ) -> PermissionOutcome {
        match self.begin_resolution(key) {
            Ok(parts) => {
                let outcome = auto_reject_outcome(&parts.request.options);
                self.complete_resolution(parts, outcome.clone(), None, reason, None)
                    .await;
                outcome
            }
            Err(_) => RequestPermissionOutcome::Cancelled,
        }
    }

    fn permission_card(
        &self,
        ctx: &AcpRunContext,
        request: &PermissionRequest,
    ) -> serde_json::Value {
        let tool_call = &request.tool_call;
        let options: Vec<AcpPermissionCardOption> = request
            .options
            .iter()
            .enumerate()
            .map(|(option_index, option)| {
                let action = acp_permission_action(
                    ctx.run_id,
                    &request.request_id,
                    option_index,
                    &ctx.operator,
                );
                let token = self.tokens.sign(&ctx.scope, &action);
                AcpPermissionCardOption {
                    option_index,
                    name: option.name.clone(),
                    kind: option.kind,
                    action,
                    token,
                }
            })
            .collect();
        let timeout_minutes = self.timeout.as_secs().div_ceil(60).max(1);
        let context = format!("{} · {}", ctx.agent_name, ctx.cwd.display());
        let preview = permission_preview(tool_call);
        let kind = tool_kind_label(request.tool_call.fields.kind);
        acp_permission_card(&AcpPermissionCardInput {
            scope: &ctx.scope,
            operator: &ctx.operator,
            run_id: ctx.run_id,
            request_id: &request.request_id,
            tool_title: &tool_call_title(tool_call),
            tool_kind: Some(kind),
            preview: &preview,
            context: Some(&context),
            options: &options,
            timeout_minutes,
        })
    }

    /// Handle one elicitation form request for an interactive IM run.
    ///
    /// Unsupported schemas and runs without an operator cancel immediately
    /// without sending a card. Supported forms render a signed CardKit form
    /// card and wait for submit/decline/cancel, timeout, or run cleanup.
    pub async fn handle_elicitation_request(
        &self,
        ctx: &AcpRunContext,
        request: ElicitationRequest,
    ) -> ElicitationOutcome {
        let form = match request.parse_form() {
            Ok(form) => form,
            Err(err) => {
                tracing::info!(
                    scope = %ctx.scope,
                    run_id = ctx.run_id,
                    session_id = %request.session_id,
                    request_id = %request.request_id,
                    reason = %err,
                    metric = "acp_elicitation_cancel",
                    "ACP elicitation cancelled without card: unsupported schema"
                );
                return ElicitationAction::Cancel;
            }
        };
        if ctx.operator.trim().is_empty() {
            tracing::warn!(
                scope = %ctx.scope,
                run_id = ctx.run_id,
                session_id = %request.session_id,
                request_id = %request.request_id,
                metric = "acp_elicitation_cancel",
                reason = "no_operator",
                "ACP elicitation has no eligible operator; cancelled automatically"
            );
            return ElicitationAction::Cancel;
        }

        let key = InteractionKey::for_ctx(ctx, &request.request_id);
        let (tx, mut rx) = oneshot::channel();
        {
            let mut pending = lock(&self.pending_elicitations);
            if self.run_is_cancelled(&ctx.scope, ctx.run_id) {
                return ElicitationAction::Cancel;
            }
            pending.insert(
                key.clone(),
                PendingElicitation {
                    ctx: ctx.clone(),
                    request: request.clone(),
                    form: form.clone(),
                    state: InteractionState::Pending,
                    waiter: Some(tx),
                    card_message_id: None,
                    resolved_at: None,
                    resolved_summary: None,
                    card_lock: Arc::new(tokio::sync::Mutex::new(())),
                },
            );
        }

        let card_value = match Card::from_value(self.elicitation_card(ctx, &request, &form, None)) {
            Ok(card) => card,
            Err(err) => {
                tracing::warn!(error = %err, "cannot build ACP elicitation card");
                return self
                    .finish_unshown_elicitation_failure(&key, "cannot build elicitation card")
                    .await;
            }
        };
        let sent = reply::send_card(
            &*self.transport,
            &ctx.scope,
            &ctx.chat_id,
            ctx.source_message_id.as_deref(),
            &card_value,
        )
        .await;
        let message_id = match sent {
            Ok(message_id) => message_id.0,
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    scope = %ctx.scope,
                    request_id = %request.request_id,
                    "cannot send ACP elicitation card"
                );
                return self
                    .finish_unshown_elicitation_failure(&key, "cannot send elicitation card")
                    .await;
            }
        };
        let (late_status, card_lock) = {
            let mut pending = lock(&self.pending_elicitations);
            match pending.get_mut(&key) {
                Some(entry) if entry.state == InteractionState::Pending => {
                    entry.card_message_id = Some(message_id.clone());
                    (None, None)
                }
                Some(entry) => (
                    Some(
                        entry
                            .resolved_summary
                            .clone()
                            .unwrap_or_else(|| "⏹ 已失效".to_string()),
                    ),
                    Some(Arc::clone(&entry.card_lock)),
                ),
                None => (Some("⏹ 已失效".to_string()), None),
            }
        };
        if let Some(status) = late_status {
            let _card_guard = match card_lock {
                Some(card_lock) => Some(card_lock.lock_owned().await),
                None => None,
            };
            self.update_elicitation_card(
                Some(&message_id),
                &request.message,
                Some("系统"),
                &status,
            )
            .await;
        }

        let sleep = tokio::time::sleep(self.timeout);
        tokio::pin!(sleep);
        tokio::select! {
            response = &mut rx => match response {
                Ok(outcome) => outcome,
                Err(_) => ElicitationAction::Cancel,
            },
            _ = &mut sleep => {
                match self.begin_elicitation_resolution(&key) {
                    Ok(parts) => {
                        self.complete_elicitation_resolution(
                            parts,
                            ElicitationAction::Cancel,
                            None,
                            "⌛ 超时已取消",
                            None,
                        )
                        .await;
                        ElicitationAction::Cancel
                    }
                    Err(_) => match rx.await {
                        Ok(outcome) => outcome,
                        Err(_) => ElicitationAction::Cancel,
                    },
                }
            }
        }
    }

    async fn finish_unshown_elicitation_failure(
        &self,
        key: &InteractionKey,
        reason: &str,
    ) -> ElicitationOutcome {
        match self.begin_elicitation_resolution(key) {
            Ok(parts) => {
                self.complete_elicitation_resolution(
                    parts,
                    ElicitationAction::Cancel,
                    None,
                    reason,
                    None,
                )
                .await;
                ElicitationAction::Cancel
            }
            Err(_) => ElicitationAction::Cancel,
        }
    }

    fn elicitation_card(
        &self,
        ctx: &AcpRunContext,
        request: &ElicitationRequest,
        form: &ElicitationForm,
        error: Option<&str>,
    ) -> serde_json::Value {
        let submit_action = acp_elicitation_action(
            ACP_ELICITATION_SUBMIT,
            ctx.run_id,
            &request.request_id,
            &ctx.operator,
        );
        let submit_token = self.tokens.sign(&ctx.scope, &submit_action);
        let decline_action = acp_elicitation_action(
            ACP_ELICITATION_DECLINE,
            ctx.run_id,
            &request.request_id,
            &ctx.operator,
        );
        let decline_token = self.tokens.sign(&ctx.scope, &decline_action);
        let cancel_action = acp_elicitation_action(
            ACP_ELICITATION_CANCEL,
            ctx.run_id,
            &request.request_id,
            &ctx.operator,
        );
        let cancel_token = self.tokens.sign(&ctx.scope, &cancel_action);
        let timeout_minutes = self.timeout.as_secs().div_ceil(60).max(1);
        let context = match request
            .tool_call_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
        {
            Some(tool_call_id) => format!(
                "{} · {} · 工具调用 {}",
                ctx.agent_name,
                ctx.cwd.display(),
                tool_call_id
            ),
            None => format!("{} · {}", ctx.agent_name, ctx.cwd.display()),
        };
        acp_elicitation_card(&AcpElicitationCardInput {
            scope: &ctx.scope,
            operator: &ctx.operator,
            run_id: ctx.run_id,
            request_id: &request.request_id,
            message: &request.message,
            context: Some(&context),
            form,
            submit_action: &submit_action,
            submit_token: &submit_token,
            decline_action: &decline_action,
            decline_token: &decline_token,
            cancel_action: &cancel_action,
            cancel_token: &cancel_token,
            timeout_minutes,
            error,
        })
    }

    fn begin_elicitation_resolution(
        &self,
        key: &InteractionKey,
    ) -> Result<ElicitationResolutionParts, BeginError> {
        let mut pending = lock(&self.pending_elicitations);
        let entry = pending.get_mut(key).ok_or(BeginError::Missing)?;
        if entry.state != InteractionState::Pending {
            return Err(BeginError::NotPending);
        }
        entry.state = InteractionState::Resolving;
        Ok(ElicitationResolutionParts {
            key: key.clone(),
            ctx: entry.ctx.clone(),
            request: entry.request.clone(),
            card_message_id: entry.card_message_id.clone(),
            waiter: entry.waiter.take(),
            card_lock: Arc::clone(&entry.card_lock),
        })
    }

    async fn update_elicitation_card(
        &self,
        message_id: Option<&str>,
        message: &str,
        operator: Option<&str>,
        status: &str,
    ) {
        let Some(message_id) = message_id.filter(|id| !id.is_empty()) else {
            return;
        };
        let actor = operator.unwrap_or("系统");
        let result_status = format!("{status}\n操作人：{actor}\n时间：{}", local_time_string());
        let card = acp_elicitation_decided_card(message, &result_status);
        match Card::from_value(card) {
            Ok(card) => {
                if let Err(err) = self.transport.update_card_message(message_id, &card).await {
                    tracing::warn!(
                        error = %err,
                        message_id,
                        "cannot update decided ACP elicitation card"
                    );
                }
            }
            Err(err) => {
                tracing::warn!(error = %err, "invalid ACP elicitation result card");
            }
        }
    }

    async fn complete_elicitation_resolution(
        &self,
        parts: ElicitationResolutionParts,
        outcome: ElicitationOutcome,
        operator: Option<&str>,
        status: &str,
        fallback_message_id: Option<&str>,
    ) {
        let actor = operator.unwrap_or("系统");
        if let Some(waiter) = parts.waiter {
            let _ = waiter.send(outcome);
        }
        let _card_guard = parts.card_lock.lock().await;
        self.update_elicitation_card(
            parts.card_message_id.as_deref().or(fallback_message_id),
            &parts.request.message,
            operator,
            status,
        )
        .await;
        {
            let mut pending = lock(&self.pending_elicitations);
            if let Some(entry) = pending.get_mut(&parts.key) {
                entry.state = InteractionState::Resolved;
                entry.resolved_at = Some(SystemTime::now());
                entry.resolved_summary = Some(status.to_string());
            }
            prune_elicitation_tombstones(&mut pending, &parts.key);
        }
        tracing::info!(
            scope = %parts.ctx.scope,
            run_id = parts.ctx.run_id,
            session_id = %parts.request.session_id,
            request_id = %parts.request.request_id,
            operator = actor,
            status,
            "ACP elicitation resolved"
        );
    }

    async fn update_elicitation_error_card(
        &self,
        key: &InteractionKey,
        feedback: &str,
        fallback_message_id: Option<&str>,
    ) {
        let card_lock = {
            let pending = lock(&self.pending_elicitations);
            pending
                .get(key)
                .filter(|entry| entry.state == InteractionState::Pending)
                .map(|entry| Arc::clone(&entry.card_lock))
        };
        let Some(card_lock) = card_lock else {
            return;
        };
        let _card_guard = card_lock.lock().await;
        // Re-check under the per-interaction card lock: a submit/cancel/timeout
        // may have resolved the request while we waited, and its terminal card
        // must win over this validation-error card.
        let snapshot = {
            let pending = lock(&self.pending_elicitations);
            pending
                .get(key)
                .filter(|entry| entry.state == InteractionState::Pending)
                .map(|entry| {
                    (
                        entry.ctx.clone(),
                        entry.request.clone(),
                        entry.form.clone(),
                        entry.card_message_id.clone(),
                    )
                })
        };
        let Some((ctx, request, form, card_message_id)) = snapshot else {
            return;
        };
        let message_id = card_message_id
            .as_deref()
            .or(fallback_message_id)
            .filter(|id| !id.is_empty());
        let Some(message_id) = message_id else {
            return;
        };
        let card = self.elicitation_card(&ctx, &request, &form, Some(feedback));
        match Card::from_value(card) {
            Ok(card) => {
                if let Err(err) = self.transport.update_card_message(message_id, &card).await {
                    tracing::warn!(
                        error = %err,
                        message_id,
                        request_id = %request.request_id,
                        "cannot update ACP elicitation card with validation feedback"
                    );
                }
            }
            Err(err) => {
                tracing::warn!(error = %err, "invalid ACP elicitation error card");
            }
        }
    }

    fn begin_resolution(&self, key: &InteractionKey) -> Result<ResolutionParts, BeginError> {
        let mut pending = lock(&self.pending);
        let entry = pending.get_mut(key).ok_or(BeginError::Missing)?;
        if entry.state != InteractionState::Pending {
            return Err(BeginError::NotPending);
        }
        entry.state = InteractionState::Resolving;
        Ok(ResolutionParts {
            key: key.clone(),
            ctx: entry.ctx.clone(),
            request: entry.request.clone(),
            card_message_id: entry.card_message_id.clone(),
            waiter: entry.waiter.take(),
            card_lock: Arc::clone(&entry.card_lock),
        })
    }

    async fn update_permission_card(
        &self,
        message_id: Option<&str>,
        tool_call: &ToolCallUpdate,
        operator: Option<&str>,
        status: &str,
    ) {
        let Some(message_id) = message_id.filter(|id| !id.is_empty()) else {
            return;
        };
        let actor = operator.unwrap_or("系统");
        let result_status = format!("{status}\n操作人：{actor}\n时间：{}", local_time_string());
        let card = acp_permission_decided_card(&tool_call_title(tool_call), &result_status);
        match Card::from_value(card) {
            Ok(card) => {
                if let Err(err) = self.transport.update_card_message(message_id, &card).await {
                    tracing::warn!(
                        error = %err,
                        message_id,
                        "cannot update decided ACP permission card"
                    );
                }
            }
            Err(err) => {
                tracing::warn!(error = %err, "invalid ACP permission result card");
            }
        }
    }

    async fn complete_resolution(
        &self,
        parts: ResolutionParts,
        outcome: PermissionOutcome,
        operator: Option<&str>,
        status: &str,
        fallback_message_id: Option<&str>,
    ) {
        let actor = operator.unwrap_or("系统");
        if let Some(waiter) = parts.waiter {
            let _ = waiter.send(outcome);
        }
        let _card_guard = parts.card_lock.lock().await;
        self.update_permission_card(
            parts.card_message_id.as_deref().or(fallback_message_id),
            &parts.request.tool_call,
            operator,
            status,
        )
        .await;
        {
            let mut pending = lock(&self.pending);
            if let Some(entry) = pending.get_mut(&parts.key) {
                entry.state = InteractionState::Resolved;
                entry.resolved_at = Some(SystemTime::now());
                entry.resolved_summary = Some(status.to_string());
            }
            prune_tombstones(&mut pending, &parts.key);
        }
        tracing::info!(
            scope = %parts.ctx.scope,
            run_id = parts.ctx.run_id,
            session_id = %parts.request.session_id,
            request_id = %parts.request.request_id,
            operator = actor,
            status,
            "ACP permission resolved"
        );
    }

    /// Resolve one signed card callback. Returns the toast/status shown to the
    /// clicker; a rejected or duplicate click never resolves the pending entry.
    pub async fn resolve_permission_callback(
        &self,
        action_name: &str,
        value: &serde_json::Map<String, serde_json::Value>,
        card_context: Option<&CardActionContext>,
        clicker: &str,
        admin_checker: &dyn AcpAdminChecker,
    ) -> Option<String> {
        const INVALID: &str = "操作已失效，请重新发起。";
        let Some(scope) = value.get("scope").and_then(serde_json::Value::as_str) else {
            return Some(INVALID.to_string());
        };
        let Some(operator) = value.get("operator").and_then(serde_json::Value::as_str) else {
            return Some(INVALID.to_string());
        };
        let Some(run_id) = value.get("run_id").and_then(serde_json::Value::as_u64) else {
            return Some(INVALID.to_string());
        };
        let Some(request_id) = value.get("request_id").and_then(serde_json::Value::as_str) else {
            return Some(INVALID.to_string());
        };
        let Some(option_index) = value
            .get("option_index")
            .and_then(serde_json::Value::as_u64)
            .and_then(|index| usize::try_from(index).ok())
        else {
            return Some(INVALID.to_string());
        };
        let token = value
            .get("token")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        if scope.is_empty() || operator.is_empty() || request_id.is_empty() {
            return Some(INVALID.to_string());
        }
        if !self.tokens.verify(scope, action_name, token) {
            tracing::warn!(
                scope,
                action_name,
                "rejected ACP permission click with bad token"
            );
            return Some(INVALID.to_string());
        }
        if action_name != acp_permission_action(run_id, request_id, option_index, operator) {
            tracing::warn!(
                scope,
                action_name,
                "rejected ACP permission click whose action fields changed"
            );
            return Some(INVALID.to_string());
        }
        let key = InteractionKey {
            scope: scope.to_string(),
            run_id,
            request_id: request_id.to_string(),
        };
        let (state, pending_operator, pending_chat, option_count) = {
            let pending = lock(&self.pending);
            match pending.get(&key) {
                Some(entry) => (
                    entry.state,
                    entry.ctx.operator.clone(),
                    entry.ctx.chat_id.clone(),
                    entry.request.options.len(),
                ),
                None => return Some("该授权请求已失效。".to_string()),
            }
        };
        if pending_operator != operator || option_index >= option_count {
            tracing::warn!(
                scope,
                request_id,
                option_index,
                "rejected ACP permission click with mismatched operator/option index"
            );
            return Some(INVALID.to_string());
        }
        let clicked_chat = card_context
            .and_then(|context| context.open_chat_id.as_deref())
            .unwrap_or_default();
        if clicked_chat.is_empty()
            || clicked_chat != pending_chat
            || !scope_belongs_to_chat(scope, clicked_chat)
        {
            tracing::warn!(
                scope,
                clicked_chat,
                expected_chat = %pending_chat,
                "rejected ACP permission callback from another chat"
            );
            return Some(INVALID.to_string());
        }
        if state != InteractionState::Pending {
            return Some("该授权请求已处理。".to_string());
        }
        if clicker != pending_operator
            && (clicker.is_empty() || !admin_checker.is_admin(clicker).await)
        {
            tracing::info!(
                scope,
                clicker,
                operator = %pending_operator,
                "ACP permission click denied for non-initiator non-admin"
            );
            return Some("只有发起本次任务的人或管理员可以处理授权。".to_string());
        }
        let parts = match self.begin_resolution(&key) {
            Ok(parts) => parts,
            Err(BeginError::Missing) => return Some("该授权请求已失效。".to_string()),
            Err(BeginError::NotPending) => return Some("该授权请求已处理。".to_string()),
        };
        let option = &parts.request.options[option_index];
        let outcome = RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
            option.option_id.clone(),
        ));
        let status = option_click_status(option);
        let fallback_message = card_context
            .and_then(|context| context.open_message_id.as_deref())
            .map(str::to_string);
        self.complete_resolution(
            parts,
            outcome,
            Some(clicker),
            &status,
            fallback_message.as_deref(),
        )
        .await;
        Some("已处理。".to_string())
    }

    /// Resolve one signed elicitation form callback. Returns the toast/status
    /// shown to the clicker. A rejected, unauthorized, duplicate, or invalid
    /// submission never sends a second response; validation errors update the
    /// card with field feedback and keep the pending request alive.
    pub async fn resolve_elicitation_callback(
        &self,
        action_name: &str,
        value: &serde_json::Map<String, serde_json::Value>,
        form_value: Option<&serde_json::Value>,
        card_context: Option<&CardActionContext>,
        clicker: &str,
        admin_checker: &dyn AcpAdminChecker,
    ) -> Option<String> {
        const INVALID: &str = "操作已失效，请重新发起。";
        let Some(scope) = value.get("scope").and_then(serde_json::Value::as_str) else {
            return Some(INVALID.to_string());
        };
        let Some(operator) = value.get("operator").and_then(serde_json::Value::as_str) else {
            return Some(INVALID.to_string());
        };
        let Some(run_id) = value.get("run_id").and_then(serde_json::Value::as_u64) else {
            return Some(INVALID.to_string());
        };
        let Some(request_id) = value.get("request_id").and_then(serde_json::Value::as_str) else {
            return Some(INVALID.to_string());
        };
        let action_type = value
            .get("action_type")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        let token = value
            .get("token")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        if scope.is_empty()
            || operator.is_empty()
            || request_id.is_empty()
            || action_type.is_empty()
        {
            return Some(INVALID.to_string());
        }
        if !self.tokens.verify(scope, action_name, token) {
            tracing::warn!(
                scope,
                action_name,
                "rejected ACP elicitation click with bad token"
            );
            return Some(INVALID.to_string());
        }
        if !matches!(
            action_type,
            ACP_ELICITATION_SUBMIT | ACP_ELICITATION_DECLINE | ACP_ELICITATION_CANCEL
        ) || action_name != acp_elicitation_action(action_type, run_id, request_id, operator)
        {
            tracing::warn!(
                scope,
                action_name,
                action_type,
                "rejected ACP elicitation click whose action fields changed"
            );
            return Some(INVALID.to_string());
        }
        let key = InteractionKey {
            scope: scope.to_string(),
            run_id,
            request_id: request_id.to_string(),
        };
        let (state, pending_operator, pending_chat, form) = {
            let pending = lock(&self.pending_elicitations);
            match pending.get(&key) {
                Some(entry) => (
                    entry.state,
                    entry.ctx.operator.clone(),
                    entry.ctx.chat_id.clone(),
                    entry.form.clone(),
                ),
                None => return Some("该表单请求已失效。".to_string()),
            }
        };
        if pending_operator != operator {
            tracing::warn!(
                scope,
                request_id,
                "rejected ACP elicitation click with mismatched operator"
            );
            return Some(INVALID.to_string());
        }
        let clicked_chat = card_context
            .and_then(|context| context.open_chat_id.as_deref())
            .unwrap_or_default();
        if clicked_chat.is_empty()
            || clicked_chat != pending_chat
            || !scope_belongs_to_chat(scope, clicked_chat)
        {
            tracing::warn!(
                scope,
                clicked_chat,
                expected_chat = %pending_chat,
                "rejected ACP elicitation callback from another chat"
            );
            return Some(INVALID.to_string());
        }
        if state != InteractionState::Pending {
            return Some("该表单请求已处理。".to_string());
        }
        if clicker != pending_operator
            && (clicker.is_empty() || !admin_checker.is_admin(clicker).await)
        {
            tracing::info!(
                scope,
                clicker,
                operator = %pending_operator,
                "ACP elicitation click denied for non-initiator non-admin"
            );
            return Some("只有发起本次任务的人或管理员可以处理表单。".to_string());
        }
        let fallback_message = card_context
            .and_then(|context| context.open_message_id.as_deref())
            .map(str::to_string);
        match action_type {
            ACP_ELICITATION_SUBMIT => {
                let submitted = normalize_elicitation_submission(&form, form_value);
                let accepted = match validate_elicitation(&form, &submitted) {
                    Ok(value) => value,
                    Err(errors) => {
                        let feedback = format_elicitation_errors(&form, &errors);
                        tracing::info!(
                            scope,
                            request_id,
                            error_count = errors.len(),
                            "ACP elicitation submission failed validation; keeping form pending"
                        );
                        self.update_elicitation_error_card(
                            &key,
                            &feedback,
                            fallback_message.as_deref(),
                        )
                        .await;
                        return Some(format!("提交校验失败：{feedback}"));
                    }
                };
                let Ok(content) = elicitation_content_from_value(&form, accepted) else {
                    return Some(INVALID.to_string());
                };
                let parts = match self.begin_elicitation_resolution(&key) {
                    Ok(parts) => parts,
                    Err(BeginError::Missing) => return Some("该表单请求已失效。".to_string()),
                    Err(BeginError::NotPending) => return Some("该表单请求已处理。".to_string()),
                };
                let outcome =
                    ElicitationAction::Accept(ElicitationAcceptAction::new().content(content));
                self.complete_elicitation_resolution(
                    parts,
                    outcome,
                    Some(clicker),
                    "✅ 已提交",
                    fallback_message.as_deref(),
                )
                .await;
                Some("已提交。".to_string())
            }
            ACP_ELICITATION_DECLINE | ACP_ELICITATION_CANCEL => {
                let parts = match self.begin_elicitation_resolution(&key) {
                    Ok(parts) => parts,
                    Err(BeginError::Missing) => return Some("该表单请求已失效。".to_string()),
                    Err(BeginError::NotPending) => return Some("该表单请求已处理。".to_string()),
                };
                let (outcome, status, toast) = if action_type == ACP_ELICITATION_DECLINE {
                    (ElicitationAction::Decline, "⛔ 已拒绝", "已拒绝。")
                } else {
                    (ElicitationAction::Cancel, "⏹ 已取消", "已取消。")
                };
                self.complete_elicitation_resolution(
                    parts,
                    outcome,
                    Some(clicker),
                    status,
                    fallback_message.as_deref(),
                )
                .await;
                Some(toast.to_string())
            }
            _ => Some(INVALID.to_string()),
        }
    }

    /// Cancel every pending interaction belonging to one run.
    pub async fn cancel_run(&self, ctx: &AcpRunContext) {
        self.mark_run_cancelled(&ctx.scope, ctx.run_id);
        let keys: Vec<InteractionKey> = {
            let pending = lock(&self.pending);
            pending
                .iter()
                .filter(|(_, entry)| {
                    entry.ctx.scope == ctx.scope
                        && entry.ctx.run_id == ctx.run_id
                        && entry.state == InteractionState::Pending
                })
                .map(|(key, _)| key.clone())
                .collect()
        };
        for key in keys {
            if let Ok(parts) = self.begin_resolution(&key) {
                self.complete_resolution(
                    parts,
                    RequestPermissionOutcome::Cancelled,
                    None,
                    "⏹ 已失效",
                    None,
                )
                .await;
            }
        }
        let elicit_keys: Vec<InteractionKey> = {
            let pending = lock(&self.pending_elicitations);
            pending
                .iter()
                .filter(|(_, entry)| {
                    entry.ctx.scope == ctx.scope
                        && entry.ctx.run_id == ctx.run_id
                        && entry.state == InteractionState::Pending
                })
                .map(|(key, _)| key.clone())
                .collect()
        };
        for key in elicit_keys {
            if let Ok(parts) = self.begin_elicitation_resolution(&key) {
                self.complete_elicitation_resolution(
                    parts,
                    ElicitationAction::Cancel,
                    None,
                    "⏹ 已失效",
                    None,
                )
                .await;
            }
        }
    }

    /// Cancel every pending interaction (shutdown path).
    pub async fn cancel_all(&self) {
        let keys: Vec<InteractionKey> = {
            let pending = lock(&self.pending);
            pending
                .iter()
                .filter(|(_, entry)| entry.state == InteractionState::Pending)
                .map(|(key, _)| key.clone())
                .collect()
        };
        for key in keys {
            if let Ok(parts) = self.begin_resolution(&key) {
                self.complete_resolution(
                    parts,
                    RequestPermissionOutcome::Cancelled,
                    None,
                    "⏹ 已失效",
                    None,
                )
                .await;
            }
        }
        let elicit_keys: Vec<InteractionKey> = {
            let pending = lock(&self.pending_elicitations);
            pending
                .iter()
                .filter(|(_, entry)| entry.state == InteractionState::Pending)
                .map(|(key, _)| key.clone())
                .collect()
        };
        for key in elicit_keys {
            if let Ok(parts) = self.begin_elicitation_resolution(&key) {
                self.complete_elicitation_resolution(
                    parts,
                    ElicitationAction::Cancel,
                    None,
                    "⏹ 已失效",
                    None,
                )
                .await;
            }
        }
    }

    /// Number of currently pending requests (diagnostics/tests).
    pub fn pending_count(&self) -> usize {
        lock(&self.pending)
            .values()
            .filter(|entry| entry.state != InteractionState::Resolved)
            .count()
            + lock(&self.pending_elicitations)
                .values()
                .filter(|entry| entry.state != InteractionState::Resolved)
                .count()
    }

    /// Current state for a request key, if known (tests/diagnostics).
    pub fn interaction_state(
        &self,
        scope: &str,
        run_id: u64,
        request_id: &str,
    ) -> Option<InteractionState> {
        let key = InteractionKey {
            scope: scope.to_string(),
            run_id,
            request_id: request_id.to_string(),
        };
        if let Some(state) = lock(&self.pending).get(&key).map(|entry| entry.state) {
            return Some(state);
        }
        lock(&self.pending_elicitations)
            .get(&key)
            .map(|entry| entry.state)
    }
}

fn prune_elicitation_tombstones(
    pending: &mut HashMap<InteractionKey, PendingElicitation>,
    keep: &InteractionKey,
) {
    if pending.len() <= MAX_RESOLVED_TOMBSTONES {
        return;
    }
    let excess = pending.len().saturating_sub(MAX_RESOLVED_TOMBSTONES);
    let mut resolved: Vec<(Option<SystemTime>, InteractionKey)> = pending
        .iter()
        .filter(|(key, entry)| *key != keep && entry.state == InteractionState::Resolved)
        .map(|(key, entry)| (entry.resolved_at, key.clone()))
        .collect();
    resolved.sort_by_key(|(resolved_at, _)| *resolved_at);
    for (_, key) in resolved.into_iter().take(excess) {
        pending.remove(&key);
    }
}

/// Normalize Feishu CardKit form values (inputs are strings) into the JSON
/// scalar types expected by the schema validator, and drop empty optional
/// inputs so omitted optional fields stay omitted.
fn normalize_elicitation_submission(
    form: &ElicitationForm,
    raw: Option<&serde_json::Value>,
) -> serde_json::Value {
    let mut object = match raw {
        None | Some(serde_json::Value::Null) => serde_json::Map::new(),
        Some(serde_json::Value::Object(map)) => map.clone(),
        Some(other) => return other.clone(),
    };
    for field in &form.fields {
        let Some(value) = object.get(&field.key).cloned() else {
            continue;
        };
        match &field.kind {
            FormFieldKind::String { .. } => {
                if let serde_json::Value::String(text) = &value
                    && text.is_empty()
                {
                    object.remove(&field.key);
                }
            }
            FormFieldKind::Boolean => {
                if let serde_json::Value::String(text) = &value {
                    let trimmed = text.trim();
                    if trimmed.is_empty() {
                        object.remove(&field.key);
                    } else if trimmed.eq_ignore_ascii_case("true") {
                        object.insert(field.key.clone(), serde_json::Value::Bool(true));
                    } else if trimmed.eq_ignore_ascii_case("false") {
                        object.insert(field.key.clone(), serde_json::Value::Bool(false));
                    }
                }
            }
            FormFieldKind::Integer { .. } => {
                if let serde_json::Value::String(text) = &value {
                    let trimmed = text.trim();
                    if trimmed.is_empty() {
                        object.remove(&field.key);
                    } else if let Ok(integer) = trimmed.parse::<i64>() {
                        object.insert(field.key.clone(), serde_json::json!(integer));
                    }
                    // Non-canonical integer text (e.g. "3.0", "1e2", or an
                    // out-of-range value) is left as text so validation
                    // reports an integer type error instead of converting to
                    // an approximate float.
                }
            }
            FormFieldKind::Number { .. } => {
                if let serde_json::Value::String(text) = &value {
                    let trimmed = text.trim();
                    if trimmed.is_empty() {
                        object.remove(&field.key);
                    } else if let Ok(number) = trimmed.parse::<f64>()
                        && number.is_finite()
                    {
                        object.insert(field.key.clone(), serde_json::json!(number));
                    }
                }
            }
            FormFieldKind::StringEnum { .. } | FormFieldKind::OneOf { .. } => {
                if let serde_json::Value::String(text) = &value
                    && text.trim().is_empty()
                {
                    object.remove(&field.key);
                }
            }
        }
    }
    serde_json::Value::Object(object)
}

fn format_elicitation_errors(form: &ElicitationForm, errors: &[FieldError]) -> String {
    errors
        .iter()
        .map(|error| {
            let label = if error.field.is_empty() {
                None
            } else if let Some(stem) = error.field.strip_suffix("_custom") {
                form.field(stem)
                    .and_then(|field| field.custom.as_ref())
                    .map(|custom| custom.title.clone().unwrap_or_else(|| error.field.clone()))
                    .or_else(|| {
                        form.field(stem)
                            .and_then(|field| field.title.clone())
                            .map(|title| format!("{title}（自定义）"))
                    })
                    .or_else(|| Some(error.field.clone()))
            } else {
                form.field(&error.field)
                    .and_then(|field| field.title.clone())
                    .or_else(|| Some(error.field.clone()))
            };
            match label {
                Some(label) if !label.trim().is_empty() => {
                    format!("{label}：{}", error.message)
                }
                _ => error.message.clone(),
            }
        })
        .collect::<Vec<_>>()
        .join("；")
}

fn elicitation_content_from_value(
    form: &ElicitationForm,
    value: serde_json::Value,
) -> Result<BTreeMap<String, ElicitationContentValue>, ()> {
    let serde_json::Value::Object(map) = value else {
        return Err(());
    };
    let mut content = BTreeMap::new();
    for (key, value) in map {
        let kind = form.field(&key).map(|field| &field.kind);
        let converted = match kind {
            Some(FormFieldKind::Integer { .. }) => {
                let serde_json::Value::Number(number) = value else {
                    return Err(());
                };
                ElicitationContentValue::Integer(number.as_i64().ok_or(())?)
            }
            Some(FormFieldKind::Number { .. }) => {
                let serde_json::Value::Number(number) = value else {
                    return Err(());
                };
                let float = number
                    .as_f64()
                    .filter(|value| value.is_finite())
                    .ok_or(())?;
                ElicitationContentValue::Number(float)
            }
            Some(FormFieldKind::String { .. })
            | Some(FormFieldKind::StringEnum { .. })
            | Some(FormFieldKind::OneOf { .. }) => {
                let serde_json::Value::String(text) = value else {
                    return Err(());
                };
                ElicitationContentValue::String(text)
            }
            Some(FormFieldKind::Boolean) => {
                let serde_json::Value::Bool(flag) = value else {
                    return Err(());
                };
                ElicitationContentValue::Boolean(flag)
            }
            None => match value {
                serde_json::Value::String(text) => ElicitationContentValue::String(text),
                serde_json::Value::Bool(flag) => ElicitationContentValue::Boolean(flag),
                serde_json::Value::Number(number) => {
                    if let Some(integer) = number.as_i64() {
                        ElicitationContentValue::Integer(integer)
                    } else if let Some(float) = number.as_f64() {
                        if !float.is_finite() {
                            return Err(());
                        }
                        ElicitationContentValue::Number(float)
                    } else {
                        return Err(());
                    }
                }
                serde_json::Value::Array(items) => {
                    let mut strings = Vec::with_capacity(items.len());
                    for item in items {
                        let serde_json::Value::String(text) = item else {
                            return Err(());
                        };
                        strings.push(text);
                    }
                    ElicitationContentValue::StringArray(strings)
                }
                _ => return Err(()),
            },
        };
        content.insert(key, converted);
    }
    Ok(content)
}

fn prune_tombstones(
    pending: &mut HashMap<InteractionKey, PendingPermission>,
    keep: &InteractionKey,
) {
    if pending.len() <= MAX_RESOLVED_TOMBSTONES {
        return;
    }
    let excess = pending.len().saturating_sub(MAX_RESOLVED_TOMBSTONES);
    let mut resolved: Vec<(Option<SystemTime>, InteractionKey)> = pending
        .iter()
        .filter(|(key, entry)| *key != keep && entry.state == InteractionState::Resolved)
        .map(|(key, entry)| (entry.resolved_at, key.clone()))
        .collect();
    resolved.sort_by_key(|(resolved_at, _)| *resolved_at);
    for (_, key) in resolved.into_iter().take(excess) {
        pending.remove(&key);
    }
}

#[async_trait]
impl AcpInteractionHandler for AcpInteractions {
    async fn request_permission(
        &self,
        ctx: &AcpRunContext,
        request: PermissionRequest,
    ) -> PermissionOutcome {
        self.handle_permission_request(ctx, request).await
    }

    async fn create_elicitation(
        &self,
        ctx: &AcpRunContext,
        request: ElicitationRequest,
    ) -> ElicitationOutcome {
        self.handle_elicitation_request(ctx, request).await
    }

    async fn cancel_run(&self, ctx: &AcpRunContext) {
        AcpInteractions::cancel_run(self, ctx).await;
    }
}

impl Drop for AcpInteractions {
    fn drop(&mut self) {
        let drained: Vec<(InteractionKey, PendingPermission)> = {
            let mut pending = lock(&self.pending);
            pending.drain().collect()
        };
        let runtime = tokio::runtime::Handle::try_current().ok();
        for (_key, mut entry) in drained {
            if entry.state == InteractionState::Resolved {
                continue;
            }
            if let Some(waiter) = entry.waiter.take() {
                let _ = waiter.send(RequestPermissionOutcome::Cancelled);
            }
            if let Some(message_id) = entry.card_message_id.take() {
                match runtime.as_ref() {
                    Some(runtime) => {
                        let transport = Arc::clone(&self.transport);
                        let title = tool_call_title(&entry.request.tool_call);
                        runtime.spawn(async move {
                            let status =
                                format!("⏹ 已失效\n操作人：系统\n时间：{}", local_time_string());
                            let value = acp_permission_decided_card(&title, &status);
                            if let Ok(card) = Card::from_value(value) {
                                let _ = transport.update_card_message(&message_id, &card).await;
                            }
                        });
                    }
                    None => {
                        tracing::warn!(
                            request_id = %entry.request.request_id,
                            "ACP interaction broker dropped without a runtime; cannot update pending card"
                        );
                    }
                }
            }
        }
        let drained_elicitations: Vec<(InteractionKey, PendingElicitation)> = {
            let mut pending = lock(&self.pending_elicitations);
            pending.drain().collect()
        };
        for (_key, mut entry) in drained_elicitations {
            if entry.state == InteractionState::Resolved {
                continue;
            }
            if let Some(waiter) = entry.waiter.take() {
                let _ = waiter.send(ElicitationAction::Cancel);
            }
            if let Some(message_id) = entry.card_message_id.take() {
                match runtime.as_ref() {
                    Some(runtime) => {
                        let transport = Arc::clone(&self.transport);
                        let message = entry.request.message.clone();
                        runtime.spawn(async move {
                            let status =
                                format!("⏹ 已失效\n操作人：系统\n时间：{}", local_time_string());
                            let value = acp_elicitation_decided_card(&message, &status);
                            if let Ok(card) = Card::from_value(value) {
                                let _ = transport.update_card_message(&message_id, &card).await;
                            }
                        });
                    }
                    None => {
                        tracing::warn!(
                            request_id = %entry.request.request_id,
                            "ACP interaction broker dropped without a runtime; cannot update pending elicitation card"
                        );
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
