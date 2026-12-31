//! Repository operations and `larkline_contract::ports::durable` implementations
//! backed by SQLite.
//!
//! Free functions take `&Connection` so callers can compose multiple writes in
//! one transaction (for example the legacy import helper). The async trait
//! implementations on [`super::SqliteStore`] lock the shared connection and
//! call those functions.

use std::path::PathBuf;

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::Value;

use larkline_contract::model::durable::{
    OUTBOX_SENDING_TIMEOUT_SECS, OutboxEntry, RecoverableTurn, StoredEvent,
};
use larkline_contract::ports::durable::{
    AgentSessionRepository, BeginTurnRequest, BeginTurnResult, ConversationRepository,
    DurableTransactionPort, EventRepository, EventWriteResult, InteractionRepository,
    InteractionWriteResult, OutboxRepository, TurnFinalizeResult, TurnReconciliation,
    TurnRepository, TurnTransition, WorkspaceRecordRepository,
};
use larkline_contract::ports::repositories::RepositoryError;

use larkline_kernel::domain::agent_event::{AgentEvent, AgentEventEnvelope, NativeEventPayload};
use larkline_kernel::domain::ids::{
    AgentSessionRecordId, ConversationScopeId, EventId, InteractionId, ProfileId, ProviderId,
    RuntimeId, SessionId, TurnId, WorkspaceId,
};
use larkline_kernel::domain::{
    AgentError, AgentSession, AgentSessionStatus, Conversation, InteractionPayload,
    InteractionResponse, InteractionStatus, PendingInteraction, Session, Turn, TurnStatus,
    Workspace,
};

use super::SqliteStore;
use super::codec;

fn repo_err(error: impl std::fmt::Display) -> RepositoryError {
    RepositoryError::new(format!("sqlite: {error}"))
}

fn is_constraint_violation(error: &rusqlite::Error) -> bool {
    error.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation)
}

mod diagnostics;
mod events;
mod interactions;
mod maintenance_port;
mod ops;
pub use ops::AuditedInteractionResolution;
mod outbox;
mod records;
mod tasks;
mod transactions;
mod turns;

pub use diagnostics::{InteractionOperation, OutboxOperation, ProfileRecord, StoreDiagnostics};
pub(crate) use diagnostics::{maintenance_diagnostics, store_diagnostics};
pub(crate) use events::*;
pub(crate) use interactions::*;
pub(crate) use outbox::*;
pub(crate) use records::*;
pub(crate) use turns::*;
