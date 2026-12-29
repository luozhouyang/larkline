use super::*;

#[tokio::test]
async fn events_list_by_session_orders_by_occurred_at_across_agent_sessions() {
    use larkline_contract::ports::durable::EventRepository;
    let store = SqliteStore::open_in_memory().unwrap();
    let base = AgentEventEnvelope {
        event_id: EventId::new("evt-agent1-seq1"),
        session_id: SessionId::new("session-order"),
        agent_session_id: AgentSessionRecordId::new("agent-1"),
        turn_id: Some(TurnId::new("turn-1")),
        provider_id: ProviderId::new("claude"),
        sequence: 1,
        occurred_at: ts(10),
        event: AgentEvent::TextDelta {
            message_id: None,
            text: "agent1-first".to_string(),
        },
        native: None,
    };
    let mut agent2 = base.clone();
    agent2.event_id = EventId::new("evt-agent2-seq1");
    agent2.agent_session_id = AgentSessionRecordId::new("agent-2");
    agent2.sequence = 1;
    agent2.occurred_at = ts(1);
    let mut agent1_second = base.clone();
    agent1_second.event_id = EventId::new("evt-agent1-seq2");
    agent1_second.sequence = 2;
    agent1_second.occurred_at = ts(20);
    for event in [&base, &agent2, &agent1_second] {
        assert!(store.append(event, ts(30)).await.unwrap());
    }
    let events = store
        .list_by_session(&SessionId::new("session-order"))
        .await
        .unwrap();
    let ids: Vec<String> = events
        .iter()
        .map(|event| event.envelope.event_id.to_string())
        .collect();
    assert_eq!(
        ids,
        vec![
            "evt-agent2-seq1".to_string(),
            "evt-agent1-seq1".to_string(),
            "evt-agent1-seq2".to_string()
        ]
    );
}

#[tokio::test]
async fn outbox_dead_letters_list_requeue_and_purge() {
    use larkline_contract::ports::durable::OutboxRepository;
    let store = SqliteStore::open_in_memory().unwrap();
    let dead = outbox_entry(
        "dead-1",
        "feishu:card",
        "turn-dead-1",
        1,
        OutboxStatus::DeadLetter,
        None,
    );
    let dead2 = outbox_entry(
        "dead-2",
        "feishu:card",
        "turn-dead-2",
        1,
        OutboxStatus::DeadLetter,
        None,
    );
    assert!(store.enqueue(&dead).await.unwrap());
    assert!(store.enqueue(&dead2).await.unwrap());
    store
        .mark_dead_letter("dead-1", "permanent payload error")
        .await
        .unwrap();
    store
        .mark_dead_letter("dead-2", "second permanent error")
        .await
        .unwrap();
    assert_eq!(store.dead_letter_count().await.unwrap(), 2);
    let listed = store.dead_letters(10).await.unwrap();
    assert_eq!(listed.len(), 2);
    assert!(
        listed
            .iter()
            .all(|entry| entry.status == OutboxStatus::DeadLetter)
    );
    assert_eq!(store.diagnostics().unwrap().outbox_dead_letter, 2);

    // Requeue resets backoff/attempts and makes the entry due again.
    assert!(store.requeue_dead_letter("dead-1", ts(200)).await.unwrap());
    assert!(!store.requeue_dead_letter("dead-1", ts(200)).await.unwrap());
    let requeued = store.get("dead-1").await.unwrap().unwrap();
    assert_eq!(requeued.status, OutboxStatus::Pending);
    assert_eq!(requeued.attempts, 0);
    assert_eq!(requeued.last_error, None);
    assert_eq!(store.dead_letter_count().await.unwrap(), 1);
    assert!(
        store
            .due(ts(200), 10)
            .await
            .unwrap()
            .iter()
            .any(|entry| entry.id == "dead-1")
    );

    // Purge one, then all remaining dead letters.
    assert_eq!(store.purge_dead_letters(Some("dead-2")).await.unwrap(), 1);
    assert_eq!(store.dead_letter_count().await.unwrap(), 0);
    store
        .mark_dead_letter("dead-1", "later failure")
        .await
        .unwrap();
    assert_eq!(store.purge_dead_letters(None).await.unwrap(), 1);
    assert_eq!(store.dead_letter_count().await.unwrap(), 0);
}

#[tokio::test]
async fn event_and_turn_transition_are_atomic_across_failure_and_restart() {
    use larkline_contract::ports::durable::{
        DurableTransactionPort, EventRepository, TurnRepository, TurnTransition,
    };

    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("runtime.db");
    let store = SqliteStore::open(&db_path).unwrap();
    TurnRepository::insert(&store, &turn("turn-1", "key-tx", 1, TurnStatus::Running))
        .await
        .unwrap();
    let event = event_envelope("evt-tx", 1, "atomic");
    let transition = TurnTransition {
        turn_id: TurnId::new("turn-1"),
        expected: TurnStatus::Running,
        next: TurnStatus::Completed,
        error: None,
    };

    // Force the turn update inside the transaction to fail; the event append
    // must roll back with it rather than leaving a partial trace.
    store
        .lock_conn()
        .execute_batch(
            "CREATE TRIGGER fail_turn_update BEFORE UPDATE ON turns \
             BEGIN SELECT RAISE(ABORT, 'injected turn update failure'); END;",
        )
        .unwrap();
    let failed = store
        .append_event_with_turn_transition(&event, ts(1), Some(&transition))
        .await;
    assert!(failed.is_err(), "transaction must surface the turn failure");
    assert!(
        EventRepository::get(&store, &event.event_id)
            .await
            .unwrap()
            .is_none(),
        "event append must roll back with the failed turn update"
    );
    assert_eq!(
        TurnRepository::get(&store, &TurnId::new("turn-1"))
            .await
            .unwrap()
            .unwrap()
            .status,
        TurnStatus::Running
    );

    // Remove the injected failure, retry, then reopen the database to verify
    // both writes survive a restart.
    store
        .lock_conn()
        .execute_batch("DROP TRIGGER fail_turn_update;")
        .unwrap();
    let committed = store
        .append_event_with_turn_transition(&event, ts(2), Some(&transition))
        .await
        .unwrap();
    assert!(committed.appended);
    assert!(committed.turn_updated);
    drop(store);

    let reopened = SqliteStore::open(&db_path).unwrap();
    assert!(
        EventRepository::get(&reopened, &event.event_id)
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(
        TurnRepository::get(&reopened, &TurnId::new("turn-1"))
            .await
            .unwrap()
            .unwrap()
            .status,
        TurnStatus::Completed
    );
}

#[tokio::test]
async fn interaction_and_turn_waiting_transition_are_atomic_across_failure_and_restart() {
    use larkline_contract::ports::durable::{
        DurableTransactionPort, InteractionRepository, TurnRepository, TurnTransition,
    };

    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("runtime.db");
    let store = SqliteStore::open(&db_path).unwrap();
    TurnRepository::insert(
        &store,
        &turn("turn-1", "key-int-tx", 1, TurnStatus::Running),
    )
    .await
    .unwrap();
    let pending = interaction("int-1", "turn-1", None);
    let wait = TurnTransition {
        turn_id: TurnId::new("turn-1"),
        expected: TurnStatus::Running,
        next: TurnStatus::WaitingForUserInput,
        error: None,
    };
    let resume = TurnTransition {
        turn_id: TurnId::new("turn-1"),
        expected: TurnStatus::WaitingForUserInput,
        next: TurnStatus::Running,
        error: None,
    };
    store
        .lock_conn()
        .execute_batch(
            "CREATE TRIGGER fail_wait_update BEFORE UPDATE ON turns \
             BEGIN SELECT RAISE(ABORT, 'injected waiting transition failure'); END;",
        )
        .unwrap();
    let failed = store
        .insert_interaction_with_turn_transition(&pending, Some(&wait))
        .await;
    assert!(failed.is_err());
    assert!(
        InteractionRepository::get(&store, &pending.id)
            .await
            .unwrap()
            .is_none(),
        "interaction insert must roll back when the turn transition fails"
    );
    assert_eq!(
        TurnRepository::get(&store, &TurnId::new("turn-1"))
            .await
            .unwrap()
            .unwrap()
            .status,
        TurnStatus::Running
    );

    store
        .lock_conn()
        .execute_batch("DROP TRIGGER fail_wait_update;")
        .unwrap();
    let inserted = store
        .insert_interaction_with_turn_transition(&pending, Some(&wait))
        .await
        .unwrap();
    assert!(inserted.changed);
    assert!(inserted.turn_updated);
    assert_eq!(
        TurnRepository::get(&store, &TurnId::new("turn-1"))
            .await
            .unwrap()
            .unwrap()
            .status,
        TurnStatus::WaitingForUserInput
    );

    store
        .lock_conn()
        .execute_batch(
            "CREATE TRIGGER fail_resume_update BEFORE UPDATE ON turns \
             BEGIN SELECT RAISE(ABORT, 'injected resume transition failure'); END;",
        )
        .unwrap();
    let response = InteractionResponse::Cancelled {
        reason: "interrupted".to_string(),
    };
    let failed = store
        .resolve_interaction_with_turn_transition(
            &pending.id,
            InteractionStatus::Cancelled,
            None,
            Some(&response),
            ts(3),
            Some(&resume),
        )
        .await;
    assert!(failed.is_err());
    assert_eq!(
        InteractionRepository::get(&store, &pending.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        InteractionStatus::Pending
    );
    assert_eq!(
        TurnRepository::get(&store, &TurnId::new("turn-1"))
            .await
            .unwrap()
            .unwrap()
            .status,
        TurnStatus::WaitingForUserInput
    );

    store
        .lock_conn()
        .execute_batch("DROP TRIGGER fail_resume_update;")
        .unwrap();
    let resolved = store
        .resolve_interaction_with_turn_transition(
            &pending.id,
            InteractionStatus::Cancelled,
            None,
            Some(&response),
            ts(4),
            Some(&resume),
        )
        .await
        .unwrap();
    assert!(resolved.changed);
    assert!(resolved.turn_updated);
    drop(store);

    let reopened = SqliteStore::open(&db_path).unwrap();
    assert_eq!(
        InteractionRepository::get(&reopened, &pending.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        InteractionStatus::Cancelled
    );
    assert_eq!(
        TurnRepository::get(&reopened, &TurnId::new("turn-1"))
            .await
            .unwrap()
            .unwrap()
            .status,
        TurnStatus::Running
    );
}

#[tokio::test]
async fn final_turn_and_reply_outbox_commit_atomically_across_failure_and_restart() {
    use larkline_contract::ports::durable::{
        DurableTransactionPort, OutboxRepository, TurnRepository, TurnTransition,
    };

    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("runtime.db");
    let store = SqliteStore::open(&db_path).unwrap();
    TurnRepository::insert(
        &store,
        &turn("turn-final", "key-final-tx", 1, TurnStatus::Running),
    )
    .await
    .unwrap();
    let transition = TurnTransition {
        turn_id: TurnId::new("turn-final"),
        expected: TurnStatus::Running,
        next: TurnStatus::Completed,
        error: None,
    };
    let entry = outbox_entry(
        "outbox-final-turn-final",
        "chat-1",
        "turn-final:final",
        1,
        OutboxStatus::Pending,
        None,
    );

    // Failing turn update must roll back the outbox insert.
    store
        .lock_conn()
        .execute_batch(
            "CREATE TRIGGER fail_final_turn BEFORE UPDATE ON turns \
             BEGIN SELECT RAISE(ABORT, 'injected final turn failure'); END;",
        )
        .unwrap();
    let failed = store.finalize_turn_with_outbox(&transition, &entry).await;
    assert!(failed.is_err());
    assert!(
        OutboxRepository::get(&store, &entry.id)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        TurnRepository::get(&store, &TurnId::new("turn-final"))
            .await
            .unwrap()
            .unwrap()
            .status,
        TurnStatus::Running
    );
    store
        .lock_conn()
        .execute_batch("DROP TRIGGER fail_final_turn;")
        .unwrap();

    // Failing outbox insert must roll back the turn completion.
    store
        .lock_conn()
        .execute_batch(
            "CREATE TRIGGER fail_final_outbox BEFORE INSERT ON outbox \
             BEGIN SELECT RAISE(ABORT, 'injected final outbox failure'); END;",
        )
        .unwrap();
    let failed = store.finalize_turn_with_outbox(&transition, &entry).await;
    assert!(failed.is_err());
    assert!(
        OutboxRepository::get(&store, &entry.id)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        TurnRepository::get(&store, &TurnId::new("turn-final"))
            .await
            .unwrap()
            .unwrap()
            .status,
        TurnStatus::Running
    );
    store
        .lock_conn()
        .execute_batch("DROP TRIGGER fail_final_outbox;")
        .unwrap();

    let committed = store
        .finalize_turn_with_outbox(&transition, &entry)
        .await
        .unwrap();
    assert!(committed.turn_updated);
    assert!(committed.outbox_enqueued);
    drop(store);

    let reopened = SqliteStore::open(&db_path).unwrap();
    assert_eq!(
        TurnRepository::get(&reopened, &TurnId::new("turn-final"))
            .await
            .unwrap()
            .unwrap()
            .status,
        TurnStatus::Completed
    );
    assert!(
        OutboxRepository::get(&reopened, &entry.id)
            .await
            .unwrap()
            .is_some()
    );
}
