//! OpenCode provider metadata and catalog-backed ACP launch helper.
//!
//! OpenCode speaks ACP via `opencode acp`. Launch defaults (binary, args,
//! environment allowlist/prefixes, capability baseline) live in the kernel
//! provider catalog; this module only re-exports the stable metadata constants
//! and offers a convenience launch-spec builder for embedders/tests.

use std::path::PathBuf;

use larkline_kernel::domain::{AgentTransport, ProviderId};
use larkline_kernel::provider_catalog::ProviderCatalog;

use crate::acp::runtime::AcpLaunchSpec;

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
    pub transport: AgentTransport,
    pub default_binary: String,
    pub default_args: Vec<String>,
    pub capability_source: &'static str,
}

pub fn provider_metadata() -> OpenCodeProviderMetadata {
    OpenCodeProviderMetadata {
        provider_id: ProviderId::new(PROVIDER_ID),
        display_name: DISPLAY_NAME_STR.to_string(),
        transport: ProviderId::new("opencode").default_transport(),
        default_binary: DEFAULT_BINARY.to_string(),
        default_args: DEFAULT_ARGS.iter().map(|arg| (*arg).to_string()).collect(),
        capability_source: "acp_initialize",
    }
}

fn catalog_launch_spec(binary: PathBuf) -> AcpLaunchSpec {
    let definition = ProviderCatalog::builtin()
        .get(&ProviderId::new(PROVIDER_ID))
        .expect("builtin opencode definition");
    AcpLaunchSpec::from_definition(definition, binary, definition.default_args.clone())
}

/// Build the default `opencode acp` launch spec from the catalog definition.
pub fn launch_spec() -> AcpLaunchSpec {
    catalog_launch_spec(PathBuf::from(DEFAULT_BINARY))
}

/// Build an `opencode acp` launch spec with an explicit binary path.
pub fn launch_spec_with_binary(binary: impl Into<PathBuf>) -> AcpLaunchSpec {
    catalog_launch_spec(binary.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_describes_opencode_acp() {
        let metadata = provider_metadata();
        assert_eq!(metadata.provider_id.as_str(), "opencode");
        assert_eq!(metadata.provider_id, ProviderId::new("opencode"));
        assert_eq!(metadata.transport, AgentTransport::AcpStdio);
        assert_eq!(metadata.default_binary, "opencode");
        assert_eq!(metadata.default_args, vec!["acp".to_string()]);
    }

    #[test]
    fn default_launch_spec_matches_catalog_opencode_acp_command() {
        let spec = launch_spec();
        assert_eq!(spec.provider_id.as_str(), "opencode");
        assert_eq!(spec.display_name, "OpenCode");
        assert_eq!(spec.binary, PathBuf::from("opencode"));
        assert_eq!(spec.args, vec!["acp".to_string()]);
        assert!(spec.capability_baseline.negotiated);
        assert!(spec.env_allowlist.contains(&"OPENCODE_CONFIG".to_string()));
        assert_eq!(spec.env_prefix_allowlist, vec!["OPENCODE_".to_string()]);
        let custom = launch_spec_with_binary("/usr/local/bin/opencode");
        assert_eq!(custom.binary, PathBuf::from("/usr/local/bin/opencode"));
        assert_eq!(custom.args, vec!["acp".to_string()]);
    }
}
