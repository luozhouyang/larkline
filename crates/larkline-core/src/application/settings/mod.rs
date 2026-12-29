//! Async effective-settings resolution over repository ports.

use std::collections::BTreeMap;
use std::path::Path;

use larkline_kernel::config::ProfileConfig;

mod resolver;

pub use resolver::SettingsSources;

use larkline_contract::model::project::ProjectEntry;
use larkline_contract::model::scope_settings::ScopeSettings;
use larkline_contract::model::settings::{
    EffectiveSessionSettings, ProjectView, ScopeSettingsView, WorkspaceView,
};
use larkline_contract::ports::repositories::{
    ProjectRepository, ScopeSettingsRepository, WorkspaceRepository,
};
use resolver::resolve_effective_settings as resolve_from_sources;

struct WorkspaceSnapshot {
    cwd: Option<String>,
    default_dir: Option<String>,
}

impl WorkspaceView for WorkspaceSnapshot {
    fn cwd_for(&self, _scope: &str) -> Option<&str> {
        self.cwd.as_deref()
    }

    fn default_dir(&self) -> Option<&str> {
        self.default_dir.as_deref()
    }
}

struct ProjectSnapshot(BTreeMap<String, ProjectEntry>);

impl ProjectView for ProjectSnapshot {
    fn get(&self, name: &str) -> Option<&ProjectEntry> {
        self.0.get(name)
    }
}

struct ScopeSettingsSnapshot(Option<ScopeSettings>);

impl ScopeSettingsView for ScopeSettingsSnapshot {
    fn get(&self, _scope: &str) -> Option<&ScopeSettings> {
        self.0.as_ref()
    }
}

/// Fetch the repository slices required to resolve effective session settings.
pub async fn resolve_effective_settings(
    profile: &ProfileConfig,
    scope: &str,
    headless: bool,
    default_workspace_dir: &Path,
    workspaces: &dyn WorkspaceRepository,
    projects: &dyn ProjectRepository,
    scope_settings: &dyn ScopeSettingsRepository,
) -> EffectiveSessionSettings {
    let scope_entry = if headless {
        None
    } else {
        scope_settings.get(scope).await.ok().flatten()
    };
    let mut project_map = BTreeMap::new();
    let mut names = Vec::new();
    if let Some(name) = scope_entry
        .as_ref()
        .and_then(|settings| settings.project_name.clone())
    {
        names.push(name);
    }
    if let Some(name) = profile.default_project() {
        names.push(name.to_string());
    }
    for name in names {
        if let Ok(Some(entry)) = projects.get(&name).await {
            project_map.insert(entry.name.clone(), entry);
        }
    }
    let workspace = WorkspaceSnapshot {
        cwd: workspaces.cwd_for(scope).await,
        default_dir: workspaces.default_dir().await,
    };
    let projects = ProjectSnapshot(project_map);
    let settings = ScopeSettingsSnapshot(scope_entry);
    let sources = SettingsSources::new(
        profile,
        &workspace,
        &projects,
        &settings,
        default_workspace_dir,
    );
    resolve_from_sources(&sources, scope, headless, None)
}
