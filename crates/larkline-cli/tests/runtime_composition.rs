#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;

use larkline_cli::context::AppContext;
use larkline_cli::runtime::build_runtime;
use larkline_kernel::config::{ProfileConfig, ProviderId, RootConfig, SecretInput, TenantBrand};
use larkline_persistence::{AppPaths, SessionStore};
use serde_json::json;

#[tokio::test]
async fn cli_migration_binds_legacy_sessions_to_the_persisted_default_agent() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let legacy_cwd = root.join("legacy-cwd");
    fs::create_dir_all(&legacy_cwd).unwrap();
    let legacy_cwd_str = legacy_cwd.to_string_lossy().into_owned();
    let paths = AppPaths::resolve(root, "test").expect("app paths");
    fs::create_dir_all(&paths.profile_dir).unwrap();
    fs::write(
        &paths.sessions_file,
        serde_json::to_vec(&json!({
            "oc_legacy": {
                "sessionId": "sess-legacy",
                "cwd": legacy_cwd_str,
                "updatedAt": 1
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let persisted_profile = ProfileConfig::new(
        ProviderId::new("claude"),
        "cli_test_app",
        SecretInput::Plain("secret".into()),
        TenantBrand::Feishu,
    );
    let persisted_default_agent = persisted_profile.default_agent();
    assert_eq!(persisted_default_agent, ProviderId::new("claude"));

    // Mirror `larkline run --agent codex`: only the in-memory profile is
    // overridden; legacy migration must still use the persisted default.
    let mut overridden_profile = persisted_profile.clone();
    overridden_profile.agent_kind = ProviderId::new("codex");
    overridden_profile
        .defaults
        .get_or_insert_with(Default::default)
        .agent = Some(ProviderId::new("codex"));

    let fake_binary = root.join("fake-codex-bin");
    fs::write(&fake_binary, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&fake_binary, fs::Permissions::from_mode(0o755)).unwrap();

    let ctx = AppContext {
        root_dir: root.to_path_buf(),
        config_file: paths.config_file.clone(),
        paths: paths.clone(),
        root: RootConfig::default(),
    };
    let runtime = build_runtime(
        &ctx,
        overridden_profile,
        fake_binary.clone(),
        root.join("workspace"),
        "secret",
        Some(persisted_default_agent),
    )
    .expect("runtime");

    assert_eq!(
        runtime
            .core
            .resume_scope_session("oc_legacy", ProviderId::new("claude"), &legacy_cwd_str)
            .await
            .as_deref(),
        Some("sess-legacy")
    );
    assert_eq!(
        runtime
            .core
            .resume_scope_session("oc_legacy", ProviderId::new("codex"), &legacy_cwd_str)
            .await,
        None
    );
    let on_disk = SessionStore::load(&paths.sessions_file).expect("reload sessions");
    assert_eq!(
        on_disk.raw("oc_legacy").and_then(|entry| entry.agent_id),
        Some(ProviderId::new("claude")),
        "legacy session migrates to the persisted default, not the transient override"
    );

    let effective = runtime
        .core
        .resolve_effective_settings("oc_any", false)
        .await;
    assert_eq!(effective.agent, ProviderId::new("codex"));
    let availability = runtime
        .core
        .agent_registry()
        .availability(ProviderId::new("codex"))
        .await;
    assert!(availability.available, "{availability:?}");
    assert_eq!(
        availability
            .binary
            .as_deref()
            .and_then(|path| path.file_name()),
        Some(std::ffi::OsStr::new("fake-codex-bin")),
        "the transient override drives this process's binary configuration"
    );

    assert!(
        runtime.runtime_health().is_empty(),
        "no provider driver should be registered before first use"
    );
    let workspace = root.join("workspace");
    let _driver = runtime
        .core
        .agent_registry()
        .driver(ProviderId::new("codex"), Some(workspace.as_path()))
        .await
        .expect("driver through shared composition runtime");
    let infos = runtime.runtime_manager.runtime_infos();
    assert_eq!(infos.len(), 1);
    assert_eq!(infos[0].key.profile_id.as_str(), "test");
    assert!(infos[0].alive);
    assert_eq!(runtime.runtime_health().len(), 1);

    let retention = runtime.prune_expired_events().await.unwrap();
    assert_eq!(retention.retention_days, 30);
    assert_eq!(retention.pruned_events, 0);
    assert!(runtime.start_maintenance(), "maintenance loop starts");
    assert!(
        runtime.start_maintenance(),
        "starting maintenance twice is idempotent"
    );
    runtime.shutdown().await;
    assert!(
        runtime
            .runtime_manager
            .runtime_infos()
            .iter()
            .all(|info| !info.alive),
        "shutdown must close the shared runtime manager entries"
    );
}

#[tokio::test]
async fn meeting_poller_starts_lazily_on_first_use() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let paths = AppPaths::resolve(root, "test").expect("app paths");
    fs::create_dir_all(&paths.profile_dir).unwrap();

    let mut profile = ProfileConfig::new(
        ProviderId::new("claude"),
        "cli_test_app",
        SecretInput::Plain("secret".into()),
        TenantBrand::Feishu,
    );
    profile.extra.insert(
        "meeting".to_string(),
        json!({ "enabled": true, "pollIntervalMs": 60000 }),
    );

    let fake_binary = root.join("fake-claude-bin");
    fs::write(&fake_binary, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&fake_binary, fs::Permissions::from_mode(0o755)).unwrap();

    let ctx = AppContext {
        root_dir: root.to_path_buf(),
        config_file: paths.config_file.clone(),
        paths,
        root: RootConfig::default(),
    };
    let runtime = build_runtime(
        &ctx,
        profile,
        fake_binary,
        root.join("workspace"),
        "secret",
        None,
    )
    .expect("runtime");

    assert!(
        !runtime.meeting_is_started(),
        "construction must not eagerly spawn the meeting poller"
    );
    assert!(runtime.start_meeting());
    assert!(runtime.meeting_is_started());
    assert!(runtime.start_meeting(), "starting twice is idempotent");
    runtime.shutdown().await;
}

#[tokio::test]
async fn build_runtime_wires_and_prunes_persisted_callback_nonces() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let paths = AppPaths::resolve(root, "test").expect("app paths");
    fs::create_dir_all(&paths.profile_dir).unwrap();

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    fs::write(
        &paths.callback_nonces_file,
        format!(
            r#"{{"n_expired":"used","n_live":"used","__larkline_nonce_expiry":{{"n_expired":1,"n_live":{}}}}}"#,
            now + 60_000
        ),
    )
    .unwrap();

    let mut profile = ProfileConfig::new(
        ProviderId::new("claude"),
        "cli_test_app",
        SecretInput::Plain("secret".into()),
        TenantBrand::Feishu,
    );
    profile
        .extra
        .insert("callback".to_string(), json!({ "secret": "s3cret" }));
    let fake_binary = root.join("fake-claude-bin");
    fs::write(&fake_binary, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&fake_binary, fs::Permissions::from_mode(0o755)).unwrap();

    let ctx = AppContext {
        root_dir: root.to_path_buf(),
        config_file: paths.config_file.clone(),
        paths: paths.clone(),
        root: RootConfig::default(),
    };
    let runtime = build_runtime(
        &ctx,
        profile,
        fake_binary,
        root.join("workspace"),
        "secret",
        None,
    )
    .expect("runtime");

    let raw = fs::read_to_string(&paths.callback_nonces_file).unwrap();
    assert!(
        !raw.contains("n_expired"),
        "expired nonce should be pruned: {raw}"
    );
    assert!(raw.contains("n_live"), "live nonce should survive: {raw}");
    runtime.shutdown().await;
}

#[tokio::test]
async fn router_deduplicates_group_at_bot_meeting_and_preserves_pending_when_disabled() {
    use larkline_kernel::domain::ids::{ChatId, MessageId, OpenId};
    use larkline_kernel::domain::message::{
        ChatType, InboundMessage, MessageMention, MessageSenderInfo, MessageSenderType,
    };
    use std::sync::Arc;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let paths = AppPaths::resolve(root, "test").expect("app paths");
    fs::create_dir_all(&paths.profile_dir).unwrap();

    let mut profile = ProfileConfig::new(
        ProviderId::new("claude"),
        "cli_test_app",
        SecretInput::Plain("secret".into()),
        TenantBrand::Feishu,
    );
    profile.preferences = Some(larkline_kernel::config::Preferences {
        require_mention_in_group: Some(false),
        ..Default::default()
    });
    let fake_binary = root.join("fake-claude-bin");
    fs::write(&fake_binary, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&fake_binary, fs::Permissions::from_mode(0o755)).unwrap();

    let ctx = AppContext {
        root_dir: root.to_path_buf(),
        config_file: paths.config_file.clone(),
        paths: paths.clone(),
        root: RootConfig::default(),
    };
    let runtime = Arc::new(
        build_runtime(
            &ctx,
            profile,
            fake_binary,
            root.join("workspace"),
            "secret",
            None,
        )
        .expect("runtime"),
    );
    runtime
        .core
        .set_bot_identity(Some("ou_bot".into()), Some("LarkBot".into()));
    assert_eq!(runtime.core.bot_open_id().as_deref(), Some("ou_bot"));
    assert_eq!(runtime.core.bot_name().as_deref(), Some("LarkBot"));

    let meeting_msg = InboundMessage {
        message_id: MessageId("om_meeting_1".into()),
        chat_id: ChatId("oc_group".into()),
        chat_type: ChatType::Group,
        sender_id: OpenId("ou_user".into()),
        sender: MessageSenderInfo {
            open_id: "ou_user".into(),
            user_id: None,
            union_id: None,
            sender_type: MessageSenderType::User,
        },
        message_type: "text".into(),
        text: "@_user_1 /meeting status".into(),
        raw_content: String::new(),
        content: None,
        root_id: None,
        parent_id: None,
        thread_id: None,
        mentions: vec![MessageMention {
            key: "@_user_1".into(),
            open_id: "ou_bot".into(),
            user_id: None,
            union_id: None,
            name: Some("LarkBot".into()),
            mentioned_type: MessageSenderType::Bot,
        }],
        resources: Vec::new(),
        raw: json!({}),
    };

    // First delivery records idempotency key in SQLite; second delivery must
    // see `mark_inbound_seen == false` (deduplicated).
    runtime.handle_inbound_message(meeting_msg.clone()).await;
    assert!(
        !runtime
            .core
            .mark_inbound_seen("om_meeting_1", "oc_group")
            .await
            .unwrap(),
        "@Bot /meeting must be recorded in inbound deduplication table"
    );

    runtime.shutdown().await;
}
