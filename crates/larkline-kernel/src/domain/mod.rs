//! Shared pure domain types.

pub mod agent_event;
pub mod capabilities;
pub mod card;
pub mod elicitation;
pub mod error;
pub mod ids;
pub mod interaction;
pub mod message;
pub mod permission;
pub mod redaction;
pub mod runtime;
pub mod text;

pub use agent_event::{
    AgentDiff, AgentEventEnvelope, AgentPlan, ConfigOption, ConfigOptionChoice, ContentBlock,
    DiffFile, ImageSource, MessageRole, NativeEventPayload, PlanStep, SubagentInfo, ToolInfo,
    ToolResult, UsageInfo,
};
pub use capabilities::{
    AgentAvailability, AgentCapabilities, AgentOption, AgentSelectionValidation,
    CapabilityOverrides, CapabilitySupport, CommandCapabilities, CommandSupport, FallbackSelection,
    ProviderCommandInfo, ProviderCommandKind, SelectionError, SessionModeOption,
    SessionModeSnapshot, ValidatedSelection, claude_efforts, claude_models, codex_efforts,
    codex_models, default_option, efforts_for_table, format_options, models_for_table,
    normalize_selection_value, resolve_selection_with_fallback, static_capabilities,
    static_efforts, static_models, validate_selection,
};
pub use card::{CardValidationError, RenderedCard};
pub use elicitation::{
    CustomInput, ElicitationForm, FieldError, FieldErrorKind, FormField, FormFieldKind, FormOption,
    Unsupported, UnsupportedSchema, parse_elicitation_form, parse_elicitation_schema,
    validate_elicitation,
};
pub use error::{AgentError, AgentErrorKind};
pub use ids::{
    AgentSessionRecordId, ChatId, ConversationScopeId, EventId, InteractionId, MessageId, OpenId,
    ProfileId, ProviderId, RuntimeId, ScopeKey, SessionId, TurnId, WorkspaceId,
};
pub use interaction::{
    InteractionPayload, InteractionResponse, InteractionStatus, PendingInteraction,
    PermissionDecision, PermissionKind, QuestionOption, QuestionRequest, QuestionResponse,
};
pub use message::{
    AttachmentKind, AttachmentRef, AttachmentRequiredness, ChatType, DeliveryTarget, InboundMessage,
};
pub use permission::{
    AccessMode, ClaudePermissionMode, PermissionOptionKind, RunPermissions, clamp_access,
};
pub use redaction::{is_sensitive_key, redact_sensitive_text};
pub use runtime::{
    AgentSession, AgentSessionStatus, AgentTransport, Conversation, Message, MessageSource,
    ProviderDescriptor, ProviderSnapshot, Resumability, RuntimeHealth, RuntimeKey, Session,
    SessionStatus, Turn, TurnStatus, Workspace,
};
pub use text::{mask_emails, truncate_chars};
