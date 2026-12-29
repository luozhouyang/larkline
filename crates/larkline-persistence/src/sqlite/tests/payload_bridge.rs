use super::*;

#[tokio::test]
async fn outbox_stale_sending_is_reclaimed_and_concurrent_claim_single_winner() {
    use larkline_contract::ports::durable::OutboxRepository;
    let store = SqliteStore::open_in_memory().unwrap();
    let entry = outbox_entry(
        "outbox-stale",
        "feishu:card",
        "turn-1",
        1,
        OutboxStatus::Pending,
        None,
    );
    store.enqueue(&entry).await.unwrap();
    let claimed = store.claim("outbox-stale", ts(0)).await.unwrap().unwrap();
    assert_eq!(claimed.status, OutboxStatus::Sending);
    assert_eq!(claimed.next_attempt_at, Some(ts(0)));
    // Second immediate claim loses while sending and not yet stale.
    assert!(store.claim("outbox-stale", ts(0)).await.unwrap().is_none());

    // Crash between claim and mark_sent/mark_retry: not due before timeout,
    // then reclaimable exactly at the timeout boundary.
    assert!(
        store
            .due(ts(OUTBOX_SENDING_TIMEOUT_SECS - 1), 10)
            .await
            .unwrap()
            .is_empty()
    );
    let due = store
        .due(ts(OUTBOX_SENDING_TIMEOUT_SECS), 10)
        .await
        .unwrap();
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].id, "outbox-stale");
    let reclaimed = store
        .claim("outbox-stale", ts(OUTBOX_SENDING_TIMEOUT_SECS))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reclaimed.status, OutboxStatus::Sending);
    assert_eq!(
        reclaimed.next_attempt_at,
        Some(ts(OUTBOX_SENDING_TIMEOUT_SECS))
    );
    assert!(
        store
            .claim("outbox-stale", ts(OUTBOX_SENDING_TIMEOUT_SECS))
            .await
            .unwrap()
            .is_none()
    );
    store
        .mark_sent("outbox-stale", ts(OUTBOX_SENDING_TIMEOUT_SECS + 1))
        .await
        .unwrap();
    let sent = store.get("outbox-stale").await.unwrap().unwrap();
    assert_eq!(sent.status, OutboxStatus::Sent);

    // Concurrent claims have exactly one winner.
    let entry = outbox_entry(
        "outbox-concurrent",
        "feishu:card",
        "turn-2",
        1,
        OutboxStatus::Pending,
        None,
    );
    store.enqueue(&entry).await.unwrap();
    let now = ts(0);
    let (left, right) = tokio::join!(
        store.claim("outbox-concurrent", now),
        store.claim("outbox-concurrent", now),
    );
    let winners = usize::from(left.unwrap().is_some()) + usize::from(right.unwrap().is_some());
    assert_eq!(winners, 1);
}

#[tokio::test]
async fn event_and_outbox_payloads_scrub_secrets_before_sqlite() {
    use larkline_contract::ports::durable::{EventRepository, OutboxRepository};
    let store = SqliteStore::open_in_memory().unwrap();

    let event = event_envelope(
        "event-secret",
        1,
        "hello alice Authorization: Bearer super-secret-token password=hunter2",
    );
    assert!(store.append(&event, ts(10)).await.unwrap());
    let stored = EventRepository::get(&store, &EventId::new("event-secret"))
        .await
        .unwrap()
        .unwrap();
    let AgentEvent::TextDelta { text, .. } = &stored.envelope.event else {
        panic!("expected text delta");
    };
    assert!(!text.contains("super-secret-token"), "{text}");
    assert!(!text.contains("hunter2"), "{text}");
    assert!(text.contains("alice"), "{text}");
    assert!(text.contains("[REDACTED]"), "{text}");

    let raw_payload: String = store
        .lock_conn()
        .query_row(
            "SELECT payload_json FROM events WHERE event_id = ?1",
            ["event-secret"],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!raw_payload.contains("super-secret-token"), "{raw_payload}");
    assert!(!raw_payload.contains("hunter2"), "{raw_payload}");
    assert!(raw_payload.contains("alice"), "{raw_payload}");

    let mut entry = outbox_entry(
        "outbox-secret",
        "feishu:card",
        "turn-secret",
        1,
        OutboxStatus::Pending,
        None,
    );
    entry.payload = json!({
        "authorization": "Bearer outbox-secret-token",
        "api_key": "sk-outbox-key",
        "user": "alice",
        "nested": { "password": "nested-password", "id": "keep-id" },
        "secret": { "source": "exec", "provider": "bridge", "id": "secret-ref", "leak": "x" }
    });
    store.enqueue(&entry).await.unwrap();
    let raw_payload: String = store
        .lock_conn()
        .query_row(
            "SELECT payload_json FROM outbox WHERE id = ?1",
            ["outbox-secret"],
            |row| row.get(0),
        )
        .unwrap();
    for secret in ["outbox-secret-token", "sk-outbox-key", "nested-password"] {
        assert!(!raw_payload.contains(secret), "{raw_payload}");
    }
    assert!(raw_payload.contains("keep-id"), "{raw_payload}");
    assert!(raw_payload.contains("\"user\":\"alice\""), "{raw_payload}");
    assert!(raw_payload.contains("secret-ref"), "{raw_payload}");
    assert!(!raw_payload.contains("\"leak\""), "{raw_payload}");
    assert!(raw_payload.contains("[REDACTED]"), "{raw_payload}");
    let stored = OutboxRepository::get(&store, "outbox-secret")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.payload["user"], json!("alice"));
    assert_eq!(stored.payload["nested"]["id"], json!("keep-id"));
    assert_eq!(
        stored.payload["secret"],
        json!({"source": "exec", "provider": "bridge", "id": "secret-ref"})
    );
    assert_eq!(stored.payload["authorization"], json!("[REDACTED]"));
}

#[tokio::test]
async fn durable_runtime_bridge_writes_live_turn_and_unified_events() {
    use larkline_contract::ports::durable::{
        AgentSessionRepository, EventRepository, InboundMessageRepository, InteractionRepository,
        OutboxRepository, TurnRepository,
    };
    use larkline_core::application::durable_runtime::{BeginRun, DurableRuntime};
    use larkline_kernel::config::AgentKind;
    use larkline_kernel::domain::agent_event::{AgentEvent, AgentEventEnvelope};
    use larkline_kernel::domain::{AgentTransport, EventId};

    let store = SqliteStore::open_in_memory().unwrap();
    let turns: Arc<dyn TurnRepository> = Arc::new(store.clone());
    let events: Arc<dyn EventRepository> = Arc::new(store.clone());
    let interactions: Arc<dyn InteractionRepository> = Arc::new(store.clone());
    let outbox: Arc<dyn OutboxRepository> = Arc::new(store.clone());
    let agent_sessions: Arc<dyn AgentSessionRepository> = Arc::new(store.clone());
    let inbound: Arc<dyn InboundMessageRepository> = Arc::new(store.clone());
    let durable = DurableRuntime::new(turns, events, interactions, outbox, agent_sessions, inbound);
    let BeginRun::Active(mut run) = durable
        .begin_run(
            "oc_live",
            AgentKind::Claude,
            AgentTransport::NativeStdio,
            std::path::PathBuf::from("/workspace"),
            "message:om_live",
            std::time::Duration::from_secs(60),
        )
        .await
        .unwrap()
    else {
        panic!("first run must be active");
    };
    let sequence = std::sync::atomic::AtomicU64::new(1);
    let session_id = run.session_id().clone();
    let agent_session_id = run.agent_session_id().clone();
    let turn_id = run.turn_id().clone();
    let provider_id = run.provider_id().clone();
    let envelope = |event| AgentEventEnvelope {
        event_id: EventId::new(format!(
            "evt-{}",
            sequence.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        )),
        session_id: session_id.clone(),
        agent_session_id: agent_session_id.clone(),
        turn_id: Some(turn_id.clone()),
        provider_id: provider_id.clone(),
        sequence: 0,
        occurred_at: chrono::Utc::now(),
        event,
        native: None,
    };
    run.record(envelope(AgentEvent::TurnStarted)).await.unwrap();
    run.record(envelope(AgentEvent::TextDelta {
        message_id: None,
        text: "hello".into(),
    }))
    .await
    .unwrap();

    assert_eq!(
        TurnRepository::get(&store, &turn_id)
            .await
            .unwrap()
            .unwrap()
            .status,
        TurnStatus::Running
    );
    let stored_events = EventRepository::list_by_turn(&store, &turn_id)
        .await
        .unwrap();
    assert!(
        stored_events
            .iter()
            .any(|event| matches!(event.envelope.event, AgentEvent::TextDelta { .. }))
    );
    assert_eq!(
        AgentSessionRepository::get(&store, run.agent_session_id())
            .await
            .unwrap()
            .unwrap()
            .provider_id
            .as_str(),
        "claude"
    );

    run.record(envelope(AgentEvent::TurnCompleted))
        .await
        .unwrap();
    run.finish(TurnStatus::Completed, None).await;
    assert_eq!(
        TurnRepository::get(&store, &turn_id)
            .await
            .unwrap()
            .unwrap()
            .status,
        TurnStatus::Completed
    );

    // Duplicate idempotency key must return the existing turn instead of
    // creating a second turn.
    assert!(matches!(
        durable
            .begin_run(
                "oc_live",
                AgentKind::Claude,
                AgentTransport::NativeStdio,
                std::path::PathBuf::from("/workspace"),
                "message:om_live",
                std::time::Duration::from_secs(60),
            )
            .await
            .unwrap(),
        BeginRun::Duplicate(_)
    ));
    assert_eq!(
        TurnRepository::list_by_session(&store, &session_id)
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn inbound_message_mark_seen_is_idempotent() {
    use chrono::Utc;
    use larkline_contract::ports::durable::InboundMessageRepository;
    let store = SqliteStore::open_in_memory().unwrap();
    assert!(store.mark_seen("om_1", "oc_1", Utc::now()).await.unwrap());
    assert!(
        !store.mark_seen("om_1", "oc_1", Utc::now()).await.unwrap(),
        "redelivered inbound message id must be rejected"
    );
    assert!(store.mark_seen("om_2", "oc_1", Utc::now()).await.unwrap());
}

#[test]
fn diagnostics_reports_schema_counts_without_async() {
    use larkline_contract::ports::durable::{
        InteractionRepository, OutboxRepository, TurnRepository,
    };
    let store = SqliteStore::open_in_memory().unwrap();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        OutboxRepository::enqueue(
            &store,
            &outbox_entry(
                "o-pending",
                "feishu:card",
                "t-1",
                1,
                OutboxStatus::Pending,
                None,
            ),
        )
        .await
        .unwrap();
        let mut dead = outbox_entry(
            "o-dead-diag",
            "feishu:card",
            "t-dead",
            1,
            OutboxStatus::DeadLetter,
            None,
        );
        dead.last_error = Some("boom".to_string());
        OutboxRepository::enqueue(&store, &dead).await.unwrap();
        OutboxRepository::enqueue(
            &store,
            &outbox_entry(
                "o-retry",
                "feishu:card",
                "t-2",
                1,
                OutboxStatus::Retry,
                None,
            ),
        )
        .await
        .unwrap();
        OutboxRepository::enqueue(
            &store,
            &outbox_entry(
                "o-sending",
                "feishu:card",
                "t-3",
                1,
                OutboxStatus::Sending,
                None,
            ),
        )
        .await
        .unwrap();
        InteractionRepository::insert(
            &store,
            &interaction("diag-interaction", "turn-diag", Some(ts(600))),
        )
        .await
        .unwrap();
        TurnRepository::insert(
            &store,
            &turn(
                "turn-unknown-diag",
                "key-unknown-diag",
                1,
                TurnStatus::Unknown,
            ),
        )
        .await
        .unwrap();
    });

    let diagnostics = store.diagnostics().unwrap();
    assert_eq!(
        diagnostics.schema_version,
        SqliteStore::current_schema_version()
    );
    assert_eq!(
        diagnostics.expected_schema_version,
        SqliteStore::current_schema_version()
    );
    assert_eq!(
        diagnostics.last_migration_version,
        Some(SqliteStore::current_schema_version())
    );
    assert!(
        diagnostics
            .last_migration_description
            .as_deref()
            .is_some_and(|description| !description.is_empty())
    );
    assert_eq!(diagnostics.outbox_pending, 1);
    assert_eq!(diagnostics.outbox_retry, 1);
    assert_eq!(diagnostics.outbox_sending, 1);
    assert_eq!(diagnostics.interactions_pending, 1);
    assert_eq!(diagnostics.turns_unknown, 1);
    assert_eq!(diagnostics.outbox_dead_letter, 1);
    assert!(
        diagnostics
            .oldest_outbox_age_secs
            .is_some_and(|age| age > 0)
    );
    assert!(
        diagnostics
            .oldest_interaction_age_secs
            .is_some_and(|age| age > 0)
    );
    assert_eq!(diagnostics.unknown_turn_ids, vec!["turn-unknown-diag"]);
    assert_eq!(diagnostics.dead_letter_recent, vec!["o-dead-diag: boom"]);
}
