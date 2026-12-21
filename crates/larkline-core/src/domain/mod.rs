//! Platform-agnostic domain types, policies and state machines.

pub mod action;
pub mod capabilities;
pub mod card;
pub mod event;
pub mod ids;
pub mod interaction;
pub mod message;
pub mod permission;
pub mod presentation;
pub mod queue;
pub mod settings;

pub use action::{CallbackError, CardActionEvent, PlatformRawEvent};
pub use capabilities::{
    AgentAvailability, AgentCapabilities, AgentOption, AgentSelectionValidation, FallbackSelection,
    SelectionError, ValidatedSelection, claude_efforts, claude_models, codex_efforts, codex_models,
    default_option, format_options, normalize_selection_value, resolve_selection_with_fallback,
    static_capabilities, static_efforts, static_models, validate_selection,
};
pub use card::{CardBlock, CardButton, CardForm, CardSpec, FormFieldSpec, NoticeCard, RunCardView};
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
pub use permission::{AccessMode, ClaudePermissionMode, RunPermissions, clamp_access};
pub use presentation::{Block, FooterStatus, RunView, Terminal, ToolCall, ToolInput, ToolStatus};
pub use queue::{PendingQueue, PushOutcome, QueueLimits};
pub use settings::{
    EffectiveSessionSettings, MigrateReport, ProjectConflict, SettingsSources,
    migrate_legacy_state, profile_default_workspace, resolve_effective_settings,
};
