//! Pure interaction state types shared by adapters and orchestration.

use std::time::Duration;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InteractionState {
    Pending,
    Resolving,
    Resolved,
    Expired,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolCategory {
    ReadOnly,
    Edit,
    Execute,
    Delete,
    Move,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum InteractionDecision {
    Accept,
    Decline,
    Cancel,
    Select { option_index: usize },
    Timeout,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PermissionDecision {
    Selected { option_index: usize },
    Cancelled { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ElicitationDecision {
    Accept { content: serde_json::Value },
    Decline,
    Cancel,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum InteractionRequest {
    Permission {
        request_id: String,
        session_id: String,
        tool_category: ToolCategory,
    },
    Elicitation {
        request_id: String,
        session_id: String,
        message: String,
    },
}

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
