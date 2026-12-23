//! Platform-agnostic domain types, policies and state machines.

pub mod action;
pub use larkline_kernel::domain::*;
pub use larkline_kernel::domain::{capabilities, card, event, ids, message, permission};
pub mod chat;
pub mod command;
pub mod cot;
pub mod durable;
pub mod interaction;
pub mod keepalive;
pub mod new_session;
pub mod path;
pub mod pending;
pub mod policy;
pub mod presentation;
pub mod project;
pub mod prompt;
pub mod queue;
pub mod run_limit;
pub mod scope_session;
pub mod scope_settings;
pub mod settings;
pub mod text;
pub mod view_model;
pub mod workspace_alias;
pub mod workspace_policy;

pub use action::{CallbackError, CardActionEvent, PlatformRawEvent};
pub use chat::CreatedChat;
pub use command::{
    SessionCommand, canonical_command, is_admin_command, is_owned_command, new_chat_alias_args,
    parse_session, parse_session_agent, preserves_pending,
};
pub use durable::{
    OutboxEntry, OutboxStatus, RecoverableTurn, RecoveryReport, SessionBundle, StoredEvent,
};
pub use interaction::{
    ElicitationDecision, InteractionDecision, InteractionRequest, InteractionState,
    PermissionDecision as LegacyPermissionDecision, ToolCategory,
};
pub use new_session::{
    BrokerRejection, MAX_GROUP_NAME_CHARS, NEW_SESSION_ACTION_PREFIX, NEW_SESSION_USAGE,
    NewSessionArgs, NewSessionBroker, NewSessionContext, NewSessionCreated, NewSessionOpened,
    NewSessionRequest, PendingWizard, WizardAction, WizardState, WizardStep, blocked_state_message,
    broker_rejection_message, is_new_session_action, option_label, parse_new_session_args,
    validate_project_path,
};
pub use path::{
    expand_tilde_with_home, home_directory, validate_cd_target, validate_cd_target_with_home,
};
pub use pending::{LoadedPending, PendingLoadStats};
pub use policy::{PolicyMention, PolicyMessage, allowed as message_allowed, require_mention};
pub use presentation::{Block, FooterStatus, RunView, Terminal, ToolCall, ToolInput, ToolStatus};
pub use project::ProjectEntry;
pub use queue::{PendingQueue, PushOutcome, QueueLimits};
pub use run_limit::{MAX_CONCURRENT_RUNS, RunQuota};
pub use scope_session::{ScopeSession, SessionEntry};
pub use scope_settings::ScopeSettings;
pub use settings::{
    EffectiveSessionSettings, SettingsSources, profile_default_workspace,
    resolve_effective_settings,
};
pub use text::{
    DEFAULT_REASONING_MAX_CHARS, DEFAULT_TEXT_MAX_CHARS, TextFormat, TextRenderOptions,
    mask_emails, render_text,
};
pub use workspace_policy::{
    WorkspaceAccess, WorkspaceConcurrencyPolicy, WorkspaceLease, WorkspaceLeaseManager,
    WorktreeInfo, WorktreeSpec,
};
