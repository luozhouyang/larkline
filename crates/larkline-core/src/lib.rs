//! Core domain and application layer for larkline.
//!
//! This crate is platform- and adapter-independent: it owns session/run
//! domain rules, application services and the port traits implemented by
//! larkline-agent, larkline-lark, larkline-persistence and the CLI.

pub mod application;
pub mod domain;
pub mod ports;

#[cfg(test)]
mod test_support;

pub use config::{
    AgentKind, AgentsConfig, MessageReplyMode, Preferences, ProfileConfig, ProviderConfig,
    RootConfig, SecretInput, SecretRef, SessionDefaults, TenantBrand,
};
pub use domain::project::{
    MAX_PROJECT_NAME_CHARS, ProjectNameError, is_valid_project_name, validate_project_name,
};
pub use domain::{
    CallbackError, CardActionEvent, ElicitationDecision, InteractionDecision, InteractionRequest,
    InteractionState, LegacyPermissionDecision, PlatformRawEvent, ProjectEntry, ScopeSettings,
    ToolCategory,
};
pub use larkline_kernel::config;
pub use larkline_kernel::domain::{
    AccessMode, AgentAvailability, AgentCapabilities, AgentError, AgentEventEnvelope, AgentOption,
    AgentSelectionValidation, AgentSession, AgentSessionRecordId, AgentSessionStatus,
    AgentTransport, CapabilitySupport, CardBlock, CardButton, CardForm, CardSpec, ChatId, ChatType,
    ClaudePermissionMode, ContentBlock, Conversation, ConversationScopeId, DeliveryTarget, EventId,
    FallbackSelection, FormFieldSpec, InboundMessage, InteractionId, InteractionStatus, MessageId,
    NoticeCard, OpenId, PendingInteraction, PermissionDecision, PermissionKind,
    PermissionRequest as UnifiedPermissionRequest, ProviderDescriptor, ProviderId,
    QuestionRequest as UnifiedQuestionRequest, QuestionResponse as UnifiedQuestionResponse,
    RunCardView, RunPermissions, RuntimeId, RuntimeKey, ScopeKey, SelectionError, SessionId,
    TurnId, TurnStatus, ValidatedSelection, clamp_access, static_capabilities, static_models,
    validate_selection,
};
pub use ports::agent_driver::{
    AgentDriver, AgentEventSink, AgentSessionHandle, ConfigSnapshot, DriverContext,
    ResumeSessionRequest, SendMessageRequest, SetConfigRequest, StartSessionRequest, TurnHandle,
};

/// Crate version, embedded at compile time.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
