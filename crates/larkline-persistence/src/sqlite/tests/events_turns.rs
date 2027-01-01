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

#[tokio::test]
async fn begin_turn_atomic_is_idempotent_under_concurrency_and_creates_logical_session() {
    use larkline_contract::model::durable::TurnOrigin;
    use larkline_contract::ports::durable::{
        AgentSessionRepository, BeginTurnRequest, BeginTurnResult, DurableMaintenancePort,
        DurableTransactionPort, TurnRepository,
    };

    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("concurrent-begin.sqlite3");
    let store = std::sync::Arc::new(SqliteStore::open(&db_path).unwrap());

    let mut handles = Vec::new();
    for idx in 0..8usize {
        let store = std::sync::Arc::clone(&store);
        handles.push(tokio::spawn(async move {
            let now = ts(100);
            let turn_id = TurnId::new(format!("turn-race-{idx}"));
            let mut session = agent_session("agent-race", AgentSessionStatus::Active);
            session.session_id = SessionId::new("session-race");
            let req = BeginTurnRequest {
                session_id: SessionId::new("session-race"),
                conversation_id: ConversationScopeId::new("oc_race"),
                workspace_id: WorkspaceId::new("ws_race"),
                agent_session: session,
                turn_id,
                idempotency_key: "shared-idem-key".to_string(),
                started_at: now,
                origin: Some(TurnOrigin {
                    profile_id: ProfileId::new("default"),
                    scope: "oc_race".to_string(),
                    chat_id: "oc_race".to_string(),
                    source_message_id: "om_race".to_string(),
                    reply_mode: "card".to_string(),
                }),
            };
            store.begin_turn_atomic(&req).await.unwrap()
        }));
    }

    let mut created = 0usize;
    let mut duplicates = 0usize;
    let mut winner_id = None;
    for handle in handles {
        match handle.await.unwrap() {
            BeginTurnResult::Created(record) => {
                created += 1;
                winner_id = Some(record.id);
                assert_eq!(record.sequence, 1);
            }
            BeginTurnResult::Duplicate(record) => {
                duplicates += 1;
                assert_eq!(record.sequence, 1);
            }
        }
    }
    assert_eq!(created, 1, "exactly one caller may create the turn");
    assert_eq!(duplicates, 7, "all other callers must observe Duplicate");
    let winner_id = winner_id.unwrap();
    assert!(
        TurnRepository::get(store.as_ref(), &winner_id)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        AgentSessionRepository::get(store.as_ref(), &AgentSessionRecordId::new("agent-race"))
            .await
            .unwrap()
            .is_some()
    );
    let integrity = store.verify_integrity().await.unwrap();
    assert!(
        integrity.is_ok(),
        "must create logical sessions row and leave zero orphans: {integrity:?}"
    );
}

#[tokio::test]
async fn prune_events_before_retains_all_critical_event_types() {
    use larkline_contract::ports::durable::EventRepository;
    use larkline_kernel::domain::agent_event::{AgentDiff, AgentPlan, DiffFile, MessageRole};

    let store = SqliteStore::open_in_memory().unwrap();
    let critical_events = [
        ("evt-turn-started", 1, AgentEvent::TurnStarted),
        (
            "evt-msg-started",
            2,
            AgentEvent::MessageStarted {
                message_id: Some("m1".to_string()),
                role: MessageRole::Assistant,
            },
        ),
        (
            "evt-text-delta",
            3,
            AgentEvent::TextDelta {
                message_id: Some("m1".to_string()),
                text: "ephemeral chunk".to_string(),
            },
        ),
        (
            "evt-plan",
            4,
            AgentEvent::PlanUpdated {
                plan: AgentPlan { steps: vec![] },
            },
        ),
        (
            "evt-diff",
            5,
            AgentEvent::DiffUpdated {
                diff: AgentDiff {
                    files: vec![DiffFile {
                        path: "a.rs".to_string(),
                        old_text: None,
                        new_text: "fn a() {}".to_string(),
                    }],
                },
            },
        ),
        (
            "evt-notice",
            6,
            AgentEvent::Notice {
                message: "important".to_string(),
            },
        ),
        ("evt-turn-done", 7, AgentEvent::TurnCompleted),
    ];

    for (id, seq, event) in critical_events {
        let env = AgentEventEnvelope {
            event_id: EventId::new(id),
            session_id: SessionId::new("session-prune"),
            agent_session_id: AgentSessionRecordId::new("agent-prune"),
            turn_id: Some(TurnId::new("turn-prune")),
            provider_id: ProviderId::new("claude"),
            sequence: seq,
            occurred_at: ts(10),
            event,
            native: None,
        };
        assert!(store.append(&env, ts(10)).await.unwrap());
    }

    let pruned = EventRepository::prune_before(&store, ts(1000), true)
        .await
        .unwrap();
    assert_eq!(pruned, 1, "only non-critical text_delta may be pruned");
    let remaining: Vec<String> = store
        .list_by_turn(&TurnId::new("turn-prune"))
        .await
        .unwrap()
        .into_iter()
        .map(|e| e.envelope.event_id.to_string())
        .collect();
    assert!(!remaining.contains(&"evt-text-delta".to_string()));
    for kept in [
        "evt-turn-started",
        "evt-msg-started",
        "evt-plan",
        "evt-diff",
        "evt-notice",
        "evt-turn-done",
    ] {
        assert!(
            remaining.contains(&kept.to_string()),
            "critical event {kept} was erroneously pruned; remaining={remaining:?}"
        );
    }
}

#[tokio::test]
async fn card_deck_binding_persists_through_recoverable_turns_and_repairs_orphans() {
    use larkline_contract::model::durable::{CardDeckBinding, TurnOrigin};
    use larkline_contract::ports::durable::{
        BeginTurnRequest, BeginTurnResult, DurableTransactionPort, TurnRepository,
    };

    let store = SqliteStore::open_in_memory().unwrap();
    let turn_id = TurnId::new("turn-card-bind");
    let mut session = agent_session("agent-bind", AgentSessionStatus::Active);
    session.session_id = SessionId::new("session-bind");
    let created = store
        .begin_turn_atomic(&BeginTurnRequest {
            session_id: SessionId::new("session-bind"),
            conversation_id: ConversationScopeId::new("oc_bind"),
            workspace_id: WorkspaceId::new("ws_bind"),
            agent_session: session,
            turn_id: turn_id.clone(),
            idempotency_key: "idem-card-bind".into(),
            started_at: ts(100),
            origin: Some(TurnOrigin {
                profile_id: ProfileId::new("default"),
                scope: "oc_bind".into(),
                chat_id: "oc_bind".into(),
                source_message_id: "om_src".into(),
                reply_mode: "markdown".into(),
            }),
        })
        .await
        .unwrap();
    assert!(matches!(created, BeginTurnResult::Created(_)));

    let binding = CardDeckBinding {
        primary_message_id: Some("om_primary".into()),
        continuation_message_ids: vec!["om_c1".into(), "om_c2".into()],
        paused: false,
    };
    store.save_card_binding(&turn_id, &binding).await.unwrap();
    assert_eq!(
        store.card_binding(&turn_id).await.unwrap(),
        Some(binding.clone())
    );

    let recoverable = store.list_recoverable().await.unwrap();
    let found = recoverable
        .iter()
        .find(|item| item.turn.id == turn_id)
        .expect("recoverable turn");
    assert_eq!(found.card_binding, Some(binding));

    // Insert an orphaned binding row and verify repair_integrity removes it.
    let orphan_id = TurnId::new("turn-orphan-bind");
    store
        .save_card_binding(
            &orphan_id,
            &CardDeckBinding {
                primary_message_id: Some("om_orphan".into()),
                continuation_message_ids: vec![],
                paused: false,
            },
        )
        .await
        .unwrap();
    let report = store.repair_integrity_sync(false).unwrap();
    assert!(report.orphan_rows_removed >= 1);
    assert_eq!(store.card_binding(&orphan_id).await.unwrap(), None);
}
