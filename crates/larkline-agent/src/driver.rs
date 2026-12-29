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
//! 2. otherwise the provider's stable [`AgentKind::default_transport`] is used.
//!
//! The registry never silently switches Claude or Codex away from their native
//! drivers when a factory or transport is missing.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};

use larkline_contract::ports::agent_driver::AgentDriver;
use larkline_kernel::config::{AgentKind, ProfileConfig, ProviderConfig};
use larkline_kernel::domain::{
    AgentError, AgentErrorKind, AgentTransport, ProfileId, ProviderId, RuntimeKey, WorkspaceId,
};

use crate::detect::resolve_executable;

/// Resolved provider launch settings for one profile/provider pair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderSelection {
    pub provider_id: ProviderId,
    pub agent_kind: AgentKind,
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
            provider_id: self.provider_id.clone(),
            agent_kind: self.agent_kind,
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
    pub agent_kind: AgentKind,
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
            provider_id: self.provider_id.clone(),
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
        self.provider_id.clone()
    }

    fn transport(&self) -> AgentTransport {
        self.transport
    }

    fn create(&self, request: DriverBuildRequest) -> Result<Arc<dyn AgentDriver>, AgentError> {
        (self.build)(request)
    }
}

type FactoryTable = BTreeMap<ProviderId, BTreeMap<String, Arc<dyn ProviderFactory>>>;
type DriverTable = BTreeMap<ProviderId, BTreeMap<String, Arc<dyn AgentDriver>>>;
type FactoryReadGuard<'a> = RwLockReadGuard<'a, FactoryTable>;
type FactoryWriteGuard<'a> = RwLockWriteGuard<'a, FactoryTable>;
type DriverReadGuard<'a> = RwLockReadGuard<'a, DriverTable>;
type DriverWriteGuard<'a> = RwLockWriteGuard<'a, DriverTable>;

/// Registry of driver factories and externally supplied driver instances.
#[derive(Default)]
pub struct DriverRegistry {
    factories: RwLock<FactoryTable>,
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

    /// Register an externally supplied driver using the agent's default
    /// transport.
    pub fn register_driver_for_agent(&self, kind: AgentKind, driver: Arc<dyn AgentDriver>) {
        self.register_driver(
            ProviderId::from_agent_kind(kind),
            kind.default_transport(),
            driver,
        );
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
        let Some(factory) = factory else {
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
            return Err(AgentError::provider_unavailable(format!(
                "no driver for provider `{}` transport `{}` ({detail})",
                request.provider_id,
                request.transport.as_str()
            )));
        };

        factory.create(request)
    }

    /// Resolve a profile/provider selection and build its driver.
    pub fn resolve_and_build(
        &self,
        profile: &ProfileConfig,
        provider: AgentKind,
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
pub fn provider_config(profile: &ProfileConfig, provider: AgentKind) -> Option<&ProviderConfig> {
    profile.agents.as_ref()?.providers.as_ref()?.get(&provider)
}

/// Explicitly configured transport, or `Ok(None)` when absent.
pub fn configured_transport(
    profile: &ProfileConfig,
    provider: AgentKind,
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

/// Choose the transport for a provider.
///
/// Explicit config wins; otherwise the provider's stable default is used.
/// Claude and Codex therefore keep their native stdio default unless the
/// profile explicitly selects another registered transport.
pub fn select_provider_transport(
    profile: &ProfileConfig,
    provider: AgentKind,
) -> Result<AgentTransport, AgentError> {
    Ok(configured_transport(profile, provider)?.unwrap_or_else(|| provider.default_transport()))
}

pub fn is_provider_enabled(profile: &ProfileConfig, provider: AgentKind) -> bool {
    let listed_enabled = profile
        .agents
        .as_ref()
        .and_then(|agents| agents.enabled.as_ref())
        .is_none_or(|enabled| enabled.contains(&provider));
    let provider_enabled =
        provider_config(profile, provider).is_none_or(ProviderConfig::is_enabled);
    listed_enabled && provider_enabled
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

/// Resolve the provider's executable path (`agents.binaries` override, then
/// `PATH`).
pub fn select_provider_binary(
    profile: &ProfileConfig,
    provider: AgentKind,
) -> Result<PathBuf, AgentError> {
    let configured = profile
        .agents
        .as_ref()
        .and_then(|agents| agents.binaries.as_ref())
        .and_then(|binaries| binaries.get(&provider));
    match configured {
        Some(command) => resolve_binary(command),
        None => resolve_binary(provider.binary_name()),
    }
}

/// Resolve transport, executable and launch args with an injectable binary
/// resolver (useful in tests and embedders).
pub fn resolve_provider_selection_with<F>(
    profile: &ProfileConfig,
    provider: AgentKind,
    resolve: F,
) -> Result<ProviderSelection, AgentError>
where
    F: FnOnce(&str) -> Result<PathBuf, AgentError>,
{
    let config = provider_config(profile, provider);
    let transport = select_provider_transport(profile, provider)?;
    let configured_binary = profile
        .agents
        .as_ref()
        .and_then(|agents| agents.binaries.as_ref())
        .and_then(|binaries| binaries.get(&provider));
    let command = configured_binary
        .map(String::as_str)
        .unwrap_or_else(|| provider.binary_name());
    let binary = resolve(command)?;
    Ok(ProviderSelection {
        provider_id: ProviderId::from_agent_kind(provider),
        agent_kind: provider,
        transport,
        binary,
        launch_args: config
            .and_then(|config| config.args.clone())
            .unwrap_or_default(),
        enabled: is_provider_enabled(profile, provider),
        provider_config: config.cloned(),
    })
}

/// Resolve the complete launch selection for a profile/provider pair.
pub fn resolve_provider_selection(
    profile: &ProfileConfig,
    provider: AgentKind,
) -> Result<ProviderSelection, AgentError> {
    resolve_provider_selection_with(profile, provider, resolve_binary)
}

/// Resolve the reusable runtime key for a profile/provider/workspace.
pub fn resolve_runtime_key(
    profile: &ProfileConfig,
    provider: AgentKind,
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
            self.provider_id.clone()
        }

        fn transport(&self) -> AgentTransport {
            self.transport
        }

        fn create(&self, _request: DriverBuildRequest) -> Result<Arc<dyn AgentDriver>, AgentError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(Arc::new(
                FakeAgentDriver::new().with_provider_id(self.provider_id.clone()),
            ))
        }
    }

    fn profile_with_provider(
        provider: AgentKind,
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
            select_provider_transport(&profile, AgentKind::Claude).unwrap(),
            AgentTransport::NativeStdio
        );
        assert_eq!(
            select_provider_transport(&profile, AgentKind::Codex).unwrap(),
            AgentTransport::NativeStdio
        );
        assert_eq!(
            select_provider_transport(&profile, AgentKind::Opencode).unwrap(),
            AgentTransport::AcpStdio
        );
        assert_eq!(
            select_provider_transport(&profile, AgentKind::Pi).unwrap(),
            AgentTransport::NativeJsonRpc
        );
        assert_eq!(
            select_provider_transport(&profile, AgentKind::Omp).unwrap(),
            AgentTransport::AcpStdio
        );
    }

    #[test]
    fn explicit_profile_transport_wins_for_any_provider() {
        let profile = profile_with_provider(AgentKind::Codex, Some("native_json_rpc"), "codex");
        assert_eq!(
            select_provider_transport(&profile, AgentKind::Codex).unwrap(),
            AgentTransport::NativeJsonRpc
        );

        let invalid = profile_with_provider(AgentKind::Claude, Some("carrier-pigeon"), "claude");
        assert!(select_provider_transport(&invalid, AgentKind::Claude).is_err());
    }

    #[test]
    fn selection_resolves_configured_binary_args_and_fingerprint() {
        let mut profile = profile_with_provider(AgentKind::Codex, None, "/opt/codex");
        profile
            .agents
            .as_mut()
            .unwrap()
            .providers
            .get_or_insert_with(Default::default)
            .insert(
                AgentKind::Codex,
                ProviderConfig {
                    args: Some(vec!["app-server".to_string()]),
                    mode: Some("app".to_string()),
                    ..ProviderConfig::default()
                },
            );

        let selection = resolve_provider_selection_with(&profile, AgentKind::Codex, |command| {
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
            agent_kind: AgentKind::Claude,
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
        let fake: Arc<dyn AgentDriver> = Arc::new(FakeAgentDriver::with_kind(AgentKind::Codex));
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
            agent_kind: AgentKind::Codex,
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
            AgentKind::Codex,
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
            .resolve_and_build(&profile, AgentKind::Codex, "profile", "workspace", "/tmp")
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
            .get_mut(&AgentKind::Codex)
            .unwrap()
            .enabled = Some(false);
        assert!(
            registry
                .resolve_and_build(&disabled, AgentKind::Codex, "profile", "workspace", "/tmp")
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
