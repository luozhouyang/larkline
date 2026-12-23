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
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use async_trait::async_trait;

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
    /// Weak references to drivers handed out by this runtime, so `close_all`
    /// can release any still-live external/agent processes without retaining
    /// them after callers drop or shut them down.
    drivers: BTreeMap<ProviderId, Vec<Weak<dyn AgentDriver>>>,
    session_configs: BTreeMap<String, CachedSessionConfig>,
}

/// Runtime catalog backed by the unified driver registry.
pub struct DriverAgentRuntime {
    profile: ProfileConfig,
    binary_overrides: BTreeMap<AgentKind, PathBuf>,
    registry: Arc<DriverRegistry>,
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
        Self {
            profile,
            binary_overrides,
            registry,
            state: Mutex::new(RuntimeState::default()),
        }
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
        let mut state = self.lock();
        let Some(entries) = state.drivers.get_mut(&provider_id) else {
            return 0;
        };
        entries.retain(|weak| weak.strong_count() > 0);
        entries.len()
    }

    fn track_driver(&self, provider_id: ProviderId, driver: &Arc<dyn AgentDriver>) {
        let mut state = self.lock();
        for entries in state.drivers.values_mut() {
            entries.retain(|weak| weak.strong_count() > 0);
        }
        state
            .drivers
            .entry(provider_id)
            .or_default()
            .push(Arc::downgrade(driver));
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
        let request = DriverBuildRequest {
            profile_id: ProfileId::new(""),
            workspace_id: WorkspaceId::new(""),
            cwd: project.map(Path::to_path_buf).unwrap_or_default(),
            provider_id: selection.provider_id.clone(),
            agent_kind: selection.agent_kind,
            transport: selection.transport,
            binary: selection.binary.clone(),
            launch_args: selection.launch_args.clone(),
            provider_config: selection.provider_config.clone(),
            enabled: selection.enabled,
        };
        let driver = self.registry.build_driver(request)?;
        self.track_driver(selection.provider_id, &driver);
        Ok(driver)
    }

    async fn close_all(&self) {
        let drivers: Vec<Arc<dyn AgentDriver>> = {
            let mut state = self.lock();
            let mut live = Vec::new();
            for entries in std::mem::take(&mut state.drivers).into_values() {
                for weak in entries {
                    if let Some(driver) = weak.upgrade() {
                        live.push(driver);
                    }
                }
            }
            state.session_configs.clear();
            live
        };
        for driver in drivers {
            if let Err(error) = driver.shutdown().await {
                tracing::warn!(error = %error, "failed to close agent driver");
            }
        }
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
