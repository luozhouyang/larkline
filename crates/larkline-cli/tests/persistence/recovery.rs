use std::collections::HashMap;
use std::sync::Arc;

use chrono::{Duration, TimeZone, Utc};

use crate::common::*;
use larkline_contract::model::durable::OutboxStatus;
use larkline_core::durable::recovery::{ProviderTurnState, RecoveryManager};
use larkline_kernel::domain::agent_event::AgentEvent;
use larkline_kernel::domain::ids::{AgentSessionRecordId, InteractionId, SessionId, TurnId};
use larkline_kernel::domain::{
    AgentError, AgentSessionStatus, InteractionResponse, InteractionStatus, TurnStatus,
};
use larkline_persistence::sqlite::SqliteStore;

#[tokio::test]
async fn recovery_manager_on_sqlite_never_replays_prompts() {
    use larkline_contract::ports::durable::{
        AgentSessionRepository, InteractionRepository, OutboxRepository, TurnRepository,
    };

    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let db: &SqliteStore = store.as_ref();
    AgentSessionRepository::upsert(
        db,
        &agent_session("agent-interrupted", AgentSessionStatus::Active),
    )
    .await
    .unwrap();
    AgentSessionRepository::upsert(
        db,
        &agent_session("agent-unknown", AgentSessionStatus::Active),
    )
    .await
    .unwrap();

    let mut interrupted = turn("turn-interrupted", "key-int", 1, TurnStatus::Running);
    interrupted.agent_session_id = AgentSessionRecordId::new("agent-interrupted");
    TurnRepository::insert(db, &interrupted).await.unwrap();

    let mut unknown = turn("turn-unknown", "key-unknown", 2, TurnStatus::Starting);
    unknown.agent_session_id = AgentSessionRecordId::new("agent-unknown");
    TurnRepository::insert(db, &unknown).await.unwrap();

    // Terminal turn must not be recovered.
    TurnRepository::insert(
        db,
        &turn("turn-completed", "key-completed", 3, TurnStatus::Completed),
    )
    .await
    .unwrap();

    // Pending non-expired and expired interactions.
    let now = Utc
        .timestamp_millis_opt(1_700_000_000_000 + 1_000_000)
        .unwrap();
    InteractionRepository::insert(
        db,
        &interaction(
            "i-live",
            "turn-interrupted",
            Some(now + Duration::seconds(60)),
        ),
    )
    .await
    .unwrap();
    InteractionRepository::insert(
        db,
        &interaction(
            "i-expired",
            "turn-unknown",
            Some(now - Duration::seconds(60)),
        ),
    )
    .await
    .unwrap();

    // One due outbox entry, one future.
    OutboxRepository::enqueue(
        db,
        &outbox_entry(
            "outbox-due",
            "feishu:card",
            "turn-1",
            1,
            OutboxStatus::Pending,
            None,
        ),
    )
    .await
    .unwrap();
    OutboxRepository::enqueue(
        db,
        &outbox_entry(
            "outbox-future",
            "feishu:card",
            "turn-1",
            2,
            OutboxStatus::Pending,
            Some(now + Duration::seconds(600)),
        ),
    )
    .await
    .unwrap();

    let mut states = HashMap::new();
    states.insert(
        TurnId::new("turn-interrupted"),
        ProviderTurnState::Interrupted,
    );
    states.insert(TurnId::new("turn-unknown"), ProviderTurnState::Unknown);
    let inspector = Arc::new(MapInspector { states });
    let clock = Arc::new(FixedClock(1_700_000_000_000 + 1_000_000));

    let manager = RecoveryManager::new(
        store.clone(),
        store.clone(),
        store.clone(),
        store.clone(),
        inspector,
        clock,
    );
    let report = manager.recover().await.unwrap();
    assert_eq!(report.recovered_turns, 2);
    assert_eq!(report.interrupted_turns, 1);
    assert_eq!(report.unknown_turns, 1);
    assert_eq!(report.closed_interactions, 2);
    assert_eq!(report.due_outbox, 1);

    let stored = TurnRepository::get(db, &TurnId::new("turn-interrupted"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, TurnStatus::Interrupted);
    let stored = TurnRepository::get(db, &TurnId::new("turn-unknown"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, TurnStatus::Unknown);
    assert_eq!(
        TurnRepository::get(db, &TurnId::new("turn-completed"))
            .await
            .unwrap()
            .unwrap()
            .status,
        TurnStatus::Completed
    );

    // Interactions: expired keeps Expired with a default cancel payload;
    // pending is closed as Cancelled.
    let expired = InteractionRepository::get(db, &InteractionId::new("i-expired"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(expired.status, InteractionStatus::Expired);
    assert!(matches!(
        expired.response,
        Some(InteractionResponse::Cancelled { .. })
    ));
    let live = InteractionRepository::get(db, &InteractionId::new("i-live"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(live.status, InteractionStatus::Cancelled);
    assert!(matches!(
        live.response,
        Some(InteractionResponse::Cancelled { .. })
    ));

    // Agent sessions for terminalised turns were closed/failed.
    assert_eq!(
        AgentSessionRepository::get(db, &AgentSessionRecordId::new("agent-interrupted"))
            .await
            .unwrap()
            .unwrap()
            .status,
        AgentSessionStatus::Closed
    );
    assert_eq!(
        AgentSessionRepository::get(db, &AgentSessionRecordId::new("agent-unknown"))
            .await
            .unwrap()
            .unwrap()
            .status,
        AgentSessionStatus::Failed
    );

    // No prompt replay: no turns were added and no outbox entries enqueued.
    assert_eq!(
        TurnRepository::list_by_session(db, &SessionId::new("session-1"))
            .await
            .unwrap()
            .len(),
        3
    );
    assert_eq!(OutboxRepository::pending_count(db).await.unwrap(), 2);
}

#[tokio::test]
async fn recovery_blocks_replay_when_terminal_event_written_before_finalization() {
    use larkline_contract::ports::durable::{
        AgentSessionRepository, EventRepository, InteractionRepository, OutboxRepository,
        TurnRepository,
    };
    use larkline_core::durable::recovery::{RecoveryManager, UnknownProviderInspector};

    let store = SqliteStore::open_in_memory().unwrap();
    AgentSessionRepository::upsert(
        &store,
        &agent_session("agent-recover", AgentSessionStatus::Active),
    )
    .await
    .unwrap();
    let mut recover_turn = turn("turn-recover", "key-recover", 1, TurnStatus::Running);
    recover_turn.agent_session_id = AgentSessionRecordId::new("agent-recover");
    TurnRepository::insert(&store, &recover_turn).await.unwrap();
    let mut completed = event_envelope("evt-recover", 1, "terminal");
    completed.agent_session_id = AgentSessionRecordId::new("agent-recover");
    completed.turn_id = Some(TurnId::new("turn-recover"));
    completed.event = AgentEvent::TurnCompleted;
    EventRepository::append(&store, &completed, ts(0))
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
    .with_events(Arc::new(store.clone()));
    let report = manager.recover().await.unwrap();
    assert_eq!(report.recovered_turns, 1);
    assert_eq!(report.unknown_turns, 1);
    assert_eq!(report.terminal_event_turns, 1);
    assert_eq!(report.due_outbox, 0);

    let recovered = TurnRepository::get(&store, &TurnId::new("turn-recover"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(recovered.status, TurnStatus::Unknown);
    assert!(
        recovered
            .error
            .as_ref()
            .is_some_and(|error| error.message.contains("terminal event"))
    );
    let session = AgentSessionRepository::get(&store, &AgentSessionRecordId::new("agent-recover"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(session.status, AgentSessionStatus::Failed);
    // No fabricated final reply or duplicate dispatch was created.
    assert_eq!(OutboxRepository::pending_count(&store).await.unwrap(), 0);
    let _ = InteractionRepository::list_pending(&store).await.unwrap();
}

#[tokio::test]
async fn recovery_reconstructs_completed_terminal_crash_window_atomically() {
    use larkline_contract::ports::durable::{
        AgentSessionRepository, DurableTransactionPort, EventRepository, InteractionRepository,
        OutboxRepository, TurnRepository,
    };
    use larkline_core::durable::recovery::{
        PersistedTerminalEvent, RecoveryFinalReplyReconstructor, RecoveryManager,
        UnknownProviderInspector,
    };

    let store = SqliteStore::open_in_memory().unwrap();
    AgentSessionRepository::upsert(
        &store,
        &agent_session("agent-reconstruct", AgentSessionStatus::Active),
    )
    .await
    .unwrap();
    let mut recover_turn = turn(
        "turn-reconstruct",
        "key-reconstruct",
        1,
        TurnStatus::Running,
    );
    recover_turn.agent_session_id = AgentSessionRecordId::new("agent-reconstruct");
    TurnRepository::insert(&store, &recover_turn).await.unwrap();
    let mut completed = event_envelope("evt-reconstruct", 1, "done");
    completed.agent_session_id = AgentSessionRecordId::new("agent-reconstruct");
    completed.turn_id = Some(TurnId::new("turn-reconstruct"));
    completed.event = AgentEvent::TurnCompleted;
    EventRepository::append(&store, &completed, ts(0))
        .await
        .unwrap();

    let transactions: Arc<dyn DurableTransactionPort> = Arc::new(store.clone());
    let reconstructor: Arc<dyn RecoveryFinalReplyReconstructor> = Arc::new(ReconstructFinalReply);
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
    .with_transactions(transactions)
    .with_reconstructor(reconstructor);
    let report = manager.recover().await.unwrap();
    assert_eq!(report.terminal_event_turns, 1);
    assert_eq!(report.reconstructed_turns, 1);
    assert_eq!(report.recovered_turns, 1);
    assert_eq!(report.unknown_turns, 0);

    assert_eq!(
        TurnRepository::get(&store, &TurnId::new("turn-reconstruct"))
            .await
            .unwrap()
            .unwrap()
            .status,
        TurnStatus::Completed
    );
    let outbox = OutboxRepository::get(&store, "outbox-final-turn-reconstruct")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(outbox.payload["text"], "reconstructed reply");
    let session =
        AgentSessionRepository::get(&store, &AgentSessionRecordId::new("agent-reconstruct"))
            .await
            .unwrap()
            .unwrap();
    assert_eq!(session.status, AgentSessionStatus::Closed);
    let _ = InteractionRepository::list_pending(&store).await.unwrap();
    let _ = EventRepository::list_by_turn(&store, &TurnId::new("turn-reconstruct"))
        .await
        .unwrap();
    let _ = PersistedTerminalEvent::Completed.kind();
}

#[tokio::test]
async fn recovery_reconciles_failed_and_cancelled_terminal_events_without_replaying() {
    use larkline_contract::ports::durable::{
        AgentSessionRepository, EventRepository, InteractionRepository, OutboxRepository,
        TurnRepository,
    };
    use larkline_core::durable::recovery::{RecoveryManager, UnknownProviderInspector};

    let store = SqliteStore::open_in_memory().unwrap();
    AgentSessionRepository::upsert(
        &store,
        &agent_session("agent-reconcile-term", AgentSessionStatus::Active),
    )
    .await
    .unwrap();
    let mut failed_turn = turn(
        "turn-term-failed",
        "key-term-failed",
        1,
        TurnStatus::Running,
    );
    failed_turn.agent_session_id = AgentSessionRecordId::new("agent-reconcile-term");
    TurnRepository::insert(&store, &failed_turn).await.unwrap();
    let mut failed_event = event_envelope("evt-term-failed", 1, "failed");
    failed_event.agent_session_id = AgentSessionRecordId::new("agent-reconcile-term");
    failed_event.turn_id = Some(failed_turn.id.clone());
    failed_event.event = AgentEvent::TurnFailed {
        error: AgentError::new("provider crashed"),
    };
    EventRepository::append(&store, &failed_event, ts(0))
        .await
        .unwrap();

    let mut cancelled_turn = turn(
        "turn-term-cancelled",
        "key-term-cancelled",
        2,
        TurnStatus::Running,
    );
    cancelled_turn.agent_session_id = AgentSessionRecordId::new("agent-reconcile-term");
    TurnRepository::insert(&store, &cancelled_turn)
        .await
        .unwrap();
    let mut cancelled_event = event_envelope("evt-term-cancelled", 2, "cancelled");
    cancelled_event.agent_session_id = AgentSessionRecordId::new("agent-reconcile-term");
    cancelled_event.turn_id = Some(cancelled_turn.id.clone());
    cancelled_event.event = AgentEvent::TurnCancelled;
    EventRepository::append(&store, &cancelled_event, ts(0))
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
    .with_policy(larkline_kernel::config::RecoveryPolicy::Reconcile);
    let report = manager.recover().await.unwrap();
    assert_eq!(report.terminal_event_turns, 2);
    assert_eq!(report.recovered_turns, 2);
    assert_eq!(report.unknown_turns, 0);
    assert_eq!(report.reconstructed_turns, 0);
    assert_eq!(
        TurnRepository::get(&store, &failed_turn.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        TurnStatus::Failed
    );
    assert_eq!(
        TurnRepository::get(&store, &cancelled_turn.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        TurnStatus::Cancelled
    );
    assert_eq!(
        OutboxRepository::pending_count(&store).await.unwrap(),
        0,
        "non-completed terminal events never fabricate a final reply"
    );
    let _ = InteractionRepository::list_pending(&store).await.unwrap();
}

#[tokio::test]
async fn recovery_reconstructs_deterministic_final_reply_from_origin_and_events() {
    use larkline_contract::model::durable::TurnOrigin;
    use larkline_contract::ports::durable::{
        AgentSessionRepository, EventRepository, InteractionRepository, OutboxRepository,
        TurnRepository,
    };
    use larkline_core::durable::recovery::{
        DefaultFinalReplyReconstructor, RecoveryManager, UnknownProviderInspector,
    };
    use larkline_kernel::domain::MessageRole;
    use larkline_kernel::domain::ProfileId;
    use larkline_kernel::domain::agent_event::AgentEvent;

    let store = SqliteStore::open_in_memory().unwrap();
    AgentSessionRepository::upsert(
        &store,
        &agent_session("agent-reconstruct", AgentSessionStatus::Active),
    )
    .await
    .unwrap();
    let mut running = turn(
        "turn-reconstruct",
        "key-reconstruct",
        1,
        TurnStatus::Running,
    );
    running.agent_session_id = AgentSessionRecordId::new("agent-reconstruct");
    TurnRepository::insert(&store, &running).await.unwrap();
    TurnRepository::save_origin(
        &store,
        &running.id,
        &TurnOrigin {
            profile_id: ProfileId::new("claude"),
            scope: "chat-1".to_string(),
            chat_id: "chat-1".to_string(),
            source_message_id: "om-source".to_string(),
            reply_mode: "text".to_string(),
        },
    )
    .await
    .unwrap();

    let make = |id: &str, seq: u64, event: AgentEvent| {
        let mut envelope = event_envelope(id, seq, "");
        envelope.agent_session_id = AgentSessionRecordId::new("agent-reconstruct");
        envelope.turn_id = Some(running.id.clone());
        envelope.event = event;
        envelope
    };
    EventRepository::append(
        &store,
        &make(
            "evt-reconstruct-start",
            1,
            AgentEvent::MessageStarted {
                message_id: Some("m1".into()),
                role: MessageRole::Assistant,
            },
        ),
        ts(0),
    )
    .await
    .unwrap();
    EventRepository::append(
        &store,
        &make(
            "evt-reconstruct-delta",
            2,
            AgentEvent::TextDelta {
                message_id: Some("m1".into()),
                text: "reconstructed final answer".to_string(),
            },
        ),
        ts(0),
    )
    .await
    .unwrap();
    EventRepository::append(
        &store,
        &make("evt-reconstruct-done", 3, AgentEvent::TurnCompleted),
        ts(0),
    )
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
    assert_eq!(report.terminal_event_turns, 1);
    assert_eq!(report.reconstructed_turns, 1);
    assert_eq!(report.unknown_turns, 0);
    assert_eq!(
        TurnRepository::get(&store, &running.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        TurnStatus::Completed
    );
    let entry = OutboxRepository::get(&store, "outbox-final-turn-reconstruct")
        .await
        .unwrap()
        .expect("reconstructed deterministic final reply");
    assert_eq!(entry.destination, "chat-1");
    assert_eq!(entry.payload["kind"], "text");
    assert_eq!(entry.payload["text"], "reconstructed final answer");
    assert_eq!(entry.payload["source_message_id"], "om-source");
    let _ = InteractionRepository::list_pending(&store).await.unwrap();
}
