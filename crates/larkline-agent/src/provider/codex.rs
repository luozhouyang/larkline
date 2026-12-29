//! Codex provider launch/config spec and factory-facing constructor.

use std::path::PathBuf;

use larkline_kernel::config::AgentKind;
use larkline_kernel::domain::AgentCapabilities;
use larkline_kernel::domain::ProviderId;
use larkline_kernel::domain::runtime::{AgentTransport, ProviderDescriptor};

use crate::native::codex::{
    CODEX_PROVIDER_ID, CodexNativeConfig, CodexNativeDriver, CodexNativeMode, codex_capabilities,
};

pub const PROVIDER_ID: &str = CODEX_PROVIDER_ID;
pub const DISPLAY_NAME_STR: &str = "Codex";
pub const DEFAULT_BINARY: &str = "codex";

/// Static provider metadata exported for registry/diagnostics consumers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexProviderMetadata {
    pub provider_id: ProviderId,
    pub display_name: String,
    pub agent_kind: AgentKind,
    pub transport: AgentTransport,
    pub default_binary: String,
    pub default_args: Vec<String>,
    pub capability_source: &'static str,
}

pub fn provider_metadata() -> CodexProviderMetadata {
    CodexProviderMetadata {
        provider_id: ProviderId::new(PROVIDER_ID),
        display_name: DISPLAY_NAME_STR.to_string(),
        agent_kind: AgentKind::Codex,
        transport: AgentKind::Codex.default_transport(),
        default_binary: DEFAULT_BINARY.to_string(),
        default_args: vec!["exec".into(), "--json".into()],
        capability_source: "static_tables+native_exec_json+app_server",
    }
}

pub fn launch_spec() -> CodexLaunchSpec {
    CodexLaunchSpec::default()
}

pub fn launch_spec_with_binary(binary: impl Into<PathBuf>) -> CodexLaunchSpec {
    CodexLaunchSpec::default().with_binary(binary)
}

pub fn driver(config: CodexNativeConfig) -> CodexNativeDriver {
    CodexNativeDriver::new(config)
}

/// Serializable-style launch description used by the provider registry/factory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexLaunchSpec {
    pub provider_id: ProviderId,
    pub display_name: String,
    pub binary: PathBuf,
    /// Extra CLI arguments appended after the generated arguments.
    pub args: Vec<String>,
    pub approvals: bool,
    /// Explicit native mode; `None` keeps the default approval/sandbox selection.
    pub mode: Option<CodexNativeMode>,
    pub transport: AgentTransport,
}

impl Default for CodexLaunchSpec {
    fn default() -> Self {
        Self {
            provider_id: ProviderId::new(PROVIDER_ID),
            display_name: AgentKind::Codex.display_name().into(),
            binary: PathBuf::from("codex"),
            args: Vec::new(),
            approvals: true,
            mode: None,
            transport: AgentTransport::NativeStdio,
        }
    }
}

impl CodexLaunchSpec {
    pub fn from_config(config: &CodexNativeConfig) -> Self {
        Self {
            provider_id: ProviderId::new(PROVIDER_ID),
            display_name: AgentKind::Codex.display_name().into(),
            binary: config.binary.clone(),
            args: config.extra_args.clone(),
            approvals: config.approvals,
            mode: config.mode,
            transport: config.descriptor().transport,
        }
    }

    pub fn to_config(&self) -> CodexNativeConfig {
        CodexNativeConfig {
            binary: self.binary.clone(),
            extra_args: self.args.clone(),
            approvals: self.approvals,
            mode: self.mode,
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

    pub fn with_mode(mut self, mode: CodexNativeMode) -> Self {
        self.mode = Some(mode);
        self.transport = mode.transport();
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

/// Factory-facing Codex provider bundle.
#[derive(Debug, Clone, Default)]
pub struct CodexProvider {
    launch: CodexLaunchSpec,
}

impl CodexProvider {
    pub fn new(launch: CodexLaunchSpec) -> Self {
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

    pub fn with_mode(mut self, mode: CodexNativeMode) -> Self {
        self.launch = self.launch.with_mode(mode);
        self
    }

    pub fn with_approvals(mut self, approvals: bool) -> Self {
        self.launch = self.launch.with_approvals(approvals);
        self
    }

    pub fn launch_spec(&self) -> &CodexLaunchSpec {
        &self.launch
    }

    pub fn config(&self) -> CodexNativeConfig {
        self.launch.to_config()
    }

    pub fn descriptor(&self) -> ProviderDescriptor {
        self.launch.descriptor()
    }

    pub fn transport(&self) -> AgentTransport {
        self.launch.transport
    }

    pub fn capabilities(&self) -> AgentCapabilities {
        codex_capabilities(larkline_i18n::Localizer::default())
    }

    pub fn driver(&self) -> CodexNativeDriver {
        CodexNativeDriver::new(self.config())
    }

    pub fn into_driver(self) -> CodexNativeDriver {
        CodexNativeDriver::new(self.launch.to_config())
    }
}

pub fn codex_launch_spec(config: &CodexNativeConfig) -> CodexLaunchSpec {
    CodexLaunchSpec::from_config(config)
}

pub fn codex_provider(config: CodexNativeConfig) -> CodexProvider {
    CodexProvider::new(CodexLaunchSpec::from_config(&config))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_spec_models_explicit_exec_and_app_server_modes() {
        let exec = CodexProvider::default()
            .with_binary("/custom/codex")
            .with_args(["--color", "never"])
            .with_mode(CodexNativeMode::ExecJson);
        let spec = exec.launch_spec();
        assert_eq!(spec.provider_id.as_str(), "codex");
        assert_eq!(spec.binary, PathBuf::from("/custom/codex"));
        assert_eq!(spec.args, vec!["--color", "never"]);
        assert_eq!(spec.mode, Some(CodexNativeMode::ExecJson));
        assert_eq!(spec.transport, AgentTransport::NativeStdio);
        assert_eq!(exec.descriptor().transport, AgentTransport::NativeStdio);
        assert_eq!(exec.descriptor().display_name, "Codex");

        let app_server = CodexProvider::default().with_mode(CodexNativeMode::AppServer);
        assert_eq!(
            app_server.launch_spec().transport,
            AgentTransport::NativeJsonRpc
        );
        assert_eq!(
            app_server.descriptor().transport,
            AgentTransport::NativeJsonRpc
        );
        assert_eq!(app_server.config().mode, Some(CodexNativeMode::AppServer));

        let auto = codex_provider(CodexNativeConfig::default());
        assert_eq!(auto.launch_spec().mode, None);
        assert_eq!(auto.descriptor().transport, AgentTransport::NativeStdio);
        assert!(auto.capabilities().has_model("gpt-5-codex"));
        let driver = auto.into_driver();
        assert_eq!(driver.provider().binary, PathBuf::from("codex"));
    }
}
