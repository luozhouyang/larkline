//! Scope session domain model.

use larkline_kernel::config::AgentKind;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SessionEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<AgentKind>,
    pub updated_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_timeout_minutes: Option<u64>,
}

impl SessionEntry {
    pub fn is_resumable(&self) -> bool {
        self.session_id.is_some() && self.cwd.is_some()
    }

    pub fn has_state(&self) -> bool {
        self.is_resumable() || self.idle_timeout_minutes.is_some() || self.agent_id.is_some()
    }
}

/// Aggregate view of one scope's effective context state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScopeSession {
    pub scope: String,
    pub session_id: Option<String>,
    pub cwd: Option<String>,
    pub project_name: Option<String>,
    pub agent: Option<AgentKind>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub idle_timeout_minutes: Option<u64>,
    pub generation: u64,
}
