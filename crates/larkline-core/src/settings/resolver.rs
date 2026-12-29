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

use larkline_contract::model::scope_settings::ScopeSettings;
use larkline_contract::model::settings::{
    EffectiveSessionSettings, ProjectView, ScopeSettingsView, WorkspaceView,
    profile_default_workspace,
};
use larkline_i18n::Localizer;
use larkline_kernel::config::{ProfileConfig, ProviderId};
use larkline_kernel::domain::capabilities::{
    AgentCapabilities, normalize_selection_value, static_capabilities,
};

/// Stores and profile data consulted by the effective-settings resolver.
#[derive(Clone, Copy)]
pub struct SettingsSources<'a> {
    pub profile: &'a ProfileConfig,
    pub workspaces: &'a dyn WorkspaceView,
    pub projects: &'a dyn ProjectView,
    pub scope_settings: &'a dyn ScopeSettingsView,
    pub default_workspace_dir: &'a Path,
    /// Display locale for resolver notices; defaults to the profile setting.
    pub locale: Localizer,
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
            locale: Localizer::new(profile.display_locale()),
        }
    }

    /// Override the locale used for resolver notices.
    pub fn with_locale(mut self, locale: Localizer) -> Self {
        self.locale = locale;
        self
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
        let locale = scope_entry
            .and_then(|settings| settings.display_locale)
            .map(Localizer::new)
            .unwrap_or(self.locale);
        let mut notices = Vec::new();

        let default_agent = self.profile.default_agent();
        let agent = match scope_entry.and_then(|settings| settings.agent_id) {
            Some(selected) if !self.profile.enabled_agents().contains(&selected) => {
                notices.push(larkline_i18n::tr!(
                    locale,
                    "settings.notice.agent_disabled",
                    selected = selected.display_name(),
                    fallback = default_agent.display_name()
                ));
                default_agent
            }
            Some(selected) => selected,
            None => default_agent,
        };

        let (project_name, cwd) = self.resolve_location(scope, scope_entry, &mut notices, locale);

        let static_caps = capabilities
            .is_none()
            .then(|| static_capabilities(agent, locale));
        let effective_caps = capabilities.or(static_caps.as_ref());
        let catalog = larkline_kernel::provider_catalog::ProviderCatalog::effective(self.profile);
        let static_validation = catalog
            .get(&agent)
            .map(|definition| {
                definition.capability_baseline.validation
                    == larkline_kernel::provider_catalog::OptionValidation::Static
            })
            .unwrap_or(true);
        let validate_options = capabilities.is_some() || static_validation;
        let caps = if validate_options {
            effective_caps
        } else {
            None
        };

        let scope_model = scope_entry.and_then(|settings| settings.model.as_deref());
        let scope_effort = scope_entry.and_then(|settings| settings.effort.as_deref());
        let model = pick_option(PickOption {
            scope_value: scope_model,
            profile_value: self.profile.default_model(),
            capabilities: caps,
            validate: validate_options,
            is_model: true,
            locale,
            label_key: "settings.label.model",
            agent,
            notices: &mut notices,
        });
        let effort = pick_option(PickOption {
            scope_value: scope_effort,
            profile_value: self.profile.default_effort(),
            capabilities: caps,
            validate: validate_options,
            is_model: false,
            locale,
            label_key: "settings.label.effort",
            agent,
            notices: &mut notices,
        });

        EffectiveSessionSettings {
            project_name,
            cwd,
            agent,
            model,
            effort,
            headless,
            plan_mode: scope_entry
                .and_then(|settings| settings.plan_mode)
                .unwrap_or(false),
            permission_mode: scope_entry.and_then(|settings| settings.permission_mode),
            pr_ref: scope_entry.and_then(|settings| settings.pr_ref.clone()),
            notices,
        }
    }

    fn resolve_location(
        &self,
        scope: &str,
        scope_entry: Option<&ScopeSettings>,
        notices: &mut Vec<String>,
        locale: Localizer,
    ) -> (Option<String>, PathBuf) {
        let mut project_name = None;
        let mut scope_cwd = None;

        if let Some(settings) = scope_entry {
            if let Some(raw) = settings.cwd.as_deref() {
                match parse_cwd_candidate(raw) {
                    Some(path) => scope_cwd = Some(path),
                    None => notices.push(larkline_i18n::tr!(
                        locale,
                        "settings.notice.scope_cwd_invalid",
                        raw = raw
                    )),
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
                                None => notices.push(larkline_i18n::tr!(
                                    locale,
                                    "settings.notice.project_path_invalid",
                                    name = name
                                )),
                            }
                        } else {
                            project_name = Some(project.name.clone());
                        }
                    }
                    None => {
                        notices.push(larkline_i18n::tr!(
                            locale,
                            "settings.notice.project_missing",
                            name = name
                        ));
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
                None => notices.push(larkline_i18n::tr!(
                    locale,
                    "settings.notice.legacy_cwd_invalid",
                    raw = raw
                )),
            }
        }

        // Robot default project (`defaults.project`), by saved name or path.
        if let Some(default_project) = self.profile.default_project() {
            if let Some(project) = self.projects.get(default_project) {
                match parse_cwd_candidate(&project.realpath) {
                    Some(path) => return (Some(project.name.clone()), path),
                    None => notices.push(larkline_i18n::tr!(
                        locale,
                        "settings.notice.default_project_path_invalid",
                        default_project = default_project
                    )),
                }
            } else if let Some(path) = parse_cwd_candidate(default_project) {
                return (None, path);
            } else {
                notices.push(larkline_i18n::tr!(
                    locale,
                    "settings.notice.default_project_missing",
                    default_project = default_project
                ));
            }
        }

        // Store default / `workspaces.default` / CLI-provided default.
        if let Some(raw) = self.workspaces.default_dir() {
            match parse_cwd_candidate(raw) {
                Some(path) => return (None, path),
                None => notices.push(larkline_i18n::tr!(
                    locale,
                    "settings.notice.default_cwd_invalid",
                    raw = raw
                )),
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

struct PickOption<'a> {
    scope_value: Option<&'a str>,
    profile_value: Option<&'a str>,
    capabilities: Option<&'a AgentCapabilities>,
    validate: bool,
    is_model: bool,
    locale: Localizer,
    label_key: &'a str,
    agent: ProviderId,
    notices: &'a mut Vec<String>,
}

fn pick_option(context: PickOption<'_>) -> Option<String> {
    let PickOption {
        scope_value,
        profile_value,
        capabilities,
        validate,
        is_model,
        locale,
        label_key,
        agent,
        notices,
    } = context;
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
            let label = locale.t(label_key, &[]);
            notices.push(larkline_i18n::tr!(
                locale,
                "settings.notice.scope_option_unavailable",
                label = label,
                value = value,
                agent = agent.display_name()
            ));
        }
    }

    // Operator-configured profile defaults may use provider-specific model
    // aliases (for example local gateway/magpie aliases) that are not part of
    // the built-in static capability table. Scope overrides selected through
    // `/session model|effort` are still validated above.
    let raw = profile_value?;
    normalize_selection_value(raw)
}
