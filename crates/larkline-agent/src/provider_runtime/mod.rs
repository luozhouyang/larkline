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
use std::sync::{Arc, RwLock, RwLockReadGuard};

use async_trait::async_trait;

use crate::driver::{DriverBuildRequest, DriverRegistry};
use larkline_contract::ports::agent::{
    AgentRuntime, AgentRuntimeSnapshot, AgentSessionSummary, SessionOperation,
    SessionOperationOutcome,
};
use larkline_contract::ports::agent_driver::AgentDriver;
use larkline_kernel::config::ProfileConfig;
use larkline_kernel::domain::{
    AgentAvailability, AgentCapabilities, AgentError, AgentErrorKind, AgentTransport, ProfileId,
    ProviderId, RuntimeKey,
};
use larkline_kernel::provider_catalog::ProviderCatalog;

/// Mutable profile-derived state, replaceable when the live profile reloads.
pub(super) struct DriverState {
    pub(super) profile: ProfileConfig,
    pub(super) catalog: ProviderCatalog,
    pub(super) enabled: Vec<ProviderId>,
    pub(super) binary_overrides: BTreeMap<ProviderId, PathBuf>,
}

/// Runtime catalog backed by the unified driver registry.
pub struct DriverAgentRuntime {
    state: RwLock<DriverState>,
    pub(super) profile_id: ProfileId,
    pub(super) registry: Arc<DriverRegistry>,
}

impl DriverAgentRuntime {
    /// Build a runtime for `profile`.
    ///
    /// Binary precedence is: injected `binary_overrides` first, then
    /// `agents.binaries`, `agents.providers.<id>.binary`, `<PROVIDER>_BIN`,
    /// the catalog default binary and finally the provider id itself.
    pub fn new(
        profile: ProfileConfig,
        binary_overrides: BTreeMap<ProviderId, PathBuf>,
        registry: Arc<DriverRegistry>,
    ) -> Self {
        let catalog = ProviderCatalog::effective(&profile);
        let enabled = catalog.enabled_ids(&profile);
        Self {
            state: RwLock::new(DriverState {
                profile,
                catalog,
                enabled,
                binary_overrides,
            }),
            profile_id: ProfileId::new("default"),
            registry,
        }
    }

    pub(super) fn state(&self) -> RwLockReadGuard<'_, DriverState> {
        self.state
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Set the profile identity used in runtime keys (CLI passes the active
    /// profile name).
    pub fn with_profile_id(mut self, profile_id: impl Into<ProfileId>) -> Self {
        self.profile_id = profile_id.into();
        self
    }

    pub fn with_default_registry(
        profile: ProfileConfig,
        binary_overrides: BTreeMap<ProviderId, PathBuf>,
    ) -> Self {
        Self::new(
            profile,
            binary_overrides,
            Arc::new(crate::provider_factory::default_driver_registry()),
        )
    }

    pub fn profile(&self) -> ProfileConfig {
        self.state().profile.clone()
    }

    pub fn catalog(&self) -> ProviderCatalog {
        self.state().catalog.clone()
    }

    pub fn registry(&self) -> &Arc<DriverRegistry> {
        &self.registry
    }

    pub(super) fn display_name(&self, provider: ProviderId) -> String {
        self.state()
            .catalog
            .get(&provider)
            .map(|definition| definition.display_name.clone())
            .unwrap_or_else(|| provider.as_str().to_string())
    }

    /// Register an already constructed driver for test injection or embedding.
    pub fn register_driver(&self, provider: ProviderId, driver: Arc<dyn AgentDriver>) {
        self.registry
            .register_driver(provider, provider.default_transport(), driver);
    }

    pub(super) fn is_enabled(&self, provider: ProviderId) -> bool {
        self.state().enabled.contains(&provider)
    }
}

#[async_trait]
impl AgentRuntime for DriverAgentRuntime {
    fn is_enabled(&self, provider: ProviderId) -> bool {
        self.state().enabled.contains(&provider)
    }

    fn refresh_profile(&self, profile: &ProfileConfig) {
        let existing = self.state().binary_overrides.clone();
        let catalog = ProviderCatalog::effective(profile);
        let enabled = catalog.enabled_ids(profile);
        let mut binary_overrides: BTreeMap<ProviderId, PathBuf> = profile
            .agents
            .as_ref()
            .and_then(|agents| agents.binaries.as_ref())
            .map(|binaries| {
                binaries
                    .iter()
                    .map(|(kind, path)| (*kind, PathBuf::from(path)))
                    .collect()
            })
            .unwrap_or_default();
        for (kind, path) in existing {
            binary_overrides.entry(kind).or_insert(path);
        }
        let mut state = self
            .state
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *state = DriverState {
            profile: profile.clone(),
            catalog,
            enabled,
            binary_overrides,
        };
    }

    fn driver_runtime_key(
        &self,
        provider: ProviderId,
        project: Option<&Path>,
    ) -> Result<RuntimeKey, AgentError> {
        Ok(self.build_driver_request(provider, project)?.runtime_key())
    }

    async fn availability(&self, provider: ProviderId) -> AgentAvailability {
        if !self.is_enabled(provider) {
            return AgentAvailability::unavailable(format!(
                "provider `{}` is disabled in the active profile",
                self.display_name(provider)
            ));
        }
        match self.resolve_binary(provider) {
            Ok(binary) => AgentAvailability::available(binary),
            Err(error) => AgentAvailability::unavailable(error.message),
        }
    }

    async fn capabilities(
        &self,
        provider: ProviderId,
        _project: Option<&Path>,
        locale: larkline_i18n::Localizer,
    ) -> AgentCapabilities {
        let availability = self.availability(provider).await;
        if !availability.available {
            return self.state().catalog.capabilities_from_availability(
                &provider,
                &availability,
                locale,
            );
        }
        self.state().catalog.static_capabilities(&provider, locale)
    }

    async fn probe_runtime_details(
        &self,
        provider: ProviderId,
        cwd: &Path,
        session_id: Option<&str>,
    ) -> larkline_contract::ports::agent_driver::DriverRuntimeDetails {
        if !self.is_enabled(provider) {
            return Default::default();
        }
        let Ok(selection) = self.resolve_selection(provider) else {
            return Default::default();
        };
        if selection.transport != AgentTransport::AcpStdio {
            return Default::default();
        }
        let spec = crate::acp::runtime::AcpLaunchSpec::from_definition(
            &selection.definition,
            selection.binary,
            selection.launch_args,
        );
        crate::acp::ops::probe_session_details(&spec, cwd, session_id)
            .await
            .unwrap_or_default()
    }

    async fn runtime_snapshot(
        &self,
        provider: ProviderId,
        _project: Option<&Path>,
        _session_id: Option<&str>,
    ) -> AgentRuntimeSnapshot {
        if !self.is_enabled(provider) {
            return AgentRuntimeSnapshot::default();
        }
        let transport = self
            .resolve_selection(provider)
            .ok()
            .map(|selection| selection.transport);
        AgentRuntimeSnapshot {
            transport,
            ..AgentRuntimeSnapshot::default()
        }
    }

    async fn session_operation(
        &self,
        provider: ProviderId,
        cwd: &Path,
        native_session_id: Option<&str>,
        model: Option<&str>,
        operation: SessionOperation,
    ) -> Result<SessionOperationOutcome, AgentError> {
        self.session_operation_impl(provider, cwd, native_session_id, model, operation)
            .await
    }

    async fn list_sessions(
        &self,
        provider: ProviderId,
        cwd: &Path,
    ) -> Result<Vec<AgentSessionSummary>, AgentError> {
        self.list_sessions_impl(provider, cwd).await
    }

    async fn apply_session_config(
        &self,
        provider: ProviderId,
        _session_id: &str,
        cwd: &Path,
        _model: Option<&str>,
        _effort: Option<&str>,
    ) -> Result<(), AgentError> {
        if !self.is_enabled(provider) {
            return Err(self.disabled_reason(provider));
        }
        let selection = self.resolve_selection(provider)?;
        if !selection.enabled {
            return Err(self.disabled_reason(provider));
        }
        let _ = cwd;
        Ok(())
    }

    async fn apply_session_config_oneshot(
        &self,
        provider: ProviderId,
        session_id: &str,
        cwd: &Path,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> Result<bool, AgentError> {
        if !self.is_enabled(provider) {
            return Err(self.disabled_reason(provider));
        }
        let selection = self.resolve_selection(provider)?;
        if selection.transport != AgentTransport::AcpStdio {
            return Ok(false);
        }
        let spec = crate::acp::runtime::AcpLaunchSpec::from_definition(
            &selection.definition,
            selection.binary,
            selection.launch_args,
        );
        crate::acp::ops::apply_session_config(&spec, cwd, session_id, model, effort).await?;
        Ok(true)
    }

    async fn driver(
        &self,
        provider: ProviderId,
        project: Option<&Path>,
    ) -> Result<Arc<dyn AgentDriver>, AgentError> {
        let request: DriverBuildRequest = self.build_driver_request(provider, project)?;
        self.registry.build_driver(request)
    }

    async fn close_all(&self) {
        // Raw runtimes do not own driver processes; managed runtimes own the
        // lifecycle table and shut down every registered driver.
    }
}

impl std::fmt::Debug for DriverAgentRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = self.state();
        f.debug_struct("DriverAgentRuntime")
            .field("profile_provider", &state.profile.agent_kind)
            .field(
                "binary_overrides",
                &state.binary_overrides.keys().collect::<Vec<_>>(),
            )
            .field("profile_id", &self.profile_id)
            .field("registry", &self.registry)
            .finish()
    }
}

/// Validate that `transport` is supported by the provider's catalog
/// definition without constructing a process.
pub fn supported_transport(
    profile: &ProfileConfig,
    provider: &ProviderId,
    transport: AgentTransport,
) -> Result<(), AgentError> {
    let catalog = ProviderCatalog::effective(profile);
    let Some(definition) = catalog.get(provider) else {
        return Err(AgentError::with_kind(
            AgentErrorKind::Unsupported,
            format!("unknown provider `{provider}`"),
        ));
    };
    if definition.supports_transport(transport) {
        Ok(())
    } else {
        Err(AgentError::with_kind(
            AgentErrorKind::Unsupported,
            format!(
                "{} does not support transport {}",
                definition.display_name,
                transport.as_str()
            ),
        ))
    }
}
