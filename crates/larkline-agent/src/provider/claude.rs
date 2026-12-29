//! Claude Code provider launch/config spec and factory-facing constructor.

use std::path::PathBuf;

use larkline_kernel::config::AgentKind;
use larkline_kernel::domain::AgentCapabilities;
use larkline_kernel::domain::ProviderId;
use larkline_kernel::domain::permission::ClaudePermissionMode;
use larkline_kernel::domain::runtime::{AgentTransport, ProviderDescriptor};

use crate::native::claude::{
    CLAUDE_PROVIDER_ID, ClaudeNativeConfig, ClaudeNativeDriver, claude_capabilities,
};

pub const PROVIDER_ID: &str = CLAUDE_PROVIDER_ID;
pub const DISPLAY_NAME_STR: &str = "Claude Code";
pub const DEFAULT_BINARY: &str = "claude";

/// Static provider metadata exported for registry/diagnostics consumers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeProviderMetadata {
    pub provider_id: ProviderId,
    pub display_name: String,
    pub agent_kind: AgentKind,
    pub transport: AgentTransport,
    pub default_binary: String,
    pub default_args: Vec<String>,
    pub capability_source: &'static str,
}

pub fn provider_metadata() -> ClaudeProviderMetadata {
    ClaudeProviderMetadata {
        provider_id: ProviderId::new(PROVIDER_ID),
        display_name: DISPLAY_NAME_STR.to_string(),
        agent_kind: AgentKind::Claude,
        transport: AgentKind::Claude.default_transport(),
        default_binary: DEFAULT_BINARY.to_string(),
        default_args: Vec::new(),
        capability_source: "static_tables+native_stream_json",
    }
}

pub fn launch_spec() -> ClaudeLaunchSpec {
    ClaudeLaunchSpec::default()
}

pub fn launch_spec_with_binary(binary: impl Into<PathBuf>) -> ClaudeLaunchSpec {
    ClaudeLaunchSpec::default().with_binary(binary)
}

pub fn driver(config: ClaudeNativeConfig) -> ClaudeNativeDriver {
    ClaudeNativeDriver::new(config)
}

/// Serializable-style launch description used by the provider registry/factory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeLaunchSpec {
    pub provider_id: ProviderId,
    pub display_name: String,
    pub binary: PathBuf,
    /// Extra CLI arguments appended after the generated Claude arguments.
    pub args: Vec<String>,
    pub approvals: bool,
    pub permission_mode: Option<ClaudePermissionMode>,
    pub transport: AgentTransport,
}

impl Default for ClaudeLaunchSpec {
    fn default() -> Self {
        Self {
            provider_id: ProviderId::new(PROVIDER_ID),
            display_name: AgentKind::Claude.display_name().into(),
            binary: PathBuf::from("claude"),
            args: Vec::new(),
            approvals: true,
            permission_mode: None,
            transport: AgentTransport::NativeStdio,
        }
    }
}

impl ClaudeLaunchSpec {
    pub fn from_config(config: &ClaudeNativeConfig) -> Self {
        Self {
            provider_id: ProviderId::new(PROVIDER_ID),
            display_name: AgentKind::Claude.display_name().into(),
            binary: config.binary.clone(),
            args: config.extra_args.clone(),
            approvals: config.approvals,
            permission_mode: config.permission_mode,
            transport: config.transport,
        }
    }

    pub fn to_config(&self) -> ClaudeNativeConfig {
        ClaudeNativeConfig {
            binary: self.binary.clone(),
            extra_args: self.args.clone(),
            approvals: self.approvals,
            permission_mode: self.permission_mode,
            transport: self.transport,
        }
    }

    pub fn with_binary(mut self, binary: impl Into<PathBuf>) -> Self {
        self.binary = binary.into();
        self
    }

    pub fn with_args(mut self, args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.args = args.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_permission_mode(mut self, mode: ClaudePermissionMode) -> Self {
        self.permission_mode = Some(mode);
        self
    }

    pub fn with_approvals(mut self, approvals: bool) -> Self {
        self.approvals = approvals;
        self
    }

    pub fn descriptor(&self) -> ProviderDescriptor {
        ProviderDescriptor {
            id: self.provider_id.clone(),
            display_name: self.display_name.clone(),
            version: None,
            transport: self.transport,
            binary: self.binary.clone(),
        }
    }
}

/// Factory-facing Claude provider bundle.
#[derive(Debug, Clone, Default)]
pub struct ClaudeProvider {
    launch: ClaudeLaunchSpec,
}

impl ClaudeProvider {
    pub fn new(launch: ClaudeLaunchSpec) -> Self {
        Self { launch }
    }

    pub fn with_binary(mut self, binary: impl Into<PathBuf>) -> Self {
        self.launch = self.launch.with_binary(binary);
        self
    }

    pub fn with_args(mut self, args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.launch = self.launch.with_args(args);
        self
    }

    pub fn with_permission_mode(mut self, mode: ClaudePermissionMode) -> Self {
        self.launch = self.launch.with_permission_mode(mode);
        self
    }

    pub fn with_approvals(mut self, approvals: bool) -> Self {
        self.launch = self.launch.with_approvals(approvals);
        self
    }

    pub fn launch_spec(&self) -> &ClaudeLaunchSpec {
        &self.launch
    }

    pub fn config(&self) -> ClaudeNativeConfig {
        self.launch.to_config()
    }

    pub fn descriptor(&self) -> ProviderDescriptor {
        self.launch.descriptor()
    }

    pub fn transport(&self) -> AgentTransport {
        self.launch.transport
    }

    pub fn capabilities(&self) -> AgentCapabilities {
        claude_capabilities(larkline_i18n::Localizer::default())
    }

    pub fn driver(&self) -> ClaudeNativeDriver {
        ClaudeNativeDriver::new(self.config())
    }

    pub fn into_driver(self) -> ClaudeNativeDriver {
        ClaudeNativeDriver::new(self.launch.to_config())
    }
}

pub fn claude_launch_spec(config: &ClaudeNativeConfig) -> ClaudeLaunchSpec {
    ClaudeLaunchSpec::from_config(config)
}

pub fn claude_provider(config: ClaudeNativeConfig) -> ClaudeProvider {
    ClaudeProvider::new(ClaudeLaunchSpec::from_config(&config))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_spec_round_trips_binary_args_and_descriptor() {
        let config = ClaudeNativeConfig::default()
            .with_binary("/custom/claude")
            .with_args(["--debug"]);
        let spec = claude_launch_spec(&config);
        assert_eq!(spec.provider_id.as_str(), "claude");
        assert_eq!(spec.binary, PathBuf::from("/custom/claude"));
        assert_eq!(spec.args, vec!["--debug"]);
        assert_eq!(spec.transport, AgentTransport::NativeStdio);
        assert_eq!(spec.to_config().extra_args, vec!["--debug"]);

        let provider = ClaudeProvider::default()
            .with_binary("/override/claude")
            .with_args(["--verbose"])
            .with_permission_mode(ClaudePermissionMode::Plan);
        let launch = provider.launch_spec();
        assert_eq!(launch.binary, PathBuf::from("/override/claude"));
        assert_eq!(launch.args, vec!["--verbose"]);
        assert_eq!(launch.permission_mode, Some(ClaudePermissionMode::Plan));
        let descriptor = provider.descriptor();
        assert_eq!(descriptor.id.as_str(), "claude");
        assert_eq!(descriptor.display_name, "Claude Code");
        assert_eq!(descriptor.transport, AgentTransport::NativeStdio);
        assert_eq!(provider.transport(), AgentTransport::NativeStdio);
        assert!(provider.capabilities().session_resume);
        let driver = provider.into_driver();
        assert_eq!(driver.provider().binary, PathBuf::from("/override/claude"));
    }
}
