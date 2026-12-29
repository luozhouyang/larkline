//! Provider selection and launch configuration for raw driver runtimes.

use std::path::{Path, PathBuf};

use crate::detect::resolve_executable;
use crate::driver::{
    DriverBuildRequest, ProviderSelection, binary_command_for, provider_config,
    select_provider_transport_for,
};
use larkline_kernel::domain::{AgentError, ProviderId, WorkspaceId};

use super::DriverAgentRuntime;

impl DriverAgentRuntime {
    /// Resolve the configured executable without spawning it.
    pub(super) fn resolve_binary(&self, provider: ProviderId) -> Result<PathBuf, AgentError> {
        let command = if let Some(path) = self.binary_overrides.get(&provider) {
            path.to_string_lossy().into_owned()
        } else {
            let definition = self.catalog.get(&provider);
            binary_command_for(&self.profile, provider, definition, &|name| {
                std::env::var(name).ok()
            })
        };
        resolve_executable(&command)
            .map(|resolved| resolved.path)
            .map_err(|error| {
                AgentError::provider_unavailable(format!(
                    "{} binary `{command}` unavailable: {error}",
                    self.display_name(provider)
                ))
            })
    }

    pub(super) fn resolve_selection(
        &self,
        provider: ProviderId,
    ) -> Result<ProviderSelection, AgentError> {
        let definition = self.catalog.get(&provider).cloned().ok_or_else(|| {
            AgentError::provider_unavailable(format!("unknown provider `{provider}`"))
        })?;
        let config = provider_config(&self.profile, provider).cloned();
        let transport = select_provider_transport_for(&self.profile, provider, &definition)?;
        let binary = self.resolve_binary(provider)?;
        let launch_args = config
            .as_ref()
            .and_then(|config| config.args.clone())
            .unwrap_or_else(|| {
                if transport == larkline_kernel::domain::AgentTransport::AcpStdio {
                    definition.default_args.clone()
                } else {
                    Vec::new()
                }
            });
        Ok(ProviderSelection {
            provider_id: provider,
            definition,
            transport,
            binary,
            launch_args,
            enabled: self.is_enabled(provider),
            provider_config: config,
        })
    }

    pub(super) fn disabled_reason(&self, provider: ProviderId) -> AgentError {
        AgentError::provider_unavailable(format!(
            "provider `{}` is disabled in the active profile",
            self.display_name(provider)
        ))
    }

    pub(super) fn workspace_id_for(project: Option<&Path>) -> WorkspaceId {
        let path = project
            .map(|path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()))
            .unwrap_or_default();
        WorkspaceId::new(path.to_string_lossy().into_owned())
    }

    pub(super) fn build_driver_request(
        &self,
        provider: ProviderId,
        project: Option<&Path>,
    ) -> Result<DriverBuildRequest, AgentError> {
        if !self.is_enabled(provider) {
            return Err(self.disabled_reason(provider));
        }
        let selection = self.resolve_selection(provider)?;
        if !selection.enabled {
            return Err(self.disabled_reason(provider));
        }
        Ok(DriverBuildRequest::from_selection(
            selection,
            self.profile_id.clone(),
            Self::workspace_id_for(project),
            project.map(Path::to_path_buf).unwrap_or_default(),
        ))
    }
}
