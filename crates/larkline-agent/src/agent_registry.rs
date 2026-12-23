//! Agent adapters and the per-bridge registry.
//!
//! The bridge never links an agent. `AgentRegistry` maps each `AgentKind` to an
//! `AgentAdapter` and creates the built-in Claude/Codex adapters and the
//! OpenCode ACP adapter lazily on first use. Nothing is spawned while
//! constructing the registry or while querying capabilities; only `start_run`
//! launches an agent process or lazily starts OpenCode's shared ACP process.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use crate::resolve_executable;
use anyhow::{anyhow, bail};
use async_trait::async_trait;
use larkline_core::{AgentKind, ProviderConfig};

use crate::agent_runner::{AgentProcess, AgentSpec};
use crate::native::codex::CodexNativeMode;
use crate::opencode::OpenCodeAdapter;
#[cfg(test)]
use larkline_core::domain::permission::RunPermissions;

// Capability types and the static Claude/Codex option tables live in
// `agent_settings`; re-exported here so adapter/registry callers keep the
// same paths.
pub use crate::agent_settings::{
    AgentCapabilities, AgentOption, claude_efforts, claude_models, codex_efforts, codex_models,
};

pub use larkline_core::domain::capabilities::AgentAvailability;
pub use larkline_core::ports::agent::{
    AgentConfigOptionView, AgentRuntimeSnapshot, AgentSessionSummary,
};
pub use larkline_kernel::domain::acp::AgentRunRequest;

/// Best-effort runtime snapshot for `/status` / `/doctor`. Querying it must
/// Uniform adapter interface. Claude/Codex wrap `AgentProcess::spawn`; the
/// OpenCode ACP adapter lazily starts a shared ACP process and wraps each run
/// in the same `AgentProcess` handle.
#[async_trait]
pub trait AgentAdapter: Send + Sync {
    fn kind(&self) -> AgentKind;

    /// Check binary availability without starting a long-lived agent process
    /// (short-lived version/help probes are allowed).
    async fn availability(&self) -> AgentAvailability;

    /// Model/effort options for `project` (ignored by the static built-ins).
    async fn capabilities(&self, project: Option<&Path>) -> AgentCapabilities;

    /// Start one run and return the unified process handle.
    async fn start_run(&self, request: AgentRunRequest) -> anyhow::Result<AgentProcess>;

    /// Apply model/effort to an existing live session, when supported.
    async fn apply_session_config(
        &self,
        _session_id: &str,
        _cwd: &Path,
        _model: Option<&str>,
        _effort: Option<&str>,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    /// List resumable sessions for `cwd`. Built-in line adapters do not keep
    /// a history index, so the default reports the feature as unsupported.
    async fn list_sessions(&self, _cwd: &Path) -> anyhow::Result<Vec<AgentSessionSummary>> {
        Err(anyhow!(
            "{} does not support session listing",
            self.kind().display_name()
        ))
    }

    /// Best-effort runtime snapshot for `/status` and `/doctor`. Implementations
    /// must not start a long-lived process to answer this query.
    fn runtime_snapshot(
        &self,
        _project: Option<&Path>,
        _session_id: Option<&str>,
    ) -> AgentRuntimeSnapshot {
        AgentRuntimeSnapshot::default()
    }

    /// Release any process/cache held by the adapter.
    async fn close(&self) -> anyhow::Result<()>;
}

pub(crate) type BinaryOverrides = Arc<RwLock<BTreeMap<AgentKind, PathBuf>>>;
pub(crate) type ProviderConfigs = Arc<RwLock<BTreeMap<AgentKind, ProviderConfig>>>;

pub(crate) fn resolve_binary(
    kind: AgentKind,
    request_binary: Option<&Path>,
    overrides: &RwLock<BTreeMap<AgentKind, PathBuf>>,
) -> anyhow::Result<PathBuf> {
    let (candidate, source) = if let Some(path) = request_binary {
        (path.to_path_buf(), "request")
    } else {
        let override_path = overrides
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&kind)
            .cloned();
        if let Some(path) = override_path {
            (path, "registry override")
        } else if let Some(env_override) = {
            let key = format!("{}_BIN", kind.binary_name().to_ascii_uppercase());
            std::env::var(key).ok().filter(|value| !value.is_empty())
        } {
            (PathBuf::from(env_override), "environment override")
        } else {
            (PathBuf::from(kind.binary_name()), "PATH")
        }
    };

    let command = candidate.to_string_lossy();
    let resolved = resolve_executable(&command).map_err(|err| {
        anyhow!(
            "{} binary is not available ({}): {}",
            kind.display_name(),
            source,
            err
        )
    })?;
    Ok(resolved.path)
}

/// Built-in adapter for the line-protocol CLIs (Claude Code, Codex).
struct BuiltinAdapter {
    kind: AgentKind,
    overrides: BinaryOverrides,
    provider_configs: ProviderConfigs,
}

impl BuiltinAdapter {
    fn new(kind: AgentKind, overrides: BinaryOverrides, provider_configs: ProviderConfigs) -> Self {
        Self {
            kind,
            overrides,
            provider_configs,
        }
    }

    fn resolve_binary(&self, request_binary: Option<&Path>) -> anyhow::Result<PathBuf> {
        resolve_binary(self.kind, request_binary, &self.overrides)
    }

    fn provider_config(&self) -> Option<ProviderConfig> {
        self.provider_configs
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&self.kind)
            .cloned()
    }
}

#[async_trait]
impl AgentAdapter for BuiltinAdapter {
    fn kind(&self) -> AgentKind {
        self.kind
    }

    async fn availability(&self) -> AgentAvailability {
        match self.resolve_binary(None) {
            Ok(binary) => AgentAvailability::available(binary),
            Err(err) => AgentAvailability::unavailable(err.to_string()),
        }
    }

    async fn capabilities(&self, _project: Option<&Path>) -> AgentCapabilities {
        let availability = self.availability().await;
        AgentCapabilities::from_availability(self.kind, &availability)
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
        let config = self.provider_config();
        let transport = config
            .as_ref()
            .and_then(|config| config.transport.as_deref())
            .map(|raw| {
                larkline_kernel::domain::runtime::AgentTransport::parse(raw).ok_or_else(|| {
                    anyhow!("invalid transport `{raw}` for {}", self.kind.display_name())
                })
            })
            .transpose()?;
        let mut codex_mode: Option<CodexNativeMode> = config
            .as_ref()
            .and_then(|config| config.mode.as_deref())
            .and_then(CodexNativeMode::parse);
        match (self.kind, transport) {
            (
                AgentKind::Claude,
                Some(larkline_kernel::domain::runtime::AgentTransport::NativeStdio),
            )
            | (AgentKind::Claude, None) => {}
            (AgentKind::Claude, Some(other)) => {
                bail!(
                    "Claude Code transport `{}` is not implemented in the native path; use native or configure a supported provider",
                    other.as_str()
                )
            }
            (
                AgentKind::Codex,
                Some(larkline_kernel::domain::runtime::AgentTransport::NativeJsonRpc),
            ) => {
                codex_mode = Some(CodexNativeMode::AppServer);
            }
            (
                AgentKind::Codex,
                Some(larkline_kernel::domain::runtime::AgentTransport::NativeStdio),
            ) => {
                codex_mode.get_or_insert(CodexNativeMode::ExecJson);
            }
            (AgentKind::Codex, Some(other)) => {
                bail!(
                    "Codex transport `{}` is not implemented in the native path",
                    other.as_str()
                )
            }
            (AgentKind::Codex, None) => {}
            _ => {}
        }
        let extra_args = config.and_then(|config| config.args).unwrap_or_default();
        let spec = AgentSpec {
            kind: self.kind,
            approvals: request.approvals,
            binary,
            cwd: request.cwd,
            prompt: request.prompt,
            session_id: request.session_id,
            model: request.model,
            effort: request.effort,
            permissions: request.permissions,
            images: request.images,
            bot_open_id: request.bot_open_id,
            bot_name: request.bot_name,
            extra_args,
            codex_mode,
        };
        AgentProcess::spawn(spec).await
    }

    async fn close(&self) -> anyhow::Result<()> {
        // The child process lives in `AgentProcess`, so the adapter owns no
        // resources for the line-protocol agents.
        Ok(())
    }
}

/// Registry of agent adapters owned by one bridge.
///
/// Built-in Claude/Codex/OpenCode adapters are created lazily on first `get`
/// and cached in the adapter map; `register` replaces an entry (used by tests).
/// Disabled agents return explicit errors.
pub struct AgentRegistry {
    adapters: RwLock<BTreeMap<AgentKind, Arc<dyn AgentAdapter>>>,
    overrides: BinaryOverrides,
    provider_configs: ProviderConfigs,
    enabled: RwLock<Option<BTreeSet<AgentKind>>>,
}

impl Default for AgentRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl AgentRegistry {
    pub fn new() -> Self {
        Self {
            adapters: RwLock::new(BTreeMap::new()),
            overrides: Arc::new(RwLock::new(BTreeMap::new())),
            provider_configs: Arc::new(RwLock::new(BTreeMap::new())),
            enabled: RwLock::new(None),
        }
    }

    /// Builder helper: set enabled agents at construction time.
    pub fn with_enabled_agents(self, agents: impl IntoIterator<Item = AgentKind>) -> Self {
        self.set_enabled_agents(agents);
        self
    }

    /// Builder helper: register one binary override at construction time.
    pub fn with_binary_override(self, kind: AgentKind, binary: impl Into<PathBuf>) -> Self {
        self.set_binary_override(kind, binary);
        self
    }

    /// Builder helper: register binary overrides at construction time.
    pub fn with_binary_overrides(
        self,
        overrides: impl IntoIterator<Item = (AgentKind, PathBuf)>,
    ) -> Self {
        self.set_binary_overrides(overrides);
        self
    }

    /// Restrict which agents this registry may create/serve. An empty list
    /// disables every agent; `None` (the default) enables all registered ones.
    pub fn set_enabled_agents(&self, agents: impl IntoIterator<Item = AgentKind>) {
        let set = agents.into_iter().collect::<BTreeSet<_>>();
        *self
            .enabled
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(set);
    }

    pub fn enabled_agents(&self) -> Option<Vec<AgentKind>> {
        self.enabled
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .map(|set| {
                AgentKind::ALL
                    .into_iter()
                    .filter(|kind| set.contains(kind))
                    .collect()
            })
    }

    pub fn is_enabled(&self, kind: AgentKind) -> bool {
        self.enabled
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .is_none_or(|set| set.contains(&kind))
    }

    /// Set the binary override for `kind` (profile legacy default or
    /// `agents.binaries`). Takes effect immediately for existing adapters.
    pub fn set_binary_override(&self, kind: AgentKind, binary: impl Into<PathBuf>) {
        self.overrides
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(kind, binary.into());
    }

    pub fn set_binary_overrides(&self, overrides: impl IntoIterator<Item = (AgentKind, PathBuf)>) {
        let mut map = self
            .overrides
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for (kind, binary) in overrides {
            map.insert(kind, binary);
        }
    }

    /// Configure per-provider launch options from `agents.providers`.
    pub fn set_provider_configs(
        &self,
        configs: impl IntoIterator<Item = (AgentKind, ProviderConfig)>,
    ) {
        let mut map = self
            .provider_configs
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        map.clear();
        map.extend(configs);
        drop(map);
        // Existing provider adapters may have cached launch options; clear
        // cached adapters so the next lookup rebuilds with current config.
        self.adapters
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
    }

    pub fn binary_override(&self, kind: AgentKind) -> Option<PathBuf> {
        self.overrides
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&kind)
            .cloned()
    }

    /// Register an adapter, replacing any cached built-in for that kind.
    pub fn register(&self, adapter: Arc<dyn AgentAdapter>) {
        let kind = adapter.kind();
        self.adapters
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(kind, adapter);
    }

    /// Return the adapter for `kind`, creating and caching the built-in
    /// Claude/Codex/OpenCode adapter on first use. Does not spawn any process.
    pub fn get(&self, kind: AgentKind) -> anyhow::Result<Arc<dyn AgentAdapter>> {
        if !self.is_enabled(kind) {
            bail!(
                "agent {} is not enabled for this profile",
                kind.display_name()
            );
        }
        if let Some(adapter) = self
            .adapters
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&kind)
            .cloned()
        {
            return Ok(adapter);
        }

        let adapter: Arc<dyn AgentAdapter> = match kind {
            AgentKind::Claude | AgentKind::Codex => Arc::new(BuiltinAdapter::new(
                kind,
                Arc::clone(&self.overrides),
                Arc::clone(&self.provider_configs),
            )),
            AgentKind::Opencode => Arc::new(OpenCodeAdapter::with_overrides_and_config(
                Arc::clone(&self.overrides),
                Arc::clone(&self.provider_configs),
            )),
            AgentKind::Pi | AgentKind::Omp => {
                Arc::new(crate::provider_adapter::UnifiedProviderAdapter::new(
                    kind,
                    Arc::clone(&self.overrides),
                    Arc::clone(&self.provider_configs),
                ))
            }
        };
        let mut adapters = self
            .adapters
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(existing) = adapters.get(&kind).cloned() {
            return Ok(existing);
        }
        adapters.insert(kind, Arc::clone(&adapter));
        Ok(adapter)
    }

    /// Check binary availability without starting a long-lived agent process
    /// (OpenCode may run short-lived `--version` / `acp --help` probes).
    pub async fn availability(&self, kind: AgentKind) -> AgentAvailability {
        match self.get(kind) {
            Ok(adapter) => adapter.availability().await,
            Err(err) => AgentAvailability::unavailable(err.to_string()),
        }
    }

    /// Query capabilities. Unregistered/disabled agents return an unavailable
    /// capability snapshot carrying the explicit reason.
    pub async fn capabilities(&self, kind: AgentKind, project: Option<&Path>) -> AgentCapabilities {
        match self.get(kind) {
            Ok(adapter) => adapter.capabilities(project).await,
            Err(err) => AgentCapabilities::from_availability(
                kind,
                &AgentAvailability::unavailable(err.to_string()),
            ),
        }
    }

    /// Best-effort runtime snapshot for `/status` / `/doctor` without starting
    /// a long-lived process.
    pub fn runtime_snapshot(
        &self,
        kind: AgentKind,
        project: Option<&Path>,
        session_id: Option<&str>,
    ) -> AgentRuntimeSnapshot {
        match self.get(kind) {
            Ok(adapter) => adapter.runtime_snapshot(project, session_id),
            Err(_) => AgentRuntimeSnapshot::default(),
        }
    }

    /// List resumable sessions for `cwd` through the registered adapter.
    pub async fn list_sessions(
        &self,
        kind: AgentKind,
        cwd: &Path,
    ) -> anyhow::Result<Vec<AgentSessionSummary>> {
        let adapter = self.get(kind)?;
        adapter.list_sessions(cwd).await
    }

    /// Start a run through the adapter registered for `request.kind`.
    pub async fn start_run(&self, request: AgentRunRequest) -> anyhow::Result<AgentProcess> {
        let adapter = self.get(request.kind)?;
        adapter.start_run(request).await
    }

    /// Close every instantiated adapter, logging per-adapter failures so a
    /// shutdown always attempts all of them.
    pub async fn close_all(&self) {
        let adapters: Vec<Arc<dyn AgentAdapter>> = self
            .adapters
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .cloned()
            .collect();
        for adapter in adapters {
            if let Err(err) = adapter.close().await {
                tracing::warn!(
                    agent = adapter.kind().binary_name(),
                    error = %err,
                    "failed to close agent adapter"
                );
            }
        }
    }
}

#[async_trait]
impl larkline_core::ports::agent::AgentRuntime for AgentRegistry {
    fn is_enabled(&self, kind: AgentKind) -> bool {
        AgentRegistry::is_enabled(self, kind)
    }

    async fn availability(&self, kind: AgentKind) -> AgentAvailability {
        AgentRegistry::availability(self, kind).await
    }

    async fn capabilities(&self, kind: AgentKind, project: Option<&Path>) -> AgentCapabilities {
        AgentRegistry::capabilities(self, kind, project).await
    }

    fn runtime_snapshot(
        &self,
        kind: AgentKind,
        project: Option<&Path>,
        session_id: Option<&str>,
    ) -> AgentRuntimeSnapshot {
        AgentRegistry::runtime_snapshot(self, kind, project, session_id)
    }

    async fn list_sessions(
        &self,
        kind: AgentKind,
        cwd: &Path,
    ) -> Result<Vec<AgentSessionSummary>, larkline_core::ports::agent::AgentError> {
        AgentRegistry::list_sessions(self, kind, cwd)
            .await
            .map_err(|error| larkline_core::ports::agent::AgentError::new(error.to_string()))
    }

    async fn apply_session_config(
        &self,
        kind: AgentKind,
        session_id: &str,
        cwd: &Path,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> Result<(), larkline_core::ports::agent::AgentError> {
        let adapter = self
            .get(kind)
            .map_err(|error| larkline_core::ports::agent::AgentError::new(error.to_string()))?;
        adapter
            .apply_session_config(session_id, cwd, model, effort)
            .await
            .map_err(|error| larkline_core::ports::agent::AgentError::new(error.to_string()))
    }

    async fn start_run(
        &self,
        request: AgentRunRequest,
    ) -> Result<
        Box<dyn larkline_core::ports::agent::AgentRun>,
        larkline_core::ports::agent::AgentError,
    > {
        let process = AgentRegistry::start_run(self, request)
            .await
            .map_err(|error| larkline_core::ports::agent::AgentError::new(error.to_string()))?;
        Ok(Box::new(process))
    }

    async fn close_all(&self) {
        AgentRegistry::close_all(self).await;
    }
}

#[async_trait]
impl larkline_core::ports::agent::AgentRun for AgentProcess {
    async fn next_events(&mut self) -> Option<Vec<larkline_core::domain::event::AgentEvent>> {
        AgentProcess::next_events(self).await
    }

    async fn respond_to_permission(
        &mut self,
        request_id: &str,
        response: larkline_core::domain::event::PermissionResponse,
    ) -> Result<(), larkline_core::ports::agent::AgentError> {
        AgentProcess::respond_to_permission(self, request_id, response)
            .await
            .map_err(|error| larkline_core::ports::agent::AgentError::new(error.to_string()))
    }

    async fn respond_to_question(
        &mut self,
        request_id: &str,
        raw_input: &serde_json::Value,
        answers: &[larkline_core::domain::event::QuestionAnswer],
    ) -> Result<(), larkline_core::ports::agent::AgentError> {
        AgentProcess::respond_to_question(self, request_id, raw_input, answers)
            .await
            .map_err(|error| larkline_core::ports::agent::AgentError::new(error.to_string()))
    }

    async fn close_stdin(&mut self) {
        AgentProcess::close_stdin(self).await;
    }

    async fn finish(&mut self) -> Vec<larkline_core::domain::event::AgentEvent> {
        AgentProcess::finish(self).await
    }

    async fn kill(&mut self) {
        AgentProcess::kill(self).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct FakeAdapter {
        kind: AgentKind,
        availability: AgentAvailability,
        capabilities: AgentCapabilities,
        availability_calls: AtomicUsize,
        capabilities_calls: AtomicUsize,
        start_calls: AtomicUsize,
        close_calls: AtomicUsize,
        last_request: Mutex<Option<AgentRunRequest>>,
    }

    impl FakeAdapter {
        fn new(kind: AgentKind) -> Self {
            Self {
                kind,
                availability: AgentAvailability::available(PathBuf::from("/fake/bin")),
                capabilities: AgentCapabilities {
                    agent: kind,
                    available: true,
                    unavailable_reason: None,
                    models: vec![AgentOption {
                        id: Some("fake-model".into()),
                        label: "Fake Model".into(),
                        is_default: false,
                    }],
                    efforts: vec![AgentOption {
                        id: Some("fake-effort".into()),
                        label: "Fake Effort".into(),
                        is_default: false,
                    }],
                    ..crate::agent_settings::static_capabilities(kind)
                },
                availability_calls: AtomicUsize::new(0),
                capabilities_calls: AtomicUsize::new(0),
                start_calls: AtomicUsize::new(0),
                close_calls: AtomicUsize::new(0),
                last_request: Mutex::new(None),
            }
        }
    }

    #[async_trait]
    impl AgentAdapter for FakeAdapter {
        fn kind(&self) -> AgentKind {
            self.kind
        }

        async fn availability(&self) -> AgentAvailability {
            self.availability_calls.fetch_add(1, Ordering::SeqCst);
            self.availability.clone()
        }

        async fn capabilities(&self, _project: Option<&Path>) -> AgentCapabilities {
            self.capabilities_calls.fetch_add(1, Ordering::SeqCst);
            self.capabilities.clone()
        }

        async fn start_run(&self, request: AgentRunRequest) -> anyhow::Result<AgentProcess> {
            self.start_calls.fetch_add(1, Ordering::SeqCst);
            *self
                .last_request
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(request);
            Err(anyhow!("fake start_run"))
        }

        async fn close(&self) -> anyhow::Result<()> {
            self.close_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    fn request(kind: AgentKind) -> AgentRunRequest {
        AgentRunRequest {
            kind,
            binary: None,
            cwd: PathBuf::from("/work"),
            prompt: "hello".into(),
            session_id: None,
            model: None,
            effort: None,
            permissions: RunPermissions::default(),
            approvals: false,
            images: Vec::new(),
            bot_open_id: None,
            bot_name: None,
            acp_interaction: None,
        }
    }

    #[cfg(unix)]
    fn fake_executable(dir: &Path, name: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        std::fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[test]
    fn lazily_creates_and_caches_builtin_adapters() {
        let registry = AgentRegistry::new();
        assert!(registry.binary_override(AgentKind::Claude).is_none());

        let first = registry.get(AgentKind::Claude).expect("claude adapter");
        let again = registry.get(AgentKind::Claude).expect("cached claude");
        assert_eq!(first.kind(), AgentKind::Claude);
        assert!(Arc::ptr_eq(&first, &again));

        let codex = registry.get(AgentKind::Codex).expect("codex adapter");
        assert_eq!(codex.kind(), AgentKind::Codex);
        assert!(!Arc::ptr_eq(&first, &codex));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn explicit_unsupported_transport_is_rejected_instead_of_ignored() {
        let registry = AgentRegistry::new();
        registry.set_provider_configs([(
            AgentKind::Claude,
            larkline_core::ProviderConfig {
                transport: Some("acp".into()),
                ..Default::default()
            },
        )]);
        let mut request = request(AgentKind::Claude);
        request.binary = Some(PathBuf::from("/bin/true"));
        let error = registry
            .start_run(request)
            .await
            .err()
            .expect("unsupported Claude ACP transport must fail explicitly");
        assert!(
            error
                .to_string()
                .contains("transport `acp_stdio` is not implemented"),
            "{error}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn opencode_adapter_is_lazy_and_uses_shared_binary_overrides() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("acp-server-started");
        let script = dir.path().join("fake-opencode");
        let body = format!(
            "#!/bin/sh\nif [ \"$1\" = \"acp\" ] && [ \"$2\" != \"--help\" ]; then echo started > \"{}\"; fi\nexit 0\n",
            marker.display()
        );
        std::fs::write(&script, body).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let registry = AgentRegistry::new();
        let adapter = registry.get(AgentKind::Opencode).expect("opencode adapter");
        assert_eq!(adapter.kind(), AgentKind::Opencode);
        let again = registry.get(AgentKind::Opencode).expect("cached opencode");
        assert!(Arc::ptr_eq(&adapter, &again));
        // Constructing the adapter neither probes nor spawns anything.
        assert!(!marker.exists());

        // Overrides set after lazy creation still affect the adapter.
        registry.set_binary_override(AgentKind::Opencode, &script);
        let availability = registry.availability(AgentKind::Opencode).await;
        assert!(availability.available, "{availability:?}");
        assert_eq!(availability.binary, Some(script.clone()));

        let capabilities = registry.capabilities(AgentKind::Opencode, None).await;
        assert_eq!(capabilities.agent, AgentKind::Opencode);
        assert!(capabilities.available);
        assert_eq!(capabilities.models.len(), 1);
        assert_eq!(capabilities.models[0].id, None);
        assert!(capabilities.models[0].is_default);
        assert_eq!(capabilities.efforts.len(), 1);
        assert!(capabilities.efforts[0].is_default);
        assert!(
            !marker.exists(),
            "capabilities/availability probes must not start the long-lived ACP process"
        );
        registry.close_all().await;
    }

    #[tokio::test]
    async fn missing_opencode_binary_is_unavailable_and_start_fails_without_spawning() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing-opencode");
        let registry = AgentRegistry::new().with_binary_override(AgentKind::Opencode, &missing);

        let availability = registry.availability(AgentKind::Opencode).await;
        assert!(!availability.available);
        assert!(
            availability
                .reason
                .as_deref()
                .is_some_and(|reason| reason.contains("missing-opencode"))
        );

        let capabilities = registry.capabilities(AgentKind::Opencode, None).await;
        assert_eq!(capabilities.agent, AgentKind::Opencode);
        assert!(!capabilities.available);
        assert!(
            capabilities
                .unavailable_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("missing-opencode"))
        );
        assert_eq!(capabilities.models[0].id, None);
        assert!(capabilities.models[0].is_default);
        assert_eq!(capabilities.efforts[0].id, None);
        assert!(capabilities.efforts[0].is_default);

        let err = registry
            .start_run(request(AgentKind::Opencode))
            .await
            .err()
            .expect("opencode start fails")
            .to_string();
        assert!(err.contains("OpenCode"), "{err}");
        assert!(err.contains("OPENCODE_BIN"), "{err}");
    }

    #[tokio::test]
    async fn disabled_agents_are_rejected() {
        let registry = AgentRegistry::new().with_enabled_agents([AgentKind::Claude]);
        assert_eq!(registry.enabled_agents(), Some(vec![AgentKind::Claude]));
        assert!(registry.is_enabled(AgentKind::Claude));
        assert!(!registry.is_enabled(AgentKind::Codex));
        assert!(registry.get(AgentKind::Claude).is_ok());

        let err = registry
            .get(AgentKind::Codex)
            .err()
            .expect("codex disabled")
            .to_string();
        assert!(err.contains("not enabled"), "{err}");
        let err = registry
            .get(AgentKind::Opencode)
            .err()
            .expect("opencode disabled")
            .to_string();
        assert!(err.contains("not enabled"), "{err}");

        let capabilities = registry.capabilities(AgentKind::Codex, None).await;
        assert!(!capabilities.available);
        assert!(
            capabilities
                .unavailable_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("not enabled"))
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn builtin_capabilities_report_static_models_and_efforts() {
        let dir = tempfile::tempdir().unwrap();
        let claude = fake_executable(dir.path(), "fake-claude");
        let missing = dir.path().join("missing-codex");
        let registry = AgentRegistry::new()
            .with_binary_override(AgentKind::Claude, &claude)
            .with_binary_override(AgentKind::Codex, &missing);

        let claude_caps = registry.capabilities(AgentKind::Claude, None).await;
        assert_eq!(claude_caps.agent, AgentKind::Claude);
        assert!(claude_caps.available);
        assert!(claude_caps.unavailable_reason.is_none());
        assert!(
            claude_caps
                .models
                .iter()
                .any(|option| option.id.as_deref() == Some("claude-sonnet-5"))
        );
        assert!(claude_caps.models[0].is_default);
        assert_eq!(claude_caps.models[0].id, None);
        assert!(
            claude_caps
                .efforts
                .iter()
                .any(|option| option.id.as_deref() == Some("high"))
        );

        let codex_caps = registry.capabilities(AgentKind::Codex, None).await;
        assert_eq!(codex_caps.agent, AgentKind::Codex);
        assert!(!codex_caps.available);
        assert!(
            codex_caps
                .unavailable_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("missing-codex"))
        );
        // Static option lists remain visible so the UI can explain the agent.
        assert!(
            codex_caps
                .models
                .iter()
                .any(|option| option.id.as_deref() == Some("gpt-5"))
        );
        assert!(
            codex_caps
                .efforts
                .iter()
                .any(|option| option.id.as_deref() == Some("high"))
        );

        let availability = registry.availability(AgentKind::Claude).await;
        assert!(availability.available);
        assert_eq!(availability.binary, Some(claude));
    }

    #[tokio::test]
    async fn missing_binary_fails_before_spawning() {
        let registry = AgentRegistry::new()
            .with_binary_override(AgentKind::Claude, "/definitely/missing/claude-binary");
        let availability = registry.availability(AgentKind::Claude).await;
        assert!(!availability.available);
        let reason = availability.reason.expect("reason");
        assert!(reason.contains("claude-binary"), "{reason}");
        assert!(reason.contains("not available"), "{reason}");

        let capabilities = registry.capabilities(AgentKind::Claude, None).await;
        assert!(!capabilities.available);

        let err = registry
            .start_run(request(AgentKind::Claude))
            .await
            .err()
            .expect("missing binary fails")
            .to_string();
        assert!(err.contains("claude-binary"), "{err}");
        assert!(err.contains("not available"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn binary_resolution_prefers_request_then_registry_override() {
        let dir = tempfile::tempdir().unwrap();
        let request_binary = fake_executable(dir.path(), "request-claude");
        let override_binary = fake_executable(dir.path(), "override-claude");
        let overrides = RwLock::new(BTreeMap::from([(
            AgentKind::Claude,
            override_binary.clone(),
        )]));

        let resolved =
            resolve_binary(AgentKind::Claude, None, &overrides).expect("override resolves");
        assert_eq!(resolved, override_binary);
        let resolved = resolve_binary(AgentKind::Claude, Some(&request_binary), &overrides)
            .expect("request resolves");
        assert_eq!(resolved, request_binary);
    }

    #[tokio::test]
    async fn registered_fake_adapter_is_used_and_closed() {
        let fake = Arc::new(FakeAdapter::new(AgentKind::Claude));
        let fake_dyn: Arc<dyn AgentAdapter> = fake.clone();
        let registry = AgentRegistry::new();
        registry.register(fake_dyn.clone());

        let adapter = registry.get(AgentKind::Claude).expect("registered adapter");
        assert!(Arc::ptr_eq(&adapter, &fake_dyn));

        let availability = registry.availability(AgentKind::Claude).await;
        assert!(availability.available);
        assert_eq!(fake.availability_calls.load(Ordering::SeqCst), 1);

        let capabilities = registry
            .capabilities(AgentKind::Claude, Some(Path::new("/work")))
            .await;
        assert_eq!(capabilities.agent, AgentKind::Claude);
        assert_eq!(capabilities.models[0].id.as_deref(), Some("fake-model"));
        assert_eq!(capabilities.efforts[0].id.as_deref(), Some("fake-effort"));
        assert_eq!(fake.capabilities_calls.load(Ordering::SeqCst), 1);

        let mut run = request(AgentKind::Claude);
        run.model = Some("fake-model".into());
        run.effort = Some("fake-effort".into());
        let err = registry
            .start_run(run)
            .await
            .err()
            .expect("fake start_run error")
            .to_string();
        assert!(err.contains("fake start_run"), "{err}");
        assert_eq!(fake.start_calls.load(Ordering::SeqCst), 1);
        let recorded = fake
            .last_request
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .expect("recorded request");
        assert_eq!(recorded.model.as_deref(), Some("fake-model"));
        assert_eq!(recorded.effort.as_deref(), Some("fake-effort"));

        registry.close_all().await;
        assert_eq!(fake.close_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn close_all_closes_every_registered_adapter() {
        let claude = Arc::new(FakeAdapter::new(AgentKind::Claude));
        let codex = Arc::new(FakeAdapter::new(AgentKind::Codex));
        let registry = AgentRegistry::new();
        registry.register(claude.clone());
        registry.register(codex.clone());
        registry.close_all().await;
        assert_eq!(claude.close_calls.load(Ordering::SeqCst), 1);
        assert_eq!(codex.close_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn static_capability_lists_include_defaults_and_known_values() {
        for options in [
            claude_models(),
            codex_models(),
            claude_efforts(),
            codex_efforts(),
        ] {
            assert!(options[0].is_default);
            assert_eq!(options[0].id, None);
        }
        assert!(
            claude_efforts()
                .iter()
                .any(|option| option.id.as_deref() == Some("max"))
        );
        assert!(
            codex_efforts()
                .iter()
                .any(|option| option.id.as_deref() == Some("high"))
        );
    }
}
