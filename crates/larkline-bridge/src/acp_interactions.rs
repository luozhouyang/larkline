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
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, SystemTime};

use agent_client_protocol::v1::schema::{
    CreateElicitationRequest, ElicitationAcceptAction, ElicitationAction, ElicitationContentValue,
    ElicitationMode, ElicitationSchema, ElicitationScope, PermissionOption, PermissionOptionKind,
    RequestPermissionOutcome, RequestPermissionRequest, SelectedPermissionOutcome, ToolCallContent,
    ToolCallUpdate, ToolKind,
};
use async_trait::async_trait;
use lark_channel::Card;
use lark_channel::event::CardActionContext;
use larkline_agent::acp::schema::{
    ElicitationForm, FieldError, FormFieldKind, UnsupportedSchema, parse_elicitation_form,
    parse_elicitation_schema, validate_elicitation,
};
use tokio::sync::oneshot;

use crate::callback::CallbackTokens;
use crate::permissions::AccessMode;
use crate::render::{
    AcpElicitationCardInput, AcpPermissionCardInput, AcpPermissionCardOption, acp_elicitation_card,
    acp_elicitation_decided_card, acp_permission_card, acp_permission_decided_card,
    acp_permission_option_label,
};
use crate::reply;
use crate::transport::BridgeTransport;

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
/// Bound on the preview text assembled before the renderer applies its own
/// display truncation.
const PREVIEW_BUILD_MAX_CHARS: usize = 4_000;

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

/// Per-run interaction context supplied by the bridge for an IM run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpRunContext {
    pub scope: String,
    pub chat_id: String,
    pub source_message_id: Option<String>,
    /// Bridge run id (also bound into the approval card callback token).
    pub run_id: u64,
    /// Open id of the user who initiated the run (allowed to approve).
    pub operator: String,
    /// Effective agent display name shown on the card.
    pub agent_name: String,
    /// Workspace directory for policy path checks and card display.
    pub cwd: PathBuf,
    /// Whether replies for this run go to the source message's thread.
    pub reply_in_thread: bool,
    /// Effective access level for the run's permission policy.
    pub access: AccessMode,
}

/// One permission request delivered to an interaction handler.
///
/// This is the bridge-owned copy of the SDK `RequestPermissionRequest` plus a
/// stable bridge request id used for card callbacks and interaction events.
#[derive(Debug, Clone, PartialEq)]
pub struct PermissionRequest {
    pub request_id: String,
    pub session_id: String,
    pub tool_call: ToolCallUpdate,
    pub options: Vec<PermissionOption>,
}

impl PermissionRequest {
    /// Build the bridge request from an SDK permission request plus the
    /// adapter-generated request id.
    pub fn from_sdk(request_id: String, request: RequestPermissionRequest) -> Self {
        Self {
            request_id,
            session_id: request.session_id.0.to_string(),
            tool_call: request.tool_call,
            options: request.options,
        }
    }
}

/// Why an SDK elicitation request cannot be shown as a form card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElicitationRequestRejection {
    /// The request is URL mode or a future/unknown mode, not flat form mode.
    UnsupportedMode,
    /// The request-scope form has no session id and cannot be routed to a run.
    MissingSession,
}

impl ElicitationRequestRejection {
    pub fn reason(&self) -> &'static str {
        match self {
            Self::UnsupportedMode => "non_form",
            Self::MissingSession => "missing_session",
        }
    }
}

/// One elicitation request delivered to an interaction handler.
///
/// This is the bridge-owned copy of the SDK form-mode CreateElicitationRequest
/// plus a stable bridge request id used for card callbacks and interaction
/// events. Schema parsing/validation uses the SDK ElicitationSchema type.
#[derive(Debug, Clone, PartialEq)]
pub struct ElicitationRequest {
    pub request_id: String,
    pub session_id: String,
    pub tool_call_id: Option<String>,
    pub message: String,
    pub requested_schema: ElicitationSchema,
    /// Raw `requestedSchema` JSON captured before SDK typed deserialization,
    /// so unsupported keywords that the SDK's typed schema drops are still
    /// rejected instead of being silently interpreted as a simpler form.
    pub raw_requested_schema: Option<serde_json::Value>,
}

impl ElicitationRequest {
    /// Extract the form-mode fields from an SDK elicitation request.
    pub fn from_sdk(
        request_id: String,
        request: CreateElicitationRequest,
    ) -> Result<Self, ElicitationRequestRejection> {
        Self::from_sdk_with_raw_schema(request_id, request, None)
    }

    /// Same as [`Self::from_sdk`] while preserving the raw wire schema for
    /// strict keyword validation.
    pub fn from_sdk_with_raw_schema(
        request_id: String,
        request: CreateElicitationRequest,
        raw_requested_schema: Option<serde_json::Value>,
    ) -> Result<Self, ElicitationRequestRejection> {
        let CreateElicitationRequest { mode, message, .. } = request;
        let ElicitationMode::Form(form) = mode else {
            return Err(ElicitationRequestRejection::UnsupportedMode);
        };
        let (session_id, tool_call_id) = match form.scope {
            ElicitationScope::Session(scope) => (
                scope.session_id.0.to_string(),
                scope.tool_call_id.map(|id| id.0.to_string()),
            ),
            ElicitationScope::Request(_) => {
                return Err(ElicitationRequestRejection::MissingSession);
            }
            _ => return Err(ElicitationRequestRejection::MissingSession),
        };
        Ok(Self {
            request_id,
            session_id,
            tool_call_id,
            message,
            requested_schema: form.requested_schema,
            raw_requested_schema,
        })
    }

    /// Parse the form definition, preferring the raw wire schema when it was
    /// captured so SDK-dropped keywords cannot widen what we accept.
    pub fn parse_form(&self) -> Result<ElicitationForm, UnsupportedSchema> {
        match self.raw_requested_schema.as_ref() {
            Some(raw) => parse_elicitation_schema(raw),
            None => parse_elicitation_form(&self.requested_schema),
        }
    }
}

/// Alias matching the SDK's permission outcome type.
pub type PermissionOutcome = RequestPermissionOutcome;
/// Alias matching the SDK's elicitation action type.
pub type ElicitationOutcome = ElicitationAction;

/// Per-run handler interface implemented by the bridge broker.
///
/// The adapter only knows this trait; headless runs (comments/meetings) never
/// install a handler, so their permission requests are decided by pure policy.
#[async_trait]
pub trait AcpInteractionHandler: Send + Sync {
    async fn request_permission(
        &self,
        ctx: &AcpRunContext,
        request: PermissionRequest,
    ) -> PermissionOutcome;

    async fn create_elicitation(
        &self,
        _ctx: &AcpRunContext,
        _request: ElicitationRequest,
    ) -> ElicitationOutcome {
        ElicitationAction::Cancel
    }

    async fn cancel_run(&self, _ctx: &AcpRunContext);
}

/// Per-run interaction binding carried on `AgentRunRequest`.
#[derive(Clone)]
pub struct AcpRunInteraction {
    pub ctx: AcpRunContext,
    pub handler: Arc<dyn AcpInteractionHandler>,
}

impl fmt::Debug for AcpRunInteraction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AcpRunInteraction")
            .field("ctx", &self.ctx)
            .finish_non_exhaustive()
    }
}

/// Coarse tool category used by the permission policy matrix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolCategory {
    ReadOnly,
    Edit,
    Execute,
    Delete,
    Move,
    Unknown,
}

/// Pure policy decision before any card is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionPolicyDecision {
    /// Select the option at `option_index`.
    Selected {
        option_index: usize,
        kind: PermissionOptionKind,
        reason: &'static str,
    },
    /// Respond with `cancelled` (no suitable option exists).
    Cancelled { reason: &'static str },
    /// The request requires a human decision (headless turns this into reject).
    RequiresApproval { reason: &'static str },
}

impl PermissionPolicyDecision {
    /// Human-readable audit reason for logs and tests.
    pub fn reason(&self) -> &'static str {
        match self {
            Self::Selected { reason, .. }
            | Self::Cancelled { reason }
            | Self::RequiresApproval { reason } => reason,
        }
    }
}

/// Classify an ACP tool call from its kind hint.
pub fn classify_tool_call(tool_call: &ToolCallUpdate) -> ToolCategory {
    match tool_call.fields.kind {
        Some(ToolKind::Read | ToolKind::Search | ToolKind::Think | ToolKind::Fetch) => {
            ToolCategory::ReadOnly
        }
        Some(ToolKind::Edit) => ToolCategory::Edit,
        Some(ToolKind::Execute) => ToolCategory::Execute,
        Some(ToolKind::Delete) => ToolCategory::Delete,
        Some(ToolKind::Move) => ToolCategory::Move,
        Some(_) | None => ToolCategory::Unknown,
    }
}

/// Display label for a tool kind (card metadata and audit logs).
pub fn tool_kind_label(kind: Option<ToolKind>) -> &'static str {
    match kind {
        Some(ToolKind::Read) => "read",
        Some(ToolKind::Edit) => "edit",
        Some(ToolKind::Delete) => "delete",
        Some(ToolKind::Move) => "move",
        Some(ToolKind::Search) => "search",
        Some(ToolKind::Execute) => "execute",
        Some(ToolKind::Think) => "think",
        Some(ToolKind::Fetch) => "fetch",
        Some(ToolKind::SwitchMode) => "switch_mode",
        Some(_) | None => "other",
    }
}

/// Title shown on the card for a tool call.
pub fn tool_call_title(tool_call: &ToolCallUpdate) -> String {
    tool_call
        .fields
        .title
        .clone()
        .or_else(|| tool_call.fields.name.clone())
        .filter(|title| !title.trim().is_empty())
        .unwrap_or_else(|| tool_call.tool_call_id.0.to_string())
}

/// Pure permission policy: full / read-only / workspace, with `headless`
/// turning every human-required case into an automatic rejection.
pub fn select_permission_decision(
    access: AccessMode,
    cwd: &Path,
    tool_call: &ToolCallUpdate,
    options: &[PermissionOption],
    headless: bool,
) -> PermissionPolicyDecision {
    let category = classify_tool_call(tool_call);
    let base = match access {
        AccessMode::Full => select_allow_decision(options, "full: auto-allow"),
        AccessMode::ReadOnly => match category {
            ToolCategory::ReadOnly => select_allow_decision(options, "read-only: read/search tool"),
            ToolCategory::Edit => reject_decision(options, "read-only: edit is not allowed"),
            ToolCategory::Execute => reject_decision(options, "read-only: execute is not allowed"),
            ToolCategory::Delete => reject_decision(options, "read-only: delete is not allowed"),
            ToolCategory::Move => reject_decision(options, "read-only: move is not allowed"),
            ToolCategory::Unknown => reject_decision(options, "read-only: unknown tool"),
        },
        AccessMode::Workspace => match category {
            ToolCategory::ReadOnly => select_allow_decision(options, "workspace: read/search tool"),
            ToolCategory::Edit => {
                if edit_locations_within_workspace(cwd, tool_call) {
                    select_allow_decision(options, "workspace: edit inside cwd")
                } else {
                    PermissionPolicyDecision::RequiresApproval {
                        reason: "workspace: edit outside cwd or missing locations",
                    }
                }
            }
            ToolCategory::Execute => PermissionPolicyDecision::RequiresApproval {
                reason: "workspace: execute requires approval",
            },
            ToolCategory::Delete => PermissionPolicyDecision::RequiresApproval {
                reason: "workspace: delete requires approval",
            },
            ToolCategory::Move => PermissionPolicyDecision::RequiresApproval {
                reason: "workspace: move requires approval",
            },
            ToolCategory::Unknown => PermissionPolicyDecision::RequiresApproval {
                reason: "workspace: unknown tool requires approval",
            },
        },
    };

    if headless && let PermissionPolicyDecision::RequiresApproval { reason } = base {
        return match reject_decision(options, reason) {
            PermissionPolicyDecision::Selected {
                option_index, kind, ..
            } => PermissionPolicyDecision::Selected {
                option_index,
                kind,
                reason: "headless: approval required; auto-rejected",
            },
            other => other,
        };
    }
    base
}

fn select_allow_decision(
    options: &[PermissionOption],
    reason: &'static str,
) -> PermissionPolicyDecision {
    if let Some(index) = select_option_by_kind(
        options,
        &[
            PermissionOptionKind::AllowOnce,
            PermissionOptionKind::AllowAlways,
        ],
    ) {
        PermissionPolicyDecision::Selected {
            option_index: index,
            kind: options[index].kind,
            reason,
        }
    } else {
        PermissionPolicyDecision::Cancelled {
            reason: "no allow option offered",
        }
    }
}

fn reject_decision(options: &[PermissionOption], reason: &'static str) -> PermissionPolicyDecision {
    if let Some(index) = select_option_by_kind(
        options,
        &[
            PermissionOptionKind::RejectOnce,
            PermissionOptionKind::RejectAlways,
        ],
    ) {
        PermissionPolicyDecision::Selected {
            option_index: index,
            kind: options[index].kind,
            reason,
        }
    } else {
        PermissionPolicyDecision::Cancelled {
            reason: "no reject option offered",
        }
    }
}

fn select_option_by_kind(
    options: &[PermissionOption],
    prefs: &[PermissionOptionKind],
) -> Option<usize> {
    for kind in prefs {
        if let Some(index) = options.iter().position(|option| option.kind == *kind) {
            return Some(index);
        }
    }
    None
}

fn edit_locations_within_workspace(cwd: &Path, tool_call: &ToolCallUpdate) -> bool {
    let Some(locations) = tool_call.fields.locations.as_ref() else {
        return false;
    };
    if locations.is_empty() || cwd.as_os_str().is_empty() {
        return false;
    }
    let cwd_absolute = absolute_path(cwd);
    let Some(cwd_real) = resolve_path_symlinks(&cwd_absolute, 0) else {
        return false;
    };
    locations.iter().all(|location| {
        // An empty location is not a file path; joining it to cwd would
        // otherwise look like the workspace directory itself.
        if location.path.as_os_str().is_empty() {
            return false;
        }
        let target_absolute = if location.path.is_absolute() {
            location.path.clone()
        } else {
            cwd_absolute.join(&location.path)
        };
        let Some(real_target) = resolve_path_symlinks(&target_absolute, 0) else {
            return false;
        };
        real_target != cwd_real && real_target.starts_with(&cwd_real)
    })
}

fn absolute_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    }
}

/// Resolve symlinks component by component, including dangling links and
/// relative `..` segments after a link. Missing trailing components are kept
/// so a not-yet-created file inside the workspace can still be checked.
fn resolve_path_symlinks(path: &Path, depth: u32) -> Option<PathBuf> {
    const MAX_SYMLINK_DEPTH: u32 = 40;
    if depth > MAX_SYMLINK_DEPTH {
        return None;
    }
    let components: Vec<Component<'_>> = path.components().collect();
    let mut resolved = PathBuf::new();
    for (index, component) in components.iter().enumerate() {
        match component {
            Component::Prefix(_) | Component::RootDir => {
                resolved.push(component.as_os_str());
            }
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            Component::Normal(part) => {
                resolved.push(part);
                match std::fs::symlink_metadata(&resolved) {
                    Ok(metadata) if metadata.file_type().is_symlink() => {
                        let target = std::fs::read_link(&resolved).ok()?;
                        let parent = resolved.parent().unwrap_or_else(|| Path::new(""));
                        let mut rest = if target.is_absolute() {
                            target
                        } else {
                            parent.join(target)
                        };
                        for remaining in components.iter().skip(index + 1) {
                            rest.push(remaining.as_os_str());
                        }
                        return resolve_path_symlinks(&rest, depth + 1);
                    }
                    Ok(_) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => return None,
                }
            }
        }
    }
    Some(resolved)
}

/// Convert a policy decision into an SDK outcome using the original options.
pub fn policy_outcome(
    decision: PermissionPolicyDecision,
    options: &[PermissionOption],
) -> PermissionOutcome {
    match decision {
        PermissionPolicyDecision::Selected { option_index, .. } => options
            .get(option_index)
            .map(|option| {
                RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
                    option.option_id.clone(),
                ))
            })
            .unwrap_or(RequestPermissionOutcome::Cancelled),
        PermissionPolicyDecision::Cancelled { .. }
        | PermissionPolicyDecision::RequiresApproval { .. } => RequestPermissionOutcome::Cancelled,
    }
}

fn auto_reject_outcome(options: &[PermissionOption]) -> PermissionOutcome {
    policy_outcome(reject_decision(options, "auto-reject"), options)
}

fn push_preview_part(out: &mut String, part: &str) -> bool {
    if out.chars().count() >= PREVIEW_BUILD_MAX_CHARS {
        return false;
    }
    if !out.is_empty() {
        out.push('\n');
    }
    let remaining = PREVIEW_BUILD_MAX_CHARS.saturating_sub(out.chars().count());
    out.push_str(&truncate_chars(part, remaining));
    out.chars().count() < PREVIEW_BUILD_MAX_CHARS
}

/// Build a short, bounded preview of the tool input/locations/diff for cards.
pub fn permission_preview(tool_call: &ToolCallUpdate) -> String {
    let mut out = String::new();
    if let Some(input) = tool_call.fields.raw_input.as_ref() {
        if let Some(command) = input
            .get("command")
            .and_then(serde_json::Value::as_str)
            .filter(|command| !command.trim().is_empty())
        {
            push_preview_part(&mut out, &format!("$ {command}"));
        } else if !input.is_null()
            && let Ok(compact) = serde_json::to_string(input)
        {
            push_preview_part(&mut out, &compact);
        }
    }
    if out.chars().count() < PREVIEW_BUILD_MAX_CHARS
        && let Some(locations) = tool_call.fields.locations.as_ref()
    {
        for location in locations {
            if !push_preview_part(&mut out, &location.path.display().to_string()) {
                break;
            }
        }
    }
    if out.chars().count() < PREVIEW_BUILD_MAX_CHARS
        && let Some(content) = tool_call.fields.content.as_ref()
    {
        'diffs: for item in content {
            if let ToolCallContent::Diff(diff) = item {
                let header = format!("--- {0}\n+++ {0}", diff.path.display());
                if !push_preview_part(&mut out, &header) {
                    break;
                }
                for line in diff.new_text.lines().take(60) {
                    if !push_preview_part(&mut out, &format!("+{line}")) {
                        break 'diffs;
                    }
                }
            }
        }
    }
    out
}

fn truncate_chars(value: &str, max: usize) -> String {
    if value.chars().count() <= max {
        return value.to_string();
    }
    let mut out: String = value.chars().take(max).collect();
    out.push('…');
    out
}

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
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    use async_trait::async_trait;
    use lark_channel::CardId;
    use lark_channel::message::MessageId;
    use larkline_lark::LarkResult;
    use serde_json::{Value, json};

    use crate::render::ACP_PERMISSION_PREVIEW_MAX_CHARS;
    use crate::transport::{BridgeStream, StreamTarget};

    #[derive(Debug, Clone)]
    enum RecordedFrame {
        Card { message_id: String, card: Value },
        UpdateCard { message_id: String, card: Value },
    }

    #[derive(Clone, Default)]
    struct RecordingTransport {
        frames: Arc<StdMutex<Vec<RecordedFrame>>>,
        next_id: Arc<AtomicU64>,
        send_started: Arc<tokio::sync::Notify>,
        send_gate: Arc<StdMutex<Option<Arc<tokio::sync::Notify>>>>,
        update_gate: Arc<StdMutex<Option<Arc<tokio::sync::Notify>>>>,
        update_started: Arc<tokio::sync::Notify>,
    }

    impl RecordingTransport {
        fn gated() -> Self {
            Self {
                send_gate: Arc::new(StdMutex::new(Some(Arc::new(tokio::sync::Notify::new())))),
                ..Self::default()
            }
        }

        fn gate(&self) -> Arc<tokio::sync::Notify> {
            lock(&self.send_gate)
                .clone()
                .expect("gated transport has a send gate")
        }

        fn next(&self, prefix: &str) -> String {
            let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
            format!("{prefix}_{id}")
        }

        fn frames(&self) -> Vec<RecordedFrame> {
            lock(&self.frames).clone()
        }

        fn card_frames(&self) -> Vec<(String, Value)> {
            self.frames()
                .into_iter()
                .filter_map(|frame| match frame {
                    RecordedFrame::Card { message_id, card } => Some((message_id, card)),
                    _ => None,
                })
                .collect()
        }

        fn update_frames(&self) -> Vec<(String, Value)> {
            self.frames()
                .into_iter()
                .filter_map(|frame| match frame {
                    RecordedFrame::UpdateCard { message_id, card } => Some((message_id, card)),
                    _ => None,
                })
                .collect()
        }
    }

    #[async_trait]
    impl BridgeTransport for RecordingTransport {
        async fn send_text(&self, _chat_id: &str, _text: String) -> LarkResult<MessageId> {
            Ok(MessageId(self.next("om_text")))
        }

        async fn send_dm_text(&self, _open_id: &str, _text: String) -> LarkResult<MessageId> {
            Ok(MessageId(self.next("om_dm")))
        }

        async fn send_markdown(&self, _chat_id: &str, _markdown: String) -> LarkResult<MessageId> {
            Ok(MessageId(self.next("om_md")))
        }

        async fn send_card(&self, chat_id: &str, card: &Card) -> LarkResult<MessageId> {
            self.send_started.notify_one();
            let gate = lock(&self.send_gate).clone();
            if let Some(gate) = gate {
                gate.notified().await;
            }
            let id = self.next("om_card");
            let _ = chat_id;
            lock(&self.frames).push(RecordedFrame::Card {
                message_id: id.clone(),
                card: card.as_value().clone(),
            });
            Ok(MessageId(id))
        }

        async fn reply_text(&self, _parent: &MessageId, _text: String) -> LarkResult<MessageId> {
            Ok(MessageId(self.next("om_reply_text")))
        }

        async fn reply_markdown(
            &self,
            _parent: &MessageId,
            _markdown: String,
        ) -> LarkResult<MessageId> {
            Ok(MessageId(self.next("om_reply_md")))
        }

        async fn reply_card(&self, parent: &MessageId, card: &Card) -> LarkResult<MessageId> {
            let id = self.next("om_reply_card");
            let _ = parent;
            lock(&self.frames).push(RecordedFrame::Card {
                message_id: id.clone(),
                card: card.as_value().clone(),
            });
            Ok(MessageId(id))
        }

        async fn send_card_reference(
            &self,
            _chat_id: &str,
            _card_id: &CardId,
        ) -> LarkResult<MessageId> {
            Ok(MessageId(self.next("om_ref")))
        }

        async fn reply_card_reference(
            &self,
            _parent: &MessageId,
            _card_id: &CardId,
        ) -> LarkResult<MessageId> {
            Ok(MessageId(self.next("om_ref_reply")))
        }

        async fn update_card_message(&self, message_id: &str, card: &Card) -> LarkResult<()> {
            let gate = lock(&self.update_gate).take();
            if gate.is_some() {
                self.update_started.notify_one();
            }
            if let Some(gate) = gate {
                gate.notified().await;
            }
            lock(&self.frames).push(RecordedFrame::UpdateCard {
                message_id: message_id.to_string(),
                card: card.as_value().clone(),
            });
            Ok(())
        }

        async fn create_card_entity(&self, _card: &Card) -> LarkResult<CardId> {
            Ok(CardId(self.next("card")))
        }

        async fn start_stream(
            &self,
            _target: StreamTarget<'_>,
            _card: Card,
            _element_id: &str,
        ) -> LarkResult<Box<dyn BridgeStream>> {
            unreachable!("permission cards never use streaming entities")
        }
    }

    struct FixedAdmin(bool);

    #[async_trait]
    impl AcpAdminChecker for FixedAdmin {
        async fn is_admin(&self, _sender_id: &str) -> bool {
            self.0
        }
    }

    fn ctx(access: AccessMode) -> AcpRunContext {
        AcpRunContext {
            scope: "oc_chat".to_string(),
            chat_id: "oc_chat".to_string(),
            source_message_id: Some("om_source".to_string()),
            run_id: 42,
            operator: "ou_user".to_string(),
            agent_name: "OpenCode".to_string(),
            cwd: PathBuf::from("/work/repo"),
            reply_in_thread: false,
            access,
        }
    }

    fn tool_call(
        kind: Option<&str>,
        title: &str,
        raw: Value,
        locations: &[&str],
    ) -> ToolCallUpdate {
        let mut value = json!({
            "toolCallId": "call_1",
            "title": title,
            "status": "pending",
        });
        if let Some(kind) = kind {
            value["kind"] = json!(kind);
        }
        if !raw.is_null() {
            value["rawInput"] = raw;
        }
        if !locations.is_empty() {
            value["locations"] = json!(
                locations
                    .iter()
                    .map(|path| json!({ "path": path }))
                    .collect::<Vec<_>>()
            );
        }
        serde_json::from_value(value).expect("tool call fixture")
    }

    fn options(pairs: &[(&str, &str, &str)]) -> Vec<PermissionOption> {
        serde_json::from_value(json!(
            pairs
                .iter()
                .map(|(id, name, kind)| json!({
                    "optionId": id,
                    "name": name,
                    "kind": kind,
                }))
                .collect::<Vec<_>>()
        ))
        .expect("options fixture")
    }

    fn all_options() -> Vec<PermissionOption> {
        options(&[
            ("opt_allow_once", "Allow once", "allow_once"),
            ("opt_allow_always", "Allow always", "allow_always"),
            ("opt_reject_once", "Reject once", "reject_once"),
            ("opt_reject_always", "Reject always", "reject_always"),
        ])
    }

    fn request(
        request_id: &str,
        tool: ToolCallUpdate,
        opts: Vec<PermissionOption>,
    ) -> PermissionRequest {
        PermissionRequest {
            request_id: request_id.to_string(),
            session_id: "ses_1".to_string(),
            tool_call: tool,
            options: opts,
        }
    }

    fn card_context(chat_id: &str, message_id: &str) -> CardActionContext {
        CardActionContext {
            url: None,
            preview_token: None,
            open_message_id: Some(message_id.to_string()),
            open_chat_id: Some(chat_id.to_string()),
            raw: Value::Null,
        }
    }

    fn card_buttons(card: &Value) -> Vec<Value> {
        card["body"]["elements"]
            .as_array()
            .expect("card elements")
            .iter()
            .filter(|element| element["tag"] == "button")
            .map(|element| element["behaviors"][0]["value"].clone())
            .collect()
    }

    fn card_labels(card: &Value) -> Vec<String> {
        card["body"]["elements"]
            .as_array()
            .expect("card elements")
            .iter()
            .filter(|element| element["tag"] == "button")
            .map(|element| {
                element["text"]["content"]
                    .as_str()
                    .expect("button label")
                    .to_string()
            })
            .collect()
    }

    fn card_text(card: &Value) -> String {
        card["body"]["elements"]
            .as_array()
            .expect("card elements")
            .iter()
            .filter_map(|element| element["content"].as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn selected_option_id(outcome: &RequestPermissionOutcome) -> String {
        match outcome {
            RequestPermissionOutcome::Selected(selected) => selected.option_id.0.to_string(),
            RequestPermissionOutcome::Cancelled => "cancelled".to_string(),
            _ => "other".to_string(),
        }
    }

    async fn wait_for_card(transport: &RecordingTransport) -> (String, Value) {
        for _ in 0..500 {
            if let Some(card) = transport.card_frames().pop() {
                return card;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        panic!("permission card was not sent");
    }

    async fn wait_for_update(transport: &RecordingTransport) -> (String, Value) {
        for _ in 0..500 {
            if let Some(update) = transport.update_frames().pop() {
                return update;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        panic!("decided permission card was not updated");
    }

    fn start_request(
        broker: &Arc<AcpInteractions>,
        ctx: &AcpRunContext,
        request: PermissionRequest,
    ) -> tokio::task::JoinHandle<RequestPermissionOutcome> {
        let broker = Arc::clone(broker);
        let ctx = ctx.clone();
        tokio::spawn(async move { broker.handle_permission_request(&ctx, request).await })
    }

    #[test]
    fn policy_matrix_full_read_only_workspace_headless() {
        let allow_pairs = [
            ("allow", "Allow", "allow_once"),
            ("always", "Always", "allow_always"),
        ];
        let opts_allow = options(&allow_pairs);
        let reject_pairs = [
            ("reject_once_weird", "Reject", "reject_once"),
            ("reject_always_weird", "Reject always", "reject_always"),
        ];
        let opts_reject = options(&reject_pairs);
        let opts_both = all_options();
        let cwd = Path::new("/work/repo");
        let inside = tool_call(
            Some("edit"),
            "Edit file",
            json!({"path": "src/lib.rs"}),
            &["/work/repo/src/lib.rs"],
        );
        let outside = tool_call(
            Some("edit"),
            "Edit file",
            json!({"path": "/other/lib.rs"}),
            &["/other/lib.rs"],
        );
        let escape = tool_call(
            Some("edit"),
            "Edit file",
            json!({"path": "../secret"}),
            &["/work/repo/../secret"],
        );
        let execute = tool_call(
            Some("execute"),
            "Run tests",
            json!({"command": "cargo test"}),
            &["/work/repo"],
        );

        // full: every category auto-allows by option kind, preferring allow_once.
        for kind in [
            Some("read"),
            Some("edit"),
            Some("execute"),
            Some("delete"),
            Some("move"),
            None,
        ] {
            let tool = tool_call(kind, "Tool", json!({"command": "ls"}), &["/work/repo"]);
            let decision =
                select_permission_decision(AccessMode::Full, cwd, &tool, &opts_both, false);
            assert!(matches!(
                decision,
                PermissionPolicyDecision::Selected {
                    option_index: 0,
                    kind: PermissionOptionKind::AllowOnce,
                    ..
                }
            ));
        }
        let always_only = options(&[("id_always", "Allow always", "allow_always")]);
        assert!(matches!(
            select_permission_decision(AccessMode::Full, cwd, &execute, &always_only, false),
            PermissionPolicyDecision::Selected {
                option_index: 0,
                kind: PermissionOptionKind::AllowAlways,
                ..
            }
        ));
        assert!(matches!(
            select_permission_decision(AccessMode::Full, cwd, &execute, &opts_reject, false),
            PermissionPolicyDecision::Cancelled { .. }
        ));

        // read-only: read/search/think/fetch allow; edit/execute/delete/move/unknown reject.
        for kind in ["read", "search", "think", "fetch"] {
            let tool = tool_call(Some(kind), "Read", json!({"path": "x"}), &["/work/repo/x"]);
            assert!(matches!(
                select_permission_decision(AccessMode::ReadOnly, cwd, &tool, &opts_both, false),
                PermissionPolicyDecision::Selected {
                    option_index: 0,
                    kind: PermissionOptionKind::AllowOnce,
                    ..
                }
            ));
        }
        for kind in [
            Some("edit"),
            Some("execute"),
            Some("delete"),
            Some("move"),
            None,
        ] {
            let tool = tool_call(
                kind,
                "Danger",
                json!({"command": "rm -rf x"}),
                &["/work/repo/x"],
            );
            let decision =
                select_permission_decision(AccessMode::ReadOnly, cwd, &tool, &opts_both, false);
            assert!(
                matches!(
                    decision,
                    PermissionPolicyDecision::Selected {
                        option_index: 2,
                        kind: PermissionOptionKind::RejectOnce,
                        ..
                    }
                ),
                "{kind:?}: {decision:?}"
            );
            let headless_decision =
                select_permission_decision(AccessMode::ReadOnly, cwd, &tool, &opts_both, true);
            assert_eq!(headless_decision, decision);
        }
        assert!(matches!(
            select_permission_decision(AccessMode::ReadOnly, cwd, &outside, &opts_reject, false),
            PermissionPolicyDecision::Selected {
                option_index: 0,
                kind: PermissionOptionKind::RejectOnce,
                ..
            }
        ));
        assert!(matches!(
            select_permission_decision(AccessMode::ReadOnly, cwd, &outside, &opts_allow, false),
            PermissionPolicyDecision::Cancelled { .. }
        ));

        // workspace: read allowed; edit inside cwd allowed; everything risky needs approval.
        let read = tool_call(
            Some("read"),
            "Read",
            json!({"path": "README.md"}),
            &["/work/repo/README.md"],
        );
        assert!(matches!(
            select_permission_decision(AccessMode::Workspace, cwd, &read, &opts_both, false),
            PermissionPolicyDecision::Selected {
                option_index: 0,
                ..
            }
        ));
        let relative_edit = tool_call(Some("edit"), "Edit", json!({}), &["src/lib.rs"]);
        for tool in [&inside, &relative_edit] {
            assert!(matches!(
                select_permission_decision(AccessMode::Workspace, cwd, tool, &opts_both, false),
                PermissionPolicyDecision::Selected {
                    option_index: 0,
                    ..
                }
            ));
        }
        for tool in [&outside, &escape, &execute] {
            assert!(matches!(
                select_permission_decision(AccessMode::Workspace, cwd, tool, &opts_both, false),
                PermissionPolicyDecision::RequiresApproval { .. }
            ));
            // headless follows the base policy but auto-rejects approval cases.
            assert!(matches!(
                select_permission_decision(AccessMode::Workspace, cwd, tool, &opts_both, true),
                PermissionPolicyDecision::Selected {
                    option_index: 2,
                    kind: PermissionOptionKind::RejectOnce,
                    reason: "headless: approval required; auto-rejected",
                }
            ));
            assert!(matches!(
                select_permission_decision(AccessMode::Workspace, cwd, tool, &opts_allow, true),
                PermissionPolicyDecision::Cancelled { .. }
            ));
        }
        let no_locations_edit = tool_call(Some("edit"), "Edit", json!({}), &[]);
        assert!(matches!(
            select_permission_decision(
                AccessMode::Workspace,
                cwd,
                &no_locations_edit,
                &opts_both,
                false
            ),
            PermissionPolicyDecision::RequiresApproval { .. }
        ));
        for kind in [Some("delete"), Some("move"), None] {
            let tool = tool_call(kind, "Risky", json!({}), &["/work/repo/x"]);
            assert!(matches!(
                select_permission_decision(AccessMode::Workspace, cwd, &tool, &opts_both, false),
                PermissionPolicyDecision::RequiresApproval { .. }
            ));
        }

        // headless does not block safe workspace operations.
        assert!(matches!(
            select_permission_decision(AccessMode::Workspace, cwd, &inside, &opts_both, true),
            PermissionPolicyDecision::Selected {
                option_index: 0,
                ..
            }
        ));
        assert!(matches!(
            select_permission_decision(AccessMode::Workspace, cwd, &read, &opts_both, true),
            PermissionPolicyDecision::Selected {
                option_index: 0,
                ..
            }
        ));
    }

    #[test]
    fn option_selection_uses_kind_not_hardcoded_ids() {
        let opts = options(&[
            ("zzz_reject", "Nope", "reject_once"),
            ("aaa_always", "Sure always", "allow_always"),
            ("mmm_once", "Sure once", "allow_once"),
        ]);
        let tool = tool_call(Some("read"), "Read", json!({}), &["/work/repo/x"]);
        let decision = select_permission_decision(
            AccessMode::Full,
            Path::new("/work/repo"),
            &tool,
            &opts,
            false,
        );
        match policy_outcome(decision, &opts) {
            RequestPermissionOutcome::Selected(selected) => {
                assert_eq!(selected.option_id.0.as_ref(), "mmm_once");
            }
            other => panic!("expected selection, got {other:?}"),
        }
        match policy_outcome(
            PermissionPolicyDecision::Selected {
                option_index: 0,
                kind: PermissionOptionKind::RejectOnce,
                reason: "test",
            },
            &opts,
        ) {
            RequestPermissionOutcome::Selected(selected) => {
                assert_eq!(selected.option_id.0.as_ref(), "zzz_reject");
            }
            other => panic!("expected selection, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn callback_allow_deny_always_variants_resolve_original_option_ids() {
        let expected = [
            (0, "opt_allow_once", "已允许"),
            (1, "opt_allow_always", "已允许"),
            (2, "opt_reject_once", "已拒绝"),
            (3, "opt_reject_always", "已拒绝"),
        ];
        for (index, option_id, status_part) in expected {
            let transport = RecordingTransport::default();
            let tokens = Arc::new(CallbackTokens::new());
            let broker = Arc::new(AcpInteractions::new(
                Arc::new(transport.clone()),
                tokens,
                Duration::from_secs(5),
            ));
            let ctx = ctx(AccessMode::Workspace);
            let tool = tool_call(
                Some("execute"),
                "Run command",
                json!({"command": "echo hi"}),
                &["/work/repo"],
            );
            let task = start_request(&broker, &ctx, request("req-1", tool, all_options()));
            let (message_id, card) = wait_for_card(&transport).await;
            assert_eq!(
                card_labels(&card),
                vec!["允许一次", "始终允许", "拒绝", "始终拒绝"]
            );
            let buttons = card_buttons(&card);
            let value = buttons[index].clone();
            assert_eq!(value["__bridge_cb"], true);
            assert_eq!(value["option_index"], index as u64);
            let action_name = value["action"].as_str().unwrap().to_string();
            let context = card_context("oc_chat", &message_id);
            let status = broker
                .resolve_permission_callback(
                    &action_name,
                    value.as_object().unwrap(),
                    Some(&context),
                    "ou_user",
                    &FixedAdmin(false),
                )
                .await;
            assert_eq!(status.as_deref(), Some("已处理。"));
            let outcome = task.await.expect("handler task");
            assert_eq!(selected_option_id(&outcome), option_id);
            let (update_id, update) = wait_for_update(&transport).await;
            assert_eq!(update_id, message_id);
            assert!(card_buttons(&update).is_empty());
            let text = card_text(&update);
            assert!(text.contains(status_part), "{text}");
            assert!(text.contains("ou_user"), "{text}");
            assert!(text.contains("时间："), "{text}");
        }
    }

    #[tokio::test]
    async fn auto_policy_does_not_send_card() {
        let transport = RecordingTransport::default();
        let tokens = Arc::new(CallbackTokens::new());
        let broker =
            AcpInteractions::new(Arc::new(transport.clone()), tokens, Duration::from_secs(5));
        let tool = tool_call(
            Some("execute"),
            "Run command",
            json!({"command": "echo hi"}),
            &["/work/repo"],
        );
        let full_ctx = ctx(AccessMode::Full);
        let outcome = broker
            .handle_permission_request(&full_ctx, request("req-full", tool.clone(), all_options()))
            .await;
        assert_eq!(selected_option_id(&outcome), "opt_allow_once");
        let read_ctx = ctx(AccessMode::ReadOnly);
        let outcome = broker
            .handle_permission_request(&read_ctx, request("req-ro", tool, all_options()))
            .await;
        assert_eq!(selected_option_id(&outcome), "opt_reject_once");
        assert!(transport.frames().is_empty());
    }

    #[tokio::test]
    async fn unauthorized_click_is_denied_without_resolving_and_admin_is_allowed() {
        let transport = RecordingTransport::default();
        let tokens = Arc::new(CallbackTokens::new());
        let broker = Arc::new(AcpInteractions::new(
            Arc::new(transport.clone()),
            tokens,
            Duration::from_secs(5),
        ));
        let ctx = ctx(AccessMode::Workspace);
        let tool = tool_call(
            Some("execute"),
            "Run",
            json!({"command": "ls"}),
            &["/work/repo"],
        );
        let mut task = start_request(&broker, &ctx, request("req-auth", tool, all_options()));
        let (message_id, card) = wait_for_card(&transport).await;
        let value = card_buttons(&card)[0].clone();
        let action_name = value["action"].as_str().unwrap().to_string();
        let context = card_context("oc_chat", &message_id);
        let denied = broker
            .resolve_permission_callback(
                &action_name,
                value.as_object().unwrap(),
                Some(&context),
                "ou_stranger",
                &FixedAdmin(false),
            )
            .await;
        assert!(
            denied.as_deref().unwrap().contains("只有发起"),
            "{denied:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!task.is_finished(), "unauthorized click must not resolve");
        assert_eq!(
            broker.interaction_state("oc_chat", 42, "req-auth"),
            Some(InteractionState::Pending)
        );
        assert!(transport.update_frames().is_empty());

        let allowed = broker
            .resolve_permission_callback(
                &action_name,
                value.as_object().unwrap(),
                Some(&context),
                "ou_admin",
                &FixedAdmin(true),
            )
            .await;
        assert_eq!(allowed.as_deref(), Some("已处理。"));
        let outcome = (&mut task).await.expect("handler task");
        assert_eq!(selected_option_id(&outcome), "opt_allow_once");
        let (_, update) = wait_for_update(&transport).await;
        assert!(card_text(&update).contains("ou_admin"));
    }

    #[tokio::test]
    async fn duplicate_click_returns_handled_and_does_not_respond_twice() {
        let transport = RecordingTransport::default();
        let tokens = Arc::new(CallbackTokens::new());
        let broker = Arc::new(AcpInteractions::new(
            Arc::new(transport.clone()),
            tokens,
            Duration::from_secs(5),
        ));
        let ctx = ctx(AccessMode::Workspace);
        let tool = tool_call(
            Some("execute"),
            "Run",
            json!({"command": "ls"}),
            &["/work/repo"],
        );
        let task = start_request(&broker, &ctx, request("req-dup", tool, all_options()));
        let (message_id, card) = wait_for_card(&transport).await;
        let value = card_buttons(&card)[0].clone();
        let action_name = value["action"].as_str().unwrap().to_string();
        let context = card_context("oc_chat", &message_id);
        let first = broker
            .resolve_permission_callback(
                &action_name,
                value.as_object().unwrap(),
                Some(&context),
                "ou_user",
                &FixedAdmin(false),
            )
            .await;
        assert_eq!(first.as_deref(), Some("已处理。"));
        let second = broker
            .resolve_permission_callback(
                &action_name,
                value.as_object().unwrap(),
                Some(&context),
                "ou_user",
                &FixedAdmin(false),
            )
            .await;
        assert_eq!(second.as_deref(), Some("该授权请求已处理。"));
        let outcome = task.await.expect("handler task");
        assert_eq!(selected_option_id(&outcome), "opt_allow_once");
        assert_eq!(transport.update_frames().len(), 1);
    }

    #[tokio::test]
    async fn expired_tampered_index_and_foreign_chat_clicks_are_rejected() {
        let transport = RecordingTransport::default();
        let tokens = Arc::new(CallbackTokens::new());
        let broker = Arc::new(AcpInteractions::new(
            Arc::new(transport.clone()),
            Arc::clone(&tokens),
            Duration::from_secs(5),
        ));

        // Missing pending request: validly signed token still expires.
        let scope = "oc_chat";
        let operator = "ou_user";
        let missing_action = acp_permission_action(42, "req-missing", 0, operator);
        let missing_token = tokens.sign(scope, &missing_action);
        let missing = json!({
            "action": missing_action,
            "scope": scope,
            "operator": operator,
            "run_id": 42,
            "request_id": "req-missing",
            "option_index": 0,
            "token": missing_token,
        });
        let status = broker
            .resolve_permission_callback(
                missing["action"].as_str().unwrap(),
                missing.as_object().unwrap(),
                Some(&card_context("oc_chat", "om_card")),
                operator,
                &FixedAdmin(false),
            )
            .await;
        assert_eq!(status.as_deref(), Some("该授权请求已失效。"));

        let ctx = ctx(AccessMode::Workspace);
        let tool = tool_call(
            Some("execute"),
            "Run",
            json!({"command": "ls"}),
            &["/work/repo"],
        );
        let task = start_request(&broker, &ctx, request("req-sec", tool, all_options()));
        let (message_id, card) = wait_for_card(&transport).await;
        let value = card_buttons(&card)[0].clone();
        let action_name = value["action"].as_str().unwrap().to_string();

        // Tampering with option_index without re-signing fails the action rebuild.
        let mut tampered = value.as_object().unwrap().clone();
        tampered.insert("option_index".into(), json!(1));
        let status = broker
            .resolve_permission_callback(
                &action_name,
                &tampered,
                Some(&card_context("oc_chat", &message_id)),
                operator,
                &FixedAdmin(false),
            )
            .await;
        assert_eq!(status.as_deref(), Some("操作已失效，请重新发起。"));

        // A validly signed but out-of-range index is also rejected.
        let out_of_range_action = acp_permission_action(42, "req-sec", 99, operator);
        let out_of_range_token = tokens.sign(scope, &out_of_range_action);
        let out_of_range = json!({
            "action": out_of_range_action,
            "scope": scope,
            "operator": operator,
            "run_id": 42,
            "request_id": "req-sec",
            "option_index": 99,
            "token": out_of_range_token,
        });
        let status = broker
            .resolve_permission_callback(
                out_of_range["action"].as_str().unwrap(),
                out_of_range.as_object().unwrap(),
                Some(&card_context("oc_chat", &message_id)),
                operator,
                &FixedAdmin(false),
            )
            .await;
        assert_eq!(status.as_deref(), Some("操作已失效，请重新发起。"));

        // Card forwarded to another chat (or missing carrier context) is rejected.
        let stolen_chat = card_context("oc_other", &message_id);
        for context in [Some(&stolen_chat), None] {
            let status = broker
                .resolve_permission_callback(
                    &action_name,
                    value.as_object().unwrap(),
                    context,
                    operator,
                    &FixedAdmin(false),
                )
                .await;
            assert_eq!(status.as_deref(), Some("操作已失效，请重新发起。"));
        }
        assert_eq!(
            broker.interaction_state("oc_chat", 42, "req-sec"),
            Some(InteractionState::Pending)
        );

        // The legitimate click still resolves after all rejected attempts.
        let status = broker
            .resolve_permission_callback(
                &action_name,
                value.as_object().unwrap(),
                Some(&card_context("oc_chat", &message_id)),
                operator,
                &FixedAdmin(false),
            )
            .await;
        assert_eq!(status.as_deref(), Some("已处理。"));
        let outcome = task.await.expect("handler task");
        assert_eq!(selected_option_id(&outcome), "opt_allow_once");
    }

    #[tokio::test]
    async fn timeout_auto_rejects_or_cancels_and_updates_card() {
        let transport = RecordingTransport::default();
        let tokens = Arc::new(CallbackTokens::new());
        let broker = AcpInteractions::new(
            Arc::new(transport.clone()),
            tokens,
            Duration::from_millis(30),
        );
        let ctx = ctx(AccessMode::Workspace);
        let tool = tool_call(
            Some("execute"),
            "Run",
            json!({"command": "ls"}),
            &["/work/repo"],
        );
        let outcome = broker
            .handle_permission_request(&ctx, request("req-timeout", tool.clone(), all_options()))
            .await;
        assert_eq!(selected_option_id(&outcome), "opt_reject_once");
        let (_, update) = wait_for_update(&transport).await;
        assert!(card_buttons(&update).is_empty());
        let text = card_text(&update);
        assert!(text.contains("超时自动拒绝"), "{text}");
        assert_eq!(
            broker.interaction_state("oc_chat", 42, "req-timeout"),
            Some(InteractionState::Resolved)
        );

        let outcome = broker
            .handle_permission_request(
                &ctx,
                request(
                    "req-timeout-cancel",
                    tool,
                    options(&[("allow", "Allow", "allow_once")]),
                ),
            )
            .await;
        assert!(matches!(outcome, RequestPermissionOutcome::Cancelled));
        let (_, update) = transport.update_frames().pop().expect("second update");
        assert!(card_text(&update).contains("超时已取消"));
    }

    #[tokio::test]
    async fn cancel_run_invalidates_pending_card_and_blocks_late_clicks() {
        let transport = RecordingTransport::default();
        let tokens = Arc::new(CallbackTokens::new());
        let broker = Arc::new(AcpInteractions::new(
            Arc::new(transport.clone()),
            tokens,
            Duration::from_secs(5),
        ));
        let ctx = ctx(AccessMode::Workspace);
        let tool = tool_call(
            Some("execute"),
            "Run",
            json!({"command": "ls"}),
            &["/work/repo"],
        );
        let task = start_request(&broker, &ctx, request("req-cancel", tool, all_options()));
        let (message_id, card) = wait_for_card(&transport).await;
        let value = card_buttons(&card)[0].clone();
        let action_name = value["action"].as_str().unwrap().to_string();
        broker.cancel_run(&ctx).await;
        let outcome = task.await.expect("handler task");
        assert!(matches!(outcome, RequestPermissionOutcome::Cancelled));
        let (_, update) = wait_for_update(&transport).await;
        let text = card_text(&update);
        assert!(text.contains("已失效"), "{text}");
        assert!(card_buttons(&update).is_empty());
        let status = broker
            .resolve_permission_callback(
                &action_name,
                value.as_object().unwrap(),
                Some(&card_context("oc_chat", &message_id)),
                "ou_user",
                &FixedAdmin(false),
            )
            .await;
        assert_eq!(status.as_deref(), Some("该授权请求已处理。"));
        assert_eq!(transport.update_frames().len(), 1);
        assert_eq!(broker.pending_count(), 0);

        // A request arriving after the run was cancelled is cancelled immediately.
        let tool = tool_call(
            Some("execute"),
            "Run",
            json!({"command": "ls"}),
            &["/work/repo"],
        );
        let outcome = broker
            .handle_permission_request(&ctx, request("req-after-cancel", tool, all_options()))
            .await;
        assert!(matches!(outcome, RequestPermissionOutcome::Cancelled));
        assert_eq!(transport.card_frames().len(), 1);
    }

    #[tokio::test]
    async fn card_masks_emails_and_truncates_long_preview() {
        let transport = RecordingTransport::default();
        let tokens = Arc::new(CallbackTokens::new());
        let broker = Arc::new(AcpInteractions::new(
            Arc::new(transport.clone()),
            tokens,
            Duration::from_secs(300),
        ));
        let ctx = ctx(AccessMode::Workspace);
        let long = format!(
            "echo {} alice@example.com",
            "x".repeat(ACP_PERMISSION_PREVIEW_MAX_CHARS + 50)
        );
        let tool = tool_call(
            Some("execute"),
            "Run",
            json!({"command": long}),
            &["/work/repo"],
        );
        let task = start_request(&broker, &ctx, request("req-mask", tool, all_options()));
        let (_, card) = wait_for_card(&transport).await;
        let text = card_text(&card);
        assert!(!text.contains("alice@example.com"), "{text}");
        assert!(text.contains("已截断显示"), "{text}");
        assert!(text.contains("工具类型：execute"), "{text}");
        assert!(text.contains("OpenCode · /work/repo"), "{text}");
        task.abort();
        let _ = task.await;
    }

    #[tokio::test]
    async fn dropping_broker_cancels_pending_waiter_and_invalidates_card() {
        let transport = RecordingTransport::default();
        let tokens = Arc::new(CallbackTokens::new());
        let broker = Arc::new(AcpInteractions::new(
            Arc::new(transport.clone()),
            tokens,
            Duration::from_secs(5),
        ));
        let ctx = ctx(AccessMode::Workspace);
        let tool = tool_call(
            Some("execute"),
            "Run",
            json!({"command": "ls"}),
            &["/work/repo"],
        );
        let (tx, mut rx) = oneshot::channel();
        let key = InteractionKey::for_ctx(&ctx, "req-drop");
        lock(&broker.pending).insert(
            key,
            PendingPermission {
                ctx,
                request: request("req-drop", tool, all_options()),
                state: InteractionState::Pending,
                waiter: Some(tx),
                card_message_id: Some("om_drop".to_string()),
                resolved_at: None,
                resolved_summary: None,
                card_lock: Arc::new(tokio::sync::Mutex::new(())),
            },
        );
        drop(broker);
        assert!(matches!(
            rx.try_recv(),
            Ok(RequestPermissionOutcome::Cancelled)
        ));
        let (message_id, update) = wait_for_update(&transport).await;
        assert_eq!(message_id, "om_drop");
        assert!(card_text(&update).contains("已失效"));
    }

    fn elicitation_request(request_id: &str, message: &str, schema: Value) -> ElicitationRequest {
        let requested_schema: ElicitationSchema =
            serde_json::from_value(schema).expect("valid SDK elicitation schema fixture");
        ElicitationRequest {
            request_id: request_id.to_string(),
            session_id: "ses_1".to_string(),
            tool_call_id: Some("call_1".to_string()),
            message: message.to_string(),
            requested_schema,
            raw_requested_schema: None,
        }
    }

    fn form_schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": { "type": "string", "title": "Name", "description": "Your name" },
                "pick": {
                    "type": "string",
                    "title": "Pick",
                    "enum": ["a", "b"],
                    "description": "Choose one"
                },
                "pick_custom": { "type": "string", "title": "Other pick" },
                "count": { "type": "integer", "title": "Count", "minimum": 1 },
                "ratio": { "type": "number", "title": "Ratio" },
                "flag": { "type": "boolean", "title": "Flag" },
                "note": { "type": "string", "title": "Note" }
            },
            "required": ["pick", "count"]
        })
    }

    fn start_elicitation(
        broker: &Arc<AcpInteractions>,
        ctx: &AcpRunContext,
        request: ElicitationRequest,
    ) -> tokio::task::JoinHandle<ElicitationAction> {
        let broker = Arc::clone(broker);
        let ctx = ctx.clone();
        tokio::spawn(async move { broker.handle_elicitation_request(&ctx, request).await })
    }

    fn find_button_value(value: &Value, action_type: &str) -> Option<Value> {
        match value {
            Value::Object(map) => {
                if let Some(behaviors) = map.get("behaviors").and_then(Value::as_array) {
                    for behavior in behaviors {
                        if let Some(payload) = behavior.get("value")
                            && payload.get("action_type").and_then(Value::as_str)
                                == Some(action_type)
                        {
                            return Some(payload.clone());
                        }
                    }
                }
                map.values()
                    .find_map(|child| find_button_value(child, action_type))
            }
            Value::Array(items) => items
                .iter()
                .find_map(|child| find_button_value(child, action_type)),
            _ => None,
        }
    }

    fn elicitation_button(card: &Value, action_type: &str) -> Value {
        find_button_value(card, action_type).expect("elicitation button value")
    }

    async fn click_elicitation(
        broker: &Arc<AcpInteractions>,
        card: &Value,
        message_id: &str,
        action_type: &str,
        form_value: Option<Value>,
        clicker: &str,
        admin: bool,
    ) -> Option<String> {
        let value = elicitation_button(card, action_type);
        let action_name = value["action"].as_str().expect("action name").to_string();
        let context = card_context("oc_chat", message_id);
        broker
            .resolve_elicitation_callback(
                &action_name,
                value.as_object().expect("action payload"),
                form_value.as_ref(),
                Some(&context),
                clicker,
                &FixedAdmin(admin),
            )
            .await
    }

    #[tokio::test]
    async fn elicitation_accept_validates_merges_custom_and_sanitizes_result_card() {
        let transport = RecordingTransport::default();
        let tokens = Arc::new(CallbackTokens::new());
        let broker = Arc::new(AcpInteractions::new(
            Arc::new(transport.clone()),
            tokens,
            Duration::from_secs(30),
        ));
        let ctx = ctx(AccessMode::Workspace);
        let task = start_elicitation(
            &broker,
            &ctx,
            elicitation_request("req-form", "Please fill in the form", form_schema()),
        );
        let (message_id, card) = wait_for_card(&transport).await;
        let submit = elicitation_button(&card, "submit");
        assert_eq!(submit["__bridge_cb"], true);
        assert_eq!(submit["run_id"], 42);
        assert_eq!(submit["request_id"], "req-form");
        assert_eq!(submit["operator"], "ou_user");
        assert_eq!(
            submit["action"],
            acp_elicitation_action("submit", 42, "req-form", "ou_user")
        );
        assert!(card_text(&card).contains("Please fill in the form"));

        let status = click_elicitation(
            &broker,
            &card,
            &message_id,
            "submit",
            Some(json!({
                "pick": "a",
                "pick_custom": "TOPSECRET-CUSTOM",
                "count": "3",
                "ratio": "1.5",
                "flag": "true",
                "name": "",
                "note": "private-note-body"
            })),
            "ou_user",
            false,
        )
        .await;
        assert_eq!(status.as_deref(), Some("已提交。"));
        let outcome = task.await.expect("handler task");
        let content = match &outcome {
            ElicitationAction::Accept(action) => action.content.as_ref().expect("content"),
            other => panic!("expected accept, got {other:?}"),
        };
        assert_eq!(
            content.get("pick"),
            Some(&ElicitationContentValue::String("TOPSECRET-CUSTOM".into()))
        );
        assert!(!content.contains_key("pick_custom"));
        assert_eq!(
            content.get("count"),
            Some(&ElicitationContentValue::Integer(3))
        );
        assert_eq!(
            content.get("ratio"),
            Some(&ElicitationContentValue::Number(1.5))
        );
        assert_eq!(
            content.get("flag"),
            Some(&ElicitationContentValue::Boolean(true))
        );
        assert!(
            !content.contains_key("name"),
            "empty optional input stays omitted"
        );
        assert_eq!(
            content.get("note"),
            Some(&ElicitationContentValue::String("private-note-body".into()))
        );

        let (update_id, update) = wait_for_update(&transport).await;
        assert_eq!(update_id, message_id);
        assert!(find_button_value(&update, "submit").is_none());
        let text = card_text(&update);
        assert!(text.contains("已提交"), "{text}");
        assert!(text.contains("ou_user"), "{text}");
        assert!(text.contains("时间："), "{text}");
        assert!(!text.contains("TOPSECRET-CUSTOM"), "{text}");
        assert!(!text.contains("private-note-body"), "{text}");
        assert_eq!(
            broker.interaction_state("oc_chat", 42, "req-form"),
            Some(InteractionState::Resolved)
        );
        assert_eq!(broker.pending_count(), 0);
    }

    #[tokio::test]
    async fn elicitation_validation_error_keeps_pending_and_updates_card() {
        let transport = RecordingTransport::default();
        let tokens = Arc::new(CallbackTokens::new());
        let broker = Arc::new(AcpInteractions::new(
            Arc::new(transport.clone()),
            tokens,
            Duration::from_secs(30),
        ));
        let ctx = ctx(AccessMode::Workspace);
        let schema = json!({
            "type": "object",
            "properties": {
                "name": { "type": "string", "title": "Name" },
                "pick": { "type": "string", "title": "Pick", "enum": ["a", "b"] },
                "count": { "type": "integer", "title": "Count", "minimum": 1 },
                "flag": { "type": "boolean", "title": "Flag" }
            },
            "required": ["name", "pick", "count", "flag"]
        });
        let task = start_elicitation(
            &broker,
            &ctx,
            elicitation_request("req-invalid", "Fill form", schema),
        );
        let (message_id, card) = wait_for_card(&transport).await;
        let toast = click_elicitation(
            &broker,
            &card,
            &message_id,
            "submit",
            Some(json!({
                "count": "0",
                "flag": "maybe",
                "pick": "zzz"
            })),
            "ou_user",
            false,
        )
        .await
        .expect("validation toast");
        assert!(toast.contains("校验失败"), "{toast}");
        assert!(
            !task.is_finished(),
            "invalid submission must not resolve ACP"
        );
        assert_eq!(
            broker.interaction_state("oc_chat", 42, "req-invalid"),
            Some(InteractionState::Pending)
        );
        let (update_id, error_card) = wait_for_update(&transport).await;
        assert_eq!(update_id, message_id);
        let text = card_text(&error_card);
        assert!(text.contains("校验失败"), "{text}");
        assert!(text.contains("此项为必填"), "{text}");
        assert!(text.contains("小于允许的最小值"), "{text}");
        assert!(text.contains("必须是布尔值"), "{text}");
        assert!(text.contains("不是有效选项"), "{text}");
        assert!(find_button_value(&error_card, "submit").is_some());

        // The error card carries freshly signed callbacks and can be resubmitted.
        let status = click_elicitation(
            &broker,
            &error_card,
            &message_id,
            "submit",
            Some(json!({
                "name": "Ada",
                "pick": "b",
                "count": "2",
                "flag": "false"
            })),
            "ou_user",
            false,
        )
        .await;
        assert_eq!(status.as_deref(), Some("已提交。"));
        let outcome = task.await.expect("handler task");
        let content = match &outcome {
            ElicitationAction::Accept(action) => action.content.as_ref().expect("content"),
            other => panic!("expected accept, got {other:?}"),
        };
        assert_eq!(
            content.get("name"),
            Some(&ElicitationContentValue::String("Ada".into()))
        );
        assert_eq!(
            content.get("pick"),
            Some(&ElicitationContentValue::String("b".into()))
        );
        assert_eq!(
            content.get("count"),
            Some(&ElicitationContentValue::Integer(2))
        );
        assert_eq!(
            content.get("flag"),
            Some(&ElicitationContentValue::Boolean(false))
        );
    }

    #[tokio::test]
    async fn elicitation_decline_cancel_and_timeout_outcomes_update_card() {
        let scenarios = [
            ("decline", false, "已拒绝"),
            ("cancel", false, "已取消"),
            ("timeout", true, "超时已取消"),
        ];
        for (action_type, is_timeout, expected_text) in scenarios {
            let transport = RecordingTransport::default();
            let tokens = Arc::new(CallbackTokens::new());
            let timeout = if is_timeout {
                Duration::from_millis(30)
            } else {
                Duration::from_secs(30)
            };
            let broker = Arc::new(AcpInteractions::new(
                Arc::new(transport.clone()),
                tokens,
                timeout,
            ));
            let ctx = ctx(AccessMode::Workspace);
            let task = start_elicitation(
                &broker,
                &ctx,
                elicitation_request("req-outcome", "Fill form", form_schema()),
            );
            let (message_id, card) = wait_for_card(&transport).await;
            if !is_timeout {
                let status = click_elicitation(
                    &broker,
                    &card,
                    &message_id,
                    action_type,
                    None,
                    "ou_user",
                    false,
                )
                .await;
                assert!(status.is_some());
            }
            let outcome = if is_timeout {
                tokio::time::timeout(Duration::from_secs(2), task)
                    .await
                    .expect("timeout task")
                    .expect("join")
            } else {
                task.await.expect("join")
            };
            match (action_type, &outcome) {
                ("decline", ElicitationAction::Decline) => {}
                ("cancel", ElicitationAction::Cancel) => {}
                ("timeout", ElicitationAction::Cancel) => {}
                other => panic!("unexpected outcome: {other:?}"),
            }
            let (_, update) = wait_for_update(&transport).await;
            let text = card_text(&update);
            assert!(text.contains(expected_text), "{action_type}: {text}");
            assert!(find_button_value(&update, "submit").is_none());
        }
    }

    #[tokio::test]
    async fn elicitation_duplicate_unauthorized_admin_and_tampered_callbacks() {
        let transport = RecordingTransport::default();
        let tokens = Arc::new(CallbackTokens::new());
        let broker = Arc::new(AcpInteractions::new(
            Arc::new(transport.clone()),
            tokens,
            Duration::from_secs(30),
        ));
        let ctx = ctx(AccessMode::Workspace);
        let mut task = start_elicitation(
            &broker,
            &ctx,
            elicitation_request("req-auth", "Fill form", form_schema()),
        );
        let (message_id, card) = wait_for_card(&transport).await;
        let submit = elicitation_button(&card, "submit");
        let action_name = submit["action"].as_str().unwrap().to_string();
        let context = card_context("oc_chat", &message_id);

        let denied = broker
            .resolve_elicitation_callback(
                &action_name,
                submit.as_object().unwrap(),
                Some(&json!({})),
                Some(&context),
                "ou_stranger",
                &FixedAdmin(false),
            )
            .await;
        assert!(
            denied.as_deref().unwrap().contains("只有发起"),
            "{denied:?}"
        );
        assert!(!task.is_finished());
        assert!(transport.update_frames().is_empty());

        let foreign = broker
            .resolve_elicitation_callback(
                &action_name,
                submit.as_object().unwrap(),
                Some(&json!({})),
                Some(&card_context("oc_other", &message_id)),
                "ou_user",
                &FixedAdmin(false),
            )
            .await;
        assert!(foreign.as_deref().unwrap().contains("失效"), "{foreign:?}");

        let mut tampered = submit.as_object().unwrap().clone();
        tampered.insert("token".into(), json!("bad-token"));
        let bad_token = broker
            .resolve_elicitation_callback(
                &action_name,
                &tampered,
                Some(&json!({})),
                Some(&context),
                "ou_user",
                &FixedAdmin(false),
            )
            .await;
        assert!(
            bad_token.as_deref().unwrap().contains("失效"),
            "{bad_token:?}"
        );

        let mut swapped_action = submit.as_object().unwrap().clone();
        swapped_action.insert("action_type".into(), json!("decline"));
        let swapped = broker
            .resolve_elicitation_callback(
                &action_name,
                &swapped_action,
                Some(&json!({})),
                Some(&context),
                "ou_user",
                &FixedAdmin(false),
            )
            .await;
        assert!(swapped.as_deref().unwrap().contains("失效"), "{swapped:?}");
        assert!(!task.is_finished());

        let allowed = broker
            .resolve_elicitation_callback(
                &action_name,
                submit.as_object().unwrap(),
                Some(&json!({
                    "pick": "b",
                    "count": "1"
                })),
                Some(&context),
                "ou_admin",
                &FixedAdmin(true),
            )
            .await;
        assert_eq!(allowed.as_deref(), Some("已提交。"));
        let outcome = (&mut task).await.expect("handler task");
        assert!(matches!(outcome, ElicitationAction::Accept(_)));
        let (_, update) = wait_for_update(&transport).await;
        assert!(card_text(&update).contains("ou_admin"));

        let duplicate = broker
            .resolve_elicitation_callback(
                &action_name,
                submit.as_object().unwrap(),
                Some(&json!({ "pick": "a", "count": "2" })),
                Some(&context),
                "ou_user",
                &FixedAdmin(false),
            )
            .await;
        assert_eq!(duplicate.as_deref(), Some("该表单请求已处理。"));
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(transport.update_frames().len(), 1);
    }

    #[tokio::test]
    async fn elicitation_cancel_run_unsupported_schema_and_drop_cleanup() {
        let transport = RecordingTransport::default();
        let tokens = Arc::new(CallbackTokens::new());
        let broker = Arc::new(AcpInteractions::new(
            Arc::new(transport.clone()),
            tokens,
            Duration::from_secs(30),
        ));
        let ctx = ctx(AccessMode::Workspace);

        let unsupported_schema = json!({
            "type": "object",
            "properties": {}
        });
        let outcome = broker
            .handle_elicitation_request(
                &ctx,
                elicitation_request("req-unsupported", "Fill form", unsupported_schema),
            )
            .await;
        assert!(matches!(outcome, ElicitationAction::Cancel));
        assert!(transport.card_frames().is_empty());

        let mut task = start_elicitation(
            &broker,
            &ctx,
            elicitation_request("req-cleanup", "Fill form", form_schema()),
        );
        let (message_id, card) = wait_for_card(&transport).await;
        broker.cancel_run(&ctx).await;
        let outcome = (&mut task).await.expect("cancelled task");
        assert!(matches!(outcome, ElicitationAction::Cancel));
        let (_, update) = wait_for_update(&transport).await;
        assert!(card_text(&update).contains("已失效"));
        let late = click_elicitation(
            &broker,
            &card,
            &message_id,
            "submit",
            Some(json!({ "pick": "a", "count": "1" })),
            "ou_user",
            false,
        )
        .await;
        assert_eq!(late.as_deref(), Some("该表单请求已处理。"));

        let ctx_drop = AcpRunContext {
            scope: "oc_drop".to_string(),
            chat_id: "oc_drop".to_string(),
            run_id: 7,
            ..ctx.clone()
        };
        let transport_drop = RecordingTransport::default();
        let broker_drop = AcpInteractions::new(
            Arc::new(transport_drop.clone()),
            Arc::new(CallbackTokens::new()),
            Duration::from_secs(30),
        );
        let drop_request = elicitation_request("req-drop-form", "Fill form", form_schema());
        let drop_form = drop_request.parse_form().unwrap();
        let (tx, mut rx) = oneshot::channel();
        lock(&broker_drop.pending_elicitations).insert(
            InteractionKey::for_ctx(&ctx_drop, "req-drop-form"),
            PendingElicitation {
                ctx: ctx_drop.clone(),
                request: drop_request,
                form: drop_form,
                state: InteractionState::Pending,
                waiter: Some(tx),
                card_message_id: Some("om_drop_form".to_string()),
                resolved_at: None,
                resolved_summary: None,
                card_lock: Arc::new(tokio::sync::Mutex::new(())),
            },
        );
        drop(broker_drop);
        assert!(matches!(rx.try_recv(), Ok(ElicitationAction::Cancel)));
        let (drop_message_id, drop_update) = wait_for_update(&transport_drop).await;
        assert_eq!(drop_message_id, "om_drop_form");
        assert!(card_text(&drop_update).contains("已失效"));
    }

    #[tokio::test]
    async fn late_permission_requests_after_cancel_are_cancelled_even_when_policy_would_allow() {
        let cases = [
            (
                AccessMode::Full,
                tool_call(
                    Some("execute"),
                    "Run",
                    json!({"command": "ls"}),
                    &["/work/repo"],
                ),
                "full",
            ),
            (
                AccessMode::ReadOnly,
                tool_call(
                    Some("read"),
                    "Read",
                    json!({"path": "x"}),
                    &["/work/repo/x"],
                ),
                "read-only",
            ),
            (
                AccessMode::Workspace,
                tool_call(
                    Some("read"),
                    "Read",
                    json!({"path": "x"}),
                    &["/work/repo/x"],
                ),
                "workspace-read",
            ),
            (
                AccessMode::Workspace,
                tool_call(
                    Some("edit"),
                    "Edit",
                    json!({"path": "src/lib.rs"}),
                    &["/work/repo/src/lib.rs"],
                ),
                "workspace-edit",
            ),
        ];
        for (access, tool, label) in cases {
            let transport = RecordingTransport::default();
            let broker = AcpInteractions::new(
                Arc::new(transport.clone()),
                Arc::new(CallbackTokens::new()),
                Duration::from_secs(5),
            );
            let ctx = ctx(access);
            broker.cancel_run(&ctx).await;
            let outcome = broker
                .handle_permission_request(&ctx, request("req-late", tool, all_options()))
                .await;
            assert!(
                matches!(outcome, RequestPermissionOutcome::Cancelled),
                "{label}: late request must be cancelled, got {outcome:?}"
            );
            assert!(
                transport.card_frames().is_empty(),
                "{label}: late request must not send an approval card"
            );
        }
    }

    #[tokio::test]
    async fn cancel_during_in_flight_card_send_invalidates_the_delivered_card() {
        let transport = RecordingTransport::gated();
        let gate = transport.gate();
        let broker = Arc::new(AcpInteractions::new(
            Arc::new(transport.clone()),
            Arc::new(CallbackTokens::new()),
            Duration::from_secs(5),
        ));
        let ctx = ctx(AccessMode::Workspace);
        let tool = tool_call(
            Some("execute"),
            "Run",
            json!({"command": "ls"}),
            &["/work/repo"],
        );
        let task = start_request(&broker, &ctx, request("req-send-race", tool, all_options()));
        tokio::time::timeout(Duration::from_secs(2), transport.send_started.notified())
            .await
            .expect("send_card should have started");
        broker.cancel_run(&ctx).await;
        assert_eq!(
            broker.interaction_state("oc_chat", 42, "req-send-race"),
            Some(InteractionState::Resolved)
        );
        gate.notify_one();
        let outcome = task.await.expect("handler task");
        assert!(matches!(outcome, RequestPermissionOutcome::Cancelled));
        let (card_message_id, _) = wait_for_card(&transport).await;
        let (update_id, update) = wait_for_update(&transport).await;
        assert_eq!(update_id, card_message_id);
        assert!(card_buttons(&update).is_empty());
        assert!(card_text(&update).contains("已失效"));
    }

    #[cfg(unix)]
    #[test]
    fn workspace_edit_rejects_symlink_escape_and_empty_paths() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let outside = dir.path().join("outside");
        let src = workspace.join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let outside_file = outside.join("secret.txt");
        std::fs::write(&outside_file, "secret").unwrap();
        let inside_file = src.join("lib.rs");
        std::fs::write(&inside_file, "fn main() {}").unwrap();
        let link_dir = workspace.join("link_dir");
        std::os::unix::fs::symlink(&outside, &link_dir).unwrap();
        let link_file = workspace.join("link_file");
        std::os::unix::fs::symlink(&outside_file, &link_file).unwrap();

        let decision_for = |path: &str| {
            let tool = tool_call(Some("edit"), "Edit", json!({}), &[path]);
            select_permission_decision(
                AccessMode::Workspace,
                &workspace,
                &tool,
                &all_options(),
                false,
            )
        };
        let inside = inside_file.to_string_lossy().into_owned();
        assert!(matches!(
            decision_for(&inside),
            PermissionPolicyDecision::Selected {
                option_index: 0,
                ..
            }
        ));
        let outside_via_dir = link_dir.join("new.txt");
        let outside_via_file = link_file.to_string_lossy().into_owned();
        for path in [
            outside_via_dir.to_string_lossy().into_owned(),
            outside_via_file,
            String::new(),
            ".".to_string(),
            "../outside/secret.txt".to_string(),
        ] {
            let decision = decision_for(&path);
            assert!(
                matches!(decision, PermissionPolicyDecision::RequiresApproval { .. }),
                "path {path:?} must require approval, got {decision:?}"
            );
        }
    }

    #[tokio::test]
    async fn malformed_permission_payload_returns_invalid_toast() {
        let transport = RecordingTransport::default();
        let broker = AcpInteractions::new(
            Arc::new(transport),
            Arc::new(CallbackTokens::new()),
            Duration::from_secs(5),
        );
        let value = json!({
            "action": "acp_permission:0:42:req:ou_user",
            "scope": "oc_chat",
        });
        let status = broker
            .resolve_permission_callback(
                "acp_permission:0:42:req:ou_user",
                value.as_object().unwrap(),
                Some(&card_context("oc_chat", "om_missing")),
                "ou_user",
                &FixedAdmin(false),
            )
            .await;
        assert_eq!(status.as_deref(), Some("操作已失效，请重新发起。"));
    }

    #[tokio::test]
    async fn malformed_elicitation_payload_returns_invalid_toast() {
        let broker = AcpInteractions::new(
            Arc::new(RecordingTransport::default()),
            Arc::new(CallbackTokens::new()),
            Duration::from_secs(5),
        );
        let status = broker
            .resolve_elicitation_callback(
                "acp_elicitation:submit",
                &serde_json::Map::new(),
                None,
                None,
                "ou_user",
                &FixedAdmin(false),
            )
            .await;
        assert_eq!(status.as_deref(), Some("操作已失效，请重新发起。"));
    }

    #[test]
    fn integer_submission_rejects_floats_and_out_of_range_values() {
        use larkline_agent::acp::schema::FieldErrorKind;

        let schema: ElicitationSchema = serde_json::from_value(json!({
            "type": "object",
            "properties": {
                "count": { "type": "integer", "title": "Count", "minimum": 1 }
            },
            "required": ["count"]
        }))
        .unwrap();
        let form = parse_elicitation_form(&schema).unwrap();
        for bad in ["3.0", "1e2", "2.5", "9223372036854775808", "not-a-number"] {
            let submitted = normalize_elicitation_submission(&form, Some(&json!({ "count": bad })));
            let errors = validate_elicitation(&form, &submitted).unwrap_err();
            assert_eq!(errors[0].field, "count", "{bad}");
            assert_eq!(errors[0].kind, FieldErrorKind::Type, "{bad}");
        }
        let submitted = normalize_elicitation_submission(&form, Some(&json!({ "count": "3" })));
        let accepted = validate_elicitation(&form, &submitted).unwrap();
        let content = elicitation_content_from_value(&form, accepted).unwrap();
        assert_eq!(
            content.get("count"),
            Some(&ElicitationContentValue::Integer(3))
        );
        // Tampered callbacks supplying JSON floats for an integer field are
        // rejected instead of being coerced into a Number.
        let errors = validate_elicitation(&form, &json!({ "count": 3.0 })).unwrap_err();
        assert_eq!(errors[0].kind, FieldErrorKind::Type);
    }

    #[tokio::test]
    async fn validation_error_card_cannot_overwrite_concurrent_decided_card() {
        let transport = RecordingTransport::default();
        let gate = Arc::new(tokio::sync::Notify::new());
        *lock(&transport.update_gate) = Some(Arc::clone(&gate));
        let broker = Arc::new(AcpInteractions::new(
            Arc::new(transport.clone()),
            Arc::new(CallbackTokens::new()),
            Duration::from_secs(30),
        ));
        let ctx = ctx(AccessMode::Workspace);
        let task = start_elicitation(
            &broker,
            &ctx,
            elicitation_request("req-error-race", "Fill form", form_schema()),
        );
        let (message_id, card) = wait_for_card(&transport).await;

        // The invalid submission starts the error-card update and blocks in
        // the transport while holding the per-interaction card lock.
        let invalid = {
            let broker = Arc::clone(&broker);
            let card = card.clone();
            let message_id = message_id.clone();
            tokio::spawn(async move {
                click_elicitation(
                    &broker,
                    &card,
                    &message_id,
                    "submit",
                    Some(json!({ "pick": "zzz", "count": "0" })),
                    "ou_user",
                    false,
                )
                .await
            })
        };
        transport.update_started.notified().await;

        let valid = {
            let broker = Arc::clone(&broker);
            let card = card.clone();
            let message_id = message_id.clone();
            tokio::spawn(async move {
                click_elicitation(
                    &broker,
                    &card,
                    &message_id,
                    "submit",
                    Some(json!({
                        "pick": "a",
                        "count": "2",
                        "flag": "true"
                    })),
                    "ou_user",
                    false,
                )
                .await
            })
        };
        // Give the valid submit time to finish (old behavior) or block on the
        // per-interaction card lock (fixed behavior).
        tokio::time::sleep(Duration::from_millis(25)).await;
        gate.notify_one();

        let invalid_status = invalid.await.expect("invalid click task");
        assert!(
            invalid_status
                .as_deref()
                .is_some_and(|toast| toast.contains("校验失败")),
            "{invalid_status:?}"
        );
        let valid_status = valid.await.expect("valid click task");
        assert_eq!(valid_status.as_deref(), Some("已提交。"));
        let outcome = task.await.expect("elicitation handler task");
        assert!(matches!(outcome, ElicitationAction::Accept(_)));

        let updates = transport.update_frames();
        let (_, last) = updates.last().expect("card update frames");
        assert!(
            card_buttons(last).is_empty(),
            "final card must be the decided result card without live controls"
        );
        assert!(card_text(last).contains("已提交"), "{}", card_text(last));
    }
}
