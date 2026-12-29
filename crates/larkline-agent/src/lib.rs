//! Agent adapters for the unified driver runtime.
//!
//! The bridge never embeds an agent. It spawns locally installed provider
//! CLIs, translates their native or ACP wire protocols directly into unified
//! [`larkline_kernel::domain::agent_event::AgentEvent`] values, and exposes
//! them through the provider-neutral [`larkline_contract::ports::agent_driver::AgentDriver`]
//! and [`larkline_contract::ports::agent::AgentRuntime`] ports.

pub use agent_client_protocol as acp_sdk;

pub mod acp;
pub mod acp_client;
pub mod claude;
pub mod codex;
pub mod codex_app_server;
pub mod detect;
pub mod driver;
pub mod event_context;
pub mod fake_driver;
pub mod native;
pub mod native_history;
pub mod process;
pub mod prompt;
pub mod provider;
pub mod provider_factory;
pub mod provider_runtime;

/// Serializes fake-agent script creation/spawning in unit tests.
#[cfg(test)]
pub(crate) static TEST_FAKE_AGENT_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub use acp::probe::{AcpProbeReport, probe_acp_initialize};
pub use acp::{
    AcpPromptTermination, AcpTranslator, CustomInput, ElicitationForm, ElicitationSchema,
    FieldError, FieldErrorKind, FormField, FormFieldKind, FormOption, UnsupportedSchema,
    acp_error_event, format_acp_error, parse_elicitation_form, parse_elicitation_schema,
    validate_elicitation,
};
pub use claude::{ClaudeArgsInput, ClaudeStreamTranslator, build_claude_args, user_message_json};
pub use codex::{CodexArgsInput, CodexFinishReason, CodexJsonlTranslator, build_codex_args};
pub use codex_app_server::{
    CodexAppServerTranslator, CodexThreadConfig, approval_response, approval_response_for_session,
    error_response, initialize_request, permissions_response, permissions_response_for_session,
    request_id_string, success_response, thread_resume_request, thread_start_request,
    turn_interrupt_request, turn_start_request,
};
pub use detect::{DetectError, ResolvedBinary, needs_cmd_shim, resolve_executable};
pub use driver::{
    DriverBuildRequest, DriverRegistry, FnProviderFactory, FnTransportFactory, ProviderFactory,
    ProviderSelection, TransportFactory, binary_command_for, configured_transport,
    is_provider_enabled, launch_fingerprint, provider_config, resolve_provider_selection,
    resolve_provider_selection_with, resolve_runtime_key, select_provider_binary,
    select_provider_transport,
};
pub use event_context::EventContext;
pub use fake_driver::{
    FakeAgentConfig, FakeAgentDriver, FakePermissionResponse, FakeQuestionResponse, FakeStep,
    FakeToolScript, FakeTurnScript, RecordingEventSink, fake_permission_request,
    fake_question_request, fake_user_question,
};
pub use native::NativeLineDriver;
pub use native::claude::ClaudeNativeConfig;
pub use native::codex::{CodexNativeConfig, CodexNativeMode};
pub use native::omp::{OmpNativeConfig, OmpNativeDriver};
pub use process::supervisor::{ProcessSupervisor, SupervisorConfig};
pub use prompt::{
    BridgePromptContext, PromptAttachment, PromptContext, PromptMention, build_agent_prompt,
    build_agent_prompt_with_attachments, build_bridge_system_prompt, prefix_bridge_system_prompt,
};
pub use provider_factory::{
    builtin_provider_factories, default_driver_registry, register_default_providers,
};
pub use provider_runtime::{DriverAgentRuntime, supported_transport};
