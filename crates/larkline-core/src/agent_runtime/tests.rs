use super::*;
use std::path::PathBuf;
use std::time::Duration;

use async_trait::async_trait;

use larkline_contract::ports::agent_driver::{
    AgentSessionHandle, ConfigSnapshot, DriverContext, ResumeSessionRequest, SendMessageRequest,
    SetConfigRequest, StartSessionRequest, TurnHandle,
};
use larkline_kernel::domain::{AgentCapabilities, AgentTransport, ProviderDescriptor};

struct StubDriver;

#[async_trait]
impl AgentDriver for StubDriver {
    async fn describe(&self) -> Result<ProviderDescriptor, AgentError> {
        Ok(ProviderDescriptor {
            id: ProviderId::from("fake"),
            display_name: "Fake Agent".into(),
            version: Some("0.1.0".into()),
            transport: AgentTransport::NativeStdio,
            binary: PathBuf::from("fake-agent"),
        })
    }

    async fn capabilities(
        &self,
        _context: &DriverContext,
    ) -> Result<AgentCapabilities, AgentError> {
        Ok(larkline_kernel::domain::static_capabilities(
            larkline_kernel::config::ProviderId::new("claude"),
            larkline_i18n::Localizer::default(),
        ))
    }

    async fn start_session(
        &self,
        _request: StartSessionRequest,
    ) -> Result<AgentSessionHandle, AgentError> {
        Err(AgentError::unsupported(
            "stub driver does not start sessions",
        ))
    }

    async fn resume_session(
        &self,
        _request: ResumeSessionRequest,
    ) -> Result<AgentSessionHandle, AgentError> {
        Err(AgentError::unsupported(
            "stub driver does not resume sessions",
        ))
    }

    async fn send_message(
        &self,
        _session: &AgentSessionHandle,
        _request: SendMessageRequest,
    ) -> Result<TurnHandle, AgentError> {
        Err(AgentError::unsupported(
            "stub driver does not send messages",
        ))
    }

    async fn cancel_turn(
        &self,
        _session: &AgentSessionHandle,
        _turn: &TurnHandle,
    ) -> Result<(), AgentError> {
        Err(AgentError::unsupported("stub driver does not cancel turns"))
    }

    async fn set_config(
        &self,
        _session: &AgentSessionHandle,
        _request: SetConfigRequest,
    ) -> Result<ConfigSnapshot, AgentError> {
        Err(AgentError::unsupported("stub driver does not set config"))
    }

    async fn shutdown(&self) -> Result<(), AgentError> {
        Ok(())
    }
}

fn key(profile: &str, provider: &str, workspace: &str, fingerprint: &str) -> RuntimeKey {
    RuntimeKey {
        profile_id: profile.into(),
        provider_id: provider.into(),
        workspace_id: workspace.into(),
        launch_fingerprint: fingerprint.to_string(),
    }
}

fn fake_driver() -> Arc<StubDriver> {
    Arc::new(StubDriver)
}

#[test]
fn runtime_key_isolation_and_lookup() {
    let manager = AgentRuntimeManager::new();
    let key_a = key("p", "claude", "w1", "fp");
    let key_b = key("p", "claude", "w2", "fp");
    let id_a = manager
        .register_runtime(key_a.clone(), fake_driver())
        .unwrap();
    let id_b = manager
        .register_runtime(key_b.clone(), fake_driver())
        .unwrap();
    assert_ne!(id_a, id_b);
    assert_eq!(manager.runtime_id_for_key(&key_a), Some(id_a.clone()));
    assert_eq!(manager.runtime_id_for_key(&key_b), Some(id_b.clone()));
    assert_eq!(
        manager
            .register_runtime(key_a.clone(), fake_driver())
            .unwrap(),
        id_a,
        "same runtime key reuses the runtime id"
    );
    assert_eq!(manager.runtime_ids().len(), 2);
    assert_eq!(manager.runtime_key(&id_a), Some(key_a));
    assert!(manager.health(&id_a).unwrap().process_alive);
}

#[test]
fn crashed_runtime_is_replaced_for_same_key_without_forgetting_unknown_turns() {
    let manager = AgentRuntimeManager::new();
    let key = key("p", "claude", "w1", "fp");
    let first = manager
        .register_runtime(key.clone(), fake_driver())
        .unwrap();
    let session = SessionId::from("s1");
    manager.acquire_session(&first, &session).unwrap();
    let turn = TurnId::from("t1");
    manager.register_turn(&first, &session, &turn).unwrap();
    manager.notify_process_exit(&first, None).unwrap();
    assert!(!manager.is_runtime_alive(&first));

    let replacement = manager
        .register_runtime(key.clone(), fake_driver())
        .unwrap();
    assert_ne!(replacement, first, "dead runtime must not be reused");
    assert_eq!(manager.runtime_id_for_key(&key), Some(replacement.clone()));
    assert!(manager.is_runtime_alive(&replacement));
    assert!(manager.is_unknown_turn(&turn));
    assert!(!manager.can_replay_turn(&turn));
}

#[test]
fn session_and_turn_limits_are_enforced_per_runtime() {
    let manager = AgentRuntimeManager::new();
    let key_a = key("p", "claude", "w", "a");
    let key_b = key("p", "claude", "w", "b");
    let id_a = manager
        .register_runtime_with_limits(key_a, fake_driver(), RuntimeLimits::new(1, 1))
        .unwrap();
    let id_b = manager
        .register_runtime_with_limits(key_b, fake_driver(), RuntimeLimits::new(1, 1))
        .unwrap();

    let s1 = SessionId::from("s1");
    let s2 = SessionId::from("s2");
    manager.acquire_session(&id_a, &s1).unwrap();
    assert!(manager.acquire_session(&id_a, &s1).is_ok(), "idempotent");
    assert!(manager.acquire_session(&id_a, &s2).is_err());
    // A different runtime has its own quota and cannot take another
    // runtime's session.
    assert!(manager.acquire_session(&id_b, &s1).is_err());
    manager.acquire_session(&id_b, &s2).unwrap();

    let t1 = TurnId::from("t1");
    let t2 = TurnId::from("t2");
    manager.register_turn(&id_a, &s1, &t1).unwrap();
    assert!(
        manager.register_turn(&id_a, &s1, &t2).is_err(),
        "turn limit"
    );
    assert!(
        manager.register_turn(&id_b, &s2, &t1).is_err(),
        "turn ids are globally unique"
    );
    manager.register_turn(&id_b, &s2, &t2).unwrap();
    manager
        .complete_turn(&id_a, &t1, TurnStatus::Completed)
        .unwrap();
    let t3 = TurnId::from("t3");
    manager.register_turn(&id_a, &s1, &t3).unwrap();
    assert_eq!(manager.active_turn_count(&id_a), 1);
    manager.release_session(&id_a, &s1).unwrap();
    assert_eq!(manager.active_session_count(&id_a), 0);
    manager.acquire_session(&id_a, &s1).unwrap();
    assert_eq!(manager.active_session_count(&id_a), 1);
}

#[test]
fn completion_requires_terminal_status() {
    let manager = AgentRuntimeManager::new();
    let id = manager
        .register_runtime(key("p", "claude", "w", "fp"), fake_driver())
        .unwrap();
    let session = SessionId::from("s");
    let turn = TurnId::from("t");
    manager.acquire_session(&id, &session).unwrap();
    manager.register_turn(&id, &session, &turn).unwrap();
    assert!(
        manager
            .complete_turn(&id, &turn, TurnStatus::Running)
            .is_err()
    );
    manager
        .complete_turn(&id, &turn, TurnStatus::Cancelled)
        .unwrap();
    assert!(!manager.is_turn_active(&turn));
    assert!(!manager.is_unknown_turn(&turn));
    assert!(manager.can_replay_turn(&turn));
}

#[tokio::test]
async fn exit_marks_turns_unknown_and_blocks_replay_until_reconciled() {
    let manager = AgentRuntimeManager::new();
    let mut receiver = manager.subscribe();
    let id = manager
        .register_runtime(key("p", "claude", "w", "fp"), fake_driver())
        .unwrap();
    let session = SessionId::from("s");
    let turn = TurnId::from("t");
    manager.acquire_session(&id, &session).unwrap();
    manager.register_turn(&id, &session, &turn).unwrap();
    let mut info = manager.runtime_info(&id).unwrap();
    assert_eq!(info.active_sessions, 1);
    assert_eq!(info.active_turns, 1);

    let notification = manager
        .notify_process_exit(
            &id,
            Some(AgentError::with_kind(AgentErrorKind::ProcessExited, "boom")),
        )
        .unwrap();
    assert_eq!(notification.interrupted_turns.len(), 1);
    assert_eq!(notification.interrupted_turns[0].turn_id, turn);
    assert_eq!(
        notification.interrupted_turns[0].status,
        TurnStatus::Unknown
    );
    assert!(!notification.interrupted_turns[0].replay_allowed);
    assert!(manager.is_unknown_turn(&turn));
    assert!(!manager.can_replay_turn(&turn));
    assert!(manager.register_turn(&id, &session, &turn).is_err());

    let received = match receiver.try_recv().unwrap() {
        RuntimeNotification::ProcessExited(event) => event,
        other => panic!("unexpected notification: {other:?}"),
    };
    assert_eq!(received.runtime_id, id);
    assert_eq!(received.interrupted_turns.len(), 1);

    info = manager.runtime_info(&id).unwrap();
    assert!(!info.alive);
    assert_eq!(info.active_sessions, 0);
    assert_eq!(info.active_turns, 0);
    assert_eq!(info.last_error.as_deref(), Some("boom"));
    // Unknown turns stay in the blocked set even on a new runtime key.
    assert_eq!(manager.unknown_turns().len(), 1);
    manager
        .complete_turn(&id, &turn, TurnStatus::Unknown)
        .unwrap_err();
    assert!(receiver.try_recv().is_err());
}

#[tokio::test]
async fn crash_marks_unknown_and_notifies_subscribers() {
    let manager = AgentRuntimeManager::new();
    let mut receiver = manager.subscribe();
    let id = manager
        .register_runtime(key("p", "claude", "w", "fp"), fake_driver())
        .unwrap();
    let session = SessionId::from("s");
    let turn = TurnId::from("t");
    manager.acquire_session(&id, &session).unwrap();
    manager.register_turn(&id, &session, &turn).unwrap();
    let notification = manager
        .notify_process_exit(
            &id,
            Some(AgentError::with_kind(
                AgentErrorKind::ProcessExited,
                "crash",
            )),
        )
        .unwrap();
    assert_eq!(notification.interrupted_turns.len(), 1);
    match receiver.try_recv().unwrap() {
        RuntimeNotification::ProcessExited(event) => {
            assert_eq!(event.runtime_id, id);
        }
        other => panic!("unexpected: {other:?}"),
    }
}

#[tokio::test]
async fn shutdown_all_attempts_every_runtime_and_records_outcomes() {
    let manager = AgentRuntimeManager::new();
    let id_a = manager
        .register_runtime(key("p", "claude", "w", "a"), fake_driver())
        .unwrap();
    let id_b = manager
        .register_runtime(key("p", "claude", "w", "b"), fake_driver())
        .unwrap();
    let session = SessionId::from("s");
    let turn = TurnId::from("t");
    manager.acquire_session(&id_a, &session).unwrap();
    manager.register_turn(&id_a, &session, &turn).unwrap();

    let report = manager.shutdown_all().await;
    assert_eq!(report.total, 2);
    assert!(report.is_ok());
    assert_eq!(report.succeeded.len(), 2);
    assert_eq!(report.interrupted_turns.len(), 1);
    assert!(manager.is_shutting_down());
    assert!(
        manager
            .register_runtime(key("p", "claude", "w", "c"), fake_driver())
            .is_err()
    );
    assert!(!manager.is_runtime_alive(&id_a));
    assert!(!manager.is_runtime_alive(&id_b));
    assert!(manager.health(&id_a).is_some());
    assert!(!manager.health(&id_a).unwrap().process_alive);
}

#[tokio::test]
async fn provider_snapshots_cache_tracks_runtime_and_version() {
    let manager = AgentRuntimeManager::new();
    let id_a = manager
        .register_runtime(key("p", "fake", "w", "a"), fake_driver())
        .unwrap();
    let id_b = manager
        .register_runtime(key("p", "fake", "w", "b"), fake_driver())
        .unwrap();
    let context = DriverContext {
        profile_id: "p".into(),
        conversation_id: "c".into(),
        session_id: "s".into(),
        workspace_id: "w".into(),
        cwd: std::env::temp_dir(),
        display_locale: larkline_i18n::DisplayLocale::default(),
    };
    let snapshot = manager
        .refresh_provider_snapshot(&id_a, &context)
        .await
        .unwrap();
    assert_eq!(snapshot.descriptor.id, ProviderId::from("fake"));
    assert!(manager.provider_snapshot(&id_a).is_some());
    assert_eq!(
        manager.latest_provider_snapshot(&snapshot.descriptor.id),
        Some(snapshot.clone())
    );
    assert!(
        manager
            .latest_snapshot_age_secs(&snapshot.descriptor.id)
            .is_some()
    );
    assert_eq!(
        manager.provider_capabilities_for(&snapshot.descriptor.id),
        Some(snapshot.capabilities.clone())
    );
    assert_eq!(
        manager.runtime_info(&id_a).unwrap().version,
        snapshot.descriptor.version
    );

    // Runtime-scoped invalidation doesn't touch other runtimes.
    let snapshot_b = manager
        .refresh_provider_snapshot(&id_b, &context)
        .await
        .unwrap();
    assert!(manager.invalidate_runtime_snapshot(&id_a));
    assert!(manager.provider_snapshot(&id_a).is_none());
    assert_eq!(manager.provider_snapshot(&id_b), Some(snapshot_b.clone()));

    // Version-scoped invalidation matches the descriptor version.
    let mut versioned = snapshot_b.clone();
    versioned.descriptor.version = Some("1.2.3".into());
    manager.store_provider_snapshot(&id_b, versioned).unwrap();
    assert_eq!(
        manager.invalidate_snapshots_by_version(&snapshot.descriptor.id, "1.2.3"),
        1
    );
    assert!(manager.provider_snapshot(&id_b).is_none());

    let stored = snapshot.clone();
    manager.store_provider_snapshot(&id_b, stored).unwrap();
    assert!(
        !manager
            .invalidate_snapshot_if_version_changed(&id_b, snapshot.descriptor.version.as_deref())
    );
    assert!(manager.invalidate_snapshot_if_version_changed(&id_b, Some("9.9.9")));
    assert!(manager.provider_snapshot(&id_b).is_none());
}

#[tokio::test]
async fn exit_invalidates_cached_snapshot() {
    let manager = AgentRuntimeManager::new();
    let id = manager
        .register_runtime(key("p", "fake", "w", "a"), fake_driver())
        .unwrap();
    let context = DriverContext {
        profile_id: "p".into(),
        conversation_id: "c".into(),
        session_id: "s".into(),
        workspace_id: "w".into(),
        cwd: std::env::temp_dir(),
        display_locale: larkline_i18n::DisplayLocale::default(),
    };
    manager
        .refresh_provider_snapshot(&id, &context)
        .await
        .unwrap();
    assert!(manager.provider_snapshot(&id).is_some());
    manager.notify_process_exit(&id, None).unwrap();
    assert!(manager.provider_snapshot(&id).is_none());
    assert!(
        manager
            .latest_provider_snapshot(&ProviderId::from("fake"))
            .is_none()
    );
}

#[tokio::test]
async fn manager_integrates_driver_turn_lifecycle() {
    let manager = AgentRuntimeManager::new();
    let driver = fake_driver();
    let id = manager
        .register_runtime(key("p", "fake", "w", "fp"), driver)
        .unwrap();
    let session = SessionId::from("s");
    let turn = TurnId::from("t");
    manager.acquire_session(&id, &session).unwrap();
    manager.register_turn(&id, &session, &turn).unwrap();
    manager
        .complete_turn(&id, &turn, TurnStatus::Completed)
        .unwrap();
    let _ = Duration::from_millis(10);
    let report = manager.shutdown_all().await;
    assert!(report.is_ok());
}

#[tokio::test]
async fn shutdown_all_is_idempotent() {
    let manager = AgentRuntimeManager::new();
    manager
        .register_runtime(key("p", "claude", "w", "a"), fake_driver())
        .unwrap();
    let first = manager.shutdown_all().await;
    assert_eq!(first.total, 1);
    let second = manager.shutdown_all().await;
    assert_eq!(second.total, 0);
}
#[test]
fn end_session_releases_slot_and_parks_active_turns_unknown() {
    let manager = AgentRuntimeManager::new();
    let runtime_id = manager
        .register_runtime(key("p", "fake", "w", "fp"), fake_driver())
        .unwrap();
    let session = SessionId::from("session-end");
    let turn = TurnId::from("turn-end");
    manager.acquire_session(&runtime_id, &session).unwrap();
    manager.register_turn(&runtime_id, &session, &turn).unwrap();
    assert_eq!(manager.active_session_count(&runtime_id), 1);
    assert!(manager.is_turn_active(&turn));

    manager.end_session(&runtime_id, &session).unwrap();
    assert_eq!(manager.active_session_count(&runtime_id), 0);
    assert!(!manager.is_turn_active(&turn));
    assert!(manager.is_unknown_turn(&turn));
    assert!(!manager.can_replay_turn(&turn));
    // Idempotent second end.
    manager.end_session(&runtime_id, &session).unwrap();
}
