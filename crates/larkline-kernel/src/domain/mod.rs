//! Shared pure domain types.

pub mod acp;
pub mod acp_ports;
pub mod capabilities;
pub mod card;
pub mod elicitation;
pub mod event;
pub mod ids;
pub mod message;
pub mod permission;

pub use acp::{
    AcpRunBinding, AcpRunContext, AcpRunInteraction, AgentRunRequest, DiffContent,
    ElicitationContentValue, ElicitationOutcome, ElicitationRequest, ElicitationRequestRejection,
    PermissionOption, PermissionOutcome, PermissionPolicyDecision, PermissionRequest,
    ToolCallContent, ToolCallFields, ToolCallLocation, ToolCallUpdate, ToolCategory, ToolKind,
};
pub use capabilities::{
    AgentAvailability, AgentCapabilities, AgentOption, AgentSelectionValidation, FallbackSelection,
    SelectionError, ValidatedSelection, claude_efforts, claude_models, codex_efforts, codex_models,
    default_option, format_options, normalize_selection_value, resolve_selection_with_fallback,
    static_capabilities, static_efforts, static_models, validate_selection,
};
pub use card::{
    CardBlock, CardButton, CardForm, CardSpec, CardValidationError, FormFieldSpec, NoticeCard,
    RenderedCard, RunCardView,
};
pub use elicitation::{
    CustomInput, ElicitationForm, FieldError, FieldErrorKind, FormField, FormFieldKind, FormOption,
    Unsupported, UnsupportedSchema, parse_elicitation_form, parse_elicitation_schema,
    validate_elicitation,
};
pub use event::{
    AgentEvent, PermissionResponse, QuestionAnswer, SandboxMode, TerminationReason, UserQuestion,
    UserQuestionOption, usage_total_tokens,
};
pub use ids::{ChatId, MessageId, OpenId, ScopeKey};
pub use message::{
    AttachmentKind, AttachmentRef, AttachmentRequiredness, ChatType, DeliveryTarget, InboundMessage,
};
pub use permission::{AccessMode, ClaudePermissionMode, RunPermissions, clamp_access};
