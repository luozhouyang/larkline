//! Legacy `AgentAdapter` wrappers for providers implemented on the unified
//! `AgentDriver` trait (Pi Coding Agent and Oh My Pi).
//!
//! Existing Claude/Codex/OpenCode adapters stay on their proven paths while
//! the new provider runtime is wired into the same registry and CoreRuntime
//! orchestration through `AgentProcess::from_driver`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{anyhow, bail};
use async_trait::async_trait;
use larkline_core::{AgentKind, ProviderConfig};

use crate::agent_registry::{
    AgentAdapter, AgentAvailability, AgentCapabilities, AgentConfigOptionView, AgentRunRequest,
    AgentRuntimeSnapshot, AgentSessionSummary, BinaryOverrides, ProviderConfigs, resolve_binary,
};
use crate::agent_runner::AgentProcess;
use crate::driver_run::DriverRun;
use crate::native::omp::OmpNativeConfig;
use crate::provider::omp::OmpProvider;
use crate::provider::pi::{PiProvider, PiProviderConfig};

/// Adapter for Pi Coding Agent (ACP) and Oh My Pi (native JSONL).
pub struct UnifiedProviderAdapter {
    kind: AgentKind,
    overrides: BinaryOverrides,
    provider_configs: ProviderConfigs,
}

impl UnifiedProviderAdapter {
    pub fn new(
        kind: AgentKind,
        overrides: BinaryOverrides,
        provider_configs: ProviderConfigs,
    ) -> Self {
        Self {
            kind,
            overrides,
            provider_configs,
        }
    }

    fn provider_config(&self) -> Option<ProviderConfig> {
        self.provider_configs
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&self.kind)
            .cloned()
    }

    fn resolve_binary(&self, request_binary: Option<&Path>) -> anyhow::Result<PathBuf> {
        resolve_binary(self.kind, request_binary, &self.overrides)
    }
}

#[async_trait]
impl AgentAdapter for UnifiedProviderAdapter {
    fn kind(&self) -> AgentKind {
        self.kind
    }

    async fn availability(&self) -> AgentAvailability {
        match self.resolve_binary(None) {
            Ok(binary) => AgentAvailability::available(binary),
            Err(error) => AgentAvailability::unavailable(error.to_string()),
        }
    }

    async fn capabilities(&self, _project: Option<&Path>) -> AgentCapabilities {
        let availability = self.availability().await;
        let mut capabilities = AgentCapabilities::from_availability(self.kind, &availability);
        match self.kind {
            AgentKind::Pi => {
                capabilities.streaming = true;
                capabilities.tool_updates = true;
                capabilities.permission_requests = true;
                capabilities.user_questions = true;
                capabilities.session_resume = true;
                capabilities.model_selection = true;
                capabilities.effort_selection = true;
                capabilities.image_input = true;
                capabilities.file_attachments = true;
                capabilities.thinking = larkline_core::domain::CapabilitySupport::Unknown;
            }
            AgentKind::Omp => {
                capabilities.streaming = true;
                capabilities.tool_updates = true;
                capabilities.permission_requests = true;
                capabilities.session_resume = true;
                capabilities.model_selection = true;
                capabilities.effort_selection = true;
                capabilities.thinking = larkline_core::domain::CapabilitySupport::Unknown;
                capabilities.usage = true;
            }
            _ => {}
        }
        capabilities
    }

    async fn start_run(&self, request: AgentRunRequest) -> anyhow::Result<AgentProcess> {
        if request.kind != self.kind {
            bail!(
                "adapter for {} cannot start a {} run",
                self.kind.display_name(),
                request.kind.display_name()
            );
        }
        let binary = self.resolve_binary(request.binary.as_deref())?;
        let driver: Arc<dyn larkline_core::ports::agent_driver::AgentDriver> = match self.kind {
            AgentKind::Pi => {
                let mut config = PiProviderConfig::default().binary(binary);
                if let Some(provider) = self.provider_config()
                    && let Some(args) = provider.args
                {
                    config = config.args(args);
                }
                Arc::new(PiProvider::new(config).into_driver())
            }
            AgentKind::Omp => {
                let mut config = OmpNativeConfig::default().with_binary(binary);
                if let Some(provider) = self.provider_config()
                    && let Some(args) = provider.args
                {
                    config = config.with_args(args);
                }
                Arc::new(
                    OmpProvider::new(crate::provider::omp::OmpLaunchSpec::from_config(&config))
                        .into_driver(),
                )
            }
            other => {
                return Err(anyhow!(
                    "{} is not a unified-driver-only provider",
                    other.display_name()
                ));
            }
        };
        let run = DriverRun::start(
            driver,
            self.kind,
            request.cwd,
            request.prompt,
            request.session_id,
            request.model,
            request.effort,
            request.permissions,
            request.images,
        )
        .await
        .map_err(|error| anyhow!(error.message))?;
        Ok(AgentProcess::from_driver(run))
    }

    async fn list_sessions(&self, _cwd: &Path) -> anyhow::Result<Vec<AgentSessionSummary>> {
        Err(anyhow!(
            "{} does not expose a local session index",
            self.kind.display_name()
        ))
    }

    fn runtime_snapshot(
        &self,
        _project: Option<&Path>,
        _session_id: Option<&str>,
    ) -> AgentRuntimeSnapshot {
        AgentRuntimeSnapshot {
            runtime_started: Some(false),
            version: None,
            current_model: None,
            current_effort: None,
            config_options: Vec::<AgentConfigOptionView>::new(),
        }
    }

    async fn close(&self) -> anyhow::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::RwLock;

    use larkline_core::ProviderConfig;
    use tempfile::TempDir;

    use crate::agent_registry::{BinaryOverrides, ProviderConfigs};

    fn adapter(kind: AgentKind) -> (UnifiedProviderAdapter, TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(kind.binary_name());
        std::fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let overrides: BinaryOverrides = Arc::new(RwLock::new(BTreeMap::from([(kind, path)])));
        let configs: ProviderConfigs = Arc::new(RwLock::new(BTreeMap::from([(
            kind,
            ProviderConfig::default(),
        )])));
        (UnifiedProviderAdapter::new(kind, overrides, configs), dir)
    }

    #[tokio::test]
    async fn pi_and_omp_adapters_report_availability_and_true_capabilities() {
        for kind in [AgentKind::Pi, AgentKind::Omp] {
            let (adapter, _dir) = adapter(kind);
            let availability = adapter.availability().await;
            assert!(availability.available, "{availability:?}");
            let capabilities = adapter.capabilities(None).await;
            assert_eq!(capabilities.agent, kind);
            assert!(capabilities.streaming);
            assert!(capabilities.tool_updates);
            assert!(capabilities.session_resume);
            assert!(capabilities.permission_requests);
        }
    }
}
