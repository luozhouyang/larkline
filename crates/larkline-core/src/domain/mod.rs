//! Platform-agnostic domain types, policies and state machines.

pub mod action;
pub mod capabilities;
pub mod card;
pub mod chat;
pub mod command;
pub mod comment;
pub mod cot;
pub mod event;
pub mod ids;
pub mod interaction;
pub mod keepalive;
pub mod meeting;
pub mod message;
pub mod new_session;
pub mod path;
pub mod permission;
pub mod policy;
pub mod presentation;
pub mod prompt;
pub mod queue;
pub mod run_limit;
pub mod settings;
pub mod text;

pub use action::{CallbackError, CardActionEvent, PlatformRawEvent};
pub use capabilities::{
    AgentAvailability, AgentCapabilities, AgentOption, AgentSelectionValidation, FallbackSelection,
    SelectionError, ValidatedSelection, claude_efforts, claude_models, codex_efforts, codex_models,
    default_option, format_options, normalize_selection_value, resolve_selection_with_fallback,
    static_capabilities, static_efforts, static_models, validate_selection,
};
pub use card::{CardBlock, CardButton, CardForm, CardSpec, FormFieldSpec, NoticeCard, RunCardView};
pub use chat::CreatedChat;
pub use command::{
    SessionCommand, canonical_command, is_admin_command, is_owned_command, new_chat_alias_args,
    parse_session, parse_session_agent, preserves_pending,
};
pub use event::{
    AgentEvent, PermissionResponse, QuestionAnswer, SandboxMode, TerminationReason, UserQuestion,
    UserQuestionOption, usage_total_tokens,
};
pub use ids::{ChatId, MessageId, OpenId, ScopeKey};
pub use interaction::{
    ElicitationDecision, InteractionDecision, InteractionRequest, InteractionState,
    PermissionDecision, ToolCategory,
};
pub use message::{
    AttachmentKind, AttachmentRef, AttachmentRequiredness, ChatType, DeliveryTarget, InboundMessage,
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
pub use permission::{AccessMode, ClaudePermissionMode, RunPermissions, clamp_access};
pub use policy::{PolicyMention, PolicyMessage, allowed as message_allowed, require_mention};
pub use presentation::{Block, FooterStatus, RunView, Terminal, ToolCall, ToolInput, ToolStatus};
pub use queue::{PendingQueue, PushOutcome, QueueLimits};
pub use run_limit::{MAX_CONCURRENT_RUNS, RunQuota};
pub use settings::{
    EffectiveSessionSettings, MigrateReport, ProjectConflict, SettingsSources,
    migrate_legacy_state, profile_default_workspace, resolve_effective_settings,
};
pub use text::{
    DEFAULT_REASONING_MAX_CHARS, DEFAULT_TEXT_MAX_CHARS, TextFormat, TextRenderOptions,
    mask_emails, render_text,
};
