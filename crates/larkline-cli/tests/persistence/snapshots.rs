use std::sync::Arc;

use serde_json::json;

use crate::common::*;
use larkline_core::durable::recovery::RecoveryManager;
use larkline_kernel::domain::agent_event::AgentEvent;
use larkline_kernel::domain::ids::AgentSessionRecordId;
use larkline_kernel::domain::{AgentSessionStatus, TurnStatus};
use larkline_persistence::sqlite::SqliteStore;

#[tokio::test]
async fn recovery_prefers_persisted_snapshot_for_card_and_records_structured_reason() {
    use larkline_contract::model::durable::{TurnOrigin, UnknownTurnReason};
    use larkline_contract::ports::durable::{
        AgentSessionRepository, EventRepository, OutboxRepository, TurnRepository,
    };
    use larkline_core::durable::recovery::{
        DefaultFinalReplyReconstructor, RecoveryManager, UnknownProviderInspector,
    };
    use larkline_kernel::domain::ProfileId;
    use larkline_kernel::domain::agent_event::AgentEvent;

    let store = SqliteStore::open_in_memory().unwrap();
    AgentSessionRepository::upsert(
        &store,
        &agent_session("agent-card", AgentSessionStatus::Active),
    )
    .await
    .unwrap();

    let mut card_turn = turn("turn-card", "key-card", 1, TurnStatus::Running);
    card_turn.agent_session_id = AgentSessionRecordId::new("agent-card");
    TurnRepository::insert(&store, &card_turn).await.unwrap();
    TurnRepository::save_origin(
        &store,
        &card_turn.id,
        &TurnOrigin {
            profile_id: ProfileId::new("claude"),
            scope: "chat-card".to_string(),
            chat_id: "chat-card".to_string(),
            source_message_id: "om-card".to_string(),
            reply_mode: "card".to_string(),
        },
    )
    .await
    .unwrap();
    let snapshot = json!({
        "kind": "card",
        "scope": "chat-card",
        "chat_id": "chat-card",
        "source_message_id": "om-card",
        "card": {
            "schema": "2.0",
            "header": {"title": "Recovered card"},
            "body": {"elements": []}
        }
    });
    TurnRepository::save_final_reply(&store, &card_turn.id, &snapshot)
        .await
        .unwrap();
    let mut completed = event_envelope("evt-card-done", 1, "completed");
    completed.agent_session_id = AgentSessionRecordId::new("agent-card");
    completed.turn_id = Some(card_turn.id.clone());
    completed.event = AgentEvent::TurnCompleted;
    EventRepository::append(&store, &completed, ts(0))
        .await
        .unwrap();

    let mut unknown_turn = turn("turn-reason", "key-reason", 2, TurnStatus::Running);
    unknown_turn.agent_session_id = AgentSessionRecordId::new("agent-card");
    TurnRepository::insert(&store, &unknown_turn).await.unwrap();

    let manager = RecoveryManager::new(
        Arc::new(store.clone()),
        Arc::new(store.clone()),
        Arc::new(store.clone()),
        Arc::new(store.clone()),
        Arc::new(UnknownProviderInspector),
        Arc::new(larkline_contract::ports::time::SystemClock),
    )
    .with_events(Arc::new(store.clone()))
    .with_policy(larkline_kernel::config::RecoveryPolicy::Reconcile)
    .with_transactions(Arc::new(store.clone()))
    .with_reconstructor(Arc::new(DefaultFinalReplyReconstructor));
    let report = manager.recover().await.unwrap();
    assert_eq!(report.reconstructed_turns, 1);
    assert_eq!(report.unknown_turns, 1);
    assert_eq!(
        OutboxRepository::get(&store, "outbox-final-turn-card")
            .await
            .unwrap()
            .unwrap()
            .payload,
        snapshot
    );
    assert_eq!(
        TurnRepository::unknown_reasons(&store, 10)
            .await
            .unwrap()
            .into_iter()
            .find(|(id, _)| id.as_str() == "turn-reason")
            .map(|(_, reason)| reason),
        Some(UnknownTurnReason::ProviderUnconfirmed.as_str().to_string())
    );
}

#[tokio::test]
async fn recovery_rejects_corrupt_snapshot_and_accepts_valid_card_update_snapshot() {
    use larkline_contract::model::durable::{TurnOrigin, UnknownTurnReason};
    use larkline_contract::ports::durable::{
        AgentSessionRepository, EventRepository, OutboxRepository, TurnRepository,
    };
    use larkline_core::durable::recovery::{
        DefaultFinalReplyReconstructor, UnknownProviderInspector,
    };
    use larkline_kernel::domain::ProfileId;

    let store = SqliteStore::open_in_memory().unwrap();
    AgentSessionRepository::upsert(
        &store,
        &agent_session("agent-snapshot", AgentSessionStatus::Active),
    )
    .await
    .unwrap();

    let mut corrupt = turn("turn-corrupt", "key-corrupt", 1, TurnStatus::Running);
    corrupt.agent_session_id = AgentSessionRecordId::new("agent-snapshot");
    TurnRepository::insert(&store, &corrupt).await.unwrap();
    TurnRepository::save_origin(
        &store,
        &corrupt.id,
        &TurnOrigin {
            profile_id: ProfileId::new("claude"),
            scope: "scope-corrupt".into(),
            chat_id: "chat-corrupt".into(),
            source_message_id: "om-corrupt".into(),
            reply_mode: "text".into(),
        },
    )
    .await
    .unwrap();
    TurnRepository::save_final_reply(
        &store,
        &corrupt.id,
        &json!({
            "kind": "text",
            "scope": "scope-other",
            "chat_id": "chat-other",
            "source_message_id": "om-other",
            "text": "must not be replayed"
        }),
    )
    .await
    .unwrap();
    let mut corrupt_event = event_envelope("evt-corrupt-done", 1, "done");
    corrupt_event.agent_session_id = AgentSessionRecordId::new("agent-snapshot");
    corrupt_event.turn_id = Some(corrupt.id.clone());
    corrupt_event.event = AgentEvent::TurnCompleted;
    EventRepository::append(&store, &corrupt_event, ts(0))
        .await
        .unwrap();

    let mut valid_card = turn(
        "turn-card-update",
        "key-card-update",
        2,
        TurnStatus::Running,
    );
    valid_card.agent_session_id = AgentSessionRecordId::new("agent-snapshot");
    TurnRepository::insert(&store, &valid_card).await.unwrap();
    TurnRepository::save_origin(
        &store,
        &valid_card.id,
        &TurnOrigin {
            profile_id: ProfileId::new("claude"),
            scope: "scope-card".into(),
            chat_id: "chat-card".into(),
            source_message_id: "om-card".into(),
            reply_mode: "card".into(),
        },
    )
    .await
    .unwrap();
    TurnRepository::save_final_reply(
        &store,
        &valid_card.id,
        &json!({
            "kind": "card_update",
            "scope": "scope-card",
            "chat_id": "chat-card",
            "source_message_id": "om-card",
            "message_id": "om-message-1",
            "card": {
                "schema": "2.0",
                "header": {"title": "Recovered update"},
                "body": {"elements": []}
            }
        }),
    )
    .await
    .unwrap();
    let mut card_event = event_envelope("evt-card-update-done", 2, "done");
    card_event.agent_session_id = AgentSessionRecordId::new("agent-snapshot");
    card_event.turn_id = Some(valid_card.id.clone());
    card_event.event = AgentEvent::TurnCompleted;
    EventRepository::append(&store, &card_event, ts(0))
        .await
        .unwrap();

    let manager = RecoveryManager::new(
        Arc::new(store.clone()),
        Arc::new(store.clone()),
        Arc::new(store.clone()),
        Arc::new(store.clone()),
        Arc::new(UnknownProviderInspector),
        Arc::new(larkline_contract::ports::time::SystemClock),
    )
    .with_events(Arc::new(store.clone()))
    .with_policy(larkline_kernel::config::RecoveryPolicy::Reconcile)
    .with_transactions(Arc::new(store.clone()))
    .with_reconstructor(Arc::new(DefaultFinalReplyReconstructor));
    let report = manager.recover().await.unwrap();
    assert_eq!(report.reconstructed_turns, 1);
    assert_eq!(report.unknown_turns, 1);
    assert_eq!(
        TurnRepository::get(&store, &corrupt.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        TurnStatus::Unknown
    );
    let reasons = TurnRepository::unknown_reasons(&store, 10).await.unwrap();
    assert!(
        reasons.iter().any(|(id, reason)| {
            id == &corrupt.id && reason == UnknownTurnReason::ReplyNotReconstructable.as_str()
        }),
        "{reasons:?}"
    );
    assert!(
        OutboxRepository::get(&store, "outbox-final-turn-corrupt")
            .await
            .unwrap()
            .is_none()
    );
    let recovered = OutboxRepository::get(&store, "outbox-final-turn-card-update")
        .await
        .unwrap()
        .expect("card_update final outbox");
    assert_eq!(recovered.payload["kind"], "card_update");
    assert_eq!(recovered.payload["message_id"], "om-message-1");
}
