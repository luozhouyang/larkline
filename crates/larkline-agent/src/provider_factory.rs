//! Default provider factory registration for the unified driver runtime.
//!
//! Concrete driver implementations live in `provider`/`native`/`acp`; this
//! module is the one place that connects them to [`DriverRegistry`] using the
//! selected binary and config-driven launch arguments.

use std::sync::Arc;

use larkline_contract::ports::agent_driver::AgentDriver;
use larkline_kernel::config::AgentKind;
use larkline_kernel::domain::{AgentError, AgentTransport, ProviderId};

use crate::driver::{DriverBuildRequest, DriverRegistry, FnProviderFactory, ProviderFactory};
use crate::native::claude::ClaudeNativeConfig;
use crate::native::codex::{CodexNativeConfig, CodexNativeMode};
use crate::native::omp::OmpNativeConfig;
use crate::provider::{claude, codex, omp, opencode, pi};

fn claude_config(request: &DriverBuildRequest) -> claude::ClaudeLaunchSpec {
    let mut config = ClaudeNativeConfig::default().with_binary(request.binary.clone());
    if !request.launch_args.is_empty() {
        config = config.with_args(request.launch_args.clone());
    }
    if let Some(provider) = request.provider_config.as_ref()
        && let Some(approvals) = provider
            .extra
            .get("approvals")
            .and_then(serde_json::Value::as_bool)
    {
        config = config.with_approvals(approvals);
    }
    claude::ClaudeLaunchSpec::from_config(&config)
}

fn codex_config(request: &DriverBuildRequest) -> codex::CodexLaunchSpec {
    let mut config = CodexNativeConfig::default().with_binary(request.binary.clone());
    if !request.launch_args.is_empty() {
        config = config.with_args(request.launch_args.clone());
    }
    let configured_mode = request
        .provider_config
        .as_ref()
        .and_then(|provider| provider.mode.as_deref())
        .and_then(CodexNativeMode::parse);
    let mode = if request.transport == AgentTransport::NativeJsonRpc {
        Some(CodexNativeMode::AppServer)
    } else {
        configured_mode
    };
    if let Some(mode) = mode {
        config = config.with_mode(mode);
    }
    if let Some(provider) = request.provider_config.as_ref()
        && let Some(approvals) = provider
            .extra
            .get("approvals")
            .and_then(serde_json::Value::as_bool)
    {
        config = config.with_approvals(approvals);
    }
    codex::CodexLaunchSpec::from_config(&config)
}

fn omp_config(request: &DriverBuildRequest) -> omp::OmpLaunchSpec {
    let mut config = OmpNativeConfig::default().with_binary(request.binary.clone());
    if !request.launch_args.is_empty() {
        config = config.with_args(request.launch_args.clone());
    }
    omp::OmpLaunchSpec::from_config(&config)
}

fn acp_args(request: &DriverBuildRequest, default_args: &[String]) -> Vec<String> {
    if request.launch_args.is_empty() {
        default_args.to_vec()
    } else {
        request.launch_args.clone()
    }
}

/// Register the built-in provider drivers (Claude, Codex, OpenCode, Pi, OMP).
///
/// Claude and Codex retain their stable native transports. OpenCode and Oh
/// My Pi use ACP, while Pi Coding Agent uses its native JSONL RPC transport.
pub fn register_default_providers(registry: &DriverRegistry) {
    register_claude(registry);
    register_codex(registry);
    register_opencode(registry);
    register_pi(registry);
    register_omp(registry);
}

pub fn builtin_provider_factories() -> Vec<Arc<dyn ProviderFactory>> {
    let mut factories: Vec<Arc<dyn ProviderFactory>> = Vec::new();

    factories.push(Arc::new(FnProviderFactory::new(
        ProviderId::CLAUDE,
        AgentTransport::NativeStdio,
        |request: DriverBuildRequest| -> Result<Arc<dyn AgentDriver>, AgentError> {
            let config = claude_config(&request).to_config();
            Ok(Arc::new(claude::driver(config)))
        },
    )));

    factories.push(Arc::new(FnProviderFactory::new(
        ProviderId::CODEX,
        AgentTransport::NativeStdio,
        |request: DriverBuildRequest| -> Result<Arc<dyn AgentDriver>, AgentError> {
            let config = codex_config(&request).to_config();
            Ok(Arc::new(codex::driver(config)))
        },
    )));
    factories.push(Arc::new(FnProviderFactory::new(
        ProviderId::CODEX,
        AgentTransport::NativeJsonRpc,
        |request: DriverBuildRequest| -> Result<Arc<dyn AgentDriver>, AgentError> {
            let config = codex_config(&request).to_config();
            Ok(Arc::new(codex::driver(config)))
        },
    )));

    factories.push(Arc::new(FnProviderFactory::new(
        ProviderId::OPENCODE,
        AgentTransport::AcpStdio,
        |request: DriverBuildRequest| -> Result<Arc<dyn AgentDriver>, AgentError> {
            let defaults = opencode::OpenCodeProviderConfig::default();
            let args = acp_args(&request, &defaults.args);
            let config = defaults.binary(request.binary).args(args);
            Ok(Arc::new(opencode::driver(config)))
        },
    )));

    for transport in [AgentTransport::NativeJsonRpc, AgentTransport::NativeStdio] {
        factories.push(Arc::new(FnProviderFactory::new(
            ProviderId::PI,
            transport,
            |request: DriverBuildRequest| -> Result<Arc<dyn AgentDriver>, AgentError> {
                let defaults = pi::PiProviderConfig::default();
                let args = if request.launch_args.is_empty() {
                    defaults.args.clone()
                } else {
                    request.launch_args.clone()
                };
                let config = defaults.binary(request.binary).args(args);
                Ok(Arc::new(pi::driver(config)))
            },
        )));
    }

    factories.push(Arc::new(FnProviderFactory::new(
        ProviderId::OMP,
        AgentTransport::AcpStdio,
        |request: DriverBuildRequest| -> Result<Arc<dyn AgentDriver>, AgentError> {
            let defaults = omp::DEFAULT_ACP_ARGS
                .iter()
                .map(|arg| (*arg).to_string())
                .collect::<Vec<_>>();
            let args = acp_args(&request, &defaults);
            Ok(Arc::new(omp::acp_driver(request.binary.clone(), args)))
        },
    )));

    factories.push(Arc::new(FnProviderFactory::new(
        ProviderId::OMP,
        AgentTransport::NativeStdio,
        |request: DriverBuildRequest| -> Result<Arc<dyn AgentDriver>, AgentError> {
            let config = omp_config(&request).to_config();
            Ok(Arc::new(omp::driver(config)))
        },
    )));

    factories
}

fn register_claude(registry: &DriverRegistry) {
    registry.register_factory(Arc::new(FnProviderFactory::new(
        ProviderId::CLAUDE,
        AgentTransport::NativeStdio,
        |request: DriverBuildRequest| -> Result<Arc<dyn AgentDriver>, AgentError> {
            let config = claude_config(&request).to_config();
            Ok(Arc::new(claude::driver(config)))
        },
    )));
}

fn register_codex(registry: &DriverRegistry) {
    for transport in [AgentTransport::NativeStdio, AgentTransport::NativeJsonRpc] {
        registry.register_factory(Arc::new(FnProviderFactory::new(
            ProviderId::CODEX,
            transport,
            |request: DriverBuildRequest| -> Result<Arc<dyn AgentDriver>, AgentError> {
                let config = codex_config(&request).to_config();
                Ok(Arc::new(codex::driver(config)))
            },
        )));
    }
}

fn register_opencode(registry: &DriverRegistry) {
    registry.register_factory(Arc::new(FnProviderFactory::new(
        ProviderId::OPENCODE,
        AgentTransport::AcpStdio,
        |request: DriverBuildRequest| -> Result<Arc<dyn AgentDriver>, AgentError> {
            let defaults = opencode::OpenCodeProviderConfig::default();
            let args = acp_args(&request, &defaults.args);
            Ok(Arc::new(opencode::driver(
                defaults.binary(request.binary).args(args),
            )))
        },
    )));
}

fn register_pi(registry: &DriverRegistry) {
    for transport in [AgentTransport::NativeJsonRpc, AgentTransport::NativeStdio] {
        registry.register_factory(Arc::new(FnProviderFactory::new(
            ProviderId::PI,
            transport,
            |request: DriverBuildRequest| -> Result<Arc<dyn AgentDriver>, AgentError> {
                let defaults = pi::PiProviderConfig::default();
                let args = if request.launch_args.is_empty() {
                    defaults.args.clone()
                } else {
                    request.launch_args.clone()
                };
                Ok(Arc::new(pi::driver(
                    defaults.binary(request.binary).args(args),
                )))
            },
        )));
    }
}

fn register_omp(registry: &DriverRegistry) {
    registry.register_factory(Arc::new(FnProviderFactory::new(
        ProviderId::OMP,
        AgentTransport::AcpStdio,
        |request: DriverBuildRequest| -> Result<Arc<dyn AgentDriver>, AgentError> {
            let defaults = omp::DEFAULT_ACP_ARGS
                .iter()
                .map(|arg| (*arg).to_string())
                .collect::<Vec<_>>();
            let args = acp_args(&request, &defaults);
            Ok(Arc::new(omp::acp_driver(request.binary.clone(), args)))
        },
    )));
    // Keep the legacy native transport available for explicit opt-in and
    // existing embedding/tests.
    registry.register_factory(Arc::new(FnProviderFactory::new(
        ProviderId::OMP,
        AgentTransport::NativeStdio,
        |request: DriverBuildRequest| -> Result<Arc<dyn AgentDriver>, AgentError> {
            let config = omp_config(&request).to_config();
            Ok(Arc::new(omp::driver(config)))
        },
    )));
}

/// Build a registry with every built-in provider factory registered.
pub fn default_driver_registry() -> DriverRegistry {
    let registry = DriverRegistry::new();
    register_default_providers(&registry);
    registry
}

/// Map an `AgentKind` to its stable provider id.
pub fn provider_id(kind: AgentKind) -> ProviderId {
    ProviderId::from_agent_kind(kind)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_registry_has_all_five_providers_and_expected_transports() {
        let registry = default_driver_registry();
        assert!(registry.has_factory(
            &ProviderId::new(ProviderId::CLAUDE),
            AgentTransport::NativeStdio
        ));
        assert!(registry.has_factory(
            &ProviderId::new(ProviderId::CODEX),
            AgentTransport::NativeStdio
        ));
        assert!(registry.has_factory(
            &ProviderId::new(ProviderId::CODEX),
            AgentTransport::NativeJsonRpc
        ));
        assert!(registry.has_factory(
            &ProviderId::new(ProviderId::OPENCODE),
            AgentTransport::AcpStdio
        ));
        assert!(registry.has_factory(
            &ProviderId::new(ProviderId::PI),
            AgentTransport::NativeJsonRpc
        ));
        assert!(registry.has_factory(
            &ProviderId::new(ProviderId::PI),
            AgentTransport::NativeStdio
        ));
        assert!(registry.has_factory(&ProviderId::new(ProviderId::OMP), AgentTransport::AcpStdio));
        assert!(registry.has_factory(
            &ProviderId::new(ProviderId::OMP),
            AgentTransport::NativeStdio
        ));
        assert_eq!(registry.provider_ids().len(), 5);
    }

    #[test]
    fn pi_uses_rpc_and_omp_uses_acp_by_default() {
        assert_eq!(
            AgentKind::Pi.default_transport(),
            AgentTransport::NativeJsonRpc
        );
        assert_eq!(AgentKind::Omp.default_transport(), AgentTransport::AcpStdio);
        assert_ne!(provider_id(AgentKind::Pi), provider_id(AgentKind::Omp));
    }
}
