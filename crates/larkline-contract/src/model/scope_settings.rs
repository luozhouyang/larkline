//! Per-scope session settings model (pure domain type; file storage lives in persistence).

use serde::{Deserialize, Serialize};

use larkline_i18n::DisplayLocale;
use larkline_kernel::config::ProviderId;
use larkline_kernel::domain::permission::AccessMode;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ScopeSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<ProviderId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<String>,
    /// Per-scope display-language override. Falls back to the profile value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_locale: Option<DisplayLocale>,
    /// Persisted `/plan` mode for the scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_mode: Option<bool>,
    /// Scope-level permission access override (`/permissions set ...`),
    /// always clamped by the profile's maxAccess when runs are spawned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<AccessMode>,
    /// Optional PR reference bound via `/pr bind`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_ref: Option<String>,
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
            && self.display_locale.is_none()
            && self.plan_mode.is_none()
            && self.permission_mode.is_none()
            && self.pr_ref.is_none()
    }
}
