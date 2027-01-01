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

    // CardKit `standard_icon` uses `"token"` for public icon names (e.g.
    // `details_outlined`, `code_outlined`). Outbox scrubbing must preserve
    // those while still redacting credential-like `"token"` fields.
    let mut icon_entry = outbox_entry(
        "outbox-card-icons",
        "feishu:card",
        "turn-icons",
        1,
        OutboxStatus::Pending,
        None,
    );
    icon_entry.payload = json!({
        "kind": "card_update",
        "scope": "oc_chat",
        "chat_id": "oc_chat",
        "message_id": "om_card",
        "token": "should-be-redacted",
        "card": {
            "schema": "2.0",
            "body": {
                "elements": [
                    {
                        "tag": "collapsible_panel",
                        "header": {
                            "title": { "tag": "plain_text", "content": "思考过程" },
                            "icon": {
                                "tag": "standard_icon",
                                "token": "details_outlined",
                                "color": "purple",
                                "size": "16px 16px"
                            }
                        },
                        "elements": []
                    },
                    {
                        "tag": "collapsible_panel",
                        "header": {
                            "title": { "tag": "plain_text", "content": "工具调用（1）" },
                            "icon": {
                                "tag": "standard_icon",
                                "token": "code_outlined",
                                "color": "blue",
                                "size": "16px 16px"
                            }
                        },
                        "elements": []
                    }
                ]
            }
        }
    });
    store.enqueue(&icon_entry).await.unwrap();
    let stored_icon = OutboxRepository::get(&store, "outbox-card-icons")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored_icon.payload["token"], json!("[REDACTED]"));
    assert_eq!(
        stored_icon.payload["card"]["body"]["elements"][0]["header"]["icon"]["token"],
        json!("details_outlined")
    );
    assert_eq!(
        stored_icon.payload["card"]["body"]["elements"][1]["header"]["icon"]["token"],
        json!("code_outlined")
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

#[tokio::test]
async fn outbox_lease_guarded_finalization_blocks_stale_worker_after_reclaim() {
    use larkline_contract::ports::durable::OutboxRepository;

    let store = SqliteStore::open_in_memory().unwrap();
    let entry = outbox_entry(
        "outbox-lease-1",
        "feishu:chat-1",
        "turn-lease:final",
        1,
        OutboxStatus::Pending,
        None,
    );
    assert!(OutboxRepository::enqueue(&store, &entry).await.unwrap());

    // Worker 1 claims the entry.
    let claim1_at = ts(100);
    let claimed1 = OutboxRepository::claim(&store, "outbox-lease-1", claim1_at)
        .await
        .unwrap()
        .expect("worker 1 must claim entry");
    let lease1 = claimed1
        .next_attempt_at
        .expect("claimed entry must carry claim timestamp");

    // Stale timeout (300s) expires; worker 2 reclaims the entry and succeeds.
    let claim2_at = ts(500);
    let claimed2 = OutboxRepository::claim(&store, "outbox-lease-1", claim2_at)
        .await
        .unwrap()
        .expect("worker 2 must reclaim stale entry");
    let lease2 = claimed2
        .next_attempt_at
        .expect("reclaimed entry must carry refreshed claim timestamp");
    assert_ne!(lease1, lease2);

    assert!(
        OutboxRepository::mark_sent_if_claimed(&store, "outbox-lease-1", Some(lease2), ts(505))
            .await
            .unwrap()
    );

    // Slow worker 1 wakes up later and tries to mark Retry or DeadLetter with its
    // stale lease token — both must be rejected and leave status as Sent.
    assert!(
        !OutboxRepository::mark_retry_if_claimed(
            &store,
            "outbox-lease-1",
            Some(lease1),
            1,
            ts(210),
            "stale timeout",
        )
        .await
        .unwrap()
    );
    assert!(
        !OutboxRepository::mark_dead_letter_if_claimed(
            &store,
            "outbox-lease-1",
            Some(lease1),
            "stale permanent",
        )
        .await
        .unwrap()
    );
    let final_row = OutboxRepository::get(&store, "outbox-lease-1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(final_row.status, OutboxStatus::Sent);
}
