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
use larkline_core::domain::durable::{OUTBOX_SENDING_TIMEOUT_SECS, OutboxEntry, OutboxStatus};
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
    assert_eq!(validation.version, SqliteStore::current_schema_version());
    assert!(validation.missing_tables.is_empty());

    // Running migrations again is a no-op.
    store.migrate().unwrap();
    assert_eq!(
        store.schema_version().unwrap(),
        SqliteStore::current_schema_version()
    );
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
    assert_eq!(
        reopened.schema_version().unwrap(),
        SqliteStore::current_schema_version()
    );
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
async fn legacy_import_dry_run_validates_then_imports_without_touching_files() {
    use larkline_core::ports::durable::{
        AgentSessionRepository, ConversationRepository, WorkspaceRecordRepository,
    };
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let profile_dir = root.join("profiles").join("bot");
    fs::create_dir_all(&profile_dir).unwrap();
    let work_dir = root.join("work");
    let project_dir = root.join("project");
    fs::create_dir_all(&work_dir).unwrap();
    fs::create_dir_all(&project_dir).unwrap();
    let work_dir = fs::canonicalize(&work_dir).unwrap();
    let project_dir = fs::canonicalize(&project_dir).unwrap();
    let work_path = work_dir.to_string_lossy().to_string();
    let project_path = project_dir.to_string_lossy().to_string();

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
                    "default": work_path
                }
            }
        }
    });
    let sessions_json = json!({
        "oc_chat": {
            "sessionId": "native-123",
            "cwd": work_path,
            "agentId": "codex",
            "updatedAt": 1_700_000_000_000u64
        }
    });
    let workspaces_json = json!({
        "chats": { "oc_chat": { "cwd": work_path } },
        "named": { "proj": project_path }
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

    // Extended denylist: api_key/password/cookie etc. and SecretRef extra
    // fields are rejected.
    for config in [
        json!({"accounts": { "app": { "api_key": "literal" } }}),
        json!({"password": "literal"}),
        json!({"headers": {"Cookie": "session=abc"}}),
        json!({"app": "Authorization: Bearer leaked-token"}),
        json!({"accounts": { "app": { "secret": {
            "source": "exec", "provider": "bridge", "id": "s", "leak": "x"
        } } }}),
    ] {
        plan.profile_config = Some(config);
        assert!(!validate_legacy_import(&plan).is_ok());
    }
}

#[tokio::test]
async fn outbox_stale_sending_is_reclaimed_and_concurrent_claim_single_winner() {
    use larkline_core::ports::durable::OutboxRepository;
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
    use larkline_core::ports::durable::{EventRepository, OutboxRepository};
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
}

#[test]
fn profile_config_scrub_redacts_extended_denylist_and_trims_secret_refs() {
    let store = SqliteStore::open_in_memory().unwrap();
    store
        .upsert_profile_config(
            "bot",
            "bot",
            &json!({
                "agentKind": "claude",
                "accounts": {
                    "app": {
                        "id": "cli_test",
                        "secret": {
                            "source": "exec",
                            "provider": "bridge",
                            "id": "app-secret",
                            "extra": "leak-field",
                            "value": "literal-value"
                        }
                    }
                },
                "headers": {
                    "Authorization": "Bearer header-secret",
                    "X-Api-Key": "header-key",
                    "Cookie": "session=cookie-secret"
                },
                "password": "profile-password",
                "note": "api_key=inline-secret user=alice"
            }),
        )
        .unwrap();
    let stored = store.get_profile_config("bot").unwrap().unwrap();
    let serialized = serde_json::to_string(&stored.config).unwrap();
    for secret in [
        "header-secret",
        "header-key",
        "cookie-secret",
        "profile-password",
        "inline-secret",
        "leak-field",
        "literal-value",
    ] {
        assert!(!serialized.contains(secret), "{serialized}");
    }
    assert_eq!(stored.config["agentKind"], json!("claude"));
    assert_eq!(
        stored.config["accounts"]["app"]["secret"],
        json!({"source": "exec", "provider": "bridge", "id": "app-secret"})
    );
    assert!(serialized.contains("alice"), "{serialized}");
}

#[tokio::test]
async fn durable_runtime_bridge_writes_live_turn_and_unified_events() {
    use larkline_core::application::durable_runtime::{BeginRun, DurableRuntime};
    use larkline_core::ports::durable::{
        AgentSessionRepository, EventRepository, InboundMessageRepository, InteractionRepository,
        OutboxRepository, TurnRepository,
    };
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

#[tokio::test]
async fn inbound_message_mark_seen_is_idempotent() {
    use chrono::Utc;
    use larkline_core::ports::durable::InboundMessageRepository;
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
    use larkline_core::ports::durable::{InteractionRepository, OutboxRepository, TurnRepository};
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
async fn events_list_by_session_orders_by_occurred_at_across_agent_sessions() {
    use larkline_core::ports::durable::EventRepository;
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
async fn legacy_import_skips_unresolved_paths_and_resolves_symlinks() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let profile_dir = root.join("profiles").join("bot");
    fs::create_dir_all(&profile_dir).unwrap();
    let real_dir = root.join("real");
    fs::create_dir_all(&real_dir).unwrap();
    let real_dir = fs::canonicalize(&real_dir).unwrap();
    let link_dir = root.join("link");
    std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();
    let unresolved = root.join("does-not-exist");

    let config_json = json!({
        "schemaVersion": 2,
        "activeProfile": "bot",
        "profiles": {
            "bot": {
                "agentKind": "claude",
                "workspaces": { "default": real_dir.to_string_lossy() }
            }
        }
    });
    let workspaces_json = json!({
        "named": {
            "linked": link_dir.to_string_lossy(),
            "missing": unresolved.to_string_lossy()
        }
    });
    fs::write(
        root.join("config.json"),
        serde_json::to_vec_pretty(&config_json).unwrap(),
    )
    .unwrap();
    fs::write(
        profile_dir.join("workspaces.json"),
        serde_json::to_vec_pretty(&workspaces_json).unwrap(),
    )
    .unwrap();
    // Empty sessions file is valid legacy state.
    fs::write(profile_dir.join("sessions.json"), "{}").unwrap();

    let plan = plan_legacy_import(root, "bot").unwrap();
    assert!(
        plan.warnings
            .iter()
            .any(|warning| warning.contains("missing") && warning.contains("skipped")),
        "warnings: {:?}",
        plan.warnings
    );
    let validation = validate_legacy_import(&plan);
    assert!(validation.is_ok(), "issues: {:?}", validation.issues);
    assert!(
        plan.workspaces
            .iter()
            .all(|workspace| workspace.canonical_path == real_dir
                && workspace.canonical_path.is_dir()
                && workspace.canonical_path != link_dir)
    );
    assert_eq!(plan.workspaces.len(), 1);

    // Raw/relative/non-canonical paths in a plan are rejected by validation.
    let mut bad = super::legacy::LegacyImportPlan {
        profile_id: "bot".to_string(),
        profile_name: "bot".to_string(),
        workspaces: vec![Workspace {
            id: WorkspaceId::new("workspace:bad"),
            profile_id: ProfileId::new("bot"),
            name: "bad".to_string(),
            canonical_path: root.join("real").join("..").join("real"),
            created_at: ts(0),
            updated_at: ts(0),
        }],
        ..Default::default()
    };
    assert!(!validate_legacy_import(&bad).is_ok());
    bad.workspaces[0].canonical_path = Path::new("relative/path").to_path_buf();
    assert!(!validate_legacy_import(&bad).is_ok());
}

#[tokio::test]
async fn outbox_dead_letters_list_requeue_and_purge() {
    use larkline_core::ports::durable::OutboxRepository;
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
    use larkline_core::ports::durable::{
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
    use larkline_core::ports::durable::{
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
    use larkline_core::ports::durable::{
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
async fn cleanup_prunes_expired_sessions_and_settled_outbox_with_audit_choice() {
    use larkline_core::ports::durable::{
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
        &larkline_core::domain::durable::TurnOrigin {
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
        .cleanup_before(Some(cutoff), Some(cutoff), None, true, true)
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
        .cleanup_before(Some(cutoff), Some(cutoff), None, false, false)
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
        .cleanup_before(Some(cutoff), None, None, true, false)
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
    use larkline_core::ports::durable::{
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
        .cleanup_before(Some(cutoff), None, Some(cutoff), true, true)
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
        .cleanup_before(Some(cutoff), None, Some(cutoff), true, false)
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
async fn recovery_blocks_replay_when_terminal_event_written_before_finalization() {
    use larkline_core::application::recovery::{RecoveryManager, UnknownProviderInspector};
    use larkline_core::ports::durable::{
        AgentSessionRepository, EventRepository, InteractionRepository, OutboxRepository,
        TurnRepository,
    };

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
        Arc::new(larkline_kernel::ports::SystemClock),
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
async fn unknown_turns_can_be_listed_shown_and_conditionally_resolved() {
    use larkline_core::ports::durable::TurnRepository;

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
async fn cleanup_retains_session_parents_and_removes_orphans_only_when_deleting_audit() {
    use larkline_core::ports::durable::{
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
        .cleanup_before(Some(cutoff), None, None, false, false)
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
        .cleanup_before(Some(cutoff), None, None, true, false)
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

#[tokio::test]
async fn unknown_turn_reconciliation_audits_syncs_session_and_guards_completed() {
    use larkline_core::ports::durable::{AgentSessionRepository, OutboxRepository, TurnRepository};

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

struct ReconstructFinalReply;

#[async_trait]
impl larkline_core::application::recovery::RecoveryFinalReplyReconstructor
    for ReconstructFinalReply
{
    async fn reconstruct(
        &self,
        turn: &larkline_core::domain::RecoverableTurn,
        _events: &[larkline_core::domain::StoredEvent],
        terminal: &larkline_core::application::recovery::PersistedTerminalEvent,
    ) -> Option<larkline_core::domain::OutboxEntry> {
        if !matches!(
            terminal,
            larkline_core::application::recovery::PersistedTerminalEvent::Completed
        ) {
            return None;
        }
        Some(larkline_core::domain::OutboxEntry {
            id: format!("outbox-final-{}", turn.turn.id.as_str()),
            profile_id: ProfileId::new("test"),
            conversation_id: None,
            aggregate_id: format!("{}:final", turn.turn.id.as_str()),
            aggregate_version: 1,
            destination: "chat-reconstruct".to_string(),
            payload: json!({"kind": "text", "text": "reconstructed reply"}),
            status: OutboxStatus::Pending,
            attempts: 0,
            next_attempt_at: None,
            last_error: None,
            created_at: Utc::now(),
            sent_at: None,
        })
    }
}

#[tokio::test]
async fn recovery_reconstructs_completed_terminal_crash_window_atomically() {
    use larkline_core::application::recovery::{
        PersistedTerminalEvent, RecoveryFinalReplyReconstructor, RecoveryManager,
        UnknownProviderInspector,
    };
    use larkline_core::ports::durable::{
        AgentSessionRepository, DurableTransactionPort, EventRepository, InteractionRepository,
        OutboxRepository, TurnRepository,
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
        Arc::new(larkline_kernel::ports::SystemClock),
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
    use larkline_core::application::recovery::{RecoveryManager, UnknownProviderInspector};
    use larkline_core::ports::durable::{
        AgentSessionRepository, EventRepository, InteractionRepository, OutboxRepository,
        TurnRepository,
    };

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
        Arc::new(larkline_kernel::ports::SystemClock),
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
    use larkline_core::application::recovery::{
        DefaultFinalReplyReconstructor, RecoveryManager, UnknownProviderInspector,
    };
    use larkline_core::domain::durable::TurnOrigin;
    use larkline_core::ports::durable::{
        AgentSessionRepository, EventRepository, InteractionRepository, OutboxRepository,
        TurnRepository,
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
        Arc::new(larkline_kernel::ports::SystemClock),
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

#[tokio::test]
async fn verify_integrity_reports_schema_quick_check_and_orphans() {
    use larkline_core::ports::durable::DurableMaintenancePort;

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
async fn recovery_prefers_persisted_snapshot_for_card_and_records_structured_reason() {
    use larkline_core::application::recovery::{
        DefaultFinalReplyReconstructor, RecoveryManager, UnknownProviderInspector,
    };
    use larkline_core::domain::durable::{TurnOrigin, UnknownTurnReason};
    use larkline_core::ports::durable::{
        AgentSessionRepository, EventRepository, OutboxRepository, TurnRepository,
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
        "card": {"header": {"title": "Recovered card"}}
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
        Arc::new(larkline_kernel::ports::SystemClock),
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
async fn maintenance_lease_blocks_concurrent_owner_and_records_result() {
    use larkline_core::ports::durable::AgentSessionRepository;
    use larkline_core::ports::durable::DurableMaintenancePort;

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
    assert_eq!(preview.orphan_rows_removed, 2);
    assert!(!preview.analyze_done);
    let applied = store.repair_integrity_sync(false).unwrap();
    assert_eq!(applied.orphan_rows_removed, 2);
    assert!(applied.analyze_done);
    assert!(store.verify_integrity_sync().unwrap().is_ok());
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
async fn interaction_history_filters_by_status_since_and_offset() {
    use larkline_core::ports::durable::InteractionRepository;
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
async fn cleanup_prunes_old_outbox_operations_and_verify_detects_operation_orphans() {
    use larkline_core::ports::durable::{DurableMaintenancePort, OutboxRepository};

    let store = SqliteStore::open_in_memory().unwrap();
    OutboxRepository::enqueue(
        &store,
        &OutboxEntry {
            id: "out-live".into(),
            profile_id: ProfileId::new("claude"),
            conversation_id: None,
            aggregate_id: "agg-live".into(),
            aggregate_version: 1,
            destination: "feishu:chat".into(),
            payload: json!({"kind": "text", "text": "live"}),
            status: OutboxStatus::Pending,
            attempts: 0,
            next_attempt_at: None,
            last_error: None,
            created_at: Utc::now(),
            sent_at: None,
        },
    )
    .await
    .unwrap();
    let old = Utc::now() - Duration::days(3);
    let recent = Utc::now();
    {
        let conn = store.lock_conn();
        for (action, created_at) in [("old", old), ("recent", recent)] {
            conn.execute(
                "INSERT INTO outbox_operations (outbox_id, action, operator, reason, created_at) \
                 VALUES ('out-live', ?1, 'op', 'reason', ?2)",
                rusqlite::params![action, super::codec::fmt_ts(created_at)],
            )
            .unwrap();
        }
    }
    let cutoff = Utc::now() - Duration::days(1);
    let preview = store
        .cleanup_before(None, Some(cutoff), None, false, true)
        .await
        .unwrap();
    assert_eq!(preview.outbox_operations, 1);
    let cleaned = store
        .cleanup_before(None, Some(cutoff), None, false, false)
        .await
        .unwrap();
    assert_eq!(cleaned.outbox_operations, 1);
    let remaining: i64 = store
        .lock_conn()
        .query_row("SELECT COUNT(*) FROM outbox_operations", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(remaining, 1);

    {
        let conn = store.lock_conn();
        conn.execute(
            "INSERT INTO outbox_operations (outbox_id, action, operator, reason, created_at) \
             VALUES ('missing-outbox', 'retry', 'op', 'reason', ?1)",
            [super::codec::fmt_ts(recent)],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO interaction_operations \
             (interaction_id, action, operator, reason, old_status, new_status, created_at) \
             VALUES ('missing-interaction', 'cancel', 'op', 'reason', 'pending', 'cancelled', ?1)",
            [super::codec::fmt_ts(recent)],
        )
        .unwrap();
    }
    let dirty = store.verify_integrity().await.unwrap();
    assert!(!dirty.is_ok());
    assert_eq!(dirty.orphan_outbox_operations, 1);
    assert_eq!(dirty.orphan_interaction_operations, 1);
    let repaired = store.repair_integrity_sync(false).unwrap();
    assert_eq!(repaired.orphan_rows_removed, 2);
    let after = store.verify_integrity().await.unwrap();
    assert!(after.is_ok(), "{after:?}");
}

#[tokio::test]
async fn verify_detects_missing_indexes_and_repair_restores_them() {
    use larkline_core::ports::durable::DurableMaintenancePort;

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
    use larkline_core::ports::durable::DurableMaintenancePort;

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
async fn recovery_rejects_corrupt_snapshot_and_accepts_valid_card_update_snapshot() {
    use larkline_core::application::recovery::{
        DefaultFinalReplyReconstructor, UnknownProviderInspector,
    };
    use larkline_core::domain::durable::{TurnOrigin, UnknownTurnReason};
    use larkline_core::ports::durable::{
        AgentSessionRepository, EventRepository, OutboxRepository, TurnRepository,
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
            "card": {"header": {"title": "Recovered update"}}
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
        Arc::new(larkline_kernel::ports::SystemClock),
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
