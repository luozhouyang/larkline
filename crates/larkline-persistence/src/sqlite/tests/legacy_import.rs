use super::*;

#[tokio::test]
async fn legacy_import_dry_run_validates_then_imports_without_touching_files() {
    use larkline_contract::ports::durable::{
        AgentSessionRepository, ConversationRepository, WorkspaceRecordRepository,
    };
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let profile_dir = root.join("profiles").join("bot");
    fs::create_dir_all(&profile_dir).unwrap();
    let work_dir = root.join("work");
    let project_dir = root.join("project");
    fs::create_dir_all(&work_dir).unwrap();
    fs::create_dir_all(&project_dir).unwrap();
    let work_dir = fs::canonicalize(&work_dir).unwrap();
    let project_dir = fs::canonicalize(&project_dir).unwrap();
    let work_path = work_dir.to_string_lossy().to_string();
    let project_path = project_dir.to_string_lossy().to_string();

    let config_json = json!({
        "schemaVersion": 2,
        "activeProfile": "bot",
        "profiles": {
            "bot": {
                "agentKind": "claude",
                "accounts": {
                    "app": {
                        "id": "cli_test",
                        "secret": "super-secret-value"
                    }
                },
                "workspaces": {
                    "default": work_path
                }
            }
        }
    });
    let sessions_json = json!({
        "oc_chat": {
            "sessionId": "native-123",
            "cwd": work_path,
            "agentId": "codex",
            "updatedAt": 1_700_000_000_000u64
        }
    });
    let workspaces_json = json!({
        "chats": { "oc_chat": { "cwd": work_path } },
        "named": { "proj": project_path }
    });

    let config_path = root.join("config.json");
    let sessions_path = profile_dir.join("sessions.json");
    let workspaces_path = profile_dir.join("workspaces.json");
    fs::write(
        &config_path,
        serde_json::to_vec_pretty(&config_json).unwrap(),
    )
    .unwrap();
    fs::write(
        &sessions_path,
        serde_json::to_vec_pretty(&sessions_json).unwrap(),
    )
    .unwrap();
    fs::write(
        &workspaces_path,
        serde_json::to_vec_pretty(&workspaces_json).unwrap(),
    )
    .unwrap();

    let before_sessions = fs::read(&sessions_path).unwrap();
    let before_workspaces = fs::read(&workspaces_path).unwrap();
    let before_config = fs::read(&config_path).unwrap();

    // Plan and validation work independently of the database.
    let plan = plan_legacy_import(
        root,
        "bot",
        larkline_kernel::config::ProviderId::new("claude"),
    )
    .unwrap();
    assert_eq!(plan.profile_id, "bot");
    assert_eq!(plan.sessions.len(), 1);
    assert_eq!(plan.conversations.len(), 1);
    assert_eq!(plan.agent_sessions.len(), 1);
    assert!(plan.workspaces.len() >= 2);
    let validation = validate_legacy_import(&plan);
    assert!(validation.is_ok(), "plan issues: {:?}", validation.issues);
    let plan_json = serde_json::to_string(&plan.profile_config).unwrap();
    assert!(!plan_json.contains("super-secret-value"));

    // Dry run leaves the SQLite database untouched.
    let store = SqliteStore::open_in_memory().unwrap();
    let dry = import_legacy_state(
        &store,
        root,
        "bot",
        true,
        larkline_kernel::config::ProviderId::new("claude"),
    )
    .unwrap();
    assert!(dry.dry_run);
    assert_eq!(dry.profiles_planned, 1);
    assert_eq!(dry.profiles_imported, 0);
    assert_eq!(dry.sessions_planned, 1);
    assert_eq!(dry.sessions_imported, 0);
    assert!(store.list_profile_configs().unwrap().is_empty());
    assert!(
        store
            .get_session_record(&SessionId::new("legacy-session:bot:oc_chat"))
            .unwrap()
            .is_none()
    );
    assert!(
        WorkspaceRecordRepository::list_by_profile(&store, &ProfileId::new("bot"))
            .await
            .unwrap()
            .is_empty()
    );

    // Real import writes normalized rows transactionally.
    let report = import_legacy_state(
        &store,
        root,
        "bot",
        false,
        larkline_kernel::config::ProviderId::new("claude"),
    )
    .unwrap();
    assert!(!report.dry_run);
    assert_eq!(report.profiles_imported, 1);
    assert_eq!(report.sessions_imported, 1);
    assert_eq!(report.conversations_imported, 1);
    assert_eq!(report.agent_sessions_imported, 1);
    assert_eq!(report.workspaces_imported, report.workspaces_planned);

    let stored_profile = store.get_profile_config("bot").unwrap().unwrap();
    let stored_json = serde_json::to_string(&stored_profile.config).unwrap();
    assert!(!stored_json.contains("super-secret-value"));
    assert!(!stored_json.contains("\"secrets\""));

    let session = store
        .get_session_record(&SessionId::new("legacy-session:bot:oc_chat"))
        .unwrap()
        .unwrap();
    assert_eq!(session.active_provider, ProviderId::new("codex"));
    assert_eq!(
        ConversationRepository::list_by_profile(&store, &ProfileId::new("bot"))
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        WorkspaceRecordRepository::list_by_profile(&store, &ProfileId::new("bot"))
            .await
            .unwrap()
            .len(),
        report.workspaces_planned
    );
    let agent_sessions = AgentSessionRepository::list_by_session(
        &store,
        &SessionId::new("legacy-session:bot:oc_chat"),
    )
    .await
    .unwrap();
    assert_eq!(agent_sessions.len(), 1);
    assert_eq!(
        agent_sessions[0].native_session_id.as_deref(),
        Some("native-123")
    );
    assert_eq!(agent_sessions[0].resumability, Resumability::Resumable);

    // Legacy files remain untouched and usable.
    assert_eq!(fs::read(&sessions_path).unwrap(), before_sessions);
    assert_eq!(fs::read(&workspaces_path).unwrap(), before_workspaces);
    assert_eq!(fs::read(&config_path).unwrap(), before_config);
    assert!(Path::new(&sessions_path).exists());
}

#[test]
fn legacy_import_validation_rejects_secret_fields() {
    let mut plan = super::super::legacy::LegacyImportPlan {
        profile_id: "bot".to_string(),
        profile_name: "bot".to_string(),
        profile_config: Some(json!({
            "accounts": { "app": { "secret": "literal-secret" } }
        })),
        ..Default::default()
    };
    let validation = validate_legacy_import(&plan);
    assert!(!validation.is_ok());

    // Reference object is allowed and not treated as a literal secret.
    plan.profile_config = Some(json!({
        "accounts": { "app": { "secret": { "source": "exec", "provider": "bridge", "id": "app-secret" } } }
    }));
    assert!(validate_legacy_import(&plan).is_ok());

    // Extended denylist: api_key/password/cookie etc. and SecretRef extra
    // fields are rejected.
    for config in [
        json!({"accounts": { "app": { "api_key": "literal" } }}),
        json!({"password": "literal"}),
        json!({"headers": {"Cookie": "session=abc"}}),
        json!({"app": "Authorization: Bearer leaked-token"}),
        json!({"accounts": { "app": { "secret": {
            "source": "exec", "provider": "bridge", "id": "s", "leak": "x"
        } } }}),
    ] {
        plan.profile_config = Some(config);
        assert!(!validate_legacy_import(&plan).is_ok());
    }
}

#[test]
fn profile_config_scrub_redacts_extended_denylist_and_trims_secret_refs() {
    let store = SqliteStore::open_in_memory().unwrap();
    store
        .upsert_profile_config(
            "bot",
            "bot",
            &json!({
                "agentKind": "claude",
                "accounts": {
                    "app": {
                        "id": "cli_test",
                        "secret": {
                            "source": "exec",
                            "provider": "bridge",
                            "id": "app-secret",
                            "extra": "leak-field",
                            "value": "literal-value"
                        }
                    }
                },
                "headers": {
                    "Authorization": "Bearer header-secret",
                    "X-Api-Key": "header-key",
                    "Cookie": "session=cookie-secret"
                },
                "password": "profile-password",
                "note": "api_key=inline-secret user=alice"
            }),
        )
        .unwrap();
    let stored = store.get_profile_config("bot").unwrap().unwrap();
    let serialized = serde_json::to_string(&stored.config).unwrap();
    for secret in [
        "header-secret",
        "header-key",
        "cookie-secret",
        "profile-password",
        "inline-secret",
        "leak-field",
        "literal-value",
    ] {
        assert!(!serialized.contains(secret), "{serialized}");
    }
    assert_eq!(stored.config["agentKind"], json!("claude"));
    assert_eq!(
        stored.config["accounts"]["app"]["secret"],
        json!({"source": "exec", "provider": "bridge", "id": "app-secret"})
    );
    assert!(serialized.contains("alice"), "{serialized}");
}

#[tokio::test]
async fn legacy_import_skips_unresolved_paths_and_resolves_symlinks() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let profile_dir = root.join("profiles").join("bot");
    fs::create_dir_all(&profile_dir).unwrap();
    let real_dir = root.join("real");
    fs::create_dir_all(&real_dir).unwrap();
    let real_dir = fs::canonicalize(&real_dir).unwrap();
    let link_dir = root.join("link");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();
    #[cfg(windows)]
    let _ = std::os::windows::fs::symlink_dir(&real_dir, &link_dir);
    let unresolved = root.join("does-not-exist");

    let config_json = json!({
        "schemaVersion": 2,
        "activeProfile": "bot",
        "profiles": {
            "bot": {
                "agentKind": "claude",
                "workspaces": { "default": real_dir.to_string_lossy() }
            }
        }
    });
    let workspaces_json = json!({
        "named": {
            "linked": link_dir.to_string_lossy(),
            "missing": unresolved.to_string_lossy()
        }
    });
    fs::write(
        root.join("config.json"),
        serde_json::to_vec_pretty(&config_json).unwrap(),
    )
    .unwrap();
    fs::write(
        profile_dir.join("workspaces.json"),
        serde_json::to_vec_pretty(&workspaces_json).unwrap(),
    )
    .unwrap();
    // Empty sessions file is valid legacy state.
    fs::write(profile_dir.join("sessions.json"), "{}").unwrap();

    let plan = plan_legacy_import(
        root,
        "bot",
        larkline_kernel::config::ProviderId::new("claude"),
    )
    .unwrap();
    assert!(
        plan.warnings
            .iter()
            .any(|warning| warning.contains("missing") && warning.contains("skipped")),
        "warnings: {:?}",
        plan.warnings
    );
    let validation = validate_legacy_import(&plan);
    assert!(validation.is_ok(), "issues: {:?}", validation.issues);
    assert!(
        plan.workspaces
            .iter()
            .all(|workspace| workspace.canonical_path == real_dir
                && workspace.canonical_path.is_dir()
                && workspace.canonical_path != link_dir)
    );
    assert_eq!(plan.workspaces.len(), 1);

    // Raw/relative/non-canonical paths in a plan are rejected by validation.
    let mut bad = super::super::legacy::LegacyImportPlan {
        profile_id: "bot".to_string(),
        profile_name: "bot".to_string(),
        workspaces: vec![Workspace {
            id: WorkspaceId::new("workspace:bad"),
            profile_id: ProfileId::new("bot"),
            name: "bad".to_string(),
            canonical_path: root.join("real").join("..").join("real"),
            created_at: ts(0),
            updated_at: ts(0),
        }],
        ..Default::default()
    };
    assert!(!validate_legacy_import(&bad).is_ok());
    bad.workspaces[0].canonical_path = Path::new("relative/path").to_path_buf();
    assert!(!validate_legacy_import(&bad).is_ok());
}
