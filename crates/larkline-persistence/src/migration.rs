//! Legacy workspace/session state migration (file-backed persistence).

use std::fs;

use larkline_contract::model::project::ProjectEntry;
use larkline_kernel::config::ProfileConfig;

use crate::project::ProjectStore;
use crate::scope_settings::ScopeSettingsStore;
use crate::session::SessionStore;
use crate::workspace::WorkspaceStore;

/// A legacy workspace alias that collides with an existing project of the same
/// name. The existing project is kept untouched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectConflict {
    pub name: String,
    pub existing_path: String,
    pub legacy_path: String,
}

/// Changes made (or warnings produced) by [`migrate_legacy_state`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MigrateReport {
    /// Names of projects created from `workspaces.named`.
    pub projects_added: Vec<String>,
    /// Legacy aliases whose name already existed with a different path.
    pub project_conflicts: Vec<ProjectConflict>,
    /// Scopes whose `ScopeSettings.cwd` was filled from `workspaces.chats`.
    pub scopes_updated: Vec<String>,
    /// Number of legacy sessions that received `agent_id`.
    pub sessions_updated: usize,
    /// Entries skipped/warned during migration (invalid names, write errors).
    pub warnings: Vec<String>,
}

impl MigrateReport {
    /// Whether any persisted state changed and should be saved.
    ///
    /// Conflicts and warnings are informational and do not require a write;
    /// re-running migration after a successful save therefore reports no
    /// changes.
    pub fn changed(&self) -> bool {
        !self.projects_added.is_empty()
            || !self.scopes_updated.is_empty()
            || self.sessions_updated > 0
    }

    /// Alias for [`Self::changed`].
    pub fn has_changes(&self) -> bool {
        self.changed()
    }
}

/// Migrate legacy profile/workspace/session state in place.
///
/// * `workspaces.named` aliases become saved projects; an existing project
///   with the same name is never overwritten (a conflicting path is logged and
///   reported in [`MigrateReport::project_conflicts`]).
/// * Each `workspaces.chats` cwd fills a missing `ScopeSettings.cwd`; existing
///   scope settings are preserved field-by-field.
/// * Legacy session entries without `agent_id` receive
///   `profile.default_agent()`.
///
/// `ProjectStore`/`ScopeSettingsStore` mutations persist immediately; session
/// entries are filled in memory and the caller should call `SessionStore::save`
/// when [`MigrateReport::changed`] is true (the report records the count).
pub fn migrate_legacy_state(
    profile: &ProfileConfig,
    workspaces: &WorkspaceStore,
    projects: &mut ProjectStore,
    scope_settings: &mut ScopeSettingsStore,
    sessions: &mut SessionStore,
) -> MigrateReport {
    let mut report = MigrateReport::default();
    let now = crate::session::now_ms();

    for (name, legacy_path) in workspaces.list_named() {
        let canonical = fs::canonicalize(&legacy_path)
            .ok()
            .and_then(|path| path.to_str().map(str::to_string))
            .unwrap_or_else(|| legacy_path.clone());
        if let Some(existing) = projects.get(&name) {
            if same_project_target(existing, &legacy_path, &canonical) {
                continue;
            }
            let conflict = ProjectConflict {
                name: name.clone(),
                existing_path: existing.path.clone(),
                legacy_path: legacy_path.clone(),
            };
            tracing::warn!(
                project = %name,
                existing_path = %existing.path,
                legacy_path = %legacy_path,
                "legacy workspace alias conflicts with an existing project; keeping existing project"
            );
            report.project_conflicts.push(conflict);
            continue;
        }
        match projects.upsert(&name, &legacy_path, &canonical, now) {
            Ok(()) => report.projects_added.push(name),
            Err(err) => {
                tracing::warn!(
                    project = %name,
                    legacy_path = %legacy_path,
                    error = %err,
                    "skipping invalid legacy workspace alias during migration"
                );
                report
                    .warnings
                    .push(format!("failed to migrate project `{name}`: {err}"));
            }
        }
    }

    for (scope, cwd) in workspaces.list_cwds(None) {
        let mut settings = scope_settings.get(&scope).cloned().unwrap_or_default();
        if settings.cwd.is_some() {
            continue;
        }
        settings.cwd = Some(cwd);
        match scope_settings.set(&scope, settings) {
            Ok(()) => report.scopes_updated.push(scope),
            Err(err) => {
                tracing::warn!(
                    scope = %scope,
                    error = %err,
                    "cannot migrate legacy workspace cwd into scope settings"
                );
                report
                    .warnings
                    .push(format!("failed to migrate scope `{scope}`: {err}"));
            }
        }
    }

    let filled = sessions.fill_legacy_agent(profile.default_agent());
    report.sessions_updated = filled;

    report
}

fn same_project_target(existing: &ProjectEntry, legacy_path: &str, canonical: &str) -> bool {
    if existing.path == legacy_path
        || existing.path == canonical
        || existing.realpath == canonical
        || existing.realpath == legacy_path
    {
        return true;
    }
    fs::canonicalize(&existing.path)
        .ok()
        .and_then(|path| path.to_str().map(str::to_string))
        .is_some_and(|path| path == canonical)
}
