//! Managed [`AgentRuntime`] wrapper.
//!
//! Provider adapters implement raw runtime/driver creation. This module owns
//! runtime lifecycle, session/turn accounting, capability caching and shutdown
//! through [`AgentRuntimeManager`]. Keeping the wrapper in core avoids a
//! dependency from provider adapters to application policy.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;

use super::{AgentRuntimeManager, RuntimeLimits};
use larkline_contract::ports::agent::{
    AgentRuntime, AgentRuntimeSnapshot, AgentSessionSummary, SessionOperation,
    SessionOperationOutcome,
};
use larkline_contract::ports::agent_driver::{
    AgentDriver, AgentEventSink, AgentSessionHandle, ConfigSnapshot, DriverContext,
    ResumeSessionRequest, SendMessageRequest, SetConfigRequest, StartSessionRequest, TurnHandle,
};
use larkline_kernel::config::AgentKind;
use larkline_kernel::domain::agent_event::{AgentEvent, AgentEventEnvelope, ConfigOption};
use larkline_kernel::domain::{
    AgentAvailability, AgentCapabilities, AgentError, AgentErrorKind, ConversationScopeId,
    PermissionDecision, ProviderId, QuestionResponse, RuntimeId, RuntimeKey, SessionId, TurnStatus,
};

#[derive(Debug, Clone, Default)]
struct CachedSessionConfig {
    model: Option<String>,
    effort: Option<String>,
}

#[derive(Default)]
struct ManagedRuntimeState {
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

    fn cleanup_failed_start(&self, session_id: &SessionId) -> Result<(), AgentError> {
        self.manager.end_session(&self.runtime_id, session_id)
    }
}

#[async_trait]
impl AgentDriver for ManagedDriver {
    async fn describe(&self) -> Result<larkline_kernel::domain::ProviderDescriptor, AgentError> {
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
        decision: PermissionDecision,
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

/// Wraps a raw [`AgentRuntime`] with core runtime governance.
pub struct ManagedAgentRuntime {
    inner: Arc<dyn AgentRuntime>,
    manager: AgentRuntimeManager,
    limits: RuntimeLimits,
    state: Mutex<ManagedRuntimeState>,
}

impl ManagedAgentRuntime {
    pub fn new(inner: Arc<dyn AgentRuntime>, manager: AgentRuntimeManager) -> Self {
        Self::with_limits(inner, manager, RuntimeLimits::default())
    }

    pub fn with_limits(
        inner: Arc<dyn AgentRuntime>,
        manager: AgentRuntimeManager,
        limits: RuntimeLimits,
    ) -> Self {
        Self {
            inner,
            manager,
            limits,
            state: Mutex::new(ManagedRuntimeState::default()),
        }
    }

    pub fn manager(&self) -> &AgentRuntimeManager {
        &self.manager
    }

    pub fn runtime_manager(&self) -> &AgentRuntimeManager {
        &self.manager
    }

    pub fn inner(&self) -> &Arc<dyn AgentRuntime> {
        &self.inner
    }

    fn lock(&self) -> MutexGuard<'_, ManagedRuntimeState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn live_driver_count(&self, kind: AgentKind) -> usize {
        let provider_id = ProviderId::from_agent_kind(kind);
        self.manager
            .runtime_infos()
            .into_iter()
            .filter(|info| info.alive && info.key.provider_id == provider_id)
            .count()
    }

    fn diagnostic_context(
        key: &RuntimeKey,
        kind: AgentKind,
        project: Option<&Path>,
    ) -> DriverContext {
        DriverContext {
            profile_id: key.profile_id.clone(),
            conversation_id: ConversationScopeId::new(format!(
                "diagnostic:{}",
                ProviderId::from_agent_kind(kind)
            )),
            session_id: SessionId::new("diagnostic-snapshot"),
            workspace_id: key.workspace_id.clone(),
            cwd: project.map(Path::to_path_buf).unwrap_or_default(),
            display_locale: larkline_i18n::DisplayLocale::default(),
        }
    }

    async fn ensure_provider_snapshot(
        &self,
        runtime_id: &RuntimeId,
        key: &RuntimeKey,
        kind: AgentKind,
        project: Option<&Path>,
    ) {
        if self.manager.provider_snapshot(runtime_id).is_some() {
            return;
        }
        let context = Self::diagnostic_context(key, kind, project);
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

    fn wrap_driver(
        &self,
        runtime_id: RuntimeId,
        raw: Arc<dyn AgentDriver>,
    ) -> Arc<dyn AgentDriver> {
        let mut state = self.lock();
        if let Some(existing) = state.managed.get(&runtime_id) {
            return Arc::clone(existing);
        }
        let managed: Arc<dyn AgentDriver> = Arc::new(ManagedDriver::new(
            raw,
            self.manager.clone(),
            runtime_id.clone(),
        ));
        state.managed.insert(runtime_id, Arc::clone(&managed));
        managed
    }
}

#[async_trait]
impl AgentRuntime for ManagedAgentRuntime {
    fn is_enabled(&self, kind: AgentKind) -> bool {
        self.inner.is_enabled(kind)
    }

    fn runtime_health(&self) -> Vec<larkline_kernel::domain::RuntimeHealth> {
        self.manager.health_snapshots()
    }

    fn driver_runtime_key(
        &self,
        kind: AgentKind,
        project: Option<&Path>,
    ) -> Result<RuntimeKey, AgentError> {
        self.inner.driver_runtime_key(kind, project)
    }

    async fn availability(&self, kind: AgentKind) -> AgentAvailability {
        self.inner.availability(kind).await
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
        self.manager
            .provider_capabilities_for(&ProviderId::from_agent_kind(kind))
            .map(|capabilities| {
                larkline_kernel::domain::capabilities::localize_capabilities(capabilities, locale)
            })
            .unwrap_or_else(|| larkline_kernel::domain::static_capabilities(kind, locale))
    }

    fn snapshot_cache_age_secs(&self, kind: AgentKind) -> Option<i64> {
        self.manager
            .latest_snapshot_age_secs(&ProviderId::from_agent_kind(kind))
    }

    async fn runtime_snapshot(
        &self,
        kind: AgentKind,
        project: Option<&Path>,
        session_id: Option<&str>,
    ) -> AgentRuntimeSnapshot {
        if !self.is_enabled(kind) {
            return AgentRuntimeSnapshot::default();
        }
        let mut snapshot = self.inner.runtime_snapshot(kind, project, session_id).await;
        snapshot.version = self
            .manager
            .latest_provider_snapshot(&ProviderId::from_agent_kind(kind))
            .and_then(|provider| provider.descriptor.version);
        snapshot.runtime_started = (self.live_driver_count(kind) > 0).then_some(true);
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
        snapshot.current_model = current_model;
        snapshot.current_effort = current_effort;
        snapshot.config_options = config_options;
        snapshot
    }

    async fn session_operation(
        &self,
        kind: AgentKind,
        cwd: &Path,
        native_session_id: Option<&str>,
        model: Option<&str>,
        operation: SessionOperation,
    ) -> Result<SessionOperationOutcome, AgentError> {
        self.inner
            .session_operation(kind, cwd, native_session_id, model, operation)
            .await
    }

    async fn list_sessions(
        &self,
        kind: AgentKind,
        cwd: &Path,
    ) -> Result<Vec<AgentSessionSummary>, AgentError> {
        self.inner.list_sessions(kind, cwd).await
    }

    async fn apply_session_config(
        &self,
        kind: AgentKind,
        session_id: &str,
        cwd: &Path,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> Result<(), AgentError> {
        self.inner.driver_runtime_key(kind, Some(cwd))?;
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
        let key = self.inner.driver_runtime_key(kind, project)?;
        if let Some(runtime_id) = self.manager.runtime_id_for_key(&key) {
            if self.manager.is_runtime_alive(&runtime_id) {
                let cached = self.lock().managed.get(&runtime_id).cloned();
                if let Some(cached) = cached {
                    self.ensure_provider_snapshot(&runtime_id, &key, kind, project)
                        .await;
                    return Ok(cached);
                }
                if let Some(raw) = self.manager.driver(&runtime_id) {
                    let managed = self.wrap_driver(runtime_id.clone(), raw);
                    self.ensure_provider_snapshot(&runtime_id, &key, kind, project)
                        .await;
                    return Ok(managed);
                }
            }
            self.lock().managed.remove(&runtime_id);
        }
        let raw = self.inner.driver(kind, project).await?;
        let runtime_id =
            self.manager
                .register_runtime_with_limits(key.clone(), raw, self.limits)?;
        let stored = self.manager.driver(&runtime_id).ok_or_else(|| {
            AgentError::with_kind(
                AgentErrorKind::InvalidState,
                format!("runtime `{runtime_id}` was not retained after registration"),
            )
        })?;
        let managed = self.wrap_driver(runtime_id.clone(), stored);
        self.ensure_provider_snapshot(&runtime_id, &key, kind, project)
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

impl std::fmt::Debug for ManagedAgentRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ManagedAgentRuntime")
            .field("manager", &self.manager)
            .field("limits", &self.limits)
            .finish()
    }
}
