//! Provider-neutral ACP launch/runtime contracts.
//!
//! `AcpLaunchSpec` describes everything a provider adapter must supply to
//! launch an ACP agent: the provider identity, binary/args, environment
//! allowlist, working directory, and timeouts. Capability mapping turns an
//! ACP `initialize` response into the unified [`AgentCapabilities`] snapshot
//! without inventing capabilities the handshake did not negotiate.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::mpsc;

use larkline_kernel::domain::{AgentCapabilities, AgentError, CapabilitySupport, ProviderId};
use larkline_kernel::provider_catalog::{CapabilityBaseline, capabilities_for_baseline};

use crate::acp::protocol::{
    CloseSessionRequest, CloseSessionResponse, ContentBlock as AcpContentBlock, InitializeResponse,
    InitializeResponseExt, LoadSessionRequest, LoadSessionResponse, NewSessionRequest,
    NewSessionResponse, RequestPermissionRequest, RequestPermissionResponse, ResumeSessionRequest,
    ResumeSessionResponse, SessionId, SetSessionConfigOptionRequest,
    SetSessionConfigOptionResponse, SetSessionModeRequest, SetSessionModeResponse,
};
use crate::acp_client::{
    AcpError, AcpRuntime, AcpServerRequestHandler, AcpSpawnOptions, AcpTimeouts,
};
pub use crate::acp_client::{DEFAULT_INITIALIZE_TIMEOUT, DEFAULT_SESSION_TIMEOUT};

pub use larkline_kernel::domain::CapabilityOverrides;

/// Provider-neutral description of how to launch one ACP agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpLaunchSpec {
    pub provider_id: ProviderId,
    pub display_name: String,
    pub binary: PathBuf,
    pub args: Vec<String>,
    /// Environment variable names inherited from the current process. Values
    /// are resolved at spawn time so secrets are never stored in config.
    pub env_allowlist: Vec<String>,
    /// Additional inherited environment variable prefixes.
    pub env_prefix_allowlist: Vec<String>,
    /// Explicit environment overrides layered over the allowlist.
    pub env: Vec<(String, String)>,
    pub cwd: Option<PathBuf>,
    pub initialize_timeout: Duration,
    pub session_timeout: Duration,
    pub capability_baseline: CapabilityBaseline,
    pub capability_overrides: CapabilityOverrides,
}

impl AcpLaunchSpec {
    pub fn new(provider_id: impl Into<ProviderId>, binary: impl Into<PathBuf>) -> Self {
        let provider_id = provider_id.into();
        Self {
            display_name: provider_id.as_str().to_string(),
            provider_id,
            binary: binary.into(),
            args: Vec::new(),
            env_allowlist: Vec::new(),
            env_prefix_allowlist: Vec::new(),
            env: Vec::new(),
            cwd: None,
            initialize_timeout: DEFAULT_INITIALIZE_TIMEOUT,
            session_timeout: DEFAULT_SESSION_TIMEOUT,
            capability_baseline: CapabilityBaseline::acp(),
            capability_overrides: CapabilityOverrides::default(),
        }
    }

    /// Build a launch spec from a catalog definition, the resolved binary and
    /// effective launch arguments.
    pub fn from_definition(
        definition: &larkline_kernel::provider_catalog::ProviderDefinition,
        binary: impl Into<PathBuf>,
        args: Vec<String>,
    ) -> Self {
        Self::new(definition.id, binary)
            .display_name(definition.display_name.clone())
            .args(args)
            .env_allowlist(definition.env_allowlist.iter().cloned())
            .env_prefix_allowlist(definition.env_prefix_allowlist.iter().cloned())
            .envs(definition.env.iter().cloned())
            .capability_baseline(definition.capability_baseline.clone())
            .capability_overrides(definition.capability_baseline.overrides.clone())
    }

    pub fn display_name(mut self, name: impl Into<String>) -> Self {
        self.display_name = name.into();
        self
    }

    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.args = args.into_iter().map(Into::into).collect();
        self
    }

    pub fn arg(mut self, arg: impl Into<String>) -> Self {
        self.args.push(arg.into());
        self
    }

    pub fn env_allowlist<I, S>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.env_allowlist = names.into_iter().map(Into::into).collect();
        self
    }

    pub fn allow_env(mut self, name: impl Into<String>) -> Self {
        self.env_allowlist.push(name.into());
        self
    }

    pub fn env_prefix_allowlist<I, S>(mut self, prefixes: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.env_prefix_allowlist = prefixes.into_iter().map(Into::into).collect();
        self
    }

    pub fn capability_baseline(mut self, baseline: CapabilityBaseline) -> Self {
        self.capability_baseline = baseline;
        self
    }

    pub fn env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    pub fn envs<I, K, V>(mut self, envs: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        self.env.extend(
            envs.into_iter()
                .map(|(key, value)| (key.into(), value.into())),
        );
        self
    }

    pub fn cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    pub fn initialize_timeout(mut self, timeout: Duration) -> Self {
        self.initialize_timeout = timeout;
        self
    }

    pub fn session_timeout(mut self, timeout: Duration) -> Self {
        self.session_timeout = timeout;
        self
    }

    pub fn capability_overrides(mut self, overrides: CapabilityOverrides) -> Self {
        self.capability_overrides = overrides;
        self
    }

    /// Resolve the allowlist from the current process and layer explicit
    /// environment overrides on top. Bridge-required context variables are
    /// preserved and forbidden callback/agent-internal variables are never
    /// included.
    pub fn resolved_env(&self) -> Vec<(String, String)> {
        let mut resolved = BTreeMap::new();
        for name in [
            "LARKLINE",
            "LARKLINE_HOME",
            "LARKLINE_PROFILE",
            "LARKLINE_CONFIG",
            "LARKSUITE_CLI_CONFIG_DIR",
        ] {
            if let Ok(value) = std::env::var(name) {
                resolved.insert(name.to_string(), value);
            }
        }
        for name in &self.env_allowlist {
            if crate::process::is_forbidden_agent_env(name) {
                continue;
            }
            if let Ok(value) = std::env::var(name) {
                resolved.insert(name.clone(), value);
            }
        }
        if self
            .env_prefix_allowlist
            .iter()
            .any(|prefix| !prefix.is_empty())
        {
            for (key, value) in std::env::vars_os() {
                let key = key.to_string_lossy();
                if key.is_empty()
                    || key.contains(['=', '\0'])
                    || crate::process::is_forbidden_agent_env(&key)
                {
                    continue;
                }
                let Ok(value) = value.into_string() else {
                    continue;
                };
                if value.contains('\0') {
                    continue;
                }
                if self
                    .env_prefix_allowlist
                    .iter()
                    .any(|prefix| !prefix.is_empty() && key.starts_with(prefix.as_str()))
                {
                    resolved.insert(key.into_owned(), value);
                }
            }
        }
        for (key, value) in &self.env {
            if crate::process::is_forbidden_agent_env(key) {
                continue;
            }
            resolved.insert(key.clone(), value.clone());
        }
        resolved.into_iter().collect()
    }

    pub fn spawn_options(&self, cwd_hint: Option<&PathBuf>) -> AcpSpawnOptions {
        let mut options = AcpSpawnOptions::new(self.binary.clone())
            .args(self.args.clone())
            .envs(self.resolved_env())
            .timeouts(AcpTimeouts {
                initialize: self.initialize_timeout,
                session: self.session_timeout,
            });
        if let Some(cwd) = self.cwd.clone().or_else(|| cwd_hint.cloned()) {
            options = options.cwd(cwd);
        }
        options
    }

    /// Transport implied by every ACP launch spec.
    pub fn transport(&self) -> larkline_kernel::domain::AgentTransport {
        larkline_kernel::domain::AgentTransport::AcpStdio
    }

    /// Map a handshake response using this spec's provider kind, binary and
    /// explicit capability overrides.
    pub fn map_capabilities(
        &self,
        response: &InitializeResponse,
        locale: larkline_i18n::Localizer,
    ) -> AgentCapabilities {
        map_initialize_capabilities(
            self.provider_id,
            &self.capability_baseline,
            &self.binary,
            response,
            &self.capability_overrides,
            locale,
        )
    }
}

/// Map an ACP `initialize` response onto unified [`AgentCapabilities`].
///
/// Capabilities are derived strictly from what the handshake advertises:
/// - baseline ACP session streaming, tool updates and permission requests are
///   part of the v1 protocol;
/// - image input and embedded context come from `promptCapabilities`;
/// - session resume comes from `sessionCapabilities.resume` or `loadSession`;
/// - optional feature flags the handshake does not express (thinking, model /
///   effort selection, plan/diff/usage updates, questions) begin disabled or
///   `Unknown` and may only be raised by explicit provider overrides.
pub fn map_initialize_capabilities(
    provider: ProviderId,
    baseline: &CapabilityBaseline,
    binary: &std::path::Path,
    response: &InitializeResponse,
    overrides: &CapabilityOverrides,
    locale: larkline_i18n::Localizer,
) -> AgentCapabilities {
    let mut capabilities = capabilities_for_baseline(&provider, baseline, locale);
    let _ = binary;
    capabilities.available = true;
    capabilities.unavailable_reason = None;

    capabilities.streaming = true;
    capabilities.thinking = CapabilitySupport::Unknown;
    capabilities.tool_updates = true;
    capabilities.permission_requests = true;
    capabilities.user_questions = false;
    capabilities.image_input = response.agent_capabilities.prompt_capabilities.image;
    capabilities.file_attachments = response
        .agent_capabilities
        .prompt_capabilities
        .embedded_context;
    capabilities.session_resume = response.supports_resume() || response.supports_load_session();
    capabilities.model_selection = false;
    capabilities.effort_selection = false;
    capabilities.mode_selection = false;
    capabilities.plan_updates = false;
    capabilities.diff_updates = false;
    capabilities.usage = false;
    capabilities.subagents = false;
    capabilities.native_extensions = Vec::new();

    overrides.apply(&mut capabilities);
    capabilities
}

/// Thin runtime surface used by [`crate::acp::driver::AcpDriver`].
///
/// The production implementation delegates to [`AcpRuntime`] so JSON-RPC
/// framing and process lifecycle remain in `acp_client.rs`. Tests may inject
/// a fake implementation without spawning a child process.
#[async_trait]
pub trait AcpRuntimeHandle: Send + Sync {
    async fn initialize(&self) -> Result<InitializeResponse, AcpError>;

    async fn new_session(&self, request: NewSessionRequest)
    -> Result<NewSessionResponse, AcpError>;

    async fn resume_session(
        &self,
        session_id: String,
        cwd: PathBuf,
    ) -> Result<ResumeSessionResponse, AcpError>;

    async fn load_session(
        &self,
        session_id: String,
        cwd: PathBuf,
    ) -> Result<LoadSessionResponse, AcpError>;

    async fn prompt(
        &self,
        session_id: String,
        content: Vec<AcpContentBlock>,
    ) -> Result<serde_json::Value, AcpError>;

    fn cancel_session(&self, session_id: String) -> Result<(), AcpError>;

    async fn set_config_option(
        &self,
        session_id: String,
        config_id: String,
        value: String,
    ) -> Result<SetSessionConfigOptionResponse, AcpError>;

    async fn set_mode(
        &self,
        session_id: String,
        mode_id: String,
    ) -> Result<SetSessionModeResponse, AcpError> {
        let _ = (session_id, mode_id);
        Err(AcpError::Unsupported(
            "ACP runtime does not support session/set_mode".into(),
        ))
    }

    async fn close_session(&self, session_id: String) -> Result<CloseSessionResponse, AcpError> {
        let _ = session_id;
        Err(AcpError::Unsupported(
            "ACP runtime does not support session/close".into(),
        ))
    }

    fn subscribe_session_updates(&self) -> mpsc::UnboundedReceiver<serde_json::Value>;

    async fn close(&self);
}

#[async_trait]
impl AcpRuntimeHandle for AcpRuntime {
    async fn initialize(&self) -> Result<InitializeResponse, AcpError> {
        AcpRuntime::initialize(self).await
    }

    async fn new_session(
        &self,
        request: NewSessionRequest,
    ) -> Result<NewSessionResponse, AcpError> {
        AcpRuntime::new_session(self, request).await
    }

    async fn resume_session(
        &self,
        session_id: String,
        cwd: PathBuf,
    ) -> Result<ResumeSessionResponse, AcpError> {
        AcpRuntime::resume_session(
            self,
            ResumeSessionRequest::new(SessionId::new(session_id), cwd),
        )
        .await
    }

    async fn load_session(
        &self,
        session_id: String,
        cwd: PathBuf,
    ) -> Result<LoadSessionResponse, AcpError> {
        AcpRuntime::load_session(
            self,
            LoadSessionRequest::new(SessionId::new(session_id), cwd),
        )
        .await
    }

    async fn prompt(
        &self,
        session_id: String,
        content: Vec<AcpContentBlock>,
    ) -> Result<serde_json::Value, AcpError> {
        AcpRuntime::session_prompt_value(self, session_id, content).await
    }

    fn cancel_session(&self, session_id: String) -> Result<(), AcpError> {
        AcpRuntime::cancel_session(self, session_id)
    }

    async fn set_config_option(
        &self,
        session_id: String,
        config_id: String,
        value: String,
    ) -> Result<SetSessionConfigOptionResponse, AcpError> {
        let request = SetSessionConfigOptionRequest::new(
            SessionId::new(session_id),
            crate::acp::protocol::SessionConfigId::new(config_id),
            crate::acp::protocol::SessionConfigOptionValue::ValueId {
                value: crate::acp::protocol::SessionConfigValueId::new(value),
            },
        );
        AcpRuntime::set_config_option(self, request).await
    }

    async fn set_mode(
        &self,
        session_id: String,
        mode_id: String,
    ) -> Result<SetSessionModeResponse, AcpError> {
        let request = SetSessionModeRequest::new(
            SessionId::new(session_id),
            crate::acp::protocol::SessionModeId::new(mode_id),
        );
        AcpRuntime::set_mode(self, request).await
    }

    async fn close_session(&self, session_id: String) -> Result<CloseSessionResponse, AcpError> {
        let request = CloseSessionRequest::new(SessionId::new(session_id));
        AcpRuntime::close_session(self, request).await
    }

    fn subscribe_session_updates(&self) -> mpsc::UnboundedReceiver<serde_json::Value> {
        AcpRuntime::subscribe_session_updates(self)
    }

    async fn close(&self) {
        let _ = AcpRuntime::close(self).await;
    }
}

/// Factory that starts one ACP connection for a launch spec.
#[async_trait]
pub trait AcpRuntimeConnector: Send + Sync {
    async fn connect(
        &self,
        spec: &AcpLaunchSpec,
        handler: Arc<dyn AcpServerRequestHandler>,
        cwd_hint: Option<&PathBuf>,
    ) -> Result<Arc<dyn AcpRuntimeHandle>, AgentError>;
}

/// Default connector: spawn the ACP stdio process and initialize it through
/// the shared [`AcpRuntime`].
#[derive(Debug, Clone, Copy, Default)]
pub struct StdioAcpConnector;

#[async_trait]
impl AcpRuntimeConnector for StdioAcpConnector {
    async fn connect(
        &self,
        spec: &AcpLaunchSpec,
        handler: Arc<dyn AcpServerRequestHandler>,
        cwd_hint: Option<&PathBuf>,
    ) -> Result<Arc<dyn AcpRuntimeHandle>, AgentError> {
        let runtime = AcpRuntime::start(spec.spawn_options(cwd_hint), handler)
            .await
            .map_err(acp_error_to_agent_error)?;
        Ok(Arc::new(runtime) as Arc<dyn AcpRuntimeHandle>)
    }
}

/// Convert transport errors into the unified provider-neutral error model.
pub fn acp_error_to_agent_error(error: AcpError) -> AgentError {
    use larkline_kernel::domain::AgentErrorKind;
    let message = crate::process::redact_for_log(&error.to_string(), 1024);
    match &error {
        AcpError::Spawn(_) => AgentError::spawn_failed(message),
        AcpError::Initialize(_)
        | AcpError::Timeout {
            operation: "initialize",
            ..
        } => AgentError::with_kind(AgentErrorKind::InitializeTimeout, message),
        AcpError::Timeout { .. } => AgentError::with_kind(AgentErrorKind::RequestTimeout, message),
        AcpError::Unsupported(_) => AgentError::unsupported(message),
        AcpError::ProcessExited(_) => AgentError::with_kind(AgentErrorKind::ProcessExited, message),
        AcpError::Closed(_) | AcpError::Transport(_) => {
            AgentError::with_kind(AgentErrorKind::ProviderUnavailable, message)
        }
        AcpError::Protocol(_) => AgentError::protocol(message),
        AcpError::Remote { code, .. } => {
            let _ = code;
            AgentError::with_kind(AgentErrorKind::Protocol, message)
        }
    }
}

/// Convert a permission request from the SDK into a protocol-agnostic
/// permission response outcome.
pub fn sdk_permission_outcome_from_option(option_id: Option<String>) -> RequestPermissionResponse {
    let outcome = match option_id {
        Some(option_id) => crate::acp::protocol::RequestPermissionOutcome::Selected(
            crate::acp::protocol::SelectedPermissionOutcome::new(option_id),
        ),
        None => crate::acp::protocol::RequestPermissionOutcome::Cancelled,
    };
    RequestPermissionResponse::new(outcome)
}

/// Keep the SDK request type in this module's public surface so provider
/// adapters can build handlers without importing the SDK directly.
pub type AcpPermissionRequest = RequestPermissionRequest;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn init_response(raw: serde_json::Value) -> InitializeResponse {
        serde_json::from_value(raw).expect("parse initialize response")
    }

    #[test]
    fn capabilities_follow_negotiated_handshake_not_static_defaults() {
        let response = init_response(json!({
            "protocolVersion": 1,
            "agentCapabilities": {
                "loadSession": true,
                "promptCapabilities": { "image": true, "audio": false, "embeddedContext": false },
                "sessionCapabilities": { "resume": {}, "list": {} }
            },
            "authMethods": [],
            "agentInfo": { "name": "Pi", "version": "1.2.3" }
        }));
        let caps = map_initialize_capabilities(
            ProviderId::new("pi"),
            &CapabilityBaseline::acp(),
            std::path::Path::new("/usr/bin/pi"),
            &response,
            &CapabilityOverrides::default(),
            larkline_i18n::Localizer::zh(),
        );
        assert_eq!(caps.agent, ProviderId::new("pi"));
        assert!(caps.available);
        assert!(caps.streaming);
        assert!(caps.tool_updates);
        assert!(caps.permission_requests);
        assert!(caps.image_input);
        assert!(!caps.file_attachments);
        assert!(caps.session_resume);
        assert!(!caps.user_questions);
        assert!(!caps.model_selection);
        assert!(!caps.usage);
        assert_eq!(caps.thinking, CapabilitySupport::Unknown);
        assert_eq!(caps.models.len(), 1);
    }

    #[test]
    fn capabilities_do_not_claim_image_or_resume_when_not_advertised() {
        let response = init_response(json!({
            "protocolVersion": 1,
            "agentCapabilities": {
                "loadSession": false,
                "promptCapabilities": { "image": false, "embeddedContext": true }
            },
            "authMethods": []
        }));
        let caps = map_initialize_capabilities(
            ProviderId::new("opencode"),
            &CapabilityBaseline::acp(),
            std::path::Path::new("/usr/bin/opencode"),
            &response,
            &CapabilityOverrides::default(),
            larkline_i18n::Localizer::zh(),
        );
        assert!(!caps.image_input);
        assert!(caps.file_attachments);
        assert!(!caps.session_resume);
    }

    #[test]
    fn explicit_overrides_are_applied_after_handshake() {
        let response = init_response(json!({
            "protocolVersion": 1,
            "agentCapabilities": {},
            "authMethods": []
        }));
        let overrides = CapabilityOverrides {
            thinking: Some(CapabilitySupport::Supported),
            user_questions: Some(true),
            native_extensions: vec!["pi/extension".into()],
            ..CapabilityOverrides::default()
        };
        let caps = map_initialize_capabilities(
            ProviderId::new("pi"),
            &CapabilityBaseline::acp(),
            std::path::Path::new("/usr/bin/pi"),
            &response,
            &overrides,
            larkline_i18n::Localizer::zh(),
        );
        assert_eq!(caps.thinking, CapabilitySupport::Supported);
        assert!(caps.user_questions);
        assert_eq!(caps.native_extensions, vec!["pi/extension".to_string()]);
    }

    #[test]
    fn launch_spec_builds_spawn_options_with_allowlisted_env_and_cwd() {
        let spec = AcpLaunchSpec::new("pi", "/opt/pi/bin/pi")
            .display_name("Pi Coding Agent")
            .args(["acp", "--stdio"])
            .env_allowlist(["HOME", "PATH"])
            .env("PI_MODE", "acp")
            .cwd("/tmp/work")
            .initialize_timeout(Duration::from_secs(3))
            .session_timeout(Duration::from_secs(9));
        let options = spec.spawn_options(None);
        assert_eq!(options.args, vec!["acp".to_string(), "--stdio".to_string()]);
        assert_eq!(options.cwd, Some(PathBuf::from("/tmp/work")));
        assert_eq!(options.timeouts.initialize, Duration::from_secs(3));
        assert_eq!(options.timeouts.session, Duration::from_secs(9));
        assert!(
            options
                .env
                .iter()
                .any(|(key, value)| key == "PI_MODE" && value == "acp")
        );
        assert_eq!(spec.provider_id.as_str(), "pi");
    }

    #[test]
    fn launch_spec_env_never_passes_callback_secret_but_keeps_bridge_context() {
        let spec = AcpLaunchSpec::new("pi", "/opt/pi/bin/pi")
            .env_allowlist(["PATH", "LARKLINE_CALLBACK_SECRET"])
            .env("LARKLINE_CALLBACK_SECRET", "super-secret")
            .env("LARKLINE_HOME", "/tmp/larkline-home");
        let env = spec.resolved_env();
        assert!(!env.iter().any(|(key, _)| key == "LARKLINE_CALLBACK_SECRET"));
        assert!(
            env.iter()
                .any(|(key, value)| key == "LARKLINE_HOME" && value == "/tmp/larkline-home")
        );
    }

    #[test]
    fn acp_error_conversion_redacts_sensitive_values() {
        let error = AcpError::Remote {
            code: -32000,
            message: "api_key=sk-secret Authorization: Bearer tok-secret".into(),
            data: None,
        };
        let converted = acp_error_to_agent_error(error);
        assert!(!converted.message.contains("sk-secret"));
        assert!(!converted.message.contains("tok-secret"));
    }
}
