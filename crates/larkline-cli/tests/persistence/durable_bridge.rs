use std::sync::Arc;

use larkline_kernel::domain::TurnStatus;
use larkline_persistence::sqlite::SqliteStore;
#[tokio::test]
async fn durable_runtime_bridge_writes_live_turn_and_unified_events() {
    use larkline_contract::ports::durable::{
        AgentSessionRepository, EventRepository, InboundMessageRepository, InteractionRepository,
        OutboxRepository, TurnRepository,
    };
    use larkline_core::durable::{BeginRun, DurableRuntime};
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
