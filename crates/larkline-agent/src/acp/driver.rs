//! Reusable ACP [`AgentDriver`] implementation.
//!
//! `AcpDriver` turns any [`AcpLaunchSpec`] plus the shared [`AcpRuntime`]
//! transport into the provider-neutral driver port. Provider-specific launch
//! arguments/configuration live in the provider modules; this driver only
//! speaks ACP and maps protocol events/interactions into unified domain types.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};

use base64::Engine as _;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::{Mutex as AsyncMutex, oneshot};

use larkline_contract::ports::agent_driver::{
    AgentDriver, AgentEventSink, AgentSessionHandle, ConfigSnapshot, DriverContext,
    DriverRuntimeDetails, ResumeSessionRequest, SendMessageRequest, SetConfigRequest,
    StartSessionRequest, TurnHandle,
};
use larkline_kernel::domain::agent_event::{
    AgentEvent, ConfigOption, ConfigOptionChoice, NativeEventPayload,
};
use larkline_kernel::domain::interaction::{
    PermissionDecision, PermissionKind, PermissionOption, PermissionRequest, QuestionOption,
    QuestionRequest, QuestionResponse, UserQuestion,
};
use larkline_kernel::domain::permission::AccessMode;
use larkline_kernel::domain::{
    AgentCapabilities, AgentError, AgentErrorKind, AgentOption, AgentSessionRecordId,
    AgentTransport, CommandSupport, ContentBlock as UnifiedContentBlock, ImageSource,
    InteractionId, PermissionOptionKind, ProviderCommandInfo, ProviderCommandKind,
    ProviderDescriptor, RunPermissions, SessionId, SessionModeOption, SessionModeSnapshot, TurnId,
};

use crate::acp::event_mapper::{ACP_NATIVE_PROTOCOL, AcpEventMapper};
use crate::acp::protocol::{
    ContentBlock as AcpContentBlock, CreateElicitationRequest, ElicitationAcceptAction,
    ElicitationAction, ElicitationContentValue as SdkElicitationContentValue, ElicitationMode,
    ElicitationScope, ImageContent, InitializeResponse, InitializeResponseExt, NewSessionRequest,
    PermissionOptionKind as SdkPermissionOptionKind, RequestPermissionOutcome,
    RequestPermissionRequest, SelectedPermissionOutcome, TextContent, ToolKind as SdkToolKind,
};
/// Kernel-independent elicitation value authenticated by the ACP form schema.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ElicitationContentValue {
    String(String),
    Integer(i64),
    Number(String),
    Boolean(bool),
    StringArray(Vec<String>),
}
use crate::acp::runtime::{
    AcpLaunchSpec, AcpRuntimeConnector, AcpRuntimeHandle, StdioAcpConnector,
    acp_error_to_agent_error, map_initialize_capabilities,
};
use crate::acp_client::AcpServerRequestHandler;
use crate::event_context::EventContext;

/// Reusable ACP driver backed by the shared transport.
pub struct AcpDriver {
    spec: AcpLaunchSpec,
    connector: Arc<dyn AcpRuntimeConnector>,
    state: Arc<DriverState>,
    runtime: AsyncMutex<Option<RuntimeSlot>>,
}

impl std::fmt::Debug for AcpDriver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AcpDriver")
            .field("provider_id", &self.spec.provider_id)
            .field("binary", &self.spec.binary)
            .field("args", &self.spec.args)
            .finish_non_exhaustive()
    }
}

struct RuntimeSlot {
    runtime: Arc<dyn AcpRuntimeHandle>,
    initialize: InitializeResponse,
}

struct DriverState {
    sessions: StdMutex<SessionRegistry>,
    /// Setup response for native sessions still loaded in the current ACP
    /// process after a local `end_session` (which is per-turn, not close).
    loaded_sessions: StdMutex<HashMap<String, Value>>,
    pending: StdMutex<HashMap<String, PendingInteraction>>,
    version: StdMutex<Option<String>>,
}

#[derive(Default)]
struct SessionRegistry {
    by_logical: HashMap<String, Arc<SessionEntry>>,
    by_native: HashMap<String, Arc<SessionEntry>>,
    by_agent: HashMap<AgentSessionRecordId, Arc<SessionEntry>>,
}

impl SessionRegistry {
    fn get_logical(&self, id: &str) -> Option<Arc<SessionEntry>> {
        self.by_logical.get(id).cloned()
    }

    fn get_native(&self, id: &str) -> Option<Arc<SessionEntry>> {
        self.by_native.get(id).cloned()
    }

    fn validate_new(
        &self,
        logical: &str,
        agent: &AgentSessionRecordId,
        native: Option<&str>,
    ) -> Result<(), AgentError> {
        if self.by_logical.contains_key(logical) {
            return Err(AgentError::with_kind(
                AgentErrorKind::InvalidState,
                format!("session {logical} is already registered with this driver"),
            ));
        }
        if let Some(native) = native
            && self.by_native.contains_key(native)
        {
            return Err(AgentError::with_kind(
                AgentErrorKind::InvalidState,
                format!("native ACP session {native} is already registered"),
            ));
        }
        if self.by_agent.contains_key(agent) {
            return Err(AgentError::with_kind(
                AgentErrorKind::InvalidState,
                format!("agent session record {agent} is already registered"),
            ));
        }
        Ok(())
    }

    fn insert(&mut self, entry: Arc<SessionEntry>) -> Result<(), AgentError> {
        let logical = entry.handle.session_id.as_str().to_string();
        let native = entry.native_session_id.clone();
        let agent = entry.handle.agent_session_id.clone();
        self.validate_new(&logical, &agent, Some(&native))?;
        self.by_native.insert(native, entry.clone());
        self.by_agent.insert(agent, entry.clone());
        self.by_logical.insert(logical, entry);
        Ok(())
    }

    fn remove(&mut self, entry: &SessionEntry) {
        self.by_logical.remove(entry.handle.session_id.as_str());
        self.by_native.remove(&entry.native_session_id);
        self.by_agent.remove(&entry.handle.agent_session_id);
    }
}

struct SessionEntry {
    handle: AgentSessionHandle,
    native_session_id: String,
    context: DriverContext,
    event_sink: Arc<dyn AgentEventSink>,
    mapper: StdMutex<AcpEventMapper>,
    state: StdMutex<SessionState>,
    permissions: RunPermissions,
}

struct SessionState {
    active_turn: Option<TurnId>,
    known_turns: HashSet<TurnId>,
    config_options: Vec<crate::acp::ConfigOption>,
    available_commands: Vec<ProviderCommandInfo>,
    modes: SessionModeSnapshot,
}

struct SessionSetup {
    resumed: bool,
    permissions: RunPermissions,
}

enum PendingInteraction {
    Permission {
        session_id: SessionId,
        agent_session_id: AgentSessionRecordId,
        turn_id: TurnId,
        options: Vec<PermissionOption>,
        sender: oneshot::Sender<PermissionReply>,
    },
    Elicitation {
        session_id: SessionId,
        agent_session_id: AgentSessionRecordId,
        turn_id: TurnId,
        schema: Value,
        sender: oneshot::Sender<ElicitationReply>,
    },
}

struct PermissionReply {
    option_id: Option<String>,
}

enum ElicitationReply {
    Accept(BTreeMap<String, ElicitationContentValue>),
    Decline,
}

struct PendingCleanup {
    state: Arc<DriverState>,
    request_id: String,
}

impl Drop for PendingCleanup {
    fn drop(&mut self) {
        if let Ok(mut pending) = self.state.pending.lock() {
            pending.remove(&self.request_id);
        }
    }
}

impl AcpDriver {
    /// Create a driver using the default stdio ACP connector.
    pub fn new(spec: AcpLaunchSpec) -> Self {
        Self::with_connector(spec, Arc::new(StdioAcpConnector))
    }

    /// Create a driver with an injected runtime connector (tests/embedding).
    pub fn with_connector(spec: AcpLaunchSpec, connector: Arc<dyn AcpRuntimeConnector>) -> Self {
        let state = Arc::new(DriverState {
            sessions: StdMutex::new(SessionRegistry::default()),
            loaded_sessions: StdMutex::new(HashMap::new()),
            pending: StdMutex::new(HashMap::new()),
            version: StdMutex::new(None),
        });
        Self {
            spec,
            connector,
            state,
            runtime: AsyncMutex::new(None),
        }
    }

    pub fn launch_spec(&self) -> &AcpLaunchSpec {
        &self.spec
    }

    async fn ensure_runtime(
        &self,
        cwd_hint: Option<PathBuf>,
    ) -> Result<(Arc<dyn AcpRuntimeHandle>, InitializeResponse), AgentError> {
        let mut guard = self.runtime.lock().await;
        if let Some(slot) = guard.as_ref() {
            return Ok((slot.runtime.clone(), slot.initialize.clone()));
        }
        let handler: Arc<dyn AcpServerRequestHandler> = Arc::new(DriverRequestHandler {
            state: self.state.clone(),
        });
        let runtime = self
            .connector
            .connect(&self.spec, handler, cwd_hint.as_ref())
            .await?;
        let initialize = match runtime.initialize().await {
            Ok(response) => response,
            Err(error) => {
                runtime.close().await;
                return Err(acp_error_to_agent_error(error));
            }
        };
        if let Some(version) = initialize
            .agent_info
            .as_ref()
            .map(|info| info.version.clone())
            && let Ok(mut cached) = self.state.version.lock()
        {
            *cached = Some(version);
        }
        *guard = Some(RuntimeSlot {
            runtime: runtime.clone(),
            initialize: initialize.clone(),
        });
        Ok((runtime, initialize))
    }

    async fn register_session(
        &self,
        context: DriverContext,
        agent_session_id: AgentSessionRecordId,
        native_session_id: String,
        response_value: Value,
        event_sink: Arc<dyn AgentEventSink>,
        setup: SessionSetup,
    ) -> Result<AgentSessionHandle, AgentError> {
        let SessionSetup {
            resumed,
            permissions,
        } = setup;
        let mut mapper = AcpEventMapper::new(
            EventContext::new(
                context.session_id.as_str(),
                agent_session_id.as_str(),
                "",
                self.spec.provider_id.as_str(),
            )
            .with_locale(context.display_locale),
        );
        mapper.bind_native_session_id(native_session_id.clone());
        mapper
            .translator_mut()
            .apply_session_result_config_options(&response_value);
        let config_options = mapper.translator().config_options().to_vec();
        let mut modes = SessionModeSnapshot::default();
        extract_modes_from_value(&response_value, &mut modes);
        let mut available_commands = Vec::new();
        extract_commands_from_value(&response_value, &mut available_commands);
        let handle = AgentSessionHandle {
            session_id: context.session_id.clone(),
            agent_session_id,
            provider_id: self.spec.provider_id,
            transport: AgentTransport::AcpStdio,
            native_session_id: Some(native_session_id.clone()),
        };
        let entry = Arc::new(SessionEntry {
            handle: handle.clone(),
            native_session_id,
            context,
            event_sink,
            mapper: StdMutex::new(mapper),
            state: StdMutex::new(SessionState {
                active_turn: None,
                known_turns: HashSet::new(),
                config_options,
                available_commands,
                modes,
            }),
            permissions,
        });
        {
            let mut registry = lock(&self.state.sessions);
            registry.insert(entry.clone())?;
        }
        let event = if resumed {
            AgentEvent::SessionResumed
        } else {
            AgentEvent::SessionStarted
        };
        let native = Some(NativeEventPayload {
            protocol: ACP_NATIVE_PROTOCOL.to_string(),
            event_type: if resumed {
                "session_resumed".to_string()
            } else {
                "session_started".to_string()
            },
            payload: response_value,
        });
        let envelope = {
            let mut mapper = lock(&entry.mapper);
            mapper.emit(event, native)
        };
        if let Err(error) = entry.event_sink.publish(envelope).await {
            let mut registry = lock(&self.state.sessions);
            registry.remove(&entry);
            return Err(error);
        }
        Ok(handle)
    }

    fn unregister_session(&self, entry: &SessionEntry) {
        lock(&self.state.sessions).remove(entry);
    }

    fn unregister_by_handle(&self, handle: &AgentSessionHandle) {
        let mut registry = lock(&self.state.sessions);
        if let Some(entry) = registry.get_logical(handle.session_id.as_str()) {
            registry.remove(&entry);
        }
    }

    fn resolve_session(
        &self,
        handle: &AgentSessionHandle,
    ) -> Result<Arc<SessionEntry>, AgentError> {
        let entry = {
            let registry = lock(&self.state.sessions);
            registry.get_logical(handle.session_id.as_str())
        }
        .ok_or_else(|| {
            AgentError::with_kind(
                AgentErrorKind::InvalidState,
                format!("unknown ACP session {}", handle.session_id),
            )
        })?;
        if entry.handle.agent_session_id != handle.agent_session_id
            || entry.handle.provider_id != handle.provider_id
        {
            return Err(AgentError::with_kind(
                AgentErrorKind::InvalidState,
                format!(
                    "session handle {} does not match the registered ACP session",
                    handle.session_id
                ),
            ));
        }
        Ok(entry)
    }

    async fn apply_permissions_mode(
        &self,
        runtime: &Arc<dyn AcpRuntimeHandle>,
        entry: &Arc<SessionEntry>,
    ) -> Result<(), AgentError> {
        if entry.permissions.effective_access() != AccessMode::ReadOnly {
            return Ok(());
        }
        let plan_mode = {
            let state = lock(&entry.state);
            state
                .modes
                .find_mode(&["plan", "read-only", "readonly"])
                .map(|mode| mode.id.clone())
        };
        let Some(mode) = plan_mode else {
            tracing::warn!(
                provider = %self.spec.provider_id,
                "read-only permission requested but ACP provider advertises no plan/read-only mode; enforcing via permission request guard only"
            );
            return Ok(());
        };
        runtime
            .set_mode(entry.native_session_id.clone(), mode.clone())
            .await
            .map_err(acp_error_to_agent_error)?;
        {
            let mut state = lock(&entry.state);
            state.modes.current = Some(mode.clone());
        }
        let mut mapper = lock(&entry.mapper);
        mapper.translator_mut().set_current_mode(mode);
        Ok(())
    }

    fn runtime_details_for_scope(
        &self,
        cwd: Option<&Path>,
        native_session_id: Option<&str>,
    ) -> DriverRuntimeDetails {
        let entry = {
            let registry = lock(&self.state.sessions);
            match (native_session_id, cwd) {
                (Some(native), _) => registry.get_native(native),
                (None, Some(cwd)) => registry
                    .by_logical
                    .values()
                    .find(|entry| entry.context.cwd == cwd)
                    .cloned(),
                (None, None) => {
                    let mut sessions = registry.by_logical.values();
                    match (sessions.next(), sessions.next()) {
                        (Some(entry), None) => Some(entry.clone()),
                        _ => None,
                    }
                }
            }
        };
        let Some(entry) = entry else {
            return DriverRuntimeDetails::default();
        };
        let state = lock(&entry.state);
        DriverRuntimeDetails {
            available_commands: state.available_commands.clone(),
            modes: state.modes.clone(),
            config_options: state
                .config_options
                .iter()
                .map(unified_config_option)
                .collect(),
        }
    }

    async fn apply_config(
        &self,
        runtime: &Arc<dyn AcpRuntimeHandle>,
        entry: &Arc<SessionEntry>,
        request: SetConfigRequest,
    ) -> Result<ConfigSnapshot, AgentError> {
        if request.model == Some(None) {
            return Err(AgentError::unsupported(
                "ACP session/config options cannot reset the model to an implicit default",
            ));
        }
        if request.effort == Some(None) {
            return Err(AgentError::unsupported(
                "ACP session/config options cannot reset effort to an implicit default",
            ));
        }

        let mut assignments: Vec<(String, String)> = Vec::new();
        if let Some(Some(model)) = &request.model {
            assignments.push((resolve_config_id(entry, ConfigTarget::Model), model.clone()));
        }
        if let Some(Some(effort)) = &request.effort {
            assignments.push((
                resolve_config_id(entry, ConfigTarget::Effort),
                effort.clone(),
            ));
        }
        for (key, value) in &request.options {
            assignments.push((key.clone(), value.clone()));
        }

        for (config_id, value) in assignments {
            let response = runtime
                .set_config_option(entry.native_session_id.clone(), config_id.clone(), value)
                .await
                .map_err(acp_error_to_agent_error)?;
            let response_value = serde_json::to_value(&response).unwrap_or(Value::Null);
            let updated = parse_config_options(&response_value);
            if !updated.is_empty() {
                {
                    let mut state = lock(&entry.state);
                    state.config_options = updated;
                }
                {
                    let mut mapper = lock(&entry.mapper);
                    mapper
                        .translator_mut()
                        .set_config_options_from_value(&response_value);
                }
            }
        }
        let options = {
            let state = lock(&entry.state);
            state
                .config_options
                .iter()
                .map(unified_config_option)
                .collect()
        };
        Ok(ConfigSnapshot { options })
    }
}

#[async_trait]
impl AgentDriver for AcpDriver {
    async fn describe(&self) -> Result<ProviderDescriptor, AgentError> {
        let version = lock(&self.state.version).clone();
        Ok(ProviderDescriptor {
            id: self.spec.provider_id,
            display_name: self.spec.display_name.clone(),
            version,
            transport: AgentTransport::AcpStdio,
            binary: self.spec.binary.clone(),
        })
    }

    async fn capabilities(&self, context: &DriverContext) -> Result<AgentCapabilities, AgentError> {
        let (_runtime, initialize) = self.ensure_runtime(Some(context.cwd.clone())).await?;
        let mut capabilities = map_initialize_capabilities(
            self.spec.provider_id,
            &self.spec.capability_baseline,
            &self.spec.binary,
            &initialize,
            &self.spec.capability_overrides,
            larkline_i18n::Localizer::from(context.display_locale),
        );
        let session = {
            let registry = lock(&self.state.sessions);
            registry
                .by_logical
                .values()
                .find(|entry| {
                    entry.context.cwd == context.cwd
                        && entry.context.conversation_id == context.conversation_id
                })
                .cloned()
        };
        if let Some(entry) = session {
            let state = lock(&entry.state);
            apply_session_capabilities(
                &mut capabilities,
                &state,
                larkline_i18n::Localizer::from(context.display_locale),
            );
        }
        Ok(capabilities)
    }

    async fn start_session(
        &self,
        request: StartSessionRequest,
    ) -> Result<AgentSessionHandle, AgentError> {
        lock(&self.state.sessions).validate_new(
            request.context.session_id.as_str(),
            &request.agent_session_id,
            None,
        )?;
        let (runtime, _initialize) = self.ensure_runtime(Some(request.cwd.clone())).await?;
        let response = runtime
            .new_session(NewSessionRequest::new(request.cwd.clone()))
            .await
            .map_err(acp_error_to_agent_error)?;
        let native_session_id = response.session_id.0.to_string();
        let response_value = serde_json::to_value(&response).unwrap_or(Value::Null);
        let cached_response = response_value.clone();
        let handle = self
            .register_session(
                request.context,
                request.agent_session_id,
                native_session_id.clone(),
                response_value,
                request.event_sink,
                SessionSetup {
                    resumed: false,
                    permissions: request.permissions,
                },
            )
            .await?;
        let entry = match self.resolve_session(&handle) {
            Ok(entry) => entry,
            Err(error) => {
                self.unregister_by_handle(&handle);
                return Err(error);
            }
        };
        let config = SetConfigRequest {
            model: request.model.map(Some),
            effort: request.effort.map(Some),
            options: BTreeMap::new(),
        };
        if (config.model.is_some() || config.effort.is_some())
            && let Err(error) = self.apply_config(&runtime, &entry, config).await
        {
            self.unregister_session(&entry);
            return Err(error);
        }
        if let Err(error) = self.apply_permissions_mode(&runtime, &entry).await {
            self.unregister_session(&entry);
            return Err(error);
        }
        lock(&self.state.loaded_sessions).insert(native_session_id, cached_response);
        Ok(handle)
    }

    async fn resume_session(
        &self,
        request: ResumeSessionRequest,
    ) -> Result<AgentSessionHandle, AgentError> {
        let native_session_id = request.native_session_id.clone();
        lock(&self.state.sessions).validate_new(
            request.context.session_id.as_str(),
            &request.agent_session_id,
            Some(&native_session_id),
        )?;
        let (runtime, initialize) = self.ensure_runtime(Some(request.cwd.clone())).await?;
        let already_loaded = lock(&self.state.loaded_sessions)
            .get(&native_session_id)
            .cloned();
        let response_value = if let Some(cached) = already_loaded {
            // The per-turn end_session removed only local bookkeeping. The
            // ACP process still has this session loaded, and providers such as
            // Copilot reject a second session/resume for a loaded session.
            cached
        } else if initialize.supports_resume() {
            match runtime
                .resume_session(native_session_id.clone(), request.cwd.clone())
                .await
            {
                Ok(response) => serde_json::to_value(&response).unwrap_or(Value::Null),
                Err(resume_error) if initialize.supports_load_session() => {
                    runtime
                        .load_session(native_session_id.clone(), request.cwd.clone())
                        .await
                        .map(|response| serde_json::to_value(&response).unwrap_or(Value::Null))
                        .map_err(|load_error| {
                            AgentError::with_kind(
                                load_error_kind(&load_error),
                                format!(
                                    "session/resume failed ({resume_error}); session/load fallback failed ({load_error})"
                                ),
                            )
                        })?
                }
                Err(error) => return Err(acp_error_to_agent_error(error)),
            }
        } else if initialize.supports_load_session() {
            runtime
                .load_session(native_session_id.clone(), request.cwd.clone())
                .await
                .map(|response| serde_json::to_value(&response).unwrap_or(Value::Null))
                .map_err(acp_error_to_agent_error)?
        } else {
            return Err(AgentError::unsupported(
                "ACP agent does not advertise session/resume or session/load",
            ));
        };
        let cached_response = response_value.clone();
        let handle = self
            .register_session(
                request.context,
                request.agent_session_id,
                native_session_id.clone(),
                response_value,
                request.event_sink,
                SessionSetup {
                    resumed: true,
                    permissions: request.permissions,
                },
            )
            .await?;
        let entry = match self.resolve_session(&handle) {
            Ok(entry) => entry,
            Err(error) => {
                self.unregister_by_handle(&handle);
                return Err(error);
            }
        };
        let config = SetConfigRequest {
            model: request.model.map(Some),
            effort: request.effort.map(Some),
            options: BTreeMap::new(),
        };
        if (config.model.is_some() || config.effort.is_some())
            && let Err(error) = self.apply_config(&runtime, &entry, config).await
        {
            self.unregister_session(&entry);
            return Err(error);
        }
        if let Err(error) = self.apply_permissions_mode(&runtime, &entry).await {
            self.unregister_session(&entry);
            return Err(error);
        }
        lock(&self.state.loaded_sessions).insert(native_session_id, cached_response);
        Ok(handle)
    }

    async fn end_session(&self, session: &AgentSessionHandle) -> Result<(), AgentError> {
        let entry = {
            let registry = lock(&self.state.sessions);
            registry.get_logical(session.session_id.as_str())
        };
        let Some(entry) = entry else {
            return Ok(());
        };
        if entry.handle.agent_session_id != session.agent_session_id
            || entry.handle.provider_id != session.provider_id
        {
            return Err(AgentError::with_kind(
                AgentErrorKind::InvalidState,
                format!(
                    "session handle {} does not match the registered ACP session",
                    session.session_id
                ),
            ));
        }
        let active_turn = lock(&entry.state).active_turn.clone();
        let runtime = self
            .runtime
            .lock()
            .await
            .as_ref()
            .map(|slot| Arc::clone(&slot.runtime));
        if active_turn.is_some()
            && let Some(runtime) = runtime.as_ref()
        {
            let _ = runtime.cancel_session(entry.native_session_id.clone());
        }
        // `end_session` runs after every turn. ACP `session/close` is a
        // permanent close, so it is reserved for explicit `/clear`/`/delete`
        // operations rather than turn teardown.
        self.unregister_session(&entry);
        {
            let mut pending = lock(&self.state.pending);
            pending.retain(|_, interaction| match interaction {
                PendingInteraction::Permission { session_id, .. }
                | PendingInteraction::Elicitation { session_id, .. } => {
                    session_id != &entry.handle.session_id
                }
            });
        }
        let envelope = {
            let mut mapper = lock(&entry.mapper);
            mapper.emit(AgentEvent::SessionEnded, None)
        };
        let _ = entry.event_sink.publish(envelope).await;
        Ok(())
    }

    async fn send_message(
        &self,
        session: &AgentSessionHandle,
        request: SendMessageRequest,
    ) -> Result<TurnHandle, AgentError> {
        let entry = self.resolve_session(session)?;
        let prompt = map_prompt_blocks(request.content)?;
        let (runtime, _initialize) = self.ensure_runtime(Some(entry.context.cwd.clone())).await?;
        let turn = TurnHandle {
            turn_id: request.turn_id.clone(),
            session_id: entry.handle.session_id.clone(),
            agent_session_id: entry.handle.agent_session_id.clone(),
        };
        {
            let mut state = lock(&entry.state);
            if let Some(active) = &state.active_turn {
                return Err(AgentError::with_kind(
                    AgentErrorKind::InvalidState,
                    format!(
                        "ACP session {} already has active turn {active}",
                        entry.handle.session_id
                    ),
                ));
            }
            state.known_turns.insert(request.turn_id.clone());
            state.active_turn = Some(request.turn_id.clone());
        }
        {
            let mut mapper = lock(&entry.mapper);
            mapper.translator_mut().begin_turn();
            mapper.set_turn_id(request.turn_id.clone());
        }
        let started_envelope = {
            let mut mapper = lock(&entry.mapper);
            mapper.emit(AgentEvent::TurnStarted, None)
        };
        if let Err(error) = entry.event_sink.publish(started_envelope).await {
            clear_active_turn(&entry, &request.turn_id);
            return Err(error);
        }

        let runtime_clone = runtime.clone();
        let entry_clone = entry.clone();
        let native_session_id = entry.native_session_id.clone();
        let turn_id = request.turn_id.clone();
        let message_id = request.message_id.clone();
        let _ = message_id;
        tokio::spawn(async move {
            run_prompt_turn(
                runtime_clone,
                entry_clone,
                native_session_id,
                turn_id,
                prompt,
            )
            .await;
        });
        Ok(turn)
    }

    async fn cancel_turn(
        &self,
        session: &AgentSessionHandle,
        turn: &TurnHandle,
    ) -> Result<(), AgentError> {
        if turn.session_id != session.session_id
            || turn.agent_session_id != session.agent_session_id
        {
            return Err(AgentError::with_kind(
                AgentErrorKind::InvalidState,
                "turn handle does not belong to the supplied ACP session",
            ));
        }
        let entry = self.resolve_session(session)?;
        let is_active = {
            let state = lock(&entry.state);
            if !state.known_turns.contains(&turn.turn_id) {
                return Err(AgentError::with_kind(
                    AgentErrorKind::InvalidState,
                    format!(
                        "unknown turn {} for ACP session {}",
                        turn.turn_id, session.session_id
                    ),
                ));
            }
            state.active_turn.as_ref() == Some(&turn.turn_id)
        };
        if !is_active {
            return Err(AgentError::with_kind(
                AgentErrorKind::InvalidState,
                format!(
                    "turn {} is not active for ACP session {}",
                    turn.turn_id, session.session_id
                ),
            ));
        }
        let (runtime, _) = self.ensure_runtime(Some(entry.context.cwd.clone())).await?;
        runtime
            .cancel_session(entry.native_session_id.clone())
            .map_err(acp_error_to_agent_error)
    }

    async fn respond_permission(
        &self,
        session: &AgentSessionHandle,
        request_id: &str,
        decision: PermissionDecision,
        provider_option_id: Option<String>,
    ) -> Result<(), AgentError> {
        let entry = self.resolve_session(session)?;
        let (sender, option_id) = {
            let mut pending = lock(&self.state.pending);
            let Some(interaction) = pending.get(request_id) else {
                return Err(AgentError::with_kind(
                    AgentErrorKind::InvalidState,
                    format!("unknown pending permission request {request_id}"),
                ));
            };
            let PendingInteraction::Permission {
                session_id,
                agent_session_id,
                turn_id,
                options,
                ..
            } = interaction
            else {
                return Err(AgentError::with_kind(
                    AgentErrorKind::InvalidState,
                    format!("interaction {request_id} is not a permission request"),
                ));
            };
            if *session_id != entry.handle.session_id
                || *agent_session_id != entry.handle.agent_session_id
            {
                return Err(AgentError::with_kind(
                    AgentErrorKind::InvalidState,
                    format!("permission request {request_id} belongs to another session"),
                ));
            }
            let active_turn = lock(&entry.state).active_turn.clone();
            if active_turn.as_ref() != Some(turn_id) {
                return Err(AgentError::with_kind(
                    AgentErrorKind::InvalidState,
                    format!("permission request {request_id} belongs to an inactive turn"),
                ));
            }
            if let Some(requested) = provider_option_id.as_deref()
                && !options.iter().any(|option| {
                    option.id == requested
                        || option.provider_option_id.as_deref() == Some(requested)
                })
            {
                return Err(AgentError::with_kind(
                    AgentErrorKind::InvalidState,
                    format!(
                        "permission option `{requested}` is not offered by request {request_id}"
                    ),
                ));
            }
            let option_id = provider_option_id
                .or_else(|| decision.default_option_id(options))
                .or_else(|| fallback_option_id(options, &decision));
            let interaction = pending.remove(request_id).expect("checked above");
            let PendingInteraction::Permission { sender, .. } = interaction else {
                unreachable!("matched permission above");
            };
            (sender, option_id)
        };
        sender.send(PermissionReply { option_id }).map_err(|_| {
            AgentError::with_kind(
                AgentErrorKind::InvalidState,
                format!("permission request {request_id} is no longer waiting"),
            )
        })
    }

    async fn respond_question(
        &self,
        session: &AgentSessionHandle,
        response: QuestionResponse,
    ) -> Result<(), AgentError> {
        let entry = self.resolve_session(session)?;
        let request_id = response.id.as_str().to_string();
        let mut pending = lock(&self.state.pending);
        let Some(interaction) = pending.get(&request_id) else {
            return Err(AgentError::with_kind(
                AgentErrorKind::InvalidState,
                format!("unknown pending question request {request_id}"),
            ));
        };
        let PendingInteraction::Elicitation {
            session_id,
            agent_session_id,
            turn_id,
            schema,
            ..
        } = interaction
        else {
            return Err(AgentError::with_kind(
                AgentErrorKind::InvalidState,
                format!("interaction {request_id} is not a question request"),
            ));
        };
        if *session_id != entry.handle.session_id
            || *agent_session_id != entry.handle.agent_session_id
        {
            return Err(AgentError::with_kind(
                AgentErrorKind::InvalidState,
                format!("question request {request_id} belongs to another session"),
            ));
        }
        let active_turn = lock(&entry.state).active_turn.clone();
        if active_turn.as_ref() != Some(turn_id) {
            return Err(AgentError::with_kind(
                AgentErrorKind::InvalidState,
                format!("question request {request_id} belongs to an inactive turn"),
            ));
        }
        let content = answers_to_elicitation_content(schema, &response.answers);
        let interaction = pending.remove(&request_id).expect("checked above");
        drop(pending);
        let PendingInteraction::Elicitation { sender, .. } = interaction else {
            unreachable!("matched elicitation above");
        };
        sender.send(ElicitationReply::Accept(content)).map_err(|_| {
            AgentError::with_kind(
                AgentErrorKind::InvalidState,
                format!("question request {request_id} is no longer waiting"),
            )
        })
    }

    async fn decline_interaction(
        &self,
        session: &AgentSessionHandle,
        request_id: &str,
    ) -> Result<(), AgentError> {
        let entry = self.resolve_session(session)?;
        let interaction = {
            let mut pending = lock(&self.state.pending);
            let Some(interaction) = pending.get(request_id) else {
                return Err(AgentError::with_kind(
                    AgentErrorKind::InvalidState,
                    format!("unknown pending ACP interaction {request_id}"),
                ));
            };
            let (session_id, agent_session_id, turn_id) = match interaction {
                PendingInteraction::Permission {
                    session_id,
                    agent_session_id,
                    turn_id,
                    ..
                }
                | PendingInteraction::Elicitation {
                    session_id,
                    agent_session_id,
                    turn_id,
                    ..
                } => (session_id, agent_session_id, turn_id),
            };
            if *session_id != entry.handle.session_id
                || *agent_session_id != entry.handle.agent_session_id
            {
                return Err(AgentError::with_kind(
                    AgentErrorKind::InvalidState,
                    format!("interaction {request_id} belongs to another session"),
                ));
            }
            let active_turn = lock(&entry.state).active_turn.clone();
            if active_turn.as_ref() != Some(turn_id) {
                return Err(AgentError::with_kind(
                    AgentErrorKind::InvalidState,
                    format!("interaction {request_id} belongs to an inactive turn"),
                ));
            }
            pending.remove(request_id).expect("checked above")
        };
        match interaction {
            PendingInteraction::Permission { sender, .. } => sender
                .send(PermissionReply { option_id: None })
                .map_err(|_| {
                    AgentError::with_kind(
                        AgentErrorKind::InvalidState,
                        format!("permission request {request_id} is no longer waiting"),
                    )
                }),
            PendingInteraction::Elicitation { sender, .. } => {
                sender.send(ElicitationReply::Decline).map_err(|_| {
                    AgentError::with_kind(
                        AgentErrorKind::InvalidState,
                        format!("question request {request_id} is no longer waiting"),
                    )
                })
            }
        }
    }

    async fn set_config(
        &self,
        session: &AgentSessionHandle,
        request: SetConfigRequest,
    ) -> Result<ConfigSnapshot, AgentError> {
        let entry = self.resolve_session(session)?;
        let (runtime, _) = self.ensure_runtime(Some(entry.context.cwd.clone())).await?;
        self.apply_config(&runtime, &entry, request).await
    }

    async fn runtime_details(&self) -> DriverRuntimeDetails {
        self.runtime_details_for_scope(None, None)
    }

    async fn runtime_details_for(
        &self,
        cwd: Option<&Path>,
        native_session_id: Option<&str>,
    ) -> DriverRuntimeDetails {
        self.runtime_details_for_scope(cwd, native_session_id)
    }

    async fn set_config_by_native(
        &self,
        native_session_id: &str,
        request: SetConfigRequest,
    ) -> Result<ConfigSnapshot, AgentError> {
        let entry = {
            let registry = lock(&self.state.sessions);
            registry.get_native(native_session_id)
        };
        let Some(entry) = entry else {
            return Err(AgentError::with_kind(
                AgentErrorKind::InvalidState,
                format!("unknown native ACP session {native_session_id}"),
            ));
        };
        let (runtime, _) = self.ensure_runtime(Some(entry.context.cwd.clone())).await?;
        self.apply_config(&runtime, &entry, request).await
    }

    async fn shutdown(&self) -> Result<(), AgentError> {
        let slot = {
            let mut guard = self.runtime.lock().await;
            guard.take()
        };
        if let Some(slot) = slot {
            slot.runtime.close().await;
        }
        {
            let mut pending = lock(&self.state.pending);
            pending.clear();
        }
        lock(&self.state.loaded_sessions).clear();
        let sessions: Vec<Arc<SessionEntry>> = {
            let mut registry = lock(&self.state.sessions);
            let entries = registry.by_logical.values().cloned().collect();
            registry.by_logical.clear();
            registry.by_native.clear();
            registry.by_agent.clear();
            entries
        };
        for entry in sessions {
            let envelope = {
                let mut mapper = lock(&entry.mapper);
                mapper.emit(AgentEvent::SessionEnded, None)
            };
            let _ = entry.event_sink.publish(envelope).await;
        }
        Ok(())
    }
}

async fn run_prompt_turn(
    runtime: Arc<dyn AcpRuntimeHandle>,
    entry: Arc<SessionEntry>,
    native_session_id: String,
    turn_id: TurnId,
    prompt: Vec<AcpContentBlock>,
) {
    let mut updates = runtime.subscribe_session_updates();
    let prompt_future = runtime.prompt(native_session_id, prompt);
    tokio::pin!(prompt_future);
    let mut updates_open = true;
    let result = loop {
        tokio::select! {
            update = updates.recv(), if updates_open => {
                match update {
                    Some(raw) => process_update(&entry, raw).await,
                    None => updates_open = false,
                }
            }
            result = &mut prompt_future => break result,
        }
    };
    // A prompt response can become ready in the same tick as queued
    // session/update notifications; drain them before emitting the terminal
    // event so no streamed content is lost.
    while let Ok(raw) = updates.try_recv() {
        process_update(&entry, raw).await;
    }

    let envelopes = {
        let mut mapper = lock(&entry.mapper);
        match result {
            Ok(value) => mapper.map_prompt_result(&value),
            Err(error) => mapper.map_prompt_error(&json!({
                "message": error.to_string(),
                "kind": format!("{error:?}"),
            })),
        }
    };
    clear_active_turn(&entry, &turn_id);
    publish_all(&entry.event_sink, envelopes).await;
}

async fn process_update(entry: &Arc<SessionEntry>, raw: Value) {
    let envelopes = {
        let mut mapper = lock(&entry.mapper);
        let events = mapper.translate_notification(&raw);
        let config = mapper.translator().config_options().to_vec();
        let commands = mapper.translator().available_commands().to_vec();
        let current_mode = mapper.translator().current_mode_id().map(str::to_string);
        let commands_update = raw
            .get("params")
            .and_then(|params| params.get("update"))
            .and_then(|update| update.get("sessionUpdate"))
            .or_else(|| {
                raw.get("update")
                    .and_then(|update| update.get("sessionUpdate"))
            })
            .or_else(|| raw.get("sessionUpdate"))
            .and_then(Value::as_str)
            == Some("available_commands_update");
        let mut parsed_commands = Vec::new();
        if commands_update || !commands.is_empty() {
            extract_commands_from_value(
                &json!({ "availableCommands": commands }),
                &mut parsed_commands,
            );
        }
        {
            let mut state = lock(&entry.state);
            state.config_options = config;
            if commands_update || !parsed_commands.is_empty() {
                state.available_commands = parsed_commands;
            }
            if let Some(mode) = current_mode {
                state.modes.current = Some(mode);
            }
        }
        events
    };
    publish_all(&entry.event_sink, envelopes).await;
}

async fn publish_all(
    sink: &Arc<dyn AgentEventSink>,
    envelopes: Vec<larkline_kernel::domain::AgentEventEnvelope>,
) {
    for envelope in envelopes {
        if let Err(error) = sink.publish(envelope).await {
            tracing::warn!(error = %error, "failed to publish ACP event to sink");
        }
    }
}

fn clear_active_turn(entry: &SessionEntry, turn_id: &TurnId) {
    let mut state = lock(&entry.state);
    if state.active_turn.as_ref() == Some(turn_id) {
        state.active_turn = None;
    }
}

fn lock<T>(mutex: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn load_error_kind(error: &crate::acp_client::AcpError) -> AgentErrorKind {
    match error {
        crate::acp_client::AcpError::Timeout { .. } => AgentErrorKind::RequestTimeout,
        crate::acp_client::AcpError::ProcessExited(_) => AgentErrorKind::ProcessExited,
        crate::acp_client::AcpError::Unsupported(_) => AgentErrorKind::Unsupported,
        crate::acp_client::AcpError::Protocol(_) => AgentErrorKind::Protocol,
        _ => AgentErrorKind::Unknown,
    }
}

fn map_prompt_blocks(blocks: Vec<UnifiedContentBlock>) -> Result<Vec<AcpContentBlock>, AgentError> {
    blocks
        .into_iter()
        .map(|block| match block {
            UnifiedContentBlock::Text { text } => Ok(AcpContentBlock::Text(TextContent::new(text))),
            UnifiedContentBlock::Image {
                source: ImageSource::Base64 { media_type, data },
                ..
            } => Ok(AcpContentBlock::Image(ImageContent::new(data, media_type))),
            UnifiedContentBlock::Image {
                source: ImageSource::File { path, media_type },
                ..
            } => {
                let bytes = std::fs::read(&path).map_err(|error| {
                    AgentError::with_kind(
                        AgentErrorKind::InvalidState,
                        format!("failed to read image attachment {path}: {error}"),
                    )
                })?;
                let media_type =
                    media_type.unwrap_or_else(|| infer_image_media_type(Path::new(&path)));
                let data = base64::engine::general_purpose::STANDARD.encode(bytes);
                Ok(AcpContentBlock::Image(ImageContent::new(data, media_type)))
            }
            UnifiedContentBlock::Image {
                source: ImageSource::Url { url },
                ..
            } => Ok(AcpContentBlock::ResourceLink(
                crate::acp::protocol::ResourceLink::new(url.clone(), url),
            )),
            UnifiedContentBlock::Resource { uri, mime_type } => {
                let mut link = crate::acp::protocol::ResourceLink::new(uri.clone(), uri);
                if let Some(mime_type) = mime_type {
                    link = link.mime_type(mime_type);
                }
                Ok(AcpContentBlock::ResourceLink(link))
            }
            UnifiedContentBlock::File {
                name,
                path,
                mime_type,
            } => {
                let uri = path.unwrap_or_else(|| name.clone());
                let mut link = crate::acp::protocol::ResourceLink::new(name, uri);
                if let Some(mime_type) = mime_type {
                    link = link.mime_type(mime_type);
                }
                Ok(AcpContentBlock::ResourceLink(link))
            }
            UnifiedContentBlock::Json { value } => Ok(AcpContentBlock::Text(TextContent::new(
                serde_json::to_string(&value).unwrap_or_default(),
            ))),
        })
        .collect()
}

fn infer_image_media_type(path: &Path) -> String {
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    match extension.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "tif" | "tiff" => "image/tiff",
        "avif" => "image/avif",
        "heic" => "image/heic",
        "heif" => "image/heif",
        "svg" => "image/svg+xml",
        _ => "application/octet-stream",
    }
    .to_string()
}

fn extract_modes_from_value(value: &Value, modes: &mut SessionModeSnapshot) {
    let raw = value.get("modes").unwrap_or(value);
    if let Some(current) = raw
        .get("currentModeId")
        .or_else(|| raw.get("current_mode_id"))
        .and_then(Value::as_str)
    {
        modes.current = Some(current.to_string());
    }
    if let Some(items) = raw
        .get("availableModes")
        .or_else(|| raw.get("available_modes"))
        .and_then(Value::as_array)
    {
        let mut available: Vec<SessionModeOption> = items
            .iter()
            .filter_map(|item| {
                let id = item.get("id").and_then(Value::as_str)?.to_string();
                let name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or(id.as_str())
                    .to_string();
                let description = item
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                Some(SessionModeOption {
                    id,
                    name,
                    description,
                })
            })
            .collect();
        if !available.is_empty() {
            modes.available = std::mem::take(&mut available);
        }
    }
}

fn extract_commands_from_value(value: &Value, commands: &mut Vec<ProviderCommandInfo>) {
    let obj = value
        .get("params")
        .and_then(|params| params.get("update"))
        .or_else(|| value.get("update"))
        .unwrap_or(value);
    let Some(items) = obj
        .get("availableCommands")
        .or_else(|| obj.get("available_commands"))
        .and_then(Value::as_array)
    else {
        return;
    };
    let parsed: Vec<ProviderCommandInfo> = items
        .iter()
        .filter_map(|item| {
            let name = item.get("name").and_then(Value::as_str)?.to_string();
            let description = item
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let input_hint = item
                .get("input")
                .and_then(|input| {
                    input
                        .get("hint")
                        .and_then(Value::as_str)
                        .or_else(|| input.as_str())
                })
                .map(str::to_string);
            let kind_value = item
                .get("_meta")
                .and_then(|meta| meta.get("kind"))
                .or_else(|| item.get("kind"))
                .and_then(Value::as_str);
            let kind = if kind_value.is_some_and(|kind| kind.eq_ignore_ascii_case("skill")) {
                ProviderCommandKind::Skill
            } else {
                ProviderCommandKind::Command
            };
            Some(ProviderCommandInfo {
                name,
                description,
                input_hint,
                kind,
            })
        })
        .collect();
    if !parsed.is_empty() || items.is_empty() {
        *commands = parsed;
    }
}

fn apply_session_capabilities(
    capabilities: &mut AgentCapabilities,
    state: &SessionState,
    locale: larkline_i18n::Localizer,
) {
    if !state.modes.available.is_empty() {
        capabilities.mode_selection = true;
        capabilities.commands.plan_mode = CommandSupport::Provider;
        capabilities.commands.permission_modes = CommandSupport::Provider;
    }
    for option in &state.config_options {
        let id = option.id.to_ascii_lowercase();
        let category = option
            .category
            .as_deref()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let is_model = id == "model" || category == "model";
        let is_effort = id == "effort"
            || id == "thought_level"
            || matches!(
                category.as_str(),
                "thought_level" | "reasoning_effort" | "effort"
            );
        if !is_model && !is_effort {
            continue;
        }
        if option.options.is_empty() {
            continue;
        }
        let mut options = vec![larkline_kernel::domain::default_option(locale)];
        options.extend(option.options.iter().map(|choice| AgentOption {
            id: Some(choice.value.clone()),
            label: if choice.name.is_empty() {
                choice.value.clone()
            } else {
                choice.name.clone()
            },
            is_default: option.current_string() == Some(choice.value.as_str()),
        }));
        if is_model {
            capabilities.models = options;
            capabilities.model_selection = true;
        } else {
            capabilities.efforts = options;
            capabilities.effort_selection = true;
        }
    }
    let has_command = |name: &str| {
        state
            .available_commands
            .iter()
            .any(|command| command.name.eq_ignore_ascii_case(name))
    };
    if has_command("compact") {
        capabilities.commands.compact = CommandSupport::Passthrough;
    }
    if has_command("undo") {
        capabilities.commands.undo = CommandSupport::Passthrough;
    }
    if has_command("redo") {
        capabilities.commands.redo = CommandSupport::Passthrough;
    }
    if has_command("rewind") {
        capabilities.commands.rewind = CommandSupport::Passthrough;
    }
    if state
        .available_commands
        .iter()
        .any(|command| command.kind == ProviderCommandKind::Skill)
    {
        capabilities.commands.skills_inspect = CommandSupport::Passthrough;
    }
    if !state.available_commands.is_empty() {
        capabilities.commands.native_commands = CommandSupport::Passthrough;
    }
}

fn parse_config_options(value: &Value) -> Vec<crate::acp::ConfigOption> {
    value
        .get("configOptions")
        .or_else(|| value.get("config_options"))
        .cloned()
        .and_then(|options| serde_json::from_value::<Vec<crate::acp::ConfigOption>>(options).ok())
        .unwrap_or_default()
}

fn unified_config_option(option: &crate::acp::ConfigOption) -> ConfigOption {
    ConfigOption {
        id: option.id.clone(),
        name: option.name.clone(),
        current: option.current_string().map(str::to_string),
        choices: option
            .options
            .iter()
            .map(|choice| ConfigOptionChoice {
                id: choice.value.clone(),
                name: choice.name.clone(),
                description: choice.description.clone(),
            })
            .collect(),
    }
}

#[derive(Clone, Copy)]
enum ConfigTarget {
    Model,
    Effort,
}

fn resolve_config_id(entry: &SessionEntry, target: ConfigTarget) -> String {
    let state = lock(&entry.state);
    if let Some(option) = state
        .config_options
        .iter()
        .find(|option| config_option_matches(option, target))
    {
        return option.id.clone();
    }
    match target {
        ConfigTarget::Model => "model".to_string(),
        ConfigTarget::Effort => "effort".to_string(),
    }
}

fn config_option_matches(option: &crate::acp::ConfigOption, target: ConfigTarget) -> bool {
    let id = option.id.to_ascii_lowercase();
    let category = option
        .category
        .as_deref()
        .unwrap_or_default()
        .to_ascii_lowercase();
    match target {
        ConfigTarget::Model => id == "model" || category == "model",
        ConfigTarget::Effort => {
            id == "effort"
                || id == "thought_level"
                || matches!(
                    category.as_str(),
                    "thought_level" | "reasoning_effort" | "effort"
                )
        }
    }
}

fn fallback_option_id(
    options: &[PermissionOption],
    decision: &PermissionDecision,
) -> Option<String> {
    let kinds: &[PermissionOptionKind] = match decision {
        PermissionDecision::AllowOnce => &[PermissionOptionKind::AllowOnce],
        PermissionDecision::AllowAlways => &[
            PermissionOptionKind::AllowAlways,
            PermissionOptionKind::AllowOnce,
        ],
        PermissionDecision::DenyOnce => &[PermissionOptionKind::RejectOnce],
        PermissionDecision::DenyAlways => &[
            PermissionOptionKind::RejectAlways,
            PermissionOptionKind::RejectOnce,
        ],
        PermissionDecision::ProviderOption { option_id } => {
            return Some(option_id.clone());
        }
    };
    for kind in kinds {
        if let Some(option) = options.iter().find(|option| option.kind == *kind) {
            return Some(
                option
                    .provider_option_id
                    .clone()
                    .unwrap_or_else(|| option.id.clone()),
            );
        }
    }
    None
}

fn map_permission_kind(kind: Option<SdkToolKind>) -> PermissionKind {
    match kind {
        Some(SdkToolKind::Read) => PermissionKind::FileRead,
        Some(SdkToolKind::Edit | SdkToolKind::Delete | SdkToolKind::Move) => {
            PermissionKind::FileWrite
        }
        Some(SdkToolKind::Execute) => PermissionKind::Command,
        Some(SdkToolKind::Fetch) => PermissionKind::Network,
        Some(_) => PermissionKind::Tool,
        None => PermissionKind::Tool,
    }
}

fn map_permission_option_kind(kind: SdkPermissionOptionKind) -> PermissionOptionKind {
    match kind {
        SdkPermissionOptionKind::AllowOnce => PermissionOptionKind::AllowOnce,
        SdkPermissionOptionKind::AllowAlways => PermissionOptionKind::AllowAlways,
        SdkPermissionOptionKind::RejectOnce => PermissionOptionKind::RejectOnce,
        SdkPermissionOptionKind::RejectAlways => PermissionOptionKind::RejectAlways,
        _ => PermissionOptionKind::Other,
    }
}

fn conflict_permission_choice(
    options: &[crate::acp::protocol::PermissionOption],
    allowed: bool,
) -> Option<RequestPermissionOutcome> {
    let preferred: &[SdkPermissionOptionKind] = if allowed {
        &[
            SdkPermissionOptionKind::AllowOnce,
            SdkPermissionOptionKind::AllowAlways,
        ]
    } else {
        &[
            SdkPermissionOptionKind::RejectOnce,
            SdkPermissionOptionKind::RejectAlways,
        ]
    };
    for kind in preferred {
        if let Some(option) = options.iter().find(|option| option.kind == *kind) {
            return Some(RequestPermissionOutcome::Selected(
                SelectedPermissionOutcome::new(option.option_id.0.to_string()),
            ));
        }
    }
    if allowed {
        None
    } else {
        Some(RequestPermissionOutcome::Cancelled)
    }
}

fn canonical_target_path(path: &Path) -> Option<PathBuf> {
    if let Ok(path) = path.canonicalize() {
        return Some(path);
    }
    let parent = path.parent()?.canonicalize().ok()?;
    let name = path.file_name()?;
    Some(parent.join(name))
}

fn automatic_permission_outcome(
    entry: &SessionEntry,
    request: &RequestPermissionRequest,
) -> Option<RequestPermissionOutcome> {
    let access = entry.permissions.effective_access();
    let kind = map_permission_kind(request.tool_call.fields.kind);
    match access {
        AccessMode::Full => None,
        AccessMode::ReadOnly => match kind {
            PermissionKind::FileRead => conflict_permission_choice(&request.options, true),
            _ => conflict_permission_choice(&request.options, false),
        },
        AccessMode::Workspace => match kind {
            PermissionKind::FileRead => conflict_permission_choice(&request.options, true),
            PermissionKind::FileWrite => {
                let canonical_cwd = entry
                    .context
                    .cwd
                    .canonicalize()
                    .unwrap_or_else(|_| entry.context.cwd.clone());
                let locations = request
                    .tool_call
                    .fields
                    .locations
                    .as_ref()
                    .filter(|locations| !locations.is_empty())?;
                let location_ok = locations.iter().all(|location| {
                    canonical_target_path(&location.path)
                        .is_some_and(|path| path.starts_with(&canonical_cwd))
                });
                if location_ok {
                    conflict_permission_choice(&request.options, true)
                } else {
                    conflict_permission_choice(&request.options, false)
                }
            }
            _ => None,
        },
    }
}

fn unified_permission_request(
    request: RequestPermissionRequest,
    entry: &SessionEntry,
    turn_id: TurnId,
    request_id: String,
) -> PermissionRequest {
    let tool = &request.tool_call;
    let raw_input = tool.fields.raw_input.clone().unwrap_or(Value::Null);
    let title = tool
        .fields
        .title
        .clone()
        .or_else(|| tool.fields.name.clone())
        .filter(|title| !title.trim().is_empty())
        .unwrap_or_else(|| "Tool permission".to_string());
    let resource = tool
        .fields
        .locations
        .as_ref()
        .and_then(|locations| locations.first())
        .map(|location| location.path.display().to_string());
    let command = raw_input
        .get("command")
        .or_else(|| raw_input.get("cmd"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let options = request
        .options
        .iter()
        .map(|option| {
            let id = option.option_id.0.to_string();
            PermissionOption {
                id: id.clone(),
                label: option.name.clone(),
                kind: map_permission_option_kind(option.kind),
                provider_option_id: Some(id),
                description: None,
            }
        })
        .collect();
    PermissionRequest {
        id: InteractionId::new(request_id),
        session_id: entry.handle.session_id.clone(),
        agent_session_id: entry.handle.agent_session_id.clone(),
        turn_id,
        provider_id: entry.handle.provider_id,
        kind: map_permission_kind(tool.fields.kind),
        title,
        description: None,
        resource,
        command,
        options,
        expires_at: None,
    }
}

fn questions_from_schema(schema: &Value, message: &str) -> Vec<UserQuestion> {
    let mut questions = Vec::new();
    if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
        for (key, prop) in properties {
            let title = prop
                .get("title")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
                .map(str::to_string);
            let question = prop
                .get("description")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
                .map(str::to_string)
                .or_else(|| title.clone())
                .unwrap_or_else(|| key.clone());
            let mut options = Vec::new();
            if let Some(values) = prop.get("enum").and_then(Value::as_array) {
                for value in values {
                    let label = match value {
                        Value::String(text) => text.clone(),
                        other => other.to_string(),
                    };
                    options.push(QuestionOption {
                        label,
                        description: None,
                    });
                }
            }
            if let Some(items) = prop.get("oneOf").and_then(Value::as_array) {
                for item in items {
                    let value = item.get("const").or_else(|| {
                        item.get("enum")
                            .and_then(Value::as_array)
                            .and_then(|v| v.first())
                    });
                    let Some(value) = value else { continue };
                    let label = item
                        .get("title")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .or_else(|| value.as_str().map(str::to_string))
                        .unwrap_or_else(|| value.to_string());
                    options.push(QuestionOption {
                        label,
                        description: item
                            .get("description")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                    });
                }
            }
            let multi_select = prop
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|kind| kind == "array");
            questions.push(UserQuestion {
                id: key.clone(),
                header: title,
                question,
                options,
                multi_select,
                is_other: false,
                is_secret: false,
            });
        }
    }
    if questions.is_empty() {
        questions.push(UserQuestion {
            id: "response".to_string(),
            header: None,
            question: if message.trim().is_empty() {
                "Input required".to_string()
            } else {
                message.to_string()
            },
            options: Vec::new(),
            multi_select: false,
            is_other: true,
            is_secret: false,
        });
    }
    questions
}

fn answers_to_elicitation_content(
    schema: &Value,
    answers: &[larkline_kernel::domain::interaction::QuestionAnswer],
) -> BTreeMap<String, ElicitationContentValue> {
    let mut content = BTreeMap::new();
    for answer in answers {
        let prop = schema
            .get("properties")
            .and_then(Value::as_object)
            .and_then(|properties| properties.get(&answer.question_id));
        let first = answer.answers.first().cloned().unwrap_or_default();
        let value = match prop
            .and_then(|prop| prop.get("type"))
            .and_then(Value::as_str)
        {
            Some("array") => ElicitationContentValue::StringArray(answer.answers.clone()),
            Some("boolean") => {
                ElicitationContentValue::Boolean(first.parse::<bool>().unwrap_or(false))
            }
            Some("integer") => {
                ElicitationContentValue::Integer(first.parse::<i64>().unwrap_or_default())
            }
            Some("number") => ElicitationContentValue::Number(
                first.parse::<f64>().unwrap_or_default().to_string(),
            ),
            _ => ElicitationContentValue::String(first),
        };
        content.insert(answer.question_id.clone(), value);
    }
    content
}

struct DriverRequestHandler {
    state: Arc<DriverState>,
}

impl DriverRequestHandler {
    // Interaction ids are persisted in the durable store, which outlives any
    // single driver instance (and process). A per-driver counter would restart
    // at 1 after a reconnect and collide with historical rows.
    fn next_request_id(prefix: &str) -> String {
        format!("acp-{prefix}-{}", uuid::Uuid::new_v4())
    }
}

#[async_trait]
impl AcpServerRequestHandler for DriverRequestHandler {
    async fn request_permission(
        &self,
        request: RequestPermissionRequest,
    ) -> RequestPermissionOutcome {
        let native_session_id = request.session_id.0.to_string();
        let entry = {
            let registry = lock(&self.state.sessions);
            registry.get_native(&native_session_id)
        };
        let Some(entry) = entry else {
            return RequestPermissionOutcome::Cancelled;
        };
        let Some(turn_id) = lock(&entry.state).active_turn.clone() else {
            return RequestPermissionOutcome::Cancelled;
        };
        if let Some(outcome) = automatic_permission_outcome(&entry, &request) {
            return outcome;
        }
        let request_id = Self::next_request_id("perm");
        let request_value = serde_json::to_value(&request).unwrap_or(Value::Null);
        let unified =
            unified_permission_request(request, &entry, turn_id.clone(), request_id.clone());
        let options = unified.options.clone();
        let (sender, receiver) = oneshot::channel();
        {
            let mut pending = lock(&self.state.pending);
            pending.insert(
                request_id.clone(),
                PendingInteraction::Permission {
                    session_id: entry.handle.session_id.clone(),
                    agent_session_id: entry.handle.agent_session_id.clone(),
                    turn_id,
                    options,
                    sender,
                },
            );
        }
        let _cleanup = PendingCleanup {
            state: self.state.clone(),
            request_id: request_id.clone(),
        };
        let envelope = {
            let mut mapper = lock(&entry.mapper);
            mapper.emit(
                AgentEvent::PermissionRequested { request: unified },
                Some(NativeEventPayload {
                    protocol: ACP_NATIVE_PROTOCOL.to_string(),
                    event_type: "request_permission".to_string(),
                    payload: request_value,
                }),
            )
        };
        if let Err(error) = entry.event_sink.publish(envelope).await {
            tracing::warn!(error = %error, "failed to publish ACP permission request");
            return RequestPermissionOutcome::Cancelled;
        }
        match receiver.await {
            Ok(PermissionReply {
                option_id: Some(option_id),
            }) => RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(option_id)),
            _ => RequestPermissionOutcome::Cancelled,
        }
    }

    async fn create_elicitation(&self, request: CreateElicitationRequest) -> ElicitationAction {
        self.create_elicitation_with_raw_schema(request, None).await
    }

    async fn create_elicitation_with_raw_schema(
        &self,
        request: CreateElicitationRequest,
        raw_requested_schema: Option<Value>,
    ) -> ElicitationAction {
        let message = request.message.clone();
        let (session_id, schema) = match &request.mode {
            ElicitationMode::Form(form) => {
                let session_id = match &form.scope {
                    ElicitationScope::Session(scope) => scope.session_id.0.to_string(),
                    _ => return ElicitationAction::Cancel,
                };
                let schema = raw_requested_schema
                    .or_else(|| serde_json::to_value(&form.requested_schema).ok())
                    .unwrap_or(Value::Null);
                (session_id, schema)
            }
            _ => return ElicitationAction::Cancel,
        };
        let entry = {
            let registry = lock(&self.state.sessions);
            registry.get_native(&session_id)
        };
        let Some(entry) = entry else {
            return ElicitationAction::Cancel;
        };
        let Some(turn_id) = lock(&entry.state).active_turn.clone() else {
            return ElicitationAction::Cancel;
        };
        let request_id = Self::next_request_id("question");
        let questions = questions_from_schema(&schema, &message);
        let unified = QuestionRequest {
            id: InteractionId::new(request_id.clone()),
            session_id: entry.handle.session_id.clone(),
            agent_session_id: entry.handle.agent_session_id.clone(),
            turn_id: turn_id.clone(),
            provider_id: entry.handle.provider_id,
            title: if message.trim().is_empty() {
                "Input required".to_string()
            } else {
                message.clone()
            },
            questions,
            expires_at: None,
        };
        let (sender, receiver) = oneshot::channel();
        {
            let mut pending = lock(&self.state.pending);
            pending.insert(
                request_id.clone(),
                PendingInteraction::Elicitation {
                    session_id: entry.handle.session_id.clone(),
                    agent_session_id: entry.handle.agent_session_id.clone(),
                    turn_id,
                    schema,
                    sender,
                },
            );
        }
        let _cleanup = PendingCleanup {
            state: self.state.clone(),
            request_id: request_id.clone(),
        };
        let envelope = {
            let mut mapper = lock(&entry.mapper);
            mapper.emit(
                AgentEvent::QuestionRequested { request: unified },
                Some(NativeEventPayload {
                    protocol: ACP_NATIVE_PROTOCOL.to_string(),
                    event_type: "elicitation_create".to_string(),
                    payload: json!({ "message": message }),
                }),
            )
        };
        if let Err(error) = entry.event_sink.publish(envelope).await {
            tracing::warn!(error = %error, "failed to publish ACP elicitation request");
            return ElicitationAction::Cancel;
        }
        match receiver.await {
            Ok(ElicitationReply::Accept(content)) => sdk_elicitation_accept(content),
            Ok(ElicitationReply::Decline) | Err(_) => ElicitationAction::Cancel,
        }
    }
}

fn sdk_elicitation_accept(content: BTreeMap<String, ElicitationContentValue>) -> ElicitationAction {
    let content = content
        .into_iter()
        .map(|(key, value)| {
            let value = match value {
                ElicitationContentValue::String(text) => SdkElicitationContentValue::String(text),
                ElicitationContentValue::Integer(number) => {
                    SdkElicitationContentValue::Integer(number)
                }
                ElicitationContentValue::Number(text) => {
                    SdkElicitationContentValue::Number(text.parse().unwrap_or(0.0))
                }
                ElicitationContentValue::Boolean(flag) => SdkElicitationContentValue::Boolean(flag),
                ElicitationContentValue::StringArray(items) => {
                    SdkElicitationContentValue::StringArray(items)
                }
            };
            (key, value)
        })
        .collect::<BTreeMap<_, _>>();
    ElicitationAction::Accept(ElicitationAcceptAction::new().content(content))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    use tokio::sync::{Notify, mpsc};

    use larkline_contract::ports::agent_driver::{AgentEventSink, DriverContext};
    use larkline_kernel::domain::AgentEventEnvelope;
    use larkline_kernel::domain::{ConversationScopeId, ProfileId, SessionId, WorkspaceId};

    use crate::acp::protocol::InitializeResponse;
    use crate::acp::runtime::{AcpLaunchSpec, AcpRuntimeConnector};
    use crate::acp_client::{AcpError, AcpServerRequestHandler};

    #[test]
    fn interaction_request_ids_are_uuid_unique_across_handlers() {
        let first = DriverRequestHandler::next_request_id("perm");
        let second = DriverRequestHandler::next_request_id("perm");
        let question = DriverRequestHandler::next_request_id("question");
        assert_ne!(first, second);
        assert_ne!(first, question);
        for (id, prefix) in [
            (&first, "acp-perm-"),
            (&second, "acp-perm-"),
            (&question, "acp-question-"),
        ] {
            let suffix = id
                .strip_prefix(prefix)
                .unwrap_or_else(|| panic!("unexpected request id: {id}"));
            uuid::Uuid::parse_str(suffix).expect("request id suffix is a UUID");
        }
    }

    #[derive(Default)]
    struct RecordingSink {
        events: StdMutex<Vec<AgentEventEnvelope>>,
        notify: Notify,
    }

    impl RecordingSink {
        fn events(&self) -> Vec<AgentEventEnvelope> {
            lock(&self.events).clone()
        }

        async fn wait_for(
            &self,
            predicate: impl Fn(&AgentEventEnvelope) -> bool,
        ) -> AgentEventEnvelope {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            loop {
                if let Some(found) = self.events().into_iter().find(|event| predicate(event)) {
                    return found;
                }
                if tokio::time::Instant::now() >= deadline {
                    panic!("timed out waiting for event; saw {:?}", self.events());
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
    }

    #[async_trait]
    impl AgentEventSink for RecordingSink {
        async fn publish(&self, event: AgentEventEnvelope) -> Result<(), AgentError> {
            let _ = event.event_id;
            lock(&self.events).push(event);
            self.notify.notify_waiters();
            Ok(())
        }
    }

    struct FakeRuntime {
        init: InitializeResponse,
        updates: StdMutex<Vec<mpsc::UnboundedSender<Value>>>,
        scripted_updates: StdMutex<Vec<Value>>,
        prompts: StdMutex<Vec<(String, Vec<AcpContentBlock>)>>,
        prompt_result: Value,
        cancel_calls: StdMutex<Vec<String>>,
        config_sets: StdMutex<Vec<(String, String, String)>>,
        config_error: StdMutex<Option<AcpError>>,
        config_response: Value,
        prompt_delay_ms: StdMutex<u64>,
        closed: StdMutex<bool>,
        mode_calls: StdMutex<Vec<(String, String)>>,
        close_calls: StdMutex<Vec<String>>,
        resume_calls: StdMutex<Vec<String>>,
    }

    impl FakeRuntime {
        fn new() -> Self {
            let init: InitializeResponse = serde_json::from_value(json!({
                "protocolVersion": 1,
                "agentCapabilities": {
                    "loadSession": false,
                    "promptCapabilities": { "image": true, "embeddedContext": true },
                    "sessionCapabilities": { "resume": {}, "close": {} }
                },
                "authMethods": [],
                "agentInfo": { "name": "Pi Fake", "version": "0.1.0" }
            }))
            .expect("init response");
            Self {
                init,
                updates: StdMutex::new(Vec::new()),
                scripted_updates: StdMutex::new(Vec::new()),
                prompts: StdMutex::new(Vec::new()),
                prompt_result: json!({ "stopReason": "end_turn" }),
                cancel_calls: StdMutex::new(Vec::new()),
                config_sets: StdMutex::new(Vec::new()),
                config_error: StdMutex::new(None),
                config_response: json!({
                    "configOptions": [{
                        "id": "model",
                        "name": "Model",
                        "type": "select",
                        "currentValue": "m2",
                        "options": [
                            { "value": "m1", "name": "Model 1" },
                            { "value": "m2", "name": "Model 2" }
                        ]
                    }]
                }),
                prompt_delay_ms: StdMutex::new(20),
                closed: StdMutex::new(false),
                mode_calls: StdMutex::new(Vec::new()),
                close_calls: StdMutex::new(Vec::new()),
                resume_calls: StdMutex::new(Vec::new()),
            }
        }

        fn push_update(&self, update: Value) {
            let mut senders = lock(&self.updates);
            senders.retain(|sender| sender.send(update.clone()).is_ok());
        }
    }

    #[async_trait]
    impl AcpRuntimeHandle for FakeRuntime {
        async fn initialize(&self) -> Result<InitializeResponse, AcpError> {
            Ok(self.init.clone())
        }

        async fn new_session(
            &self,
            _request: NewSessionRequest,
        ) -> Result<crate::acp::protocol::NewSessionResponse, AcpError> {
            Ok(serde_json::from_value(json!({
                "sessionId": "native-session-1",
                "modes": {
                    "currentModeId": "build",
                    "availableModes": [
                        { "id": "build", "name": "Build" },
                        { "id": "plan", "name": "Plan" },
                        { "id": "review", "name": "Review" }
                    ]
                },
                "configOptions": [{
                    "id": "model",
                    "name": "Model",
                    "type": "select",
                    "currentValue": "m1",
                    "options": [
                        { "value": "m1", "name": "Model 1" },
                        { "value": "m2", "name": "Model 2" }
                    ]
                }]
            }))
            .expect("new session"))
        }

        async fn resume_session(
            &self,
            session_id: String,
            _cwd: PathBuf,
        ) -> Result<crate::acp::protocol::ResumeSessionResponse, AcpError> {
            lock(&self.resume_calls).push(session_id);
            Ok(Default::default())
        }

        async fn load_session(
            &self,
            _session_id: String,
            _cwd: PathBuf,
        ) -> Result<crate::acp::protocol::LoadSessionResponse, AcpError> {
            Err(AcpError::Unsupported("load not used".into()))
        }

        async fn prompt(
            &self,
            session_id: String,
            content: Vec<AcpContentBlock>,
        ) -> Result<Value, AcpError> {
            lock(&self.prompts).push((session_id, content));
            let scripted: Vec<Value> = std::mem::take(&mut *lock(&self.scripted_updates));
            for update in scripted {
                self.push_update(update);
            }
            let delay = *lock(&self.prompt_delay_ms);
            tokio::time::sleep(Duration::from_millis(delay)).await;
            Ok(self.prompt_result.clone())
        }

        fn cancel_session(&self, session_id: String) -> Result<(), AcpError> {
            lock(&self.cancel_calls).push(session_id);
            Ok(())
        }

        async fn set_config_option(
            &self,
            session_id: String,
            config_id: String,
            value: String,
        ) -> Result<crate::acp::protocol::SetSessionConfigOptionResponse, AcpError> {
            lock(&self.config_sets).push((session_id, config_id, value));
            if let Some(error) = lock(&self.config_error).clone() {
                return Err(error);
            }
            Ok(serde_json::from_value(self.config_response.clone()).expect("config response"))
        }

        async fn set_mode(
            &self,
            session_id: String,
            mode_id: String,
        ) -> Result<crate::acp::protocol::SetSessionModeResponse, AcpError> {
            lock(&self.mode_calls).push((session_id, mode_id));
            Ok(Default::default())
        }

        async fn close_session(
            &self,
            session_id: String,
        ) -> Result<crate::acp::protocol::CloseSessionResponse, AcpError> {
            lock(&self.close_calls).push(session_id);
            Ok(Default::default())
        }

        fn subscribe_session_updates(&self) -> mpsc::UnboundedReceiver<Value> {
            let (tx, rx) = mpsc::unbounded_channel();
            lock(&self.updates).push(tx);
            rx
        }

        async fn close(&self) {
            *lock(&self.closed) = true;
        }
    }

    struct FakeConnector {
        runtime: Arc<FakeRuntime>,
        handler: StdMutex<Option<Arc<dyn AcpServerRequestHandler>>>,
    }

    #[async_trait]
    impl AcpRuntimeConnector for FakeConnector {
        async fn connect(
            &self,
            _spec: &AcpLaunchSpec,
            handler: Arc<dyn AcpServerRequestHandler>,
            _cwd_hint: Option<&PathBuf>,
        ) -> Result<Arc<dyn AcpRuntimeHandle>, AgentError> {
            *lock(&self.handler) = Some(handler);
            Ok(self.runtime.clone() as Arc<dyn AcpRuntimeHandle>)
        }
    }

    fn test_spec() -> AcpLaunchSpec {
        AcpLaunchSpec::new("pi", "/fake/pi")
            .display_name("Pi Coding Agent")
            .args(["acp"])
    }

    fn context() -> DriverContext {
        DriverContext {
            profile_id: ProfileId::new("profile-1"),
            conversation_id: ConversationScopeId::new("conv-1"),
            session_id: SessionId::new("session-1"),
            workspace_id: WorkspaceId::new("ws-1"),
            cwd: PathBuf::from("/tmp/workspace"),
            display_locale: larkline_i18n::DisplayLocale::default(),
        }
    }

    fn driver_with_fake() -> (AcpDriver, Arc<FakeRuntime>, Arc<FakeConnector>) {
        let runtime = Arc::new(FakeRuntime::new());
        let connector = Arc::new(FakeConnector {
            runtime: runtime.clone(),
            handler: StdMutex::new(None),
        });
        let driver = AcpDriver::with_connector(test_spec(), connector.clone());
        (driver, runtime, connector)
    }

    async fn start(driver: &AcpDriver, sink: Arc<RecordingSink>) -> AgentSessionHandle {
        driver
            .start_session(StartSessionRequest {
                context: context(),
                agent_session_id: AgentSessionRecordId::new(uuid::Uuid::new_v4().to_string()),
                cwd: PathBuf::from("/tmp/workspace"),
                model: None,
                effort: None,
                permissions: Default::default(),
                event_sink: sink,
            })
            .await
            .expect("start session")
    }

    #[tokio::test]
    async fn describes_provider_and_negotiated_capabilities() {
        let (driver, runtime, _) = driver_with_fake();
        let descriptor = driver.describe().await.expect("describe");
        assert_eq!(descriptor.id.as_str(), "pi");
        assert_eq!(descriptor.display_name, "Pi Coding Agent");
        assert_eq!(descriptor.transport, AgentTransport::AcpStdio);
        assert_eq!(descriptor.binary, PathBuf::from("/fake/pi"));

        let sink = Arc::new(RecordingSink::default());
        let caps = driver.capabilities(&context()).await.expect("capabilities");
        assert_eq!(caps.agent, larkline_kernel::config::ProviderId::new("pi"));
        assert!(caps.streaming);
        assert!(caps.tool_updates);
        assert!(caps.permission_requests);
        assert!(caps.image_input);
        assert!(caps.file_attachments);
        assert!(caps.session_resume);
        assert!(!caps.user_questions);
        let descriptor = driver.describe().await.expect("describe after handshake");
        assert_eq!(descriptor.version.as_deref(), Some("0.1.0"));
        let _ = runtime;
        let _ = sink;
    }

    #[tokio::test]
    async fn starts_session_streams_updates_and_emits_terminal_event() {
        let (driver, runtime, _) = driver_with_fake();
        let sink = Arc::new(RecordingSink::default());
        let handle = start(&driver, sink.clone()).await;
        assert_eq!(handle.provider_id.as_str(), "pi");
        assert_eq!(
            handle.native_session_id.as_deref(),
            Some("native-session-1")
        );

        lock(&runtime.scripted_updates).push(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "native-session-1",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "hello pi" }
                }
            }
        }));

        let turn = driver
            .send_message(
                &handle,
                SendMessageRequest {
                    turn_id: TurnId::new("turn-1"),
                    message_id: Some("msg-1".into()),
                    idempotency_key: "idem-1".into(),
                    content: vec![UnifiedContentBlock::text("hi")],
                },
            )
            .await
            .expect("send message");

        let text = sink
            .wait_for(|event| matches!(event.event, AgentEvent::TextDelta { .. }))
            .await;
        match text.event {
            AgentEvent::TextDelta { text, .. } => assert_eq!(text, "hello pi"),
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(
            text.native.as_ref().map(|native| native.protocol.as_str()),
            Some("acp")
        );
        let completed = sink
            .wait_for(|event| matches!(event.event, AgentEvent::TurnCompleted))
            .await;
        assert_eq!(completed.turn_id.as_ref(), Some(&turn.turn_id));
        assert!(
            sink.events()
                .iter()
                .any(|event| matches!(event.event, AgentEvent::TurnStarted))
        );
        // Terminal event clears the active turn so a later turn can start.
        let second = driver
            .send_message(
                &handle,
                SendMessageRequest {
                    turn_id: TurnId::new("turn-2"),
                    message_id: None,
                    idempotency_key: "idem-2".into(),
                    content: vec![UnifiedContentBlock::text("again")],
                },
            )
            .await
            .expect("second turn");
        assert_eq!(second.turn_id, TurnId::new("turn-2"));
        let second_completed = sink
            .wait_for(|event| {
                matches!(event.event, AgentEvent::TurnCompleted)
                    && event.turn_id.as_ref() == Some(&second.turn_id)
            })
            .await;
        assert_eq!(second_completed.turn_id.as_ref(), Some(&second.turn_id));
    }

    #[tokio::test]
    async fn validates_turn_ownership_and_cancel_sends_session_cancel() {
        let (driver, runtime, _) = driver_with_fake();
        *lock(&runtime.prompt_delay_ms) = 2_000;
        let sink = Arc::new(RecordingSink::default());
        let handle = start(&driver, sink).await;

        let bad_turn = TurnHandle {
            turn_id: TurnId::new("turn-x"),
            session_id: SessionId::new("other-session"),
            agent_session_id: handle.agent_session_id.clone(),
        };
        let error = driver
            .cancel_turn(&handle, &bad_turn)
            .await
            .expect_err("foreign turn rejected");
        assert_eq!(error.kind, Some(AgentErrorKind::InvalidState));

        // Fake prompt completes after 20ms; send then immediately cancel.
        let turn = driver
            .send_message(
                &handle,
                SendMessageRequest {
                    turn_id: TurnId::new("turn-cancel"),
                    message_id: None,
                    idempotency_key: "idem-cancel".into(),
                    content: vec![UnifiedContentBlock::text("cancel me")],
                },
            )
            .await
            .expect("send");
        let unknown_turn = TurnHandle {
            turn_id: TurnId::new("turn-unknown"),
            session_id: handle.session_id.clone(),
            agent_session_id: handle.agent_session_id.clone(),
        };
        let error = driver
            .cancel_turn(&handle, &unknown_turn)
            .await
            .expect_err("unknown turn rejected");
        assert_eq!(error.kind, Some(AgentErrorKind::InvalidState));
        let _ = driver.cancel_turn(&handle, &turn).await;
        assert!(
            lock(&runtime.cancel_calls)
                .iter()
                .any(|session| session == "native-session-1")
        );
    }

    #[tokio::test]
    async fn set_config_routes_model_and_options_through_session_config() {
        let (driver, runtime, _) = driver_with_fake();
        let sink = Arc::new(RecordingSink::default());
        let handle = start(&driver, sink).await;

        let snapshot = driver
            .set_config(
                &handle,
                SetConfigRequest {
                    model: Some(Some("m2".into())),
                    effort: None,
                    options: BTreeMap::from([("mode".to_string(), "plan".to_string())]),
                },
            )
            .await
            .expect("set config");
        let calls = lock(&runtime.config_sets).clone();
        assert_eq!(
            calls,
            vec![
                (
                    "native-session-1".to_string(),
                    "model".to_string(),
                    "m2".to_string()
                ),
                (
                    "native-session-1".to_string(),
                    "mode".to_string(),
                    "plan".to_string()
                )
            ]
        );
        assert_eq!(snapshot.options[0].id, "model");
        assert_eq!(snapshot.options[0].current.as_deref(), Some("m2"));

        let error = driver
            .set_config(
                &handle,
                SetConfigRequest {
                    model: Some(None),
                    effort: None,
                    options: BTreeMap::new(),
                },
            )
            .await
            .expect_err("reset unsupported");
        assert_eq!(error.kind, Some(AgentErrorKind::Unsupported));
    }

    #[tokio::test]
    async fn routes_permission_request_to_sink_and_responds_with_option() {
        let (driver, runtime, connector) = driver_with_fake();
        *lock(&runtime.prompt_delay_ms) = 2_000;
        let sink = Arc::new(RecordingSink::default());
        let handle = start(&driver, sink.clone()).await;
        let handler = lock(&connector.handler).clone().expect("handler captured");
        let _ = runtime;
        let turn = driver
            .send_message(
                &handle,
                SendMessageRequest {
                    turn_id: TurnId::new("turn-perm"),
                    message_id: None,
                    idempotency_key: "idem-perm".into(),
                    content: vec![UnifiedContentBlock::text("run")],
                },
            )
            .await
            .expect("send");

        let request: RequestPermissionRequest = serde_json::from_value(json!({
            "sessionId": "native-session-1",
            "toolCall": {
                "toolCallId": "call-1",
                "title": "Run command",
                "kind": "execute",
                "rawInput": { "command": "ls" }
            },
            "options": [
                { "optionId": "allow", "name": "Allow", "kind": "allow_once" },
                { "optionId": "deny", "name": "Deny", "kind": "reject_once" }
            ]
        }))
        .expect("permission request");
        let handler_task = tokio::spawn(async move { handler.request_permission(request).await });
        let permission_event = sink
            .wait_for(|event| matches!(event.event, AgentEvent::PermissionRequested { .. }))
            .await;
        let request_id = match &permission_event.event {
            AgentEvent::PermissionRequested { request } => request.id.as_str().to_string(),
            _ => unreachable!(),
        };
        driver
            .respond_permission(&handle, &request_id, PermissionDecision::AllowOnce, None)
            .await
            .expect("respond permission");
        let outcome = handler_task.await.expect("handler task");
        match outcome {
            RequestPermissionOutcome::Selected(selected) => {
                assert_eq!(selected.option_id.0.to_string(), "allow")
            }
            other => panic!("unexpected outcome {other:?}"),
        }
        // Wrong session can't answer the same id.
        let error = driver
            .respond_permission(&handle, &request_id, PermissionDecision::AllowOnce, None)
            .await
            .expect_err("already answered");
        assert_eq!(error.kind, Some(AgentErrorKind::InvalidState));
        let _ = turn;
    }

    struct FailingSink;

    #[async_trait]
    impl AgentEventSink for FailingSink {
        async fn publish(&self, _event: AgentEventEnvelope) -> Result<(), AgentError> {
            Err(AgentError::new("test sink unavailable"))
        }
    }

    #[tokio::test]
    async fn resume_reattaches_a_session_still_loaded_in_the_acp_process() {
        let (driver, runtime, _) = driver_with_fake();
        let handle = start(&driver, Arc::new(RecordingSink::default())).await;
        let native_id = handle.native_session_id.clone().expect("native id");
        driver.end_session(&handle).await.expect("end session");

        let resumed = driver
            .resume_session(ResumeSessionRequest {
                context: DriverContext {
                    session_id: SessionId::new("session-reattached"),
                    ..context()
                },
                agent_session_id: AgentSessionRecordId::new("agent-reattached"),
                native_session_id: native_id,
                cwd: PathBuf::from("/tmp/workspace"),
                model: None,
                effort: None,
                permissions: Default::default(),
                event_sink: Arc::new(RecordingSink::default()),
            })
            .await
            .expect("reattach still-loaded session");
        assert_eq!(
            resumed.native_session_id.as_deref(),
            Some("native-session-1")
        );
        assert!(
            lock(&runtime.resume_calls).is_empty(),
            "reattach must not call session/resume again for a loaded session"
        );
        let details = driver.runtime_details().await;
        assert_eq!(details.modes.current.as_deref(), Some("build"));
        assert_eq!(details.config_options.len(), 1);
    }

    #[tokio::test]
    async fn lifecycle_envelopes_carry_no_turn_id_while_turn_events_do() {
        let (driver, runtime, _) = driver_with_fake();
        *lock(&runtime.prompt_delay_ms) = 2;
        let sink = Arc::new(RecordingSink::default());
        let handle = start(&driver, sink.clone()).await;
        let started = sink
            .wait_for(|event| matches!(event.event, AgentEvent::SessionStarted))
            .await;
        assert!(started.turn_id.is_none(), "session start carried turn id");

        let resumed_sink = Arc::new(RecordingSink::default());
        let resumed = driver
            .resume_session(ResumeSessionRequest {
                context: DriverContext {
                    session_id: SessionId::new("session-resumed"),
                    ..context()
                },
                agent_session_id: AgentSessionRecordId::new("agent-resumed"),
                native_session_id: "native-session-resumed".into(),
                cwd: PathBuf::from("/tmp/workspace"),
                model: None,
                effort: None,
                permissions: Default::default(),
                event_sink: resumed_sink.clone(),
            })
            .await
            .expect("resume session");
        assert!(resumed.native_session_id.is_some());
        let resumed_event = resumed_sink
            .wait_for(|event| matches!(event.event, AgentEvent::SessionResumed))
            .await;
        assert!(
            resumed_event.turn_id.is_none(),
            "session resume carried turn id"
        );

        let turn = driver
            .send_message(
                &handle,
                SendMessageRequest {
                    turn_id: TurnId::new("turn-lifecycle"),
                    message_id: None,
                    idempotency_key: "idem-lifecycle".into(),
                    content: vec![UnifiedContentBlock::text("hi")],
                },
            )
            .await
            .expect("send");
        let _ = sink
            .wait_for(|event| matches!(event.event, AgentEvent::TurnCompleted))
            .await;
        let turn_started = sink
            .wait_for(|event| matches!(event.event, AgentEvent::TurnStarted))
            .await;
        assert_eq!(turn_started.turn_id.as_ref(), Some(&turn.turn_id));

        driver.shutdown().await.expect("shutdown");
        let ended = sink
            .wait_for(|event| matches!(event.event, AgentEvent::SessionEnded))
            .await;
        assert!(ended.turn_id.is_none(), "session end carried turn id");
        let resumed_ended = resumed_sink
            .wait_for(|event| matches!(event.event, AgentEvent::SessionEnded))
            .await;
        assert!(resumed_ended.turn_id.is_none());
    }

    #[tokio::test]
    async fn uses_supplied_agent_session_id_and_rejects_duplicate_registration() {
        let (driver, runtime, _) = driver_with_fake();
        *lock(&runtime.prompt_delay_ms) = 2;
        let sink = Arc::new(RecordingSink::default());
        let supplied = AgentSessionRecordId::new("caller-agent-session");
        let handle = driver
            .start_session(StartSessionRequest {
                context: context(),
                agent_session_id: supplied.clone(),
                cwd: PathBuf::from("/tmp/workspace"),
                model: None,
                effort: None,
                permissions: Default::default(),
                event_sink: sink.clone(),
            })
            .await
            .expect("start session");
        assert_eq!(handle.agent_session_id, supplied);

        let duplicate = driver
            .start_session(StartSessionRequest {
                context: context(),
                agent_session_id: AgentSessionRecordId::new("another-agent-session"),
                cwd: PathBuf::from("/tmp/workspace"),
                model: None,
                effort: None,
                permissions: Default::default(),
                event_sink: Arc::new(RecordingSink::default()),
            })
            .await
            .expect_err("duplicate logical session must be rejected");
        assert_eq!(duplicate.kind, Some(AgentErrorKind::InvalidState));

        // The original session record must still be intact and usable.
        let turn = driver
            .send_message(
                &handle,
                SendMessageRequest {
                    turn_id: TurnId::new("turn-after-duplicate"),
                    message_id: None,
                    idempotency_key: "idem-after-duplicate".into(),
                    content: vec![UnifiedContentBlock::text("still works")],
                },
            )
            .await
            .expect("original session still usable");
        assert_eq!(turn.agent_session_id, supplied);
        let _ = sink
            .wait_for(|event| matches!(event.event, AgentEvent::TurnCompleted))
            .await;

        let resume_sink = Arc::new(RecordingSink::default());
        let resumed_agent_id = AgentSessionRecordId::new("caller-resume-agent-session");
        let resumed = driver
            .resume_session(ResumeSessionRequest {
                context: DriverContext {
                    session_id: SessionId::new("session-2"),
                    ..context()
                },
                agent_session_id: resumed_agent_id.clone(),
                native_session_id: "native-session-2".into(),
                cwd: PathBuf::from("/tmp/workspace"),
                model: None,
                effort: None,
                permissions: Default::default(),
                event_sink: resume_sink,
            })
            .await
            .expect("resume session");
        assert_eq!(resumed.agent_session_id, resumed_agent_id);
    }

    #[tokio::test]
    async fn foreign_and_child_session_updates_are_isolated_without_sequence_gaps() {
        let (driver, runtime, _) = driver_with_fake();
        *lock(&runtime.prompt_delay_ms) = 10;
        let sink = Arc::new(RecordingSink::default());
        let handle = start(&driver, sink.clone()).await;
        lock(&runtime.scripted_updates).extend([
            json!({
                "method": "session/update",
                "params": {
                    "sessionId": "native-session-1",
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "own text" }
                    }
                }
            }),
            json!({
                "method": "session/update",
                "params": {
                    "sessionId": "foreign-session",
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "foreign text" }
                    }
                }
            }),
            json!({
                "method": "session/update",
                "params": {
                    "sessionId": "foreign-session",
                    "update": {
                        "sessionUpdate": "config_option_update",
                        "configOptions": [{
                            "id": "mode",
                            "name": "Mode",
                            "type": "select",
                            "currentValue": "plan",
                            "options": []
                        }]
                    }
                }
            }),
            json!({
                "method": "session/update",
                "params": {
                    "sessionId": "child-session",
                    "_meta": { "opencode/child-session": { "title": "Explorer" } },
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "child text" }
                    }
                }
            }),
        ]);
        let _ = driver
            .send_message(
                &handle,
                SendMessageRequest {
                    turn_id: TurnId::new("turn-isolation"),
                    message_id: None,
                    idempotency_key: "idem-isolation".into(),
                    content: vec![UnifiedContentBlock::text("run")],
                },
            )
            .await
            .expect("send");
        let _ = sink
            .wait_for(|event| matches!(event.event, AgentEvent::TurnCompleted))
            .await;

        let events = sink.events();
        let texts: Vec<String> = events
            .iter()
            .filter_map(|event| match &event.event {
                AgentEvent::TextDelta { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert!(texts.iter().any(|text| text == "own text"), "{texts:?}");
        assert!(
            texts.iter().any(|text| text.contains("child text")),
            "child update should still surface: {texts:?}"
        );
        assert!(
            !texts.iter().any(|text| text.contains("foreign")),
            "foreign update leaked: {texts:?}"
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event.event, AgentEvent::ConfigOptionsUpdated { .. })),
            "foreign config_option_update fallback leaked: {events:?}"
        );
        assert!(
            !events.iter().any(|event| event
                .native
                .as_ref()
                .is_some_and(|native| native.payload.to_string().contains("foreign-session"))),
            "foreign native payload leaked"
        );
        let sequences: Vec<u64> = events.iter().map(|event| event.sequence).collect();
        assert_eq!(
            sequences,
            (1..=events.len() as u64).collect::<Vec<_>>(),
            "foreign updates must not consume durable sequence numbers"
        );
    }

    #[tokio::test]
    async fn apply_config_failure_unregisters_session() {
        let (driver, runtime, _) = driver_with_fake();
        *lock(&runtime.config_error) = Some(AcpError::Protocol("config rejected".into()));
        let sink = Arc::new(RecordingSink::default());
        let agent_id = AgentSessionRecordId::new("agent-config-failure");
        let error = driver
            .start_session(StartSessionRequest {
                context: context(),
                agent_session_id: agent_id.clone(),
                cwd: PathBuf::from("/tmp/workspace"),
                model: Some("m2".into()),
                effort: None,
                permissions: Default::default(),
                event_sink: sink.clone(),
            })
            .await
            .expect_err("set_config failure must fail start_session");
        assert_eq!(error.kind, Some(AgentErrorKind::Protocol));

        *lock(&runtime.config_error) = None;
        let handle = driver
            .start_session(StartSessionRequest {
                context: context(),
                agent_session_id: agent_id.clone(),
                cwd: PathBuf::from("/tmp/workspace"),
                model: None,
                effort: None,
                permissions: Default::default(),
                event_sink: sink,
            })
            .await
            .expect("failed session must not remain registered");
        assert_eq!(handle.agent_session_id, agent_id);
    }

    #[tokio::test]
    async fn session_started_publish_failure_unregisters_session() {
        let (driver, _runtime, _) = driver_with_fake();
        let agent_id = AgentSessionRecordId::new("agent-publish-failure");
        let error = driver
            .start_session(StartSessionRequest {
                context: context(),
                agent_session_id: agent_id.clone(),
                cwd: PathBuf::from("/tmp/workspace"),
                model: None,
                effort: None,
                permissions: Default::default(),
                event_sink: Arc::new(FailingSink),
            })
            .await
            .expect_err("publish failure must fail start_session");
        assert_eq!(error.message, "test sink unavailable");

        let sink = Arc::new(RecordingSink::default());
        let handle = driver
            .start_session(StartSessionRequest {
                context: context(),
                agent_session_id: agent_id.clone(),
                cwd: PathBuf::from("/tmp/workspace"),
                model: None,
                effort: None,
                permissions: Default::default(),
                event_sink: sink,
            })
            .await
            .expect("failed publish must not leave session registered");
        assert_eq!(handle.agent_session_id, agent_id);
    }

    #[tokio::test]
    async fn maps_file_and_url_image_blocks_into_acp_prompt_content() {
        let (driver, runtime, _) = driver_with_fake();
        *lock(&runtime.prompt_delay_ms) = 2;
        let sink = Arc::new(RecordingSink::default());
        let handle = start(&driver, sink.clone()).await;
        let dir = tempfile::tempdir().unwrap();
        let image_path = dir.path().join("shot.png");
        let bytes = b"\x89PNG\r\n\x1a\nfake-image";
        std::fs::write(&image_path, bytes).unwrap();

        let _ = driver
            .send_message(
                &handle,
                SendMessageRequest {
                    turn_id: TurnId::new("turn-image"),
                    message_id: None,
                    idempotency_key: "idem-image".into(),
                    content: vec![
                        UnifiedContentBlock::Text {
                            text: "look".into(),
                        },
                        UnifiedContentBlock::Image {
                            source: ImageSource::File {
                                path: image_path.to_string_lossy().to_string(),
                                media_type: None,
                            },
                            alt: Some("shot".into()),
                        },
                        UnifiedContentBlock::Image {
                            source: ImageSource::Url {
                                url: "https://example.test/image.png".into(),
                            },
                            alt: None,
                        },
                    ],
                },
            )
            .await
            .expect("send");
        let _ = sink
            .wait_for(|event| matches!(event.event, AgentEvent::TurnCompleted))
            .await;
        let prompts = lock(&runtime.prompts);
        let (session_id, content) = prompts.last().expect("prompt captured");
        assert_eq!(session_id, "native-session-1");
        assert_eq!(content.len(), 3);
        match &content[0] {
            AcpContentBlock::Text(text) => assert_eq!(text.text, "look"),
            other => panic!("unexpected text block {other:?}"),
        }
        match &content[1] {
            AcpContentBlock::Image(image) => {
                assert_eq!(image.mime_type, "image/png");
                assert_eq!(
                    image.data,
                    base64::engine::general_purpose::STANDARD.encode(bytes)
                );
            }
            other => panic!("unexpected image block {other:?}"),
        }
        match &content[2] {
            AcpContentBlock::ResourceLink(link) => {
                assert_eq!(link.uri, "https://example.test/image.png")
            }
            other => panic!("unexpected url block {other:?}"),
        }
    }

    #[tokio::test]
    async fn decline_interaction_cancels_pending_permission() {
        let (driver, runtime, connector) = driver_with_fake();
        *lock(&runtime.prompt_delay_ms) = 2_000;
        let sink = Arc::new(RecordingSink::default());
        let handle = start(&driver, sink.clone()).await;
        let handler = lock(&connector.handler).clone().expect("handler captured");
        let _turn = driver
            .send_message(
                &handle,
                SendMessageRequest {
                    turn_id: TurnId::new("turn-decline"),
                    message_id: None,
                    idempotency_key: "idem-decline".into(),
                    content: vec![UnifiedContentBlock::text("run")],
                },
            )
            .await
            .expect("send");
        let request: RequestPermissionRequest = serde_json::from_value(json!({
            "sessionId": "native-session-1",
            "toolCall": {
                "toolCallId": "call-decline",
                "title": "Run command",
                "kind": "execute",
                "rawInput": { "command": "ls" }
            },
            "options": [
                { "optionId": "allow", "name": "Allow", "kind": "allow_once" },
                { "optionId": "deny", "name": "Deny", "kind": "reject_once" }
            ]
        }))
        .expect("permission request");
        let handler_task = tokio::spawn(async move { handler.request_permission(request).await });
        let permission_event = sink
            .wait_for(|event| matches!(event.event, AgentEvent::PermissionRequested { .. }))
            .await;
        let request_id = match &permission_event.event {
            AgentEvent::PermissionRequested { request } => request.id.as_str().to_string(),
            _ => unreachable!(),
        };
        driver
            .decline_interaction(&handle, &request_id)
            .await
            .expect("decline");
        let outcome = handler_task.await.expect("handler task");
        assert!(
            matches!(outcome, RequestPermissionOutcome::Cancelled),
            "unexpected outcome {outcome:?}"
        );
    }
    #[tokio::test]
    async fn reports_session_modes_commands_and_keeps_native_session_on_end() {
        let (driver, runtime, _) = driver_with_fake();
        let sink = Arc::new(RecordingSink::default());
        let handle = start(&driver, sink.clone()).await;

        let caps = driver.capabilities(&context()).await.expect("capabilities");
        assert!(caps.mode_selection);
        assert_eq!(
            caps.commands.plan_mode,
            larkline_kernel::domain::CommandSupport::Provider
        );
        let details = driver.runtime_details().await;
        assert_eq!(details.modes.current.as_deref(), Some("build"));
        assert!(details.modes.find_mode(&["plan"]).is_some());

        lock(&runtime.scripted_updates).push(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "native-session-1",
                "update": {
                    "sessionUpdate": "available_commands_update",
                    "availableCommands": [
                        { "name": "compact", "description": "Compact context" },
                        { "name": "undo", "description": "Undo last turn" },
                        { "name": "review", "description": "Review skill", "_meta": { "kind": "skill" } }
                    ]
                }
            }
        }));
        *lock(&runtime.prompt_delay_ms) = 2;
        driver
            .send_message(
                &handle,
                SendMessageRequest {
                    turn_id: TurnId::new("turn-commands"),
                    message_id: None,
                    idempotency_key: "idem-commands".into(),
                    content: vec![UnifiedContentBlock::text("hi")],
                },
            )
            .await
            .expect("send");
        let _ = sink
            .wait_for(|event| matches!(event.event, AgentEvent::TurnCompleted))
            .await;
        let details = driver.runtime_details().await;
        assert!(
            details
                .available_commands
                .iter()
                .any(|c| c.name == "compact")
        );
        assert!(
            details
                .available_commands
                .iter()
                .any(|c| c.name == "review" && c.kind == ProviderCommandKind::Skill)
        );
        let caps = driver.capabilities(&context()).await.expect("capabilities");
        assert_eq!(
            caps.commands.compact,
            larkline_kernel::domain::CommandSupport::Passthrough
        );
        assert_eq!(
            caps.commands.undo,
            larkline_kernel::domain::CommandSupport::Passthrough
        );
        assert_eq!(
            caps.commands.skills_inspect,
            larkline_kernel::domain::CommandSupport::Passthrough
        );

        driver.end_session(&handle).await.expect("end");
        assert!(
            lock(&runtime.close_calls).is_empty(),
            "per-turn end_session must not permanently close the native session"
        );
    }

    #[tokio::test]
    async fn read_only_permissions_apply_plan_mode_and_deny_mutating_requests() {
        let (driver, runtime, connector) = driver_with_fake();
        let sink = Arc::new(RecordingSink::default());
        let handle = driver
            .start_session(StartSessionRequest {
                context: context(),
                agent_session_id: AgentSessionRecordId::new("agent-ro"),
                cwd: PathBuf::from("/tmp/workspace"),
                model: None,
                effort: None,
                permissions: RunPermissions {
                    default_access: AccessMode::ReadOnly,
                    max_access: AccessMode::ReadOnly,
                    claude_permission_mode: None,
                },
                event_sink: sink.clone(),
            })
            .await
            .expect("start");
        assert_eq!(
            lock(&runtime.mode_calls).as_slice(),
            &[("native-session-1".to_string(), "plan".to_string())]
        );
        let handler = lock(&connector.handler).clone().expect("handler");
        *lock(&runtime.prompt_delay_ms) = 2_000;
        driver
            .send_message(
                &handle,
                SendMessageRequest {
                    turn_id: TurnId::new("turn-ro"),
                    message_id: None,
                    idempotency_key: "idem-ro".into(),
                    content: vec![UnifiedContentBlock::text("edit")],
                },
            )
            .await
            .expect("send");
        let request: RequestPermissionRequest = serde_json::from_value(json!({
            "sessionId": "native-session-1",
            "toolCall": {
                "toolCallId": "call-write",
                "title": "Write file",
                "kind": "edit",
                "rawInput": { "path": "src/lib.rs" }
            },
            "options": [
                { "optionId": "allow", "name": "Allow", "kind": "allow_once" },
                { "optionId": "deny", "name": "Deny", "kind": "reject_once" }
            ]
        }))
        .expect("permission request");
        let outcome = handler.request_permission(request).await;
        match outcome {
            RequestPermissionOutcome::Selected(selected) => {
                assert_eq!(selected.option_id.0.to_string(), "deny")
            }
            other => panic!("expected deny outcome, got {other:?}"),
        }
    }
    #[tokio::test]
    async fn workspace_permission_rejects_traversal_and_allows_contained_write() {
        let (driver, runtime, connector) = driver_with_fake();
        let sink = Arc::new(RecordingSink::default());
        let base = tempfile::tempdir().unwrap();
        let cwd = base.path().join("workspace");
        std::fs::create_dir_all(&cwd).unwrap();
        let handle = driver
            .start_session(StartSessionRequest {
                context: DriverContext {
                    cwd: cwd.clone(),
                    ..context()
                },
                agent_session_id: AgentSessionRecordId::new("agent-ws"),
                cwd: cwd.clone(),
                model: None,
                effort: None,
                permissions: RunPermissions {
                    default_access: AccessMode::Workspace,
                    max_access: AccessMode::Workspace,
                    claude_permission_mode: None,
                },
                event_sink: sink.clone(),
            })
            .await
            .expect("start");
        let handler = lock(&connector.handler).clone().expect("handler");
        *lock(&runtime.prompt_delay_ms) = 2_000;
        driver
            .send_message(
                &handle,
                SendMessageRequest {
                    turn_id: TurnId::new("turn-ws"),
                    message_id: None,
                    idempotency_key: "idem-ws".into(),
                    content: vec![UnifiedContentBlock::text("write")],
                },
            )
            .await
            .expect("send");
        let make_request = |path: String| -> RequestPermissionRequest {
            serde_json::from_value(json!({
                "sessionId": "native-session-1",
                "toolCall": {
                    "toolCallId": "call-write",
                    "title": "Write file",
                    "kind": "edit",
                    "locations": [{ "path": path }]
                },
                "options": [
                    { "optionId": "allow", "name": "Allow", "kind": "allow_once" },
                    { "optionId": "always", "name": "Always", "kind": "allow_always" },
                    { "optionId": "deny", "name": "Deny", "kind": "reject_once" }
                ]
            }))
            .expect("permission request")
        };
        let allowed = handler
            .request_permission(make_request(
                cwd.join("inside.txt").to_string_lossy().to_string(),
            ))
            .await;
        match allowed {
            RequestPermissionOutcome::Selected(selected) => {
                assert_eq!(selected.option_id.0.to_string(), "allow")
            }
            other => panic!("expected contained write allowed, got {other:?}"),
        }
        let denied = handler
            .request_permission(make_request(
                cwd.join("..")
                    .join("outside.txt")
                    .to_string_lossy()
                    .to_string(),
            ))
            .await;
        match denied {
            RequestPermissionOutcome::Selected(selected) => {
                assert_eq!(selected.option_id.0.to_string(), "deny")
            }
            other => panic!("expected traversal write denied, got {other:?}"),
        }
    }
}
