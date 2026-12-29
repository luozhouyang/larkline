use super::*;

#[tokio::test]
async fn cleanup_prunes_expired_sessions_and_settled_outbox_with_audit_choice() {
    use larkline_contract::ports::durable::{
        AgentSessionRepository, DurableMaintenancePort, EventRepository, InteractionRepository,
        OutboxRepository, TurnRepository,
    };

    let store = SqliteStore::open_in_memory().unwrap();
    // Expired terminal session with turn/event/interaction audit rows.
    AgentSessionRepository::upsert(
        &store,
        &agent_session("agent-old", AgentSessionStatus::Closed),
    )
    .await
    .unwrap();
    let mut old_turn = turn("turn-old", "key-old", 1, TurnStatus::Completed);
    old_turn.agent_session_id = AgentSessionRecordId::new("agent-old");
    TurnRepository::insert(&store, &old_turn).await.unwrap();
    TurnRepository::save_origin(
        &store,
        &old_turn.id,
        &larkline_contract::model::durable::TurnOrigin {
            profile_id: ProfileId::new("claude"),
            scope: "chat-1".to_string(),
            chat_id: "chat-1".to_string(),
            source_message_id: "om-old".to_string(),
            reply_mode: "text".to_string(),
        },
    )
    .await
    .unwrap();
    TurnRepository::save_final_reply(&store, &old_turn.id, &json!({"kind": "text"}))
        .await
        .unwrap();
    store
        .lock_conn()
        .execute(
            "INSERT INTO turn_reconciliations (turn_id, old_status, new_status, operator, reason, created_at) \
             VALUES ('turn-old', 'unknown', 'completed', 'test', 'reconciled', ?1)",
            [ts(0).to_rfc3339()],
        )
        .unwrap();
    let mut old_event = event_envelope("evt-old", 1, "old");
    old_event.agent_session_id = AgentSessionRecordId::new("agent-old");
    EventRepository::append(&store, &old_event, ts(0))
        .await
        .unwrap();
    let mut old_interaction = interaction("int-old", "turn-old", None);
    old_interaction.agent_session_id = AgentSessionRecordId::new("agent-old");
    InteractionRepository::insert(&store, &old_interaction)
        .await
        .unwrap();

    // Expired-looking session whose turn is still active must never be pruned.
    AgentSessionRepository::upsert(
        &store,
        &agent_session("agent-active", AgentSessionStatus::Active),
    )
    .await
    .unwrap();
    let mut active_turn = turn("turn-active", "key-active", 2, TurnStatus::Running);
    active_turn.agent_session_id = AgentSessionRecordId::new("agent-active");
    TurnRepository::insert(&store, &active_turn).await.unwrap();

    // Recent terminal session is also retained.
    AgentSessionRepository::upsert(
        &store,
        &agent_session("agent-recent", AgentSessionStatus::Closed),
    )
    .await
    .unwrap();
    let mut recent_turn = turn("turn-recent", "key-recent", 3, TurnStatus::Completed);
    recent_turn.agent_session_id = AgentSessionRecordId::new("agent-recent");
    TurnRepository::insert(&store, &recent_turn).await.unwrap();
    let mut recent_event = event_envelope("evt-recent", 2, "recent");
    recent_event.agent_session_id = AgentSessionRecordId::new("agent-recent");
    EventRepository::append(&store, &recent_event, ts(2000))
        .await
        .unwrap();

    store
        .lock_conn()
        .execute(
            "UPDATE agent_sessions SET updated_at = '2000-01-01T00:00:00.000Z' \
             WHERE id IN ('agent-old', 'agent-active')",
            [],
        )
        .unwrap();

    let old_sent = outbox_entry(
        "outbox-sent-old",
        "chat-1",
        "agg-sent-old",
        1,
        OutboxStatus::Sent,
        None,
    );
    let old_dead = outbox_entry(
        "outbox-dead-old",
        "chat-1",
        "agg-dead-old",
        1,
        OutboxStatus::DeadLetter,
        None,
    );
    let old_pending = outbox_entry(
        "outbox-pending-old",
        "chat-1",
        "agg-pending-old",
        1,
        OutboxStatus::Pending,
        None,
    );
    let mut recent_sent = outbox_entry(
        "outbox-sent-recent",
        "chat-1",
        "agg-sent-recent",
        1,
        OutboxStatus::Sent,
        None,
    );
    recent_sent.created_at = Utc::now();
    for entry in [&old_sent, &old_dead, &old_pending, &recent_sent] {
        OutboxRepository::enqueue(&store, entry).await.unwrap();
    }

    let cutoff = ts(1000);
    let preview = store
        .cleanup_before(Some(cutoff), Some(cutoff), None, None, true, true)
        .await
        .unwrap();
    assert!(preview.dry_run);
    assert_eq!(preview.sessions, 1);
    assert_eq!(preview.turns, 1);
    assert_eq!(preview.events, 1);
    assert_eq!(preview.interactions, 1);
    assert_eq!(preview.turn_origins, 1);
    assert_eq!(preview.turn_reconciliations, 1);
    assert_eq!(preview.turn_final_replies, 1);
    assert_eq!(preview.outbox, 2);
    assert!(
        AgentSessionRepository::get(&store, &AgentSessionRecordId::new("agent-old"))
            .await
            .unwrap()
            .is_some()
    );

    let retained = store
        .cleanup_before(Some(cutoff), Some(cutoff), None, None, false, false)
        .await
        .unwrap();
    assert!(!retained.audit_deleted);
    assert_eq!(retained.sessions, 0);
    assert_eq!(retained.skipped_sessions, 1);
    assert_eq!(retained.turns, 0);
    assert_eq!(retained.events, 0);
    assert_eq!(retained.interactions, 0);
    assert_eq!(retained.outbox, 2);
    assert!(
        AgentSessionRepository::get(&store, &AgentSessionRecordId::new("agent-old"))
            .await
            .unwrap()
            .is_some(),
        "parent session must remain when audit retention is requested"
    );
    assert!(
        TurnRepository::get(&store, &TurnId::new("turn-old"))
            .await
            .unwrap()
            .is_some(),
        "turn audit row must be retained when audit deletion is not requested"
    );
    assert!(
        EventRepository::get(&store, &EventId::new("evt-old"))
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        TurnRepository::final_reply(&store, &TurnId::new("turn-old"))
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        TurnRepository::origin(&store, &TurnId::new("turn-old"))
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        InteractionRepository::get(&store, &InteractionId::new("int-old"))
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        AgentSessionRepository::get(&store, &AgentSessionRecordId::new("agent-active"))
            .await
            .unwrap()
            .is_some(),
        "session with a non-terminal turn must survive"
    );
    assert!(
        AgentSessionRepository::get(&store, &AgentSessionRecordId::new("agent-recent"))
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        OutboxRepository::get(&store, &old_pending.id)
            .await
            .unwrap()
            .is_some(),
        "unsent outbox rows must never be pruned"
    );
    assert!(
        OutboxRepository::get(&store, &recent_sent.id)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        OutboxRepository::get(&store, &old_sent.id)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        OutboxRepository::get(&store, &old_dead.id)
            .await
            .unwrap()
            .is_none()
    );

    // Explicit audit deletion removes the associated audit rows.
    AgentSessionRepository::upsert(
        &store,
        &agent_session("agent-audit", AgentSessionStatus::Closed),
    )
    .await
    .unwrap();
    let mut audit_turn = turn("turn-audit", "key-audit", 4, TurnStatus::Completed);
    audit_turn.agent_session_id = AgentSessionRecordId::new("agent-audit");
    TurnRepository::insert(&store, &audit_turn).await.unwrap();
    let mut audit_event = event_envelope("evt-audit", 3, "audit");
    audit_event.agent_session_id = AgentSessionRecordId::new("agent-audit");
    EventRepository::append(&store, &audit_event, ts(0))
        .await
        .unwrap();
    let mut audit_interaction = interaction("int-audit", "turn-audit", None);
    audit_interaction.agent_session_id = AgentSessionRecordId::new("agent-audit");
    InteractionRepository::insert(&store, &audit_interaction)
        .await
        .unwrap();
    store
        .lock_conn()
        .execute(
            "UPDATE agent_sessions SET updated_at = '2000-01-01T00:00:00.000Z' \
             WHERE id = 'agent-audit'",
            [],
        )
        .unwrap();
    let deleted = store
        .cleanup_before(Some(cutoff), None, None, None, true, false)
        .await
        .unwrap();
    assert!(deleted.audit_deleted);
    assert_eq!(deleted.sessions, 2);
    assert_eq!(deleted.turns, 2);
    assert_eq!(deleted.events, 2);
    assert_eq!(deleted.interactions, 2);
    assert_eq!(deleted.turn_origins, 1);
    assert_eq!(deleted.turn_reconciliations, 1);
    assert_eq!(deleted.turn_final_replies, 1);
    assert!(
        TurnRepository::final_reply(&store, &TurnId::new("turn-old"))
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        AgentSessionRepository::get(&store, &AgentSessionRecordId::new("agent-audit"))
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        TurnRepository::get(&store, &TurnId::new("turn-audit"))
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        EventRepository::get(&store, &EventId::new("evt-audit"))
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        InteractionRepository::get(&store, &InteractionId::new("int-audit"))
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn cleanup_removes_messages_top_sessions_and_inbound_for_fully_expired_sessions() {
    use larkline_contract::ports::durable::{
        AgentSessionRepository, DurableMaintenancePort, EventRepository, InteractionRepository,
        OutboxRepository, TurnRepository,
    };

    let store = SqliteStore::open_in_memory().unwrap();
    // Fully expired logical session: old top-level row, agent session, terminal
    // turn, event, interaction, message and inbound dedup key.
    let mut old_agent = agent_session("agent-cross", AgentSessionStatus::Closed);
    old_agent.session_id = SessionId::new("session-cross");
    AgentSessionRepository::upsert(&store, &old_agent)
        .await
        .unwrap();
    let mut old_turn = turn("turn-cross", "key-cross", 1, TurnStatus::Completed);
    old_turn.session_id = SessionId::new("session-cross");
    old_turn.agent_session_id = AgentSessionRecordId::new("agent-cross");
    TurnRepository::insert(&store, &old_turn).await.unwrap();
    let mut old_event = event_envelope("evt-cross", 1, "cross");
    old_event.session_id = SessionId::new("session-cross");
    old_event.agent_session_id = AgentSessionRecordId::new("agent-cross");
    EventRepository::append(&store, &old_event, ts(0))
        .await
        .unwrap();
    let mut old_interaction = interaction("int-cross", "turn-cross", None);
    old_interaction.session_id = SessionId::new("session-cross");
    old_interaction.agent_session_id = AgentSessionRecordId::new("agent-cross");
    InteractionRepository::insert(&store, &old_interaction)
        .await
        .unwrap();
    let old_ts = "2000-01-01T00:00:00Z";
    store
        .lock_conn()
        .execute(
            "INSERT INTO sessions (id, conversation_id, workspace_id, active_provider_id, status, created_at, updated_at) \
             VALUES ('session-cross', 'conversation-cross', 'workspace-cross', 'claude', 'closed', ?1, ?1)",
            [old_ts],
        )
        .unwrap();
    store
        .lock_conn()
        .execute(
            "INSERT INTO messages (id, session_id, turn_id, role, content_json, source_json, created_at) \
             VALUES ('message-cross', 'session-cross', 'turn-cross', 'assistant', '{}', '{}', ?1)",
            [old_ts],
        )
        .unwrap();
    store
        .lock_conn()
        .execute(
            "INSERT INTO inbound_messages (message_id, scope, received_at) VALUES ('om-old', 'scope-cross', ?1)",
            [old_ts],
        )
        .unwrap();

    // A logical session that still has an active turn must retain its messages.
    let mut active_agent = agent_session("agent-cross-active", AgentSessionStatus::Active);
    active_agent.session_id = SessionId::new("session-cross-active");
    AgentSessionRepository::upsert(&store, &active_agent)
        .await
        .unwrap();
    let mut active_turn = turn(
        "turn-cross-active",
        "key-cross-active",
        2,
        TurnStatus::Running,
    );
    active_turn.session_id = SessionId::new("session-cross-active");
    active_turn.agent_session_id = AgentSessionRecordId::new("agent-cross-active");
    TurnRepository::insert(&store, &active_turn).await.unwrap();
    store
        .lock_conn()
        .execute(
            "INSERT INTO messages (id, session_id, turn_id, role, content_json, source_json, created_at) \
             VALUES ('message-cross-active', 'session-cross-active', 'turn-cross-active', 'assistant', '{}', '{}', ?1)",
            [old_ts],
        )
        .unwrap();

    store
        .lock_conn()
        .execute(
            "UPDATE agent_sessions SET updated_at = ?1 WHERE id IN ('agent-cross', 'agent-cross-active')",
            [old_ts],
        )
        .unwrap();

    let cutoff = ts(1000);
    let preview = store
        .cleanup_before(Some(cutoff), None, Some(cutoff), None, true, true)
        .await
        .unwrap();
    assert_eq!(preview.sessions, 1);
    assert_eq!(preview.top_level_sessions, 1);
    assert_eq!(preview.turns, 1);
    assert_eq!(preview.events, 1);
    assert_eq!(preview.messages, 1);
    assert_eq!(preview.interactions, 1);
    assert_eq!(preview.inbound_messages, 1);

    let cleaned = store
        .cleanup_before(Some(cutoff), None, Some(cutoff), None, true, false)
        .await
        .unwrap();
    assert_eq!(cleaned.sessions, 1);
    assert_eq!(cleaned.top_level_sessions, 1);
    assert_eq!(cleaned.messages, 1);
    assert_eq!(cleaned.inbound_messages, 1);

    let count = |sql: &str| -> i64 {
        store
            .lock_conn()
            .query_row(sql, [], |row| row.get(0))
            .unwrap()
    };
    assert_eq!(
        count("SELECT COUNT(*) FROM sessions WHERE id = 'session-cross'"),
        0
    );
    assert_eq!(
        count("SELECT COUNT(*) FROM messages WHERE id = 'message-cross'"),
        0
    );
    assert_eq!(
        count("SELECT COUNT(*) FROM inbound_messages WHERE message_id = 'om-old'"),
        0
    );
    assert_eq!(
        count("SELECT COUNT(*) FROM messages WHERE id = 'message-cross-active'"),
        1
    );
    assert_eq!(
        count("SELECT COUNT(*) FROM agent_sessions WHERE id = 'agent-cross'"),
        0
    );
    assert_eq!(
        count("SELECT COUNT(*) FROM agent_sessions WHERE id = 'agent-cross-active'"),
        1
    );
    let _ = OutboxRepository::pending_count(&store).await.unwrap();
}

#[tokio::test]
async fn cleanup_retains_session_parents_and_removes_orphans_only_when_deleting_audit() {
    use larkline_contract::ports::durable::{
        AgentSessionRepository, DurableMaintenancePort, EventRepository, TurnRepository,
    };

    let store = SqliteStore::open_in_memory().unwrap();
    AgentSessionRepository::upsert(
        &store,
        &agent_session("agent-retain", AgentSessionStatus::Closed),
    )
    .await
    .unwrap();
    let mut old_turn = turn("turn-retain", "key-retain", 1, TurnStatus::Completed);
    old_turn.agent_session_id = AgentSessionRecordId::new("agent-retain");
    TurnRepository::insert(&store, &old_turn).await.unwrap();
    let mut old_event = event_envelope("evt-retain", 1, "retain");
    old_event.agent_session_id = AgentSessionRecordId::new("agent-retain");
    EventRepository::append(&store, &old_event, ts(0))
        .await
        .unwrap();

    // Pre-existing orphan child row whose parent agent session is gone.
    let mut orphan_event = event_envelope("evt-orphan", 99, "orphan");
    orphan_event.agent_session_id = AgentSessionRecordId::new("agent-missing");
    EventRepository::append(&store, &orphan_event, ts(0))
        .await
        .unwrap();

    // Expired top-level session with no agent session child at all.
    store
        .lock_conn()
        .execute(
            "INSERT INTO sessions (id, conversation_id, workspace_id, active_provider_id, status, created_at, updated_at) \
             VALUES ('session-empty-old', 'c1', 'w1', 'claude', 'closed', '2000-01-01T00:00:00.000Z', '2000-01-01T00:00:00.000Z')",
            [],
        )
        .unwrap();
    store
        .lock_conn()
        .execute(
            "INSERT INTO messages (id, session_id, turn_id, role, content_json, source_json, created_at) \
             VALUES ('message-empty-old', 'session-empty-old', NULL, 'assistant', '{}', '{}', '2000-01-01T00:00:00.000Z')",
            [],
        )
        .unwrap();
    store
        .lock_conn()
        .execute(
            "UPDATE agent_sessions SET updated_at = '2000-01-01T00:00:00.000Z' WHERE id = 'agent-retain'",
            [],
        )
        .unwrap();

    let cutoff = ts(1000);
    let retained = store
        .cleanup_before(Some(cutoff), None, None, None, false, false)
        .await
        .unwrap();
    assert_eq!(retained.sessions, 0);
    assert_eq!(retained.top_level_sessions, 0);
    assert!(retained.skipped_sessions >= 2);
    assert!(
        AgentSessionRepository::get(&store, &AgentSessionRecordId::new("agent-retain"))
            .await
            .unwrap()
            .is_some(),
        "retained audit mode must keep session parent"
    );
    assert!(
        TurnRepository::get(&store, &TurnId::new("turn-retain"))
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(
        store
            .lock_conn()
            .query_row(
                "SELECT COUNT(*) FROM sessions WHERE id = 'session-empty-old'",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
        1
    );

    let cleaned = store
        .cleanup_before(Some(cutoff), None, None, None, true, false)
        .await
        .unwrap();
    assert_eq!(cleaned.sessions, 1);
    assert_eq!(cleaned.top_level_sessions, 1);
    assert_eq!(cleaned.orphan_rows_removed, 1);
    assert_eq!(cleaned.messages, 1);
    assert!(
        AgentSessionRepository::get(&store, &AgentSessionRecordId::new("agent-retain"))
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        EventRepository::get(&store, &EventId::new("evt-orphan"))
            .await
            .unwrap()
            .is_none(),
        "orphan child rows are cleaned when audit deletion is requested"
    );
    assert_eq!(
        store
            .lock_conn()
            .query_row(
                "SELECT COUNT(*) FROM sessions WHERE id = 'session-empty-old'",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
        0
    );
    assert_eq!(
        store
            .lock_conn()
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE id = 'message-empty-old'",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
        0
    );
}
