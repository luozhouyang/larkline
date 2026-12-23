//! SQLite adapter tests: schema migrations, idempotency, conditional updates,
//! outbox scheduling, interaction expiry, reopen persistence, recovery and
//! legacy import.

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Duration, TimeZone, Utc};
use serde_json::json;

use larkline_core::application::recovery::{
    ProviderTurnInspector, ProviderTurnState, RecoveryManager,
};
use larkline_core::domain::durable::{OutboxEntry, OutboxStatus};
use larkline_kernel::domain::agent_event::{AgentEvent, AgentEventEnvelope};
use larkline_kernel::domain::ids::{
    AgentSessionRecordId, ConversationScopeId, EventId, InteractionId, ProfileId, ProviderId,
    SessionId, TurnId, WorkspaceId,
};
use larkline_kernel::domain::{
    AgentError, AgentSession, AgentSessionStatus, AgentTransport, Conversation, InteractionPayload,
    InteractionResponse, InteractionStatus, PendingInteraction, QuestionRequest, Resumability,
    Turn, TurnStatus, Workspace,
};

use super::SqliteStore;
use super::legacy::{import_legacy_state, plan_legacy_import, validate_legacy_import};

fn ts(seconds: i64) -> DateTime<Utc> {
    Utc.timestamp_opt(1_700_000_000 + seconds, 0).unwrap()
}

fn turn(id: &str, key: &str, sequence: u64, status: TurnStatus) -> Turn {
    Turn {
        id: TurnId::new(id),
        session_id: SessionId::new("session-1"),
        agent_session_id: AgentSessionRecordId::new("agent-1"),
        sequence,
        status,
        idempotency_key: key.to_string(),
        started_at: None,
        completed_at: None,
        error: None,
    }
}

fn agent_session(id: &str, status: AgentSessionStatus) -> AgentSession {
    AgentSession {
        id: AgentSessionRecordId::new(id),
        session_id: SessionId::new("session-1"),
        provider_id: ProviderId::new("claude"),
        transport: AgentTransport::NativeStdio,
        native_session_id: Some("native-1".to_string()),
        runtime_id: None,
        cwd_at_creation: "/work".into(),
        resumability: Resumability::Resumable,
        status,
        metadata: json!({"source": "test"}),
    }
}

fn event_envelope(event_id: &str, sequence: u64, text: &str) -> AgentEventEnvelope {
    AgentEventEnvelope {
        event_id: EventId::new(event_id),
        session_id: SessionId::new("session-1"),
        agent_session_id: AgentSessionRecordId::new("agent-1"),
        turn_id: Some(TurnId::new("turn-1")),
        provider_id: ProviderId::new("claude"),
        sequence,
        occurred_at: ts(sequence as i64),
        event: AgentEvent::TextDelta {
            message_id: None,
            text: text.to_string(),
        },
        native: None,
    }
}

fn interaction(id: &str, turn_id: &str, expires_at: Option<DateTime<Utc>>) -> PendingInteraction {
    PendingInteraction {
        id: InteractionId::new(id),
        session_id: SessionId::new("session-1"),
        agent_session_id: AgentSessionRecordId::new("agent-1"),
        turn_id: TurnId::new(turn_id),
        provider_id: ProviderId::new("claude"),
        payload: InteractionPayload::Question(QuestionRequest {
            id: InteractionId::new(id),
            session_id: SessionId::new("session-1"),
            agent_session_id: AgentSessionRecordId::new("agent-1"),
            turn_id: TurnId::new(turn_id),
            provider_id: ProviderId::new("claude"),
            title: "Question".to_string(),
            questions: Vec::new(),
            expires_at,
        }),
        status: InteractionStatus::Pending,
        requested_at: ts(0),
        expires_at,
        responded_at: None,
        responder_user_id: None,
        response: None,
    }
}

fn outbox_entry(
    id: &str,
    destination: &str,
    aggregate_id: &str,
    version: u64,
    status: OutboxStatus,
    next_attempt_at: Option<DateTime<Utc>>,
) -> OutboxEntry {
    OutboxEntry {
        id: id.to_string(),
        profile_id: ProfileId::new("bot"),
        conversation_id: Some(ConversationScopeId::new("conversation-1")),
        aggregate_id: aggregate_id.to_string(),
        aggregate_version: version,
        destination: destination.to_string(),
        payload: json!({"card": "update"}),
        status,
        attempts: 0,
        next_attempt_at,
        last_error: None,
        created_at: ts(0),
        sent_at: None,
    }
}

fn conversation(id: &str, chat_id: &str, thread_id: Option<&str>) -> Conversation {
    Conversation {
        id: ConversationScopeId::new(id),
        profile_id: ProfileId::new("bot"),
        chat_id: chat_id.to_string(),
        thread_id: thread_id.map(str::to_string),
        owner_user_id: Some("ou_1".to_string()),
        created_at: ts(0),
        updated_at: ts(1),
    }
}

fn workspace(id: &str, name: &str, path: &str) -> Workspace {
    Workspace {
        id: WorkspaceId::new(id),
        profile_id: ProfileId::new("bot"),
        name: name.to_string(),
        canonical_path: path.into(),
        created_at: ts(0),
        updated_at: ts(1),
    }
}

#[test]
fn schema_migration_creates_tables_and_is_idempotent() {
    let store = SqliteStore::open_in_memory().unwrap();
    assert_eq!(
        store.schema_version().unwrap(),
        SqliteStore::current_schema_version()
    );
    let validation = store.validate_schema().unwrap();
    assert!(validation.is_ok(), "validation: {validation:?}");
    assert_eq!(validation.version, 1);
    assert!(validation.missing_tables.is_empty());

    // Running migrations again is a no-op.
    store.migrate().unwrap();
    assert_eq!(store.schema_version().unwrap(), 1);
    store.require_valid_schema().unwrap();
}

#[tokio::test]
async fn reopen_persists_all_record_types() {
    use larkline_core::ports::durable::{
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
        larkline_core::ports::durable::TurnRepository::insert(
            &store,
            &turn("turn-1", "key-1", 1, TurnStatus::Running),
        )
        .await
        .unwrap();
        assert!(
            larkline_core::ports::durable::EventRepository::append(
                &store,
                &event_envelope("event-1", 1, "hello"),
                ts(2)
            )
            .await
            .unwrap()
        );
        larkline_core::ports::durable::InteractionRepository::insert(
            &store,
            &interaction("interaction-1", "turn-1", Some(ts(600))),
        )
        .await
        .unwrap();
        assert!(
            larkline_core::ports::durable::OutboxRepository::enqueue(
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
    assert_eq!(reopened.schema_version().unwrap(), 1);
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
        larkline_core::ports::durable::TurnRepository::get(&reopened, &TurnId::new("turn-1"))
            .await
            .unwrap()
            .unwrap();
    assert_eq!(stored_turn.status, TurnStatus::Running);
    assert_eq!(stored_turn.idempotency_key, "key-1");
    let stored_event =
        larkline_core::ports::durable::EventRepository::get(&reopened, &EventId::new("event-1"))
            .await
            .unwrap()
            .unwrap();
    assert_eq!(stored_event.envelope.sequence, 1);
    assert_eq!(stored_event.persisted_at, ts(2));
    assert_eq!(
        larkline_core::ports::durable::InteractionRepository::get(
            &reopened,
            &InteractionId::new("interaction-1")
        )
        .await
        .unwrap()
        .unwrap()
        .status,
        InteractionStatus::Pending
    );
    let stored_outbox = larkline_core::ports::durable::OutboxRepository::get(&reopened, "outbox-1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored_outbox.status, OutboxStatus::Pending);
    assert_eq!(stored_outbox.payload, json!({"card": "update"}));
}

#[tokio::test]
async fn turn_insert_is_idempotent_by_key_and_sequence_conditional() {
    use larkline_core::ports::durable::TurnRepository;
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
    use larkline_core::ports::durable::EventRepository;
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
    use larkline_core::ports::durable::EventRepository;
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
    use larkline_core::ports::durable::InteractionRepository;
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
    use larkline_core::ports::durable::OutboxRepository;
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

#[tokio::test]
async fn conversation_and_workspace_upserts_and_queries() {
    use larkline_core::ports::durable::{ConversationRepository, WorkspaceRecordRepository};
    let store = SqliteStore::open_in_memory().unwrap();
    let mut conv = conversation("conv-1", "oc_1", None);
    ConversationRepository::upsert(&store, &conv).await.unwrap();
    // Root chat uniqueness is normalized with COALESCE(thread_id, '').
    let mut duplicate = conversation("conv-2", "oc_1", None);
    assert!(
        ConversationRepository::upsert(&store, &duplicate)
            .await
            .is_err()
    );

    conv.owner_user_id = Some("ou_2".to_string());
    conv.updated_at = ts(5);
    ConversationRepository::upsert(&store, &conv).await.unwrap();
    let stored = ConversationRepository::get(&store, &conv.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.owner_user_id.as_deref(), Some("ou_2"));
    assert_eq!(stored.created_at, ts(0));

    // Threaded conversation is a distinct scope.
    duplicate.thread_id = Some("omt_1".to_string());
    duplicate.id = ConversationScopeId::new("conv-thread");
    ConversationRepository::upsert(&store, &duplicate)
        .await
        .unwrap();
    assert_eq!(
        ConversationRepository::list_by_profile(&store, &ProfileId::new("bot"))
            .await
            .unwrap()
            .len(),
        2
    );

    let ws = workspace("ws-1", "main", "/work");
    WorkspaceRecordRepository::upsert(&store, &ws)
        .await
        .unwrap();
    let stored = WorkspaceRecordRepository::get(&store, &ws.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.canonical_path, std::path::PathBuf::from("/work"));
    // Duplicate workspace name per profile is rejected.
    assert!(
        WorkspaceRecordRepository::upsert(&store, &workspace("ws-2", "main", "/other"))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn agent_session_find_resumable_prefers_latest() {
    use larkline_core::ports::durable::AgentSessionRepository;
    let store = SqliteStore::open_in_memory().unwrap();
    let mut older = agent_session("agent-old", AgentSessionStatus::Idle);
    older.native_session_id = Some("native-old".to_string());
    AgentSessionRepository::upsert(&store, &older)
        .await
        .unwrap();
    // Ensure distinct created_at ordering by inserting newer after a tiny wait.
    tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    let mut newer = agent_session("agent-new", AgentSessionStatus::Idle);
    newer.native_session_id = Some("native-new".to_string());
    AgentSessionRepository::upsert(&store, &newer)
        .await
        .unwrap();

    let resumable = AgentSessionRepository::find_resumable(
        &store,
        &SessionId::new("session-1"),
        &ProviderId::new("claude"),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(resumable.id, AgentSessionRecordId::new("agent-new"));

    // Non-resumable sessions are excluded.
    let mut not_resumable = agent_session("agent-not", AgentSessionStatus::Idle);
    not_resumable.provider_id = ProviderId::new("codex");
    not_resumable.resumability = Resumability::NotResumable;
    AgentSessionRepository::upsert(&store, &not_resumable)
        .await
        .unwrap();
    assert!(
        AgentSessionRepository::find_resumable(
            &store,
            &SessionId::new("session-1"),
            &ProviderId::new("codex")
        )
        .await
        .unwrap()
        .is_none()
    );
}

struct MapInspector {
    states: HashMap<TurnId, ProviderTurnState>,
}

#[async_trait]
impl ProviderTurnInspector for MapInspector {
    async fn inspect(
        &self,
        turn: &larkline_core::domain::durable::RecoverableTurn,
    ) -> ProviderTurnState {
        self.states
            .get(&turn.turn.id)
            .copied()
            .unwrap_or(ProviderTurnState::Unknown)
    }
}

struct FixedClock(i64);

impl larkline_kernel::ports::Clock for FixedClock {
    fn now_ms(&self) -> i64 {
        self.0
    }
}

#[tokio::test]
async fn recovery_manager_on_sqlite_never_replays_prompts() {
    use larkline_core::ports::durable::{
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

    // Interactions: expired keeps Expired; pending closed as Cancelled.
    assert_eq!(
        InteractionRepository::get(db, &InteractionId::new("i-expired"))
            .await
            .unwrap()
            .unwrap()
            .status,
        InteractionStatus::Expired
    );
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
async fn legacy_import_dry_run_validates_then_imports_without_touching_files() {
    use larkline_core::ports::durable::{
        AgentSessionRepository, ConversationRepository, WorkspaceRecordRepository,
    };
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let profile_dir = root.join("profiles").join("bot");
    fs::create_dir_all(&profile_dir).unwrap();

    let config_json = json!({
        "schemaVersion": 2,
        "activeProfile": "bot",
        "profiles": {
            "bot": {
                "agentKind": "claude",
                "accounts": {
                    "app": {
                        "id": "cli_test",
                        "secret": "super-secret-value"
                    }
                },
                "workspaces": {
                    "default": "/tmp/larkline-legacy-work"
                }
            }
        }
    });
    let sessions_json = json!({
        "oc_chat": {
            "sessionId": "native-123",
            "cwd": "/tmp/larkline-legacy-work",
            "agentId": "codex",
            "updatedAt": 1_700_000_000_000u64
        }
    });
    let workspaces_json = json!({
        "chats": { "oc_chat": { "cwd": "/tmp/larkline-legacy-work" } },
        "named": { "proj": "/tmp/larkline-legacy-project" }
    });

    let config_path = root.join("config.json");
    let sessions_path = profile_dir.join("sessions.json");
    let workspaces_path = profile_dir.join("workspaces.json");
    fs::write(
        &config_path,
        serde_json::to_vec_pretty(&config_json).unwrap(),
    )
    .unwrap();
    fs::write(
        &sessions_path,
        serde_json::to_vec_pretty(&sessions_json).unwrap(),
    )
    .unwrap();
    fs::write(
        &workspaces_path,
        serde_json::to_vec_pretty(&workspaces_json).unwrap(),
    )
    .unwrap();

    let before_sessions = fs::read(&sessions_path).unwrap();
    let before_workspaces = fs::read(&workspaces_path).unwrap();
    let before_config = fs::read(&config_path).unwrap();

    // Plan and validation work independently of the database.
    let plan = plan_legacy_import(root, "bot").unwrap();
    assert_eq!(plan.profile_id, "bot");
    assert_eq!(plan.sessions.len(), 1);
    assert_eq!(plan.conversations.len(), 1);
    assert_eq!(plan.agent_sessions.len(), 1);
    assert!(plan.workspaces.len() >= 2);
    let validation = validate_legacy_import(&plan);
    assert!(validation.is_ok(), "plan issues: {:?}", validation.issues);
    let plan_json = serde_json::to_string(&plan.profile_config).unwrap();
    assert!(!plan_json.contains("super-secret-value"));

    // Dry run leaves the SQLite database untouched.
    let store = SqliteStore::open_in_memory().unwrap();
    let dry = import_legacy_state(&store, root, "bot", true).unwrap();
    assert!(dry.dry_run);
    assert_eq!(dry.profiles_planned, 1);
    assert_eq!(dry.profiles_imported, 0);
    assert_eq!(dry.sessions_planned, 1);
    assert_eq!(dry.sessions_imported, 0);
    assert!(store.list_profile_configs().unwrap().is_empty());
    assert!(
        store
            .get_session_record(&SessionId::new("legacy-session:bot:oc_chat"))
            .unwrap()
            .is_none()
    );
    assert!(
        WorkspaceRecordRepository::list_by_profile(&store, &ProfileId::new("bot"))
            .await
            .unwrap()
            .is_empty()
    );

    // Real import writes normalized rows transactionally.
    let report = import_legacy_state(&store, root, "bot", false).unwrap();
    assert!(!report.dry_run);
    assert_eq!(report.profiles_imported, 1);
    assert_eq!(report.sessions_imported, 1);
    assert_eq!(report.conversations_imported, 1);
    assert_eq!(report.agent_sessions_imported, 1);
    assert_eq!(report.workspaces_imported, report.workspaces_planned);

    let stored_profile = store.get_profile_config("bot").unwrap().unwrap();
    let stored_json = serde_json::to_string(&stored_profile.config).unwrap();
    assert!(!stored_json.contains("super-secret-value"));
    assert!(!stored_json.contains("\"secrets\""));

    let session = store
        .get_session_record(&SessionId::new("legacy-session:bot:oc_chat"))
        .unwrap()
        .unwrap();
    assert_eq!(session.active_provider, ProviderId::new("codex"));
    assert_eq!(
        ConversationRepository::list_by_profile(&store, &ProfileId::new("bot"))
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        WorkspaceRecordRepository::list_by_profile(&store, &ProfileId::new("bot"))
            .await
            .unwrap()
            .len(),
        report.workspaces_planned
    );
    let agent_sessions = AgentSessionRepository::list_by_session(
        &store,
        &SessionId::new("legacy-session:bot:oc_chat"),
    )
    .await
    .unwrap();
    assert_eq!(agent_sessions.len(), 1);
    assert_eq!(
        agent_sessions[0].native_session_id.as_deref(),
        Some("native-123")
    );
    assert_eq!(agent_sessions[0].resumability, Resumability::Resumable);

    // Legacy files remain untouched and usable.
    assert_eq!(fs::read(&sessions_path).unwrap(), before_sessions);
    assert_eq!(fs::read(&workspaces_path).unwrap(), before_workspaces);
    assert_eq!(fs::read(&config_path).unwrap(), before_config);
    assert!(Path::new(&sessions_path).exists());
}

#[test]
fn legacy_import_validation_rejects_secret_fields() {
    let mut plan = super::legacy::LegacyImportPlan {
        profile_id: "bot".to_string(),
        profile_name: "bot".to_string(),
        profile_config: Some(json!({
            "accounts": { "app": { "secret": "literal-secret" } }
        })),
        ..Default::default()
    };
    let validation = validate_legacy_import(&plan);
    assert!(!validation.is_ok());

    // Reference object is allowed and not treated as a literal secret.
    plan.profile_config = Some(json!({
        "accounts": { "app": { "secret": { "source": "exec", "provider": "bridge", "id": "app-secret" } } }
    }));
    assert!(validate_legacy_import(&plan).is_ok());
}
