//! Platform-agnostic domain types, policies and state machines.

pub use larkline_kernel::domain::*;
pub use larkline_kernel::domain::{capabilities, card, ids, message, permission};
pub mod command;
pub mod cot;
pub mod keepalive;
pub mod new_session;
pub mod path;
pub mod policy;
pub mod queue;
pub mod run_limit;
pub mod settings;
pub mod text;
pub mod workspace_alias;
pub mod workspace_policy;

pub use command::{
    SessionCommand, canonical_command, is_admin_command, is_owned_command, new_chat_alias_args,
    parse_session, parse_session_agent, preserves_pending,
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
pub use policy::{PolicyMention, PolicyMessage, allowed as message_allowed, require_mention};
pub use queue::{PendingQueue, PushOutcome, QueueLimits};
pub use run_limit::{MAX_CONCURRENT_RUNS, RunQuota};
pub use workspace_policy::{
    WorkspaceAccess, WorkspaceConcurrencyPolicy, WorkspaceLease, WorkspaceLeaseManager,
};
