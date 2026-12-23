//! Agent adapters.
//!
//! The bridge never embeds an agent. It spawns the locally installed CLI
//! (`claude`, `codex`, or `opencode acp`), feeds the prompt on stdin, and
//! translates the child's line-delimited JSON into a small, runtime-agnostic
//! event stream. Nothing in this crate depends on Node.

pub use agent_client_protocol as acp_sdk;

pub mod acp;
pub mod acp_client;
pub mod acp_interaction;
pub mod agent_registry;
pub mod agent_runner;
pub mod agent_settings;
pub mod claude;
pub mod codex;
pub mod codex_app_server;
pub mod detect;
pub mod driver;
pub mod driver_run;
pub mod event_map;
pub mod fake_driver;
pub mod native;
pub mod opencode;
pub mod process;
pub mod prompt;
pub mod provider;
pub mod provider_adapter;
pub mod provider_factory;
pub mod runtime_manager;
pub mod types;

/// Serializes fake-agent script creation/spawning in unit tests.
#[cfg(test)]
pub(crate) static TEST_FAKE_AGENT_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub use acp::{
    AcpPromptTermination, AcpTranslator, ContentBlock, CustomInput, ElicitationForm,
    ElicitationResponse, ElicitationSchema, FieldError, FieldErrorKind, FormField, FormFieldKind,
    FormOption, InitializeResult, SessionUpdate, UnsupportedSchema, acp_error_event,
    format_acp_error, parse_elicitation_form, parse_elicitation_schema, validate_elicitation,
};
pub use acp_interaction::{
    AcpInteractionHandler, AcpRunContext, AcpRunInteraction, ElicitationOutcome,
    ElicitationRequest, ElicitationRequestRejection, PermissionOutcome, PermissionPolicyDecision,
    PermissionRequest, ToolCategory, auto_reject_outcome, classify_tool_call, permission_preview,
    policy_outcome, select_permission_decision, tool_call_title, tool_kind_label,
};
pub use agent_registry::{
    AgentAdapter, AgentAvailability, AgentConfigOptionView, AgentRegistry, AgentRunRequest,
    AgentRuntimeSnapshot, AgentSessionSummary,
};
pub use agent_settings::{
    AgentCapabilities, AgentOption, AgentSelectionValidation, FallbackSelection, SelectionError,
    ValidatedSelection, claude_efforts, claude_models, codex_efforts, codex_models, default_option,
    format_options, normalize_selection_value, resolve_selection_with_fallback,
    static_capabilities, static_efforts, static_models, validate_selection,
};
pub use claude::{ClaudeArgsInput, ClaudeStreamTranslator, build_claude_args, user_message_json};
pub use codex::{CodexArgsInput, CodexFinishReason, CodexJsonlTranslator, build_codex_args};
pub use codex_app_server::{
    CodexAppServerTranslator, CodexThreadConfig, approval_response, approval_response_for_session,
    error_response, initialize_request, permissions_response, permissions_response_for_session,
    request_id_string, success_response, thread_resume_request, thread_start_request,
    turn_interrupt_request, turn_start_request,
};
pub use detect::{ResolvedBinary, resolve_executable};
pub use driver::{
    DriverBuildRequest, DriverRegistry, FnProviderFactory, ProviderFactory, ProviderSelection,
};
pub use fake_driver::{FakeAgentConfig, FakeAgentDriver, FakeTurnScript, RecordingEventSink};
pub use process::supervisor::{ProcessSupervisor, SupervisorConfig};
pub use prompt::{
    BridgePromptContext, PromptAttachment, PromptContext, PromptMention, build_agent_prompt,
    build_agent_prompt_with_attachments, build_bridge_system_prompt, prefix_bridge_system_prompt,
};
pub use provider_factory::{
    builtin_provider_factories, default_driver_registry, register_default_providers,
};
pub use runtime_manager::{AgentRuntimeManager, RuntimeLimits};
pub use types::{
    AgentEvent, PermissionResponse, QuestionAnswer, SandboxMode, TerminationReason, UserQuestion,
    UserQuestionOption, usage_total_tokens,
};
