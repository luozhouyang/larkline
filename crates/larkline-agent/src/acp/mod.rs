//! Pure ACP (Agent Client Protocol) support for OpenCode.
//!
//! Nothing here depends on tokio, a child process, or Feishu: the bridge owns
//! process lifecycle and cards, while this module re-exports the official SDK
//! v1 schema types (`protocol`), translates `session/update` notifications
//! (`translate`), and parses/validates elicitation form schemas (`schema`).

pub mod protocol;
pub mod schema;
pub mod translate;

pub use protocol::{
    AgentCapabilities, AudioContent, AuthMethod, CLIENT_NAME, CancelNotification,
    ClientCapabilities, ClientInfo, CloseSessionRequest, CloseSessionResponse, ContentBlock,
    CreateElicitationRequest, CreateElicitationResponse, ElicitationAction,
    ElicitationCapabilities, ElicitationFormCapabilities, ElicitationMode, ElicitationSchema,
    ImageContent, Implementation, InitializeRequest, InitializeResponse, InitializeResponseExt,
    ListSessionsRequest, ListSessionsResponse, LoadSessionRequest, LoadSessionResponse,
    NewSessionRequest, NewSessionResponse, PROTOCOL_VERSION, PermissionOption, PermissionOptionId,
    PermissionOptionKind, PromptCapabilities, PromptRequest, PromptResponse, ProtocolVersion,
    RequestPermissionOutcome, RequestPermissionRequest, RequestPermissionResponse,
    ResumeSessionRequest, ResumeSessionResponse, SelectedPermissionOutcome, SessionCapabilities,
    SessionConfigId, SessionConfigKind, SessionConfigOption, SessionConfigOptionValue,
    SessionConfigSelect, SessionConfigSelectOption, SessionConfigSelectOptions,
    SessionConfigValueId, SessionId, SessionInfo, SessionInfoExt, SessionModeId,
    SessionNotification, SessionUpdate, SetSessionConfigOptionRequest,
    SetSessionConfigOptionResponse, SetSessionModeRequest, SetSessionModeResponse, StopReason,
    TextContent, ToolCall, ToolCallLocation, ToolCallUpdate, audio_block, client_capabilities,
    image_block, initialize_request, text_block,
};
pub use schema::{
    CustomInput, ElicitationForm, FieldError, FieldErrorKind, FormField, FormFieldKind, FormOption,
    Unsupported, UnsupportedSchema, parse_elicitation_form, parse_elicitation_schema,
    validate_elicitation,
};
pub use translate::{
    AcpPromptTermination, AcpTranslator, ConfigOption, ConfigOptionChoice, PromptUsage,
    acp_error_event, format_acp_error, mask_emails, session_update_kind,
};

/// Backwards-compatible name for the SDK `InitializeResponse`.
pub type InitializeResult = InitializeResponse;
/// Backwards-compatible name for the SDK `CreateElicitationResponse`.
pub type ElicitationResponse = CreateElicitationResponse;
/// Alias for the ACP permission response, avoiding ambiguity with the shared
/// [`crate::types::PermissionResponse`] parent answer type.
pub use protocol::RequestPermissionResponse as AcpPermissionResponse;
pub mod driver;
pub mod event_mapper;
pub mod runtime;

pub use driver::AcpDriver;
pub use event_mapper::{
    ACP_NATIVE_PROTOCOL, AcpEventMapper, acp_event_context, map_acp_notification,
};
pub use runtime::{
    AcpLaunchSpec, AcpRuntimeConnector, AcpRuntimeHandle, CapabilityOverrides, StdioAcpConnector,
    acp_error_to_agent_error, map_initialize_capabilities,
};
