//! Provider selection and launch configuration for raw driver runtimes.

use std::path::{Path, PathBuf};

use crate::detect::resolve_executable;
use crate::driver::{
    DriverBuildRequest, ProviderSelection, binary_command_for, provider_config,
    select_provider_transport_for,
};
use larkline_kernel::domain::{AgentError, ProviderId, WorkspaceId};

use super::{DriverAgentRuntime, DriverState};

fn display_name_for_state(state: &DriverState, provider: ProviderId) -> String {
    state
        .catalog
        .get(&provider)
        .map(|definition| definition.display_name.clone())
        .unwrap_or_else(|| provider.as_str().to_string())
}

fn resolve_binary_for_state(
    state: &DriverState,
    provider: ProviderId,
) -> Result<PathBuf, AgentError> {
    let command = if let Some(path) = state.binary_overrides.get(&provider) {
        path.to_string_lossy().into_owned()
    } else {
        let definition = state.catalog.get(&provider);
        binary_command_for(&state.profile, provider, definition, &|name| {
            std::env::var(name).ok()
        })
    };
    resolve_executable(&command)
        .map(|resolved| resolved.path)
        .map_err(|error| {
            AgentError::provider_unavailable(format!(
                "{} binary `{command}` unavailable: {error}",
                display_name_for_state(state, provider)
            ))
        })
}

impl DriverAgentRuntime {
    /// Resolve the configured executable without spawning it.
    pub(super) fn resolve_binary(&self, provider: ProviderId) -> Result<PathBuf, AgentError> {
        let state = self.state();
        resolve_binary_for_state(&state, provider)
    }

    pub(super) fn resolve_selection(
        &self,
        provider: ProviderId,
    ) -> Result<ProviderSelection, AgentError> {
        let state = self.state();
        let definition = state.catalog.get(&provider).cloned().ok_or_else(|| {
            AgentError::provider_unavailable(format!("unknown provider `{provider}`"))
        })?;
        let config = provider_config(&state.profile, provider).cloned();
        let transport = select_provider_transport_for(&state.profile, provider, &definition)?;
        let binary = resolve_binary_for_state(&state, provider)?;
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
            enabled: state.enabled.contains(&provider),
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
