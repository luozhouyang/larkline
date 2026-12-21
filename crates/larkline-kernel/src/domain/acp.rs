//! Platform-neutral ACP interaction contracts.
//!
//! The agent adapter maps SDK request/outcome types to these pure types;
//! core application services implement approval/elicitation policy and cards.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::AgentKind;
use crate::domain::permission::{AccessMode, PermissionOptionKind, RunPermissions};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    Read,
    Edit,
    Delete,
    Move,
    Search,
    Execute,
    Think,
    Fetch,
    SwitchMode,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionOption {
    pub option_id: String,
    pub name: String,
    pub kind: PermissionOptionKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCallLocation {
    pub path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffContent {
    pub path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_text: Option<String>,
    #[serde(default)]
    pub new_text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToolCallContent {
    Diff(DiffContent),
    Other,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCallFields {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<ToolKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_input: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locations: Option<Vec<ToolCallLocation>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<Vec<ToolCallContent>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCallUpdate {
    pub tool_call_id: String,
    pub fields: ToolCallFields,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PermissionRequest {
    pub request_id: String,
    pub session_id: String,
    pub tool_call: ToolCallUpdate,
    pub options: Vec<PermissionOption>,
}

impl PermissionRequest {
    pub fn option_id_at(&self, index: usize) -> Option<&str> {
        self.options
            .get(index)
            .map(|option| option.option_id.as_str())
    }
}

impl ElicitationRequest {
    /// Parse the requested schema into the flat renderable form model.
    pub fn parse_form(
        &self,
    ) -> Result<
        crate::domain::elicitation::ElicitationForm,
        crate::domain::elicitation::UnsupportedSchema,
    > {
        match self.raw_requested_schema.as_ref() {
            Some(raw) => crate::domain::elicitation::parse_elicitation_form(raw),
            None => crate::domain::elicitation::parse_elicitation_form(&self.requested_schema),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PermissionOutcome {
    Selected { option_id: String },
    Cancelled,
}

impl PermissionOutcome {
    pub fn is_selected(&self) -> bool {
        matches!(self, Self::Selected { .. })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ElicitationContentValue {
    String(String),
    Integer(i64),
    Number(String),
    Boolean(bool),
    StringArray(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ElicitationOutcome {
    Accept {
        content: BTreeMap<String, ElicitationContentValue>,
    },
    Decline,
    Cancel,
}

/// Why an SDK elicitation request cannot be shown as a form card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElicitationRequestRejection {
    UnsupportedMode,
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

/// Bridge-owned copy of an ACP form elicitation request plus request id.
#[derive(Debug, Clone, PartialEq)]
pub struct ElicitationRequest {
    pub request_id: String,
    pub session_id: String,
    pub tool_call_id: Option<String>,
    pub message: String,
    pub requested_schema: Value,
    pub raw_requested_schema: Option<Value>,
}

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
    Selected {
        option_index: usize,
        kind: PermissionOptionKind,
        reason: &'static str,
    },
    Cancelled {
        reason: &'static str,
    },
    RequiresApproval {
        reason: &'static str,
    },
}

impl PermissionPolicyDecision {
    pub fn reason(&self) -> &'static str {
        match self {
            Self::Selected { reason, .. }
            | Self::Cancelled { reason }
            | Self::RequiresApproval { reason } => reason,
        }
    }
}

/// Per-run interaction context supplied by the application for an IM run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpRunContext {
    pub scope: String,
    pub chat_id: String,
    pub source_message_id: Option<String>,
    pub run_id: u64,
    pub operator: String,
    pub agent_name: String,
    pub cwd: PathBuf,
    pub reply_in_thread: bool,
    pub access: AccessMode,
}

/// Handle carried on agent run requests so ACP adapters can call back into
/// the application interaction broker.
#[derive(Clone)]
pub struct AcpRunBinding {
    pub ctx: AcpRunContext,
    pub handler: std::sync::Arc<dyn crate::domain::acp_ports::AcpInteractionHandler>,
}

impl AcpRunBinding {
    pub fn new(
        ctx: AcpRunContext,
        handler: std::sync::Arc<dyn crate::domain::acp_ports::AcpInteractionHandler>,
    ) -> Self {
        Self { ctx, handler }
    }
}

impl std::fmt::Debug for AcpRunBinding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AcpRunBinding")
            .field("ctx", &self.ctx)
            .finish_non_exhaustive()
    }
}

/// Historical name for [`AcpRunBinding`].
pub type AcpRunInteraction = AcpRunBinding;

/// Request metadata forwarded from core to the agent runtime.
#[derive(Debug, Clone)]
pub struct AgentRunRequest {
    pub kind: AgentKind,
    pub binary: Option<PathBuf>,
    pub cwd: PathBuf,
    pub prompt: String,
    pub session_id: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub permissions: RunPermissions,
    pub approvals: bool,
    pub images: Vec<String>,
    pub bot_open_id: Option<String>,
    pub bot_name: Option<String>,
    pub acp_interaction: Option<AcpRunBinding>,
}
