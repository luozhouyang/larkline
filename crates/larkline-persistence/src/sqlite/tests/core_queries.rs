use super::*;

#[test]
fn schema_migration_creates_tables_and_is_idempotent() {
    let store = SqliteStore::open_in_memory().unwrap();
    assert_eq!(
        store.schema_version().unwrap(),
        SqliteStore::current_schema_version()
    );
    let validation = store.validate_schema().unwrap();
    assert!(validation.is_ok(), "validation: {validation:?}");
    assert_eq!(validation.version, SqliteStore::current_schema_version());
    assert!(validation.missing_tables.is_empty());

    // Running migrations again is a no-op.
    store.migrate().unwrap();
    assert_eq!(
        store.schema_version().unwrap(),
        SqliteStore::current_schema_version()
    );
    store.require_valid_schema().unwrap();
}

#[tokio::test]
async fn reopen_persists_all_record_types() {
    use larkline_contract::ports::durable::{
        AgentSessionRepository, ConversationRepository, WorkspaceRecordRepository,
    };
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("nested").join("larkline.sqlite3");
    {
        let store = SqliteStore::open(&db_path).unwrap();
        store
            .upsert_profile_config("bot", "bot", &json!({"agentKind": "claude"}))
            .unwrap();
        ConversationRepository::upsert(&store, &conversation("conv-1", "oc_1", None))
            .await
            .unwrap();
        WorkspaceRecordRepository::upsert(&store, &workspace("ws-1", "main", "/work"))
            .await
            .unwrap();
        store
            .upsert_session_record(&larkline_kernel::domain::Session {
                id: SessionId::new("session-1"),
                conversation_id: ConversationScopeId::new("conv-1"),
                workspace_id: WorkspaceId::new("ws-1"),
                active_provider: ProviderId::new("claude"),
                status: larkline_kernel::domain::SessionStatus::Active,
                created_at: ts(0),
                updated_at: ts(1),
            })
            .unwrap();
        AgentSessionRepository::upsert(
            &store,
            &agent_session("agent-1", AgentSessionStatus::Active),
        )
        .await
        .unwrap();
        larkline_contract::ports::durable::TurnRepository::insert(
            &store,
            &turn("turn-1", "key-1", 1, TurnStatus::Running),
        )
        .await
        .unwrap();
        assert!(
            larkline_contract::ports::durable::EventRepository::append(
                &store,
                &event_envelope("event-1", 1, "hello"),
                ts(2)
            )
            .await
            .unwrap()
        );
        larkline_contract::ports::durable::InteractionRepository::insert(
            &store,
            &interaction("interaction-1", "turn-1", Some(ts(600))),
        )
        .await
        .unwrap();
        assert!(
            larkline_contract::ports::durable::OutboxRepository::enqueue(
                &store,
                &outbox_entry(
                    "outbox-1",
                    "feishu:card",
                    "turn-1",
                    1,
                    OutboxStatus::Pending,
                    None,
                )
            )
            .await
            .unwrap()
        );
    }

    let reopened = SqliteStore::open(&db_path).unwrap();
    assert_eq!(
        reopened.schema_version().unwrap(),
        SqliteStore::current_schema_version()
    );
    assert_eq!(
        reopened.get_profile_config("bot").unwrap().unwrap().name,
        "bot"
    );
    assert_eq!(
        ConversationRepository::get(&reopened, &ConversationScopeId::new("conv-1"))
            .await
            .unwrap()
            .unwrap()
            .chat_id,
        "oc_1"
    );
    assert_eq!(
        WorkspaceRecordRepository::get(&reopened, &WorkspaceId::new("ws-1"))
            .await
            .unwrap()
            .unwrap()
            .name,
        "main"
    );
    assert_eq!(
        reopened
            .get_session_record(&SessionId::new("session-1"))
            .unwrap()
            .unwrap()
            .active_provider,
        ProviderId::new("claude")
    );
    assert_eq!(
        AgentSessionRepository::get(&reopened, &AgentSessionRecordId::new("agent-1"))
            .await
            .unwrap()
            .unwrap()
            .status,
        AgentSessionStatus::Active
    );
    let stored_turn =
        larkline_contract::ports::durable::TurnRepository::get(&reopened, &TurnId::new("turn-1"))
            .await
            .unwrap()
            .unwrap();
    assert_eq!(stored_turn.status, TurnStatus::Running);
    assert_eq!(stored_turn.idempotency_key, "key-1");
    let stored_event = larkline_contract::ports::durable::EventRepository::get(
        &reopened,
        &EventId::new("event-1"),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(stored_event.envelope.sequence, 1);
    assert_eq!(stored_event.persisted_at, ts(2));
    assert_eq!(
        larkline_contract::ports::durable::InteractionRepository::get(
            &reopened,
            &InteractionId::new("interaction-1")
        )
        .await
        .unwrap()
        .unwrap()
        .status,
        InteractionStatus::Pending
    );
    let stored_outbox =
        larkline_contract::ports::durable::OutboxRepository::get(&reopened, "outbox-1")
            .await
            .unwrap()
            .unwrap();
    assert_eq!(stored_outbox.status, OutboxStatus::Pending);
    assert_eq!(stored_outbox.payload, json!({"card": "update"}));
}

#[tokio::test]
async fn turn_insert_is_idempotent_by_key_and_sequence_conditional() {
    use larkline_contract::ports::durable::TurnRepository;
    let store = SqliteStore::open_in_memory().unwrap();
    let first = turn("turn-1", "idem-1", 1, TurnStatus::Created);
    store.insert(&first).await.unwrap();
    // Same key/different id is a no-op (duplicate inbound message).
    let duplicate = turn("turn-2", "idem-1", 1, TurnStatus::Created);
    store.insert(&duplicate).await.unwrap();

    let found = store
        .find_by_idempotency_key("idem-1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found.id, TurnId::new("turn-1"));
    assert_eq!(
        store
            .list_by_session(&SessionId::new("session-1"))
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        store
            .next_sequence(&SessionId::new("session-1"))
            .await
            .unwrap(),
        2
    );

    // Conditional status update only matches the expected state.
    let wrong = store
        .update_status(
            &TurnId::new("turn-1"),
            TurnStatus::Running,
            TurnStatus::Completed,
            None,
        )
        .await
        .unwrap();
    assert!(!wrong);
    assert_eq!(
        store
            .get(&TurnId::new("turn-1"))
            .await
            .unwrap()
            .unwrap()
            .status,
        TurnStatus::Created
    );

    assert!(
        store
            .update_status(
                &TurnId::new("turn-1"),
                TurnStatus::Created,
                TurnStatus::Queued,
                None,
            )
            .await
            .unwrap()
    );
    assert!(
        store
            .update_status(
                &TurnId::new("turn-1"),
                TurnStatus::Queued,
                TurnStatus::Starting,
                None,
            )
            .await
            .unwrap()
    );
    assert!(
        store
            .update_status(
                &TurnId::new("turn-1"),
                TurnStatus::Starting,
                TurnStatus::Running,
                None,
            )
            .await
            .unwrap()
    );
    let running = store.get(&TurnId::new("turn-1")).await.unwrap().unwrap();
    assert_eq!(running.status, TurnStatus::Running);
    assert!(running.started_at.is_some());

    // Terminal transitions are rejected even when expected matches.
    assert!(
        store
            .update_status(
                &TurnId::new("turn-1"),
                TurnStatus::Running,
                TurnStatus::Interrupted,
                Some(&AgentError::new("provider interrupted")),
            )
            .await
            .unwrap()
    );
    let terminal = store.get(&TurnId::new("turn-1")).await.unwrap().unwrap();
    assert_eq!(terminal.status, TurnStatus::Interrupted);
    assert!(terminal.completed_at.is_some());
    assert_eq!(
        terminal.error.as_ref().map(|err| err.message.as_str()),
        Some("provider interrupted")
    );
    assert!(
        !store
            .update_status(
                &TurnId::new("turn-1"),
                TurnStatus::Interrupted,
                TurnStatus::Running,
                None,
            )
            .await
            .unwrap()
    );

    // A second turn at the same sequence is rejected by UNIQUE(session, seq),
    // while next_sequence accounts for existing turns.
    assert!(
        store
            .insert(&turn("turn-3", "idem-3", 1, TurnStatus::Created))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn event_append_is_idempotent_by_agent_session_sequence() {
    use larkline_contract::ports::durable::EventRepository;
    let store = SqliteStore::open_in_memory().unwrap();
    let event = event_envelope("event-1", 1, "hello");
    assert!(store.append(&event, ts(10)).await.unwrap());
    // Exact retry returns false and does not overwrite persisted_at.
    assert!(!store.append(&event, ts(20)).await.unwrap());
    let stored = store.get(&EventId::new("event-1")).await.unwrap().unwrap();
    assert_eq!(stored.persisted_at, ts(10));
    assert_eq!(
        store
            .latest_sequence(&AgentSessionRecordId::new("agent-1"))
            .await
            .unwrap(),
        Some(1)
    );

    // Different payload at same sequence is a conflict, not silent overwrite.
    let conflicting = event_envelope("event-2", 1, "different");
    assert!(store.append(&conflicting, ts(30)).await.is_err());
    assert_eq!(
        store
            .list_by_turn(&TurnId::new("turn-1"))
            .await
            .unwrap()
            .len(),
        1
    );

    // Next sequence appends normally.
    let event2 = event_envelope("event-3", 2, "world");
    assert!(store.append(&event2, ts(40)).await.unwrap());
    let events = store
        .list_by_session(&SessionId::new("session-1"))
        .await
        .unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].envelope.sequence, 1);
    assert_eq!(events[1].envelope.sequence, 2);
}

#[tokio::test]
async fn event_retention_prunes_non_critical_events() {
    use larkline_contract::ports::durable::EventRepository;
    let store = SqliteStore::open_in_memory().unwrap();
    let delta = event_envelope("event-delta", 1, "delta");
    assert!(store.append(&delta, ts(10)).await.unwrap());
    let started = AgentEventEnvelope {
        event_id: EventId::new("event-start"),
        session_id: SessionId::new("session-1"),
        agent_session_id: AgentSessionRecordId::new("agent-1"),
        turn_id: Some(TurnId::new("turn-1")),
        provider_id: ProviderId::new("claude"),
        sequence: 2,
        occurred_at: ts(11),
        event: AgentEvent::TurnStarted,
        native: None,
    };
    assert!(store.append(&started, ts(11)).await.unwrap());

    let pruned = store.prune_before(ts(100), true).await.unwrap();
    assert_eq!(pruned, 1);
    let remaining = store
        .list_by_session(&SessionId::new("session-1"))
        .await
        .unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].envelope.event_id, EventId::new("event-start"));
}

#[tokio::test]
async fn interactions_resolve_conditionally_cancel_and_expire() {
    use larkline_contract::ports::durable::InteractionRepository;
    let store = SqliteStore::open_in_memory().unwrap();
    store
        .insert(&interaction("i-pending", "turn-1", Some(ts(100))))
        .await
        .unwrap();
    store
        .insert(&interaction("i-expired", "turn-1", Some(ts(5))))
        .await
        .unwrap();
    store
        .insert(&interaction("i-future", "turn-2", Some(ts(1000))))
        .await
        .unwrap();

    assert_eq!(
        store
            .list_by_turn(&TurnId::new("turn-1"))
            .await
            .unwrap()
            .len(),
        2
    );

    // Expire due only marks the overdue interaction.
    let expired = store.expire_due(ts(10)).await.unwrap();
    assert_eq!(expired, 1);
    assert_eq!(
        store
            .get(&InteractionId::new("i-expired"))
            .await
            .unwrap()
            .unwrap()
            .status,
        InteractionStatus::Expired
    );

    // Conditional resolve: first wins, second returns false.
    let response = InteractionResponse::Cancelled {
        reason: "cancelled".to_string(),
    };
    assert!(
        store
            .resolve(
                &InteractionId::new("i-pending"),
                InteractionStatus::Cancelled,
                Some("ou_admin"),
                Some(&response),
                ts(20),
            )
            .await
            .unwrap()
    );
    assert!(
        !store
            .resolve(
                &InteractionId::new("i-pending"),
                InteractionStatus::Responded,
                None,
                None,
                ts(21),
            )
            .await
            .unwrap()
    );
    // Resolving an expired terminal interaction also returns false.
    assert!(
        !store
            .resolve(
                &InteractionId::new("i-expired"),
                InteractionStatus::Cancelled,
                None,
                None,
                ts(22),
            )
            .await
            .unwrap()
    );
    let stored = store
        .get(&InteractionId::new("i-pending"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, InteractionStatus::Cancelled);
    assert_eq!(stored.responder_user_id.as_deref(), Some("ou_admin"));
    assert_eq!(stored.response, Some(response));

    // Non-terminal target status is rejected.
    assert!(
        !store
            .resolve(
                &InteractionId::new("i-future"),
                InteractionStatus::Resolving,
                None,
                None,
                ts(30),
            )
            .await
            .unwrap_or(true)
    );

    // Batch cancel by turn closes remaining pending interactions.
    assert_eq!(
        store
            .list_pending()
            .await
            .unwrap()
            .into_iter()
            .map(|item| item.id)
            .collect::<Vec<_>>(),
        vec![InteractionId::new("i-future")]
    );
    let cancelled = store
        .cancel_for_turn(&TurnId::new("turn-2"), "turn gone")
        .await
        .unwrap();
    assert_eq!(cancelled, 1);
    let future = store
        .get(&InteractionId::new("i-future"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(future.status, InteractionStatus::Cancelled);
    assert_eq!(
        future.response,
        Some(InteractionResponse::Cancelled {
            reason: "turn gone".to_string()
        })
    );
    assert!(store.list_pending().await.unwrap().is_empty());
}

#[tokio::test]
async fn outbox_enqueue_due_claim_retry_and_dead_letter() {
    use larkline_contract::ports::durable::OutboxRepository;
    let store = SqliteStore::open_in_memory().unwrap();
    let entry = outbox_entry(
        "outbox-1",
        "feishu:card",
        "turn-1",
        1,
        OutboxStatus::Pending,
        None,
    );
    assert!(store.enqueue(&entry).await.unwrap());
    // Unique(destination, aggregate_id, aggregate_version) rejects duplicate.
    let mut duplicate = entry.clone();
    duplicate.id = "outbox-2".to_string();
    assert!(!store.enqueue(&duplicate).await.unwrap());

    let future = outbox_entry(
        "outbox-future",
        "feishu:card",
        "turn-1",
        2,
        OutboxStatus::Pending,
        Some(ts(100)),
    );
    assert!(store.enqueue(&future).await.unwrap());
    assert_eq!(store.pending_count().await.unwrap(), 2);

    // Only due entries are returned.
    let due = store.due(ts(0), 10).await.unwrap();
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].id, "outbox-1");

    // Conditional claim: first succeeds, second fails while sending.
    let claimed = store.claim("outbox-1", ts(0)).await.unwrap().unwrap();
    assert_eq!(claimed.status, OutboxStatus::Sending);
    assert!(store.claim("outbox-1", ts(0)).await.unwrap().is_none());
    // A not-yet-due entry cannot be claimed.
    assert!(store.claim("outbox-future", ts(0)).await.unwrap().is_none());

    // Mark retry and schedule; not due before next_attempt_at.
    store
        .mark_retry("outbox-1", 1, ts(50), "temporary")
        .await
        .unwrap();
    let retry = store.get("outbox-1").await.unwrap().unwrap();
    assert_eq!(retry.status, OutboxStatus::Retry);
    assert_eq!(retry.attempts, 1);
    assert_eq!(retry.last_error.as_deref(), Some("temporary"));
    assert!(store.due(ts(49), 10).await.unwrap().is_empty());
    assert_eq!(store.due(ts(50), 10).await.unwrap().len(), 1);

    // Dead letter and sent transitions.
    store.mark_dead_letter("outbox-1", "gave up").await.unwrap();
    let dead = store.get("outbox-1").await.unwrap().unwrap();
    assert_eq!(dead.status, OutboxStatus::DeadLetter);
    assert_eq!(dead.last_error.as_deref(), Some("gave up"));

    store.mark_sent("outbox-future", ts(100)).await.unwrap();
    let sent = store.get("outbox-future").await.unwrap().unwrap();
    assert_eq!(sent.status, OutboxStatus::Sent);
    assert_eq!(sent.sent_at, Some(ts(100)));
    assert_eq!(store.pending_count().await.unwrap(), 0);
    assert!(store.mark_sent("missing", ts(0)).await.is_err());
}
