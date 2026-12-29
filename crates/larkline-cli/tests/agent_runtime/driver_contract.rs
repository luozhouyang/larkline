//! Focused contract tests for the unified-driver runtime and direct unified
//! event translation. No real provider binaries are required.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use larkline_agent::native::claude::ClaudeNativeConfig;
use larkline_agent::native::omp::{OmpNativeConfig, OmpNativeDriver};
use larkline_agent::{
    DriverAgentRuntime, DriverBuildRequest, DriverRegistry, FakeAgentDriver, FnProviderFactory,
    NativeLineDriver, RecordingEventSink,
};
use larkline_contract::ports::agent::AgentRuntime;
use larkline_contract::ports::agent_driver::{
    AgentDriver, DriverContext, SendMessageRequest, StartSessionRequest,
};
use larkline_core::agent_runtime::ManagedAgentRuntime;
use larkline_core::agent_runtime::{AgentRuntimeManager, RuntimeLimits};
use larkline_kernel::config::{AgentsConfig, ProfileConfig, ProviderConfig, ProviderId};
use larkline_kernel::domain::agent_event::{AgentEvent, AgentEventEnvelope, ContentBlock};
use larkline_kernel::domain::interaction::{PermissionDecision, QuestionAnswer, QuestionResponse};
use larkline_kernel::domain::permission::{AccessMode, RunPermissions};
use larkline_kernel::domain::{
    AgentSessionRecordId, ConversationScopeId, ProfileId, SessionId, TurnId, WorkspaceId,
};

fn dummy_binary(dir: &Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, "#!/bin/sh\nexit 0\n").expect("write dummy binary");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    path
}

fn script_binary(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, body).expect("write script");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    path
}

fn context(_kind: ProviderId, session: &str) -> DriverContext {
    DriverContext {
        profile_id: ProfileId::from("profile"),
        conversation_id: ConversationScopeId::from("conversation"),
        session_id: SessionId::from(session),
        workspace_id: WorkspaceId::from("workspace"),
        cwd: std::env::temp_dir(),
        display_locale: larkline_i18n::DisplayLocale::default(),
    }
}

fn start_request(
    kind: ProviderId,
    session: &str,
    sink: Arc<RecordingEventSink>,
) -> StartSessionRequest {
    let ctx = context(kind, session);
    let cwd = ctx.cwd.clone();
    StartSessionRequest {
        context: ctx,
        agent_session_id: AgentSessionRecordId::new(format!("agent-{session}")),
        cwd,
        model: None,
        effort: None,
        permissions: RunPermissions::default(),
        event_sink: sink,
    }
}

fn send_request(turn: &str, text: &str) -> SendMessageRequest {
    SendMessageRequest {
        turn_id: TurnId::from(turn),
        message_id: None,
        idempotency_key: format!("key-{turn}"),
        content: vec![ContentBlock::text(text)],
    }
}

fn managed(runtime: DriverAgentRuntime) -> ManagedAgentRuntime {
    ManagedAgentRuntime::new(Arc::new(runtime), AgentRuntimeManager::new())
}

fn managed_with_limits(runtime: DriverAgentRuntime, limits: RuntimeLimits) -> ManagedAgentRuntime {
    ManagedAgentRuntime::with_limits(Arc::new(runtime), AgentRuntimeManager::new(), limits)
}

async fn wait_for_event(
    sink: &RecordingEventSink,
    predicate: impl Fn(&AgentEvent) -> bool,
) -> AgentEventEnvelope {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(envelope) = sink
            .events()
            .into_iter()
            .find(|event| predicate(&event.event))
        {
            return envelope;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("event not received; got {:?}", sink.events());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn runtime_constructs_all_five_providers_with_fake_drivers() {
    let temp = tempfile::tempdir().unwrap();
    let mut overrides = BTreeMap::new();
    for kind in larkline_kernel::provider_catalog::default_enabled_ids() {
        overrides.insert(
            kind,
            dummy_binary(temp.path(), &format!("fake-{}", kind.binary_name())),
        );
    }
    let profile = ProfileConfig {
        agents: Some(AgentsConfig {
            enabled: Some(larkline_kernel::provider_catalog::default_enabled_ids()),
            ..AgentsConfig::default()
        }),
        ..ProfileConfig::default()
    };
    let raw_runtime = DriverAgentRuntime::new(profile, overrides, Arc::new(DriverRegistry::new()));

    let mut fakes = Vec::new();
    for kind in larkline_kernel::provider_catalog::default_enabled_ids() {
        let fake = FakeAgentDriver::with_kind(kind);
        raw_runtime.register_driver(kind, Arc::new(fake.clone()));
        fakes.push((kind, fake));
    }
    let runtime = managed(raw_runtime);

    let mut drivers: Vec<Arc<dyn AgentDriver>> = Vec::new();
    for (kind, _) in &fakes {
        assert!(runtime.is_enabled(*kind));
        let available = runtime.availability(*kind).await;
        assert!(available.available, "{kind:?} should be available");
        assert!(available.binary.is_some());
        let capabilities = runtime
            .capabilities(*kind, None, larkline_i18n::Localizer::default())
            .await;
        assert_eq!(capabilities.agent, *kind);
        assert!(capabilities.available);

        let driver = runtime
            .driver(*kind, Some(temp.path()))
            .await
            .expect("driver should build");
        let descriptor = driver.describe().await.unwrap();
        assert_eq!(descriptor.id, kind.clone());
        drivers.push(driver);

        let snapshot = runtime
            .runtime_snapshot(*kind, Some(temp.path()), None)
            .await;
        assert_eq!(snapshot.transport, Some(kind.default_transport()));
        assert_eq!(snapshot.runtime_started, Some(true));
    }

    runtime.close_all().await;
    for (_, fake) in &fakes {
        assert!(fake.is_shutdown());
    }
    drop(drivers);
}

#[tokio::test]
async fn runtime_honors_profile_transport_args_and_binary_override() {
    let temp = tempfile::tempdir().unwrap();
    let override_path = dummy_binary(temp.path(), "codex-override");
    let profile_binary = temp.path().join("must-not-win");
    let mut profile = ProfileConfig::default();
    let mut providers = BTreeMap::new();
    providers.insert(
        ProviderId::new("codex"),
        ProviderConfig {
            transport: Some("native_json_rpc".into()),
            mode: Some("app_server".into()),
            args: Some(vec!["--color".into(), "never".into()]),
            ..ProviderConfig::default()
        },
    );
    profile.agents = Some(AgentsConfig {
        enabled: Some(vec![ProviderId::new("codex")]),
        binaries: Some(BTreeMap::from([(
            ProviderId::new("codex"),
            profile_binary.to_string_lossy().into_owned(),
        )])),
        providers: Some(providers),
        ..AgentsConfig::default()
    });

    let captured: Arc<Mutex<Option<DriverBuildRequest>>> = Arc::new(Mutex::new(None));
    let captured_for_factory = captured.clone();
    let registry = DriverRegistry::new();
    registry.register_factory(Arc::new(FnProviderFactory::new(
        ProviderId::CODEX,
        larkline_kernel::domain::AgentTransport::NativeJsonRpc,
        move |request: DriverBuildRequest| {
            let transport = request.transport;
            *captured_for_factory.lock().unwrap() = Some(request);
            Ok(Arc::new(
                FakeAgentDriver::with_kind(ProviderId::new("codex")).with_transport(transport),
            ))
        },
    )));
    let runtime = DriverAgentRuntime::new(
        profile,
        BTreeMap::from([(ProviderId::new("codex"), override_path.clone())]),
        Arc::new(registry),
    );

    let driver = runtime
        .driver(ProviderId::new("codex"), Some(temp.path()))
        .await
        .expect("driver built through factory");
    let descriptor = driver.describe().await.unwrap();
    assert_eq!(
        descriptor.transport,
        larkline_kernel::domain::AgentTransport::NativeJsonRpc
    );
    let request = captured.lock().unwrap().clone().expect("factory request");
    assert_eq!(
        request.transport,
        larkline_kernel::domain::AgentTransport::NativeJsonRpc
    );
    assert_eq!(request.binary, override_path);
    assert_eq!(
        request.launch_args,
        vec!["--color".to_string(), "never".to_string()]
    );
    assert!(request.enabled);
    assert_eq!(request.cwd, temp.path());
    assert_eq!(
        request
            .provider_config
            .as_ref()
            .and_then(|config| config.mode.as_deref()),
        Some("app_server")
    );
}

#[tokio::test]
async fn runtime_reports_disabled_providers_and_cached_session_config() {
    let temp = tempfile::tempdir().unwrap();
    let claude_bin = dummy_binary(temp.path(), "claude");
    let profile = ProfileConfig {
        agents: Some(AgentsConfig {
            enabled: Some(vec![ProviderId::new("claude")]),
            ..AgentsConfig::default()
        }),
        ..ProfileConfig::default()
    };
    let runtime = managed(DriverAgentRuntime::with_default_registry(
        profile,
        BTreeMap::from([(ProviderId::new("claude"), claude_bin)]),
    ));

    assert!(runtime.is_enabled(ProviderId::new("claude")));
    assert!(!runtime.is_enabled(ProviderId::new("codex")));
    let disabled = runtime.availability(ProviderId::new("codex")).await;
    assert!(!disabled.available);
    let caps = runtime
        .capabilities(
            ProviderId::new("codex"),
            None,
            larkline_i18n::Localizer::default(),
        )
        .await;
    assert!(!caps.available);
    assert!(
        runtime
            .driver(ProviderId::new("codex"), None)
            .await
            .is_err()
    );

    runtime
        .apply_session_config(
            ProviderId::new("claude"),
            "sess-1",
            temp.path(),
            Some("claude-sonnet-5"),
            Some("high"),
        )
        .await
        .unwrap();
    let snapshot = runtime
        .runtime_snapshot(ProviderId::new("claude"), Some(temp.path()), Some("sess-1"))
        .await;
    assert_eq!(snapshot.current_model.as_deref(), Some("claude-sonnet-5"));
    assert_eq!(snapshot.current_effort.as_deref(), Some("high"));
    assert_eq!(snapshot.config_options.len(), 2);
    assert_eq!(
        snapshot.transport,
        Some(larkline_kernel::domain::AgentTransport::NativeStdio)
    );
    assert!(snapshot.runtime_started.is_none());

    let sessions = runtime
        .list_sessions(ProviderId::new("claude"), temp.path())
        .await
        .expect("Claude history listing is supported");
    assert!(sessions.iter().all(|session| !session.id.is_empty()));
}

#[cfg(unix)]
#[tokio::test]
async fn native_line_driver_emits_unified_envelopes_and_answers_interactions() {
    let temp = tempfile::tempdir().unwrap();
    let script = r#"#!/bin/sh
IFS= read -r user
printf '%s\n' '{"type":"system","subtype":"init","session_id":"sess-native-1","cwd":"/work","model":"fake"}'
printf '%s\n' '{"type":"control_request","request_id":"perm-1","request":{"subtype":"can_use_tool","tool_name":"Bash","display_name":"Run shell","input":{"command":"echo hi"},"permission_suggestions":[]}}'
IFS= read -r perm_response
printf '%s\n' '{"type":"control_request","request_id":"q-1","request":{"subtype":"can_use_tool","tool_name":"AskUserQuestion","requires_user_interaction":true,"input":{"questions":[{"question":"Pick","header":"H","options":[{"label":"A"}]}]}}}'
IFS= read -r question_response
printf '%s\n' '{"type":"assistant","message":{"id":"m1","content":[{"type":"text","text":"done"}]}}'
printf '%s\n' '{"type":"result","session_id":"sess-native-1","usage":{"input_tokens":1,"output_tokens":2}}'
"#;
    let binary = script_binary(temp.path(), "fake-claude", script);
    let driver = NativeLineDriver::new(ClaudeNativeConfig::default().with_binary(binary));
    let sink = Arc::new(RecordingEventSink::default());
    let ctx = context(ProviderId::new("claude"), "session-1");
    let mut request = start_request(ProviderId::new("claude"), "session-1", sink.clone());
    request.context = ctx;
    request.permissions = RunPermissions {
        default_access: AccessMode::Workspace,
        max_access: AccessMode::Workspace,
        claude_permission_mode: None,
    };
    let handle = driver.start_session(request).await.unwrap();

    assert_eq!(
        sink.events().first().map(|event| &event.event),
        Some(&AgentEvent::SessionStarted)
    );
    driver
        .send_message(&handle, send_request("turn-1", "hello"))
        .await
        .unwrap();

    let permission = wait_for_event(&sink, |event| {
        matches!(event, AgentEvent::PermissionRequested { .. })
    })
    .await;
    let AgentEvent::PermissionRequested { request } = permission.event else {
        unreachable!();
    };
    assert_eq!(request.id.as_str(), "perm-1");
    assert_eq!(request.command.as_deref(), Some("echo hi"));
    assert!(!request.options.is_empty());
    driver
        .respond_permission(&handle, "perm-1", PermissionDecision::AllowOnce, None)
        .await
        .unwrap();

    let question = wait_for_event(&sink, |event| {
        matches!(event, AgentEvent::QuestionRequested { .. })
    })
    .await;
    let AgentEvent::QuestionRequested {
        request: question_request,
    } = question.event
    else {
        unreachable!();
    };
    assert_eq!(question_request.questions[0].id, "Pick");
    driver
        .respond_question(
            &handle,
            QuestionResponse {
                id: question_request.id.clone(),
                answers: vec![QuestionAnswer {
                    question_id: "Pick".to_string(),
                    answers: vec!["A".to_string()],
                }],
            },
        )
        .await
        .unwrap();

    wait_for_event(&sink, |event| matches!(event, AgentEvent::TurnCompleted)).await;
    let events = sink.events();
    let kinds: Vec<&'static str> = events
        .iter()
        .map(|event| match &event.event {
            AgentEvent::SessionStarted => "session_started",
            AgentEvent::TurnStarted => "turn_started",
            AgentEvent::Native => "native",
            AgentEvent::PermissionRequested { .. } => "permission_requested",
            AgentEvent::QuestionRequested { .. } => "question_requested",
            AgentEvent::TextDelta { .. } => "text_delta",
            AgentEvent::UsageUpdated { .. } => "usage_updated",
            AgentEvent::TurnCompleted => "turn_completed",
            _ => "other",
        })
        .collect();
    assert!(kinds.contains(&"turn_started"));
    assert!(kinds.contains(&"permission_requested"));
    assert!(kinds.contains(&"question_requested"));
    assert!(kinds.contains(&"text_delta"));
    assert!(kinds.contains(&"turn_completed"));
    assert!(
        events
            .windows(2)
            .all(|pair| pair[0].sequence < pair[1].sequence)
    );
    assert_eq!(
        driver.session_native_id(&handle).as_deref(),
        Some("sess-native-1")
    );

    driver.shutdown().await.unwrap();
    assert!(
        sink.events()
            .iter()
            .any(|event| matches!(event.event, AgentEvent::SessionEnded))
    );
}

#[cfg(unix)]
#[tokio::test]
async fn omp_driver_learns_native_session_id_from_metadata() {
    let temp = tempfile::tempdir().unwrap();
    let script = r#"#!/bin/sh
printf '%s\n' '{"type":"session_metadata","session_id":"omp-sess-1","model":"m"}'
printf '%s\n' '{"id":1,"result":{"ok":true}}'
"#;
    let binary = script_binary(temp.path(), "fake-omp", script);
    let driver = OmpNativeDriver::new(OmpNativeConfig::default().with_binary(binary));
    let sink = Arc::new(RecordingEventSink::default());
    let handle = driver
        .start_session(start_request(
            ProviderId::new("omp"),
            "omp-session",
            sink.clone(),
        ))
        .await
        .unwrap();
    driver
        .send_message(&handle, send_request("omp-turn", "hello"))
        .await
        .unwrap();
    wait_for_event(&sink, |event| matches!(event, AgentEvent::TurnCompleted)).await;
    assert_eq!(
        driver.session_native_id(&handle).as_deref(),
        Some("omp-sess-1")
    );
    assert!(
        sink.events()
            .iter()
            .any(|event| matches!(event.event, AgentEvent::Native))
    );
}

#[tokio::test]
async fn runtime_reuses_drivers_by_runtime_key_and_tracks_manager_health() {
    use larkline_kernel::domain::{AgentTransport, RuntimeId};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let temp = tempfile::tempdir().unwrap();
    let other_workspace = temp.path().join("other");
    std::fs::create_dir_all(&other_workspace).unwrap();
    let binary = dummy_binary(temp.path(), "claude-reuse");
    let profile = ProfileConfig {
        agents: Some(AgentsConfig {
            enabled: Some(vec![ProviderId::new("claude")]),
            ..AgentsConfig::default()
        }),
        ..ProfileConfig::default()
    };
    let calls = Arc::new(AtomicUsize::new(0));
    let created: Arc<Mutex<Vec<Arc<FakeAgentDriver>>>> = Arc::new(Mutex::new(Vec::new()));
    let registry = DriverRegistry::new();
    registry.register_factory(Arc::new(FnProviderFactory::new(
        ProviderId::CLAUDE,
        AgentTransport::NativeStdio,
        {
            let calls = Arc::clone(&calls);
            let created = Arc::clone(&created);
            move |_request: DriverBuildRequest| {
                calls.fetch_add(1, Ordering::SeqCst);
                let fake = Arc::new(FakeAgentDriver::with_kind(ProviderId::new("claude")));
                created.lock().unwrap().push(Arc::clone(&fake));
                Ok(fake as Arc<dyn AgentDriver>)
            }
        },
    )));
    let runtime = managed(
        DriverAgentRuntime::new(
            profile,
            BTreeMap::from([(ProviderId::new("claude"), binary)]),
            Arc::new(registry),
        )
        .with_profile_id("profile-a"),
    );

    let first = runtime
        .driver(ProviderId::new("claude"), Some(temp.path()))
        .await
        .unwrap();
    let second = runtime
        .driver(ProviderId::new("claude"), Some(temp.path()))
        .await
        .unwrap();
    assert!(
        Arc::ptr_eq(&first, &second),
        "same runtime key must reuse driver"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let infos = runtime.runtime_manager().runtime_infos();
    assert_eq!(infos.len(), 1);
    assert_eq!(infos[0].key.profile_id, ProfileId::from("profile-a"));
    assert_eq!(
        infos[0].key.workspace_id.as_str(),
        temp.path()
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .as_ref()
    );
    assert!(infos[0].alive);
    assert_eq!(runtime.runtime_manager().health_snapshots().len(), 1);
    assert!(infos[0].runtime_id.as_str().starts_with("runtime-"));

    let isolated = runtime
        .driver(ProviderId::new("claude"), Some(&other_workspace))
        .await
        .unwrap();
    assert!(
        !Arc::ptr_eq(&first, &isolated),
        "different workspace must not share a runtime"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(runtime.runtime_manager().runtime_infos().len(), 2);

    let ids: Vec<RuntimeId> = runtime
        .runtime_manager()
        .runtime_ids()
        .into_iter()
        .collect();
    assert_eq!(ids.len(), 2);
    runtime.close_all().await;
    assert!(
        created
            .lock()
            .unwrap()
            .iter()
            .all(|fake| fake.is_shutdown()),
        "manager shutdown must close every registered driver"
    );
    assert!(
        runtime
            .runtime_manager()
            .runtime_infos()
            .iter()
            .all(|info| !info.alive),
        "closed runtimes must be marked dead"
    );
    assert!(
        runtime
            .driver(ProviderId::new("claude"), Some(temp.path()))
            .await
            .is_err(),
        "closed runtime manager must reject new drivers"
    );
}

#[tokio::test]
async fn runtime_manager_enforces_session_turn_limits_with_lifecycle_release() {
    use larkline_agent::fake_driver::FakeTurnScript;

    let temp = tempfile::tempdir().unwrap();
    let binary = dummy_binary(temp.path(), "claude-limits");
    let profile = ProfileConfig {
        agents: Some(AgentsConfig {
            enabled: Some(vec![ProviderId::new("claude")]),
            ..AgentsConfig::default()
        }),
        ..ProfileConfig::default()
    };
    let raw_runtime = DriverAgentRuntime::new(
        profile,
        BTreeMap::from([(ProviderId::new("claude"), binary)]),
        Arc::new(DriverRegistry::new()),
    );
    let fake = Arc::new(FakeAgentDriver::with_kind(ProviderId::new("claude")));
    raw_runtime.register_driver(
        ProviderId::new("claude"),
        fake.clone() as Arc<dyn AgentDriver>,
    );
    let runtime = managed_with_limits(raw_runtime, RuntimeLimits::new(1, 1));

    let driver = runtime
        .driver(ProviderId::new("claude"), Some(temp.path()))
        .await
        .unwrap();
    let runtime_id = runtime.runtime_manager().runtime_ids()[0].clone();
    let sink = Arc::new(RecordingEventSink::default());
    let request = start_request(ProviderId::new("claude"), "same-session", Arc::clone(&sink));

    let session = driver.start_session(request.clone()).await.unwrap();
    assert_eq!(
        runtime.runtime_manager().active_session_count(&runtime_id),
        1
    );
    let second = driver
        .start_session(start_request(
            ProviderId::new("claude"),
            "second-session",
            Arc::clone(&sink),
        ))
        .await;
    assert!(
        second
            .as_ref()
            .unwrap_err()
            .message
            .contains("session limit reached"),
        "{second:?}"
    );

    fake.push_script(FakeTurnScript::new().delay(Duration::from_secs(10)));
    let slow = driver
        .send_message(&session, send_request("turn-slow", "slow"))
        .await
        .unwrap();
    let overflow = driver
        .send_message(&session, send_request("turn-overflow", "too many"))
        .await;
    assert!(
        overflow
            .as_ref()
            .unwrap_err()
            .message
            .contains("active turn limit reached"),
        "{overflow:?}"
    );
    driver.cancel_turn(&session, &slow).await.unwrap();
    assert!(!runtime.runtime_manager().is_turn_active(&slow.turn_id));

    let other = driver
        .start_session(start_request(
            ProviderId::new("claude"),
            "other-session",
            Arc::clone(&sink),
        ))
        .await;
    assert!(
        other
            .as_ref()
            .unwrap_err()
            .message
            .contains("session limit reached"),
        "{other:?}"
    );

    driver.end_session(&session).await.unwrap();
    assert_eq!(
        runtime.runtime_manager().active_session_count(&runtime_id),
        0
    );

    fake.push_script(FakeTurnScript::new().text("ok"));
    fake.push_script(FakeTurnScript::new().text("after"));
    let sink2 = Arc::new(RecordingEventSink::default());
    let session = driver
        .start_session(start_request(
            ProviderId::new("claude"),
            "same-session",
            Arc::clone(&sink2),
        ))
        .await
        .unwrap();
    let turn = driver
        .send_message(&session, send_request("turn-complete", "fast"))
        .await
        .unwrap();
    wait_for_event(&sink2, |event| matches!(event, AgentEvent::TurnCompleted)).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while runtime.runtime_manager().is_turn_active(&turn.turn_id) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "terminal event did not complete turn in manager"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let next = driver
        .send_message(&session, send_request("turn-after", "next"))
        .await;
    assert!(
        next.is_ok(),
        "turn limit must release after terminal event: {next:?}"
    );

    driver.end_session(&session).await.unwrap();
    assert_eq!(
        runtime.runtime_manager().active_session_count(&runtime_id),
        0
    );
    driver.shutdown().await.unwrap();
}

#[tokio::test]
async fn process_exit_notification_marks_runtime_dead_and_rebuilds_next_driver() {
    use larkline_agent::fake_driver::FakeTurnScript;
    use larkline_core::agent_runtime::RuntimeNotification;

    let temp = tempfile::tempdir().unwrap();
    let binary = dummy_binary(temp.path(), "claude-crash");
    let profile = ProfileConfig {
        agents: Some(AgentsConfig {
            enabled: Some(vec![ProviderId::new("claude")]),
            ..AgentsConfig::default()
        }),
        ..ProfileConfig::default()
    };
    let raw_runtime = DriverAgentRuntime::new(
        profile,
        BTreeMap::from([(ProviderId::new("claude"), binary)]),
        Arc::new(DriverRegistry::new()),
    );
    let fake = Arc::new(FakeAgentDriver::with_kind(ProviderId::new("claude")));
    raw_runtime.register_driver(
        ProviderId::new("claude"),
        fake.clone() as Arc<dyn AgentDriver>,
    );
    let runtime = managed_with_limits(raw_runtime, RuntimeLimits::new(4, 4));
    let mut notifications = runtime.runtime_manager().subscribe();

    let driver = runtime
        .driver(ProviderId::new("claude"), Some(temp.path()))
        .await
        .unwrap();
    let first_runtime = runtime.runtime_manager().runtime_ids()[0].clone();
    let sink = Arc::new(RecordingEventSink::default());
    let session = driver
        .start_session(start_request(
            ProviderId::new("claude"),
            "session-crash",
            Arc::clone(&sink),
        ))
        .await
        .unwrap();
    fake.push_script(FakeTurnScript::new().crash("segfault"));
    let turn = driver
        .send_message(&session, send_request("turn-crash", "hello"))
        .await
        .unwrap();
    wait_for_event(&sink, |event| {
        matches!(
            event,
            AgentEvent::TurnFailed { error }
                if error.kind == Some(larkline_kernel::domain::error::AgentErrorKind::ProcessExited)
        )
    })
    .await;
    let notification = tokio::time::timeout(Duration::from_secs(2), notifications.recv())
        .await
        .expect("process-exit notification")
        .unwrap();
    let RuntimeNotification::ProcessExited(exit) = notification else {
        panic!("expected process-exit notification");
    };
    assert_eq!(exit.runtime_id, first_runtime);
    assert!(exit.error.is_some());
    assert!(
        exit.interrupted_turns
            .iter()
            .any(|interrupted| interrupted.turn_id == turn.turn_id),
        "crashed runtime must report its interrupted turn"
    );
    assert!(runtime.runtime_manager().is_unknown_turn(&turn.turn_id));
    assert!(!runtime.runtime_manager().is_runtime_alive(&first_runtime));
    let health = runtime.runtime_health();
    assert_eq!(health.len(), 1);
    assert!(!health[0].process_alive);

    let replacement = runtime
        .driver(ProviderId::new("claude"), Some(temp.path()))
        .await
        .unwrap();
    assert!(!Arc::ptr_eq(&driver, &replacement));
    let ids = runtime.runtime_manager().runtime_ids();
    assert_eq!(ids.len(), 2);
    let second_runtime = ids
        .into_iter()
        .find(|runtime_id| runtime_id != &first_runtime)
        .expect("replacement runtime");
    assert!(runtime.runtime_manager().is_runtime_alive(&second_runtime));
    let health = runtime.runtime_health();
    assert_eq!(health.len(), 2);
    assert_eq!(health.iter().filter(|entry| entry.process_alive).count(), 1);
    runtime.close_all().await;
}

#[tokio::test]
async fn runtime_exposes_cached_provider_snapshot_version_and_capabilities() {
    use larkline_agent::FakeAgentConfig;

    let temp = tempfile::tempdir().unwrap();
    let binary = dummy_binary(temp.path(), "claude-snapshot");
    let profile = ProfileConfig {
        agents: Some(AgentsConfig {
            enabled: Some(vec![ProviderId::new("claude")]),
            ..AgentsConfig::default()
        }),
        ..ProfileConfig::default()
    };
    let raw_runtime = DriverAgentRuntime::new(
        profile,
        BTreeMap::from([(ProviderId::new("claude"), binary)]),
        Arc::new(DriverRegistry::new()),
    );
    let mut capabilities = larkline_kernel::domain::static_capabilities(
        ProviderId::new("claude"),
        larkline_i18n::Localizer::zh(),
    );
    capabilities.usage = false;
    capabilities.plan_updates = false;
    raw_runtime.register_driver(
        ProviderId::new("claude"),
        Arc::new(FakeAgentDriver::from_config(FakeAgentConfig {
            provider_id: ProviderId::from(ProviderId::CLAUDE),
            version: Some("7.8.9".into()),
            capabilities,
            ..FakeAgentConfig::default()
        })) as Arc<dyn AgentDriver>,
    );
    let runtime = managed(raw_runtime);

    assert!(
        runtime
            .runtime_snapshot(ProviderId::new("claude"), Some(temp.path()), None)
            .await
            .version
            .is_none(),
        "no provider probe runs before a runtime is created"
    );
    assert!(
        runtime
            .capabilities(
                ProviderId::new("claude"),
                Some(temp.path()),
                larkline_i18n::Localizer::default()
            )
            .await
            .usage,
        "static fallback applies before a runtime snapshot exists"
    );

    let _driver = runtime
        .driver(ProviderId::new("claude"), Some(temp.path()))
        .await
        .unwrap();
    let snapshot = runtime
        .runtime_snapshot(ProviderId::new("claude"), Some(temp.path()), None)
        .await;
    assert_eq!(snapshot.version.as_deref(), Some("7.8.9"));
    assert_eq!(
        snapshot.transport,
        Some(larkline_kernel::domain::AgentTransport::NativeStdio)
    );
    let capabilities = runtime
        .capabilities(
            ProviderId::new("claude"),
            Some(temp.path()),
            larkline_i18n::Localizer::default(),
        )
        .await;
    assert!(
        !capabilities.usage,
        "runtime cache overrides static capabilities"
    );
    assert!(!capabilities.plan_updates);

    let runtime_id = runtime.runtime_manager().runtime_ids()[0].clone();
    let stored = runtime
        .runtime_manager()
        .provider_snapshot(&runtime_id)
        .expect("snapshot cached for runtime");
    assert_eq!(stored.descriptor.version.as_deref(), Some("7.8.9"));
    assert_eq!(
        runtime
            .runtime_manager()
            .latest_provider_snapshot(&ProviderId::from(ProviderId::CLAUDE))
            .and_then(|snapshot| snapshot.descriptor.version),
        Some("7.8.9".into())
    );
    runtime.close_all().await;
}
