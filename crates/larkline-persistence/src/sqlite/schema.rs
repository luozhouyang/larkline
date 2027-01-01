//! SQLite schema migrations for durable runtime state.
//!
//! Migrations are append-only and recorded in `schema_migrations`. Each
//! migration runs in its own transaction so a failed upgrade leaves the
//! database at the previous version instead of a half-applied schema.
//!
//! Current target schema matches plan section 15.2.

use chrono::Utc;
use rusqlite::{Connection, TransactionBehavior, params};

use super::codec::fmt_ts;

pub const CURRENT_SCHEMA_VERSION: i64 = 10;

pub const REQUIRED_TABLES: [&str; 21] = [
    "schema_migrations",
    "profiles",
    "conversations",
    "workspaces",
    "sessions",
    "agent_sessions",
    "turns",
    "messages",
    "events",
    "pending_interactions",
    "outbox",
    "inbound_messages",
    "turn_reconciliations",
    "turn_origins",
    "turn_final_replies",
    "turn_card_bindings",
    "maintenance_state",
    "outbox_operations",
    "interaction_operations",
    "chat_task_groups",
    "chat_task_states",
];

/// Indexes created by migrations. They are checked separately from tables so
/// accidental drops or partial manual schema edits are detectable and
/// repairable without rerunning table migrations.
pub const REQUIRED_INDEXES: [&str; 15] = [
    "idx_conversations_scope_unique",
    "idx_agent_sessions_session",
    "idx_turns_status",
    "idx_messages_session",
    "idx_events_turn",
    "idx_events_session",
    "idx_events_persisted_at",
    "idx_interactions_pending",
    "idx_outbox_pending",
    "idx_inbound_messages_received",
    "idx_turn_reconciliations_turn",
    "idx_outbox_operations_outbox",
    "idx_interaction_operations_interaction",
    "idx_chat_task_groups_scope",
    "idx_chat_task_states_group",
];

const REQUIRED_INDEX_DDL: [(&str, &str); 15] = [
    (
        "idx_conversations_scope_unique",
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_conversations_scope_unique \
         ON conversations(profile_id, chat_id, COALESCE(thread_id, ''))",
    ),
    (
        "idx_agent_sessions_session",
        "CREATE INDEX IF NOT EXISTS idx_agent_sessions_session \
         ON agent_sessions(session_id, created_at)",
    ),
    (
        "idx_turns_status",
        "CREATE INDEX IF NOT EXISTS idx_turns_status \
         ON turns(status, created_at)",
    ),
    (
        "idx_messages_session",
        "CREATE INDEX IF NOT EXISTS idx_messages_session \
         ON messages(session_id, created_at)",
    ),
    (
        "idx_events_turn",
        "CREATE INDEX IF NOT EXISTS idx_events_turn \
         ON events(turn_id, sequence)",
    ),
    (
        "idx_events_session",
        "CREATE INDEX IF NOT EXISTS idx_events_session \
         ON events(session_id, sequence)",
    ),
    (
        "idx_events_persisted_at",
        "CREATE INDEX IF NOT EXISTS idx_events_persisted_at \
         ON events(persisted_at)",
    ),
    (
        "idx_interactions_pending",
        "CREATE INDEX IF NOT EXISTS idx_interactions_pending \
         ON pending_interactions(status, expires_at)",
    ),
    (
        "idx_outbox_pending",
        "CREATE INDEX IF NOT EXISTS idx_outbox_pending \
         ON outbox(status, next_attempt_at, created_at)",
    ),
    (
        "idx_inbound_messages_received",
        "CREATE INDEX IF NOT EXISTS idx_inbound_messages_received \
         ON inbound_messages(received_at)",
    ),
    (
        "idx_turn_reconciliations_turn",
        "CREATE INDEX IF NOT EXISTS idx_turn_reconciliations_turn \
         ON turn_reconciliations(turn_id, created_at)",
    ),
    (
        "idx_outbox_operations_outbox",
        "CREATE INDEX IF NOT EXISTS idx_outbox_operations_outbox \
         ON outbox_operations(outbox_id, created_at)",
    ),
    (
        "idx_interaction_operations_interaction",
        "CREATE INDEX IF NOT EXISTS idx_interaction_operations_interaction \
         ON interaction_operations(interaction_id, created_at)",
    ),
    (
        "idx_chat_task_groups_scope",
        "CREATE INDEX IF NOT EXISTS idx_chat_task_groups_scope \
         ON chat_task_groups(scope)",
    ),
    (
        "idx_chat_task_states_group",
        "CREATE INDEX IF NOT EXISTS idx_chat_task_states_group \
         ON chat_task_states(group_id, task_id)",
    ),
];

struct Migration {
    version: i64,
    description: &'static str,
    sql: &'static str,
}

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        description: "initial durable runtime schema",
        sql: V1_SCHEMA,
    },
    Migration {
        version: 2,
        description: "inbound message idempotency table",
        sql: V2_INBOUND_MESSAGES,
    },
    Migration {
        version: 3,
        description: "turn reconciliation audit table",
        sql: V3_TURN_RECONCILIATIONS,
    },
    Migration {
        version: 4,
        description: "turn origin metadata for final reply reconstruction",
        sql: V4_TURN_ORIGINS,
    },
    Migration {
        version: 5,
        description: "structured unknown reasons and final reply snapshots",
        sql: V5_REASON_AND_SNAPSHOT,
    },
    Migration {
        version: 6,
        description: "interaction operator audit",
        sql: V6_INTERACTION_OPERATIONS,
    },
    Migration {
        version: 7,
        description: "maintenance task duration",
        sql: V7_MAINTENANCE_DURATION,
    },
    Migration {
        version: 8,
        description: "chat task group persistence",
        sql: V8_CHAT_TASKS,
    },
    Migration {
        version: 9,
        description: "index events by persisted_at for retention pruning",
        sql: V9_EVENTS_PERSISTED_INDEX,
    },
    Migration {
        version: 10,
        description: "persist live turn card deck bindings for crash recovery",
        sql: V10_TURN_CARD_BINDINGS,
    },
];

const V10_TURN_CARD_BINDINGS: &str = r#"
CREATE TABLE IF NOT EXISTS turn_card_bindings (
    turn_id TEXT PRIMARY KEY,
    binding_json TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
"#;

const V9_EVENTS_PERSISTED_INDEX: &str = r#"
CREATE INDEX IF NOT EXISTS idx_events_persisted_at
ON events(persisted_at);
"#;

const V8_CHAT_TASKS: &str = r#"
CREATE TABLE IF NOT EXISTS chat_task_groups (
    id TEXT PRIMARY KEY,
    scope TEXT NOT NULL,
    group_json TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_chat_task_groups_scope
ON chat_task_groups(scope);

CREATE TABLE IF NOT EXISTS chat_task_states (
    task_id TEXT PRIMARY KEY,
    group_id TEXT NOT NULL,
    state_json TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_chat_task_states_group
ON chat_task_states(group_id, task_id);
"#;

const V2_INBOUND_MESSAGES: &str = r#"
CREATE TABLE IF NOT EXISTS inbound_messages (
    message_id TEXT PRIMARY KEY,
    scope TEXT NOT NULL,
    received_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_inbound_messages_received
ON inbound_messages(received_at);
"#;

const V3_TURN_RECONCILIATIONS: &str = r#"
CREATE TABLE IF NOT EXISTS turn_reconciliations (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    turn_id TEXT NOT NULL,
    old_status TEXT NOT NULL,
    new_status TEXT NOT NULL,
    operator TEXT NOT NULL,
    reason TEXT NOT NULL,
    created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_turn_reconciliations_turn
ON turn_reconciliations(turn_id, created_at);
"#;

const V4_TURN_ORIGINS: &str = r#"
CREATE TABLE IF NOT EXISTS turn_origins (
    turn_id TEXT PRIMARY KEY,
    profile_id TEXT NOT NULL,
    scope TEXT NOT NULL,
    chat_id TEXT NOT NULL,
    source_message_id TEXT NOT NULL,
    reply_mode TEXT NOT NULL,
    created_at TEXT NOT NULL
);
"#;

const V5_REASON_AND_SNAPSHOT: &str = r#"
ALTER TABLE turns ADD COLUMN unknown_reason TEXT;

CREATE TABLE IF NOT EXISTS turn_final_replies (
    turn_id TEXT PRIMARY KEY,
    payload_json TEXT NOT NULL,
    created_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS maintenance_state (
    id TEXT PRIMARY KEY,
    lease_owner TEXT,
    lease_until TEXT,
    last_run_at TEXT,
    last_success INTEGER,
    last_summary TEXT,
    updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS outbox_operations (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    outbox_id TEXT NOT NULL,
    action TEXT NOT NULL,
    operator TEXT NOT NULL,
    reason TEXT NOT NULL,
    created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_outbox_operations_outbox
ON outbox_operations(outbox_id, created_at);
"#;

const V6_INTERACTION_OPERATIONS: &str = r#"
CREATE TABLE IF NOT EXISTS interaction_operations (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    interaction_id TEXT NOT NULL,
    action TEXT NOT NULL,
    operator TEXT NOT NULL,
    reason TEXT NOT NULL,
    old_status TEXT,
    new_status TEXT,
    created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_interaction_operations_interaction
ON interaction_operations(interaction_id, created_at);
"#;

const V7_MAINTENANCE_DURATION: &str = r#"
ALTER TABLE maintenance_state ADD COLUMN last_duration_ms INTEGER;
"#;

const V1_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS profiles (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    config_json TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS conversations (
    id TEXT PRIMARY KEY,
    profile_id TEXT NOT NULL,
    chat_id TEXT NOT NULL,
    thread_id TEXT,
    owner_user_id TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    UNIQUE(profile_id, chat_id, thread_id)
);

-- SQLite treats NULLs as distinct in UNIQUE(profile_id, chat_id, thread_id).
-- Normalize NULL thread_id to '' for a root chat so it can only exist once.
CREATE UNIQUE INDEX IF NOT EXISTS idx_conversations_scope_unique
ON conversations(profile_id, chat_id, COALESCE(thread_id, ''));

CREATE TABLE IF NOT EXISTS workspaces (
    id TEXT PRIMARY KEY,
    profile_id TEXT NOT NULL,
    name TEXT NOT NULL,
    canonical_path TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    UNIQUE(profile_id, name)
);

CREATE TABLE IF NOT EXISTS sessions (
    id TEXT PRIMARY KEY,
    conversation_id TEXT NOT NULL,
    workspace_id TEXT NOT NULL,
    active_provider_id TEXT NOT NULL,
    status TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS agent_sessions (
    id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL,
    provider_id TEXT NOT NULL,
    transport TEXT NOT NULL,
    native_session_id TEXT,
    runtime_id TEXT,
    cwd_at_creation TEXT NOT NULL,
    resumability TEXT NOT NULL,
    status TEXT NOT NULL,
    metadata_json TEXT NOT NULL DEFAULT '{}',
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_agent_sessions_session
ON agent_sessions(session_id, created_at);

CREATE TABLE IF NOT EXISTS turns (
    id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL,
    agent_session_id TEXT NOT NULL,
    sequence INTEGER NOT NULL,
    status TEXT NOT NULL,
    idempotency_key TEXT NOT NULL UNIQUE,
    input_json TEXT NOT NULL,
    error_json TEXT,
    started_at TEXT,
    completed_at TEXT,
    created_at TEXT NOT NULL,
    UNIQUE(session_id, sequence)
);

CREATE INDEX IF NOT EXISTS idx_turns_status
ON turns(status, created_at);

CREATE TABLE IF NOT EXISTS messages (
    id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL,
    turn_id TEXT,
    role TEXT NOT NULL,
    content_json TEXT NOT NULL,
    source_json TEXT NOT NULL,
    created_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_messages_session
ON messages(session_id, created_at);

CREATE TABLE IF NOT EXISTS events (
    event_id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL,
    agent_session_id TEXT NOT NULL,
    turn_id TEXT,
    provider_id TEXT NOT NULL,
    sequence INTEGER NOT NULL,
    event_type TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    native_json TEXT,
    occurred_at TEXT NOT NULL,
    persisted_at TEXT NOT NULL,
    UNIQUE(agent_session_id, sequence)
);

CREATE INDEX IF NOT EXISTS idx_events_turn
ON events(turn_id, sequence);

CREATE INDEX IF NOT EXISTS idx_events_session
ON events(session_id, sequence);

CREATE TABLE IF NOT EXISTS pending_interactions (
    id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL,
    agent_session_id TEXT NOT NULL,
    turn_id TEXT NOT NULL,
    provider_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    request_json TEXT NOT NULL,
    status TEXT NOT NULL,
    requested_at TEXT NOT NULL,
    expires_at TEXT,
    responded_at TEXT,
    responder_user_id TEXT,
    response_json TEXT
);

CREATE INDEX IF NOT EXISTS idx_interactions_pending
ON pending_interactions(status, expires_at);

CREATE TABLE IF NOT EXISTS outbox (
    id TEXT PRIMARY KEY,
    profile_id TEXT NOT NULL,
    conversation_id TEXT,
    aggregate_id TEXT NOT NULL,
    aggregate_version INTEGER NOT NULL,
    destination TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    status TEXT NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0,
    next_attempt_at TEXT,
    last_error TEXT,
    created_at TEXT NOT NULL,
    sent_at TEXT,
    UNIQUE(destination, aggregate_id, aggregate_version)
);

CREATE INDEX IF NOT EXISTS idx_outbox_pending
ON outbox(status, next_attempt_at, created_at);
"#;

/// Apply every pending migration. Returns the resulting schema version.
pub fn migrate(conn: &mut Connection) -> Result<i64, String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
            version INTEGER PRIMARY KEY,
            description TEXT NOT NULL,
            applied_at TEXT NOT NULL
        );",
    )
    .map_err(sqlite_err)?;

    let current: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
            [],
            |row| row.get(0),
        )
        .map_err(sqlite_err)?;

    if current > CURRENT_SCHEMA_VERSION {
        return Err(format!(
            "database schema version {current} is newer than supported version {CURRENT_SCHEMA_VERSION}"
        ));
    }

    for migration in MIGRATIONS {
        if migration.version <= current {
            continue;
        }
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sqlite_err)?;
        tx.execute_batch(migration.sql).map_err(sqlite_err)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, description, applied_at) VALUES (?1, ?2, ?3)",
            params![migration.version, migration.description, fmt_ts(Utc::now())],
        )
        .map_err(sqlite_err)?;
        tx.commit().map_err(sqlite_err)?;
    }

    version(conn)
}

/// Current schema version recorded in `schema_migrations` (0 for an empty DB).
pub fn version(conn: &Connection) -> Result<i64, String> {
    conn.query_row(
        "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
        [],
        |row| row.get(0),
    )
    .map_err(sqlite_err)
}

/// Validation report for a migrated database. Used by the legacy import
/// tooling before writing and by doctor-style checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaValidation {
    pub version: i64,
    pub expected_version: i64,
    pub missing_tables: Vec<String>,
    pub missing_indexes: Vec<String>,
}

impl SchemaValidation {
    pub fn is_ok(&self) -> bool {
        self.version == self.expected_version
            && self.missing_tables.is_empty()
            && self.missing_indexes.is_empty()
    }
}

pub fn validate(conn: &Connection) -> Result<SchemaValidation, String> {
    let version = version(conn)?;
    let mut missing_tables = Vec::new();
    for table in REQUIRED_TABLES {
        let exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
                params![table],
                |row| row.get(0),
            )
            .map_err(sqlite_err)?;
        if exists == 0 {
            missing_tables.push(table.to_string());
        }
    }
    let mut missing_indexes = Vec::new();
    for index in REQUIRED_INDEXES {
        let exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = ?1",
                params![index],
                |row| row.get(0),
            )
            .map_err(sqlite_err)?;
        if exists == 0 {
            missing_indexes.push(index.to_string());
        }
    }
    Ok(SchemaValidation {
        version,
        expected_version: CURRENT_SCHEMA_VERSION,
        missing_tables,
        missing_indexes,
    })
}

fn column_exists(conn: &Connection, table: &str, column: &str) -> Result<bool, String> {
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .map_err(sqlite_err)?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(sqlite_err)?;
    for name in rows {
        if name.map_err(sqlite_err)? == column {
            return Ok(true);
        }
    }
    Ok(false)
}

fn execute_v5_objects(conn: &Connection) -> Result<(), String> {
    for statement in V5_REASON_AND_SNAPSHOT.split(';') {
        let statement = statement.trim();
        if statement.is_empty() {
            continue;
        }
        if statement
            .to_ascii_uppercase()
            .starts_with("ALTER TABLE TURNS")
            && column_exists(conn, "turns", "unknown_reason")?
        {
            continue;
        }
        conn.execute_batch(&format!("{statement};"))
            .map_err(sqlite_err)?;
    }
    Ok(())
}

/// Recreate missing tables/columns/indexes from the current schema definitions
/// without touching existing rows. Returns the number of missing tables found
/// before repair.
pub fn recreate_missing_tables(conn: &Connection) -> Result<usize, String> {
    let before = validate(conn)?;
    for sql in [
        V1_SCHEMA,
        V2_INBOUND_MESSAGES,
        V3_TURN_RECONCILIATIONS,
        V4_TURN_ORIGINS,
        V6_INTERACTION_OPERATIONS,
        V8_CHAT_TASKS,
        V10_TURN_CARD_BINDINGS,
    ] {
        conn.execute_batch(sql).map_err(sqlite_err)?;
    }
    execute_v5_objects(conn)?;
    if !column_exists(conn, "maintenance_state", "last_duration_ms")? {
        conn.execute_batch("ALTER TABLE maintenance_state ADD COLUMN last_duration_ms INTEGER;")
            .map_err(sqlite_err)?;
    }
    ensure_indexes(conn)?;
    Ok(before.missing_tables.len())
}

/// Idempotently recreate every required index. Returns the number of indexes
/// that were missing before the repair.
pub fn ensure_indexes(conn: &Connection) -> Result<usize, String> {
    let before = validate(conn)?.missing_indexes.len();
    for (_, ddl) in REQUIRED_INDEX_DDL {
        conn.execute_batch(ddl).map_err(sqlite_err)?;
    }
    Ok(before)
}

fn sqlite_err(error: rusqlite::Error) -> String {
    error.to_string()
}
