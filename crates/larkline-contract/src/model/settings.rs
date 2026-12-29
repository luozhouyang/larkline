//! Effective session settings DTOs and lookup traits shared across adapters.

use std::path::PathBuf;

use larkline_kernel::config::{ProfileConfig, ProviderId};
use larkline_kernel::domain::permission::AccessMode;

use crate::model::project::ProjectEntry;
use crate::model::scope_settings::ScopeSettings;

/// Fully resolved settings for one run batch/scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveSessionSettings {
    /// Saved project name when the cwd came from a project entry.
    pub project_name: Option<String>,
    /// Effective working directory.
    pub cwd: PathBuf,
    /// Effective agent kind.
    pub agent: ProviderId,
    /// Selected model id; `None` follows the agent default.
    pub model: Option<String>,
    /// Selected effort id; `None` follows the agent default.
    pub effort: Option<String>,
    /// Whether resolution ignored interactive scope overrides (headless mode).
    pub headless: bool,
    /// Persisted `/plan` mode for the scope.
    pub plan_mode: bool,
    /// Scope-level permission access override, if any.
    pub permission_mode: Option<AccessMode>,
    /// Scope-level bound PR reference, if any.
    pub pr_ref: Option<String>,
    /// Non-fatal fallback/validation hints for the caller to surface once.
    pub notices: Vec<String>,
}

impl EffectiveSessionSettings {
    /// Whether stale/invalid values were replaced during resolution.
    pub fn has_notices(&self) -> bool {
        !self.notices.is_empty()
    }
}

/// Read-only workspace lookup used during effective-settings resolution.
pub trait WorkspaceView {
    fn cwd_for(&self, scope: &str) -> Option<&str>;
    fn default_dir(&self) -> Option<&str>;
}

/// Read-only project lookup used during effective-settings resolution.
pub trait ProjectView {
    fn get(&self, name: &str) -> Option<&ProjectEntry>;
}

/// Read-only per-scope settings lookup used during effective-settings resolution.
pub trait ScopeSettingsView {
    fn get(&self, scope: &str) -> Option<&ScopeSettings>;
}

/// Profile-configured default cwd (`workspaces.default`), if any.
///
/// The profile schema keeps untyped fields in `extra`; empty/blank values are
/// ignored, matching the TypeScript normalizer.
pub fn profile_default_workspace(profile: &ProfileConfig) -> Option<PathBuf> {
    profile
        .extra
        .get("workspaces")
        .and_then(|value| value.as_object())
        .and_then(|workspaces| workspaces.get("default"))
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}
