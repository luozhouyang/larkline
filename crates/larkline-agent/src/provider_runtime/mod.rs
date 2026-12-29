//! Raw unified-driver [`AgentRuntime`] implementation.
//!
//! [`DriverAgentRuntime`] resolves profile/provider launch configuration and
//! builds concrete drivers through the [`DriverRegistry`]. Runtime lifecycle,
//! concurrency limits, health and capability caching are provided by the core
//! `ManagedAgentRuntime` wrapper; this module stays focused on provider
//! selection and driver mechanics.

mod history;
mod launch;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;

use crate::driver::{DriverBuildRequest, DriverRegistry};
use larkline_contract::ports::agent::{
    AgentRuntime, AgentRuntimeSnapshot, AgentSessionSummary, SessionOperation,
    SessionOperationOutcome,
};
use larkline_contract::ports::agent_driver::AgentDriver;
use larkline_kernel::config::{AgentKind, ProfileConfig};
use larkline_kernel::domain::{
    AgentAvailability, AgentCapabilities, AgentError, AgentErrorKind, AgentTransport, ProfileId,
    RuntimeKey,
};

/// Runtime catalog backed by the unified driver registry.
pub struct DriverAgentRuntime {
    pub(super) profile: ProfileConfig,
    pub(super) profile_id: ProfileId,
    pub(super) binary_overrides: BTreeMap<AgentKind, PathBuf>,
    pub(super) registry: Arc<DriverRegistry>,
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
            profile_id: ProfileId::new("default"),
            binary_overrides,
            registry,
        }
    }

    /// Set the profile identity used in runtime keys (CLI passes the active
    /// profile name).
    pub fn with_profile_id(mut self, profile_id: impl Into<ProfileId>) -> Self {
        self.profile_id = profile_id.into();
        self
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

    pub(super) fn is_enabled(&self, kind: AgentKind) -> bool {
        self.profile.enabled_agents().contains(&kind)
    }
}

#[async_trait]
impl AgentRuntime for DriverAgentRuntime {
    fn is_enabled(&self, kind: AgentKind) -> bool {
        self.profile.enabled_agents().contains(&kind)
    }

    fn driver_runtime_key(
        &self,
        kind: AgentKind,
        project: Option<&Path>,
    ) -> Result<RuntimeKey, AgentError> {
        Ok(self.build_driver_request(kind, project)?.runtime_key())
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

    async fn capabilities(
        &self,
        kind: AgentKind,
        _project: Option<&Path>,
        locale: larkline_i18n::Localizer,
    ) -> AgentCapabilities {
        let availability = self.availability(kind).await;
        if !availability.available {
            return AgentCapabilities::from_availability(kind, &availability, locale);
        }
        larkline_kernel::domain::static_capabilities(kind, locale)
    }

    async fn runtime_snapshot(
        &self,
        kind: AgentKind,
        _project: Option<&Path>,
        _session_id: Option<&str>,
    ) -> AgentRuntimeSnapshot {
        if !self.is_enabled(kind) {
            return AgentRuntimeSnapshot::default();
        }
        let transport = self
            .resolve_selection(kind)
            .ok()
            .map(|selection| selection.transport);
        AgentRuntimeSnapshot {
            transport,
            ..AgentRuntimeSnapshot::default()
        }
    }

    async fn session_operation(
        &self,
        kind: AgentKind,
        cwd: &Path,
        native_session_id: Option<&str>,
        model: Option<&str>,
        operation: SessionOperation,
    ) -> Result<SessionOperationOutcome, AgentError> {
        self.session_operation_impl(kind, cwd, native_session_id, model, operation)
            .await
    }

    async fn list_sessions(
        &self,
        kind: AgentKind,
        cwd: &Path,
    ) -> Result<Vec<AgentSessionSummary>, AgentError> {
        self.list_sessions_impl(kind, cwd).await
    }

    async fn apply_session_config(
        &self,
        kind: AgentKind,
        _session_id: &str,
        cwd: &Path,
        _model: Option<&str>,
        _effort: Option<&str>,
    ) -> Result<(), AgentError> {
        if !self.is_enabled(kind) {
            return Err(self.disabled_reason(kind));
        }
        let selection = self.resolve_selection(kind)?;
        if !selection.enabled {
            return Err(self.disabled_reason(kind));
        }
        let _ = cwd;
        Ok(())
    }

    async fn driver(
        &self,
        kind: AgentKind,
        project: Option<&Path>,
    ) -> Result<Arc<dyn AgentDriver>, AgentError> {
        let request: DriverBuildRequest = self.build_driver_request(kind, project)?;
        self.registry.build_driver(request)
    }

    async fn close_all(&self) {
        // Raw runtimes do not own driver processes; managed runtimes own the
        // lifecycle table and shut down every registered driver.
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
        AgentKind::Claude => transport == AgentTransport::NativeStdio,
        AgentKind::Codex => matches!(
            transport,
            AgentTransport::NativeStdio | AgentTransport::NativeJsonRpc
        ),
        AgentKind::Opencode => transport == AgentTransport::AcpStdio,
        AgentKind::Pi => matches!(
            transport,
            AgentTransport::NativeJsonRpc | AgentTransport::NativeStdio
        ),
        AgentKind::Omp => matches!(
            transport,
            AgentTransport::AcpStdio | AgentTransport::NativeStdio
        ),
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
