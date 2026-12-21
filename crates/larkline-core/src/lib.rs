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
    AgentKind, AgentsConfig, MessageReplyMode, Preferences, ProfileConfig, RootConfig, SecretInput,
    SecretRef, SessionDefaults, TenantBrand,
};
pub use domain::project::{
    MAX_PROJECT_NAME_CHARS, ProjectNameError, is_valid_project_name, validate_project_name,
};
pub use domain::{
    CallbackError, CardActionEvent, ElicitationDecision, InteractionDecision, InteractionRequest,
    InteractionState, PermissionDecision, PlatformRawEvent, ProjectEntry, ScopeSettings,
    ToolCategory,
};
pub use larkline_kernel::config;
pub use larkline_kernel::domain::{
    AccessMode, AgentAvailability, AgentCapabilities, AgentOption, AgentSelectionValidation,
    CardBlock, CardButton, CardForm, CardSpec, ChatId, ChatType, ClaudePermissionMode,
    DeliveryTarget, FallbackSelection, FormFieldSpec, InboundMessage, MessageId, NoticeCard,
    OpenId, RunCardView, RunPermissions, ScopeKey, SelectionError, ValidatedSelection,
    clamp_access, static_capabilities, static_models, validate_selection,
};

/// Crate version, embedded at compile time.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
