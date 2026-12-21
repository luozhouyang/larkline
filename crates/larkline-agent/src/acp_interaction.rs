//! ACP interaction request/outcome contracts and pure permission policy.

pub use agent_client_protocol::v1::schema as sdk;

use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use agent_client_protocol::v1::schema::{
    CreateElicitationRequest, ElicitationAction, ElicitationMode, ElicitationSchema,
    ElicitationScope, PermissionOption, PermissionOptionKind, RequestPermissionOutcome,
    RequestPermissionRequest, SelectedPermissionOutcome, ToolCallContent, ToolCallUpdate, ToolKind,
};
use async_trait::async_trait;
use larkline_core::domain::permission::AccessMode;

use crate::acp::schema::{
    ElicitationForm, UnsupportedSchema, parse_elicitation_form, parse_elicitation_schema,
};

const PREVIEW_BUILD_MAX_CHARS: usize = 4_000;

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

pub fn auto_reject_outcome(options: &[PermissionOption]) -> PermissionOutcome {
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
