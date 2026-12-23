//! Native (stdio / JSONL) provider driver infrastructure.
//!
//! Claude Code and Codex speak line-oriented native protocols. The legacy
//! `agent_runner` loop remains for the existing run pipeline; the unified
//! [`AgentDriver`] port is implemented here on top of a small process
//! supervisor that keeps stdout reading and stdin writing decoupled. That
//! separation lets a permission/question response or a cancel request be
//! delivered while the next line is still being read.
//!
//! Provider-specific CLI arguments, mode selection and event parsers live in
//! `claude`, `codex` and `omp`; this module owns only process lifecycle,
//! session state, turn tracking and unified event publishing.

pub mod claude;
pub mod codex;
pub mod omp;

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{Mutex, mpsc, oneshot};

use larkline_core::AgentKind;
use larkline_core::domain::AgentCapabilities;
use larkline_core::domain::AgentError;
use larkline_core::domain::agent_event::{
    AgentEvent as UnifiedEvent, AgentEventEnvelope, ConfigOption, ConfigOptionChoice, ContentBlock,
    ImageSource, NativeEventPayload,
};
use larkline_core::domain::error::AgentErrorKind;
use larkline_core::domain::event::{
    AgentEvent as LegacyEvent, PermissionResponse, QuestionAnswer, TerminationReason,
};
use larkline_core::domain::ids::{AgentSessionRecordId, EventId, ProviderId, SessionId, TurnId};
use larkline_core::domain::permission::{
    AccessMode, ClaudePermissionMode, RunPermissions, SandboxMode,
};
use larkline_core::domain::runtime::{AgentTransport, ProviderDescriptor};
use larkline_core::ports::agent_driver::{
    AgentDriver, AgentEventSink, AgentSessionHandle, ConfigSnapshot, DriverContext,
    ResumeSessionRequest, SendMessageRequest, SetConfigRequest, StartSessionRequest, TurnHandle,
};
use larkline_kernel::domain::interaction::{PermissionDecision, QuestionResponse};

use crate::claude::ClaudeStreamTranslator;
use crate::codex::{CodexFinishReason, CodexJsonlTranslator};
use crate::event_map::{EventMapContext, EventMapper};
use chrono::Utc;

// ---------------------------------------------------------------------------
// Shared prompt / content rendering
// ---------------------------------------------------------------------------

/// Text + image paths extracted from unified outbound content blocks.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RenderedPrompt {
    pub text: String,
    pub images: Vec<String>,
}

/// Render unified content blocks into the plain-text prompt expected by
/// native CLIs, collecting local image paths for providers that accept them.
pub fn render_prompt(blocks: &[ContentBlock]) -> RenderedPrompt {
    let mut segments = Vec::new();
    let mut images = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Text { text } => {
                if !text.is_empty() {
                    segments.push(text.clone());
                }
            }
            ContentBlock::Image { source, .. } => match source {
                ImageSource::File { path, .. } => {
                    images.push(path.clone());
                    segments.push(format!("[image: {path}]"));
                }
                ImageSource::Url { url } => {
                    segments.push(format!("[image: {url}]"));
                }
                ImageSource::Base64 { media_type, .. } => {
                    segments.push(format!("[image: base64 {media_type}]"));
                }
            },
            ContentBlock::Resource { uri, mime_type } => {
                let suffix = mime_type
                    .as_deref()
                    .map(|value| format!(" ({value})"))
                    .unwrap_or_default();
                segments.push(format!("[resource: {uri}{suffix}]"));
            }
            ContentBlock::File {
                name,
                path,
                mime_type,
            } => {
                let location = path.clone().unwrap_or_else(|| name.clone());
                let suffix = mime_type
                    .as_deref()
                    .map(|value| format!(" ({value})"))
                    .unwrap_or_default();
                segments.push(format!("[file: {location}{suffix}]"));
            }
            ContentBlock::Json { value } => segments.push(value.to_string()),
        }
    }
    if let Some(alt) = blocks.iter().find_map(|block| match block {
        ContentBlock::Image { alt: Some(alt), .. } if !alt.is_empty() => Some(alt.clone()),
        _ => None,
    }) {
        segments.push(format!("[image alt: {alt}]"));
    }
    RenderedPrompt {
        text: segments.join("\n"),
        images,
    }
}

/// Claude receives image paths inside the prompt text rather than a flag.
pub(crate) fn append_images_to_prompt(prompt: &str, images: &[String]) -> String {
    if images.is_empty() {
        return prompt.to_string();
    }
    let mut out = prompt.to_string();
    for path in images {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str("[image: ");
        out.push_str(path);
        out.push(']');
    }
    out
}

// ---------------------------------------------------------------------------
// Process supervisor (decoupled stdout reader / stdin writer)
// ---------------------------------------------------------------------------

enum StdinCommand {
    Raw(String),
    Line(String),
    Close,
}

/// A spawned native CLI process with a dedicated stdout reader task and a
/// dedicated stdin writer task. `next_line` only awaits an mpsc receiver, so
/// it is cancel-safe inside `tokio::select!`.
pub(crate) struct SpawnedProcess {
    child: Child,
    stdin: Option<mpsc::UnboundedSender<StdinCommand>>,
    lines: mpsc::Receiver<String>,
}

impl SpawnedProcess {
    pub(crate) fn spawn(binary: &Path, args: &[String], cwd: &Path) -> Result<Self, AgentError> {
        let mut command = command_for(binary, args, cwd);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = command.spawn().map_err(|err| {
            AgentError::with_kind(
                AgentErrorKind::SpawnFailed,
                format!("failed to spawn {}: {err}", binary.display()),
            )
        })?;

        let stdout = child.stdout.take().ok_or_else(|| {
            AgentError::with_kind(AgentErrorKind::SpawnFailed, "agent stdout was not captured")
        })?;
        let stdin = child.stdin.take().ok_or_else(|| {
            AgentError::with_kind(AgentErrorKind::SpawnFailed, "agent stdin was not captured")
        })?;
        if let Some(stderr) = child.stderr.take() {
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if !line.trim().is_empty() {
                        tracing::warn!(target: "agent", line = %line, "agent stderr");
                    }
                }
            });
        }

        let (stdin_tx, mut stdin_rx) = mpsc::unbounded_channel::<StdinCommand>();
        tokio::spawn(async move {
            let mut stdin: Option<ChildStdin> = Some(stdin);
            while let Some(command) = stdin_rx.recv().await {
                match command {
                    StdinCommand::Raw(text) => {
                        if let Some(pipe) = stdin.as_mut() {
                            if let Err(err) = pipe.write_all(text.as_bytes()).await {
                                tracing::warn!(error = %err, "failed to write to agent stdin");
                            }
                            let _ = pipe.flush().await;
                        }
                    }
                    StdinCommand::Line(text) => {
                        if let Some(pipe) = stdin.as_mut() {
                            let mut payload = text;
                            payload.push('\n');
                            if let Err(err) = pipe.write_all(payload.as_bytes()).await {
                                tracing::warn!(error = %err, "failed to write line to agent stdin");
                            }
                            let _ = pipe.flush().await;
                        }
                    }
                    StdinCommand::Close => {
                        if let Some(mut pipe) = stdin.take() {
                            let _ = pipe.shutdown().await;
                        }
                    }
                }
            }
        });

        let (line_tx, line_rx) = mpsc::channel::<String>(128);
        tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            let mut buffer = String::new();
            loop {
                buffer.clear();
                match reader.read_line(&mut buffer).await {
                    Ok(0) => break,
                    Ok(_) => {
                        let line = buffer.trim_end_matches(['\r', '\n']).to_string();
                        if line_tx.send(line).await.is_err() {
                            break;
                        }
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "agent stdout read failed");
                        break;
                    }
                }
            }
        });

        Ok(Self {
            child,
            stdin: Some(stdin_tx),
            lines: line_rx,
        })
    }

    pub(crate) fn write_raw(&mut self, text: &str) -> Result<(), AgentError> {
        let Some(tx) = self.stdin.as_ref() else {
            return Err(AgentError::with_kind(
                AgentErrorKind::InvalidState,
                "agent stdin is closed",
            ));
        };
        tx.send(StdinCommand::Raw(text.to_string())).map_err(|_| {
            AgentError::with_kind(AgentErrorKind::InvalidState, "agent stdin is closed")
        })
    }

    pub(crate) fn write_line(&mut self, line: &str) -> Result<(), AgentError> {
        let Some(tx) = self.stdin.as_ref() else {
            return Err(AgentError::with_kind(
                AgentErrorKind::InvalidState,
                "agent stdin is closed",
            ));
        };
        tx.send(StdinCommand::Line(line.to_string())).map_err(|_| {
            AgentError::with_kind(AgentErrorKind::InvalidState, "agent stdin is closed")
        })
    }

    pub(crate) fn send_value(&mut self, value: &Value) -> Result<(), AgentError> {
        self.write_line(&value.to_string())
    }

    pub(crate) fn close_stdin(&mut self) {
        if let Some(tx) = self.stdin.take() {
            let _ = tx.send(StdinCommand::Close);
        }
    }

    pub(crate) async fn next_line(&mut self) -> Option<String> {
        self.lines.recv().await
    }

    pub(crate) async fn wait_child(&mut self) {
        match self.child.wait().await {
            Ok(status) => tracing::debug!(%status, "agent exited"),
            Err(err) => tracing::warn!(error = %err, "agent wait failed"),
        }
    }

    pub(crate) async fn kill(&mut self) {
        let _ = self.child.kill().await;
    }
}

fn command_for(binary: &Path, args: &[String], cwd: &Path) -> Command {
    #[cfg(windows)]
    {
        if crate::detect::needs_cmd_shim(binary) {
            let mut command = Command::new("cmd.exe");
            command.arg("/d").arg("/s").arg("/c");
            let mut line = format!("\"{}\"", binary.display());
            for arg in args {
                line.push(' ');
                line.push('"');
                line.push_str(&arg.replace('"', "\"\""));
                line.push('"');
            }
            command.arg(line);
            command.current_dir(cwd);
            return command;
        }
    }
    let mut command = Command::new(binary);
    command.args(args).current_dir(cwd);
    command
}

/// Temporary system-prompt file with 0600 permissions and drop cleanup.
pub(crate) struct TempFile {
    pub(crate) path: PathBuf,
}

impl TempFile {
    pub(crate) fn new(contents: &str) -> Result<Self, AgentError> {
        let path = std::env::temp_dir().join(format!(
            "larkline-system-{}-{}.md",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        #[cfg(unix)]
        {
            use std::io::Write as _;
            use std::os::unix::fs::OpenOptionsExt;
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
                .map_err(|err| {
                    AgentError::with_kind(
                        AgentErrorKind::SpawnFailed,
                        format!("failed to create system prompt file: {err}"),
                    )
                })?;
            file.write_all(contents.as_bytes()).map_err(|err| {
                AgentError::with_kind(
                    AgentErrorKind::SpawnFailed,
                    format!("failed to write system prompt file: {err}"),
                )
            })?;
        }
        #[cfg(not(unix))]
        {
            std::fs::write(&path, contents).map_err(|err| {
                AgentError::with_kind(
                    AgentErrorKind::SpawnFailed,
                    format!("failed to write system prompt file: {err}"),
                )
            })?;
        }
        Ok(Self { path })
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

// ---------------------------------------------------------------------------
// Legacy event translators for line-oriented CLIs
// ---------------------------------------------------------------------------

pub(crate) enum NativeTranslator {
    Claude(ClaudeStreamTranslator),
    Codex(CodexJsonlTranslator),
}

impl NativeTranslator {
    pub(crate) fn new(kind: AgentKind) -> Result<Self, AgentError> {
        match kind {
            AgentKind::Claude => Ok(Self::Claude(ClaudeStreamTranslator::new())),
            AgentKind::Codex => Ok(Self::Codex(CodexJsonlTranslator::new())),
            other => Err(AgentError::unsupported(format!(
                "{} has no line-oriented translator",
                other.display_name()
            ))),
        }
    }

    pub(crate) fn translate(&mut self, value: &Value) -> Vec<LegacyEvent> {
        match self {
            Self::Claude(translator) => translator.translate(value),
            Self::Codex(translator) => translator.translate(value),
        }
    }

    pub(crate) fn finish(&mut self) -> Vec<LegacyEvent> {
        match self {
            Self::Claude(_) => Vec::new(),
            Self::Codex(translator) => translator.finish(CodexFinishReason::Failed),
        }
    }
}

// ---------------------------------------------------------------------------
// Prepared per-turn native run abstraction
// ---------------------------------------------------------------------------

/// A prepared native turn that streams legacy events and accepts control
/// responses. Implementations own their child process (or equivalent).
#[async_trait]
pub trait PreparedNativeRun: Send {
    /// Next batch of translated legacy events, or `None` at end of stream.
    async fn next_legacy_events(&mut self) -> Option<Vec<LegacyEvent>>;

    async fn respond_permission(
        &mut self,
        request_id: &str,
        response: PermissionResponse,
    ) -> Result<(), AgentError>;

    async fn respond_question(
        &mut self,
        request_id: &str,
        raw_input: &Value,
        answers: &[QuestionAnswer],
    ) -> Result<(), AgentError>;

    /// Terminate the underlying process for this turn.
    async fn cancel(&mut self);
}

/// Inputs used by a provider to prepare one native turn.
#[derive(Debug, Clone)]
pub struct NativeTurnPlan {
    pub session_id: SessionId,
    pub agent_session_id: AgentSessionRecordId,
    pub turn_id: TurnId,
    pub provider_id: ProviderId,
    pub context: DriverContext,
    pub cwd: PathBuf,
    pub prompt: String,
    pub images: Vec<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub permissions: RunPermissions,
    pub native_session_id: Option<String>,
    pub config_options: BTreeMap<String, String>,
}

/// Provider strategy used by [`NativeLineDriver`].
#[async_trait]
pub trait NativeProvider: Send + Sync + 'static {
    fn kind(&self) -> AgentKind;

    fn descriptor(&self) -> ProviderDescriptor;

    fn capabilities(&self, context: &DriverContext) -> AgentCapabilities;

    /// Transport for one session, which may depend on resolved permissions
    /// (for example Codex choosing `app-server` over `exec --json`).
    fn session_transport(&self, _permissions: &RunPermissions) -> AgentTransport {
        self.descriptor().transport
    }

    async fn prepare_turn(
        &self,
        plan: &NativeTurnPlan,
    ) -> Result<Box<dyn PreparedNativeRun>, AgentError>;
}

// ---------------------------------------------------------------------------
// Line-process turn implementation
// ---------------------------------------------------------------------------

pub(crate) struct LineRun {
    process: SpawnedProcess,
    translator: NativeTranslator,
    _system_prompt: Option<TempFile>,
    terminal_seen: bool,
    eof_handled: bool,
    finish_queue: VecDeque<LegacyEvent>,
}

impl LineRun {
    pub(crate) fn new(
        process: SpawnedProcess,
        translator: NativeTranslator,
        system_prompt: Option<TempFile>,
    ) -> Self {
        Self {
            process,
            translator,
            _system_prompt: system_prompt,
            terminal_seen: false,
            eof_handled: false,
            finish_queue: VecDeque::new(),
        }
    }
}

#[async_trait]
impl PreparedNativeRun for LineRun {
    async fn next_legacy_events(&mut self) -> Option<Vec<LegacyEvent>> {
        if let Some(event) = self.finish_queue.pop_front() {
            return Some(vec![event]);
        }
        loop {
            match self.process.next_line().await {
                Some(line) => {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
                        tracing::debug!(line = %trimmed, "non-json agent output");
                        continue;
                    };
                    let events = self.translator.translate(&value);
                    if events.is_empty() {
                        continue;
                    }
                    for event in &events {
                        if matches!(event, LegacyEvent::Done { .. } | LegacyEvent::Error { .. }) {
                            self.terminal_seen = true;
                        }
                    }
                    return Some(events);
                }
                None => {
                    if self.eof_handled {
                        return None;
                    }
                    self.eof_handled = true;
                    self.process.wait_child().await;
                    let mut events = self.translator.finish();
                    if events.is_empty() && !self.terminal_seen {
                        events.push(LegacyEvent::Done {
                            session_id: None,
                            thread_id: None,
                            termination_reason: TerminationReason::Normal,
                        });
                    }
                    if events.is_empty() {
                        return None;
                    }
                    self.finish_queue.extend(events);
                    continue;
                }
            }
        }
    }

    async fn respond_permission(
        &mut self,
        request_id: &str,
        response: PermissionResponse,
    ) -> Result<(), AgentError> {
        let decision = match response {
            PermissionResponse::Allow { updated_input } => {
                serde_json::json!({ "behavior": "allow", "updatedInput": updated_input })
            }
            PermissionResponse::AllowForSession {
                updated_input,
                updated_permissions,
            } => {
                let mut value = serde_json::json!({
                    "behavior": "allow",
                    "updatedInput": updated_input,
                });
                if !updated_permissions.is_empty() {
                    value["updatedPermissions"] = serde_json::json!(updated_permissions);
                }
                value
            }
            PermissionResponse::Deny { message } => {
                serde_json::json!({ "behavior": "deny", "message": message })
            }
        };
        let frame = serde_json::json!({
            "type": "control_response",
            "response": {
                "subtype": "success",
                "request_id": request_id,
                "response": decision
            }
        });
        self.process.send_value(&frame)
    }

    async fn respond_question(
        &mut self,
        request_id: &str,
        raw_input: &Value,
        answers: &[QuestionAnswer],
    ) -> Result<(), AgentError> {
        let mut updated = raw_input.clone();
        let map: serde_json::Map<String, Value> = answers
            .iter()
            .map(|answer| {
                (
                    answer.question_id.clone(),
                    Value::String(answer.answers.join(", ")),
                )
            })
            .collect();
        updated["answers"] = Value::Object(map);
        let frame = serde_json::json!({
            "type": "control_response",
            "response": {
                "subtype": "success",
                "request_id": request_id,
                "response": { "behavior": "allow", "updatedInput": updated }
            }
        });
        self.process.send_value(&frame)
    }

    async fn cancel(&mut self) {
        self.process.close_stdin();
        self.process.kill().await;
    }
}

// ---------------------------------------------------------------------------
// NativeLineDriver
// ---------------------------------------------------------------------------

struct DriverState {
    sessions: HashMap<SessionId, SessionState>,
}

struct SessionState {
    handle: AgentSessionHandle,
    context: DriverContext,
    cwd: PathBuf,
    model: Option<String>,
    effort: Option<String>,
    permissions: RunPermissions,
    options: BTreeMap<String, String>,
    event_sink: Arc<dyn AgentEventSink>,
    native_session_id: Option<String>,
    sequence: u64,
    active: HashMap<TurnId, ActiveTurn>,
}

struct ActiveTurn {
    commands: mpsc::Sender<TurnCommand>,
}

enum TurnCommand {
    RespondPermission {
        request_id: String,
        decision: PermissionDecision,
        provider_option_id: Option<String>,
        reply: oneshot::Sender<Result<(), AgentError>>,
    },
    RespondQuestion {
        response: QuestionResponse,
        reply: oneshot::Sender<Result<(), AgentError>>,
    },
    Cancel {
        reply: oneshot::Sender<Result<(), AgentError>>,
    },
}

/// Reusable native line-process [`AgentDriver`]. Provider-specific argument
/// construction, mode selection and capability snapshots are delegated to `P`.
pub struct NativeLineDriver<P: NativeProvider> {
    provider: P,
    state: Arc<Mutex<DriverState>>,
}

impl<P: NativeProvider> NativeLineDriver<P> {
    pub fn new(provider: P) -> Self {
        Self {
            provider,
            state: Arc::new(Mutex::new(DriverState {
                sessions: HashMap::new(),
            })),
        }
    }

    pub fn provider(&self) -> &P {
        &self.provider
    }
}

#[async_trait]
impl<P: NativeProvider> AgentDriver for NativeLineDriver<P> {
    async fn describe(&self) -> Result<ProviderDescriptor, AgentError> {
        Ok(self.provider.descriptor())
    }

    async fn capabilities(&self, context: &DriverContext) -> Result<AgentCapabilities, AgentError> {
        Ok(self.provider.capabilities(context))
    }

    async fn start_session(
        &self,
        request: StartSessionRequest,
    ) -> Result<AgentSessionHandle, AgentError> {
        let agent_session_id = request.agent_session_id.clone();
        let transport = self.provider.session_transport(&request.permissions);
        let handle = AgentSessionHandle {
            session_id: request.context.session_id.clone(),
            agent_session_id: agent_session_id.clone(),
            provider_id: self.provider.descriptor().id,
            transport,
            native_session_id: None,
        };
        let cwd = if request.cwd.as_os_str().is_empty() {
            request.context.cwd.clone()
        } else {
            request.cwd
        };
        let state = SessionState {
            handle: handle.clone(),
            context: request.context,
            cwd,
            model: request.model,
            effort: request.effort,
            permissions: request.permissions,
            options: BTreeMap::new(),
            event_sink: request.event_sink,
            native_session_id: None,
            sequence: 0,
            active: HashMap::new(),
        };
        let mut guard = self.state.lock().await;
        if guard.sessions.contains_key(&handle.session_id) {
            return Err(AgentError::with_kind(
                AgentErrorKind::InvalidState,
                format!(
                    "session {} is already registered with this driver",
                    handle.session_id
                ),
            ));
        }
        if guard
            .sessions
            .values()
            .any(|session| session.handle.agent_session_id == agent_session_id)
        {
            return Err(AgentError::with_kind(
                AgentErrorKind::InvalidState,
                format!("agent session {agent_session_id} is already registered"),
            ));
        }
        guard.sessions.insert(handle.session_id.clone(), state);
        Ok(handle)
    }

    async fn resume_session(
        &self,
        request: ResumeSessionRequest,
    ) -> Result<AgentSessionHandle, AgentError> {
        let agent_session_id = request.agent_session_id.clone();
        let transport = self.provider.session_transport(&request.permissions);
        let native_session_id = request.native_session_id;
        let handle = AgentSessionHandle {
            session_id: request.context.session_id.clone(),
            agent_session_id: agent_session_id.clone(),
            provider_id: self.provider.descriptor().id,
            transport,
            native_session_id: Some(native_session_id.clone()),
        };
        let cwd = if request.cwd.as_os_str().is_empty() {
            request.context.cwd.clone()
        } else {
            request.cwd
        };
        let state = SessionState {
            handle: handle.clone(),
            context: request.context,
            cwd,
            model: request.model,
            effort: request.effort,
            permissions: request.permissions,
            options: BTreeMap::new(),
            event_sink: request.event_sink,
            native_session_id: Some(native_session_id),
            sequence: 0,
            active: HashMap::new(),
        };
        let mut guard = self.state.lock().await;
        if guard.sessions.contains_key(&handle.session_id) {
            return Err(AgentError::with_kind(
                AgentErrorKind::InvalidState,
                format!(
                    "session {} is already registered with this driver",
                    handle.session_id
                ),
            ));
        }
        if guard
            .sessions
            .values()
            .any(|session| session.handle.agent_session_id == agent_session_id)
        {
            return Err(AgentError::with_kind(
                AgentErrorKind::InvalidState,
                format!("agent session {agent_session_id} is already registered"),
            ));
        }
        guard.sessions.insert(handle.session_id.clone(), state);
        Ok(handle)
    }

    async fn send_message(
        &self,
        session: &AgentSessionHandle,
        request: SendMessageRequest,
    ) -> Result<TurnHandle, AgentError> {
        let turn_id = request.turn_id.clone();
        let rendered = render_prompt(&request.content);
        let (plan, event_sink) = {
            let guard = self.state.lock().await;
            let state = guard.sessions.get(&session.session_id).ok_or_else(|| {
                AgentError::with_kind(
                    AgentErrorKind::InvalidState,
                    format!("unknown session {}", session.session_id),
                )
            })?;
            if !state.active.is_empty() {
                return Err(AgentError::with_kind(
                    AgentErrorKind::InvalidState,
                    "a turn is already active for this session",
                ));
            }
            let plan = NativeTurnPlan {
                session_id: state.handle.session_id.clone(),
                agent_session_id: state.handle.agent_session_id.clone(),
                turn_id: turn_id.clone(),
                provider_id: state.handle.provider_id.clone(),
                context: state.context.clone(),
                cwd: state.cwd.clone(),
                prompt: rendered.text,
                images: rendered.images,
                model: state.model.clone(),
                effort: state.effort.clone(),
                permissions: state.permissions,
                native_session_id: state.native_session_id.clone(),
                config_options: state.options.clone(),
            };
            (plan, state.event_sink.clone())
        };

        let run = self.provider.prepare_turn(&plan).await?;
        let (command_tx, command_rx) = mpsc::channel::<TurnCommand>(8);
        let sequence_start = {
            let mut guard = self.state.lock().await;
            let Some(state) = guard.sessions.get_mut(&session.session_id) else {
                drop(guard);
                let mut run = run;
                run.cancel().await;
                return Err(AgentError::with_kind(
                    AgentErrorKind::InvalidState,
                    "session disappeared while preparing turn",
                ));
            };
            if !state.active.is_empty() {
                drop(guard);
                let mut run = run;
                run.cancel().await;
                return Err(AgentError::with_kind(
                    AgentErrorKind::InvalidState,
                    "a turn is already active for this session",
                ));
            }
            let sequence_start = state.sequence;
            state.active.insert(
                turn_id.clone(),
                ActiveTurn {
                    commands: command_tx,
                },
            );
            sequence_start
        };

        let mapper = EventMapper::new(EventMapContext {
            session_id: session.session_id.clone(),
            agent_session_id: session.agent_session_id.clone(),
            turn_id: turn_id.clone(),
            provider_id: session.provider_id.clone(),
        })
        .with_sequence(sequence_start);

        let state = self.state.clone();
        let session_id = session.session_id.clone();
        let cleanup_turn_id = turn_id.clone();
        tokio::spawn(async move {
            run_turn(
                run,
                mapper,
                command_rx,
                event_sink,
                state,
                session_id,
                cleanup_turn_id,
            )
            .await;
        });

        Ok(TurnHandle {
            turn_id,
            session_id: session.session_id.clone(),
            agent_session_id: session.agent_session_id.clone(),
        })
    }

    async fn cancel_turn(
        &self,
        session: &AgentSessionHandle,
        turn: &TurnHandle,
    ) -> Result<(), AgentError> {
        let commands = {
            let guard = self.state.lock().await;
            let Some(state) = guard.sessions.get(&session.session_id) else {
                return Ok(());
            };
            state
                .active
                .get(&turn.turn_id)
                .map(|active| active.commands.clone())
        };
        let Some(commands) = commands else {
            return Ok(());
        };
        let (reply_tx, reply_rx) = oneshot::channel();
        commands
            .send(TurnCommand::Cancel { reply: reply_tx })
            .await
            .map_err(|_| {
                AgentError::with_kind(
                    AgentErrorKind::InvalidState,
                    "turn task is no longer running",
                )
            })?;
        tokio::time::timeout(Duration::from_secs(10), reply_rx)
            .await
            .map_err(|_| AgentError::with_kind(AgentErrorKind::Timeout, "cancel timed out"))?
            .map_err(|_| {
                AgentError::with_kind(
                    AgentErrorKind::InvalidState,
                    "turn task ended before replying",
                )
            })?
    }

    async fn respond_permission(
        &self,
        session: &AgentSessionHandle,
        request_id: &str,
        decision: PermissionDecision,
        provider_option_id: Option<String>,
    ) -> Result<(), AgentError> {
        let commands = {
            let guard = self.state.lock().await;
            let state = guard.sessions.get(&session.session_id).ok_or_else(|| {
                AgentError::with_kind(
                    AgentErrorKind::InvalidState,
                    format!("unknown session {}", session.session_id),
                )
            })?;
            state
                .active
                .values()
                .next()
                .map(|active| active.commands.clone())
                .ok_or_else(|| {
                    AgentError::with_kind(AgentErrorKind::InvalidState, "no active turn")
                })?
        };
        let (reply_tx, reply_rx) = oneshot::channel();
        commands
            .send(TurnCommand::RespondPermission {
                request_id: request_id.to_string(),
                decision,
                provider_option_id,
                reply: reply_tx,
            })
            .await
            .map_err(|_| {
                AgentError::with_kind(
                    AgentErrorKind::InvalidState,
                    "turn task is no longer running",
                )
            })?;
        reply_rx.await.map_err(|_| {
            AgentError::with_kind(
                AgentErrorKind::InvalidState,
                "turn task ended before replying",
            )
        })?
    }

    async fn respond_question(
        &self,
        session: &AgentSessionHandle,
        response: QuestionResponse,
    ) -> Result<(), AgentError> {
        let commands = {
            let guard = self.state.lock().await;
            let state = guard.sessions.get(&session.session_id).ok_or_else(|| {
                AgentError::with_kind(
                    AgentErrorKind::InvalidState,
                    format!("unknown session {}", session.session_id),
                )
            })?;
            state
                .active
                .values()
                .next()
                .map(|active| active.commands.clone())
                .ok_or_else(|| {
                    AgentError::with_kind(AgentErrorKind::InvalidState, "no active turn")
                })?
        };
        let (reply_tx, reply_rx) = oneshot::channel();
        commands
            .send(TurnCommand::RespondQuestion {
                response,
                reply: reply_tx,
            })
            .await
            .map_err(|_| {
                AgentError::with_kind(
                    AgentErrorKind::InvalidState,
                    "turn task is no longer running",
                )
            })?;
        reply_rx.await.map_err(|_| {
            AgentError::with_kind(
                AgentErrorKind::InvalidState,
                "turn task ended before replying",
            )
        })?
    }

    async fn set_config(
        &self,
        session: &AgentSessionHandle,
        request: SetConfigRequest,
    ) -> Result<ConfigSnapshot, AgentError> {
        let mut guard = self.state.lock().await;
        let state = guard.sessions.get_mut(&session.session_id).ok_or_else(|| {
            AgentError::with_kind(
                AgentErrorKind::InvalidState,
                format!("unknown session {}", session.session_id),
            )
        })?;
        if let Some(model) = request.model {
            state.model = model;
        }
        if let Some(effort) = request.effort {
            state.effort = effort;
        }
        for (key, value) in request.options {
            state.options.insert(key, value);
        }
        apply_permission_options(&mut state.permissions, &state.options);
        let caps = self.provider.capabilities(&state.context);
        Ok(build_config_snapshot(
            &caps,
            &state.model,
            &state.effort,
            &state.options,
        ))
    }

    async fn shutdown(&self) -> Result<(), AgentError> {
        let commands: Vec<mpsc::Sender<TurnCommand>> = {
            let mut guard = self.state.lock().await;
            let mut commands = Vec::new();
            for session in guard.sessions.values_mut() {
                for (_, active) in session.active.drain() {
                    commands.push(active.commands);
                }
            }
            commands
        };
        let mut waits = Vec::new();
        for sender in commands {
            let (reply_tx, reply_rx) = oneshot::channel();
            if sender
                .send(TurnCommand::Cancel { reply: reply_tx })
                .await
                .is_ok()
            {
                waits.push(reply_rx);
            }
        }
        for wait in waits {
            let _ = tokio::time::timeout(Duration::from_secs(5), wait).await;
        }
        self.state.lock().await.sessions.clear();
        Ok(())
    }
}

async fn run_turn(
    mut run: Box<dyn PreparedNativeRun>,
    mut mapper: EventMapper,
    mut commands: mpsc::Receiver<TurnCommand>,
    sink: Arc<dyn AgentEventSink>,
    state: Arc<Mutex<DriverState>>,
    session_id: SessionId,
    turn_id: TurnId,
) {
    let mut pending_permissions: HashMap<String, (Value, Vec<Value>)> = HashMap::new();
    let mut pending_questions: HashMap<String, Value> = HashMap::new();
    let mut terminal = false;
    let mut commands_open = true;

    loop {
        tokio::select! {
            biased;
            command = commands.recv(), if commands_open => {
                match command {
                    Some(TurnCommand::RespondPermission { request_id, decision, provider_option_id, reply }) => {
                        let (input, suggestions) = pending_permissions
                            .remove(&request_id)
                            .unwrap_or_else(|| (serde_json::json!({}), Vec::new()));
                        let response = permission_response_from_decision(
                            &decision,
                            provider_option_id.as_deref(),
                            input,
                            suggestions,
                        );
                        let result = run.respond_permission(&request_id, response).await;
                        let _ = reply.send(result);
                    }
                    Some(TurnCommand::RespondQuestion { response, reply }) => {
                        let request_id = response.id.as_str().to_string();
                        let raw_input = pending_questions
                            .remove(&request_id)
                            .unwrap_or_else(|| serde_json::json!({}));
                        let answers: Vec<QuestionAnswer> = response
                            .answers
                            .into_iter()
                            .map(|answer| QuestionAnswer {
                                question_id: answer.question_id,
                                answers: answer.answers,
                            })
                            .collect();
                        let result = run.respond_question(&request_id, &raw_input, &answers).await;
                        let _ = reply.send(result);
                    }
                    Some(TurnCommand::Cancel { reply }) => {
                        run.cancel().await;
                        if !terminal {
                            for envelope in mapper.map(LegacyEvent::Done {
                                session_id: None,
                                thread_id: None,
                                termination_reason: TerminationReason::Interrupted,
                            }) {
                                let _ = sink.publish(envelope).await;
                            }
                        }
                        let _ = reply.send(Ok(()));
                        break;
                    }
                    None => {
                        commands_open = false;
                    }
                }
            }
            events = run.next_legacy_events() => {
                match events {
                    Some(batch) => {
                        for legacy in batch {
                            match &legacy {
                                LegacyEvent::PermissionRequest { request_id, input, suggestions, .. } => {
                                    pending_permissions.insert(
                                        request_id.clone(),
                                        (input.clone(), suggestions.clone()),
                                    );
                                }
                                LegacyEvent::QuestionRequest { request_id, raw_input, .. } => {
                                    pending_questions.insert(request_id.clone(), raw_input.clone());
                                }
                                LegacyEvent::System { session_id: native, thread_id, .. } => {
                                    let native_id = thread_id.clone().or_else(|| native.clone());
                                    if let Some(native_id) = native_id {
                                        let mut guard = state.lock().await;
                                        if let Some(session) = guard.sessions.get_mut(&session_id) {
                                            session.native_session_id = Some(native_id);
                                        }
                                    }
                                }
                                _ => {}
                            }
                            let is_terminal = matches!(
                                &legacy,
                                LegacyEvent::Done { .. } | LegacyEvent::Error { .. }
                            );
                            for envelope in mapper.map(legacy) {
                                if let Err(err) = sink.publish(envelope).await {
                                    tracing::warn!(error = %err, "failed to publish agent event");
                                }
                            }
                            if is_terminal {
                                terminal = true;
                                break;
                            }
                        }
                        if terminal {
                            run.cancel().await;
                            break;
                        }
                    }
                    None => {
                        if !terminal {
                            for envelope in mapper.map(LegacyEvent::Done {
                                session_id: None,
                                thread_id: None,
                                termination_reason: TerminationReason::Normal,
                            }) {
                                let _ = sink.publish(envelope).await;
                            }
                        }
                        break;
                    }
                }
            }
        }
    }

    let sequence = mapper.sequence();
    let mut guard = state.lock().await;
    if let Some(session) = guard.sessions.get_mut(&session_id) {
        session.sequence = sequence;
        session.active.remove(&turn_id);
    }
}

fn permission_response_from_decision(
    decision: &PermissionDecision,
    provider_option_id: Option<&str>,
    input: Value,
    suggestions: Vec<Value>,
) -> PermissionResponse {
    let option_id = match decision {
        PermissionDecision::ProviderOption { option_id } => option_id.as_str(),
        _ => provider_option_id.unwrap_or_default(),
    };
    let (allows, for_session) = match decision {
        PermissionDecision::AllowOnce => (true, false),
        PermissionDecision::AllowAlways => (true, true),
        PermissionDecision::DenyOnce | PermissionDecision::DenyAlways => (false, false),
        PermissionDecision::ProviderOption { .. } => {
            let lower = option_id.to_ascii_lowercase();
            let allows = lower.contains("allow")
                || lower.contains("approve")
                || lower.contains("accept")
                || lower == "yes";
            let for_session = lower.contains("session") || lower.contains("always");
            (allows, for_session)
        }
    };
    if !allows {
        return PermissionResponse::Deny {
            message: "用户拒绝了该操作".into(),
        };
    }
    if for_session {
        PermissionResponse::AllowForSession {
            updated_input: input,
            updated_permissions: suggestions,
        }
    } else {
        PermissionResponse::Allow {
            updated_input: input,
        }
    }
}

fn apply_permission_options(permissions: &mut RunPermissions, options: &BTreeMap<String, String>) {
    for key in [
        "permission_mode",
        "claude_permission_mode",
        "permissions.claude.permissionMode",
    ] {
        if let Some(value) = options.get(key)
            && let Some(mode) = ClaudePermissionMode::parse(value.trim())
        {
            permissions.claude_permission_mode = Some(mode);
        }
    }
    if let Some(value) = options.get("sandbox")
        && let Some(sandbox) = SandboxMode::parse(value.trim())
    {
        let access = match sandbox {
            SandboxMode::ReadOnly => AccessMode::ReadOnly,
            SandboxMode::WorkspaceWrite => AccessMode::Workspace,
            SandboxMode::DangerFullAccess => AccessMode::Full,
        };
        permissions.default_access = access;
        permissions.max_access = access;
    }
}

pub(crate) fn build_config_snapshot(
    caps: &AgentCapabilities,
    model: &Option<String>,
    effort: &Option<String>,
    options: &BTreeMap<String, String>,
) -> ConfigSnapshot {
    let choices = |models: &[larkline_core::domain::AgentOption]| {
        models
            .iter()
            .map(|option| ConfigOptionChoice {
                id: option.id.clone().unwrap_or_else(|| "default".to_string()),
                name: option.label.clone(),
                description: None,
            })
            .collect::<Vec<_>>()
    };
    let mut out = vec![
        ConfigOption {
            id: "model".into(),
            name: "Model".into(),
            current: model.clone(),
            choices: choices(&caps.models),
        },
        ConfigOption {
            id: "effort".into(),
            name: "Effort".into(),
            current: effort.clone(),
            choices: choices(&caps.efforts),
        },
    ];
    for (key, value) in options {
        if key == "model" || key == "effort" {
            continue;
        }
        out.push(ConfigOption {
            id: key.clone(),
            name: key.clone(),
            current: Some(value.clone()),
            choices: Vec::new(),
        });
    }
    ConfigSnapshot { options: out }
}

// ---------------------------------------------------------------------------
// Unified envelope emitter (used by OMP direct event mapping)
// ---------------------------------------------------------------------------

pub(crate) struct NativeEnvelopeEmitter {
    session_id: SessionId,
    agent_session_id: AgentSessionRecordId,
    provider_id: ProviderId,
    sequence: u64,
}

impl NativeEnvelopeEmitter {
    pub(crate) fn new(
        session_id: SessionId,
        agent_session_id: AgentSessionRecordId,
        provider_id: ProviderId,
        sequence: u64,
    ) -> Self {
        Self {
            session_id,
            agent_session_id,
            provider_id,
            sequence,
        }
    }

    pub(crate) fn sequence(&self) -> u64 {
        self.sequence
    }

    pub(crate) fn emit(
        &mut self,
        turn_id: Option<TurnId>,
        event: UnifiedEvent,
        native: Option<NativeEventPayload>,
    ) -> AgentEventEnvelope {
        self.sequence += 1;
        AgentEventEnvelope {
            event_id: EventId::new(uuid::Uuid::new_v4().to_string()),
            session_id: self.session_id.clone(),
            agent_session_id: self.agent_session_id.clone(),
            turn_id,
            provider_id: self.provider_id.clone(),
            sequence: self.sequence,
            occurred_at: Utc::now(),
            event,
            native,
        }
    }
}
