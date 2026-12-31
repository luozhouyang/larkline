use super::*;

// ---------------------------------------------------------------------------
// Conversations / workspaces / agent sessions / profiles / sessions
// ---------------------------------------------------------------------------

type ConversationRow = (
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    String,
    String,
);

fn parse_conversation(row: ConversationRow) -> Result<Conversation, RepositoryError> {
    let (id, profile_id, chat_id, thread_id, owner_user_id, created_at, updated_at) = row;
    Ok(Conversation {
        id: ConversationScopeId::new(id),
        profile_id: ProfileId::new(profile_id),
        chat_id,
        thread_id,
        owner_user_id,
        created_at: codec::parse_ts(&created_at)?,
        updated_at: codec::parse_ts(&updated_at)?,
    })
}

pub(crate) fn upsert_conversation(
    conn: &Connection,
    conversation: &Conversation,
) -> Result<(), RepositoryError> {
    conn.execute(
        "INSERT INTO conversations \
         (id, profile_id, chat_id, thread_id, owner_user_id, created_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
         ON CONFLICT(id) DO UPDATE SET \
            profile_id = excluded.profile_id, \
            chat_id = excluded.chat_id, \
            thread_id = excluded.thread_id, \
            owner_user_id = excluded.owner_user_id, \
            updated_at = excluded.updated_at",
        params![
            conversation.id.as_str(),
            conversation.profile_id.as_str(),
            conversation.chat_id,
            conversation.thread_id.as_deref(),
            conversation.owner_user_id.as_deref(),
            codec::fmt_ts(conversation.created_at),
            codec::fmt_ts(conversation.updated_at),
        ],
    )
    .map_err(repo_err)?;
    Ok(())
}

pub(crate) fn get_conversation(
    conn: &Connection,
    id: &ConversationScopeId,
) -> Result<Option<Conversation>, RepositoryError> {
    let row: Option<ConversationRow> = conn
        .query_row(
            "SELECT id, profile_id, chat_id, thread_id, owner_user_id, created_at, updated_at \
             FROM conversations WHERE id = ?1",
            params![id.as_str()],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            },
        )
        .optional()
        .map_err(repo_err)?;
    row.map(parse_conversation).transpose()
}

pub(crate) fn list_conversations_by_profile(
    conn: &Connection,
    profile_id: &ProfileId,
) -> Result<Vec<Conversation>, RepositoryError> {
    let mut stmt = conn
        .prepare(
            "SELECT id, profile_id, chat_id, thread_id, owner_user_id, created_at, updated_at \
             FROM conversations WHERE profile_id = ?1 ORDER BY created_at ASC, id ASC",
        )
        .map_err(repo_err)?;
    let rows = stmt
        .query_map(params![profile_id.as_str()], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
            ))
        })
        .map_err(repo_err)?
        .collect::<Result<Vec<ConversationRow>, _>>()
        .map_err(repo_err)?;
    rows.into_iter().map(parse_conversation).collect()
}

type WorkspaceRow = (String, String, String, String, String, String);

fn parse_workspace(row: WorkspaceRow) -> Result<Workspace, RepositoryError> {
    let (id, profile_id, name, canonical_path, created_at, updated_at) = row;
    Ok(Workspace {
        id: WorkspaceId::new(id),
        profile_id: ProfileId::new(profile_id),
        name,
        canonical_path: PathBuf::from(canonical_path),
        created_at: codec::parse_ts(&created_at)?,
        updated_at: codec::parse_ts(&updated_at)?,
    })
}

pub(crate) fn upsert_workspace(
    conn: &Connection,
    workspace: &Workspace,
) -> Result<(), RepositoryError> {
    conn.execute(
        "INSERT INTO workspaces \
         (id, profile_id, name, canonical_path, created_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
         ON CONFLICT(id) DO UPDATE SET \
            profile_id = excluded.profile_id, \
            name = excluded.name, \
            canonical_path = excluded.canonical_path, \
            updated_at = excluded.updated_at",
        params![
            workspace.id.as_str(),
            workspace.profile_id.as_str(),
            workspace.name,
            workspace.canonical_path.to_string_lossy(),
            codec::fmt_ts(workspace.created_at),
            codec::fmt_ts(workspace.updated_at),
        ],
    )
    .map_err(repo_err)?;
    Ok(())
}

pub(crate) fn get_workspace(
    conn: &Connection,
    id: &WorkspaceId,
) -> Result<Option<Workspace>, RepositoryError> {
    let row: Option<WorkspaceRow> = conn
        .query_row(
            "SELECT id, profile_id, name, canonical_path, created_at, updated_at \
             FROM workspaces WHERE id = ?1",
            params![id.as_str()],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .optional()
        .map_err(repo_err)?;
    row.map(parse_workspace).transpose()
}

pub(crate) fn list_workspaces_by_profile(
    conn: &Connection,
    profile_id: &ProfileId,
) -> Result<Vec<Workspace>, RepositoryError> {
    let mut stmt = conn
        .prepare(
            "SELECT id, profile_id, name, canonical_path, created_at, updated_at \
             FROM workspaces WHERE profile_id = ?1 ORDER BY name ASC, id ASC",
        )
        .map_err(repo_err)?;
    let rows = stmt
        .query_map(params![profile_id.as_str()], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        })
        .map_err(repo_err)?
        .collect::<Result<Vec<WorkspaceRow>, _>>()
        .map_err(repo_err)?;
    rows.into_iter().map(parse_workspace).collect()
}

type AgentSessionRow = (
    String,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    String,
    String,
    String,
    String,
);

const AGENT_SESSION_COLUMNS: &str = "id, session_id, provider_id, transport, native_session_id, \
    runtime_id, cwd_at_creation, resumability, status, metadata_json";

fn parse_agent_session(row: AgentSessionRow) -> Result<AgentSession, RepositoryError> {
    let (
        id,
        session_id,
        provider_id,
        transport,
        native_session_id,
        runtime_id,
        cwd_at_creation,
        resumability,
        status,
        metadata_json,
    ) = row;
    let metadata = if metadata_json.trim().is_empty() {
        Value::Object(Default::default())
    } else {
        serde_json::from_str(&metadata_json)
            .map_err(|err| RepositoryError::new(format!("decode agent session metadata: {err}")))?
    };
    Ok(AgentSession {
        id: AgentSessionRecordId::new(id),
        session_id: SessionId::new(session_id),
        provider_id: ProviderId::new(provider_id),
        transport: codec::parse_agent_transport(&transport)?,
        native_session_id,
        runtime_id: runtime_id.map(RuntimeId::new),
        cwd_at_creation: PathBuf::from(cwd_at_creation),
        resumability: codec::parse_resumability(&resumability)?,
        status: codec::parse_agent_session_status(&status)?,
        metadata,
    })
}

fn agent_session_row_from_query(row: &rusqlite::Row<'_>) -> rusqlite::Result<AgentSessionRow> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
        row.get(8)?,
        row.get(9)?,
    ))
}

pub(crate) fn upsert_agent_session(
    conn: &Connection,
    session: &AgentSession,
) -> Result<(), RepositoryError> {
    let metadata_json = serde_json::to_string(&session.metadata)
        .map_err(|err| RepositoryError::new(format!("encode agent session metadata: {err}")))?;
    let now = codec::fmt_ts(Utc::now());
    conn.execute(
        "INSERT INTO agent_sessions \
         (id, session_id, provider_id, transport, native_session_id, runtime_id, \
          cwd_at_creation, resumability, status, metadata_json, created_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?11) \
         ON CONFLICT(id) DO UPDATE SET \
            session_id = excluded.session_id, \
            provider_id = excluded.provider_id, \
            transport = excluded.transport, \
            native_session_id = excluded.native_session_id, \
            runtime_id = excluded.runtime_id, \
            cwd_at_creation = excluded.cwd_at_creation, \
            resumability = excluded.resumability, \
            status = excluded.status, \
            metadata_json = excluded.metadata_json, \
            updated_at = excluded.updated_at",
        params![
            session.id.as_str(),
            session.session_id.as_str(),
            session.provider_id.as_str(),
            codec::agent_transport_str(session.transport),
            session.native_session_id.as_deref(),
            session.runtime_id.as_ref().map(|id| id.as_str()),
            session.cwd_at_creation.to_string_lossy(),
            codec::resumability_str(session.resumability),
            codec::agent_session_status_str(session.status),
            metadata_json,
            now,
        ],
    )
    .map_err(repo_err)?;
    Ok(())
}

pub(crate) fn get_agent_session(
    conn: &Connection,
    id: &AgentSessionRecordId,
) -> Result<Option<AgentSession>, RepositoryError> {
    let row: Option<AgentSessionRow> = conn
        .query_row(
            &format!("SELECT {AGENT_SESSION_COLUMNS} FROM agent_sessions WHERE id = ?1"),
            params![id.as_str()],
            agent_session_row_from_query,
        )
        .optional()
        .map_err(repo_err)?;
    row.map(parse_agent_session).transpose()
}

pub(crate) fn list_agent_sessions_by_session(
    conn: &Connection,
    session_id: &SessionId,
) -> Result<Vec<AgentSession>, RepositoryError> {
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {AGENT_SESSION_COLUMNS} FROM agent_sessions \
             WHERE session_id = ?1 ORDER BY created_at ASC, id ASC"
        ))
        .map_err(repo_err)?;
    let rows = stmt
        .query_map(params![session_id.as_str()], agent_session_row_from_query)
        .map_err(repo_err)?
        .collect::<Result<Vec<AgentSessionRow>, _>>()
        .map_err(repo_err)?;
    rows.into_iter().map(parse_agent_session).collect()
}

pub(crate) fn find_resumable_agent_session(
    conn: &Connection,
    session_id: &SessionId,
    provider_id: &ProviderId,
) -> Result<Option<AgentSession>, RepositoryError> {
    let row: Option<AgentSessionRow> = conn
        .query_row(
            &format!(
                "SELECT {AGENT_SESSION_COLUMNS} FROM agent_sessions \
                 WHERE session_id = ?1 AND provider_id = ?2 AND resumability = 'resumable' \
                 ORDER BY updated_at DESC, created_at DESC, id DESC LIMIT 1"
            ),
            params![session_id.as_str(), provider_id.as_str()],
            agent_session_row_from_query,
        )
        .optional()
        .map_err(repo_err)?;
    row.map(parse_agent_session).transpose()
}

type ProfileRow = (String, String, String, String, String);

fn parse_profile(row: ProfileRow) -> Result<ProfileRecord, RepositoryError> {
    let (id, name, config_json, created_at, updated_at) = row;
    let config: Value = serde_json::from_str(&config_json)
        .map_err(|err| RepositoryError::new(format!("decode profile config: {err}")))?;
    Ok(ProfileRecord {
        id,
        name,
        config,
        created_at: codec::parse_ts(&created_at)?,
        updated_at: codec::parse_ts(&updated_at)?,
    })
}

pub(crate) fn upsert_profile(
    conn: &Connection,
    id: &str,
    name: &str,
    config: &Value,
) -> Result<(), RepositoryError> {
    let mut sanitized = config.clone();
    codec::scrub_secrets(&mut sanitized);
    let config_json = serde_json::to_string(&sanitized)
        .map_err(|err| RepositoryError::new(format!("encode profile config: {err}")))?;
    let now = codec::fmt_ts(Utc::now());
    conn.execute(
        "INSERT INTO profiles (id, name, config_json, created_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?4) \
         ON CONFLICT(id) DO UPDATE SET \
            name = excluded.name, \
            config_json = excluded.config_json, \
            updated_at = excluded.updated_at",
        params![id, name, config_json, now],
    )
    .map_err(repo_err)?;
    Ok(())
}

pub(crate) fn get_profile(
    conn: &Connection,
    id: &str,
) -> Result<Option<ProfileRecord>, RepositoryError> {
    let row: Option<ProfileRow> = conn
        .query_row(
            "SELECT id, name, config_json, created_at, updated_at FROM profiles WHERE id = ?1",
            params![id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .optional()
        .map_err(repo_err)?;
    row.map(parse_profile).transpose()
}

pub(crate) fn list_profiles(conn: &Connection) -> Result<Vec<ProfileRecord>, RepositoryError> {
    let mut stmt = conn
        .prepare(
            "SELECT id, name, config_json, created_at, updated_at FROM profiles ORDER BY id ASC",
        )
        .map_err(repo_err)?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })
        .map_err(repo_err)?
        .collect::<Result<Vec<ProfileRow>, _>>()
        .map_err(repo_err)?;
    rows.into_iter().map(parse_profile).collect()
}

type SessionRow = (String, String, String, String, String, String, String);

fn parse_session(row: SessionRow) -> Result<Session, RepositoryError> {
    let (id, conversation_id, workspace_id, active_provider_id, status, created_at, updated_at) =
        row;
    Ok(Session {
        id: SessionId::new(id),
        conversation_id: ConversationScopeId::new(conversation_id),
        workspace_id: WorkspaceId::new(workspace_id),
        active_provider: ProviderId::new(active_provider_id),
        status: codec::parse_session_status(&status)?,
        created_at: codec::parse_ts(&created_at)?,
        updated_at: codec::parse_ts(&updated_at)?,
    })
}

pub(crate) fn upsert_session(conn: &Connection, session: &Session) -> Result<(), RepositoryError> {
    conn.execute(
        "INSERT INTO sessions \
         (id, conversation_id, workspace_id, active_provider_id, status, created_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
         ON CONFLICT(id) DO UPDATE SET \
            conversation_id = excluded.conversation_id, \
            workspace_id = excluded.workspace_id, \
            active_provider_id = excluded.active_provider_id, \
            status = excluded.status, \
            updated_at = excluded.updated_at",
        params![
            session.id.as_str(),
            session.conversation_id.as_str(),
            session.workspace_id.as_str(),
            session.active_provider.as_str(),
            codec::session_status_str(session.status),
            codec::fmt_ts(session.created_at),
            codec::fmt_ts(session.updated_at),
        ],
    )
    .map_err(repo_err)?;
    Ok(())
}

pub(crate) fn get_session(
    conn: &Connection,
    id: &SessionId,
) -> Result<Option<Session>, RepositoryError> {
    let row: Option<SessionRow> = conn
        .query_row(
            "SELECT id, conversation_id, workspace_id, active_provider_id, status, created_at, updated_at \
             FROM sessions WHERE id = ?1",
            params![id.as_str()],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            },
        )
        .optional()
        .map_err(repo_err)?;
    row.map(parse_session).transpose()
}

#[async_trait]
impl ConversationRepository for SqliteStore {
    async fn upsert(&self, conversation: &Conversation) -> Result<(), RepositoryError> {
        let conversation = conversation.clone();
        self.run_blocking(move |conn| upsert_conversation(conn, &conversation))
            .await
    }

    async fn get(&self, id: &ConversationScopeId) -> Result<Option<Conversation>, RepositoryError> {
        let id = id.clone();
        self.run_blocking(move |conn| get_conversation(conn, &id))
            .await
    }

    async fn list_by_profile(
        &self,
        profile_id: &ProfileId,
    ) -> Result<Vec<Conversation>, RepositoryError> {
        let profile_id = profile_id.clone();
        self.run_blocking(move |conn| list_conversations_by_profile(conn, &profile_id))
            .await
    }
}

#[async_trait]
impl AgentSessionRepository for SqliteStore {
    async fn upsert(&self, session: &AgentSession) -> Result<(), RepositoryError> {
        let session = session.clone();
        self.run_blocking(move |conn| upsert_agent_session(conn, &session))
            .await
    }

    async fn get(
        &self,
        id: &AgentSessionRecordId,
    ) -> Result<Option<AgentSession>, RepositoryError> {
        let id = id.clone();
        self.run_blocking(move |conn| get_agent_session(conn, &id))
            .await
    }

    async fn list_by_session(
        &self,
        session_id: &SessionId,
    ) -> Result<Vec<AgentSession>, RepositoryError> {
        let session_id = session_id.clone();
        self.run_blocking(move |conn| list_agent_sessions_by_session(conn, &session_id))
            .await
    }

    async fn find_resumable(
        &self,
        session_id: &SessionId,
        provider_id: &ProviderId,
    ) -> Result<Option<AgentSession>, RepositoryError> {
        let session_id = session_id.clone();
        let provider_id = *provider_id;
        self.run_blocking(move |conn| find_resumable_agent_session(conn, &session_id, &provider_id))
            .await
    }
}

#[async_trait]
impl larkline_contract::ports::durable::InboundMessageRepository for SqliteStore {
    async fn mark_seen(
        &self,
        message_id: &str,
        scope: &str,
        received_at: DateTime<Utc>,
    ) -> Result<bool, RepositoryError> {
        let message_id = message_id.to_string();
        let scope = scope.to_string();
        self.run_blocking(move |conn| {
            let inserted = conn
                .execute(
                    "INSERT OR IGNORE INTO inbound_messages(message_id, scope, received_at) \
                     VALUES (?1, ?2, ?3)",
                    rusqlite::params![message_id, scope, codec::fmt_ts(received_at)],
                )
                .map_err(|error| RepositoryError::new(error.to_string()))?;
            Ok(inserted > 0)
        })
        .await
    }
}

#[async_trait]
impl WorkspaceRecordRepository for SqliteStore {
    async fn upsert(&self, workspace: &Workspace) -> Result<(), RepositoryError> {
        let workspace = workspace.clone();
        self.run_blocking(move |conn| upsert_workspace(conn, &workspace))
            .await
    }

    async fn get(&self, id: &WorkspaceId) -> Result<Option<Workspace>, RepositoryError> {
        let id = id.clone();
        self.run_blocking(move |conn| get_workspace(conn, &id))
            .await
    }

    async fn list_by_profile(
        &self,
        profile_id: &ProfileId,
    ) -> Result<Vec<Workspace>, RepositoryError> {
        let profile_id = profile_id.clone();
        self.run_blocking(move |conn| list_workspaces_by_profile(conn, &profile_id))
            .await
    }
}

impl SqliteStore {
    /// Upsert a profile row, stripping literal secrets from `config_json`.
    pub fn upsert_profile_config(
        &self,
        id: &str,
        name: &str,
        config: &Value,
    ) -> Result<(), RepositoryError> {
        let conn = self.lock_conn();
        upsert_profile(&conn, id, name, config)
    }

    pub fn get_profile_config(&self, id: &str) -> Result<Option<ProfileRecord>, RepositoryError> {
        let conn = self.lock_conn();
        get_profile(&conn, id)
    }

    pub fn list_profile_configs(&self) -> Result<Vec<ProfileRecord>, RepositoryError> {
        let conn = self.lock_conn();
        list_profiles(&conn)
    }

    pub fn upsert_session_record(&self, session: &Session) -> Result<(), RepositoryError> {
        let conn = self.lock_conn();
        upsert_session(&conn, session)
    }

    pub fn get_session_record(&self, id: &SessionId) -> Result<Option<Session>, RepositoryError> {
        let conn = self.lock_conn();
        get_session(&conn, id)
    }
}
