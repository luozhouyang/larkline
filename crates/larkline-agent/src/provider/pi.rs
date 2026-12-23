//! Pi Coding Agent provider metadata and launch specification.
//!
//! Pi Coding Agent (`pi`) is a distinct provider from Oh My Pi (`omp`). Its
//! preferred transport is ACP through a community adapter; launch arguments
//! are configurable because the adapter command/package is deployment
//! specific. Capabilities are never hardcoded here: they are derived from the
//! ACP handshake and may only be adjusted by an explicit override floor
//! supplied by configuration/verification.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;

use larkline_core::ports::agent_driver::{
    AgentDriver, AgentSessionHandle, ConfigSnapshot, DriverContext, ResumeSessionRequest,
    SendMessageRequest, SetConfigRequest, StartSessionRequest, TurnHandle,
};
use larkline_kernel::config::AgentKind;
use larkline_kernel::domain::{
    AgentCapabilities, AgentError, AgentTransport, ProviderDescriptor, ProviderId,
};

use crate::acp::driver::AcpDriver;
use crate::acp::runtime::{
    AcpLaunchSpec, AcpRuntimeConnector, CapabilityOverrides, DEFAULT_INITIALIZE_TIMEOUT,
    DEFAULT_SESSION_TIMEOUT,
};

/// Stable provider id for Pi Coding Agent.
pub const PROVIDER_ID: &str = ProviderId::PI;
/// Human-readable provider name.
pub const DISPLAY_NAME_STR: &str = "Pi Coding Agent";
/// Default executable name for the Pi Coding Agent CLI/adapter.
pub const DEFAULT_BINARY: &str = "pi";
/// Environment variables passed through to the ACP child process by default.
pub const DEFAULT_ENV_ALLOWLIST: &[&str] = &[
    "HOME",
    "PATH",
    "USER",
    "TMPDIR",
    "TEMP",
    "TMP",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
    "XDG_STATE_HOME",
];

/// Static provider metadata exported for registry/diagnostics consumers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiProviderMetadata {
    pub provider_id: ProviderId,
    pub display_name: String,
    pub agent_kind: AgentKind,
    pub transport: AgentTransport,
    pub default_binary: String,
    pub default_args: Vec<String>,
    pub capability_source: &'static str,
}

/// Provider metadata for Pi Coding Agent.
pub fn provider_metadata() -> PiProviderMetadata {
    PiProviderMetadata {
        provider_id: ProviderId::new(PROVIDER_ID),
        display_name: DISPLAY_NAME_STR.to_string(),
        agent_kind: AgentKind::Pi,
        transport: AgentKind::Pi.default_transport(),
        default_binary: DEFAULT_BINARY.to_string(),
        default_args: Vec::new(),
        capability_source: "acp_initialize",
    }
}

/// Provider descriptor for a launch spec (transport is always ACP stdio).
pub fn provider_descriptor(spec: &AcpLaunchSpec) -> ProviderDescriptor {
    ProviderDescriptor {
        id: ProviderId::new(PROVIDER_ID),
        display_name: if spec.display_name.trim().is_empty() {
            DISPLAY_NAME_STR.to_string()
        } else {
            spec.display_name.clone()
        },
        version: None,
        transport: AgentTransport::AcpStdio,
        binary: spec.binary.clone(),
    }
}

/// Configuration used to build a Pi Coding Agent ACP launch spec.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiProviderConfig {
    pub binary: PathBuf,
    pub args: Vec<String>,
    pub env_allowlist: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: Option<PathBuf>,
    pub initialize_timeout: Duration,
    pub session_timeout: Duration,
    /// Explicit capability overrides supplied only after out-of-band
    /// confirmation; empty means "use the ACP handshake result only".
    pub capability_overrides: CapabilityOverrides,
}

impl Default for PiProviderConfig {
    fn default() -> Self {
        Self {
            binary: PathBuf::from(DEFAULT_BINARY),
            args: Vec::new(),
            env_allowlist: DEFAULT_ENV_ALLOWLIST
                .iter()
                .map(|name| (*name).to_string())
                .collect(),
            env: Vec::new(),
            cwd: None,
            initialize_timeout: DEFAULT_INITIALIZE_TIMEOUT,
            session_timeout: DEFAULT_SESSION_TIMEOUT,
            capability_overrides: CapabilityOverrides::default(),
        }
    }
}

impl PiProviderConfig {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn binary(mut self, binary: impl Into<PathBuf>) -> Self {
        self.binary = binary.into();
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

    /// Alias for [`Self::capability_overrides`] emphasizing that explicit
    /// overrides form the only provider-confirmed capability floor.
    pub fn capability_override_floor(self, overrides: CapabilityOverrides) -> Self {
        self.capability_overrides(overrides)
    }

    pub fn launch_spec(&self) -> AcpLaunchSpec {
        AcpLaunchSpec {
            provider_id: ProviderId::new(PROVIDER_ID),
            display_name: DISPLAY_NAME_STR.to_string(),
            binary: self.binary.clone(),
            args: self.args.clone(),
            env_allowlist: self.env_allowlist.clone(),
            env: self.env.clone(),
            cwd: self.cwd.clone(),
            initialize_timeout: self.initialize_timeout,
            session_timeout: self.session_timeout,
            capability_overrides: self.capability_overrides.clone(),
        }
    }

    pub fn descriptor(&self) -> ProviderDescriptor {
        provider_descriptor(&self.launch_spec())
    }
}

/// Build the default Pi Coding Agent launch spec.
pub fn launch_spec() -> AcpLaunchSpec {
    PiProviderConfig::default().launch_spec()
}

/// Build a launch spec from an explicit binary path.
pub fn launch_spec_with_binary(binary: impl Into<PathBuf>) -> AcpLaunchSpec {
    PiProviderConfig::default().binary(binary).launch_spec()
}

/// Build a Pi Coding Agent driver using the shared ACP driver.
pub fn driver(config: PiProviderConfig) -> AcpDriver {
    AcpDriver::new(config.launch_spec())
}

/// Pi Coding Agent provider handle suitable for registry/factory wiring.
pub struct PiProvider {
    driver: AcpDriver,
}

impl std::fmt::Debug for PiProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PiProvider")
            .field("driver", &self.driver)
            .finish()
    }
}

impl PiProvider {
    pub fn new(config: PiProviderConfig) -> Self {
        Self {
            driver: AcpDriver::new(config.launch_spec()),
        }
    }

    pub fn with_connector(
        config: PiProviderConfig,
        connector: Arc<dyn AcpRuntimeConnector>,
    ) -> Self {
        Self {
            driver: AcpDriver::with_connector(config.launch_spec(), connector),
        }
    }

    pub fn from_launch_spec(spec: AcpLaunchSpec) -> Self {
        Self {
            driver: AcpDriver::new(spec),
        }
    }

    pub fn launch_spec(&self) -> &AcpLaunchSpec {
        self.driver.launch_spec()
    }

    pub fn driver(&self) -> &AcpDriver {
        &self.driver
    }

    pub fn into_driver(self) -> AcpDriver {
        self.driver
    }

    pub fn provider_descriptor(&self) -> ProviderDescriptor {
        provider_descriptor(self.launch_spec())
    }
}

#[async_trait]
impl AgentDriver for PiProvider {
    async fn describe(&self) -> Result<ProviderDescriptor, AgentError> {
        self.driver.describe().await
    }

    async fn capabilities(&self, context: &DriverContext) -> Result<AgentCapabilities, AgentError> {
        self.driver.capabilities(context).await
    }

    async fn start_session(
        &self,
        request: StartSessionRequest,
    ) -> Result<AgentSessionHandle, AgentError> {
        self.driver.start_session(request).await
    }

    async fn resume_session(
        &self,
        request: ResumeSessionRequest,
    ) -> Result<AgentSessionHandle, AgentError> {
        self.driver.resume_session(request).await
    }

    async fn end_session(&self, session: &AgentSessionHandle) -> Result<(), AgentError> {
        self.driver.end_session(session).await
    }

    async fn send_message(
        &self,
        session: &AgentSessionHandle,
        request: SendMessageRequest,
    ) -> Result<TurnHandle, AgentError> {
        self.driver.send_message(session, request).await
    }

    async fn cancel_turn(
        &self,
        session: &AgentSessionHandle,
        turn: &TurnHandle,
    ) -> Result<(), AgentError> {
        self.driver.cancel_turn(session, turn).await
    }

    async fn respond_permission(
        &self,
        session: &AgentSessionHandle,
        request_id: &str,
        decision: larkline_kernel::domain::PermissionDecision,
        provider_option_id: Option<String>,
    ) -> Result<(), AgentError> {
        self.driver
            .respond_permission(session, request_id, decision, provider_option_id)
            .await
    }

    async fn respond_question(
        &self,
        session: &AgentSessionHandle,
        response: larkline_kernel::domain::interaction::QuestionResponse,
    ) -> Result<(), AgentError> {
        self.driver.respond_question(session, response).await
    }

    async fn set_config(
        &self,
        session: &AgentSessionHandle,
        request: SetConfigRequest,
    ) -> Result<ConfigSnapshot, AgentError> {
        self.driver.set_config(session, request).await
    }

    async fn shutdown(&self) -> Result<(), AgentError> {
        self.driver.shutdown().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_uses_distinct_pi_provider_id_and_acp_transport() {
        let metadata = provider_metadata();
        assert_eq!(metadata.provider_id.as_str(), "pi");
        assert_eq!(metadata.provider_id, ProviderId::new("pi"));
        assert_ne!(metadata.provider_id, ProviderId::new(ProviderId::OMP));
        assert_eq!(metadata.agent_kind, AgentKind::Pi);
        assert_eq!(metadata.transport, AgentTransport::AcpStdio);
        assert_eq!(metadata.default_binary, "pi");
        assert_eq!(metadata.capability_source, "acp_initialize");
    }

    #[test]
    fn default_launch_spec_is_configurable_and_does_not_hardcode_overrides() {
        let spec = launch_spec();
        assert_eq!(spec.provider_id.as_str(), "pi");
        assert_eq!(spec.display_name, "Pi Coding Agent");
        assert_eq!(spec.binary, PathBuf::from("pi"));
        assert!(spec.args.is_empty());
        assert_eq!(spec.initialize_timeout, DEFAULT_INITIALIZE_TIMEOUT);
        assert_eq!(spec.session_timeout, DEFAULT_SESSION_TIMEOUT);
        assert!(spec.capability_overrides.is_empty());
        assert!(spec.env_allowlist.contains(&"PATH".to_string()));

        let configured = PiProviderConfig::default()
            .binary("/opt/pi-acp")
            .args(["acp", "--stdio"])
            .env("PI_AGENT_MODE", "acp")
            .allow_env("PI_HOME")
            .cwd("/work")
            .capability_override_floor(CapabilityOverrides {
                thinking: Some(larkline_kernel::domain::CapabilitySupport::Supported),
                ..CapabilityOverrides::default()
            });
        let spec = configured.launch_spec();
        assert_eq!(spec.binary, PathBuf::from("/opt/pi-acp"));
        assert_eq!(spec.args, vec!["acp".to_string(), "--stdio".to_string()]);
        assert!(
            spec.env
                .iter()
                .any(|(k, v)| k == "PI_AGENT_MODE" && v == "acp")
        );
        assert!(spec.env_allowlist.contains(&"PI_HOME".to_string()));
        assert_eq!(spec.cwd, Some(PathBuf::from("/work")));
        assert_eq!(
            spec.capability_overrides.thinking,
            Some(larkline_kernel::domain::CapabilitySupport::Supported)
        );
        assert_eq!(configured.descriptor().transport, AgentTransport::AcpStdio);
    }

    #[test]
    fn provider_exposes_driver_and_descriptor() {
        let config = PiProviderConfig::default().binary("/opt/pi");
        let provider = PiProvider::new(config);
        assert_eq!(provider.launch_spec().provider_id.as_str(), "pi");
        assert_eq!(provider.provider_descriptor().id.as_str(), "pi");
        assert_eq!(
            provider.driver().launch_spec().binary,
            PathBuf::from("/opt/pi")
        );
    }
}
