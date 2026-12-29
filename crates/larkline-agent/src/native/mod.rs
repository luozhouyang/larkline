//! Native (stdio / JSONL) provider driver infrastructure.
//!
//! Claude Code and Codex speak line-oriented native protocols. The unified
//! [`AgentDriver`] port is implemented here on top of a small process
//! supervisor that keeps stdout reading and stdin writing decoupled. That
//! separation lets a permission/question response or a cancel request be
//! delivered while the next line is still being read.
//!
//! Provider-specific CLI arguments, mode selection and unified event parsers
//! live in `claude`, `codex` and `omp`; this module owns only process
//! lifecycle, session state, turn tracking and unified event publishing.

pub mod claude;
pub mod codex;
pub mod omp;
pub mod pi;
pub mod pi_ops;

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex as StdMutex, MutexGuard};
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{mpsc, oneshot};

use larkline_contract::ports::agent_driver::{
    AgentDriver, AgentEventSink, AgentSessionHandle, ConfigSnapshot, DriverContext,
    ResumeSessionRequest, SendMessageRequest, SetConfigRequest, StartSessionRequest, TurnHandle,
};
use larkline_kernel::config::AgentKind;
use larkline_kernel::domain::agent_event::{
    AgentEvent, AgentEventEnvelope, ConfigOption, ConfigOptionChoice, ContentBlock, ImageSource,
    NativeEventPayload,
};
use larkline_kernel::domain::error::AgentErrorKind;
use larkline_kernel::domain::ids::{AgentSessionRecordId, EventId, ProviderId, SessionId, TurnId};
use larkline_kernel::domain::interaction::{PermissionDecision, QuestionResponse};
use larkline_kernel::domain::permission::{
    AccessMode, ClaudePermissionMode, RunPermissions, SandboxMode,
};
use larkline_kernel::domain::runtime::{AgentTransport, ProviderDescriptor};
use larkline_kernel::domain::{AgentCapabilities, AgentError, AgentOption};

use crate::claude::{ClaudeStreamTranslator, PendingClaudePermission};
use crate::codex::{CodexFinishReason, CodexJsonlTranslator};
use crate::event_context::EventContext;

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

    pub(crate) async fn wait_child(&mut self) -> Option<std::process::ExitStatus> {
        match self.child.wait().await {
            Ok(status) => {
                tracing::debug!(%status, "agent exited");
                Some(status)
            }
            Err(err) => {
                tracing::warn!(error = %err, "agent wait failed");
                None
            }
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
// Unified event translators for line-oriented CLIs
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

    pub(crate) fn translate(&mut self, value: &Value, context: &EventContext) -> Vec<AgentEvent> {
        match self {
            Self::Claude(translator) => translator.translate(value, context),
            Self::Codex(translator) => translator.translate(value),
        }
    }

    pub(crate) fn finish(&mut self) -> Vec<AgentEvent> {
        match self {
            Self::Claude(_) => Vec::new(),
            Self::Codex(translator) => translator.finish(CodexFinishReason::Failed),
        }
    }

    pub(crate) fn native_session_id(&self) -> Option<String> {
        match self {
            Self::Claude(translator) => translator.native_session_id().map(str::to_string),
            Self::Codex(translator) => translator.thread_id().map(str::to_string),
        }
    }
}

// ---------------------------------------------------------------------------
// Prepared per-turn native run abstraction
// ---------------------------------------------------------------------------

/// A prepared native turn that streams unified events and accepts control
/// responses. Implementations own their child process (or equivalent).
#[async_trait]
pub trait PreparedNativeRun: Send {
    /// Next batch of unified events, or `None` at end of stream.
    async fn next_events(&mut self) -> Option<Vec<AgentEvent>>;

    async fn respond_permission(
        &mut self,
        request_id: &str,
        decision: PermissionDecision,
        provider_option_id: Option<String>,
    ) -> Result<(), AgentError>;

    async fn respond_question(&mut self, response: QuestionResponse) -> Result<(), AgentError>;

    /// Terminate the underlying process for this turn.
    async fn cancel(&mut self);

    /// Provider-native session id learned from the stream, if any.
    fn native_session_id(&self) -> Option<String> {
        None
    }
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
    context: EventContext,
    terminal_seen: bool,
    eof_handled: bool,
    finish_queue: VecDeque<AgentEvent>,
}

impl LineRun {
    pub(crate) fn new(
        process: SpawnedProcess,
        translator: NativeTranslator,
        system_prompt: Option<TempFile>,
        context: EventContext,
    ) -> Self {
        Self {
            process,
            translator,
            _system_prompt: system_prompt,
            context,
            terminal_seen: false,
            eof_handled: false,
            finish_queue: VecDeque::new(),
        }
    }
}

fn is_terminal_event(event: &AgentEvent) -> bool {
    matches!(
        event,
        AgentEvent::TurnCompleted | AgentEvent::TurnCancelled | AgentEvent::TurnFailed { .. }
    )
}

#[async_trait]
impl PreparedNativeRun for LineRun {
    async fn next_events(&mut self) -> Option<Vec<AgentEvent>> {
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
                    let events = self.translator.translate(&value, &self.context);
                    if events.is_empty() {
                        continue;
                    }
                    if events.iter().any(is_terminal_event) {
                        self.terminal_seen = true;
                    }
                    return Some(events);
                }
                None => {
                    if self.eof_handled {
                        return None;
                    }
                    self.eof_handled = true;
                    let exit_status = self.process.wait_child().await;
                    let mut events = self.translator.finish();
                    if !self.terminal_seen {
                        match exit_status.filter(|status| !status.success()) {
                            Some(status) => {
                                if let Some(error) = events.iter_mut().find_map(|event| match event
                                {
                                    AgentEvent::TurnFailed { error } => Some(error),
                                    _ => None,
                                }) {
                                    if error.kind != Some(AgentErrorKind::ProcessExited) {
                                        error.kind = Some(AgentErrorKind::ProcessExited);
                                        if !error.message.contains("exited") {
                                            error.message = format!(
                                                "{} (agent process exited: {status})",
                                                error.message
                                            );
                                        }
                                    }
                                } else if events.is_empty() {
                                    events.push(AgentEvent::TurnFailed {
                                        error: AgentError::with_kind(
                                            AgentErrorKind::ProcessExited,
                                            format!(
                                                "agent process exited before a terminal event ({status})"
                                            ),
                                        ),
                                    });
                                }
                            }
                            None => {
                                if events.is_empty() {
                                    events.push(AgentEvent::TurnCompleted);
                                }
                            }
                        }
                    }
                    if events.is_empty() {
                        return None;
                    }
                    self.finish_queue.extend(events);
                    return self.finish_queue.pop_front().map(|event| vec![event]);
                }
            }
        }
    }

    async fn respond_permission(
        &mut self,
        request_id: &str,
        decision: PermissionDecision,
        provider_option_id: Option<String>,
    ) -> Result<(), AgentError> {
        match &mut self.translator {
            NativeTranslator::Claude(translator) => {
                let pending = translator
                    .take_pending_permission(request_id)
                    .ok_or_else(|| {
                        AgentError::with_kind(
                            AgentErrorKind::InvalidState,
                            format!("no pending claude permission request {request_id}"),
                        )
                    })?;
                let frame = claude_permission_frame(
                    request_id,
                    &decision,
                    provider_option_id.as_deref(),
                    pending,
                );
                self.process.send_value(&frame)
            }
            NativeTranslator::Codex(_) => Err(AgentError::unsupported(
                "codex exec --json has no permission control channel",
            )),
        }
    }

    async fn respond_question(&mut self, response: QuestionResponse) -> Result<(), AgentError> {
        let request_id = response.id.as_str().to_string();
        match &mut self.translator {
            NativeTranslator::Claude(translator) => {
                let raw_input = translator
                    .take_pending_question(&request_id)
                    .ok_or_else(|| {
                        AgentError::with_kind(
                            AgentErrorKind::InvalidState,
                            format!("no pending claude question request {request_id}"),
                        )
                    })?;
                let frame = claude_question_frame(&request_id, raw_input, &response);
                self.process.send_value(&frame)
            }
            NativeTranslator::Codex(_) => Err(AgentError::unsupported(
                "codex exec --json has no user-input control channel",
            )),
        }
    }

    async fn cancel(&mut self) {
        self.process.close_stdin();
        self.process.kill().await;
    }

    fn native_session_id(&self) -> Option<String> {
        self.translator.native_session_id()
    }
}

fn claude_permission_frame(
    request_id: &str,
    decision: &PermissionDecision,
    provider_option_id: Option<&str>,
    pending: PendingClaudePermission,
) -> Value {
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
    let response = if !allows {
        serde_json::json!({ "behavior": "deny", "message": "用户拒绝了该操作" })
    } else if for_session {
        let mut value = serde_json::json!({
            "behavior": "allow",
            "updatedInput": pending.input,
        });
        if !pending.suggestions.is_empty() {
            value["updatedPermissions"] = serde_json::json!(pending.suggestions);
        }
        value
    } else {
        serde_json::json!({ "behavior": "allow", "updatedInput": pending.input })
    };
    serde_json::json!({
        "type": "control_response",
        "response": {
            "subtype": "success",
            "request_id": request_id,
            "response": response
        }
    })
}

fn claude_question_frame(request_id: &str, raw_input: Value, response: &QuestionResponse) -> Value {
    let mut updated = raw_input;
    let map: serde_json::Map<String, Value> = response
        .answers
        .iter()
        .map(|answer| {
            (
                answer.question_id.clone(),
                Value::String(answer.answers.join(", ")),
            )
        })
        .collect();
    if let Some(obj) = updated.as_object_mut() {
        obj.insert("answers".to_string(), Value::Object(map));
    } else {
        updated = serde_json::json!({ "answers": Value::Object(map) });
    }
    serde_json::json!({
        "type": "control_response",
        "response": {
            "subtype": "success",
            "request_id": request_id,
            "response": { "behavior": "allow", "updatedInput": updated }
        }
    })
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
    state: Arc<StdMutex<DriverState>>,
}

impl<P: NativeProvider> NativeLineDriver<P> {
    pub fn new(provider: P) -> Self {
        Self {
            provider,
            state: Arc::new(StdMutex::new(DriverState {
                sessions: HashMap::new(),
            })),
        }
    }

    pub fn provider(&self) -> &P {
        &self.provider
    }

    fn lock_state(&self) -> MutexGuard<'_, DriverState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

fn lock_driver(state: &StdMutex<DriverState>) -> MutexGuard<'_, DriverState> {
    state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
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
        let descriptor = self.provider.descriptor();
        let handle = AgentSessionHandle {
            session_id: request.context.session_id.clone(),
            agent_session_id: agent_session_id.clone(),
            provider_id: descriptor.id,
            transport,
            native_session_id: None,
        };
        let cwd = if request.cwd.as_os_str().is_empty() {
            request.context.cwd.clone()
        } else {
            request.cwd
        };
        let event_sink = request.event_sink;
        let state = SessionState {
            handle: handle.clone(),
            context: request.context,
            cwd,
            model: request.model,
            effort: request.effort,
            permissions: request.permissions,
            options: BTreeMap::new(),
            event_sink: event_sink.clone(),
            native_session_id: None,
            sequence: 0,
            active: HashMap::new(),
        };
        {
            let mut guard = self.lock_state();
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
        }
        let mut emitter = NativeEnvelopeEmitter::new(
            handle.session_id.clone(),
            handle.agent_session_id.clone(),
            handle.provider_id.clone(),
            0,
        );
        let envelope = emitter.emit(None, AgentEvent::SessionStarted, None);
        if let Err(error) = event_sink.publish(envelope).await {
            self.lock_state().sessions.remove(&handle.session_id);
            return Err(error);
        }
        {
            let mut guard = self.lock_state();
            if let Some(session) = guard.sessions.get_mut(&handle.session_id) {
                session.sequence = emitter.sequence();
            }
        }
        Ok(handle)
    }

    async fn resume_session(
        &self,
        request: ResumeSessionRequest,
    ) -> Result<AgentSessionHandle, AgentError> {
        let agent_session_id = request.agent_session_id.clone();
        let transport = self.provider.session_transport(&request.permissions);
        let descriptor = self.provider.descriptor();
        let native_session_id = request.native_session_id;
        let handle = AgentSessionHandle {
            session_id: request.context.session_id.clone(),
            agent_session_id: agent_session_id.clone(),
            provider_id: descriptor.id,
            transport,
            native_session_id: Some(native_session_id.clone()),
        };
        let cwd = if request.cwd.as_os_str().is_empty() {
            request.context.cwd.clone()
        } else {
            request.cwd
        };
        let event_sink = request.event_sink;
        let state = SessionState {
            handle: handle.clone(),
            context: request.context,
            cwd,
            model: request.model,
            effort: request.effort,
            permissions: request.permissions,
            options: BTreeMap::new(),
            event_sink: event_sink.clone(),
            native_session_id: Some(native_session_id),
            sequence: 0,
            active: HashMap::new(),
        };
        {
            let mut guard = self.lock_state();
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
        }
        let mut emitter = NativeEnvelopeEmitter::new(
            handle.session_id.clone(),
            handle.agent_session_id.clone(),
            handle.provider_id.clone(),
            0,
        );
        let envelope = emitter.emit(None, AgentEvent::SessionResumed, None);
        if let Err(error) = event_sink.publish(envelope).await {
            self.lock_state().sessions.remove(&handle.session_id);
            return Err(error);
        }
        {
            let mut guard = self.lock_state();
            if let Some(session) = guard.sessions.get_mut(&handle.session_id) {
                session.sequence = emitter.sequence();
            }
        }
        Ok(handle)
    }

    async fn end_session(&self, session: &AgentSessionHandle) -> Result<(), AgentError> {
        let Some(state) = self.lock_state().sessions.remove(&session.session_id) else {
            return Ok(());
        };
        let commands: Vec<mpsc::Sender<TurnCommand>> = state
            .active
            .values()
            .map(|active| active.commands.clone())
            .collect();
        for commands in commands {
            let (reply_tx, reply_rx) = oneshot::channel();
            if commands
                .send(TurnCommand::Cancel { reply: reply_tx })
                .await
                .is_ok()
            {
                let _ = tokio::time::timeout(Duration::from_secs(5), reply_rx).await;
            }
        }
        let mut emitter = NativeEnvelopeEmitter::new(
            state.handle.session_id.clone(),
            state.handle.agent_session_id.clone(),
            state.handle.provider_id.clone(),
            state.sequence,
        );
        let envelope = emitter.emit(None, AgentEvent::SessionEnded, None);
        let _ = state.event_sink.publish(envelope).await;
        Ok(())
    }

    async fn send_message(
        &self,
        session: &AgentSessionHandle,
        request: SendMessageRequest,
    ) -> Result<TurnHandle, AgentError> {
        let turn_id = request.turn_id.clone();
        let rendered = render_prompt(&request.content);
        let (plan, event_sink, sequence_start) = {
            let guard = self.lock_state();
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
            (plan, state.event_sink.clone(), state.sequence)
        };

        let run = self.provider.prepare_turn(&plan).await?;
        let (command_tx, command_rx) = mpsc::channel::<TurnCommand>(8);
        let register_error = {
            let mut guard = self.lock_state();
            match guard.sessions.get_mut(&session.session_id) {
                None => Some(AgentError::with_kind(
                    AgentErrorKind::InvalidState,
                    "session disappeared while preparing turn",
                )),
                Some(state) if !state.active.is_empty() => Some(AgentError::with_kind(
                    AgentErrorKind::InvalidState,
                    "a turn is already active for this session",
                )),
                Some(state) => {
                    state.active.insert(
                        turn_id.clone(),
                        ActiveTurn {
                            commands: command_tx,
                        },
                    );
                    None
                }
            }
        };
        if let Some(error) = register_error {
            let mut run = run;
            run.cancel().await;
            return Err(error);
        }

        let emitter = NativeEnvelopeEmitter::new(
            session.session_id.clone(),
            session.agent_session_id.clone(),
            session.provider_id.clone(),
            sequence_start,
        );
        let state = self.state.clone();
        let session_id = session.session_id.clone();
        let cleanup_turn_id = turn_id.clone();
        tokio::spawn(async move {
            run_turn(
                run,
                emitter,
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
            let guard = self.lock_state();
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
        let commands = self.active_commands(session)?;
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
        let commands = self.active_commands(session)?;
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
        let mut guard = self.lock_state();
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

    fn session_native_id(&self, session: &AgentSessionHandle) -> Option<String> {
        self.lock_state()
            .sessions
            .get(&session.session_id)
            .and_then(|state| state.native_session_id.clone())
            .or_else(|| session.native_session_id.clone())
    }

    async fn shutdown(&self) -> Result<(), AgentError> {
        let commands: Vec<mpsc::Sender<TurnCommand>> = {
            let mut guard = self.lock_state();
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
        let sessions: Vec<(
            SessionId,
            AgentSessionRecordId,
            ProviderId,
            u64,
            Arc<dyn AgentEventSink>,
        )> = {
            let mut guard = self.lock_state();
            guard
                .sessions
                .drain()
                .map(|(session_id, state)| {
                    (
                        session_id,
                        state.handle.agent_session_id,
                        state.handle.provider_id,
                        state.sequence,
                        state.event_sink,
                    )
                })
                .collect()
        };
        for (session_id, agent_session_id, provider_id, sequence, sink) in sessions {
            let mut emitter =
                NativeEnvelopeEmitter::new(session_id, agent_session_id, provider_id, sequence);
            let envelope = emitter.emit(None, AgentEvent::SessionEnded, None);
            let _ = sink.publish(envelope).await;
        }
        Ok(())
    }
}

impl<P: NativeProvider> NativeLineDriver<P> {
    fn active_commands(
        &self,
        session: &AgentSessionHandle,
    ) -> Result<mpsc::Sender<TurnCommand>, AgentError> {
        let guard = self.lock_state();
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
            .ok_or_else(|| AgentError::with_kind(AgentErrorKind::InvalidState, "no active turn"))
    }
}

async fn run_turn(
    mut run: Box<dyn PreparedNativeRun>,
    mut emitter: NativeEnvelopeEmitter,
    mut commands: mpsc::Receiver<TurnCommand>,
    sink: Arc<dyn AgentEventSink>,
    state: Arc<StdMutex<DriverState>>,
    session_id: SessionId,
    turn_id: TurnId,
) {
    let mut terminal = false;
    let mut commands_open = true;

    let started = emitter.emit(Some(turn_id.clone()), AgentEvent::TurnStarted, None);
    if let Err(err) = sink.publish(started).await {
        tracing::warn!(error = %err, "failed to publish turn start");
    }

    loop {
        tokio::select! {
            biased;
            command = commands.recv(), if commands_open => {
                match command {
                    Some(TurnCommand::RespondPermission { request_id, decision, provider_option_id, reply }) => {
                        let result = run
                            .respond_permission(&request_id, decision, provider_option_id)
                            .await;
                        let _ = reply.send(result);
                    }
                    Some(TurnCommand::RespondQuestion { response, reply }) => {
                        let result = run.respond_question(response).await;
                        let _ = reply.send(result);
                    }
                    Some(TurnCommand::Cancel { reply }) => {
                        run.cancel().await;
                        if !terminal {
                            let envelope = emitter.emit(
                                Some(turn_id.clone()),
                                AgentEvent::TurnCancelled,
                                None,
                            );
                            let _ = sink.publish(envelope).await;
                        }
                        let _ = reply.send(Ok(()));
                        break;
                    }
                    None => {
                        commands_open = false;
                    }
                }
            }
            events = run.next_events() => {
                match events {
                    Some(batch) => {
                        if let Some(native_id) = run.native_session_id() {
                            let mut guard = lock_driver(&state);
                            if let Some(session) = guard.sessions.get_mut(&session_id) {
                                session.native_session_id = Some(native_id);
                            }
                        }
                        for event in batch {
                            let is_terminal = is_terminal_event(&event);
                            let envelope_turn = if matches!(
                                event,
                                AgentEvent::SessionStarted
                                    | AgentEvent::SessionResumed
                                    | AgentEvent::SessionEnded
                            ) {
                                None
                            } else {
                                Some(turn_id.clone())
                            };
                            let envelope = emitter.emit(envelope_turn, event, None);
                            if let Err(err) = sink.publish(envelope).await {
                                tracing::warn!(error = %err, "failed to publish agent event");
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
                            let envelope = emitter.emit(
                                Some(turn_id.clone()),
                                AgentEvent::TurnCompleted,
                                None,
                            );
                            let _ = sink.publish(envelope).await;
                        }
                        break;
                    }
                }
            }
        }
    }

    let sequence = emitter.sequence();
    let mut guard = lock_driver(&state);
    if let Some(session) = guard.sessions.get_mut(&session_id) {
        session.sequence = sequence;
        session.active.remove(&turn_id);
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
    let choices = |models: &[AgentOption]| {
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
// Unified envelope emitter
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
        event: AgentEvent,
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
