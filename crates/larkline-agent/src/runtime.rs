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
use larkline_contract::ports::agent::{
    AgentRuntime, AgentRuntimeSnapshot, AgentSessionSummary, SessionOperation,
    SessionOperationOutcome,
};
use larkline_contract::ports::agent_driver::{
    AgentDriver, AgentEventSink, AgentSessionHandle, ConfigSnapshot, DriverContext,
    ResumeSessionRequest, SendMessageRequest, SetConfigRequest, StartSessionRequest, TurnHandle,
};
use larkline_kernel::config::{AgentKind, ProfileConfig};
use larkline_kernel::domain::agent_event::{AgentEvent, AgentEventEnvelope, ConfigOption};
use larkline_kernel::domain::{
    AgentAvailability, AgentCapabilities, AgentError, AgentErrorKind, AgentTransport,
    ConversationScopeId, ProfileId, ProviderDescriptor, ProviderId, QuestionResponse, RuntimeId,
    SessionId, TurnStatus, WorkspaceId,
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
    managed: BTreeMap<RuntimeId, Arc<dyn AgentDriver>>,
}

/// Event sink wrapper that completes turn/session accounting in the manager
/// before forwarding unified events to the caller.
struct ManagedEventSink {
    inner: Arc<dyn AgentEventSink>,
    manager: AgentRuntimeManager,
    runtime_id: RuntimeId,
}

#[async_trait]
impl AgentEventSink for ManagedEventSink {
    async fn publish(&self, event: AgentEventEnvelope) -> Result<(), AgentError> {
        let terminal = match &event.event {
            AgentEvent::TurnCompleted => Some(TurnStatus::Completed),
            AgentEvent::TurnFailed { .. } => Some(TurnStatus::Failed),
            AgentEvent::TurnCancelled => Some(TurnStatus::Cancelled),
            _ => None,
        };
        let session_ended = matches!(event.event, AgentEvent::SessionEnded);
        let process_exit = match &event.event {
            AgentEvent::TurnFailed { error }
                if error.kind == Some(AgentErrorKind::ProcessExited) =>
            {
                Some(error.clone())
            }
            _ => None,
        };
        // Update manager accounting before forwarding: consumers may react to
        // a terminal event immediately and end the session, which must not
        // observe the turn as still active or park it as Unknown.
        if let Some(error) = process_exit {
            let _ = self
                .manager
                .notify_process_exit(&self.runtime_id, Some(error));
        } else if let (Some(status), Some(turn_id)) = (terminal, event.turn_id.as_ref()) {
            let _ = self
                .manager
                .complete_turn(&self.runtime_id, turn_id, status);
        }
        if session_ended && self.manager.is_runtime_alive(&self.runtime_id) {
            let _ = self
                .manager
                .end_session(&self.runtime_id, &event.session_id);
        }
        self.inner.publish(event).await
    }
}

/// Driver wrapper bound to one manager runtime. Enforces session/turn limits
/// and translates driver lifecycle events into manager callbacks.
struct ManagedDriver {
    inner: Arc<dyn AgentDriver>,
    manager: AgentRuntimeManager,
    runtime_id: RuntimeId,
}

impl ManagedDriver {
    fn new(
        inner: Arc<dyn AgentDriver>,
        manager: AgentRuntimeManager,
        runtime_id: RuntimeId,
    ) -> Self {
        Self {
            inner,
            manager,
            runtime_id,
        }
    }

    fn wrap_sink(&self, inner: Arc<dyn AgentEventSink>) -> Arc<dyn AgentEventSink> {
        Arc::new(ManagedEventSink {
            inner,
            manager: self.manager.clone(),
            runtime_id: self.runtime_id.clone(),
        })
    }

    fn cleanup_failed_start(
        &self,
        session_id: &larkline_kernel::domain::SessionId,
    ) -> Result<(), AgentError> {
        self.manager.end_session(&self.runtime_id, session_id)
    }
}

#[async_trait]
impl AgentDriver for ManagedDriver {
    async fn describe(&self) -> Result<ProviderDescriptor, AgentError> {
        self.inner.describe().await
    }

    async fn capabilities(&self, context: &DriverContext) -> Result<AgentCapabilities, AgentError> {
        self.inner.capabilities(context).await
    }

    async fn start_session(
        &self,
        mut request: StartSessionRequest,
    ) -> Result<AgentSessionHandle, AgentError> {
        let session_id = request.context.session_id.clone();
        if self
            .manager
            .bound_agent_session(&self.runtime_id, &session_id)
            .is_some()
        {
            return Err(AgentError::with_kind(
                AgentErrorKind::InvalidState,
                format!("session `{session_id}` is already active on this runtime"),
            ));
        }
        self.manager
            .acquire_session(&self.runtime_id, &session_id)?;
        request.event_sink = self.wrap_sink(request.event_sink);
        match self.inner.start_session(request).await {
            Ok(handle) => {
                if handle.session_id != session_id {
                    let _ = self.inner.end_session(&handle).await;
                    let _ = self.cleanup_failed_start(&session_id);
                    return Err(AgentError::with_kind(
                        AgentErrorKind::InvalidState,
                        format!(
                            "driver returned session {} for requested session {session_id}",
                            handle.session_id
                        ),
                    ));
                }
                if let Err(error) = self.manager.bind_agent_session(
                    &self.runtime_id,
                    &session_id,
                    handle.agent_session_id.clone(),
                ) {
                    let _ = self.inner.end_session(&handle).await;
                    let _ = self.cleanup_failed_start(&session_id);
                    return Err(error);
                }
                Ok(handle)
            }
            Err(error) => {
                let _ = self.cleanup_failed_start(&session_id);
                if error.kind == Some(AgentErrorKind::ProcessExited) {
                    let _ = self
                        .manager
                        .notify_process_exit(&self.runtime_id, Some(error.clone()));
                }
                Err(error)
            }
        }
    }

    async fn resume_session(
        &self,
        mut request: ResumeSessionRequest,
    ) -> Result<AgentSessionHandle, AgentError> {
        let session_id = request.context.session_id.clone();
        if self
            .manager
            .bound_agent_session(&self.runtime_id, &session_id)
            .is_some()
        {
            return Err(AgentError::with_kind(
                AgentErrorKind::InvalidState,
                format!("session `{session_id}` is already active on this runtime"),
            ));
        }
        self.manager
            .acquire_session(&self.runtime_id, &session_id)?;
        request.event_sink = self.wrap_sink(request.event_sink);
        match self.inner.resume_session(request).await {
            Ok(handle) => {
                if handle.session_id != session_id {
                    let _ = self.inner.end_session(&handle).await;
                    let _ = self.cleanup_failed_start(&session_id);
                    return Err(AgentError::with_kind(
                        AgentErrorKind::InvalidState,
                        format!(
                            "driver returned session {} for requested session {session_id}",
                            handle.session_id
                        ),
                    ));
                }
                if let Err(error) = self.manager.bind_agent_session(
                    &self.runtime_id,
                    &session_id,
                    handle.agent_session_id.clone(),
                ) {
                    let _ = self.inner.end_session(&handle).await;
                    let _ = self.cleanup_failed_start(&session_id);
                    return Err(error);
                }
                Ok(handle)
            }
            Err(error) => {
                let _ = self.cleanup_failed_start(&session_id);
                if error.kind == Some(AgentErrorKind::ProcessExited) {
                    let _ = self
                        .manager
                        .notify_process_exit(&self.runtime_id, Some(error.clone()));
                }
                Err(error)
            }
        }
    }

    async fn end_session(&self, session: &AgentSessionHandle) -> Result<(), AgentError> {
        let result = self.inner.end_session(session).await;
        let _ = self
            .manager
            .end_session(&self.runtime_id, &session.session_id);
        result
    }

    async fn send_message(
        &self,
        session: &AgentSessionHandle,
        request: SendMessageRequest,
    ) -> Result<TurnHandle, AgentError> {
        let turn_id = request.turn_id.clone();
        self.manager
            .register_turn(&self.runtime_id, &session.session_id, &turn_id)?;
        match self.inner.send_message(session, request).await {
            Ok(handle) => Ok(handle),
            Err(error) => {
                if error.kind == Some(AgentErrorKind::ProcessExited) {
                    let _ = self
                        .manager
                        .notify_process_exit(&self.runtime_id, Some(error.clone()));
                } else {
                    let _ =
                        self.manager
                            .complete_turn(&self.runtime_id, &turn_id, TurnStatus::Failed);
                }
                Err(error)
            }
        }
    }

    async fn cancel_turn(
        &self,
        session: &AgentSessionHandle,
        turn: &TurnHandle,
    ) -> Result<(), AgentError> {
        let result = self.inner.cancel_turn(session, turn).await;
        if result.is_ok() {
            let _ =
                self.manager
                    .complete_turn(&self.runtime_id, &turn.turn_id, TurnStatus::Cancelled);
        }
        result
    }

    async fn respond_permission(
        &self,
        session: &AgentSessionHandle,
        request_id: &str,
        decision: larkline_kernel::domain::PermissionDecision,
        provider_option_id: Option<String>,
    ) -> Result<(), AgentError> {
        self.inner
            .respond_permission(session, request_id, decision, provider_option_id)
            .await
    }

    async fn respond_question(
        &self,
        session: &AgentSessionHandle,
        response: QuestionResponse,
    ) -> Result<(), AgentError> {
        self.inner.respond_question(session, response).await
    }

    async fn decline_interaction(
        &self,
        session: &AgentSessionHandle,
        request_id: &str,
    ) -> Result<(), AgentError> {
        self.inner.decline_interaction(session, request_id).await
    }

    async fn set_config(
        &self,
        session: &AgentSessionHandle,
        request: SetConfigRequest,
    ) -> Result<ConfigSnapshot, AgentError> {
        self.inner.set_config(session, request).await
    }

    fn session_native_id(&self, session: &AgentSessionHandle) -> Option<String> {
        self.inner.session_native_id(session)
    }

    async fn shutdown(&self) -> Result<(), AgentError> {
        if !self.manager.is_runtime_alive(&self.runtime_id) {
            return Ok(());
        }
        self.manager
            .shutdown_runtime(&self.runtime_id)
            .await
            .map(|_| ())
    }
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

    async fn ensure_provider_snapshot(
        &self,
        runtime_id: &RuntimeId,
        kind: AgentKind,
        project: Option<&Path>,
    ) {
        if self.manager.provider_snapshot(runtime_id).is_some() {
            return;
        }
        let context = DriverContext {
            profile_id: self.profile_id.clone(),
            conversation_id: ConversationScopeId::new(format!("diagnostic:{}", kind.binary_name())),
            session_id: SessionId::new("diagnostic-snapshot"),
            workspace_id: Self::workspace_id_for(project),
            cwd: project.map(Path::to_path_buf).unwrap_or_default(),
        };
        if let Err(error) = self
            .manager
            .refresh_provider_snapshot(runtime_id, &context)
            .await
        {
            tracing::warn!(
                runtime = %runtime_id,
                provider = %ProviderId::from_agent_kind(kind),
                error = %error,
                "provider snapshot refresh failed"
            );
        }
    }
}

#[async_trait]
impl AgentRuntime for DriverAgentRuntime {
    fn is_enabled(&self, kind: AgentKind) -> bool {
        self.profile.enabled_agents().contains(&kind)
    }

    fn runtime_health(&self) -> Vec<larkline_kernel::domain::RuntimeHealth> {
        self.manager.health_snapshots()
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
        self.manager
            .provider_capabilities_for(&ProviderId::from_agent_kind(kind))
            .unwrap_or_else(|| larkline_kernel::domain::static_capabilities(kind))
    }

    fn snapshot_cache_age_secs(&self, kind: AgentKind) -> Option<i64> {
        self.manager
            .latest_snapshot_age_secs(&ProviderId::from_agent_kind(kind))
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
        let version = self
            .manager
            .latest_provider_snapshot(&ProviderId::from_agent_kind(kind))
            .and_then(|snapshot| snapshot.descriptor.version);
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
            version,
            transport,
            current_model,
            current_effort,
            config_options,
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
        if kind != AgentKind::Pi {
            return Err(AgentError::unsupported(format!(
                "{} does not expose a bridge-native session operation protocol",
                kind.display_name()
            )));
        }
        let selection = self.resolve_selection(AgentKind::Pi)?;
        let mut config =
            crate::native::pi::PiNativeConfig::default().with_binary(selection.binary.clone());
        if !selection.launch_args.is_empty() {
            config = config.with_args(selection.launch_args.clone());
        }
        crate::native::pi_ops::execute(&config, cwd, native_session_id, model, operation).await
    }

    async fn list_sessions(
        &self,
        kind: AgentKind,
        cwd: &Path,
    ) -> Result<Vec<AgentSessionSummary>, AgentError> {
        if !self.is_enabled(kind) {
            return Err(self.disabled_reason(kind));
        }
        let mut sessions = if kind == AgentKind::Opencode {
            let selection = self.resolve_selection(kind)?;
            crate::native_history::list_opencode_sessions(&selection.binary, cwd).await?
        } else {
            let Some(home) = std::env::var_os("HOME")
                .map(PathBuf::from)
                .or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from))
            else {
                return Ok(Vec::new());
            };
            match kind {
                AgentKind::Claude => crate::native_history::list_claude_sessions(&home, cwd),
                AgentKind::Codex => crate::native_history::list_codex_sessions(&home, cwd),
                AgentKind::Pi => crate::native_history::list_pi_sessions(&home, cwd),
                AgentKind::Omp => crate::native_history::list_omp_sessions(&home, cwd),
                AgentKind::Opencode => unreachable!("handled above"),
            }
        };
        sessions.sort_by(|left, right| right.updated_at.cmp(&left.updated_at));
        Ok(sessions)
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
        if let Some(runtime_id) = self.manager.runtime_id_for_key(&key) {
            if self.manager.is_runtime_alive(&runtime_id) {
                let cached = self.lock().managed.get(&runtime_id).cloned();
                if let Some(driver) = cached {
                    self.ensure_provider_snapshot(&runtime_id, kind, project)
                        .await;
                    return Ok(driver);
                }
                if let Some(inner) = self.manager.driver(&runtime_id) {
                    let managed: Arc<dyn AgentDriver> = Arc::new(ManagedDriver::new(
                        inner,
                        self.manager.clone(),
                        runtime_id.clone(),
                    ));
                    self.lock()
                        .managed
                        .insert(runtime_id.clone(), Arc::clone(&managed));
                    self.ensure_provider_snapshot(&runtime_id, kind, project)
                        .await;
                    return Ok(managed);
                }
            }
            self.lock().managed.remove(&runtime_id);
        }
        let driver = self.registry.build_driver(request)?;
        let runtime_id = self
            .manager
            .register_runtime_with_limits(key, driver, self.limits)?;
        let inner = self.manager.driver(&runtime_id).ok_or_else(|| {
            AgentError::with_kind(
                AgentErrorKind::InvalidState,
                format!("runtime `{runtime_id}` was not retained after registration"),
            )
        })?;
        let managed: Arc<dyn AgentDriver> = Arc::new(ManagedDriver::new(
            inner,
            self.manager.clone(),
            runtime_id.clone(),
        ));
        self.lock()
            .managed
            .insert(runtime_id.clone(), Arc::clone(&managed));
        self.ensure_provider_snapshot(&runtime_id, kind, project)
            .await;
        Ok(managed)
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
        let mut state = self.lock();
        state.session_configs.clear();
        state.managed.clear();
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
