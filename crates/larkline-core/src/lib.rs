//! Application layer for larkline.
//!
//! This crate is platform- and adapter-independent: it owns session/run
//! use cases, application state machines and orchestration. Shared pure
//! domain types live in `larkline-kernel`; adapter ports and boundary models
//! live in `larkline-contract`.

pub mod agent_runtime;
pub mod chat;
pub mod commands;
pub mod durable;
pub mod execution;
pub mod metrics;
pub mod permissions;
pub mod policy;
pub mod presentation;
pub mod settings;

#[cfg(any(test, feature = "test-support"))]
pub mod test_support;

pub use config::{
    AgentsConfig, MessageReplyMode, Preferences, ProbeConfig, ProfileConfig, ProviderConfig,
    ProviderId, RootConfig, SecretInput, SecretRef, SessionDefaults, TenantBrand,
};
pub use larkline_kernel::config;
pub use larkline_kernel::domain::{
    AccessMode, AgentAvailability, AgentCapabilities, AgentError, AgentEventEnvelope, AgentOption,
    AgentSelectionValidation, AgentSession, AgentSessionRecordId, AgentSessionStatus,
    AgentTransport, CapabilitySupport, ChatId, ChatType, ClaudePermissionMode, ContentBlock,
    Conversation, ConversationScopeId, DeliveryTarget, EventId, FallbackSelection, InboundMessage,
    InteractionId, InteractionStatus, MessageId, OpenId, PendingInteraction, PermissionDecision,
    PermissionKind, ProviderDescriptor, RunPermissions, RuntimeId, RuntimeKey, ScopeKey,
    SelectionError, SessionId, TurnId, TurnStatus, ValidatedSelection, clamp_access,
    static_capabilities, static_models, validate_selection,
};
pub use larkline_kernel::provider_catalog;

/// Crate version, embedded at compile time.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
