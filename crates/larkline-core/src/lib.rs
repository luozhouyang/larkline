//! Core state for larkline: paths, config, keystore, locks and atomic writes.
//!
//! This crate is deliberately dependency-light: it has no async runtime and no
//! network access, so the rules that decide where state lives and how secrets
//! are encrypted can be unit-tested and audited in isolation.

pub mod atomic;
pub mod config;
pub mod domain;
pub mod env;
pub mod error;
pub mod keystore;
pub mod lock;
pub mod paths;
pub mod pending_store;
pub mod ports;
pub mod project;
pub mod scope_settings;
pub mod session;
pub mod store;
pub mod workspace;

pub use config::{
    AgentKind, AgentsConfig, MessageReplyMode, Preferences, ProfileConfig, RootConfig, SecretInput,
    SecretRef, SessionDefaults, TenantBrand,
};
pub use domain::{
    AccessMode, AgentAvailability, AgentCapabilities, AgentOption, AgentSelectionValidation,
    CallbackError, CardActionEvent, CardBlock, CardButton, CardForm, CardSpec, ChatId, ChatType,
    ClaudePermissionMode, DeliveryTarget, ElicitationDecision, FallbackSelection, FormFieldSpec,
    InboundMessage, InteractionDecision, InteractionRequest, InteractionState, MessageId,
    NoticeCard, OpenId, PermissionDecision, PlatformRawEvent, RunCardView, RunPermissions,
    ScopeKey, SelectionError, ToolCategory, ValidatedSelection, clamp_access, static_capabilities,
    static_models, validate_selection,
};
pub use error::{CoreError, Result};
pub use keystore::Keystore;
pub use lock::FileLock;
pub use paths::AppPaths;
pub use project::{
    MAX_PROJECT_NAME_CHARS, ProjectEntry, ProjectStore, is_valid_project_name,
    validate_project_name,
};
pub use scope_settings::{ScopeSettings, ScopeSettingsStore};
pub use session::{SessionEntry, SessionStore};
pub use workspace::{ChatWorkspace, WorkspaceStore};

/// Crate version, embedded at compile time.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
