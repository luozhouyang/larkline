//! Effective session settings and legacy state migration.
//!
//! Resolution is pure and synchronous: callers provide the stores loaded for
//! one profile plus (optionally) the effective agent's capabilities. The
//! precedence for an interactive IM scope is:
//!
//! 1. `ScopeSettingsStore` entry for the scope;
//! 2. profile `defaults` / legacy `agentKind` + `preferences.model`;
//! 3. legacy `WorkspaceStore` cwd, default project, profile default workspace,
//!    then `AppPaths::default_workspace_dir`.
//!
//! Headless callers (document comments, meetings) ignore interactive
//! `ScopeSettings` overrides for agent/model/effort and use the robot defaults;
//! their cwd still prefers the legacy document/meeting scope workspace.
//!
//! Invalid or stale model/effort values fall back to the default and are
//! reported through [`EffectiveSessionSettings::notices`] so callers can show
//! a one-time hint instead of passing a rejected value to an agent.

use std::fs;
use std::path::{Path, PathBuf};

use larkline_core::{
    AgentKind, ProfileConfig, ProjectEntry, ProjectStore, ScopeSettings, ScopeSettingsStore,
    SessionStore, WorkspaceStore,
};

use crate::agent_settings::{AgentCapabilities, normalize_selection_value, static_capabilities};

/// Fully resolved settings for one run batch/scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveSessionSettings {
    /// Saved project name when the cwd came from a project entry.
    pub project_name: Option<String>,
    /// Effective working directory.
    pub cwd: PathBuf,
    /// Effective agent kind.
    pub agent: AgentKind,
    /// Selected model id; `None` follows the agent default.
    pub model: Option<String>,
    /// Selected effort id; `None` follows the agent default.
    pub effort: Option<String>,
    /// Whether resolution ignored interactive scope overrides (headless mode).
    pub headless: bool,
    /// Non-fatal fallback/validation hints for the caller to surface once.
    pub notices: Vec<String>,
}

impl EffectiveSessionSettings {
    /// Whether stale/invalid values were replaced during resolution.
    pub fn has_notices(&self) -> bool {
        !self.notices.is_empty()
    }
}

/// Stores and profile data consulted by the effective-settings resolver.
#[derive(Debug, Clone, Copy)]
pub struct SettingsSources<'a> {
    pub profile: &'a ProfileConfig,
    pub workspaces: &'a WorkspaceStore,
    pub projects: &'a ProjectStore,
    pub scope_settings: &'a ScopeSettingsStore,
    pub default_workspace_dir: &'a Path,
}

impl<'a> SettingsSources<'a> {
    pub fn new(
        profile: &'a ProfileConfig,
        workspaces: &'a WorkspaceStore,
        projects: &'a ProjectStore,
        scope_settings: &'a ScopeSettingsStore,
        default_workspace_dir: &'a Path,
    ) -> Self {
        Self {
            profile,
            workspaces,
            projects,
            scope_settings,
            default_workspace_dir,
        }
    }

    /// Resolve settings for `scope`.
    ///
    /// `headless` ignores interactive `ScopeSettings` overrides.
    /// `capabilities` is the effective agent's capability snapshot; when
    /// omitted, built-in Claude/Codex agents are validated against their
    /// static tables while OpenCode's dynamic values are passed through
    /// untouched until the caller supplies cached ACP capabilities.
    pub fn resolve(
        &self,
        scope: &str,
        headless: bool,
        capabilities: Option<&AgentCapabilities>,
    ) -> EffectiveSessionSettings {
        let scope_entry = if headless {
            None
        } else {
            self.scope_settings.get(scope)
        };
        let mut notices = Vec::new();

        let default_agent = self.profile.default_agent();
        let agent = match scope_entry.and_then(|settings| settings.agent_id) {
            Some(selected) if !self.profile.enabled_agents().contains(&selected) => {
                notices.push(format!(
                    "会话选择的 agent {} 已禁用，已回落默认 {}。",
                    selected.display_name(),
                    default_agent.display_name()
                ));
                default_agent
            }
            Some(selected) => selected,
            None => default_agent,
        };

        let (project_name, cwd) = self.resolve_location(scope, scope_entry, &mut notices);

        let static_caps = capabilities.is_none().then(|| static_capabilities(agent));
        let effective_caps = capabilities.or(static_caps.as_ref());
        let validate_options = capabilities.is_some() || agent != AgentKind::Opencode;
        let caps = if validate_options {
            effective_caps
        } else {
            None
        };

        let scope_model = scope_entry.and_then(|settings| settings.model.as_deref());
        let scope_effort = scope_entry.and_then(|settings| settings.effort.as_deref());
        let model = pick_option(
            scope_model,
            self.profile.default_model(),
            caps,
            validate_options,
            true,
            "模型",
            agent,
            &mut notices,
        );
        let effort = pick_option(
            scope_effort,
            self.profile.default_effort(),
            caps,
            validate_options,
            false,
            "思考强度",
            agent,
            &mut notices,
        );

        EffectiveSessionSettings {
            project_name,
            cwd,
            agent,
            model,
            effort,
            headless,
            notices,
        }
    }

    fn resolve_location(
        &self,
        scope: &str,
        scope_entry: Option<&ScopeSettings>,
        notices: &mut Vec<String>,
    ) -> (Option<String>, PathBuf) {
        let mut project_name = None;
        let mut scope_cwd = None;

        if let Some(settings) = scope_entry {
            if let Some(raw) = settings.cwd.as_deref() {
                match parse_cwd_candidate(raw) {
                    Some(path) => scope_cwd = Some(path),
                    None => notices.push(format!("会话工作目录无效：`{raw}`，已回落默认。")),
                }
            }
            if let Some(name) = settings.project_name.as_deref() {
                match self.projects.get(name) {
                    Some(project) => {
                        if scope_cwd.is_none() {
                            match parse_cwd_candidate(&project.realpath) {
                                Some(path) => {
                                    scope_cwd = Some(path);
                                    project_name = Some(project.name.clone());
                                }
                                None => {
                                    notices.push(format!("项目 `{name}` 的路径无效，已回落默认。"))
                                }
                            }
                        } else {
                            project_name = Some(project.name.clone());
                        }
                    }
                    None => {
                        notices.push(format!("项目 `{name}` 不存在，已忽略该设置。"));
                    }
                }
            }
        }

        if let Some(cwd) = scope_cwd {
            return (project_name, cwd);
        }

        // Legacy per-scope `/cd` workspace (also covers comment/meeting
        // document scopes, which never read interactive ScopeSettings).
        if let Some(raw) = self.workspaces.cwd_for(scope) {
            match parse_cwd_candidate(raw) {
                Some(path) => return (None, path),
                None => notices.push(format!("旧工作目录无效：`{raw}`，已回落默认。")),
            }
        }

        // Robot default project (`defaults.project`), by saved name or path.
        if let Some(default_project) = self.profile.default_project() {
            if let Some(project) = self.projects.get(default_project) {
                match parse_cwd_candidate(&project.realpath) {
                    Some(path) => return (Some(project.name.clone()), path),
                    None => notices.push(format!(
                        "默认项目 `{default_project}` 的路径无效，已回落默认工作目录。"
                    )),
                }
            } else if let Some(path) = parse_cwd_candidate(default_project) {
                return (None, path);
            } else {
                notices.push(format!(
                    "默认项目 `{default_project}` 未找到，已回落默认工作目录。"
                ));
            }
        }

        // Store default / `workspaces.default` / CLI-provided default.
        if let Some(raw) = self.workspaces.default_dir() {
            match parse_cwd_candidate(raw) {
                Some(path) => return (None, path),
                None => notices.push(format!("默认工作目录无效：`{raw}`，已回落。")),
            }
        }
        if let Some(path) = profile_default_workspace(self.profile)
            && let Some(path) = usable_path(&path)
        {
            return (None, path);
        }
        (None, self.default_workspace_dir.to_path_buf())
    }
}

/// Resolve effective settings for `scope` from `sources`.
pub fn resolve_effective_settings(
    sources: &SettingsSources<'_>,
    scope: &str,
    headless: bool,
    capabilities: Option<&AgentCapabilities>,
) -> EffectiveSessionSettings {
    sources.resolve(scope, headless, capabilities)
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

fn parse_cwd_candidate(raw: &str) -> Option<PathBuf> {
    if raw.trim().is_empty() || raw.chars().any(char::is_control) {
        return None;
    }
    let path = PathBuf::from(raw);
    path.is_absolute().then_some(path)
}

fn usable_path(path: &Path) -> Option<PathBuf> {
    let raw = path.to_str()?;
    parse_cwd_candidate(raw)
}

#[allow(clippy::too_many_arguments)]
fn pick_option(
    scope_value: Option<&str>,
    profile_value: Option<&str>,
    capabilities: Option<&AgentCapabilities>,
    validate: bool,
    is_model: bool,
    label: &str,
    agent: AgentKind,
    notices: &mut Vec<String>,
) -> Option<String> {
    let mut rejected_scope = None;

    if let Some(raw) = scope_value {
        {
            let value = normalize_selection_value(raw)?;
            if !validate {
                return Some(value);
            }
            let caps = capabilities?;
            let valid = if is_model {
                caps.has_model(&value)
            } else {
                caps.has_effort(&value)
            };
            if valid {
                return Some(value);
            }
            notices.push(format!(
                "会话选择的{label} `{value}` 对 {} 不可用，已忽略。",
                agent.display_name()
            ));
            rejected_scope = Some(value);
        }
    }

    let raw = profile_value?;
    let value = normalize_selection_value(raw)?;
    if !validate {
        return Some(value);
    }
    let caps = capabilities?;
    let valid = if is_model {
        caps.has_model(&value)
    } else {
        caps.has_effort(&value)
    };
    if valid {
        Some(value)
    } else {
        if rejected_scope.as_deref() != Some(value.as_str()) {
            notices.push(format!(
                "默认{label} `{value}` 对 {} 不可用，已回落默认。",
                agent.display_name()
            ));
        }
        None
    }
}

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
    let now = larkline_core::session::now_ms();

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
                    .push(format!("项目 `{name}` 迁移失败：{err}"));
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
                    .push(format!("scope `{scope}` 迁移失败：{err}"));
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

#[cfg(test)]
mod tests {
    use super::*;
    use larkline_core::{AgentsConfig, Preferences, SessionDefaults};
    use std::fs;

    struct Stores {
        _dir: tempfile::TempDir,
        workspaces: WorkspaceStore,
        projects: ProjectStore,
        scopes: ScopeSettingsStore,
        sessions: SessionStore,
    }

    impl Stores {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let workspaces = WorkspaceStore::load(root.join("workspaces.json")).unwrap();
            let projects = ProjectStore::load(root.join("projects.json")).unwrap();
            let scopes = ScopeSettingsStore::load(root.join("scope-settings.json")).unwrap();
            let sessions = SessionStore::load(root.join("sessions.json")).unwrap();
            Self {
                _dir: dir,
                workspaces,
                projects,
                scopes,
                sessions,
            }
        }

        fn sources<'a>(
            &'a self,
            profile: &'a ProfileConfig,
            default_workspace: &'a Path,
        ) -> SettingsSources<'a> {
            SettingsSources::new(
                profile,
                &self.workspaces,
                &self.projects,
                &self.scopes,
                default_workspace,
            )
        }
    }

    fn base_profile() -> ProfileConfig {
        ProfileConfig::default()
    }

    fn profile_with_defaults(
        agent: AgentKind,
        project: Option<&str>,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> ProfileConfig {
        ProfileConfig {
            agent_kind: AgentKind::Claude,
            defaults: Some(SessionDefaults {
                agent: Some(agent),
                project: project.map(str::to_string),
                model: model.map(str::to_string),
                effort: effort.map(str::to_string),
            }),
            ..ProfileConfig::default()
        }
    }

    #[test]
    fn scope_override_wins_over_profile_defaults_and_legacy_workspace() {
        let mut stores = Stores::new();
        let mut profile = profile_with_defaults(AgentKind::Codex, None, Some("gpt-5"), Some("low"));
        // Legacy fallback should lose to both scope overrides and defaults.
        profile.preferences = Some(Preferences {
            model: Some("gpt-5-codex".into()),
            ..Default::default()
        });
        stores.workspaces.set("oc_1", "/legacy/ws").unwrap();
        stores
            .projects
            .upsert("app", "/paths/app", "/real/app", 1)
            .unwrap();
        stores
            .scopes
            .set(
                "oc_1",
                ScopeSettings {
                    project_name: Some("app".into()),
                    cwd: Some("/scope/cwd".into()),
                    agent_id: Some(AgentKind::Claude),
                    model: Some("claude-sonnet-5".into()),
                    effort: Some("max".into()),
                    ..Default::default()
                },
            )
            .unwrap();

        let default_ws = PathBuf::from("/cli/default");
        let settings = stores.sources(&profile, &default_ws).resolve(
            "oc_1",
            false,
            Some(&static_capabilities(AgentKind::Claude)),
        );
        assert_eq!(settings.agent, AgentKind::Claude);
        assert_eq!(settings.model.as_deref(), Some("claude-sonnet-5"));
        assert_eq!(settings.effort.as_deref(), Some("max"));
        assert_eq!(settings.cwd, PathBuf::from("/scope/cwd"));
        assert_eq!(settings.project_name.as_deref(), Some("app"));
        assert!(!settings.headless);
        assert!(settings.notices.is_empty(), "{:?}", settings.notices);
    }

    #[test]
    fn profile_defaults_apply_and_legacy_agent_model_fill_gaps() {
        let mut stores = Stores::new();
        stores.workspaces.set("oc_legacy", "/legacy/ws").unwrap();

        // New defaults take precedence over legacy preferences.model.
        let mut profile =
            profile_with_defaults(AgentKind::Codex, None, Some("gpt-5-codex"), Some("high"));
        profile.agent_kind = AgentKind::Claude;
        profile.preferences = Some(Preferences {
            model: Some("gpt-5".into()),
            ..Default::default()
        });
        let default_ws = PathBuf::from("/cli/default");
        let settings = stores.sources(&profile, &default_ws).resolve(
            "oc_legacy",
            false,
            Some(&static_capabilities(AgentKind::Codex)),
        );
        assert_eq!(settings.agent, AgentKind::Codex);
        assert_eq!(settings.model.as_deref(), Some("gpt-5-codex"));
        assert_eq!(settings.effort.as_deref(), Some("high"));
        assert_eq!(settings.cwd, PathBuf::from("/legacy/ws"));

        // Legacy profile with no defaults: agent_kind and preferences.model.
        let legacy = ProfileConfig {
            agent_kind: AgentKind::Codex,
            preferences: Some(Preferences {
                model: Some("gpt-5".into()),
                ..Default::default()
            }),
            ..ProfileConfig::default()
        };
        let settings = stores.sources(&legacy, &default_ws).resolve(
            "oc_legacy",
            false,
            Some(&static_capabilities(AgentKind::Codex)),
        );
        assert_eq!(settings.agent, AgentKind::Codex);
        assert_eq!(settings.model.as_deref(), Some("gpt-5"));
        assert_eq!(settings.effort, None);
        assert_eq!(settings.cwd, PathBuf::from("/legacy/ws"));
    }

    #[test]
    fn disabled_scope_agent_falls_back_to_profile_default_with_notice() {
        let mut stores = Stores::new();
        let mut profile = profile_with_defaults(AgentKind::Claude, None, None, None);
        profile.agents = Some(AgentsConfig {
            enabled: Some(vec![AgentKind::Claude]),
            binaries: None,
        });
        stores
            .scopes
            .set(
                "oc_1",
                ScopeSettings {
                    agent_id: Some(AgentKind::Codex),
                    ..Default::default()
                },
            )
            .unwrap();
        let default_ws = PathBuf::from("/cli/default");
        let settings = stores.sources(&profile, &default_ws).resolve(
            "oc_1",
            false,
            Some(&static_capabilities(AgentKind::Claude)),
        );
        assert_eq!(settings.agent, AgentKind::Claude);
        assert!(
            settings
                .notices
                .iter()
                .any(|notice| notice.contains("Codex") && notice.contains("已禁用"))
        );
    }

    #[test]
    fn project_name_resolves_realpath_and_missing_project_falls_back() {
        let mut stores = Stores::new();
        stores
            .projects
            .upsert("app", "/paths/app", "/real/app", 1)
            .unwrap();
        stores
            .scopes
            .set(
                "oc_project",
                ScopeSettings {
                    project_name: Some("app".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        stores
            .workspaces
            .set("oc_missing", "/legacy/fallback")
            .unwrap();
        stores
            .scopes
            .set(
                "oc_missing",
                ScopeSettings {
                    project_name: Some("gone-project".into()),
                    ..Default::default()
                },
            )
            .unwrap();

        let profile = base_profile();
        let default_ws = PathBuf::from("/cli/default");
        let sources = stores.sources(&profile, &default_ws);

        let settings = sources.resolve("oc_project", false, None);
        assert_eq!(settings.cwd, PathBuf::from("/real/app"));
        assert_eq!(settings.project_name.as_deref(), Some("app"));
        assert!(settings.notices.is_empty(), "{:?}", settings.notices);

        let settings = sources.resolve("oc_missing", false, None);
        assert_eq!(settings.cwd, PathBuf::from("/legacy/fallback"));
        assert_eq!(settings.project_name, None);
        assert!(
            settings
                .notices
                .iter()
                .any(|notice| notice.contains("gone-project") && notice.contains("不存在"))
        );
    }

    #[test]
    fn default_project_is_used_and_bad_cwd_falls_back_with_notice() {
        let mut stores = Stores::new();
        stores
            .projects
            .upsert("app", "/paths/app", "/real/app", 1)
            .unwrap();
        let mut profile = profile_with_defaults(AgentKind::Claude, Some("app"), None, None);
        profile.extra.insert(
            "workspaces".into(),
            serde_json::json!({ "default": "/profile/ws" }),
        );
        stores
            .scopes
            .set(
                "oc_bad",
                ScopeSettings {
                    cwd: Some("relative/path".into()),
                    ..Default::default()
                },
            )
            .unwrap();

        let default_ws = PathBuf::from("/cli/default");
        let sources = stores.sources(&profile, &default_ws);

        // No scope settings: robot default project wins over workspace defaults.
        let settings = sources.resolve("oc_other", false, None);
        assert_eq!(settings.cwd, PathBuf::from("/real/app"));
        assert_eq!(settings.project_name.as_deref(), Some("app"));

        // Invalid scope cwd falls back to the same chain and records a notice.
        let settings = sources.resolve("oc_bad", false, None);
        assert_eq!(settings.cwd, PathBuf::from("/real/app"));
        assert!(
            settings
                .notices
                .iter()
                .any(|notice| notice.contains("工作目录无效"))
        );
    }

    #[test]
    fn workspace_fallback_chain_and_bad_cwd_without_default_project() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let workspaces =
            WorkspaceStore::load_with_default(root.join("workspaces.json"), "/store/default")
                .unwrap();
        let projects = ProjectStore::load(root.join("projects.json")).unwrap();
        let mut scopes = ScopeSettingsStore::load(root.join("scope-settings.json")).unwrap();
        scopes
            .set(
                "oc_bad",
                ScopeSettings {
                    cwd: Some("   ".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        let profile = base_profile();
        let default_ws = PathBuf::from("/cli/default");
        let sources = SettingsSources::new(&profile, &workspaces, &projects, &scopes, &default_ws);

        // Store default is used after a bad scope cwd, with a notice.
        let settings = sources.resolve("oc_bad", false, None);
        assert_eq!(settings.cwd, PathBuf::from("/store/default"));
        assert!(settings.has_notices());

        // A chat override in the legacy workspace store wins over its default.
        let mut workspaces = workspaces;
        workspaces.set("oc_chat", "/legacy/chat").unwrap();
        let sources = SettingsSources::new(&profile, &workspaces, &projects, &scopes, &default_ws);
        let settings = sources.resolve("oc_chat", false, None);
        assert_eq!(settings.cwd, PathBuf::from("/legacy/chat"));

        // Store without a default: profile workspaces.default, then CLI fallback.
        let mut profile = base_profile();
        profile.extra.insert(
            "workspaces".into(),
            serde_json::json!({ "default": "/profile/ws" }),
        );
        let empty_ws = WorkspaceStore::load(root.join("empty-workspaces.json")).unwrap();
        let sources = SettingsSources::new(&profile, &empty_ws, &projects, &scopes, &default_ws);
        let settings = sources.resolve("oc_fallback", false, None);
        assert_eq!(settings.cwd, PathBuf::from("/profile/ws"));

        let no_default_profile = base_profile();
        let sources = SettingsSources::new(
            &no_default_profile,
            &empty_ws,
            &projects,
            &scopes,
            &default_ws,
        );
        let settings = sources.resolve("oc_fallback", false, None);
        assert_eq!(settings.cwd, PathBuf::from("/cli/default"));
    }

    #[test]
    fn headless_ignores_interactive_scope_and_uses_robot_defaults() {
        let mut stores = Stores::new();
        stores
            .projects
            .upsert("interactive", "/paths/i", "/real/interactive", 1)
            .unwrap();
        stores
            .workspaces
            .set("comment:abc", "/doc/workspace")
            .unwrap();
        stores
            .scopes
            .set(
                "comment:abc",
                ScopeSettings {
                    project_name: Some("interactive".into()),
                    cwd: Some("/interactive/cwd".into()),
                    agent_id: Some(AgentKind::Claude),
                    model: Some("claude-sonnet-5".into()),
                    effort: Some("max".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        stores
            .scopes
            .set(
                "meeting:m1",
                ScopeSettings {
                    cwd: Some("/interactive/meeting".into()),
                    ..Default::default()
                },
            )
            .unwrap();

        let mut profile =
            profile_with_defaults(AgentKind::Codex, None, Some("gpt-5"), Some("high"));
        profile.preferences = Some(Preferences {
            model: Some("gpt-5-codex".into()),
            ..Default::default()
        });

        let default_ws = PathBuf::from("/cli/default");
        let sources = stores.sources(&profile, &default_ws);
        let settings = sources.resolve(
            "comment:abc",
            true,
            Some(&static_capabilities(AgentKind::Codex)),
        );
        assert!(settings.headless);
        assert_eq!(settings.agent, AgentKind::Codex);
        assert_eq!(settings.model.as_deref(), Some("gpt-5"));
        assert_eq!(settings.effort.as_deref(), Some("high"));
        assert_eq!(settings.cwd, PathBuf::from("/doc/workspace"));
        assert_eq!(settings.project_name, None);
        assert!(settings.notices.is_empty(), "{:?}", settings.notices);

        // Headless scope with no legacy workspace uses the profile default
        // project/workspace, still ignoring any interactive scope setting.
        let settings = sources.resolve("meeting:m1", true, None);
        assert_eq!(settings.agent, AgentKind::Codex);
        assert_eq!(settings.cwd, default_ws);
        assert_eq!(settings.project_name, None);
    }

    #[test]
    fn invalid_model_and_effort_fall_back_with_notices() {
        let mut stores = Stores::new();
        stores
            .scopes
            .set(
                "oc_1",
                ScopeSettings {
                    agent_id: Some(AgentKind::Claude),
                    model: Some("gone-model".into()),
                    effort: Some("gone-effort".into()),
                    ..Default::default()
                },
            )
            .unwrap();

        let profile = base_profile();
        let default_ws = PathBuf::from("/cli/default");
        let sources = stores.sources(&profile, &default_ws);

        // Without explicit capabilities Claude/Codex still validate against
        // their static tables.
        let settings = sources.resolve("oc_1", false, None);
        assert_eq!(settings.agent, AgentKind::Claude);
        assert_eq!(settings.model, None);
        assert_eq!(settings.effort, None);
        assert_eq!(settings.notices.len(), 2, "{:?}", settings.notices);
        assert!(
            settings
                .notices
                .iter()
                .any(|notice| notice.contains("gone-model"))
        );
        assert!(
            settings
                .notices
                .iter()
                .any(|notice| notice.contains("gone-effort"))
        );

        // Invalid scope value falls back to a valid profile default.
        let profile = profile_with_defaults(
            AgentKind::Claude,
            None,
            Some("claude-sonnet-5"),
            Some("high"),
        );
        let settings = stores.sources(&profile, &default_ws).resolve(
            "oc_1",
            false,
            Some(&static_capabilities(AgentKind::Claude)),
        );
        assert_eq!(settings.model.as_deref(), Some("claude-sonnet-5"));
        assert_eq!(settings.effort.as_deref(), Some("high"));
        assert!(
            settings
                .notices
                .iter()
                .any(|notice| notice.contains("gone-model"))
        );
    }

    #[test]
    fn explicit_default_bypasses_profile_default_and_opencode_values_pass_through() {
        let mut stores = Stores::new();
        stores
            .scopes
            .set(
                "oc_default",
                ScopeSettings {
                    agent_id: Some(AgentKind::Claude),
                    model: Some("DEFAULT".into()),
                    effort: Some(" default ".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        let profile = profile_with_defaults(
            AgentKind::Claude,
            None,
            Some("claude-sonnet-5"),
            Some("high"),
        );
        let default_ws = PathBuf::from("/cli/default");
        let settings = stores
            .sources(&profile, &default_ws)
            .resolve("oc_default", false, None);
        assert_eq!(settings.model, None);
        assert_eq!(settings.effort, None);
        assert!(settings.notices.is_empty(), "{:?}", settings.notices);

        // OpenCode values are dynamic; without cached capabilities they pass
        // through untouched instead of being rejected against default-only
        // static tables.
        stores
            .scopes
            .set(
                "oc_opencode",
                ScopeSettings {
                    agent_id: Some(AgentKind::Opencode),
                    model: Some("anthropic/claude-sonnet-5".into()),
                    effort: Some("high".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        let settings = stores
            .sources(&profile, &default_ws)
            .resolve("oc_opencode", false, None);
        assert_eq!(settings.agent, AgentKind::Opencode);
        assert_eq!(settings.model.as_deref(), Some("anthropic/claude-sonnet-5"));
        assert_eq!(settings.effort.as_deref(), Some("high"));
        assert!(settings.notices.is_empty(), "{:?}", settings.notices);
    }

    #[test]
    fn migrate_legacy_state_migrates_and_is_idempotent() {
        let mut stores = Stores::new();
        stores.workspaces.save_named("app", "/legacy/app").unwrap();
        stores
            .workspaces
            .save_named("docs", "/legacy/docs")
            .unwrap();
        stores.workspaces.set("oc_1", "/legacy/chat1").unwrap();
        stores.workspaces.set("oc_2", "/legacy/chat2").unwrap();
        stores
            .scopes
            .set(
                "oc_2",
                ScopeSettings {
                    cwd: Some("/new/chat2".into()),
                    agent_id: Some(AgentKind::Codex),
                    model: Some("gpt-5".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        stores
            .sessions
            .set("oc_1", "sess-1", "/legacy/chat1")
            .unwrap();
        stores
            .sessions
            .set_agent("oc_3", AgentKind::Codex, "sess-3", "/work")
            .unwrap();

        let profile = profile_with_defaults(AgentKind::Opencode, None, None, None);
        let report = migrate_legacy_state(
            &profile,
            &stores.workspaces,
            &mut stores.projects,
            &mut stores.scopes,
            &mut stores.sessions,
        );
        assert!(report.changed());
        assert_eq!(report.projects_added, vec!["app", "docs"]);
        assert!(report.project_conflicts.is_empty());
        assert_eq!(report.scopes_updated, vec!["oc_1"]);
        assert_eq!(report.sessions_updated, 1);
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);

        let app = stores.projects.get("app").expect("app project");
        assert_eq!(app.path, "/legacy/app");
        assert_eq!(app.realpath, "/legacy/app");
        let docs = stores.projects.get("docs").expect("docs project");
        assert_eq!(docs.path, "/legacy/docs");

        let oc_1 = stores.scopes.get("oc_1").expect("migrated scope");
        assert_eq!(oc_1.cwd.as_deref(), Some("/legacy/chat1"));
        let oc_2 = stores.scopes.get("oc_2").expect("existing scope");
        assert_eq!(oc_2.cwd.as_deref(), Some("/new/chat2"));
        assert_eq!(oc_2.agent_id, Some(AgentKind::Codex));
        assert_eq!(oc_2.model.as_deref(), Some("gpt-5"));

        assert_eq!(
            stores.sessions.raw("oc_1").unwrap().agent_id,
            Some(AgentKind::Opencode)
        );
        assert_eq!(
            stores.sessions.raw("oc_3").unwrap().agent_id,
            Some(AgentKind::Codex)
        );

        // Simulate the caller's save after a changed report.
        stores.sessions.save().unwrap();

        // Second run is a no-op and reports no changes.
        let report = migrate_legacy_state(
            &profile,
            &stores.workspaces,
            &mut stores.projects,
            &mut stores.scopes,
            &mut stores.sessions,
        );
        assert!(!report.changed());
        assert!(report.projects_added.is_empty());
        assert!(report.project_conflicts.is_empty());
        assert!(report.scopes_updated.is_empty());
        assert_eq!(report.sessions_updated, 0);
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);

        let reloaded_projects = ProjectStore::load(stores.projects.path()).unwrap();
        assert_eq!(reloaded_projects.list().len(), 2);
        let reloaded_scopes = ScopeSettingsStore::load(stores.scopes.path()).unwrap();
        assert_eq!(reloaded_scopes.entries().len(), 2);
        let reloaded_sessions = SessionStore::load(stores.sessions.path()).unwrap();
        assert_eq!(
            reloaded_sessions.raw("oc_1").unwrap().agent_id,
            Some(AgentKind::Opencode)
        );
    }

    #[test]
    fn migration_keeps_existing_project_on_name_conflict_and_skips_invalid_names() {
        let mut stores = Stores::new();
        stores
            .projects
            .upsert("app", "/existing/app", "/existing/realapp", 1)
            .unwrap();
        stores
            .workspaces
            .save_named("app", "/legacy/other")
            .unwrap();
        stores
            .workspaces
            .save_named("bad/name", "/legacy/bad")
            .unwrap();
        stores
            .workspaces
            .save_named("docs", "/legacy/docs")
            .unwrap();

        let profile = base_profile();
        let report = migrate_legacy_state(
            &profile,
            &stores.workspaces,
            &mut stores.projects,
            &mut stores.scopes,
            &mut stores.sessions,
        );
        assert!(report.changed());
        assert_eq!(report.projects_added, vec!["docs"]);
        assert_eq!(report.project_conflicts.len(), 1);
        let conflict = &report.project_conflicts[0];
        assert_eq!(conflict.name, "app");
        assert_eq!(conflict.existing_path, "/existing/app");
        assert_eq!(conflict.legacy_path, "/legacy/other");
        assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
        assert!(report.warnings[0].contains("bad/name"));

        let app = stores.projects.get("app").expect("existing app");
        assert_eq!(app.path, "/existing/app");
        assert_eq!(app.realpath, "/existing/realapp");
        assert!(stores.projects.get("bad/name").is_none());
        assert!(stores.projects.get("docs").is_some());

        // A repeat run still reports the conflict but has no persisted changes.
        let report = migrate_legacy_state(
            &profile,
            &stores.workspaces,
            &mut stores.projects,
            &mut stores.scopes,
            &mut stores.sessions,
        );
        assert!(!report.changed());
        assert_eq!(report.project_conflicts.len(), 1);
        assert_eq!(report.projects_added.len(), 0);
    }

    #[test]
    fn migration_preserves_existing_scope_fields_when_filling_missing_cwd() {
        let mut stores = Stores::new();
        stores.workspaces.set("oc_1", "/legacy/chat1").unwrap();
        stores
            .scopes
            .set(
                "oc_1",
                ScopeSettings {
                    agent_id: Some(AgentKind::Claude),
                    model: Some("claude-sonnet-5".into()),
                    effort: Some("high".into()),
                    created_by: Some("ou_admin".into()),
                    ..Default::default()
                },
            )
            .unwrap();

        let profile = base_profile();
        let report = migrate_legacy_state(
            &profile,
            &stores.workspaces,
            &mut stores.projects,
            &mut stores.scopes,
            &mut stores.sessions,
        );
        assert_eq!(report.scopes_updated, vec!["oc_1"]);
        let settings = stores.scopes.get("oc_1").unwrap();
        assert_eq!(settings.cwd.as_deref(), Some("/legacy/chat1"));
        assert_eq!(settings.agent_id, Some(AgentKind::Claude));
        assert_eq!(settings.model.as_deref(), Some("claude-sonnet-5"));
        assert_eq!(settings.effort.as_deref(), Some("high"));
        assert_eq!(settings.created_by.as_deref(), Some("ou_admin"));

        // Project file should not be touched when there are no named aliases.
        assert!(!path_exists(stores.projects.path()));
    }

    fn path_exists(path: &Path) -> bool {
        fs::metadata(path).is_ok()
    }

    #[test]
    fn migration_canonicalizes_existing_legacy_paths() {
        let mut stores = Stores::new();
        let dir = tempfile::tempdir().unwrap();
        let project_dir = dir.path().join("project");
        fs::create_dir_all(&project_dir).unwrap();
        let legacy = project_dir.to_string_lossy().into_owned();
        stores.workspaces.save_named("app", &legacy).unwrap();

        let profile = base_profile();
        let report = migrate_legacy_state(
            &profile,
            &stores.workspaces,
            &mut stores.projects,
            &mut stores.scopes,
            &mut stores.sessions,
        );
        assert_eq!(report.projects_added, vec!["app"]);
        let app = stores.projects.get("app").unwrap();
        assert_eq!(app.path, legacy);
        assert_eq!(
            app.realpath,
            project_dir.canonicalize().unwrap().to_string_lossy()
        );

        // Same target under a non-canonical path is not a conflict.
        let report = migrate_legacy_state(
            &profile,
            &stores.workspaces,
            &mut stores.projects,
            &mut stores.scopes,
            &mut stores.sessions,
        );
        assert!(report.project_conflicts.is_empty());
        assert!(!report.changed());
    }
}
