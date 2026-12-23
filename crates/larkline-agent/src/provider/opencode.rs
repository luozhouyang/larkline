//! OpenCode provider metadata and launch specification.
//!
//! OpenCode's shared ACP path is `opencode acp`. Provider-specific launch
//! arguments and environment policy stay here; the generic ACP driver remains
//! provider-neutral. The legacy [`crate::opencode::OpenCodeAdapter`] is left
//! untouched and continues to serve existing callers.

use std::path::PathBuf;
use std::time::Duration;

use larkline_kernel::config::AgentKind;
use larkline_kernel::domain::{AgentTransport, ProviderDescriptor, ProviderId};

use crate::acp::driver::AcpDriver;
use crate::acp::runtime::{
    AcpLaunchSpec, CapabilityOverrides, DEFAULT_INITIALIZE_TIMEOUT, DEFAULT_SESSION_TIMEOUT,
};

/// Stable provider id for OpenCode.
pub const PROVIDER_ID: &str = ProviderId::OPENCODE;
/// Human-readable provider name.
pub const DISPLAY_NAME_STR: &str = "OpenCode";
/// Default executable name for OpenCode.
pub const DEFAULT_BINARY: &str = "opencode";
/// Default ACP subcommand arguments (`opencode acp`).
pub const DEFAULT_ARGS: &[&str] = &["acp"];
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
    "OPENCODE_CONFIG",
    "OPENCODE_CONFIG_DIR",
];

/// Static OpenCode provider metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenCodeProviderMetadata {
    pub provider_id: ProviderId,
    pub display_name: String,
    pub agent_kind: AgentKind,
    pub transport: AgentTransport,
    pub default_binary: String,
    pub default_args: Vec<String>,
    pub capability_source: &'static str,
}

pub fn provider_metadata() -> OpenCodeProviderMetadata {
    OpenCodeProviderMetadata {
        provider_id: ProviderId::new(PROVIDER_ID),
        display_name: DISPLAY_NAME_STR.to_string(),
        agent_kind: AgentKind::Opencode,
        transport: AgentKind::Opencode.default_transport(),
        default_binary: DEFAULT_BINARY.to_string(),
        default_args: DEFAULT_ARGS.iter().map(|arg| (*arg).to_string()).collect(),
        capability_source: "acp_initialize",
    }
}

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

/// Configuration used to build an OpenCode ACP launch spec.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenCodeProviderConfig {
    pub binary: PathBuf,
    pub args: Vec<String>,
    pub env_allowlist: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: Option<PathBuf>,
    pub initialize_timeout: Duration,
    pub session_timeout: Duration,
    pub capability_overrides: CapabilityOverrides,
}

impl Default for OpenCodeProviderConfig {
    fn default() -> Self {
        Self {
            binary: PathBuf::from(DEFAULT_BINARY),
            args: DEFAULT_ARGS.iter().map(|arg| (*arg).to_string()).collect(),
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

impl OpenCodeProviderConfig {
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

/// Build the default `opencode acp` launch spec.
pub fn launch_spec() -> AcpLaunchSpec {
    OpenCodeProviderConfig::default().launch_spec()
}

/// Build an `opencode acp` launch spec with an explicit binary path.
pub fn launch_spec_with_binary(binary: impl Into<PathBuf>) -> AcpLaunchSpec {
    OpenCodeProviderConfig::default()
        .binary(binary)
        .launch_spec()
}

/// Build an OpenCode driver over the shared ACP runtime.
pub fn driver(config: OpenCodeProviderConfig) -> AcpDriver {
    AcpDriver::new(config.launch_spec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_describes_opencode_acp() {
        let metadata = provider_metadata();
        assert_eq!(metadata.provider_id.as_str(), "opencode");
        assert_eq!(metadata.agent_kind, AgentKind::Opencode);
        assert_eq!(metadata.transport, AgentTransport::AcpStdio);
        assert_eq!(metadata.default_binary, "opencode");
        assert_eq!(metadata.default_args, vec!["acp".to_string()]);
    }

    #[test]
    fn default_launch_spec_matches_opencode_acp_command() {
        let spec = launch_spec();
        assert_eq!(spec.provider_id.as_str(), "opencode");
        assert_eq!(spec.display_name, "OpenCode");
        assert_eq!(spec.binary, PathBuf::from("opencode"));
        assert_eq!(spec.args, vec!["acp".to_string()]);
        assert_eq!(spec.initialize_timeout, DEFAULT_INITIALIZE_TIMEOUT);
        assert_eq!(spec.session_timeout, DEFAULT_SESSION_TIMEOUT);
        assert!(spec.capability_overrides.is_empty());
        let custom = OpenCodeProviderConfig::default()
            .binary("/usr/local/bin/opencode")
            .allow_env("OPENCODE_CUSTOM")
            .cwd("/tmp/project");
        let spec = custom.launch_spec();
        assert_eq!(spec.binary, PathBuf::from("/usr/local/bin/opencode"));
        assert_eq!(spec.args, vec!["acp".to_string()]);
        assert!(spec.env_allowlist.contains(&"OPENCODE_CUSTOM".to_string()));
        assert_eq!(spec.cwd, Some(PathBuf::from("/tmp/project")));
    }
}
