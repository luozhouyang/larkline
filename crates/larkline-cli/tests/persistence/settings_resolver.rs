//! Effective-settings resolver and legacy-migration tests over file stores.

use std::path::{Path, PathBuf};

use larkline_contract::model::scope_settings::ScopeSettings;
use larkline_core::settings::SettingsSources;
use larkline_i18n::Localizer;
use larkline_kernel::config::{AgentsConfig, Preferences, SessionDefaults};
use larkline_kernel::config::{ProfileConfig, ProviderId};
use larkline_kernel::domain::capabilities::static_capabilities;
use larkline_persistence::{
    ProjectStore, ScopeSettingsStore, SessionStore, WorkspaceStore, migrate_legacy_state,
};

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

    fn path(&self, name: &str) -> PathBuf {
        self._dir.path().join(name)
    }

    fn text(&self, name: &str) -> String {
        self.path(name).to_string_lossy().into_owned()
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
    agent: ProviderId,
    project: Option<&str>,
    model: Option<&str>,
    effort: Option<&str>,
) -> ProfileConfig {
    ProfileConfig {
        agent_kind: ProviderId::new("claude"),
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
    let mut profile =
        profile_with_defaults(ProviderId::new("codex"), None, Some("gpt-5"), Some("low"));
    // Legacy fallback should lose to both scope overrides and defaults.
    profile.preferences = Some(Preferences {
        model: Some("gpt-5-codex".into()),
        ..Default::default()
    });
    let legacy_ws = stores.text("legacy-ws");
    let project_path = stores.text("paths-app");
    let project_real = stores.text("real-app");
    let scope_cwd = stores.text("scope-cwd");
    stores.workspaces.set("oc_1", &legacy_ws).unwrap();
    stores
        .projects
        .upsert("app", &project_path, &project_real, 1)
        .unwrap();
    stores
        .scopes
        .set(
            "oc_1",
            ScopeSettings {
                project_name: Some("app".into()),
                cwd: Some(scope_cwd.clone()),
                agent_id: Some(ProviderId::new("claude")),
                model: Some("claude-sonnet-5".into()),
                effort: Some("max".into()),
                ..Default::default()
            },
        )
        .unwrap();

    let default_ws = stores.path("cli-default");
    let settings = stores.sources(&profile, &default_ws).resolve(
        "oc_1",
        false,
        Some(&static_capabilities(
            ProviderId::new("claude"),
            Localizer::zh(),
        )),
    );
    assert_eq!(settings.agent, ProviderId::new("claude"));
    assert_eq!(settings.model.as_deref(), Some("claude-sonnet-5"));
    assert_eq!(settings.effort.as_deref(), Some("max"));
    assert_eq!(settings.cwd, PathBuf::from(&scope_cwd));
    assert_eq!(settings.project_name.as_deref(), Some("app"));
    assert!(!settings.headless);
    assert!(settings.notices.is_empty(), "{:?}", settings.notices);
}

#[test]
fn profile_defaults_apply_and_legacy_agent_model_fill_gaps() {
    let mut stores = Stores::new();
    let legacy_ws = stores.text("legacy-ws");
    stores.workspaces.set("oc_legacy", &legacy_ws).unwrap();

    // New defaults take precedence over legacy preferences.model.
    let mut profile = profile_with_defaults(
        ProviderId::new("codex"),
        None,
        Some("gpt-5-codex"),
        Some("high"),
    );
    profile.agent_kind = ProviderId::new("claude");
    profile.preferences = Some(Preferences {
        model: Some("gpt-5".into()),
        ..Default::default()
    });
    let default_ws = stores.path("cli-default");
    let settings = stores.sources(&profile, &default_ws).resolve(
        "oc_legacy",
        false,
        Some(&static_capabilities(
            ProviderId::new("codex"),
            Localizer::zh(),
        )),
    );
    assert_eq!(settings.agent, ProviderId::new("codex"));
    assert_eq!(settings.model.as_deref(), Some("gpt-5-codex"));
    assert_eq!(settings.effort.as_deref(), Some("high"));
    assert_eq!(settings.cwd, PathBuf::from(&legacy_ws));

    // Legacy profile with no defaults: agent_kind and preferences.model.
    let legacy = ProfileConfig {
        agent_kind: ProviderId::new("codex"),
        preferences: Some(Preferences {
            model: Some("gpt-5".into()),
            ..Default::default()
        }),
        ..ProfileConfig::default()
    };
    let settings = stores.sources(&legacy, &default_ws).resolve(
        "oc_legacy",
        false,
        Some(&static_capabilities(
            ProviderId::new("codex"),
            Localizer::zh(),
        )),
    );
    assert_eq!(settings.agent, ProviderId::new("codex"));
    assert_eq!(settings.model.as_deref(), Some("gpt-5"));
    assert_eq!(settings.effort, None);
    assert_eq!(settings.cwd, PathBuf::from(&legacy_ws));
}

#[test]
fn disabled_scope_agent_falls_back_to_profile_default_with_notice() {
    let mut stores = Stores::new();
    let mut profile = profile_with_defaults(ProviderId::new("claude"), None, None, None);
    profile.agents = Some(AgentsConfig {
        enabled: Some(vec![ProviderId::new("claude")]),
        binaries: None,
        ..Default::default()
    });
    stores
        .scopes
        .set(
            "oc_1",
            ScopeSettings {
                agent_id: Some(ProviderId::new("codex")),
                ..Default::default()
            },
        )
        .unwrap();
    let default_ws = PathBuf::from("/cli/default");
    let settings = stores.sources(&profile, &default_ws).resolve(
        "oc_1",
        false,
        Some(&static_capabilities(
            ProviderId::new("claude"),
            Localizer::zh(),
        )),
    );
    assert_eq!(settings.agent, ProviderId::new("claude"));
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
    let project_path = stores.text("paths-app");
    let project_real = stores.text("real-app");
    let legacy_fallback = stores.text("legacy-fallback");
    stores
        .projects
        .upsert("app", &project_path, &project_real, 1)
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
        .set("oc_missing", &legacy_fallback)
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
    let default_ws = stores.path("cli-default");
    let sources = stores.sources(&profile, &default_ws);

    let settings = sources.resolve("oc_project", false, None);
    assert_eq!(settings.cwd, PathBuf::from(&project_real));
    assert_eq!(settings.project_name.as_deref(), Some("app"));
    assert!(settings.notices.is_empty(), "{:?}", settings.notices);

    let settings = sources.resolve("oc_missing", false, None);
    assert_eq!(settings.cwd, PathBuf::from(&legacy_fallback));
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
    let project_path = stores.text("paths-app");
    let project_real = stores.text("real-app");
    let profile_ws = stores.text("profile-ws");
    stores
        .projects
        .upsert("app", &project_path, &project_real, 1)
        .unwrap();
    let mut profile = profile_with_defaults(ProviderId::new("claude"), Some("app"), None, None);
    profile.extra.insert(
        "workspaces".into(),
        serde_json::json!({ "default": profile_ws }),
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

    let default_ws = stores.path("cli-default");
    let sources = stores.sources(&profile, &default_ws);

    // No scope settings: robot default project wins over workspace defaults.
    let settings = sources.resolve("oc_other", false, None);
    assert_eq!(settings.cwd, PathBuf::from(&project_real));
    assert_eq!(settings.project_name.as_deref(), Some("app"));

    // Invalid scope cwd falls back to the same chain and records a notice.
    let settings = sources.resolve("oc_bad", false, None);
    assert_eq!(settings.cwd, PathBuf::from(&project_real));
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
    let store_default = root.join("store-default");
    let store_default_text = store_default.to_string_lossy().into_owned();
    let workspaces =
        WorkspaceStore::load_with_default(root.join("workspaces.json"), store_default_text)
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
    let default_ws = root.join("cli-default");
    let sources = SettingsSources::new(&profile, &workspaces, &projects, &scopes, &default_ws);

    // Store default is used after a bad scope cwd, with a notice.
    let settings = sources.resolve("oc_bad", false, None);
    assert_eq!(settings.cwd, store_default);
    assert!(settings.has_notices());

    // A chat override in the legacy workspace store wins over its default.
    let mut workspaces = workspaces;
    let legacy_chat = root.join("legacy-chat");
    let legacy_chat_text = legacy_chat.to_string_lossy().into_owned();
    workspaces.set("oc_chat", legacy_chat_text).unwrap();
    let sources = SettingsSources::new(&profile, &workspaces, &projects, &scopes, &default_ws);
    let settings = sources.resolve("oc_chat", false, None);
    assert_eq!(settings.cwd, legacy_chat);

    // Store without a default: profile workspaces.default, then CLI fallback.
    let mut profile = base_profile();
    let profile_ws = root.join("profile-ws");
    profile.extra.insert(
        "workspaces".into(),
        serde_json::json!({ "default": profile_ws.to_string_lossy() }),
    );
    let empty_ws = WorkspaceStore::load(root.join("empty-workspaces.json")).unwrap();
    let sources = SettingsSources::new(&profile, &empty_ws, &projects, &scopes, &default_ws);
    let settings = sources.resolve("oc_fallback", false, None);
    assert_eq!(settings.cwd, profile_ws);

    let no_default_profile = base_profile();
    let sources = SettingsSources::new(
        &no_default_profile,
        &empty_ws,
        &projects,
        &scopes,
        &default_ws,
    );
    let settings = sources.resolve("oc_fallback", false, None);
    assert_eq!(settings.cwd, default_ws);
}

#[test]
fn headless_ignores_interactive_scope_and_uses_robot_defaults() {
    let mut stores = Stores::new();
    let interactive_path = stores.text("paths-i");
    let interactive_real = stores.text("real-interactive");
    let doc_workspace = stores.text("doc-workspace");
    let interactive_cwd = stores.text("interactive-cwd");
    stores
        .projects
        .upsert("interactive", &interactive_path, &interactive_real, 1)
        .unwrap();
    stores
        .workspaces
        .set("comment:abc", &doc_workspace)
        .unwrap();
    stores
        .scopes
        .set(
            "comment:abc",
            ScopeSettings {
                project_name: Some("interactive".into()),
                cwd: Some(interactive_cwd),
                agent_id: Some(ProviderId::new("claude")),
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
        profile_with_defaults(ProviderId::new("codex"), None, Some("gpt-5"), Some("high"));
    profile.preferences = Some(Preferences {
        model: Some("gpt-5-codex".into()),
        ..Default::default()
    });

    let default_ws = stores.path("cli-default");
    let sources = stores.sources(&profile, &default_ws);
    let settings = sources.resolve(
        "comment:abc",
        true,
        Some(&static_capabilities(
            ProviderId::new("codex"),
            Localizer::zh(),
        )),
    );
    assert!(settings.headless);
    assert_eq!(settings.agent, ProviderId::new("codex"));
    assert_eq!(settings.model.as_deref(), Some("gpt-5"));
    assert_eq!(settings.effort.as_deref(), Some("high"));
    assert_eq!(settings.cwd, PathBuf::from(&doc_workspace));
    assert_eq!(settings.project_name, None);
    assert!(settings.notices.is_empty(), "{:?}", settings.notices);

    // Headless scope with no legacy workspace uses the profile default
    // project/workspace, still ignoring any interactive scope setting.
    let settings = sources.resolve("meeting:m1", true, None);
    assert_eq!(settings.agent, ProviderId::new("codex"));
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
                agent_id: Some(ProviderId::new("claude")),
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
    assert_eq!(settings.agent, ProviderId::new("claude"));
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
        ProviderId::new("claude"),
        None,
        Some("claude-sonnet-5"),
        Some("high"),
    );
    let settings = stores.sources(&profile, &default_ws).resolve(
        "oc_1",
        false,
        Some(&static_capabilities(
            ProviderId::new("claude"),
            Localizer::zh(),
        )),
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
                agent_id: Some(ProviderId::new("claude")),
                model: Some("DEFAULT".into()),
                effort: Some(" default ".into()),
                ..Default::default()
            },
        )
        .unwrap();
    let profile = profile_with_defaults(
        ProviderId::new("claude"),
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
                agent_id: Some(ProviderId::new("opencode")),
                model: Some("anthropic/claude-sonnet-5".into()),
                effort: Some("high".into()),
                ..Default::default()
            },
        )
        .unwrap();
    let settings = stores
        .sources(&profile, &default_ws)
        .resolve("oc_opencode", false, None);
    assert_eq!(settings.agent, ProviderId::new("opencode"));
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
                agent_id: Some(ProviderId::new("codex")),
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
        .set_agent("oc_3", ProviderId::new("codex"), "sess-3", "/work")
        .unwrap();

    let profile = profile_with_defaults(ProviderId::new("opencode"), None, None, None);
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
    assert_eq!(oc_2.agent_id, Some(ProviderId::new("codex")));
    assert_eq!(oc_2.model.as_deref(), Some("gpt-5"));

    assert_eq!(
        stores.sessions.raw("oc_1").unwrap().agent_id,
        Some(ProviderId::new("opencode"))
    );
    assert_eq!(
        stores.sessions.raw("oc_3").unwrap().agent_id,
        Some(ProviderId::new("codex"))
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
        Some(ProviderId::new("opencode"))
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
                agent_id: Some(ProviderId::new("claude")),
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
    assert_eq!(settings.agent_id, Some(ProviderId::new("claude")));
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
