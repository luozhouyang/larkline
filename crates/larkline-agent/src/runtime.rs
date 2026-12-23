//! Unified-driver-backed [`AgentRuntime`] implementation.
//!
//! [`DriverAgentRuntime`] resolves one profile/provider launch configuration
//! (`agents.enabled`, `agents.binaries`, provider transport/mode/args and
//! injected binary overrides) and builds concrete drivers through the
//! [`DriverRegistry`]. Availability and capability queries only resolve the
//! executable and inspect static metadata; they never start a long-lived agent
//! process.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;

use crate::runtime_manager::{AgentRuntimeManager, RuntimeLimits};
use larkline_core::ports::agent::{AgentRuntime, AgentRuntimeSnapshot, AgentSessionSummary};
use larkline_core::ports::agent_driver::AgentDriver;
use larkline_kernel::config::{AgentKind, ProfileConfig};
use larkline_kernel::domain::agent_event::ConfigOption;
use larkline_kernel::domain::{
    AgentAvailability, AgentCapabilities, AgentError, AgentErrorKind, AgentTransport, ProfileId,
    ProviderId, WorkspaceId,
};

use crate::detect::resolve_executable;
use crate::driver::{
    DriverBuildRequest, DriverRegistry, ProviderSelection, provider_config,
    select_provider_transport,
};

#[derive(Debug, Clone, Default)]
struct CachedSessionConfig {
    model: Option<String>,
    effort: Option<String>,
}

#[derive(Default)]
struct RuntimeState {
    session_configs: BTreeMap<String, CachedSessionConfig>,
}

/// Runtime catalog backed by the unified driver registry.
pub struct DriverAgentRuntime {
    profile: ProfileConfig,
    profile_id: ProfileId,
    binary_overrides: BTreeMap<AgentKind, PathBuf>,
    registry: Arc<DriverRegistry>,
    manager: AgentRuntimeManager,
    limits: RuntimeLimits,
    state: Mutex<RuntimeState>,
}

impl DriverAgentRuntime {
    /// Build a runtime for `profile`.
    ///
    /// Binary precedence is: injected `binary_overrides` first, then
    /// `agents.binaries` from the profile, then `PATH` lookup for the
    /// provider's default executable name.
    pub fn new(
        profile: ProfileConfig,
        binary_overrides: BTreeMap<AgentKind, PathBuf>,
        registry: Arc<DriverRegistry>,
    ) -> Self {
        Self::with_manager(
            profile,
            binary_overrides,
            registry,
            AgentRuntimeManager::new(),
        )
    }

    /// Build a runtime sharing `manager` with the host so runtime health,
    /// isolation and shutdown state are observable from one place.
    pub fn with_manager(
        profile: ProfileConfig,
        binary_overrides: BTreeMap<AgentKind, PathBuf>,
        registry: Arc<DriverRegistry>,
        manager: AgentRuntimeManager,
    ) -> Self {
        Self {
            profile,
            profile_id: ProfileId::new("default"),
            binary_overrides,
            registry,
            manager,
            limits: RuntimeLimits::default(),
            state: Mutex::new(RuntimeState::default()),
        }
    }

    /// Set the profile identity used in runtime keys (CLI passes the active
    /// profile name).
    pub fn with_profile_id(mut self, profile_id: impl Into<ProfileId>) -> Self {
        self.profile_id = profile_id.into();
        self
    }

    /// Override per-runtime session/turn limits enforced by the manager.
    pub fn with_runtime_limits(mut self, limits: RuntimeLimits) -> Self {
        self.limits = limits;
        self
    }

    pub fn runtime_manager(&self) -> &AgentRuntimeManager {
        &self.manager
    }

    pub fn with_default_registry(
        profile: ProfileConfig,
        binary_overrides: BTreeMap<AgentKind, PathBuf>,
    ) -> Self {
        Self::new(
            profile,
            binary_overrides,
            Arc::new(crate::provider_factory::default_driver_registry()),
        )
    }

    pub fn profile(&self) -> &ProfileConfig {
        &self.profile
    }

    pub fn registry(&self) -> &Arc<DriverRegistry> {
        &self.registry
    }

    /// Register an already constructed driver for test injection or embedding.
    pub fn register_driver(&self, kind: AgentKind, driver: Arc<dyn AgentDriver>) {
        self.registry.register_driver_for_agent(kind, driver);
    }

    fn lock(&self) -> MutexGuard<'_, RuntimeState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Resolve the configured executable without spawning it.
    fn resolve_binary(&self, kind: AgentKind) -> Result<PathBuf, AgentError> {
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

    fn resolve_selection(&self, kind: AgentKind) -> Result<ProviderSelection, AgentError> {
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

    fn disabled_reason(&self, kind: AgentKind) -> AgentError {
        AgentError::provider_unavailable(format!(
            "provider `{}` is disabled in the active profile",
            kind.display_name()
        ))
    }

    fn live_driver_count(&self, kind: AgentKind) -> usize {
        let provider_id = ProviderId::from_agent_kind(kind);
        self.manager
            .runtime_infos()
            .into_iter()
            .filter(|info| info.alive && info.key.provider_id == provider_id)
            .count()
    }

    fn workspace_id_for(project: Option<&Path>) -> WorkspaceId {
        let path = project
            .map(|path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()))
            .unwrap_or_default();
        WorkspaceId::new(path.to_string_lossy().into_owned())
    }
}

#[async_trait]
impl AgentRuntime for DriverAgentRuntime {
    fn is_enabled(&self, kind: AgentKind) -> bool {
        self.profile.enabled_agents().contains(&kind)
    }

    async fn availability(&self, kind: AgentKind) -> AgentAvailability {
        if !self.is_enabled(kind) {
            return AgentAvailability::unavailable(format!(
                "provider `{}` is disabled in the active profile",
                kind.display_name()
            ));
        }
        match self.resolve_binary(kind) {
            Ok(binary) => AgentAvailability::available(binary),
            Err(error) => AgentAvailability::unavailable(error.message),
        }
    }

    async fn capabilities(&self, kind: AgentKind, _project: Option<&Path>) -> AgentCapabilities {
        let availability = self.availability(kind).await;
        if !availability.available {
            return AgentCapabilities::from_availability(kind, &availability);
        }
        larkline_kernel::domain::static_capabilities(kind)
    }

    async fn runtime_snapshot(
        &self,
        kind: AgentKind,
        _project: Option<&Path>,
        session_id: Option<&str>,
    ) -> AgentRuntimeSnapshot {
        if !self.is_enabled(kind) {
            return AgentRuntimeSnapshot::default();
        }
        let transport = self
            .resolve_selection(kind)
            .ok()
            .map(|selection| selection.transport);
        let cached =
            session_id.and_then(|session_id| self.lock().session_configs.get(session_id).cloned());
        let (current_model, current_effort) = cached
            .map(|config| (config.model, config.effort))
            .unwrap_or((None, None));
        let mut config_options = Vec::new();
        if let Some(model) = current_model.as_ref() {
            config_options.push(ConfigOption {
                id: "model".into(),
                name: "Model".into(),
                current: Some(model.clone()),
                choices: Vec::new(),
            });
        }
        if let Some(effort) = current_effort.as_ref() {
            config_options.push(ConfigOption {
                id: "effort".into(),
                name: "Effort".into(),
                current: Some(effort.clone()),
                choices: Vec::new(),
            });
        }
        AgentRuntimeSnapshot {
            runtime_started: (self.live_driver_count(kind) > 0).then_some(true),
            version: None,
            transport,
            current_model,
            current_effort,
            config_options,
        }
    }

    async fn list_sessions(
        &self,
        kind: AgentKind,
        _cwd: &Path,
    ) -> Result<Vec<AgentSessionSummary>, AgentError> {
        if !self.is_enabled(kind) {
            return Err(self.disabled_reason(kind));
        }
        Err(AgentError::unsupported(format!(
            "{} does not support session listing",
            kind.display_name()
        )))
    }

    async fn apply_session_config(
        &self,
        kind: AgentKind,
        session_id: &str,
        _cwd: &Path,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> Result<(), AgentError> {
        if !self.is_enabled(kind) {
            return Err(self.disabled_reason(kind));
        }
        self.resolve_selection(kind)?;
        let mut state = self.lock();
        let entry = state
            .session_configs
            .entry(session_id.to_string())
            .or_default();
        if let Some(model) = model {
            entry.model = Some(model.to_string());
        }
        if let Some(effort) = effort {
            entry.effort = Some(effort.to_string());
        }
        Ok(())
    }

    async fn driver(
        &self,
        kind: AgentKind,
        project: Option<&Path>,
    ) -> Result<Arc<dyn AgentDriver>, AgentError> {
        if !self.is_enabled(kind) {
            return Err(self.disabled_reason(kind));
        }
        let selection = self.resolve_selection(kind)?;
        if !selection.enabled {
            return Err(self.disabled_reason(kind));
        }
        let request = DriverBuildRequest::from_selection(
            selection.clone(),
            self.profile_id.clone(),
            Self::workspace_id_for(project),
            project.map(Path::to_path_buf).unwrap_or_default(),
        );
        let key = request.runtime_key();
        if let Some(runtime_id) = self.manager.runtime_id_for_key(&key)
            && self.manager.is_runtime_alive(&runtime_id)
            && let Some(driver) = self.manager.driver(&runtime_id)
        {
            return Ok(driver);
        }
        let driver = self.registry.build_driver(request)?;
        let runtime_id = self
            .manager
            .register_runtime_with_limits(key, driver, self.limits)?;
        self.manager.driver(&runtime_id).ok_or_else(|| {
            AgentError::with_kind(
                AgentErrorKind::InvalidState,
                format!("runtime `{runtime_id}` was not retained after registration"),
            )
        })
    }

    async fn close_all(&self) {
        let report = self.manager.shutdown_all().await;
        for failure in &report.failed {
            tracing::warn!(
                runtime = %failure.runtime_id,
                error = %failure.error,
                "failed to close agent runtime"
            );
        }
        self.lock().session_configs.clear();
    }
}

impl std::fmt::Debug for DriverAgentRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DriverAgentRuntime")
            .field("profile_agent", &self.profile.agent_kind)
            .field(
                "binary_overrides",
                &self.binary_overrides.keys().collect::<Vec<_>>(),
            )
            .field("profile_id", &self.profile_id)
            .field("registry", &self.registry)
            .finish()
    }
}

/// Validate that a resolved transport is usable for the driver kind without
/// constructing a process. Kept small so runtime diagnostics can call it.
pub fn supported_transport(kind: AgentKind, transport: AgentTransport) -> Result<(), AgentError> {
    let ok = match kind {
        AgentKind::Claude | AgentKind::Omp => transport == AgentTransport::NativeStdio,
        AgentKind::Codex => matches!(
            transport,
            AgentTransport::NativeStdio | AgentTransport::NativeJsonRpc
        ),
        AgentKind::Opencode | AgentKind::Pi => transport == AgentTransport::AcpStdio,
    };
    if ok {
        Ok(())
    } else {
        Err(AgentError::with_kind(
            AgentErrorKind::Unsupported,
            format!(
                "{} does not support transport {}",
                kind.display_name(),
                transport.as_str()
            ),
        ))
    }
}
