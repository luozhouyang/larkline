//! Provider registry and driver factory abstraction.
//!
//! The application layer selects a provider from a profile, resolves its
//! transport and executable, and asks a [`DriverRegistry`] to construct the
//! corresponding [`AgentDriver`]. Concrete providers are supplied as
//! [`ProviderFactory`] implementations (or pre-built external drivers), so this
//! module stays independent from Claude/Codex/ACP specifics.
//!
//! Transport selection is strictly config driven:
//!
//! 1. an explicit `agents.providers.<id>.transport` wins (including for
//!    Claude/Codex);
//! 2. otherwise the provider's stable [`ProviderId::default_transport`] is used.
//!
//! The registry never silently switches Claude or Codex away from their native
//! drivers when a factory or transport is missing.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};

use larkline_contract::ports::agent_driver::AgentDriver;
use larkline_kernel::config::{ProfileConfig, ProviderConfig};
use larkline_kernel::domain::{
    AgentError, AgentErrorKind, AgentTransport, ProfileId, ProviderId, RuntimeKey, WorkspaceId,
};
use larkline_kernel::provider_catalog::{ProviderCatalog, ProviderDefinition};

use crate::detect::resolve_executable;

/// Resolved provider launch settings for one profile/provider pair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderSelection {
    pub provider_id: ProviderId,
    pub definition: ProviderDefinition,
    pub transport: AgentTransport,
    pub binary: PathBuf,
    pub launch_args: Vec<String>,
    pub enabled: bool,
    pub provider_config: Option<ProviderConfig>,
}

impl ProviderSelection {
    /// Stable fingerprint of the process launch configuration.
    ///
    /// Used as part of a [`RuntimeKey`] so that two different launch
    /// configurations never share a runtime process.
    pub fn launch_fingerprint(&self) -> String {
        launch_fingerprint(
            self.transport,
            &self.binary,
            &self.launch_args,
            self.provider_config
                .as_ref()
                .and_then(|config| config.mode.as_deref()),
        )
    }

    pub fn build_request(
        &self,
        profile_id: ProfileId,
        workspace_id: WorkspaceId,
        cwd: impl Into<PathBuf>,
    ) -> DriverBuildRequest {
        DriverBuildRequest {
            profile_id,
            workspace_id,
            cwd: cwd.into(),
            provider_id: self.provider_id,
            definition: self.definition.clone(),
            transport: self.transport,
            binary: self.binary.clone(),
            launch_args: self.launch_args.clone(),
            provider_config: self.provider_config.clone(),
            enabled: self.enabled,
        }
    }
}

/// Everything a factory needs to construct one concrete driver instance.
#[derive(Debug, Clone)]
pub struct DriverBuildRequest {
    pub profile_id: ProfileId,
    pub workspace_id: WorkspaceId,
    pub cwd: PathBuf,
    pub provider_id: ProviderId,
    pub definition: ProviderDefinition,
    pub transport: AgentTransport,
    pub binary: PathBuf,
    pub launch_args: Vec<String>,
    pub provider_config: Option<ProviderConfig>,
    pub enabled: bool,
}

impl DriverBuildRequest {
    pub fn from_selection(
        selection: ProviderSelection,
        profile_id: ProfileId,
        workspace_id: WorkspaceId,
        cwd: impl Into<PathBuf>,
    ) -> Self {
        selection.build_request(profile_id, workspace_id, cwd)
    }

    pub fn launch_fingerprint(&self) -> String {
        launch_fingerprint(
            self.transport,
            &self.binary,
            &self.launch_args,
            self.provider_config
                .as_ref()
                .and_then(|config| config.mode.as_deref()),
        )
    }

    /// Identity of a reusable runtime process for this launch request.
    pub fn runtime_key(&self) -> RuntimeKey {
        RuntimeKey {
            profile_id: self.profile_id.clone(),
            provider_id: self.provider_id,
            workspace_id: self.workspace_id.clone(),
            launch_fingerprint: self.launch_fingerprint(),
        }
    }
}

/// Canonical, non-secret launch fingerprint.
pub fn launch_fingerprint(
    transport: AgentTransport,
    binary: &Path,
    args: &[String],
    mode: Option<&str>,
) -> String {
    format!(
        "transport={};binary={};args={};mode={}",
        transport.as_str(),
        binary.display(),
        args.join("\u{1f}"),
        mode.unwrap_or("")
    )
}

/// Provider-specific driver constructor.
///
/// One factory is registered per `(ProviderId, AgentTransport)` pair, which
/// allows a provider to expose both an ACP and a native implementation without
/// changing the registry API. Factories receive the resolved launch request
/// and return a driver ready to accept sessions.
pub trait ProviderFactory: Send + Sync {
    fn provider_id(&self) -> ProviderId;
    fn transport(&self) -> AgentTransport;
    fn create(&self, request: DriverBuildRequest) -> Result<Arc<dyn AgentDriver>, AgentError>;
}

/// Adapter that turns a closure into a [`ProviderFactory`].
pub struct FnProviderFactory<F> {
    provider_id: ProviderId,
    transport: AgentTransport,
    build: F,
}

impl<F> FnProviderFactory<F>
where
    F: Fn(DriverBuildRequest) -> Result<Arc<dyn AgentDriver>, AgentError> + Send + Sync,
{
    pub fn new(provider_id: impl Into<ProviderId>, transport: AgentTransport, build: F) -> Self {
        Self {
            provider_id: provider_id.into(),
            transport,
            build,
        }
    }
}

impl<F> ProviderFactory for FnProviderFactory<F>
where
    F: Fn(DriverBuildRequest) -> Result<Arc<dyn AgentDriver>, AgentError> + Send + Sync,
{
    fn provider_id(&self) -> ProviderId {
        self.provider_id
    }

    fn transport(&self) -> AgentTransport {
        self.transport
    }

    fn create(&self, request: DriverBuildRequest) -> Result<Arc<dyn AgentDriver>, AgentError> {
        (self.build)(request)
    }
}

/// Transport-level fallback factory.
///
/// Used for generic transports such as ACP: any catalog provider whose
/// resolved transport matches and has no exact `(provider, transport)` factory
/// is built by this factory.
pub trait TransportFactory: Send + Sync {
    fn transport(&self) -> AgentTransport;
    fn create(&self, request: DriverBuildRequest) -> Result<Arc<dyn AgentDriver>, AgentError>;
}

/// Adapter that turns a closure into a [`TransportFactory`].
pub struct FnTransportFactory<F> {
    transport: AgentTransport,
    build: F,
}

impl<F> FnTransportFactory<F>
where
    F: Fn(DriverBuildRequest) -> Result<Arc<dyn AgentDriver>, AgentError> + Send + Sync,
{
    pub fn new(transport: AgentTransport, build: F) -> Self {
        Self { transport, build }
    }
}

impl<F> TransportFactory for FnTransportFactory<F>
where
    F: Fn(DriverBuildRequest) -> Result<Arc<dyn AgentDriver>, AgentError> + Send + Sync,
{
    fn transport(&self) -> AgentTransport {
        self.transport
    }

    fn create(&self, request: DriverBuildRequest) -> Result<Arc<dyn AgentDriver>, AgentError> {
        (self.build)(request)
    }
}

type FactoryTable = BTreeMap<ProviderId, BTreeMap<String, Arc<dyn ProviderFactory>>>;
type TransportFactoryTable = BTreeMap<String, Arc<dyn TransportFactory>>;
type DriverTable = BTreeMap<ProviderId, BTreeMap<String, Arc<dyn AgentDriver>>>;
type FactoryReadGuard<'a> = RwLockReadGuard<'a, FactoryTable>;
type FactoryWriteGuard<'a> = RwLockWriteGuard<'a, FactoryTable>;
type DriverReadGuard<'a> = RwLockReadGuard<'a, DriverTable>;
type DriverWriteGuard<'a> = RwLockWriteGuard<'a, DriverTable>;

/// Registry of driver factories and externally supplied driver instances.
#[derive(Default)]
pub struct DriverRegistry {
    factories: RwLock<FactoryTable>,
    transport_factories: RwLock<TransportFactoryTable>,
    external: RwLock<DriverTable>,
}

impl DriverRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    fn read_factories(&self) -> FactoryReadGuard<'_> {
        self.factories.read().unwrap_or_else(|err| err.into_inner())
    }

    fn write_factories(&self) -> FactoryWriteGuard<'_> {
        self.factories
            .write()
            .unwrap_or_else(|err| err.into_inner())
    }

    fn read_external(&self) -> DriverReadGuard<'_> {
        self.external.read().unwrap_or_else(|err| err.into_inner())
    }

    fn write_external(&self) -> DriverWriteGuard<'_> {
        self.external.write().unwrap_or_else(|err| err.into_inner())
    }

    fn transport_key(transport: AgentTransport) -> String {
        transport.as_str().to_string()
    }

    /// Register a provider factory for the provider/transport it reports.
    pub fn register_factory(&self, factory: Arc<dyn ProviderFactory>) {
        let provider_id = factory.provider_id();
        let key = Self::transport_key(factory.transport());
        self.write_factories()
            .entry(provider_id)
            .or_default()
            .insert(key, factory);
    }

    pub fn register_factory_owned<F>(&self, factory: F)
    where
        F: ProviderFactory + 'static,
    {
        self.register_factory(Arc::new(factory));
    }

    pub fn unregister_factory(&self, provider_id: &ProviderId, transport: AgentTransport) -> bool {
        let mut factories = self.write_factories();
        let key = Self::transport_key(transport);
        let removed = factories
            .get_mut(provider_id)
            .is_some_and(|transports| transports.remove(&key).is_some());
        if factories.get(provider_id).is_some_and(BTreeMap::is_empty) {
            factories.remove(provider_id);
        }
        removed
    }

    /// Register a transport-level fallback factory.
    pub fn register_transport_factory(&self, factory: Arc<dyn TransportFactory>) {
        let key = Self::transport_key(factory.transport());
        self.transport_factories
            .write()
            .unwrap_or_else(|err| err.into_inner())
            .insert(key, factory);
    }

    pub fn has_transport_factory(&self, transport: AgentTransport) -> bool {
        self.transport_factories
            .read()
            .unwrap_or_else(|err| err.into_inner())
            .contains_key(&Self::transport_key(transport))
    }

    /// Register an already constructed driver for `provider_id`/`transport`.
    pub fn register_driver(
        &self,
        provider_id: impl Into<ProviderId>,
        transport: AgentTransport,
        driver: Arc<dyn AgentDriver>,
    ) {
        let provider_id = provider_id.into();
        let key = Self::transport_key(transport);
        self.write_external()
            .entry(provider_id)
            .or_default()
            .insert(key, driver);
    }

    pub fn unregister_driver(&self, provider_id: &ProviderId, transport: AgentTransport) -> bool {
        let mut external = self.write_external();
        let key = Self::transport_key(transport);
        let removed = external
            .get_mut(provider_id)
            .is_some_and(|transports| transports.remove(&key).is_some());
        if external.get(provider_id).is_some_and(BTreeMap::is_empty) {
            external.remove(provider_id);
        }
        removed
    }

    pub fn has_factory(&self, provider_id: &ProviderId, transport: AgentTransport) -> bool {
        self.read_factories()
            .get(provider_id)
            .is_some_and(|transports| transports.contains_key(&Self::transport_key(transport)))
    }

    pub fn has_external_driver(&self, provider_id: &ProviderId, transport: AgentTransport) -> bool {
        self.read_external()
            .get(provider_id)
            .is_some_and(|transports| transports.contains_key(&Self::transport_key(transport)))
    }

    pub fn has_provider(&self, provider_id: &ProviderId) -> bool {
        !self.supported_transports(provider_id).is_empty()
    }

    /// Transports for which a factory or external driver is registered.
    pub fn supported_transports(&self, provider_id: &ProviderId) -> Vec<AgentTransport> {
        let mut transports = Vec::new();
        if let Some(entries) = self.read_factories().get(provider_id) {
            collect_transports(entries.keys(), &mut transports);
        }
        if let Some(entries) = self.read_external().get(provider_id) {
            collect_transports(entries.keys(), &mut transports);
        }
        transports.sort_by_key(|transport| transport.as_str());
        transports.dedup();
        transports
    }

    pub fn provider_ids(&self) -> Vec<ProviderId> {
        let mut ids: Vec<ProviderId> = self
            .read_factories()
            .keys()
            .chain(self.read_external().keys())
            .cloned()
            .collect();
        ids.sort();
        ids.dedup();
        ids
    }

    /// Construct (or return an external) driver for the requested provider,
    /// transport and launch configuration.
    pub fn build_driver(
        &self,
        request: DriverBuildRequest,
    ) -> Result<Arc<dyn AgentDriver>, AgentError> {
        if !request.enabled {
            return Err(AgentError::provider_unavailable(format!(
                "provider `{}` is disabled in the active profile",
                request.provider_id
            )));
        }

        let transport_key = Self::transport_key(request.transport);
        if let Some(driver) = self
            .read_external()
            .get(&request.provider_id)
            .and_then(|transports| transports.get(&transport_key))
            .cloned()
        {
            return Ok(driver);
        }

        let factory = self
            .read_factories()
            .get(&request.provider_id)
            .and_then(|transports| transports.get(&transport_key))
            .cloned();
        if let Some(factory) = factory {
            return factory.create(request);
        }
        let transport_factory = self
            .transport_factories
            .read()
            .unwrap_or_else(|err| err.into_inner())
            .get(&transport_key)
            .cloned();
        if let Some(transport_factory) = transport_factory {
            return transport_factory.create(request);
        }
        let supported = self.supported_transports(&request.provider_id);
        let detail = if supported.is_empty() {
            "no factory is registered for this provider".to_string()
        } else {
            format!(
                "registered transports: {}",
                supported
                    .iter()
                    .map(|transport| transport.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        Err(AgentError::provider_unavailable(format!(
            "no driver for provider `{}` transport `{}` ({detail})",
            request.provider_id,
            request.transport.as_str()
        )))
    }

    /// Resolve a profile/provider selection and build its driver.
    pub fn resolve_and_build(
        &self,
        profile: &ProfileConfig,
        provider: ProviderId,
        profile_id: impl Into<ProfileId>,
        workspace_id: impl Into<WorkspaceId>,
        cwd: impl Into<PathBuf>,
    ) -> Result<(ProviderSelection, Arc<dyn AgentDriver>), AgentError> {
        let selection = resolve_provider_selection(profile, provider)?;
        let request = selection.build_request(profile_id.into(), workspace_id.into(), cwd);
        let driver = self.build_driver(request)?;
        Ok((selection, driver))
    }
}

impl std::fmt::Debug for DriverRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DriverRegistry")
            .field("providers", &self.provider_ids())
            .finish()
    }
}

fn collect_transports<'a>(keys: impl Iterator<Item = &'a String>, out: &mut Vec<AgentTransport>) {
    for key in keys {
        if let Some(transport) = AgentTransport::parse(key) {
            out.push(transport);
        }
    }
}

/// Provider configuration block for `provider`, if present.
pub fn provider_config(profile: &ProfileConfig, provider: ProviderId) -> Option<&ProviderConfig> {
    profile.agents.as_ref()?.providers.as_ref()?.get(&provider)
}

/// Explicitly configured transport, or `Ok(None)` when absent.
pub fn configured_transport(
    profile: &ProfileConfig,
    provider: ProviderId,
) -> Result<Option<AgentTransport>, AgentError> {
    let Some(config) = provider_config(profile, provider) else {
        return Ok(None);
    };
    let Some(raw) = config.transport.as_deref() else {
        return Ok(None);
    };
    if raw.trim().is_empty() {
        return Ok(None);
    }
    AgentTransport::parse(raw).map(Some).ok_or_else(|| {
        AgentError::with_kind(
            AgentErrorKind::InvalidState,
            format!(
                "unknown transport `{raw}` for provider `{}`",
                provider.provider_id()
            ),
        )
    })
}

fn effective_definition(
    profile: &ProfileConfig,
    provider: &ProviderId,
) -> Result<ProviderDefinition, AgentError> {
    ProviderCatalog::effective(profile)
        .get(provider)
        .cloned()
        .ok_or_else(|| {
            AgentError::with_kind(
                AgentErrorKind::Unsupported,
                format!("unknown provider `{provider}`"),
            )
        })
}

/// Validate that `transport` is allowed for `definition`.
pub fn validate_provider_transport(
    definition: &ProviderDefinition,
    transport: AgentTransport,
) -> Result<AgentTransport, AgentError> {
    if definition.supports_transport(transport) {
        Ok(transport)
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

/// Choose the transport for a provider using an already-resolved catalog
/// definition (explicit config wins when allowed, otherwise the catalog
/// default).
pub fn select_provider_transport_for(
    profile: &ProfileConfig,
    provider: ProviderId,
    definition: &ProviderDefinition,
) -> Result<AgentTransport, AgentError> {
    let transport = configured_transport(profile, provider)?.unwrap_or(definition.transport);
    validate_provider_transport(definition, transport)
}

/// Choose the transport for a provider.
///
/// Explicit config wins when it is allowed for the provider; otherwise the
/// provider's catalog default is used. Unsupported combinations fail here
/// instead of silently falling back.
pub fn select_provider_transport(
    profile: &ProfileConfig,
    provider: ProviderId,
) -> Result<AgentTransport, AgentError> {
    let definition = effective_definition(profile, &provider)?;
    select_provider_transport_for(profile, provider, &definition)
}

pub fn is_provider_enabled(profile: &ProfileConfig, provider: ProviderId) -> bool {
    profile.enabled_agents().contains(&provider)
}

/// Resolve the command string (or absolute path) for a provider using the
/// documented precedence:
/// injected overrides are handled by callers, then `agents.binaries`,
/// `agents.providers.<id>.binary`, `<PROVIDER>_BIN`, catalog default, id.
pub fn binary_command_for(
    profile: &ProfileConfig,
    provider: ProviderId,
    definition: Option<&ProviderDefinition>,
    env: &dyn Fn(&str) -> Option<String>,
) -> String {
    let non_empty = |value: &str| !value.trim().is_empty();
    if let Some(configured) = profile
        .agents
        .as_ref()
        .and_then(|agents| agents.binaries.as_ref())
        .and_then(|binaries| binaries.get(&provider))
        .filter(|value| non_empty(value))
    {
        return configured.clone();
    }
    if let Some(configured) = provider_config(profile, provider)
        .and_then(|config| config.binary.as_deref())
        .filter(|value| non_empty(value))
    {
        return configured.to_string();
    }
    let env_var = provider.env_bin_var();
    if let Some(configured) = env(&env_var).filter(|value| non_empty(value)) {
        return configured;
    }
    if let Some(definition) = definition
        && non_empty(&definition.binary)
    {
        return definition.binary.clone();
    }
    provider.as_str().to_string()
}

fn resolve_binary(command: &str) -> Result<PathBuf, AgentError> {
    resolve_executable(command)
        .map(|resolved| resolved.path)
        .map_err(|error| {
            AgentError::provider_unavailable(format!(
                "provider binary `{command}` unavailable: {error}"
            ))
        })
}

/// Resolve the provider's executable path.
pub fn select_provider_binary(
    profile: &ProfileConfig,
    provider: ProviderId,
) -> Result<PathBuf, AgentError> {
    let catalog = ProviderCatalog::effective(profile);
    let command = binary_command_for(profile, provider, catalog.get(&provider), &|name| {
        std::env::var(name).ok()
    });
    resolve_binary(&command)
}

/// Resolve transport, executable and launch args with an injectable binary
/// resolver (useful in tests and embedders).
pub fn resolve_provider_selection_with<F>(
    profile: &ProfileConfig,
    provider: ProviderId,
    resolve: F,
) -> Result<ProviderSelection, AgentError>
where
    F: FnOnce(&str) -> Result<PathBuf, AgentError>,
{
    let catalog = ProviderCatalog::effective(profile);
    let definition = catalog.get(&provider).cloned().ok_or_else(|| {
        AgentError::with_kind(
            AgentErrorKind::Unsupported,
            format!("unknown provider `{provider}`"),
        )
    })?;
    let config = provider_config(profile, provider).cloned();
    let transport = select_provider_transport_for(profile, provider, &definition)?;
    let enabled = catalog.enabled_ids(profile).contains(&provider);
    let command = binary_command_for(profile, provider, Some(&definition), &|name| {
        std::env::var(name).ok()
    });
    let binary = resolve(&command)?;
    let launch_args = config
        .as_ref()
        .and_then(|config| config.args.clone())
        .unwrap_or_else(|| {
            if transport == AgentTransport::AcpStdio {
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
        enabled,
        provider_config: config,
    })
}

/// Resolve the complete launch selection for a profile/provider pair.
pub fn resolve_provider_selection(
    profile: &ProfileConfig,
    provider: ProviderId,
) -> Result<ProviderSelection, AgentError> {
    resolve_provider_selection_with(profile, provider, resolve_binary)
}

/// Resolve the reusable runtime key for a profile/provider/workspace.
pub fn resolve_runtime_key(
    profile: &ProfileConfig,
    provider: ProviderId,
    profile_id: impl Into<ProfileId>,
    workspace_id: impl Into<WorkspaceId>,
) -> Result<RuntimeKey, AgentError> {
    let selection = resolve_provider_selection(profile, provider)?;
    let launch_fingerprint = selection.launch_fingerprint();
    Ok(RuntimeKey {
        profile_id: profile_id.into(),
        provider_id: selection.provider_id,
        workspace_id: workspace_id.into(),
        launch_fingerprint,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use larkline_contract::ports::agent_driver::{
        AgentSessionHandle, ConfigSnapshot, DriverContext, ResumeSessionRequest,
        SendMessageRequest, SetConfigRequest, StartSessionRequest, TurnHandle,
    };
    use larkline_kernel::domain::{AgentSessionRecordId, AgentTransport, RunPermissions};

    use crate::fake_driver::FakeAgentDriver;

    struct CountingFactory {
        provider_id: ProviderId,
        transport: AgentTransport,
        calls: Arc<AtomicUsize>,
    }

    impl ProviderFactory for CountingFactory {
        fn provider_id(&self) -> ProviderId {
            self.provider_id
        }

        fn transport(&self) -> AgentTransport {
            self.transport
        }

        fn create(&self, _request: DriverBuildRequest) -> Result<Arc<dyn AgentDriver>, AgentError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(Arc::new(
                FakeAgentDriver::new().with_provider_id(self.provider_id),
            ))
        }
    }

    fn profile_with_provider(
        provider: ProviderId,
        transport: Option<&str>,
        binary: &str,
    ) -> ProfileConfig {
        let mut profile = ProfileConfig::default();
        let agents = profile.agents.get_or_insert_with(Default::default);
        agents
            .binaries
            .get_or_insert_with(Default::default)
            .insert(provider, binary.to_string());
        if let Some(transport) = transport {
            let providers = agents.providers.get_or_insert_with(Default::default);
            providers.insert(
                provider,
                ProviderConfig {
                    transport: Some(transport.to_string()),
                    ..ProviderConfig::default()
                },
            );
        }
        profile
    }

    #[test]
    fn default_transport_keeps_claude_and_codex_native() {
        let profile = ProfileConfig::default();
        assert_eq!(
            select_provider_transport(&profile, ProviderId::new("claude")).unwrap(),
            AgentTransport::NativeStdio
        );
        assert_eq!(
            select_provider_transport(&profile, ProviderId::new("codex")).unwrap(),
            AgentTransport::NativeStdio
        );
        assert_eq!(
            select_provider_transport(&profile, ProviderId::new("opencode")).unwrap(),
            AgentTransport::AcpStdio
        );
        assert_eq!(
            select_provider_transport(&profile, ProviderId::new("pi")).unwrap(),
            AgentTransport::NativeJsonRpc
        );
        assert_eq!(
            select_provider_transport(&profile, ProviderId::new("omp")).unwrap(),
            AgentTransport::AcpStdio
        );
    }

    #[test]
    fn explicit_profile_transport_wins_for_any_provider() {
        let profile =
            profile_with_provider(ProviderId::new("codex"), Some("native_json_rpc"), "codex");
        assert_eq!(
            select_provider_transport(&profile, ProviderId::new("codex")).unwrap(),
            AgentTransport::NativeJsonRpc
        );

        let invalid =
            profile_with_provider(ProviderId::new("claude"), Some("carrier-pigeon"), "claude");
        assert!(select_provider_transport(&invalid, ProviderId::new("claude")).is_err());
    }

    #[test]
    fn selection_resolves_configured_binary_args_and_fingerprint() {
        let mut profile = profile_with_provider(ProviderId::new("codex"), None, "/opt/codex");
        profile
            .agents
            .as_mut()
            .unwrap()
            .providers
            .get_or_insert_with(Default::default)
            .insert(
                ProviderId::new("codex"),
                ProviderConfig {
                    args: Some(vec!["app-server".to_string()]),
                    mode: Some("app".to_string()),
                    ..ProviderConfig::default()
                },
            );

        let selection =
            resolve_provider_selection_with(&profile, ProviderId::new("codex"), |command| {
                Ok(PathBuf::from(format!("/resolved/{command}")))
            })
            .unwrap();
        assert_eq!(selection.provider_id, ProviderId::from("codex"));
        assert_eq!(selection.transport, AgentTransport::NativeStdio);
        assert_eq!(selection.binary, PathBuf::from("/resolved//opt/codex"));
        assert_eq!(selection.launch_args, vec!["app-server".to_string()]);
        assert!(selection.enabled);
        assert!(selection.launch_fingerprint().contains("args=app-server"));

        let changed = ProviderSelection {
            launch_args: vec!["different".to_string()],
            ..selection.clone()
        };
        assert_ne!(selection.launch_fingerprint(), changed.launch_fingerprint());
    }

    #[tokio::test]
    async fn registry_builds_from_factory_and_checks_transport() {
        let registry = DriverRegistry::new();
        let calls = Arc::new(AtomicUsize::new(0));
        registry.register_factory(Arc::new(CountingFactory {
            provider_id: ProviderId::from("fake"),
            transport: AgentTransport::NativeStdio,
            calls: calls.clone(),
        }));
        assert!(registry.has_factory(&ProviderId::from("fake"), AgentTransport::NativeStdio));
        assert!(registry.has_provider(&ProviderId::from("fake")));
        assert_eq!(
            registry.supported_transports(&ProviderId::from("fake")),
            vec![AgentTransport::NativeStdio]
        );

        let request = DriverBuildRequest {
            profile_id: ProfileId::from("p"),
            workspace_id: WorkspaceId::from("w"),
            cwd: PathBuf::from("/tmp"),
            provider_id: ProviderId::from("fake"),
            definition: larkline_kernel::provider_catalog::ProviderCatalog::builtin()
                .get(&ProviderId::new("claude"))
                .expect("builtin claude definition")
                .clone(),
            transport: AgentTransport::NativeStdio,
            binary: PathBuf::from("/bin/fake"),
            launch_args: Vec::new(),
            provider_config: None,
            enabled: true,
        };
        let driver = registry.build_driver(request.clone()).unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            driver.describe().await.unwrap().id,
            ProviderId::from("fake")
        );

        // No silent fallback to another transport.
        let wrong_transport = DriverBuildRequest {
            transport: AgentTransport::AcpStdio,
            ..request
        };
        assert!(registry.build_driver(wrong_transport).is_err());
    }

    #[test]
    fn registry_returns_external_driver_without_invoking_factory() {
        let registry = DriverRegistry::new();
        let fake: Arc<dyn AgentDriver> =
            Arc::new(FakeAgentDriver::with_kind(ProviderId::new("codex")));
        registry.register_driver(
            ProviderId::from("codex"),
            AgentTransport::NativeStdio,
            fake.clone(),
        );
        let request = DriverBuildRequest {
            profile_id: ProfileId::from("p"),
            workspace_id: WorkspaceId::from("w"),
            cwd: PathBuf::from("/tmp"),
            provider_id: ProviderId::from("codex"),
            definition: larkline_kernel::provider_catalog::ProviderCatalog::builtin()
                .get(&ProviderId::new("codex"))
                .expect("builtin codex definition")
                .clone(),
            transport: AgentTransport::NativeStdio,
            binary: PathBuf::from("/bin/codex"),
            launch_args: Vec::new(),
            provider_config: None,
            enabled: true,
        };
        let built = registry.build_driver(request).unwrap();
        assert!(Arc::ptr_eq(&fake, &built));
    }

    #[test]
    fn resolve_and_build_uses_config_transport() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("codex");
        std::fs::write(&exe, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let profile = profile_with_provider(
            ProviderId::new("codex"),
            Some("native_json_rpc"),
            exe.to_str().unwrap(),
        );
        let registry = DriverRegistry::new();
        let calls = Arc::new(AtomicUsize::new(0));
        registry.register_factory(Arc::new(CountingFactory {
            provider_id: ProviderId::from("codex"),
            transport: AgentTransport::NativeJsonRpc,
            calls: calls.clone(),
        }));
        let (selection, _driver) = registry
            .resolve_and_build(
                &profile,
                ProviderId::new("codex"),
                "profile",
                "workspace",
                "/tmp",
            )
            .unwrap();
        assert_eq!(selection.transport, AgentTransport::NativeJsonRpc);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Disabled provider is not built.
        let mut disabled = profile.clone();
        disabled
            .agents
            .as_mut()
            .unwrap()
            .providers
            .get_or_insert_with(Default::default)
            .get_mut(&ProviderId::new("codex"))
            .unwrap()
            .enabled = Some(false);
        assert!(
            registry
                .resolve_and_build(
                    &disabled,
                    ProviderId::new("codex"),
                    "profile",
                    "workspace",
                    "/tmp"
                )
                .is_err()
        );
    }

    // Keep trait imports used by this test module even as coverage grows.
    #[allow(dead_code)]
    async fn _contract_shape(
        driver: &dyn AgentDriver,
        context: DriverContext,
        session: &AgentSessionHandle,
        turn: &TurnHandle,
    ) -> Result<ConfigSnapshot, AgentError> {
        let _ = driver.capabilities(&context).await?;
        let _ = driver
            .start_session(StartSessionRequest {
                context: context.clone(),
                agent_session_id: AgentSessionRecordId::new("agent-a"),
                cwd: context.cwd.clone(),
                model: None,
                effort: None,
                permissions: RunPermissions::default(),
                event_sink: Arc::new(crate::fake_driver::RecordingEventSink::default()),
            })
            .await?;
        let _ = driver
            .resume_session(ResumeSessionRequest {
                context,
                agent_session_id: AgentSessionRecordId::new("a"),
                native_session_id: "n".into(),
                cwd: PathBuf::from("/tmp"),
                model: None,
                effort: None,
                permissions: RunPermissions::default(),
                event_sink: Arc::new(crate::fake_driver::RecordingEventSink::default()),
            })
            .await?;
        let _ = driver
            .send_message(
                session,
                SendMessageRequest {
                    turn_id: turn.turn_id.clone(),
                    message_id: None,
                    idempotency_key: "k".into(),
                    content: Vec::new(),
                },
            )
            .await
            .ok();
        driver
            .set_config(session, SetConfigRequest::default())
            .await
    }
}
