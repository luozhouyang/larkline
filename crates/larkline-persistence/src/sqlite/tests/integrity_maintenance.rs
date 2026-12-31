use super::*;

#[tokio::test]
async fn verify_integrity_reports_schema_quick_check_and_orphans() {
    use larkline_contract::ports::durable::DurableMaintenancePort;

    let store = SqliteStore::open_in_memory().unwrap();
    let clean = store.verify_integrity().await.unwrap();
    assert!(clean.is_ok(), "{clean:?}");
    assert_eq!(clean.orphan_total(), 0);

    {
        let conn = store.lock_conn();
        conn.execute(
            "INSERT INTO turns (id, session_id, agent_session_id, sequence, status, idempotency_key, input_json, error_json, started_at, completed_at, created_at) \
             VALUES ('turn-orphan','session-orphan','agent-orphan',1,'running','key-orphan','{}',NULL,NULL,NULL,?1)",
            [ts(0).to_rfc3339()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO messages (id, session_id, turn_id, role, content_json, source_json, created_at) \
             VALUES ('msg-orphan','session-missing',NULL,'assistant','{}','{}',?1)",
            [ts(0).to_rfc3339()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO events (event_id, session_id, agent_session_id, turn_id, provider_id, sequence, event_type, payload_json, native_json, occurred_at, persisted_at) \
             VALUES ('evt-orphan','session-orphan','agent-missing','turn-missing','claude',99,'native','{}',NULL,?1,?1)",
            [ts(0).to_rfc3339()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pending_interactions (id, session_id, agent_session_id, turn_id, provider_id, kind, request_json, status, requested_at, expires_at, responded_at, responder_user_id, response_json) \
             VALUES ('int-orphan','session-orphan','agent-missing','turn-missing','claude','question','{}','pending',?1,NULL,NULL,NULL,NULL)",
            [ts(0).to_rfc3339()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO turn_origins (turn_id, profile_id, scope, chat_id, source_message_id, reply_mode, created_at) \
             VALUES ('turn-missing','claude','chat','chat','om','text',?1)",
            [ts(0).to_rfc3339()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO turn_reconciliations (turn_id, old_status, new_status, operator, reason, created_at) \
             VALUES ('turn-missing','unknown','failed','op','missing',?1)",
            [ts(0).to_rfc3339()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO turn_final_replies (turn_id, payload_json, created_at) \
             VALUES ('turn-missing','{}',?1)",
            [ts(0).to_rfc3339()],
        )
        .unwrap();
    }
    let dirty = store.verify_integrity().await.unwrap();
    assert!(!dirty.is_ok());
    assert!(dirty.schema_ok);
    assert!(dirty.quick_check_ok);
    assert_eq!(dirty.orphan_turns, 1);
    assert_eq!(dirty.orphan_messages, 1);
    assert_eq!(dirty.orphan_events, 1);
    assert_eq!(dirty.orphan_interactions, 1);
    assert_eq!(dirty.orphan_turn_origins, 1);
    assert_eq!(dirty.orphan_turn_reconciliations, 1);
    assert_eq!(dirty.orphan_turn_final_replies, 1);
}

#[tokio::test]
async fn maintenance_lease_blocks_concurrent_owner_and_records_result() {
    use larkline_contract::ports::durable::AgentSessionRepository;
    use larkline_contract::ports::durable::DurableMaintenancePort;

    let store = SqliteStore::open_in_memory().unwrap();
    assert!(
        store
            .acquire_maintenance_lease("owner-a", 60)
            .await
            .unwrap()
    );
    assert!(
        !store
            .acquire_maintenance_lease("owner-b", 60)
            .await
            .unwrap()
    );
    assert!(
        store
            .acquire_maintenance_lease("owner-a", 60)
            .await
            .unwrap()
    );
    store
        .record_maintenance_result(true, "deleted=3")
        .await
        .unwrap();
    let diagnostics = store.diagnostics().unwrap();
    assert_eq!(
        diagnostics.maintenance_last_summary.as_deref(),
        Some("deleted=3")
    );
    assert_eq!(diagnostics.maintenance_last_success, Some(true));
    assert!(diagnostics.maintenance_last_at.is_some());
    assert_eq!(diagnostics.journal_mode.to_ascii_lowercase(), "memory");
    assert!(diagnostics.page_count > 0);
    assert!(diagnostics.page_size > 0);
    store.release_maintenance_lease("owner-a").await.unwrap();
    assert!(
        store
            .acquire_maintenance_lease("owner-b", 60)
            .await
            .unwrap()
    );
    let _ = AgentSessionRepository::list_by_session(&store, &SessionId::new("session-missing"))
        .await
        .unwrap();
}

#[tokio::test]
async fn repair_integrity_removes_orphans_and_analyzes() {
    let store = SqliteStore::open_in_memory().unwrap();
    {
        let conn = store.lock_conn();
        conn.execute(
            "INSERT INTO turn_origins (turn_id, profile_id, scope, chat_id, source_message_id, reply_mode, created_at) \
             VALUES ('turn-missing','p','s','c','m','text',?1)",
            [ts(0).to_rfc3339()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO outbox_operations (outbox_id, action, operator, reason, created_at) \
             VALUES ('outbox-missing','retry','op','r',?1)",
            [ts(0).to_rfc3339()],
        )
        .unwrap();
    }
    let preview = store.repair_integrity_sync(true).unwrap();
    assert!(preview.dry_run);
    assert_eq!(preview.orphan_rows_removed, 1);
    assert!(!preview.analyze_done);
    let applied = store.repair_integrity_sync(false).unwrap();
    assert_eq!(applied.orphan_rows_removed, 1);
    assert!(applied.analyze_done);
    let after = store.verify_integrity_sync().unwrap();
    assert!(after.is_ok());
    assert_eq!(after.detached_outbox_operations, 1);
}

#[tokio::test]
async fn outbox_operations_audit_requires_operator_and_reason() {
    let store = SqliteStore::open_in_memory().unwrap();
    assert!(
        store
            .record_outbox_operation("outbox-1", "retry", " ", "reason")
            .is_err()
    );
    store
        .record_outbox_operation("outbox-1", "retry", "alice", "transient fixed")
        .unwrap();
    let rows = store.outbox_operations("outbox-1").unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].action, "retry");
    assert_eq!(rows[0].operator, "alice");
    assert_eq!(rows[0].reason, "transient fixed");
}

#[tokio::test]
async fn verify_detects_missing_indexes_and_repair_restores_them() {
    use larkline_contract::ports::durable::DurableMaintenancePort;

    let store = SqliteStore::open_in_memory().unwrap();
    {
        let conn = store.lock_conn();
        conn.execute_batch("DROP INDEX idx_turns_status;").unwrap();
    }
    let dirty = store.verify_integrity().await.unwrap();
    assert!(!dirty.is_ok());
    assert_eq!(dirty.missing_indexes, vec!["idx_turns_status"]);
    let preview = store.repair_integrity_sync(true).unwrap();
    assert!(preview.dry_run);
    assert_eq!(preview.indexes_restored, 1);
    assert_eq!(
        store
            .verify_integrity()
            .await
            .unwrap()
            .missing_indexes
            .len(),
        1
    );
    let repaired = store.repair_integrity_sync(false).unwrap();
    assert_eq!(repaired.indexes_restored, 1);
    assert!(repaired.analyze_done);
    let clean = store.verify_integrity().await.unwrap();
    assert!(clean.is_ok(), "{clean:?}");
    assert!(clean.missing_indexes.is_empty());
}

#[tokio::test]
async fn maintenance_lease_is_exclusive_and_diagnostics_report_lease_and_storage() {
    use larkline_contract::ports::durable::DurableMaintenancePort;

    let store = SqliteStore::open_in_memory().unwrap();
    assert!(
        store
            .acquire_maintenance_lease("owner-a", 300)
            .await
            .unwrap()
    );
    assert!(
        !store
            .acquire_maintenance_lease("owner-b", 300)
            .await
            .unwrap()
    );
    assert!(
        store
            .acquire_maintenance_lease("owner-a", 300)
            .await
            .unwrap()
    );
    let diagnostics = DurableMaintenancePort::diagnostics(&store).await.unwrap();
    assert_eq!(diagnostics.lease_owner.as_deref(), Some("owner-a"));
    assert!(diagnostics.lease_until.is_some());
    assert_eq!(diagnostics.journal_mode, "memory");
    store.release_maintenance_lease("owner-a").await.unwrap();
    assert!(
        store
            .acquire_maintenance_lease("owner-b", 300)
            .await
            .unwrap()
    );
    store.checkpoint_wal_passive().await.unwrap();
}

#[tokio::test]
async fn maintenance_tasks_record_duration_and_result_per_task() {
    use larkline_contract::ports::durable::DurableMaintenancePort;

    let store = SqliteStore::open_in_memory().unwrap();
    assert!(store.acquire_maintenance_lease("owner", 60).await.unwrap());
    store
        .record_maintenance_task("cleanup", true, "deleted=3", Some(12))
        .await
        .unwrap();
    store
        .record_maintenance_task("repair", false, "failed: boom", Some(4))
        .await
        .unwrap();
    let diagnostics = DurableMaintenancePort::diagnostics(&store).await.unwrap();
    let cleanup = diagnostics
        .tasks
        .iter()
        .find(|task| task.task == "cleanup")
        .expect("cleanup task");
    assert_eq!(cleanup.last_success, Some(true));
    assert_eq!(cleanup.last_summary.as_deref(), Some("deleted=3"));
    assert_eq!(cleanup.duration_ms, Some(12));
    let repair = diagnostics
        .tasks
        .iter()
        .find(|task| task.task == "repair")
        .expect("repair task");
    assert_eq!(repair.last_success, Some(false));
    assert_eq!(repair.duration_ms, Some(4));
    assert_eq!(diagnostics.last_summary.as_deref(), Some("deleted=3"));
    let store_diag = store.diagnostics().unwrap();
    assert_eq!(store_diag.maintenance_tasks.len(), 2);
    store.release_maintenance_lease("owner").await.unwrap();
}

#[tokio::test]
async fn v5_to_current_migration_and_missing_table_recreation_restore_integrity() {
    use larkline_contract::ports::durable::DurableMaintenancePort;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("runtime.sqlite3");
    {
        let store = SqliteStore::open(&path).unwrap();
        let conn = store.lock_conn();
        conn.execute_batch(
            "DROP TABLE interaction_operations; \
             DROP TABLE maintenance_state; \
             CREATE TABLE maintenance_state ( \
                 id TEXT PRIMARY KEY, \
                 lease_owner TEXT, \
                 lease_until TEXT, \
                 last_run_at TEXT, \
                 last_success INTEGER, \
                 last_summary TEXT, \
                 updated_at TEXT NOT NULL \
             ); \
             DELETE FROM schema_migrations WHERE version >= 6;",
        )
        .unwrap();
    }
    let reopened = SqliteStore::open(&path).unwrap();
    assert_eq!(
        reopened.schema_version().unwrap(),
        SqliteStore::current_schema_version()
    );
    assert!(reopened.verify_integrity().await.unwrap().is_ok());
    {
        let conn = reopened.lock_conn();
        conn.execute_batch("DROP TABLE outbox_operations;").unwrap();
    }
    let dirty = reopened.verify_integrity().await.unwrap();
    assert!(!dirty.is_ok());
    assert!(
        dirty
            .missing_tables
            .contains(&"outbox_operations".to_string()),
        "{dirty:?}"
    );
    let recreated = reopened.recreate_missing_tables_sync().unwrap();
    assert_eq!(recreated, 1);
    let after = reopened.verify_integrity().await.unwrap();
    assert!(after.is_ok(), "{after:?}");
}

#[tokio::test]
async fn maintenance_lease_renewal_and_expiry_work_across_connections() {
    use larkline_contract::ports::durable::DurableMaintenancePort;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("runtime.sqlite3");
    let store_a = SqliteStore::open(&path).unwrap();
    let store_b = SqliteStore::open(&path).unwrap();
    assert!(
        store_a
            .acquire_maintenance_lease("owner-a", 60)
            .await
            .unwrap()
    );
    assert!(
        !store_b
            .acquire_maintenance_lease("owner-b", 60)
            .await
            .unwrap()
    );
    assert!(
        store_a
            .renew_maintenance_lease("owner-a", 300)
            .await
            .unwrap()
    );
    assert!(
        !store_a
            .renew_maintenance_lease("owner-b", 300)
            .await
            .unwrap()
    );
    {
        let conn = store_a.lock_conn();
        conn.execute(
            "UPDATE maintenance_state SET lease_until = ?1 WHERE id = 'cleanup'",
            [super::super::codec::fmt_ts(
                Utc::now() - Duration::seconds(30),
            )],
        )
        .unwrap();
    }
    assert!(
        store_b
            .acquire_maintenance_lease("owner-b", 60)
            .await
            .unwrap()
    );
    assert!(
        !store_a
            .renew_maintenance_lease("owner-a", 300)
            .await
            .unwrap(),
        "expired lease cannot be renewed after another owner takes it"
    );
    store_b.release_maintenance_lease("owner-b").await.unwrap();
    store_b.checkpoint_wal_passive().await.unwrap();
}

#[tokio::test]
async fn repair_integrity_restores_all_indexes_and_task_tables_and_preserves_legacy_agent_sessions()
{
    use larkline_contract::ports::durable::{
        AgentSessionRepository, DurableMaintenancePort, TurnRepository,
    };

    let store = SqliteStore::open_in_memory().unwrap();
    // Simulate a legacy database that has an agent_session and turn without a
    // top-level `sessions` row, plus missing task tables and dropped indexes.
    let mut legacy_session = agent_session("agent-legacy", AgentSessionStatus::Active);
    legacy_session.session_id = SessionId::new("session-legacy");
    AgentSessionRepository::upsert(&store, &legacy_session)
        .await
        .unwrap();
    let mut legacy_turn = turn("turn-legacy", "key-legacy", 1, TurnStatus::Completed);
    legacy_turn.session_id = SessionId::new("session-legacy");
    legacy_turn.agent_session_id = AgentSessionRecordId::new("agent-legacy");
    TurnRepository::insert(&store, &legacy_turn).await.unwrap();
    {
        let conn = store.lock_conn();
        conn.execute_batch(
            "DROP TABLE chat_task_states; \
             DROP TABLE chat_task_groups; \
             DROP INDEX idx_events_persisted_at; \
             DROP INDEX idx_turns_status;",
        )
        .unwrap();
    }

    let dirty = store.verify_integrity().await.unwrap();
    assert!(!dirty.is_ok());
    assert!(
        dirty
            .missing_tables
            .contains(&"chat_task_groups".to_string())
    );
    assert!(
        dirty
            .missing_tables
            .contains(&"chat_task_states".to_string())
    );

    let recreated = store.recreate_missing_tables_sync().unwrap();
    assert_eq!(recreated, 2);

    // Also drop idx_chat_task_groups_scope after table recreation to verify its
    // REQUIRED_INDEX_DDL is valid SQL.
    {
        let conn = store.lock_conn();
        conn.execute_batch("DROP INDEX idx_chat_task_groups_scope;")
            .unwrap();
    }

    let repaired = store.repair_integrity_sync(false).unwrap();
    assert!(repaired.analyze_done);

    // Every required index (including idx_chat_task_groups_scope and
    // idx_events_persisted_at) must now exist cleanly.
    let after = store.verify_integrity().await.unwrap();
    assert!(after.missing_tables.is_empty(), "{after:?}");
    assert!(after.missing_indexes.is_empty(), "{after:?}");

    // Legacy agent_session + turn referenced by turns must NOT be deleted.
    assert!(
        AgentSessionRepository::get(&store, &AgentSessionRecordId::new("agent-legacy"))
            .await
            .unwrap()
            .is_some(),
        "repair_integrity must not delete agent_sessions still referenced by turns"
    );
    assert!(
        TurnRepository::get(&store, &TurnId::new("turn-legacy"))
            .await
            .unwrap()
            .is_some(),
        "repair_integrity must not cascade-delete turns for legacy agent_sessions"
    );
}
