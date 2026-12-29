//! Pi Coding Agent provider metadata and native RPC launch configuration.
//!
//! Pi Coding Agent (`pi`) is a distinct provider from Oh My Pi (`omp`). Pi
//! 1.x exposes a long-lived JSONL RPC mode (`pi --mode rpc`); it does not
//! expose an ACP endpoint. This module builds the native RPC driver and
//! reports the provider metadata used by diagnostics and factory wiring.

use std::path::PathBuf;

use async_trait::async_trait;
use larkline_contract::ports::agent_driver::{
    AgentDriver, AgentSessionHandle, ConfigSnapshot, DriverContext, ResumeSessionRequest,
    SendMessageRequest, SetConfigRequest, StartSessionRequest, TurnHandle,
};
use larkline_kernel::config::AgentKind;
use larkline_kernel::domain::{
    AgentCapabilities, AgentError, AgentTransport, ProviderDescriptor, ProviderId,
};

use crate::native::pi::{PiNativeConfig, PiNativeDriver, pi_capabilities};

/// Stable provider id for Pi Coding Agent.
pub const PROVIDER_ID: &str = ProviderId::PI;
/// Human-readable provider name.
pub const DISPLAY_NAME_STR: &str = "Pi Coding Agent";
/// Default executable name for the Pi Coding Agent CLI.
pub const DEFAULT_BINARY: &str = "pi";
/// Default RPC launch arguments for Pi 1.x.
pub const DEFAULT_ARGS: &[&str] = &["--mode", "rpc"];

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
        transport: AgentTransport::NativeJsonRpc,
        default_binary: DEFAULT_BINARY.to_string(),
        default_args: DEFAULT_ARGS.iter().map(|arg| (*arg).to_string()).collect(),
        capability_source: "pi_rpc",
    }
}

/// Configuration used to build a Pi Coding Agent RPC driver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiProviderConfig {
    pub binary: PathBuf,
    /// Additional CLI arguments appended after `--mode rpc` and model/session flags.
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
}

impl Default for PiProviderConfig {
    fn default() -> Self {
        Self {
            binary: PathBuf::from(DEFAULT_BINARY),
            args: Vec::new(),
            cwd: None,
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

    pub fn cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    pub fn native_config(&self) -> PiNativeConfig {
        PiNativeConfig {
            binary: self.binary.clone(),
            args: self.args.clone(),
            cwd: self.cwd.clone(),
            ..PiNativeConfig::default()
        }
    }

    pub fn descriptor(&self) -> ProviderDescriptor {
        self.native_config().descriptor()
    }
}

/// Build a Pi Coding Agent driver using the native RPC protocol.
pub fn driver(config: PiProviderConfig) -> PiNativeDriver {
    PiNativeDriver::new(config.native_config())
}

/// Pi Coding Agent provider handle suitable for registry/factory wiring.
pub struct PiProvider {
    driver: PiNativeDriver,
}

impl std::fmt::Debug for PiProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PiProvider")
            .field("driver", &self.driver.config().binary)
            .finish()
    }
}

impl PiProvider {
    pub fn new(config: PiProviderConfig) -> Self {
        Self {
            driver: PiNativeDriver::new(config.native_config()),
        }
    }

    pub fn config(&self) -> &PiNativeConfig {
        self.driver.config()
    }

    pub fn driver(&self) -> &PiNativeDriver {
        &self.driver
    }

    pub fn into_driver(self) -> PiNativeDriver {
        self.driver
    }

    pub fn provider_descriptor(&self) -> ProviderDescriptor {
        self.driver.config().descriptor()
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

/// Capability snapshot for Pi RPC.
pub fn capabilities() -> AgentCapabilities {
    pi_capabilities(larkline_i18n::Localizer::default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_uses_distinct_pi_provider_id_and_rpc_transport() {
        let metadata = provider_metadata();
        assert_eq!(metadata.provider_id.as_str(), "pi");
        assert_eq!(metadata.provider_id, ProviderId::new("pi"));
        assert_ne!(metadata.provider_id, ProviderId::new(ProviderId::OMP));
        assert_eq!(metadata.agent_kind, AgentKind::Pi);
        assert_eq!(metadata.transport, AgentTransport::NativeJsonRpc);
        assert_eq!(metadata.default_binary, "pi");
        assert_eq!(metadata.default_args, vec!["--mode", "rpc"]);
        assert_eq!(metadata.capability_source, "pi_rpc");
    }

    #[test]
    fn default_launch_spec_is_configurable() {
        let config = PiProviderConfig::default()
            .binary("/opt/pi")
            .args(["--agent-dir", "/tmp/pi"])
            .cwd("/work");
        let native = config.native_config();
        assert_eq!(native.binary, PathBuf::from("/opt/pi"));
        assert_eq!(
            native.args,
            vec!["--agent-dir".to_string(), "/tmp/pi".to_string()]
        );
        assert_eq!(native.cwd, Some(PathBuf::from("/work")));
        assert_eq!(config.descriptor().transport, AgentTransport::NativeJsonRpc);
    }

    #[test]
    fn provider_exposes_driver_and_descriptor() {
        let config = PiProviderConfig::default().binary("/opt/pi");
        let provider = PiProvider::new(config);
        assert_eq!(provider.provider_descriptor().id.as_str(), "pi");
        assert_eq!(provider.driver().config().binary, PathBuf::from("/opt/pi"));
        assert!(capabilities().streaming);
    }
}
