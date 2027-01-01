//! Adapter-facing boundary models and shared DTOs.

pub mod action;
pub mod chat;
pub mod chat_task;
pub mod cot;
pub mod durable;
pub mod keepalive;
pub mod outbox;
pub mod pending;
pub mod project;
pub mod prompt;
pub mod scope_session;
pub mod scope_settings;
pub mod settings;
pub mod view_model;
pub mod workspace_policy;

pub use action::{CallbackError, CardActionEvent, PlatformRawEvent};
pub use chat::CreatedChat;
pub use chat_task::ChatTaskGroup;
pub use durable::{
    CardDeckBinding, OutboxEntry, OutboxStatus, RecoverableTurn, RecoveryReport, SessionBundle,
    StoredEvent, TurnOrigin, UnknownTurnReason,
};
pub use outbox::{OutboxEffect, OutboxReplyRoute};
pub use pending::{LoadedPending, PendingLoadStats};
pub use project::ProjectEntry;
pub use prompt::{PromptContext, PromptMention};
pub use scope_session::{ScopeSession, SessionEntry};
pub use scope_settings::ScopeSettings;
pub use settings::{EffectiveSessionSettings, profile_default_workspace};
pub use workspace_policy::{WorktreeInfo, WorktreeSpec};
