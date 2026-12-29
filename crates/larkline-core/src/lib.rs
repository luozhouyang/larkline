//! Application layer for larkline.
//!
//! This crate is platform- and adapter-independent: it owns session/run
//! use cases, application state machines and orchestration. Shared pure
//! domain types live in `larkline-kernel`; adapter ports and boundary models
//! live in `larkline-contract`.

pub mod commands;
pub mod cot;
pub mod durable_runtime;
pub mod events;
pub mod interactions;
pub mod keepalive;
pub mod metrics;
pub mod new_session;
pub mod outbox;
pub mod owner;
pub mod path;
pub mod permissions;
pub mod policy;
pub mod presentation;
pub mod queue;
pub mod recovery;
pub mod reply;
pub mod retention;
pub mod run;
pub mod settings;
pub mod task;
pub mod workspace_alias;
pub mod workspace_policy;

#[cfg(any(test, feature = "test-support"))]
pub mod test_support;

pub use config::{
    AgentKind, AgentsConfig, MessageReplyMode, Preferences, ProfileConfig, ProviderConfig,
    RootConfig, SecretInput, SecretRef, SessionDefaults, TenantBrand,
};
pub use larkline_kernel::config;
pub use larkline_kernel::domain::{
    AccessMode, AgentAvailability, AgentCapabilities, AgentError, AgentEventEnvelope, AgentOption,
    AgentSelectionValidation, AgentSession, AgentSessionRecordId, AgentSessionStatus,
    AgentTransport, CapabilitySupport, ChatId, ChatType, ClaudePermissionMode, ContentBlock,
    Conversation, ConversationScopeId, DeliveryTarget, EventId, FallbackSelection, InboundMessage,
    InteractionId, InteractionStatus, MessageId, OpenId, PendingInteraction, PermissionDecision,
    PermissionKind, ProviderDescriptor, ProviderId, RunPermissions, RuntimeId, RuntimeKey,
    ScopeKey, SelectionError, SessionId, TurnId, TurnStatus, ValidatedSelection, clamp_access,
    static_capabilities, static_models, validate_selection,
};

/// Crate version, embedded at compile time.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
