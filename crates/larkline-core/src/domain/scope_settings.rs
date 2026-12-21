//! Per-scope session settings model (pure domain type; file storage lives in persistence).

use serde::{Deserialize, Serialize};

use larkline_kernel::config::AgentKind;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ScopeSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<AgentKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<String>,
}

impl ScopeSettings {
    /// Whether every field is unset. Empty entries are dropped on load and
    /// removed by `ScopeSettingsStore::set`.
    pub fn is_empty(&self) -> bool {
        self.project_name.is_none()
            && self.cwd.is_none()
            && self.agent_id.is_none()
            && self.model.is_none()
            && self.effort.is_none()
            && self.created_at.is_none()
            && self.created_by.is_none()
    }
}
