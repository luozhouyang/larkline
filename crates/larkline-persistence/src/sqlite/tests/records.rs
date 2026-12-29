use super::*;

#[tokio::test]
async fn conversation_and_workspace_upserts_and_queries() {
    use larkline_contract::ports::durable::{ConversationRepository, WorkspaceRecordRepository};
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
    use larkline_contract::ports::durable::AgentSessionRepository;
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
