//! Effective session settings resolution (pure).
//!
//! Resolution is pure and synchronous: callers provide read-only views over
//! the profile, workspaces, projects and per-scope settings plus (optionally)
//! the effective agent's capabilities. The precedence for an interactive IM
//! scope is:
//!
//! 1. per-scope settings entry;
//! 2. profile `defaults` / legacy `agentKind` + `preferences.model`;
//! 3. legacy workspace cwd, default project, profile default workspace,
//!    then the caller-provided default workspace directory.
//!
//! Headless callers (document comments, meetings) ignore interactive scope
//! overrides for agent/model/effort and use the robot defaults; their cwd still
//! prefers the legacy document/meeting scope workspace.

use std::path::{Path, PathBuf};

use larkline_kernel::config::{AgentKind, ProfileConfig};

use crate::domain::capabilities::{
    AgentCapabilities, normalize_selection_value, static_capabilities,
};
use crate::domain::project::ProjectEntry;
use crate::domain::scope_settings::ScopeSettings;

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

/// Stores and profile data consulted by the effective-settings resolver.
#[derive(Clone, Copy)]
pub struct SettingsSources<'a> {
    pub profile: &'a ProfileConfig,
    pub workspaces: &'a dyn WorkspaceView,
    pub projects: &'a dyn ProjectView,
    pub scope_settings: &'a dyn ScopeSettingsView,
    pub default_workspace_dir: &'a Path,
}

impl<'a> SettingsSources<'a> {
    pub fn new(
        profile: &'a ProfileConfig,
        workspaces: &'a dyn WorkspaceView,
        projects: &'a dyn ProjectView,
        scope_settings: &'a dyn ScopeSettingsView,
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
