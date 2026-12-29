use super::*;

use crate::sqlite::AuditedInteractionResolution;

#[tokio::test]
async fn unknown_turns_can_be_listed_shown_and_conditionally_resolved() {
    use larkline_contract::ports::durable::TurnRepository;

    let store = SqliteStore::open_in_memory().unwrap();
    TurnRepository::insert(
        &store,
        &turn(
            "turn-unknown-ops",
            "key-unknown-ops",
            1,
            TurnStatus::Unknown,
        ),
    )
    .await
    .unwrap();
    TurnRepository::insert(
        &store,
        &turn(
            "turn-completed-ops",
            "key-completed-ops",
            2,
            TurnStatus::Completed,
        ),
    )
    .await
    .unwrap();

    let unknown = TurnRepository::list_by_status(&store, TurnStatus::Unknown, 10)
        .await
        .unwrap();
    assert_eq!(unknown.len(), 1);
    assert_eq!(unknown[0].id, TurnId::new("turn-unknown-ops"));
    assert!(
        TurnRepository::list_by_status(&store, TurnStatus::Completed, 10)
            .await
            .unwrap()
            .iter()
            .any(|turn| turn.id == TurnId::new("turn-completed-ops"))
    );

    let error = AgentError::new("operator marked failed");
    assert!(
        TurnRepository::resolve_unknown(
            &store,
            &TurnId::new("turn-unknown-ops"),
            TurnStatus::Failed,
            Some(&error),
            "operator-1",
            "manual cleanup after crash",
        )
        .await
        .unwrap()
    );
    // Conditional: resolving the same turn again fails.
    assert!(
        !TurnRepository::resolve_unknown(
            &store,
            &TurnId::new("turn-unknown-ops"),
            TurnStatus::Cancelled,
            None,
            "operator-1",
            "already resolved",
        )
        .await
        .unwrap()
    );
    let resolved = TurnRepository::get(&store, &TurnId::new("turn-unknown-ops"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(resolved.status, TurnStatus::Failed);
    assert_eq!(
        resolved.error.as_ref().map(|error| error.message.as_str()),
        Some("operator marked failed")
    );
    assert!(
        TurnRepository::list_by_status(&store, TurnStatus::Unknown, 10)
            .await
            .unwrap()
            .is_empty()
    );
    // Invalid target status is rejected.
    TurnRepository::insert(
        &store,
        &turn(
            "turn-unknown-invalid",
            "key-unknown-invalid",
            3,
            TurnStatus::Unknown,
        ),
    )
    .await
    .unwrap();
    assert!(
        !TurnRepository::resolve_unknown(
            &store,
            &TurnId::new("turn-unknown-invalid"),
            TurnStatus::Running,
            None,
            "operator-1",
            "invalid target",
        )
        .await
        .unwrap()
    );
}

#[tokio::test]
async fn unknown_turn_reconciliation_audits_syncs_session_and_guards_completed() {
    use larkline_contract::ports::durable::{
        AgentSessionRepository, OutboxRepository, TurnRepository,
    };

    let store = SqliteStore::open_in_memory().unwrap();
    AgentSessionRepository::upsert(
        &store,
        &agent_session("agent-reconcile", AgentSessionStatus::Active),
    )
    .await
    .unwrap();
    let mut unknown = turn("turn-reconcile", "key-reconcile", 1, TurnStatus::Unknown);
    unknown.agent_session_id = AgentSessionRecordId::new("agent-reconcile");
    TurnRepository::insert(&store, &unknown).await.unwrap();

    let error = AgentError::new("operator failure");
    assert!(
        TurnRepository::resolve_unknown(
            &store,
            &unknown.id,
            TurnStatus::Completed,
            None,
            "operator-1",
            "trying to complete without reply",
        )
        .await
        .is_err(),
        "Completed requires a final reply outbox entry"
    );
    assert_eq!(
        TurnRepository::get(&store, &unknown.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        TurnStatus::Unknown
    );

    assert!(
        TurnRepository::resolve_unknown(
            &store,
            &unknown.id,
            TurnStatus::Failed,
            Some(&error),
            "operator-1",
            "confirmed dead agent process",
        )
        .await
        .unwrap()
    );
    let resolved = TurnRepository::get(&store, &unknown.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(resolved.status, TurnStatus::Failed);
    let session =
        AgentSessionRepository::get(&store, &AgentSessionRecordId::new("agent-reconcile"))
            .await
            .unwrap()
            .unwrap();
    assert_eq!(session.status, AgentSessionStatus::Failed);
    let audits = TurnRepository::reconciliations(&store, &unknown.id)
        .await
        .unwrap();
    assert_eq!(audits.len(), 1);
    assert_eq!(audits[0].old_status, TurnStatus::Unknown);
    assert_eq!(audits[0].new_status, TurnStatus::Failed);
    assert_eq!(audits[0].operator, "operator-1");
    assert_eq!(audits[0].reason, "confirmed dead agent process");

    // Completed is allowed only when the deterministic final reply outbox row exists.
    let mut complete_unknown = turn(
        "turn-reconcile-complete",
        "key-reconcile-complete",
        2,
        TurnStatus::Unknown,
    );
    complete_unknown.agent_session_id = AgentSessionRecordId::new("agent-reconcile");
    TurnRepository::insert(&store, &complete_unknown)
        .await
        .unwrap();
    OutboxRepository::enqueue(
        &store,
        &outbox_entry(
            "outbox-final-turn-reconcile-complete",
            "chat-1",
            "turn-reconcile-complete:final",
            1,
            OutboxStatus::Sent,
            None,
        ),
    )
    .await
    .unwrap();
    assert!(
        TurnRepository::resolve_unknown(
            &store,
            &complete_unknown.id,
            TurnStatus::Completed,
            None,
            "operator-1",
            "final reply already delivered",
        )
        .await
        .unwrap()
    );
    let session =
        AgentSessionRepository::get(&store, &AgentSessionRecordId::new("agent-reconcile"))
            .await
            .unwrap()
            .unwrap();
    assert_eq!(session.status, AgentSessionStatus::Closed);
    let audits = TurnRepository::reconciliations(&store, &complete_unknown.id)
        .await
        .unwrap();
    assert_eq!(audits[0].new_status, TurnStatus::Completed);
}

#[tokio::test]
async fn interaction_history_filters_by_status_since_and_offset() {
    use larkline_contract::ports::durable::InteractionRepository;
    use larkline_kernel::domain::InteractionStatus;

    let store = SqliteStore::open_in_memory().unwrap();
    for (id, status, offset) in [
        ("int-new", InteractionStatus::Pending, 20),
        ("int-mid", InteractionStatus::Responded, 10),
        ("int-old", InteractionStatus::Expired, 0),
    ] {
        let mut item = interaction(id, "turn-1", None);
        item.status = status;
        item.requested_at = ts(offset);
        InteractionRepository::insert(&store, &item).await.unwrap();
    }
    let all = InteractionRepository::list_filtered(&store, None, None, 10, 0)
        .await
        .unwrap();
    assert_eq!(
        all.iter().map(|item| item.id.as_str()).collect::<Vec<_>>(),
        vec!["int-new", "int-mid", "int-old"]
    );
    let pending =
        InteractionRepository::list_filtered(&store, Some(InteractionStatus::Pending), None, 10, 0)
            .await
            .unwrap();
    assert_eq!(pending.len(), 1);
    let since = InteractionRepository::list_filtered(&store, None, Some(ts(5)), 10, 0)
        .await
        .unwrap();
    assert_eq!(
        since
            .iter()
            .map(|item| item.id.as_str())
            .collect::<Vec<_>>(),
        vec!["int-new", "int-mid"]
    );
    let page = InteractionRepository::list_filtered(&store, None, None, 1, 1)
        .await
        .unwrap();
    assert_eq!(page.len(), 1);
    assert_eq!(page[0].id.as_str(), "int-mid");
}

#[tokio::test]
async fn audited_interaction_resolution_rolls_back_on_audit_failure_and_commits() {
    use larkline_contract::ports::durable::{
        InteractionRepository, TurnRepository, TurnTransition,
    };

    let store = SqliteStore::open_in_memory().unwrap();
    let waiting = turn(
        "turn-audit-cancel",
        "key-audit-cancel",
        1,
        TurnStatus::WaitingForUserInput,
    );
    TurnRepository::insert(&store, &waiting).await.unwrap();
    let pending = interaction("int-audit-cancel", "turn-audit-cancel", None);
    InteractionRepository::insert(&store, &pending)
        .await
        .unwrap();
    let id = InteractionId::new("int-audit-cancel");
    let response = InteractionResponse::Cancelled {
        reason: "cancelled by op: no longer needed".into(),
    };
    let transition = TurnTransition {
        turn_id: waiting.id.clone(),
        expected: TurnStatus::WaitingForUserInput,
        next: TurnStatus::Running,
        error: None,
    };
    {
        let conn = store.lock_conn();
        conn.execute_batch(
            "CREATE TRIGGER fail_interaction_audit BEFORE INSERT ON interaction_operations \
             BEGIN SELECT RAISE(ABORT, 'audit fail'); END;",
        )
        .unwrap();
    }
    let failed = store
        .resolve_interaction_with_turn_transition_and_audit(AuditedInteractionResolution {
            id: &id,
            status: InteractionStatus::Cancelled,
            responder_user_id: Some("op"),
            response: Some(&response),
            responded_at: Utc::now(),
            transition: Some(&transition),
            action: "cancel",
            operator: "op",
            reason: "no longer needed",
        })
        .await;
    assert!(failed.is_err());
    assert_eq!(
        InteractionRepository::get(&store, &id)
            .await
            .unwrap()
            .unwrap()
            .status,
        InteractionStatus::Pending
    );
    assert_eq!(
        TurnRepository::get(&store, &waiting.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        TurnStatus::WaitingForUserInput
    );
    assert_eq!(
        store
            .lock_conn()
            .query_row("SELECT COUNT(*) FROM interaction_operations", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap(),
        0
    );
    {
        let conn = store.lock_conn();
        conn.execute_batch("DROP TRIGGER fail_interaction_audit;")
            .unwrap();
    }
    let result = store
        .resolve_interaction_with_turn_transition_and_audit(AuditedInteractionResolution {
            id: &id,
            status: InteractionStatus::Cancelled,
            responder_user_id: Some("op"),
            response: Some(&response),
            responded_at: Utc::now(),
            transition: Some(&transition),
            action: "cancel",
            operator: "op",
            reason: "no longer needed",
        })
        .await
        .unwrap();
    assert!(result.changed && result.turn_updated);
    assert_eq!(
        InteractionRepository::get(&store, &id)
            .await
            .unwrap()
            .unwrap()
            .status,
        InteractionStatus::Cancelled
    );
    assert_eq!(
        TurnRepository::get(&store, &waiting.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        TurnStatus::Running
    );
    let audits = store.interaction_operations("int-audit-cancel").unwrap();
    assert_eq!(audits.len(), 1);
    assert_eq!(audits[0].action, "cancel");
    assert_eq!(audits[0].old_status.as_deref(), Some("pending"));
    assert_eq!(audits[0].new_status.as_deref(), Some("cancelled"));
    assert_eq!(audits[0].operator, "op");
    assert_eq!(audits[0].reason, "no longer needed");
}
