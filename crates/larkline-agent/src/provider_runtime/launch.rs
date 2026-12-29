//! Provider selection and launch configuration for raw driver runtimes.

use std::path::{Path, PathBuf};

use crate::detect::resolve_executable;
use crate::driver::{
    DriverBuildRequest, ProviderSelection, provider_config, select_provider_transport,
};
use larkline_kernel::config::AgentKind;
use larkline_kernel::domain::{AgentError, ProviderId, WorkspaceId};

use super::DriverAgentRuntime;

impl DriverAgentRuntime {
    /// Resolve the configured executable without spawning it.
    pub(super) fn resolve_binary(&self, kind: AgentKind) -> Result<PathBuf, AgentError> {
        let profile_binary = self
            .profile
            .agents
            .as_ref()
            .and_then(|agents| agents.binaries.as_ref())
            .and_then(|binaries| binaries.get(&kind));
        let command = if let Some(path) = self.binary_overrides.get(&kind) {
            path.to_string_lossy().into_owned()
        } else if let Some(configured) = profile_binary {
            configured.clone()
        } else {
            kind.binary_name().to_string()
        };
        resolve_executable(&command)
            .map(|resolved| resolved.path)
            .map_err(|error| {
                AgentError::provider_unavailable(format!(
                    "{} binary `{command}` unavailable: {error}",
                    kind.display_name()
                ))
            })
    }

    pub(super) fn resolve_selection(
        &self,
        kind: AgentKind,
    ) -> Result<ProviderSelection, AgentError> {
        let config = provider_config(&self.profile, kind).cloned();
        let transport = select_provider_transport(&self.profile, kind)?;
        let binary = self.resolve_binary(kind)?;
        Ok(ProviderSelection {
            provider_id: ProviderId::from_agent_kind(kind),
            agent_kind: kind,
            transport,
            binary,
            launch_args: config
                .as_ref()
                .and_then(|config| config.args.clone())
                .unwrap_or_default(),
            enabled: self.is_enabled(kind),
            provider_config: config,
        })
    }

    pub(super) fn disabled_reason(&self, kind: AgentKind) -> AgentError {
        AgentError::provider_unavailable(format!(
            "provider `{}` is disabled in the active profile",
            kind.display_name()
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
        kind: AgentKind,
        project: Option<&Path>,
    ) -> Result<DriverBuildRequest, AgentError> {
        if !self.is_enabled(kind) {
            return Err(self.disabled_reason(kind));
        }
        let selection = self.resolve_selection(kind)?;
        if !selection.enabled {
            return Err(self.disabled_reason(kind));
        }
        Ok(DriverBuildRequest::from_selection(
            selection,
            self.profile_id.clone(),
            Self::workspace_id_for(project),
            project.map(Path::to_path_buf).unwrap_or_default(),
        ))
    }
}
