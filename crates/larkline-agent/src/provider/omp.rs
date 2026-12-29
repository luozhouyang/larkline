//! Oh My Pi (OMP) provider launch/config spec and factory constructor.
//!
//! OMP is registered under its own `omp` provider id. Modern OMP releases
//! speak ACP (`omp --mode acp`), which is the default transport; the legacy
//! native JSONL config remains available for explicit `native_stdio` opt-in
//! and backwards-compatible embedding.

use std::path::PathBuf;

use larkline_kernel::domain::AgentCapabilities;
use larkline_kernel::domain::ProviderId;
use larkline_kernel::domain::runtime::{AgentTransport, ProviderDescriptor};

use crate::native::omp::{OMP_PROVIDER_ID, OmpNativeConfig, OmpNativeDriver, omp_capabilities};

pub const PROVIDER_ID: &str = OMP_PROVIDER_ID;
pub const DISPLAY_NAME_STR: &str = "Oh My Pi";
pub const DEFAULT_BINARY: &str = "omp";
/// Static provider metadata exported for registry/diagnostics consumers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OmpProviderMetadata {
    pub provider_id: ProviderId,
    pub display_name: String,
    pub transport: AgentTransport,
    pub default_binary: String,
    pub default_args: Vec<String>,
    pub capability_source: &'static str,
}

pub fn provider_metadata() -> OmpProviderMetadata {
    let definition = larkline_kernel::provider_catalog::ProviderCatalog::builtin()
        .get(&ProviderId::new(PROVIDER_ID));
    OmpProviderMetadata {
        provider_id: ProviderId::new(PROVIDER_ID),
        display_name: DISPLAY_NAME_STR.to_string(),
        transport: definition
            .map(|definition| definition.transport)
            .unwrap_or(AgentTransport::AcpStdio),
        default_binary: DEFAULT_BINARY.to_string(),
        default_args: definition
            .map(|definition| definition.default_args.clone())
            .unwrap_or_default(),
        capability_source: "acp_initialize",
    }
}

pub fn launch_spec() -> OmpLaunchSpec {
    OmpLaunchSpec::default()
}

pub fn launch_spec_with_binary(binary: impl Into<PathBuf>) -> OmpLaunchSpec {
    OmpLaunchSpec::default().with_binary(binary)
}

/// Legacy native JSONL driver constructor.
pub fn driver(config: OmpNativeConfig) -> OmpNativeDriver {
    OmpNativeDriver::new(config)
}

/// Serializable-style launch description used by the provider registry/factory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OmpLaunchSpec {
    pub provider_id: ProviderId,
    pub display_name: String,
    pub binary: PathBuf,
    /// Base CLI arguments for new sessions.
    pub args: Vec<String>,
    /// Extra arguments appended when resuming a known session (`{session_id}`
    /// placeholder is substituted).
    pub resume_args: Vec<String>,
    pub transport: AgentTransport,
}

impl Default for OmpLaunchSpec {
    fn default() -> Self {
        let config = OmpNativeConfig::default();
        Self {
            provider_id: ProviderId::new(PROVIDER_ID),
            display_name: ProviderId::new("omp").display_name(),
            binary: config.binary,
            args: config.args,
            resume_args: config.resume_args,
            transport: config.transport,
        }
    }
}

impl OmpLaunchSpec {
    pub fn from_config(config: &OmpNativeConfig) -> Self {
        Self {
            provider_id: ProviderId::new(PROVIDER_ID),
            display_name: ProviderId::new("omp").display_name(),
            binary: config.binary.clone(),
            args: config.args.clone(),
            resume_args: config.resume_args.clone(),
            transport: config.transport,
        }
    }

    pub fn to_config(&self) -> OmpNativeConfig {
        OmpNativeConfig {
            binary: self.binary.clone(),
            args: self.args.clone(),
            resume_args: self.resume_args.clone(),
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

    pub fn with_resume_args(mut self, args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.resume_args = args.into_iter().map(Into::into).collect();
        self
    }

    pub fn descriptor(&self) -> ProviderDescriptor {
        ProviderDescriptor {
            id: self.provider_id,
            display_name: self.display_name.clone(),
            version: None,
            transport: self.transport,
            binary: self.binary.clone(),
        }
    }
}

/// Factory-facing OMP provider bundle.
#[derive(Debug, Clone, Default)]
pub struct OmpProvider {
    launch: OmpLaunchSpec,
}

impl OmpProvider {
    pub fn new(launch: OmpLaunchSpec) -> Self {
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

    pub fn with_resume_args(mut self, args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.launch = self.launch.with_resume_args(args);
        self
    }

    pub fn launch_spec(&self) -> &OmpLaunchSpec {
        &self.launch
    }

    pub fn config(&self) -> OmpNativeConfig {
        self.launch.to_config()
    }

    pub fn descriptor(&self) -> ProviderDescriptor {
        self.launch.descriptor()
    }

    pub fn transport(&self) -> AgentTransport {
        self.launch.transport
    }

    pub fn capabilities(&self) -> AgentCapabilities {
        omp_capabilities(larkline_i18n::Localizer::default())
    }

    pub fn driver(&self) -> OmpNativeDriver {
        OmpNativeDriver::new(self.config())
    }

    pub fn into_driver(self) -> OmpNativeDriver {
        OmpNativeDriver::new(self.launch.to_config())
    }
}

pub fn omp_launch_spec(config: &OmpNativeConfig) -> OmpLaunchSpec {
    OmpLaunchSpec::from_config(config)
}

pub fn omp_provider(config: OmpNativeConfig) -> OmpProvider {
    OmpProvider::new(OmpLaunchSpec::from_config(&config))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn omp_provider_is_independent_from_pi_and_uses_native_stdio() {
        assert_eq!(PROVIDER_ID, "omp");
        assert_ne!(PROVIDER_ID, ProviderId::PI);

        let provider = OmpProvider::default()
            .with_binary("/opt/omp")
            .with_args(["--jsonl", "--debug"])
            .with_resume_args(["--resume", "{session_id}"]);
        let spec = provider.launch_spec();
        assert_eq!(spec.provider_id.as_str(), "omp");
        assert_eq!(spec.display_name, "Oh My Pi");
        assert_eq!(spec.binary, PathBuf::from("/opt/omp"));
        assert_eq!(spec.args, vec!["--jsonl", "--debug"]);
        assert_eq!(spec.transport, AgentTransport::NativeStdio);
        assert_eq!(
            spec.to_config().resolved_args(Some("s-1")),
            vec!["--jsonl", "--debug", "--resume", "s-1"]
        );

        let descriptor = provider.descriptor();
        assert_eq!(descriptor.id.as_str(), "omp");
        assert_eq!(descriptor.transport, AgentTransport::NativeStdio);
        assert_eq!(descriptor.binary, PathBuf::from("/opt/omp"));

        let caps = provider.capabilities();
        assert_eq!(caps.agent, ProviderId::new("omp"));
        assert_eq!(
            caps.thinking,
            larkline_kernel::domain::capabilities::CapabilitySupport::Unknown
        );
        assert!(!caps.permission_requests);
        assert!(caps.native_extensions.contains(&"omp.experimental".into()));

        let driver = provider.into_driver();
        assert_eq!(driver.config().binary, PathBuf::from("/opt/omp"));
    }

    #[test]
    fn omp_launch_spec_defaults_round_trip() {
        let spec = OmpLaunchSpec::default();
        assert_eq!(spec.args, vec!["--jsonl"]);
        assert_eq!(spec.resume_args, vec!["--resume", "{session_id}"]);
        let config = spec.to_config();
        assert_eq!(OmpLaunchSpec::from_config(&config), spec);
        let provider = omp_provider(config);
        assert_eq!(provider.transport(), AgentTransport::NativeStdio);
    }
}
