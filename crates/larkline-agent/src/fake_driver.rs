//! Programmable in-process [`AgentDriver`] for contract and pipeline tests.
//!
//! Scripts describe the events a turn should publish (including delays, tool
//! lifecycles, permission/question interactions, duplicate or out-of-order
//! events, fatal failures, crashes and JSON-RPC timeouts). Every turn is
//! driven asynchronously to a bounded event channel feeding the caller's
//! [`AgentEventSink`], so slow sinks naturally apply backpressure.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot, watch};

use larkline_contract::ports::agent_driver::{
    AgentDriver, AgentEventSink, AgentSessionHandle, ConfigSnapshot, DriverContext,
    ResumeSessionRequest, SendMessageRequest, SetConfigRequest, StartSessionRequest, TurnHandle,
};
use larkline_kernel::config::AgentKind;
use larkline_kernel::domain::agent_event::{
    AgentEvent, AgentEventEnvelope, ConfigOption, ContentBlock, NativeEventPayload, ToolInfo,
    ToolResult,
};
use larkline_kernel::domain::interaction::{
    PermissionKind, PermissionOption, PermissionRequest, QuestionOption, QuestionRequest,
    QuestionResponse, UserQuestion,
};
use larkline_kernel::domain::{
    AgentCapabilities, AgentError, AgentErrorKind, AgentSessionRecordId, AgentTransport, EventId,
    InteractionId, PermissionDecision, PermissionOptionKind, ProviderDescriptor, ProviderId,
    SessionId, TurnId,
};

/// Configuration for a [`FakeAgentDriver`].
#[derive(Debug, Clone)]
pub struct FakeAgentConfig {
    pub provider_id: ProviderId,
    pub display_name: String,
    pub version: Option<String>,
    pub binary: PathBuf,
    pub transport: AgentTransport,
    pub capabilities: AgentCapabilities,
    pub allow_resume: bool,
    /// Default bounded queue depth between the turn script and the event sink.
    pub channel_capacity: usize,
}

impl Default for FakeAgentConfig {
    fn default() -> Self {
        let kind = AgentKind::Claude;
        Self {
            provider_id: ProviderId::from("fake"),
            display_name: "Fake Agent".into(),
            version: Some("0.1.0".into()),
            binary: PathBuf::from("fake-agent"),
            transport: AgentTransport::NativeStdio,
            capabilities: larkline_kernel::domain::static_capabilities(
                kind,
                larkline_i18n::Localizer::default(),
            ),
            allow_resume: true,
            channel_capacity: 64,
        }
    }
}

/// Description of a scripted tool lifecycle.
#[derive(Debug, Clone)]
pub struct FakeToolScript {
    pub tool_call_id: String,
    pub name: String,
    pub title: Option<String>,
    pub kind: Option<String>,
    pub input: Value,
    pub output: String,
    pub is_error: bool,
    pub output_delay: Option<Duration>,
}

impl FakeToolScript {
    pub fn new(tool_call_id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            tool_call_id: tool_call_id.into(),
            name: name.into(),
            title: None,
            kind: None,
            input: Value::Null,
            output: String::new(),
            is_error: false,
            output_delay: None,
        }
    }

    pub fn with_input(mut self, input: Value) -> Self {
        self.input = input;
        self
    }

    pub fn with_output(mut self, output: impl Into<String>) -> Self {
        self.output = output.into();
        self
    }

    pub fn with_error(mut self, is_error: bool) -> Self {
        self.is_error = is_error;
        self
    }

    pub fn with_output_delay(mut self, delay: Duration) -> Self {
        self.output_delay = Some(delay);
        self
    }
}

/// One programmable step inside a [`FakeTurnScript`].
#[derive(Debug, Clone)]
pub enum FakeStep {
    /// Publish an arbitrary unified event.
    Emit(AgentEvent),
    /// Wait before continuing (cancellable).
    Delay(Duration),
    /// Publish `ToolStarted`, `ToolOutput` and `ToolCompleted`.
    Tool(FakeToolScript),
    /// Publish a permission request and optionally wait for its response.
    Permission {
        request: PermissionRequest,
        wait: bool,
    },
    /// Publish a user question request and optionally wait for its response.
    Question {
        request: QuestionRequest,
        wait: bool,
    },
    /// Publish an unknown/native event carrying a provider payload.
    Unknown {
        protocol: String,
        event_type: String,
        payload: Value,
    },
    /// Publish the previous envelope again (same event id and sequence).
    DuplicateLast,
    /// Publish an event with a stale (non-monotonic) sequence number.
    OutOfOrder(AgentEvent),
    /// Simulate a process crash. Ends the turn with a `ProcessExited` error.
    Crash { message: String },
    /// Simulate a JSON-RPC timeout. Ends the turn with a `RequestTimeout` error.
    JsonRpcTimeout { message: String },
    /// End the turn with a scripted failure.
    Fail(AgentError),
    /// End the turn successfully.
    Complete,
}

/// Script for one turn handled by a [`FakeAgentDriver`].
#[derive(Debug, Clone)]
pub struct FakeTurnScript {
    pub steps: Vec<FakeStep>,
    pub initial_delay: Option<Duration>,
    /// Delay applied after each script step, useful for slow streaming tests.
    pub event_delay: Option<Duration>,
    pub auto_start: bool,
    pub auto_complete: bool,
    pub ignore_cancel: bool,
    pub channel_capacity: Option<usize>,
}

impl Default for FakeTurnScript {
    fn default() -> Self {
        Self {
            steps: Vec::new(),
            initial_delay: None,
            event_delay: None,
            auto_start: true,
            auto_complete: true,
            ignore_cancel: false,
            channel_capacity: None,
        }
    }
}

impl FakeTurnScript {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_steps<I>(steps: I) -> Self
    where
        I: IntoIterator<Item = FakeStep>,
    {
        Self {
            steps: steps.into_iter().collect(),
            ..Self::default()
        }
    }

    pub fn emit(mut self, event: AgentEvent) -> Self {
        self.steps.push(FakeStep::Emit(event));
        self
    }

    pub fn text(self, text: impl Into<String>) -> Self {
        self.emit(AgentEvent::TextDelta {
            message_id: None,
            text: text.into(),
        })
    }

    pub fn text_deltas<I, S>(mut self, chunks: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        for chunk in chunks {
            self.steps.push(FakeStep::Emit(AgentEvent::TextDelta {
                message_id: None,
                text: chunk.into(),
            }));
        }
        self
    }

    pub fn delay(mut self, duration: Duration) -> Self {
        self.steps.push(FakeStep::Delay(duration));
        self
    }

    pub fn tool(mut self, tool: FakeToolScript) -> Self {
        self.steps.push(FakeStep::Tool(tool));
        self
    }

    pub fn permission(mut self, request: PermissionRequest, wait: bool) -> Self {
        self.steps.push(FakeStep::Permission { request, wait });
        self
    }

    pub fn question(mut self, request: QuestionRequest, wait: bool) -> Self {
        self.steps.push(FakeStep::Question { request, wait });
        self
    }

    pub fn unknown(
        mut self,
        protocol: impl Into<String>,
        event_type: impl Into<String>,
        payload: Value,
    ) -> Self {
        self.steps.push(FakeStep::Unknown {
            protocol: protocol.into(),
            event_type: event_type.into(),
            payload,
        });
        self
    }

    pub fn duplicate_last(mut self) -> Self {
        self.steps.push(FakeStep::DuplicateLast);
        self
    }

    pub fn out_of_order(mut self, event: AgentEvent) -> Self {
        self.steps.push(FakeStep::OutOfOrder(event));
        self
    }

    pub fn crash(mut self, message: impl Into<String>) -> Self {
        self.steps.push(FakeStep::Crash {
            message: message.into(),
        });
        self
    }

    pub fn json_rpc_timeout(mut self, message: impl Into<String>) -> Self {
        self.steps.push(FakeStep::JsonRpcTimeout {
            message: message.into(),
        });
        self
    }

    pub fn fail(mut self, error: AgentError) -> Self {
        self.steps.push(FakeStep::Fail(error));
        self
    }

    pub fn complete(mut self) -> Self {
        self.steps.push(FakeStep::Complete);
        self
    }

    pub fn with_initial_delay(mut self, delay: Duration) -> Self {
        self.initial_delay = Some(delay);
        self
    }

    pub fn with_event_delay(mut self, delay: Duration) -> Self {
        self.event_delay = Some(delay);
        self
    }

    pub fn with_ignore_cancel(mut self, ignore: bool) -> Self {
        self.ignore_cancel = ignore;
        self
    }

    pub fn with_channel_capacity(mut self, capacity: usize) -> Self {
        self.channel_capacity = Some(capacity.max(1));
        self
    }

    pub fn without_auto_start(mut self) -> Self {
        self.auto_start = false;
        self
    }

    pub fn without_auto_complete(mut self) -> Self {
        self.auto_complete = false;
        self
    }
}

/// A recorded permission response accepted by a [`FakeAgentDriver`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FakePermissionResponse {
    pub session_id: SessionId,
    pub request_id: String,
    pub decision: PermissionDecision,
    pub provider_option_id: Option<String>,
}

/// A recorded question response accepted by a [`FakeAgentDriver`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FakeQuestionResponse {
    pub session_id: SessionId,
    pub response: QuestionResponse,
}

struct FakeSession {
    handle: AgentSessionHandle,
    sink: Arc<dyn AgentEventSink>,
    config_options: BTreeMap<String, String>,
    sequence: u64,
    active_turn: Option<TurnId>,
}

struct PendingPermission {
    turn_id: TurnId,
    sender: oneshot::Sender<PermissionDecision>,
}

struct PendingQuestion {
    turn_id: TurnId,
    sender: oneshot::Sender<QuestionResponse>,
}

struct TurnCancel {
    tx: watch::Sender<bool>,
}

impl TurnCancel {
    fn new() -> (Self, watch::Receiver<bool>) {
        let (tx, rx) = watch::channel(false);
        (Self { tx }, rx)
    }

    fn cancel(&self) {
        let _ = self.tx.send(true);
    }
}

#[derive(Default)]
struct FakeState {
    scripts: VecDeque<FakeTurnScript>,
    default_script: Option<FakeTurnScript>,
    sessions: BTreeMap<SessionId, FakeSession>,
    cancellations: HashMap<TurnId, TurnCancel>,
    task_handles: HashMap<TurnId, tokio::task::JoinHandle<()>>,
    turn_senders: HashMap<TurnId, watch::Sender<Option<Result<(), AgentError>>>>,
    turn_results: HashMap<TurnId, Result<(), AgentError>>,
    pending_permissions: HashMap<(String, String), PendingPermission>,
    pending_questions: HashMap<(String, String), PendingQuestion>,
    permission_responses: Vec<FakePermissionResponse>,
    question_responses: Vec<FakeQuestionResponse>,
    crashed: Option<String>,
    shutdown: bool,
    next_session: u64,
}

/// Programmable test driver implementing [`AgentDriver`].
#[derive(Clone)]
pub struct FakeAgentDriver {
    config: Arc<FakeAgentConfig>,
    state: Arc<Mutex<FakeState>>,
}

impl Default for FakeAgentDriver {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeAgentDriver {
    pub fn new() -> Self {
        Self::from_config(FakeAgentConfig::default())
    }

    pub fn with_kind(kind: AgentKind) -> Self {
        Self::from_config(FakeAgentConfig {
            provider_id: ProviderId::from_agent_kind(kind),
            display_name: format!("Fake {}", kind.display_name()),
            transport: kind.default_transport(),
            capabilities: larkline_kernel::domain::static_capabilities(
                kind,
                larkline_i18n::Localizer::default(),
            ),
            ..FakeAgentConfig::default()
        })
    }

    pub fn from_config(config: FakeAgentConfig) -> Self {
        Self {
            config: Arc::new(config),
            state: Arc::new(Mutex::new(FakeState::default())),
        }
    }

    pub fn config(&self) -> FakeAgentConfig {
        (*self.config).clone()
    }

    pub fn with_config(self, config: FakeAgentConfig) -> Self {
        Self {
            config: Arc::new(config),
            state: self.state,
        }
    }

    pub fn with_provider_id(self, provider_id: impl Into<ProviderId>) -> Self {
        let mut config = self.config();
        config.provider_id = provider_id.into();
        self.with_config(config)
    }

    pub fn with_transport(self, transport: AgentTransport) -> Self {
        let mut config = self.config();
        config.transport = transport;
        self.with_config(config)
    }

    pub fn with_version(self, version: Option<String>) -> Self {
        let mut config = self.config();
        config.version = version;
        self.with_config(config)
    }

    pub fn with_binary(self, binary: impl Into<PathBuf>) -> Self {
        let mut config = self.config();
        config.binary = binary.into();
        self.with_config(config)
    }

    pub fn with_capabilities(self, capabilities: AgentCapabilities) -> Self {
        let mut config = self.config();
        config.capabilities = capabilities;
        self.with_config(config)
    }

    pub fn with_allow_resume(self, allow: bool) -> Self {
        let mut config = self.config();
        config.allow_resume = allow;
        self.with_config(config)
    }

    pub fn with_channel_capacity(self, capacity: usize) -> Self {
        let mut config = self.config();
        config.channel_capacity = capacity.max(1);
        self.with_config(config)
    }

    fn lock(&self) -> MutexGuard<'_, FakeState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Queue a script for the next turn (FIFO).
    pub fn push_script(&self, script: FakeTurnScript) {
        self.lock().scripts.push_back(script);
    }

    /// Insert a script at the front of the queue.
    pub fn set_next_script(&self, script: FakeTurnScript) {
        self.lock().scripts.push_front(script);
    }

    /// Script used when no queued script is available.
    pub fn set_default_script(&self, script: Option<FakeTurnScript>) {
        self.lock().default_script = script;
    }

    pub fn pending_script_count(&self) -> usize {
        self.lock().scripts.len()
    }

    pub fn clear_scripts(&self) {
        let mut state = self.lock();
        state.scripts.clear();
        state.default_script = None;
    }

    pub fn is_shutdown(&self) -> bool {
        self.lock().shutdown
    }

    pub fn is_crashed(&self) -> bool {
        self.lock().crashed.is_some()
    }

    pub fn crash_message(&self) -> Option<String> {
        self.lock().crashed.clone()
    }

    pub fn session_count(&self) -> usize {
        self.lock().sessions.len()
    }

    pub fn has_session(&self, session_id: &SessionId) -> bool {
        self.lock().sessions.contains_key(session_id)
    }

    pub fn pending_permission_count(&self) -> usize {
        self.lock().pending_permissions.len()
    }

    pub fn pending_question_count(&self) -> usize {
        self.lock().pending_questions.len()
    }

    pub fn permission_responses(&self) -> Vec<FakePermissionResponse> {
        self.lock().permission_responses.clone()
    }

    pub fn question_responses(&self) -> Vec<FakeQuestionResponse> {
        self.lock().question_responses.clone()
    }

    pub fn turn_result(&self, turn_id: &TurnId) -> Option<Result<(), AgentError>> {
        self.lock().turn_results.get(turn_id).cloned()
    }

    pub fn script_executed_for(&self, turn_id: &TurnId) -> bool {
        self.lock().turn_results.contains_key(turn_id)
    }

    fn ensure_usable(&self, state: &FakeState) -> Result<(), AgentError> {
        if state.shutdown {
            return Err(AgentError::with_kind(
                AgentErrorKind::InvalidState,
                "fake agent driver has been shut down",
            ));
        }
        if let Some(message) = &state.crashed {
            return Err(AgentError::with_kind(
                AgentErrorKind::ProcessExited,
                format!("fake agent process crashed: {message}"),
            ));
        }
        Ok(())
    }

    fn make_next_envelope(
        &self,
        session: &AgentSessionHandle,
        turn_id: Option<TurnId>,
        event: AgentEvent,
        native: Option<NativeEventPayload>,
    ) -> Result<AgentEventEnvelope, AgentError> {
        self.make_envelope_inner(session, turn_id, event, native, None)
    }

    fn make_envelope_with_sequence(
        &self,
        session: &AgentSessionHandle,
        turn_id: Option<TurnId>,
        event: AgentEvent,
        native: Option<NativeEventPayload>,
        sequence: u64,
    ) -> Result<AgentEventEnvelope, AgentError> {
        self.make_envelope_inner(session, turn_id, event, native, Some(sequence))
    }

    fn make_envelope_inner(
        &self,
        session: &AgentSessionHandle,
        turn_id: Option<TurnId>,
        event: AgentEvent,
        native: Option<NativeEventPayload>,
        sequence_override: Option<u64>,
    ) -> Result<AgentEventEnvelope, AgentError> {
        let mut state = self.lock();
        let stored = state.sessions.get_mut(&session.session_id).ok_or_else(|| {
            AgentError::with_kind(
                AgentErrorKind::InvalidState,
                format!("unknown fake session `{}`", session.session_id),
            )
        })?;
        let sequence = match sequence_override {
            Some(sequence) => sequence,
            None => {
                stored.sequence += 1;
                stored.sequence
            }
        };
        Ok(AgentEventEnvelope {
            event_id: EventId::new(uuid::Uuid::new_v4().to_string()),
            session_id: session.session_id.clone(),
            agent_session_id: session.agent_session_id.clone(),
            turn_id,
            provider_id: self.config.provider_id.clone(),
            sequence,
            occurred_at: Utc::now(),
            event,
            native,
        })
    }

    fn current_sequence(&self, session_id: &SessionId) -> u64 {
        self.lock()
            .sessions
            .get(session_id)
            .map(|session| session.sequence)
            .unwrap_or(0)
    }

    fn session_sink(&self, session_id: &SessionId) -> Option<Arc<dyn AgentEventSink>> {
        self.lock()
            .sessions
            .get(session_id)
            .map(|session| session.sink.clone())
    }

    async fn publish_session_event(
        &self,
        session: &AgentSessionHandle,
        event: AgentEvent,
    ) -> Result<(), AgentError> {
        let envelope = self.make_next_envelope(session, None, event, None)?;
        let sink = self.session_sink(&session.session_id).ok_or_else(|| {
            AgentError::with_kind(AgentErrorKind::InvalidState, "unknown session")
        })?;
        sink.publish(envelope).await
    }

    async fn wait_for_turn_id(&self, turn_id: &TurnId) -> Result<(), AgentError> {
        let mut receiver = {
            let state = self.lock();
            if let Some(result) = state.turn_results.get(turn_id) {
                return result.clone();
            }
            let sender = state.turn_senders.get(turn_id).ok_or_else(|| {
                AgentError::with_kind(
                    AgentErrorKind::InvalidState,
                    format!("unknown turn `{turn_id}`"),
                )
            })?;
            sender.subscribe()
        };
        loop {
            if let Some(result) = receiver.borrow().clone() {
                return result;
            }
            if receiver.changed().await.is_err() {
                let state = self.lock();
                return state.turn_results.get(turn_id).cloned().unwrap_or_else(|| {
                    Err(AgentError::with_kind(
                        AgentErrorKind::InvalidState,
                        format!("turn `{turn_id}` ended without a result"),
                    ))
                });
            }
        }
    }

    /// Wait until the turn task finishes and return its outcome.
    pub async fn wait_for_turn(&self, turn: &TurnHandle) -> Result<(), AgentError> {
        self.wait_for_turn_id(&turn.turn_id).await
    }

    async fn execute_script(
        &self,
        session: &AgentSessionHandle,
        turn_id: &TurnId,
        script: FakeTurnScript,
        cancel: &mut watch::Receiver<bool>,
    ) -> Result<(), AgentError> {
        let honor_cancel = !script.ignore_cancel;
        let capacity = script
            .channel_capacity
            .unwrap_or(self.config.channel_capacity)
            .max(1);
        let (tx, mut rx) = mpsc::channel::<AgentEventEnvelope>(capacity);
        let sink = self.session_sink(&session.session_id).ok_or_else(|| {
            AgentError::with_kind(AgentErrorKind::InvalidState, "unknown session")
        })?;
        let publisher = tokio::spawn(async move {
            while let Some(envelope) = rx.recv().await {
                sink.publish(envelope).await?;
            }
            Ok::<(), AgentError>(())
        });

        let mut last_envelope: Option<AgentEventEnvelope> = None;
        let mut result: Result<(), AgentError> = Ok(());
        let mut terminated = false;

        if let Some(delay) = script.initial_delay
            && cancellable_delay(cancel, honor_cancel, delay).await
        {
            emit_terminal_without_cancel(self, session, turn_id, AgentEvent::TurnCancelled, &tx)
                .await;
            terminated = true;
        }

        if !terminated && script.auto_start {
            match self
                .send_next(
                    SendFrame {
                        session,
                        turn_id,
                        tx: &tx,
                        cancel,
                        honor_cancel,
                    },
                    AgentEvent::TurnStarted,
                    None,
                )
                .await
            {
                SendResult::Sent(envelope) => last_envelope = Some(*envelope),
                SendResult::Cancelled => {
                    emit_terminal_without_cancel(
                        self,
                        session,
                        turn_id,
                        AgentEvent::TurnCancelled,
                        &tx,
                    )
                    .await;
                    terminated = true;
                }
                SendResult::Closed => {
                    terminated = true;
                }
                SendResult::Failed(error) => {
                    result = Err(error);
                    terminated = true;
                }
            }
        }

        if !terminated {
            for step in script.steps.iter().cloned() {
                if cancellable_delay(cancel, honor_cancel, Duration::ZERO).await {
                    emit_terminal_without_cancel(
                        self,
                        session,
                        turn_id,
                        AgentEvent::TurnCancelled,
                        &tx,
                    )
                    .await;
                    terminated = true;
                    break;
                }

                let step_produces_events = !matches!(step, FakeStep::Delay(_));
                let mut step_result: Result<(), AgentError> = Ok(());
                let mut step_cancelled = false;

                match step {
                    FakeStep::Delay(delay) => {
                        if cancellable_delay(cancel, honor_cancel, delay).await {
                            step_cancelled = true;
                        }
                    }
                    FakeStep::Emit(event) => {
                        let terminal = terminal_outcome(&event);
                        match self
                            .send_next(
                                SendFrame {
                                    session,
                                    turn_id,
                                    tx: &tx,
                                    cancel,
                                    honor_cancel,
                                },
                                event,
                                None,
                            )
                            .await
                        {
                            SendResult::Sent(envelope) => {
                                last_envelope = Some(*envelope);
                                if let Some(outcome) = terminal {
                                    result = outcome;
                                    terminated = true;
                                    break;
                                }
                            }
                            SendResult::Cancelled => step_cancelled = true,
                            SendResult::Closed => {
                                terminated = true;
                                break;
                            }
                            SendResult::Failed(error) => {
                                step_result = Err(error);
                                terminated = true;
                            }
                        }
                    }
                    FakeStep::Tool(tool) => {
                        let info = ToolInfo {
                            tool_call_id: tool.tool_call_id.clone(),
                            name: tool.name.clone(),
                            title: tool.title.clone(),
                            kind: tool.kind.clone(),
                            input: tool.input.clone(),
                            locations: Vec::new(),
                        };
                        match self
                            .send_next_flow(
                                SendFrame {
                                    session,
                                    turn_id,
                                    tx: &tx,
                                    cancel,
                                    honor_cancel,
                                },
                                AgentEvent::ToolStarted { tool: info },
                                None,
                            )
                            .await
                        {
                            Ok(envelope) => last_envelope = Some(envelope),
                            Err(SendResult::Cancelled) => step_cancelled = true,
                            Err(SendResult::Closed) => {
                                terminated = true;
                                break;
                            }
                            Err(SendResult::Failed(error)) => {
                                step_result = Err(error);
                                terminated = true;
                            }
                            Err(SendResult::Sent(_)) => {}
                        }
                        if !step_cancelled
                            && !terminated
                            && let Some(delay) = tool.output_delay
                            && cancellable_delay(cancel, honor_cancel, delay).await
                        {
                            step_cancelled = true;
                        }
                        if !step_cancelled && !terminated {
                            match self
                                .send_next_flow(
                                    SendFrame {
                                        session,
                                        turn_id,
                                        tx: &tx,
                                        cancel,
                                        honor_cancel,
                                    },
                                    AgentEvent::ToolOutput {
                                        tool_call_id: tool.tool_call_id.clone(),
                                        output: ContentBlock::text(tool.output.clone()),
                                    },
                                    None,
                                )
                                .await
                            {
                                Ok(envelope) => last_envelope = Some(envelope),
                                Err(SendResult::Cancelled) => step_cancelled = true,
                                Err(SendResult::Closed) => {
                                    terminated = true;
                                    break;
                                }
                                Err(SendResult::Failed(error)) => {
                                    step_result = Err(error);
                                    terminated = true;
                                }
                                Err(SendResult::Sent(_)) => {}
                            }
                        }
                        if !step_cancelled && !terminated {
                            match self
                                .send_next_flow(
                                    SendFrame {
                                        session,
                                        turn_id,
                                        tx: &tx,
                                        cancel,
                                        honor_cancel,
                                    },
                                    AgentEvent::ToolCompleted {
                                        tool_call_id: tool.tool_call_id.clone(),
                                        result: ToolResult::text(
                                            tool.output.clone(),
                                            tool.is_error,
                                        ),
                                    },
                                    None,
                                )
                                .await
                            {
                                Ok(envelope) => last_envelope = Some(envelope),
                                Err(SendResult::Cancelled) => step_cancelled = true,
                                Err(SendResult::Closed) => {
                                    terminated = true;
                                    break;
                                }
                                Err(SendResult::Failed(error)) => {
                                    step_result = Err(error);
                                    terminated = true;
                                }
                                Err(SendResult::Sent(_)) => {}
                            }
                        }
                    }
                    FakeStep::Permission { request, wait } => {
                        let key = (
                            session.session_id.as_str().to_string(),
                            request.id.as_str().to_string(),
                        );
                        let mut response_rx = None;
                        if wait {
                            let (response_tx, rx) = oneshot::channel();
                            self.lock().pending_permissions.insert(
                                key.clone(),
                                PendingPermission {
                                    turn_id: turn_id.clone(),
                                    sender: response_tx,
                                },
                            );
                            response_rx = Some(rx);
                        }
                        match self
                            .send_next_flow(
                                SendFrame {
                                    session,
                                    turn_id,
                                    tx: &tx,
                                    cancel,
                                    honor_cancel,
                                },
                                AgentEvent::PermissionRequested { request },
                                None,
                            )
                            .await
                        {
                            Ok(envelope) => last_envelope = Some(envelope),
                            Err(SendResult::Cancelled) => step_cancelled = true,
                            Err(SendResult::Closed) => {
                                terminated = true;
                                break;
                            }
                            Err(SendResult::Failed(error)) => {
                                step_result = Err(error);
                                terminated = true;
                            }
                            Err(SendResult::Sent(_)) => {}
                        }
                        if !step_cancelled
                            && !terminated
                            && let Some(rx) = response_rx
                        {
                            let waiting = wait_for_response(cancel, honor_cancel, rx).await;
                            match waiting {
                                ResponseWait::Responded(_) => {}
                                ResponseWait::Cancelled => step_cancelled = true,
                            }
                        }
                        if step_cancelled {
                            self.lock().pending_permissions.remove(&key);
                        }
                    }
                    FakeStep::Question { request, wait } => {
                        let key = (
                            session.session_id.as_str().to_string(),
                            request.id.as_str().to_string(),
                        );
                        let mut response_rx = None;
                        if wait {
                            let (response_tx, rx) = oneshot::channel();
                            self.lock().pending_questions.insert(
                                key.clone(),
                                PendingQuestion {
                                    turn_id: turn_id.clone(),
                                    sender: response_tx,
                                },
                            );
                            response_rx = Some(rx);
                        }
                        match self
                            .send_next_flow(
                                SendFrame {
                                    session,
                                    turn_id,
                                    tx: &tx,
                                    cancel,
                                    honor_cancel,
                                },
                                AgentEvent::QuestionRequested { request },
                                None,
                            )
                            .await
                        {
                            Ok(envelope) => last_envelope = Some(envelope),
                            Err(SendResult::Cancelled) => step_cancelled = true,
                            Err(SendResult::Closed) => {
                                terminated = true;
                                break;
                            }
                            Err(SendResult::Failed(error)) => {
                                step_result = Err(error);
                                terminated = true;
                            }
                            Err(SendResult::Sent(_)) => {}
                        }
                        if !step_cancelled
                            && !terminated
                            && let Some(rx) = response_rx
                        {
                            let waiting = wait_for_response(cancel, honor_cancel, rx).await;
                            match waiting {
                                ResponseWait::Responded(_) => {}
                                ResponseWait::Cancelled => step_cancelled = true,
                            }
                        }
                        if step_cancelled {
                            self.lock().pending_questions.remove(&key);
                        }
                    }
                    FakeStep::Unknown {
                        protocol,
                        event_type,
                        payload,
                    } => match self
                        .send_next_flow(
                            SendFrame {
                                session,
                                turn_id,
                                tx: &tx,
                                cancel,
                                honor_cancel,
                            },
                            AgentEvent::Native,
                            Some(NativeEventPayload {
                                protocol,
                                event_type,
                                payload,
                            }),
                        )
                        .await
                    {
                        Ok(envelope) => last_envelope = Some(envelope),
                        Err(SendResult::Cancelled) => step_cancelled = true,
                        Err(SendResult::Closed) => {
                            terminated = true;
                            break;
                        }
                        Err(SendResult::Failed(error)) => {
                            step_result = Err(error);
                            terminated = true;
                        }
                        Err(SendResult::Sent(_)) => {}
                    },
                    FakeStep::DuplicateLast => {
                        if let Some(last) = &last_envelope {
                            match send_envelope(&tx, cancel, honor_cancel, last.clone()).await {
                                SendOutcome::Sent => {}
                                SendOutcome::Cancelled => step_cancelled = true,
                                SendOutcome::Closed => {
                                    terminated = true;
                                    break;
                                }
                            }
                        }
                    }
                    FakeStep::OutOfOrder(event) => {
                        let current = self.current_sequence(&session.session_id);
                        let stale = current.saturating_sub(1).max(1);
                        let terminal = terminal_outcome(&event);
                        match self.make_envelope_with_sequence(
                            session,
                            Some(turn_id.clone()),
                            event,
                            None,
                            stale,
                        ) {
                            Ok(envelope) => {
                                let clone = envelope.clone();
                                match send_envelope(&tx, cancel, honor_cancel, envelope).await {
                                    SendOutcome::Sent => {
                                        last_envelope = Some(clone);
                                        if let Some(outcome) = terminal {
                                            result = outcome;
                                            terminated = true;
                                            break;
                                        }
                                    }
                                    SendOutcome::Cancelled => step_cancelled = true,
                                    SendOutcome::Closed => {
                                        terminated = true;
                                        break;
                                    }
                                }
                            }
                            Err(error) => {
                                step_result = Err(error);
                                terminated = true;
                            }
                        }
                    }
                    FakeStep::Crash { message } => {
                        self.lock().crashed = Some(message.clone());
                        let error = AgentError::with_kind(AgentErrorKind::ProcessExited, message);
                        let _ = self
                            .send_next_flow(
                                SendFrame {
                                    session,
                                    turn_id,
                                    tx: &tx,
                                    cancel,
                                    honor_cancel: false,
                                },
                                AgentEvent::TurnFailed {
                                    error: error.clone(),
                                },
                                None,
                            )
                            .await;
                        result = Err(error);
                        terminated = true;
                    }
                    FakeStep::JsonRpcTimeout { message } => {
                        let error = AgentError::with_kind(AgentErrorKind::RequestTimeout, message);
                        let _ = self
                            .send_next_flow(
                                SendFrame {
                                    session,
                                    turn_id,
                                    tx: &tx,
                                    cancel,
                                    honor_cancel: false,
                                },
                                AgentEvent::TurnFailed {
                                    error: error.clone(),
                                },
                                None,
                            )
                            .await;
                        result = Err(error);
                        terminated = true;
                    }
                    FakeStep::Fail(error) => {
                        let _ = self
                            .send_next_flow(
                                SendFrame {
                                    session,
                                    turn_id,
                                    tx: &tx,
                                    cancel,
                                    honor_cancel: false,
                                },
                                AgentEvent::TurnFailed {
                                    error: error.clone(),
                                },
                                None,
                            )
                            .await;
                        result = Err(error);
                        terminated = true;
                    }
                    FakeStep::Complete => {
                        match self
                            .send_next_flow(
                                SendFrame {
                                    session,
                                    turn_id,
                                    tx: &tx,
                                    cancel,
                                    honor_cancel,
                                },
                                AgentEvent::TurnCompleted,
                                None,
                            )
                            .await
                        {
                            Ok(envelope) => last_envelope = Some(envelope),
                            Err(SendResult::Cancelled) => step_cancelled = true,
                            Err(SendResult::Closed) => {
                                terminated = true;
                                break;
                            }
                            Err(SendResult::Failed(error)) => {
                                step_result = Err(error);
                            }
                            Err(SendResult::Sent(_)) => {}
                        }
                        if step_result.is_ok() && !step_cancelled {
                            result = Ok(());
                            terminated = true;
                        }
                    }
                }

                if step_cancelled {
                    emit_terminal_without_cancel(
                        self,
                        session,
                        turn_id,
                        AgentEvent::TurnCancelled,
                        &tx,
                    )
                    .await;
                    terminated = true;
                    break;
                }
                if let Err(error) = step_result {
                    result = Err(error);
                    terminated = true;
                    break;
                }
                if terminated {
                    break;
                }
                if !terminated
                    && step_produces_events
                    && let Some(delay) = script.event_delay
                    && cancellable_delay(cancel, honor_cancel, delay).await
                {
                    emit_terminal_without_cancel(
                        self,
                        session,
                        turn_id,
                        AgentEvent::TurnCancelled,
                        &tx,
                    )
                    .await;
                    terminated = true;
                    break;
                }
            }
        }

        if !terminated && script.auto_complete {
            match self
                .send_next(
                    SendFrame {
                        session,
                        turn_id,
                        tx: &tx,
                        cancel,
                        honor_cancel,
                    },
                    AgentEvent::TurnCompleted,
                    None,
                )
                .await
            {
                SendResult::Sent(_) => {}
                SendResult::Cancelled => {
                    emit_terminal_without_cancel(
                        self,
                        session,
                        turn_id,
                        AgentEvent::TurnCancelled,
                        &tx,
                    )
                    .await;
                }
                SendResult::Closed | SendResult::Failed(_) => {}
            }
        }

        drop(tx);
        let publish_result = match publisher.await {
            Ok(result) => result,
            Err(error) => Err(AgentError::new(format!(
                "fake event publisher task failed: {error}"
            ))),
        };
        match (result, publish_result) {
            (Err(error), _) => Err(error),
            (Ok(()), Err(error)) => Err(error),
            (Ok(()), Ok(())) => Ok(()),
        }
    }

    async fn send_next(
        &self,
        frame: SendFrame<'_>,
        event: AgentEvent,
        native: Option<NativeEventPayload>,
    ) -> SendResult {
        match self.send_next_flow(frame, event, native).await {
            Ok(envelope) => SendResult::Sent(Box::new(envelope)),
            Err(flow) => flow,
        }
    }

    async fn send_next_flow(
        &self,
        frame: SendFrame<'_>,
        event: AgentEvent,
        native: Option<NativeEventPayload>,
    ) -> Result<AgentEventEnvelope, SendResult> {
        let SendFrame {
            session,
            turn_id,
            tx,
            cancel,
            honor_cancel,
        } = frame;
        let envelope = self
            .make_next_envelope(session, Some(turn_id.clone()), event, native)
            .map_err(SendResult::Failed)?;
        match send_envelope(tx, cancel, honor_cancel, envelope.clone()).await {
            SendOutcome::Sent => Ok(envelope),
            SendOutcome::Cancelled => Err(SendResult::Cancelled),
            SendOutcome::Closed => Err(SendResult::Closed),
        }
    }

    fn finish_turn(
        &self,
        session: &AgentSessionHandle,
        turn_id: &TurnId,
        result: Result<(), AgentError>,
    ) {
        let mut state = self.lock();
        state.cancellations.remove(turn_id);
        state
            .pending_permissions
            .retain(|_, pending| &pending.turn_id != turn_id);
        state
            .pending_questions
            .retain(|_, pending| &pending.turn_id != turn_id);
        if let Some(stored) = state.sessions.get_mut(&session.session_id)
            && stored.active_turn.as_ref() == Some(turn_id)
        {
            stored.active_turn = None;
        }
        if let Some(sender) = state.turn_senders.get(turn_id) {
            let _ = sender.send(Some(result.clone()));
        }
        state.turn_senders.remove(turn_id);
        state.turn_results.insert(turn_id.clone(), result);
    }
}

struct SendFrame<'a> {
    session: &'a AgentSessionHandle,
    turn_id: &'a TurnId,
    tx: &'a mpsc::Sender<AgentEventEnvelope>,
    cancel: &'a mut watch::Receiver<bool>,
    honor_cancel: bool,
}

enum SendResult {
    Sent(Box<AgentEventEnvelope>),
    Cancelled,
    Closed,
    Failed(AgentError),
}

enum SendOutcome {
    Sent,
    Cancelled,
    Closed,
}

enum ResponseWait<T> {
    Responded(T),
    Cancelled,
}

async fn wait_cancelled(receiver: &mut watch::Receiver<bool>) {
    if *receiver.borrow() {
        return;
    }
    let _ = receiver.wait_for(|cancelled| *cancelled).await;
}

async fn cancellable_delay(
    receiver: &mut watch::Receiver<bool>,
    honor_cancel: bool,
    delay: Duration,
) -> bool {
    if honor_cancel && *receiver.borrow() {
        return true;
    }
    if delay.is_zero() {
        return false;
    }
    if !honor_cancel {
        tokio::time::sleep(delay).await;
        return false;
    }
    tokio::select! {
        biased;
        _ = wait_cancelled(receiver) => true,
        _ = tokio::time::sleep(delay) => false,
    }
}

async fn send_envelope(
    tx: &mpsc::Sender<AgentEventEnvelope>,
    receiver: &mut watch::Receiver<bool>,
    honor_cancel: bool,
    envelope: AgentEventEnvelope,
) -> SendOutcome {
    if honor_cancel && *receiver.borrow() {
        return SendOutcome::Cancelled;
    }
    if honor_cancel {
        tokio::select! {
            biased;
            _ = wait_cancelled(receiver) => SendOutcome::Cancelled,
            result = tx.send(envelope) => match result {
                Ok(()) => SendOutcome::Sent,
                Err(_) => SendOutcome::Closed,
            },
        }
    } else {
        match tx.send(envelope).await {
            Ok(()) => SendOutcome::Sent,
            Err(_) => SendOutcome::Closed,
        }
    }
}

async fn wait_for_response<T>(
    receiver: &mut watch::Receiver<bool>,
    honor_cancel: bool,
    response: oneshot::Receiver<T>,
) -> ResponseWait<T> {
    if honor_cancel && *receiver.borrow() {
        return ResponseWait::Cancelled;
    }
    if honor_cancel {
        tokio::select! {
            biased;
            _ = wait_cancelled(receiver) => ResponseWait::Cancelled,
            result = response => match result {
                Ok(value) => ResponseWait::Responded(value),
                Err(_) => ResponseWait::Cancelled,
            },
        }
    } else {
        match response.await {
            Ok(value) => ResponseWait::Responded(value),
            Err(_) => ResponseWait::Cancelled,
        }
    }
}

fn terminal_outcome(event: &AgentEvent) -> Option<Result<(), AgentError>> {
    match event {
        AgentEvent::TurnCompleted => Some(Ok(())),
        AgentEvent::TurnCancelled => Some(Ok(())),
        AgentEvent::TurnFailed { error } => Some(Err(error.clone())),
        _ => None,
    }
}

async fn emit_terminal_without_cancel(
    driver: &FakeAgentDriver,
    session: &AgentSessionHandle,
    turn_id: &TurnId,
    event: AgentEvent,
    tx: &mpsc::Sender<AgentEventEnvelope>,
) {
    if let Ok(envelope) = driver.make_next_envelope(session, Some(turn_id.clone()), event, None) {
        let _ = tx.send(envelope).await;
    }
}

#[async_trait]
impl AgentDriver for FakeAgentDriver {
    async fn describe(&self) -> Result<ProviderDescriptor, AgentError> {
        Ok(ProviderDescriptor {
            id: self.config.provider_id.clone(),
            display_name: self.config.display_name.clone(),
            version: self.config.version.clone(),
            transport: self.config.transport,
            binary: self.config.binary.clone(),
        })
    }

    async fn capabilities(
        &self,
        _context: &DriverContext,
    ) -> Result<AgentCapabilities, AgentError> {
        let state = self.lock();
        let mut capabilities = self.config.capabilities.clone();
        if state.shutdown {
            capabilities.available = false;
            capabilities.unavailable_reason = Some("fake driver shut down".into());
        } else if let Some(message) = &state.crashed {
            capabilities.available = false;
            capabilities.unavailable_reason = Some(format!("fake process crashed: {message}"));
        }
        Ok(capabilities)
    }

    async fn start_session(
        &self,
        request: StartSessionRequest,
    ) -> Result<AgentSessionHandle, AgentError> {
        let handle = {
            let mut state = self.lock();
            self.ensure_usable(&state)?;
            if state.sessions.contains_key(&request.context.session_id) {
                return Err(AgentError::with_kind(
                    AgentErrorKind::InvalidState,
                    format!(
                        "session `{}` is already registered with the fake driver",
                        request.context.session_id
                    ),
                ));
            }
            if state
                .sessions
                .values()
                .any(|session| session.handle.agent_session_id == request.agent_session_id)
            {
                return Err(AgentError::with_kind(
                    AgentErrorKind::InvalidState,
                    format!(
                        "agent session `{}` is already registered with the fake driver",
                        request.agent_session_id
                    ),
                ));
            }
            let index = state.next_session;
            state.next_session += 1;
            let native_session_id = format!("fake-native-session-{index}");
            let handle = AgentSessionHandle {
                session_id: request.context.session_id.clone(),
                agent_session_id: request.agent_session_id.clone(),
                provider_id: self.config.provider_id.clone(),
                transport: self.config.transport,
                native_session_id: Some(native_session_id.clone()),
            };
            state.sessions.insert(
                request.context.session_id.clone(),
                FakeSession {
                    handle: handle.clone(),
                    sink: request.event_sink.clone(),
                    config_options: BTreeMap::new(),
                    sequence: 0,
                    active_turn: None,
                },
            );
            handle
        };
        if let Err(error) = self
            .publish_session_event(&handle, AgentEvent::SessionStarted)
            .await
        {
            self.lock().sessions.remove(&handle.session_id);
            return Err(error);
        }
        Ok(handle)
    }

    async fn resume_session(
        &self,
        request: ResumeSessionRequest,
    ) -> Result<AgentSessionHandle, AgentError> {
        if !self.config.allow_resume {
            return Err(AgentError::unsupported(
                "fake driver session resume is disabled",
            ));
        }
        if request.native_session_id.trim().is_empty() {
            return Err(AgentError::with_kind(
                AgentErrorKind::InvalidState,
                "cannot resume a session with an empty native session id",
            ));
        }
        let handle = {
            let mut state = self.lock();
            self.ensure_usable(&state)?;
            if state.sessions.contains_key(&request.context.session_id) {
                return Err(AgentError::with_kind(
                    AgentErrorKind::InvalidState,
                    format!(
                        "session `{}` is already registered with the fake driver",
                        request.context.session_id
                    ),
                ));
            }
            if state
                .sessions
                .values()
                .any(|session| session.handle.agent_session_id == request.agent_session_id)
            {
                return Err(AgentError::with_kind(
                    AgentErrorKind::InvalidState,
                    format!(
                        "agent session `{}` is already registered with the fake driver",
                        request.agent_session_id
                    ),
                ));
            }
            let handle = AgentSessionHandle {
                session_id: request.context.session_id.clone(),
                agent_session_id: request.agent_session_id.clone(),
                provider_id: self.config.provider_id.clone(),
                transport: self.config.transport,
                native_session_id: Some(request.native_session_id.clone()),
            };
            state.sessions.insert(
                request.context.session_id.clone(),
                FakeSession {
                    handle: handle.clone(),
                    sink: request.event_sink.clone(),
                    config_options: BTreeMap::new(),
                    sequence: 0,
                    active_turn: None,
                },
            );
            handle
        };
        if let Err(error) = self
            .publish_session_event(&handle, AgentEvent::SessionResumed)
            .await
        {
            self.lock().sessions.remove(&handle.session_id);
            return Err(error);
        }
        Ok(handle)
    }

    async fn end_session(&self, session: &AgentSessionHandle) -> Result<(), AgentError> {
        let active_turn = {
            let state = self.lock();
            let Some(existing) = state.sessions.get(&session.session_id) else {
                return Ok(());
            };
            existing.active_turn.clone()
        };
        if let Some(turn_id) = active_turn {
            let state = self.lock();
            if let Some(cancel) = state.cancellations.get(&turn_id) {
                cancel.cancel();
            }
        }
        let _ = self
            .publish_session_event(session, AgentEvent::SessionEnded)
            .await;
        let prefix = session.session_id.as_str().to_string();
        let mut state = self.lock();
        state.sessions.remove(&session.session_id);
        state
            .pending_permissions
            .retain(|(session_id, _), _| session_id != &prefix);
        state
            .pending_questions
            .retain(|(session_id, _), _| session_id != &prefix);
        Ok(())
    }

    async fn send_message(
        &self,
        session: &AgentSessionHandle,
        request: SendMessageRequest,
    ) -> Result<TurnHandle, AgentError> {
        let (turn_handle, script, cancel_rx) = {
            let mut state = self.lock();
            self.ensure_usable(&state)?;
            let (active, stored_handle) = {
                let stored = state.sessions.get_mut(&session.session_id).ok_or_else(|| {
                    AgentError::with_kind(
                        AgentErrorKind::InvalidState,
                        format!("unknown fake session `{}`", session.session_id),
                    )
                })?;
                if stored_handle_mismatch(&stored.handle, session) {
                    return Err(AgentError::with_kind(
                        AgentErrorKind::InvalidState,
                        "session handle does not match the active fake session",
                    ));
                }
                if let Some(active) = &stored.active_turn {
                    return Err(AgentError::with_kind(
                        AgentErrorKind::InvalidState,
                        format!(
                            "session `{}` already has active turn `{active}`",
                            session.session_id
                        ),
                    ));
                }
                (stored.active_turn.is_some(), stored.handle.clone())
            };
            let _ = active;
            if state.turn_results.contains_key(&request.turn_id)
                || state.turn_senders.contains_key(&request.turn_id)
            {
                return Err(AgentError::with_kind(
                    AgentErrorKind::InvalidState,
                    format!("turn `{}` already exists", request.turn_id),
                ));
            }
            let script = state
                .scripts
                .pop_front()
                .or_else(|| state.default_script.clone())
                .unwrap_or_default();
            let (cancel, cancel_rx) = TurnCancel::new();
            state.cancellations.insert(request.turn_id.clone(), cancel);
            let (sender, _) = watch::channel(None);
            state.turn_senders.insert(request.turn_id.clone(), sender);
            if let Some(stored) = state.sessions.get_mut(&session.session_id) {
                stored.active_turn = Some(request.turn_id.clone());
            }
            let handle = TurnHandle {
                turn_id: request.turn_id.clone(),
                session_id: stored_handle.session_id,
                agent_session_id: stored_handle.agent_session_id,
            };
            (handle, script, cancel_rx)
        };

        let driver = self.clone();
        let session_for_task = session.clone();
        let turn_id_for_task = turn_handle.turn_id.clone();
        let task = tokio::spawn(async move {
            let mut cancel_rx = cancel_rx;
            let result = driver
                .execute_script(&session_for_task, &turn_id_for_task, script, &mut cancel_rx)
                .await;
            driver.finish_turn(&session_for_task, &turn_id_for_task, result);
        });
        self.lock()
            .task_handles
            .insert(turn_handle.turn_id.clone(), task);
        Ok(turn_handle)
    }

    async fn cancel_turn(
        &self,
        session: &AgentSessionHandle,
        turn: &TurnHandle,
    ) -> Result<(), AgentError> {
        let state = self.lock();
        if turn.session_id != session.session_id
            || turn.agent_session_id != session.agent_session_id
        {
            return Err(AgentError::with_kind(
                AgentErrorKind::InvalidState,
                "turn handle does not belong to the supplied session handle",
            ));
        }
        if let Some(cancel) = state.cancellations.get(&turn.turn_id) {
            cancel.cancel();
            return Ok(());
        }
        if state.turn_results.contains_key(&turn.turn_id) {
            return Ok(());
        }
        Err(AgentError::with_kind(
            AgentErrorKind::InvalidState,
            format!("unknown turn `{}`", turn.turn_id),
        ))
    }

    async fn respond_permission(
        &self,
        session: &AgentSessionHandle,
        request_id: &str,
        decision: PermissionDecision,
        provider_option_id: Option<String>,
    ) -> Result<(), AgentError> {
        let mut state = self.lock();
        if state.shutdown {
            return Err(AgentError::with_kind(
                AgentErrorKind::InvalidState,
                "fake agent driver has been shut down",
            ));
        }
        let key = (
            session.session_id.as_str().to_string(),
            request_id.to_string(),
        );
        let pending = state.pending_permissions.remove(&key).ok_or_else(|| {
            AgentError::with_kind(
                AgentErrorKind::InvalidState,
                format!("no pending permission request `{request_id}`"),
            )
        })?;
        state.permission_responses.push(FakePermissionResponse {
            session_id: session.session_id.clone(),
            request_id: request_id.to_string(),
            decision: decision.clone(),
            provider_option_id,
        });
        drop(state);
        let _ = pending.sender.send(decision);
        Ok(())
    }

    async fn respond_question(
        &self,
        session: &AgentSessionHandle,
        response: QuestionResponse,
    ) -> Result<(), AgentError> {
        let mut state = self.lock();
        if state.shutdown {
            return Err(AgentError::with_kind(
                AgentErrorKind::InvalidState,
                "fake agent driver has been shut down",
            ));
        }
        let key = (
            session.session_id.as_str().to_string(),
            response.id.as_str().to_string(),
        );
        let pending = state.pending_questions.remove(&key).ok_or_else(|| {
            AgentError::with_kind(
                AgentErrorKind::InvalidState,
                format!("no pending question request `{}`", response.id),
            )
        })?;
        state.question_responses.push(FakeQuestionResponse {
            session_id: session.session_id.clone(),
            response: response.clone(),
        });
        drop(state);
        let _ = pending.sender.send(response);
        Ok(())
    }

    async fn set_config(
        &self,
        session: &AgentSessionHandle,
        request: SetConfigRequest,
    ) -> Result<ConfigSnapshot, AgentError> {
        let mut state = self.lock();
        self.ensure_usable(&state)?;
        let stored = state.sessions.get_mut(&session.session_id).ok_or_else(|| {
            AgentError::with_kind(
                AgentErrorKind::InvalidState,
                format!("unknown fake session `{}`", session.session_id),
            )
        })?;
        if let Some(model) = request.model {
            match model {
                Some(model) => {
                    stored.config_options.insert("model".into(), model);
                }
                None => {
                    stored.config_options.remove("model");
                }
            }
        }
        if let Some(effort) = request.effort {
            match effort {
                Some(effort) => {
                    stored.config_options.insert("effort".into(), effort);
                }
                None => {
                    stored.config_options.remove("effort");
                }
            }
        }
        for (key, value) in request.options {
            stored.config_options.insert(key, value);
        }
        let options = stored
            .config_options
            .iter()
            .map(|(id, current)| ConfigOption {
                id: id.clone(),
                name: id.clone(),
                current: Some(current.clone()),
                choices: Vec::new(),
            })
            .collect();
        Ok(ConfigSnapshot { options })
    }

    async fn shutdown(&self) -> Result<(), AgentError> {
        {
            let mut state = self.lock();
            if state.shutdown {
                return Ok(());
            }
            state.shutdown = true;
            for cancel in state.cancellations.values() {
                cancel.cancel();
            }
        }

        let handles: Vec<tokio::task::JoinHandle<()>> = {
            let mut state = self.lock();
            state
                .task_handles
                .drain()
                .map(|(_, handle)| handle)
                .collect()
        };
        for mut handle in handles {
            tokio::select! {
                _ = &mut handle => {}
                _ = tokio::time::sleep(Duration::from_millis(500)) => {
                    handle.abort();
                }
            }
        }

        {
            let mut state = self.lock();
            state.pending_permissions.clear();
            state.pending_questions.clear();
            let cancelled =
                AgentError::with_kind(AgentErrorKind::Cancelled, "fake agent driver shut down");
            for (_, sender) in state.turn_senders.drain() {
                let _ = sender.send(Some(Err(cancelled.clone())));
            }
            for session in state.sessions.values_mut() {
                session.active_turn = None;
            }
        }

        let sessions: Vec<AgentSessionHandle> = {
            let state = self.lock();
            state
                .sessions
                .values()
                .map(|session| session.handle.clone())
                .collect()
        };
        for session in sessions {
            let _ = self
                .publish_session_event(&session, AgentEvent::SessionEnded)
                .await;
        }

        Ok(())
    }
}

fn stored_handle_mismatch(stored: &AgentSessionHandle, supplied: &AgentSessionHandle) -> bool {
    stored.session_id != supplied.session_id
        || stored.agent_session_id != supplied.agent_session_id
        || stored.provider_id != supplied.provider_id
}

/// Convenience permission request with standard allow/deny options.
pub fn fake_permission_request(
    session_id: impl Into<SessionId>,
    agent_session_id: impl Into<AgentSessionRecordId>,
    turn_id: impl Into<TurnId>,
    provider_id: impl Into<ProviderId>,
    request_id: impl Into<String>,
    title: impl Into<String>,
) -> PermissionRequest {
    let request_id = request_id.into();
    let option = |id: &str, label: &str, kind: PermissionOptionKind| PermissionOption {
        id: id.to_string(),
        label: label.to_string(),
        kind,
        provider_option_id: Some(id.to_string()),
        description: None,
    };
    PermissionRequest {
        id: InteractionId::new(request_id),
        session_id: session_id.into(),
        agent_session_id: agent_session_id.into(),
        turn_id: turn_id.into(),
        provider_id: provider_id.into(),
        kind: PermissionKind::Tool,
        title: title.into(),
        description: None,
        resource: None,
        command: None,
        options: vec![
            option("allow_once", "Allow once", PermissionOptionKind::AllowOnce),
            option(
                "allow_always",
                "Allow always",
                PermissionOptionKind::AllowAlways,
            ),
            option("deny_once", "Deny", PermissionOptionKind::RejectOnce),
        ],
        expires_at: None,
    }
}

/// Convenience question request for contract tests.
pub fn fake_question_request(
    session_id: impl Into<SessionId>,
    agent_session_id: impl Into<AgentSessionRecordId>,
    turn_id: impl Into<TurnId>,
    provider_id: impl Into<ProviderId>,
    request_id: impl Into<String>,
    title: impl Into<String>,
    questions: Vec<UserQuestion>,
) -> QuestionRequest {
    QuestionRequest {
        id: InteractionId::new(request_id.into()),
        session_id: session_id.into(),
        agent_session_id: agent_session_id.into(),
        turn_id: turn_id.into(),
        provider_id: provider_id.into(),
        title: title.into(),
        questions,
        expires_at: None,
    }
}

/// A user question helper with a couple of choices.
pub fn fake_user_question(
    id: impl Into<String>,
    question: impl Into<String>,
    options: &[&str],
) -> UserQuestion {
    UserQuestion {
        id: id.into(),
        header: None,
        question: question.into(),
        options: options
            .iter()
            .map(|label| QuestionOption {
                label: (*label).to_string(),
                description: None,
            })
            .collect(),
        multi_select: false,
        is_other: false,
        is_secret: false,
    }
}

/// Simple thread-safe [`AgentEventSink`] that records every published envelope.
#[derive(Default)]
pub struct RecordingEventSink {
    state: Mutex<RecordingSinkState>,
}

#[derive(Default)]
struct RecordingSinkState {
    events: Vec<AgentEventEnvelope>,
    delay: Option<Duration>,
    fail_after: Option<usize>,
}

impl RecordingEventSink {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_delay(delay: Duration) -> Self {
        let sink = Self::new();
        sink.set_delay(Some(delay));
        sink
    }

    pub fn set_delay(&self, delay: Option<Duration>) {
        self.lock().delay = delay;
    }

    pub fn set_fail_after(&self, count: Option<usize>) {
        self.lock().fail_after = count;
    }

    fn lock(&self) -> MutexGuard<'_, RecordingSinkState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn events(&self) -> Vec<AgentEventEnvelope> {
        self.lock().events.clone()
    }

    pub fn len(&self) -> usize {
        self.lock().events.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn take_events(&self) -> Vec<AgentEventEnvelope> {
        std::mem::take(&mut self.lock().events)
    }

    pub fn clear(&self) {
        self.lock().events.clear();
    }
}

#[async_trait]
impl AgentEventSink for RecordingEventSink {
    async fn publish(&self, event: AgentEventEnvelope) -> Result<(), AgentError> {
        let delay = self.lock().delay;
        if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
        }
        let mut state = self.lock();
        if let Some(fail_after) = state.fail_after
            && state.events.len() >= fail_after
        {
            return Err(AgentError::new("fake event sink configured to fail"));
        }
        state.events.push(event);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use larkline_kernel::domain::agent_event::MessageRole;
    use larkline_kernel::domain::{ConversationScopeId, ProfileId, RunPermissions, WorkspaceId};

    fn context(session: &str) -> DriverContext {
        DriverContext {
            profile_id: ProfileId::from("profile"),
            conversation_id: ConversationScopeId::from("conversation"),
            session_id: SessionId::from(session),
            workspace_id: WorkspaceId::from("workspace"),
            cwd: std::env::temp_dir(),
            display_locale: larkline_i18n::DisplayLocale::default(),
        }
    }

    fn start_request(ctx: DriverContext, sink: Arc<dyn AgentEventSink>) -> StartSessionRequest {
        let cwd = ctx.cwd.clone();
        let agent_session_id = AgentSessionRecordId::new(format!("agent-{}", ctx.session_id));
        StartSessionRequest {
            context: ctx,
            agent_session_id,
            cwd,
            model: None,
            effort: None,
            permissions: RunPermissions::default(),
            event_sink: sink,
        }
    }

    async fn start(
        driver: &FakeAgentDriver,
        session: &str,
    ) -> (AgentSessionHandle, Arc<RecordingEventSink>) {
        let sink = Arc::new(RecordingEventSink::default());
        let handle = driver
            .start_session(start_request(context(session), sink.clone()))
            .await
            .unwrap();
        (handle, sink)
    }

    async fn wait_until(timeout: Duration, mut condition: impl FnMut() -> bool) {
        let deadline = tokio::time::Instant::now() + timeout;
        while !condition() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "condition not reached within {timeout:?}"
            );
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    fn message_request(turn_id: &str, text: &str) -> SendMessageRequest {
        SendMessageRequest {
            turn_id: TurnId::from(turn_id),
            message_id: None,
            idempotency_key: format!("key-{turn_id}"),
            content: vec![ContentBlock::text(text)],
        }
    }

    fn event_kinds(events: &[AgentEventEnvelope]) -> Vec<&'static str> {
        events
            .iter()
            .map(|envelope| match &envelope.event {
                AgentEvent::SessionStarted => "session_started",
                AgentEvent::SessionResumed => "session_resumed",
                AgentEvent::SessionEnded => "session_ended",
                AgentEvent::TurnStarted => "turn_started",
                AgentEvent::TurnCompleted => "turn_completed",
                AgentEvent::TurnFailed { .. } => "turn_failed",
                AgentEvent::TurnCancelled => "turn_cancelled",
                AgentEvent::MessageStarted { .. } => "message_started",
                AgentEvent::TextDelta { .. } => "text_delta",
                AgentEvent::ThinkingDelta { .. } => "thinking_delta",
                AgentEvent::MessageCompleted { .. } => "message_completed",
                AgentEvent::ToolStarted { .. } => "tool_started",
                AgentEvent::ToolOutput { .. } => "tool_output",
                AgentEvent::ToolCompleted { .. } => "tool_completed",
                AgentEvent::PermissionRequested { .. } => "permission_requested",
                AgentEvent::QuestionRequested { .. } => "question_requested",
                AgentEvent::PlanUpdated { .. } => "plan_updated",
                AgentEvent::DiffUpdated { .. } => "diff_updated",
                AgentEvent::ConfigOptionsUpdated { .. } => "config_options_updated",
                AgentEvent::UsageUpdated { .. } => "usage_updated",
                AgentEvent::Notice { .. } => "notice",
                AgentEvent::SubagentUpdated { .. } => "subagent_updated",
                AgentEvent::Native => "native",
            })
            .collect()
    }

    #[tokio::test]
    async fn descriptor_and_capabilities() {
        let driver = FakeAgentDriver::with_kind(AgentKind::Codex)
            .with_version(Some("9.9.9".into()))
            .with_binary("/opt/fake-codex");
        let descriptor = driver.describe().await.unwrap();
        assert_eq!(descriptor.id, ProviderId::from("codex"));
        assert_eq!(descriptor.version.as_deref(), Some("9.9.9"));
        assert_eq!(descriptor.transport, AgentTransport::NativeStdio);
        assert_eq!(descriptor.binary, PathBuf::from("/opt/fake-codex"));

        let capabilities = driver.capabilities(&context("s")).await.unwrap();
        assert_eq!(capabilities.agent, AgentKind::Codex);
        assert!(capabilities.available);
        assert!(capabilities.streaming);
        assert!(capabilities.permission_requests);
        assert!(capabilities.user_questions);
    }

    #[tokio::test]
    async fn session_create_and_resume() {
        let driver = FakeAgentDriver::new();
        let sink = Arc::new(RecordingEventSink::default());
        let handle = driver
            .start_session(start_request(context("session-1"), sink.clone()))
            .await
            .unwrap();
        assert_eq!(handle.session_id, SessionId::from("session-1"));
        assert_eq!(
            handle.agent_session_id,
            AgentSessionRecordId::from("agent-session-1")
        );
        assert_eq!(handle.provider_id, ProviderId::from("fake"));
        assert!(driver.has_session(&handle.session_id));
        assert!(handle.native_session_id.is_some());
        assert_eq!(event_kinds(&sink.events()), vec!["session_started"]);

        let resume_sink = Arc::new(RecordingEventSink::default());
        let resumed = driver
            .resume_session(ResumeSessionRequest {
                context: context("session-2"),
                agent_session_id: AgentSessionRecordId::from("old-agent-session"),
                native_session_id: "native-xyz".into(),
                cwd: std::env::temp_dir(),
                model: Some("model".into()),
                effort: Some("high".into()),
                permissions: RunPermissions::default(),
                event_sink: resume_sink.clone(),
            })
            .await
            .unwrap();
        assert_eq!(resumed.native_session_id.as_deref(), Some("native-xyz"));
        assert_eq!(
            resumed.agent_session_id,
            AgentSessionRecordId::from("old-agent-session")
        );
        assert_eq!(event_kinds(&resume_sink.events()), vec!["session_resumed"]);
        assert_eq!(driver.session_count(), 2);

        let disabled = FakeAgentDriver::new().with_allow_resume(false);
        let err = disabled
            .resume_session(ResumeSessionRequest {
                context: context("session-3"),
                agent_session_id: AgentSessionRecordId::from("old"),
                native_session_id: "native".into(),
                cwd: std::env::temp_dir(),
                model: None,
                effort: None,
                permissions: RunPermissions::default(),
                event_sink: Arc::new(RecordingEventSink::default()),
            })
            .await
            .unwrap_err();
        assert_eq!(err.kind, Some(AgentErrorKind::Unsupported));
    }

    #[tokio::test]
    async fn prompt_text_stream_tool_lifecycle_and_completion() {
        let driver = FakeAgentDriver::new();
        let (session, sink) = start(&driver, "s").await;
        driver.push_script(
            FakeTurnScript::new()
                .emit(AgentEvent::MessageStarted {
                    message_id: Some("m1".into()),
                    role: MessageRole::Assistant,
                })
                .text("Hel")
                .text("lo")
                .tool(
                    FakeToolScript::new("call-1", "read_file")
                        .with_input(serde_json::json!({"path": "/tmp/x"}))
                        .with_output("contents"),
                )
                .emit(AgentEvent::MessageCompleted {
                    message_id: Some("m1".into()),
                })
                .emit(AgentEvent::UsageUpdated {
                    usage: larkline_kernel::domain::agent_event::UsageInfo {
                        input_tokens: Some(3),
                        output_tokens: Some(4),
                        cached_input_tokens: None,
                        reasoning_output_tokens: None,
                        cost_usd: None,
                    },
                }),
        );
        let turn = driver
            .send_message(&session, message_request("turn-1", "hello"))
            .await
            .unwrap();
        driver.wait_for_turn(&turn).await.unwrap();

        let events = sink.events();
        assert_eq!(
            event_kinds(&events),
            vec![
                "session_started",
                "turn_started",
                "message_started",
                "text_delta",
                "text_delta",
                "tool_started",
                "tool_output",
                "tool_completed",
                "message_completed",
                "usage_updated",
                "turn_completed",
            ]
        );
        let texts: Vec<_> = events
            .iter()
            .filter_map(|envelope| match &envelope.event {
                AgentEvent::TextDelta { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(texts, vec!["Hel", "lo"]);
        assert!(
            events.iter().all(
                |event| event.turn_id.as_ref().map(TurnId::as_str) != Some("turn-1")
                    || event.session_id == session.session_id
            )
        );
        assert_eq!(driver.turn_result(&turn.turn_id), Some(Ok(())));
    }

    #[tokio::test]
    async fn permission_request_waits_for_response() {
        let driver = FakeAgentDriver::new();
        let (session, sink) = start(&driver, "s").await;
        let request = fake_permission_request(
            session.session_id.clone(),
            session.agent_session_id.clone(),
            TurnId::from("turn-1"),
            driver.config().provider_id,
            "perm-1",
            "Run a command",
        );
        driver.push_script(
            FakeTurnScript::new()
                .permission(request.clone(), true)
                .text("continued"),
        );
        let turn = driver
            .send_message(&session, message_request("turn-1", "go"))
            .await
            .unwrap();
        wait_until(Duration::from_secs(1), || {
            driver.pending_permission_count() == 1
        })
        .await;
        assert!(sink.events().iter().any(|event| matches!(
            &event.event,
            AgentEvent::PermissionRequested { request } if request.id == request_id("perm-1")
        )));
        driver
            .respond_permission(
                &session,
                "perm-1",
                PermissionDecision::AllowOnce,
                Some("allow_once".into()),
            )
            .await
            .unwrap();
        driver.wait_for_turn(&turn).await.unwrap();
        assert_eq!(driver.pending_permission_count(), 0);
        assert_eq!(driver.permission_responses().len(), 1);
        assert_eq!(
            driver.permission_responses()[0].decision,
            PermissionDecision::AllowOnce
        );
        assert_eq!(
            event_kinds(&sink.events()),
            vec![
                "session_started",
                "turn_started",
                "permission_requested",
                "text_delta",
                "turn_completed"
            ]
        );

        // Responding twice / to an unknown request fails.
        assert!(
            driver
                .respond_permission(&session, "perm-1", PermissionDecision::DenyOnce, None)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn question_request_waits_for_response() {
        let driver = FakeAgentDriver::new();
        let (session, sink) = start(&driver, "s").await;
        let request = fake_question_request(
            session.session_id.clone(),
            session.agent_session_id.clone(),
            TurnId::from("turn-1"),
            driver.config().provider_id,
            "q-1",
            "Choose",
            vec![fake_user_question("q", "Which one?", &["A", "B"])],
        );
        driver.push_script(FakeTurnScript::new().question(request, true).text("done"));
        let turn = driver
            .send_message(&session, message_request("turn-1", "ask me"))
            .await
            .unwrap();
        wait_until(Duration::from_secs(1), || {
            driver.pending_question_count() == 1
        })
        .await;
        let response = QuestionResponse {
            id: InteractionId::new("q-1"),
            answers: vec![larkline_kernel::domain::interaction::QuestionAnswer {
                question_id: "q".into(),
                answers: vec!["B".into()],
            }],
        };
        driver.respond_question(&session, response).await.unwrap();
        driver.wait_for_turn(&turn).await.unwrap();
        assert_eq!(driver.pending_question_count(), 0);
        assert_eq!(driver.question_responses().len(), 1);
        assert_eq!(
            event_kinds(&sink.events()),
            vec![
                "session_started",
                "turn_started",
                "question_requested",
                "text_delta",
                "turn_completed"
            ]
        );
    }

    #[tokio::test]
    async fn cancel_honors_cancellation_and_stops_script() {
        let driver = FakeAgentDriver::new();
        let (session, sink) = start(&driver, "s").await;
        driver.push_script(
            FakeTurnScript::new()
                .delay(Duration::from_secs(10))
                .text("must not appear"),
        );
        let turn = driver
            .send_message(&session, message_request("turn-1", "slow"))
            .await
            .unwrap();
        wait_until(Duration::from_secs(1), || {
            sink.events()
                .iter()
                .any(|event| matches!(event.event, AgentEvent::TurnStarted))
        })
        .await;
        let started = tokio::time::Instant::now();
        driver.cancel_turn(&session, &turn).await.unwrap();
        driver.wait_for_turn(&turn).await.unwrap();
        assert!(started.elapsed() < Duration::from_secs(1));
        let kinds = event_kinds(&sink.events());
        assert!(kinds.contains(&"turn_cancelled"));
        assert!(!kinds.contains(&"text_delta"));
        assert!(!kinds.contains(&"turn_completed"));
    }

    #[tokio::test]
    async fn failure_and_crash_are_reported() {
        let driver = FakeAgentDriver::new();
        let (session, sink) = start(&driver, "s").await;
        driver.push_script(
            FakeTurnScript::new()
                .fail(AgentError::with_kind(AgentErrorKind::Protocol, "bad frame")),
        );
        let turn = driver
            .send_message(&session, message_request("turn-fail", "x"))
            .await
            .unwrap();
        let err = driver.wait_for_turn(&turn).await.unwrap_err();
        assert_eq!(err.kind, Some(AgentErrorKind::Protocol));
        assert_eq!(
            event_kinds(&sink.events()),
            vec!["session_started", "turn_started", "turn_failed"]
        );

        let (crash_session, crash_sink) = start(&driver, "s2").await;
        driver.push_script(FakeTurnScript::new().crash("segfault"));
        let crash_turn = driver
            .send_message(&crash_session, message_request("turn-crash", "x"))
            .await
            .unwrap();
        let err = driver.wait_for_turn(&crash_turn).await.unwrap_err();
        assert_eq!(err.kind, Some(AgentErrorKind::ProcessExited));
        assert!(driver.is_crashed());
        assert_eq!(driver.crash_message().as_deref(), Some("segfault"));
        let kinds = event_kinds(&crash_sink.events());
        assert!(kinds.contains(&"turn_failed"));
        assert!(
            driver
                .send_message(&crash_session, message_request("turn-after-crash", "x"))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn json_rpc_timeout_and_unknown_event() {
        let driver = FakeAgentDriver::new();
        let (session, sink) = start(&driver, "s").await;
        driver.push_script(
            FakeTurnScript::new()
                .unknown("acp", "custom/thing", serde_json::json!({"x": 1}))
                .json_rpc_timeout("no response"),
        );
        let turn = driver
            .send_message(&session, message_request("turn-1", "x"))
            .await
            .unwrap();
        let err = driver.wait_for_turn(&turn).await.unwrap_err();
        assert_eq!(err.kind, Some(AgentErrorKind::RequestTimeout));
        let events = sink.events();
        let native = events
            .iter()
            .find(|envelope| matches!(envelope.event, AgentEvent::Native))
            .expect("native event");
        assert_eq!(native.native.as_ref().unwrap().event_type, "custom/thing");
        assert_eq!(native.native.as_ref().unwrap().protocol, "acp");
        assert!(events.iter().any(|envelope| matches!(
            &envelope.event,
            AgentEvent::TurnFailed { error } if error.kind == Some(AgentErrorKind::RequestTimeout)
        )));
    }

    #[tokio::test]
    async fn duplicate_and_out_of_order_events_are_published() {
        let driver = FakeAgentDriver::new();
        let (session, sink) = start(&driver, "s").await;
        driver.push_script(
            FakeTurnScript::new()
                .text("one")
                .duplicate_last()
                .out_of_order(AgentEvent::TextDelta {
                    message_id: None,
                    text: "stale".into(),
                })
                .text("two"),
        );
        let turn = driver
            .send_message(&session, message_request("turn-1", "x"))
            .await
            .unwrap();
        driver.wait_for_turn(&turn).await.unwrap();
        let events = sink.events();
        let deltas: Vec<_> = events
            .iter()
            .filter(|envelope| matches!(envelope.event, AgentEvent::TextDelta { .. }))
            .collect();
        assert_eq!(deltas.len(), 4);
        assert_eq!(deltas[0].event_id, deltas[1].event_id, "duplicate envelope");
        assert_eq!(deltas[0].sequence, deltas[1].sequence);
        assert!(
            deltas[2].sequence <= deltas[1].sequence,
            "out-of-order sequence should be stale"
        );
        assert!(deltas[3].sequence > deltas[1].sequence);
    }

    #[tokio::test]
    async fn slow_sink_and_small_capacity_preserve_all_events_in_order() {
        let driver = FakeAgentDriver::new().with_channel_capacity(1);
        let sink = Arc::new(RecordingEventSink::with_delay(Duration::from_millis(2)));
        let session = driver
            .start_session(start_request(context("s"), sink.clone()))
            .await
            .unwrap();
        let script = FakeTurnScript::new()
            .with_channel_capacity(1)
            .text_deltas((0..10).map(|index| format!("chunk-{index}")));
        driver.push_script(script);
        let turn = driver
            .send_message(&session, message_request("turn-1", "x"))
            .await
            .unwrap();
        driver.wait_for_turn(&turn).await.unwrap();
        let events = sink.events();
        let texts: Vec<String> = events
            .iter()
            .filter_map(|envelope| match &envelope.event {
                AgentEvent::TextDelta { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(texts.len(), 10);
        for (index, text) in texts.iter().enumerate() {
            assert_eq!(text, &format!("chunk-{index}"));
        }
        let sequences: Vec<u64> = events.iter().map(|event| event.sequence).collect();
        let mut sorted = sequences.clone();
        sorted.sort_unstable();
        assert_eq!(sequences, sorted);
    }

    #[tokio::test]
    async fn sink_failure_surfaces_as_turn_failure() {
        let driver = FakeAgentDriver::new();
        let sink = Arc::new(RecordingEventSink::default());
        sink.set_fail_after(Some(1));
        let session = driver
            .start_session(start_request(context("s"), sink.clone()))
            .await
            .unwrap();
        driver.push_script(FakeTurnScript::new().text("hello"));
        let turn = driver
            .send_message(&session, message_request("turn-1", "x"))
            .await
            .unwrap();
        let error = driver.wait_for_turn(&turn).await.unwrap_err();
        assert!(error.message.contains("sink configured to fail"));
    }

    #[tokio::test]
    async fn shutdown_cancels_turns_and_rejects_new_work() {
        let driver = FakeAgentDriver::new();
        let (session, _sink) = start(&driver, "s").await;
        driver.push_script(FakeTurnScript::new().delay(Duration::from_secs(10)));
        let turn = driver
            .send_message(&session, message_request("turn-1", "x"))
            .await
            .unwrap();
        driver.shutdown().await.unwrap();
        assert!(driver.is_shutdown());
        assert!(driver.wait_for_turn(&turn).await.is_ok());
        assert!(
            driver
                .start_session(start_request(
                    context("s2"),
                    Arc::new(RecordingEventSink::default())
                ))
                .await
                .is_err()
        );
        assert!(
            driver
                .send_message(&session, message_request("turn-2", "x"))
                .await
                .is_err()
        );
        // Idempotent shutdown.
        driver.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn set_config_updates_and_returns_options() {
        let driver = FakeAgentDriver::new();
        let (session, _sink) = start(&driver, "s").await;
        let mut request = SetConfigRequest {
            model: Some(Some("model-a".into())),
            ..SetConfigRequest::default()
        };
        request.options.insert("mode".into(), "plan".into());
        let snapshot = driver.set_config(&session, request).await.unwrap();
        assert_eq!(snapshot.options.len(), 2);
        let mode = snapshot
            .options
            .iter()
            .find(|option| option.id == "mode")
            .expect("mode option");
        assert_eq!(mode.current.as_deref(), Some("plan"));
        let model = snapshot
            .options
            .iter()
            .find(|option| option.id == "model")
            .expect("model option");
        assert_eq!(model.current.as_deref(), Some("model-a"));
    }

    #[tokio::test]
    async fn scripts_queue_and_defaults() {
        let driver = FakeAgentDriver::new();
        let (session, sink) = start(&driver, "s").await;
        driver.push_script(FakeTurnScript::new().text("first"));
        driver.set_default_script(Some(FakeTurnScript::new().text("default")));
        assert_eq!(driver.pending_script_count(), 1);
        let first = driver
            .send_message(&session, message_request("t1", "x"))
            .await
            .unwrap();
        driver.wait_for_turn(&first).await.unwrap();
        let second = driver
            .send_message(&session, message_request("t2", "x"))
            .await
            .unwrap();
        driver.wait_for_turn(&second).await.unwrap();
        let texts: Vec<_> = sink
            .events()
            .iter()
            .filter_map(|envelope| match &envelope.event {
                AgentEvent::TextDelta { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(texts, vec!["first", "default"]);
    }

    #[tokio::test]
    async fn ignore_cancel_lets_turn_finish() {
        let driver = FakeAgentDriver::new();
        let (session, sink) = start(&driver, "s").await;
        driver.push_script(
            FakeTurnScript::new()
                .with_ignore_cancel(true)
                .delay(Duration::from_millis(20))
                .text("done"),
        );
        let turn = driver
            .send_message(&session, message_request("t1", "x"))
            .await
            .unwrap();
        driver.cancel_turn(&session, &turn).await.unwrap();
        driver.wait_for_turn(&turn).await.unwrap();
        assert!(event_kinds(&sink.events()).contains(&"text_delta"));
        assert!(!event_kinds(&sink.events()).contains(&"turn_cancelled"));
    }

    #[test]
    fn helpers_build_requests() {
        let request = fake_permission_request("s", "a", "t", "p", "id", "Title");
        assert_eq!(request.id.as_str(), "id");
        assert_eq!(request.options.len(), 3);
        let question = fake_question_request(
            "s",
            "a",
            "t",
            "p",
            "q",
            "Title",
            vec![fake_user_question("q1", "Which?", &["A"])],
        );
        assert_eq!(question.questions.len(), 1);
        assert_eq!(question.questions[0].options.len(), 1);
    }

    fn request_id(value: &str) -> InteractionId {
        InteractionId::new(value)
    }

    // Trait-object usability check used by pipeline tests.
    #[allow(dead_code)]
    fn _driver_is_object_safe(driver: Arc<dyn AgentDriver>) -> Arc<dyn AgentDriver> {
        let counter = AtomicUsize::new(0);
        counter.fetch_add(1, Ordering::Relaxed);
        driver
    }
}
