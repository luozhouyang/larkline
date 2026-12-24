//! Official Rust ACP SDK connection wrapper for larkline.
//!
//! `AcpRuntime` owns one ACP connection (normally a spawned `opencode acp`
//! child process) driven by the official `agent-client-protocol` SDK. The SDK
//! owns JSON-RPC framing, request ids, response correlation, cancellation and
//! handler dispatch; this module only manages process options, lifecycle,
//! timeouts, streaming notification subscription, and the async
//! permission/elicitation request bridge.
//!
//! # Ownership and shutdown
//!
//! `AcpRuntime` is a cheap cloneable handle (`Arc` inside). `close().await` asks
//! the SDK connection foreground to finish cleanly, which lets `AcpAgent` close
//! the agent's stdin, drain output, and escalate to SIGTERM/SIGKILL if needed.
//! If the close grace period expires, the supervisor task is aborted and
//! awaited; dropping the SDK transport future terminates the child process
//! group, and the exit is recorded as non-graceful (`AcpExitInfo::graceful ==
//! false`). Callers must use `close().await` when deterministic process cleanup
//! is required. Dropping the last handle is **best-effort only**: `Drop` calls
//! `JoinHandle::abort()` to schedule task cancellation but cannot await the
//! runtime or synchronously reap/kill the child process; process termination
//! happens only if/when the runtime cancels the supervisor and drops the SDK
//! transport future, so callers must not rely on `Drop` for cleanup. The
//! runtime can be re-created by callers after termination; a terminated
//! connection is never reused.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::acp::protocol::{PROTOCOL_VERSION, initialize_request};
use crate::event_context::truncate_chars;
use agent_client_protocol::{
    AcpAgent, AcpAgentConfig, Agent, Client, ConnectTo, Dispatch, Error as SdkError, Handled,
    JsonRpcRequest, LineDirection, UntypedMessage, V1, is_connection_terminated,
    is_incoming_transport_closed, on_receive_dispatch, on_receive_notification, on_receive_request,
    v1,
    v1::schema::{
        CancelNotification, CloseSessionRequest, CloseSessionResponse, ContentBlock,
        CreateElicitationRequest, CreateElicitationResponse, ElicitationAction, InitializeResponse,
        ListSessionsRequest, ListSessionsResponse, LoadSessionRequest, LoadSessionResponse,
        NewSessionRequest, NewSessionResponse, PromptRequest, PromptResponse,
        RequestPermissionOutcome, RequestPermissionRequest, RequestPermissionResponse,
        ResumeSessionRequest, ResumeSessionResponse, SessionConfigId, SessionConfigOptionValue,
        SessionId, SessionModeId, SetSessionConfigOptionRequest, SetSessionConfigOptionResponse,
        SetSessionModeRequest, SetSessionModeResponse,
    },
};
use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;

/// Default timeout for the ACP `initialize` request.
pub const DEFAULT_INITIALIZE_TIMEOUT: Duration = Duration::from_secs(15);
/// Default timeout for session setup/management requests.
pub const DEFAULT_SESSION_TIMEOUT: Duration = Duration::from_secs(30);
/// Default grace period granted to the SDK's graceful child shutdown before
/// larkline aborts the connection driver.
pub const DEFAULT_CLOSE_GRACE: Duration = Duration::from_secs(5);
/// Cap for error messages surfaced to callers/logs.
pub const ERROR_MESSAGE_MAX_CHARS: usize = 1024;
/// Cap for a single stderr line kept in the tail buffer/log.
pub const STDERR_LINE_MAX_CHARS: usize = 512;
/// Maximum number of recent stderr lines retained for exit diagnostics.
pub const STDERR_TAIL_MAX_LINES: usize = 20;
/// Maximum total characters retained in the stderr summary.
pub const STDERR_TAIL_MAX_CHARS: usize = 2048;

type ClientConnection = v1::ConnectionTo<Agent>;
type PermissionResponder = v1::Responder<RequestPermissionResponse>;

/// Human-readable reason why the ACP connection/process ended.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AcpExitInfo {
    /// Process exit/transport error/EOF description.
    pub description: String,
    /// Bounded, truncated tail of stderr captured from the child process.
    pub stderr_summary: String,
    /// True when larkline requested a local close and it completed cleanly.
    pub graceful: bool,
}

impl AcpExitInfo {
    pub fn new(description: impl Into<String>, stderr_summary: impl Into<String>) -> Self {
        Self {
            description: description.into(),
            stderr_summary: stderr_summary.into(),
            graceful: false,
        }
    }

    pub fn graceful(description: impl Into<String>, stderr_summary: impl Into<String>) -> Self {
        Self {
            description: description.into(),
            stderr_summary: stderr_summary.into(),
            graceful: true,
        }
    }

    pub fn is_clean(&self) -> bool {
        self.graceful
    }
}

impl fmt::Display for AcpExitInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let description = if self.description.is_empty() {
            "ACP connection closed".to_string()
        } else {
            crate::process::redact_for_log(&self.description, ERROR_MESSAGE_MAX_CHARS)
        };
        let stderr = self.stderr_summary.trim();
        if stderr.is_empty() {
            write!(f, "{description}")
        } else {
            let stderr = crate::process::redact_for_log(stderr, STDERR_LINE_MAX_CHARS);
            write!(f, "{description}; stderr: {stderr}")
        }
    }
}

/// Errors returned by the ACP SDK wrapper.
#[derive(Debug, Clone, thiserror::Error)]
pub enum AcpError {
    #[error("failed to spawn ACP process: {0}")]
    Spawn(String),
    #[error("ACP initialization failed: {0}")]
    Initialize(String),
    #[error("ACP protocol error: {0}")]
    Protocol(String),
    #[error("ACP operation unsupported: {0}")]
    Unsupported(String),
    #[error("ACP request timed out: operation={operation} timeout={timeout:?}")]
    Timeout {
        operation: &'static str,
        timeout: Duration,
    },
    #[error("ACP connection closed: {0}")]
    Closed(String),
    #[error("ACP process exited: {0}")]
    ProcessExited(AcpExitInfo),
    #[error("ACP remote error {code}: {message}")]
    Remote {
        code: i32,
        message: String,
        data: Option<Value>,
    },
    #[error("ACP transport error: {0}")]
    Transport(String),
}

impl AcpError {
    pub fn is_timeout(&self) -> bool {
        matches!(self, Self::Timeout { .. })
    }

    pub fn is_process_exit(&self) -> bool {
        matches!(self, Self::ProcessExited(_))
    }

    pub fn exit_info(&self) -> Option<&AcpExitInfo> {
        match self {
            Self::ProcessExited(info) => Some(info),
            _ => None,
        }
    }
}

/// Timeout settings used by the wrapper.
#[derive(Debug, Clone, Copy)]
pub struct AcpTimeouts {
    pub initialize: Duration,
    pub session: Duration,
}

impl Default for AcpTimeouts {
    fn default() -> Self {
        Self {
            initialize: DEFAULT_INITIALIZE_TIMEOUT,
            session: DEFAULT_SESSION_TIMEOUT,
        }
    }
}

/// Options for launching the production ACP agent child process.
#[derive(Debug, Clone)]
pub struct AcpSpawnOptions {
    pub binary: PathBuf,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env: Vec<(String, String)>,
    pub timeouts: AcpTimeouts,
}

impl AcpSpawnOptions {
    /// Launch `<binary> acp` with default timeouts.
    pub fn new(binary: impl Into<PathBuf>) -> Self {
        Self {
            binary: binary.into(),
            args: vec!["acp".to_string()],
            cwd: None,
            env: Vec::new(),
            timeouts: AcpTimeouts::default(),
        }
    }

    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.args = args.into_iter().map(Into::into).collect();
        self
    }

    pub fn arg(mut self, arg: impl Into<String>) -> Self {
        self.args.push(arg.into());
        self
    }

    pub fn cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    pub fn env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    pub fn envs<I, K, V>(mut self, envs: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        self.env
            .extend(envs.into_iter().map(|(k, v)| (k.into(), v.into())));
        self
    }

    pub fn timeouts(mut self, timeouts: AcpTimeouts) -> Self {
        self.timeouts = timeouts;
        self
    }

    pub fn initialize_timeout(mut self, timeout: Duration) -> Self {
        self.timeouts.initialize = timeout;
        self
    }

    pub fn session_timeout(mut self, timeout: Duration) -> Self {
        self.timeouts.session = timeout;
        self
    }
}

/// Handler for agent -> client requests delivered through the SDK.
///
/// Implementations may await external work (Feishu cards, policy decisions,
/// broker oneshots). The wrapper spawns the futures via the SDK connection
/// task queue and never holds the SDK dispatch loop while awaiting them, so
/// `session/update` notifications keep flowing concurrently.
#[async_trait]
pub trait AcpServerRequestHandler: Send + Sync + 'static {
    async fn request_permission(
        &self,
        request: RequestPermissionRequest,
    ) -> RequestPermissionOutcome {
        let _ = request;
        RequestPermissionOutcome::Cancelled
    }

    async fn create_elicitation(&self, request: CreateElicitationRequest) -> ElicitationAction {
        let _ = request;
        ElicitationAction::Cancel
    }

    /// Handle an elicitation request together with the raw wire
    /// `requestedSchema` JSON captured before SDK typed deserialization, so
    /// unsupported keywords dropped by the SDK schema type are still visible.
    async fn create_elicitation_with_raw_schema(
        &self,
        request: CreateElicitationRequest,
        _raw_requested_schema: Option<Value>,
    ) -> ElicitationAction {
        self.create_elicitation(request).await
    }
}

#[async_trait]
impl<T: AcpServerRequestHandler + ?Sized> AcpServerRequestHandler for Arc<T> {
    async fn request_permission(
        &self,
        request: RequestPermissionRequest,
    ) -> RequestPermissionOutcome {
        (**self).request_permission(request).await
    }

    async fn create_elicitation(&self, request: CreateElicitationRequest) -> ElicitationAction {
        (**self).create_elicitation(request).await
    }

    async fn create_elicitation_with_raw_schema(
        &self,
        request: CreateElicitationRequest,
        raw_requested_schema: Option<Value>,
    ) -> ElicitationAction {
        (**self)
            .create_elicitation_with_raw_schema(request, raw_requested_schema)
            .await
    }
}

/// Default headless-safe handler: declines/cancels all interactive requests.
#[derive(Debug, Clone, Copy, Default)]
pub struct CancelAllRequests;

#[async_trait]
impl AcpServerRequestHandler for CancelAllRequests {}

#[derive(Default)]
struct StderrTail {
    lines: VecDeque<String>,
    total_chars: usize,
    redactor: crate::process::Redactor,
}

impl StderrTail {
    fn with_secrets(secrets: Vec<String>) -> Self {
        Self {
            lines: VecDeque::new(),
            total_chars: 0,
            redactor: crate::process::Redactor::new(secrets),
        }
    }

    fn push_line(&mut self, line: &str) -> String {
        let redacted = self.redactor.redact(line.trim_end());
        let clipped = truncate_chars(&redacted, STDERR_LINE_MAX_CHARS);
        if clipped.is_empty() {
            return clipped;
        }
        self.total_chars = self.total_chars.saturating_add(clipped.len());
        self.lines.push_back(clipped.clone());
        while self.lines.len() > STDERR_TAIL_MAX_LINES || self.total_chars > STDERR_TAIL_MAX_CHARS {
            if let Some(front) = self.lines.pop_front() {
                self.total_chars = self.total_chars.saturating_sub(front.len());
            } else {
                break;
            }
        }
        clipped
    }

    fn summary(&self) -> String {
        self.lines.iter().cloned().collect::<Vec<_>>().join("\n")
    }
}

struct RuntimeShared {
    session_updates: Mutex<Vec<mpsc::UnboundedSender<Value>>>,
    stderr: Arc<Mutex<StderrTail>>,
    exit_tx: watch::Sender<Option<AcpExitInfo>>,
    exit_rx: watch::Receiver<Option<AcpExitInfo>>,
    closed: AtomicBool,
    shutdown_requested: AtomicBool,
}

impl RuntimeShared {
    fn new(stderr: Arc<Mutex<StderrTail>>) -> Self {
        let (exit_tx, exit_rx) = watch::channel(None);
        Self {
            session_updates: Mutex::new(Vec::new()),
            stderr,
            exit_tx,
            exit_rx,
            closed: AtomicBool::new(false),
            shutdown_requested: AtomicBool::new(false),
        }
    }

    fn stderr_summary(&self) -> String {
        self.stderr
            .lock()
            .map(|tail| tail.summary())
            .unwrap_or_default()
    }

    fn route_notification(&self, notification: UntypedMessage) {
        if notification.method != "session/update" {
            tracing::debug!(
                target: "acp",
                method = %notification.method,
                "ignoring unhandled ACP client notification"
            );
            return;
        }
        let full = json!({
            "jsonrpc": "2.0",
            "method": notification.method,
            "params": notification.params,
        });
        let mut senders = match self.session_updates.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        senders.retain(|sender| sender.send(full.clone()).is_ok());
    }

    fn mark_closed(&self) {
        self.closed.store(true, Ordering::SeqCst);
        let mut senders = match self.session_updates.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        senders.clear();
    }

    fn finish(&self, result: Result<(), SdkError>, graceful_local: bool) -> AcpExitInfo {
        let stderr_summary = self.stderr_summary();
        let graceful = graceful_local && result.is_ok();
        let description = if graceful {
            "ACP connection closed".to_string()
        } else {
            match result {
                Ok(()) => "ACP connection closed (EOF)".to_string(),
                Err(error) => crate::process::redact_for_log(
                    &format_sdk_error(&error),
                    ERROR_MESSAGE_MAX_CHARS,
                ),
            }
        };
        let info = AcpExitInfo {
            description,
            stderr_summary,
            graceful,
        };
        self.mark_closed();
        let _ = self.exit_tx.send_replace(Some(info.clone()));
        info
    }

    fn force_local_exit(&self, description: &str) -> AcpExitInfo {
        if let Some(existing) = self.exit_info() {
            return existing;
        }
        let info = AcpExitInfo::new(description, self.stderr_summary());
        self.mark_closed();
        let _ = self.exit_tx.send_replace(Some(info.clone()));
        info
    }

    fn exit_info(&self) -> Option<AcpExitInfo> {
        self.exit_rx.borrow().clone()
    }
}

struct RuntimeInner {
    shared: Arc<RuntimeShared>,
    cx: Mutex<Option<ClientConnection>>,
    initialize: tokio::sync::Mutex<Option<InitializeResponse>>,
    shutdown_tx: Mutex<Option<oneshot::Sender<()>>>,
    join: Mutex<Option<JoinHandle<()>>>,
    close_lock: tokio::sync::Mutex<()>,
    timeouts: AcpTimeouts,
}

impl Drop for RuntimeInner {
    // Best-effort cancellation only: `JoinHandle::abort()` schedules task
    // cancellation and does not synchronously join the supervisor or reap the
    // child process. Callers that need deterministic cleanup must await
    // `AcpRuntime::close()` before dropping the last handle.
    fn drop(&mut self) {
        if let Ok(mut join) = self.join.lock()
            && let Some(handle) = join.take()
        {
            handle.abort();
        }
        if let Ok(mut shutdown) = self.shutdown_tx.lock()
            && let Some(tx) = shutdown.take()
        {
            let _ = tx.send(());
        }
        if let Ok(mut cx) = self.cx.lock() {
            cx.take();
        }
    }
}

/// Cloneable handle to one official-SDK ACP connection/process.
#[derive(Clone)]
pub struct AcpRuntime {
    inner: Arc<RuntimeInner>,
}

impl fmt::Debug for AcpRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AcpRuntime")
            .field("closed", &self.is_closed())
            .field("exit", &self.exit_info())
            .finish()
    }
}

fn format_sdk_error(error: &SdkError) -> String {
    let mut text = error.message.clone();
    if let Some(data) = &error.data {
        let data_text = match data {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        };
        if !data_text.is_empty() {
            if text.is_empty() {
                text = data_text;
            } else {
                text.push_str(": ");
                text.push_str(&data_text);
            }
        }
    }
    if text.is_empty() {
        text = format!("error code {}", i32::from(error.code));
    }
    text
}

fn looks_like_spawn_error(description: &str) -> bool {
    let lower = description.to_ascii_lowercase();
    lower.contains("failed to spawn")
        || lower.contains("no such file or directory")
        || lower.contains("cannot find the path specified")
        || lower.contains("cannot find the file specified")
        || lower.contains("spawn")
}

/// Serialize a typed SDK prompt response into the raw JSON result shape
/// accepted by `AcpTranslator::finish_prompt`. With SDK feature
/// `unstable_end_turn_token_usage` enabled, the optional `usage` object is
/// preserved as `usage: { inputTokens, outputTokens, thoughtTokens,
/// cachedReadTokens, ... }` and translated into `AgentEvent::Usage`.
pub fn prompt_response_value(response: &PromptResponse) -> Result<Value, AcpError> {
    serde_json::to_value(response)
        .map_err(|error| AcpError::Protocol(format!("cannot serialize prompt response: {error}")))
}

fn error_from_exit_info(info: AcpExitInfo) -> AcpError {
    if info.graceful {
        return AcpError::Closed("ACP connection closed".to_string());
    }
    let stderr = info.stderr_summary.trim();
    let detail = if stderr.is_empty() {
        info.description.clone()
    } else {
        format!("{}: {stderr}", info.description)
    };
    if looks_like_spawn_error(&detail) {
        AcpError::Spawn(crate::process::redact_for_log(
            &detail,
            ERROR_MESSAGE_MAX_CHARS,
        ))
    } else {
        AcpError::ProcessExited(info)
    }
}

fn build_agent_config(options: &AcpSpawnOptions) -> Result<AcpAgentConfig, AcpError> {
    build_agent_config_with_cwd_support(options, cfg!(unix))
}

fn agent_env_map(options: &AcpSpawnOptions) -> BTreeMap<String, String> {
    crate::process::agent_env_vars_from_pairs(&options.env)
        .into_iter()
        .collect()
}

fn env_secret_values(env: &BTreeMap<String, String>) -> Vec<String> {
    env.iter()
        .filter(|(key, _)| crate::process::is_sensitive_key(key))
        .map(|(_, value)| value.clone())
        .filter(|value| value.len() >= 4)
        .collect()
}

fn env_program() -> PathBuf {
    for candidate in ["/usr/bin/env", "/bin/env"] {
        if Path::new(candidate).is_file() {
            return PathBuf::from(candidate);
        }
    }
    PathBuf::from("env")
}

fn build_agent_config_with_cwd_support(
    options: &AcpSpawnOptions,
    use_posix_shell: bool,
) -> Result<AcpAgentConfig, AcpError> {
    let env = agent_env_map(options);
    if let Some(cwd) = &options.cwd
        && !use_posix_shell
    {
        return Err(AcpError::Unsupported(format!(
            "cwd {} is not supported on this platform for ACP agent {}: SDK AcpAgentConfig has no cwd field",
            cwd.display(),
            options.binary.display()
        )));
    }
    if use_posix_shell {
        // The SDK always inherits the parent environment unless the spawned
        // command clears it itself. Route through the standard `env -i`
        // utility so the agent (and the cwd helper shell) starts with exactly
        // the allowlisted environment plus explicit overrides.
        let mut env_args = Vec::with_capacity(env.len() + options.args.len() + 8);
        env_args.push("-i".to_string());
        for (key, value) in &env {
            env_args.push(format!("{key}={value}"));
        }
        let env_program = env_program();
        if let Some(cwd) = &options.cwd {
            env_args.push("/bin/sh".to_string());
            env_args.push("-c".to_string());
            env_args.push("cd \"$1\" && shift && exec \"$@\"".to_string());
            env_args.push("larkline-acp".to_string());
            env_args.push(cwd.to_string_lossy().into_owned());
        }
        env_args.push(options.binary.to_string_lossy().into_owned());
        env_args.extend(options.args.iter().cloned());
        Ok(AcpAgentConfig::new(env_program).args(env_args).envs(env))
    } else {
        let mut env = env;
        if cfg!(windows) {
            // SDK 5.9.0 has no env_clear hook for spawned ACP agents and
            // Windows has no standard `env -i` equivalent. Zero every
            // inherited variable that is not part of the explicit
            // allowlist so no secret value reaches the child even though
            // the variable name remains present as an empty string.
            for (key, _) in std::env::vars_os() {
                let key = key.to_string_lossy();
                if key.is_empty() || key.contains(['=', '\0']) {
                    continue;
                }
                if !env
                    .keys()
                    .any(|existing| existing.eq_ignore_ascii_case(&key))
                {
                    env.insert(key.into_owned(), String::new());
                }
            }
        }
        Ok(AcpAgentConfig::new(&options.binary)
            .args(options.args.clone())
            .envs(env))
    }
}

fn build_acp_agent(
    options: &AcpSpawnOptions,
    stderr: Arc<Mutex<StderrTail>>,
) -> Result<AcpAgent, AcpError> {
    let config = build_agent_config(options)?;
    Ok(AcpAgent::new(config).with_debug(move |line, direction| {
        if direction != LineDirection::Stderr {
            return;
        }
        let clipped = {
            let mut tail = stderr
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            tail.push_line(line)
        };
        if clipped.is_empty() {
            return;
        }
        tracing::warn!(target: "acp", line = %clipped, "ACP stderr");
    }))
}

impl AcpRuntime {
    /// Spawn `<binary> acp` (or configured args) and establish a connection
    /// without sending `initialize` yet. Prefer [`Self::start`] unless tests
    /// need to exercise initialization separately.
    pub async fn connect(
        options: AcpSpawnOptions,
        handler: Arc<dyn AcpServerRequestHandler>,
    ) -> Result<Self, AcpError> {
        let env = agent_env_map(&options);
        let stderr = Arc::new(Mutex::new(StderrTail::with_secrets(env_secret_values(
            &env,
        ))));
        let transport = build_acp_agent(&options, stderr.clone())?;
        let timeouts = options.timeouts;
        Self::connect_transport_inner(transport, handler, stderr, timeouts).await
    }

    /// Connect over an injected SDK transport (for tests using an in-process
    /// fake agent or channel). Uses default timeouts.
    pub async fn connect_transport<T>(
        transport: T,
        handler: Arc<dyn AcpServerRequestHandler>,
    ) -> Result<Self, AcpError>
    where
        T: ConnectTo<Client> + 'static,
    {
        let stderr = Arc::new(Mutex::new(StderrTail::default()));
        Self::connect_transport_inner(transport, handler, stderr, AcpTimeouts::default()).await
    }

    /// Connect over an injected SDK transport with explicit timeout settings.
    pub async fn connect_transport_with_timeouts<T>(
        transport: T,
        handler: Arc<dyn AcpServerRequestHandler>,
        timeouts: AcpTimeouts,
    ) -> Result<Self, AcpError>
    where
        T: ConnectTo<Client> + 'static,
    {
        let stderr = Arc::new(Mutex::new(StderrTail::default()));
        Self::connect_transport_inner(transport, handler, stderr, timeouts).await
    }

    /// Spawn/connect and send ACP `initialize`, caching the negotiated
    /// capabilities. Fails on protocol version mismatch or timeout.
    pub async fn start(
        options: AcpSpawnOptions,
        handler: Arc<dyn AcpServerRequestHandler>,
    ) -> Result<Self, AcpError> {
        let runtime = Self::connect(options, handler).await?;
        if let Err(error) = runtime.initialize().await {
            drop(runtime);
            return Err(error);
        }
        Ok(runtime)
    }

    /// Spawn/connect in-process transport and initialize.
    pub async fn start_transport<T>(
        transport: T,
        handler: Arc<dyn AcpServerRequestHandler>,
    ) -> Result<Self, AcpError>
    where
        T: ConnectTo<Client> + 'static,
    {
        let runtime = Self::connect_transport(transport, handler).await?;
        if let Err(error) = runtime.initialize().await {
            drop(runtime);
            return Err(error);
        }
        Ok(runtime)
    }

    async fn connect_transport_inner<T>(
        transport: T,
        handler: Arc<dyn AcpServerRequestHandler>,
        stderr: Arc<Mutex<StderrTail>>,
        timeouts: AcpTimeouts,
    ) -> Result<Self, AcpError>
    where
        T: ConnectTo<Client> + 'static,
    {
        let shared = Arc::new(RuntimeShared::new(stderr));
        let (ready_tx, ready_rx) = oneshot::channel::<Result<ClientConnection, AcpError>>();
        let ready_slot = Arc::new(Mutex::new(Some(ready_tx)));
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

        let builder_shared = shared.clone();
        let supervisor_shared = shared.clone();
        let ready_foreground = ready_slot.clone();
        let ready_supervisor = ready_slot.clone();
        let permission_handler = handler.clone();
        let elicitation_handler = handler;

        let builder = Client
            .v1()
            .name("larkline")
            .on_receive_dispatch(
                {
                    let handler = elicitation_handler;
                    async move |dispatch: Dispatch<UntypedMessage, UntypedMessage, V1>,
                                cx: ClientConnection| match dispatch {
                        Dispatch::Request(request, responder)
                            if request.method == "elicitation/create" =>
                        {
                            let raw_schema =
                                request.params().get("requestedSchema").cloned();
                            let parsed = serde_json::from_value::<CreateElicitationRequest>(
                                request.params().clone(),
                            );
                            let handler = handler.clone();
                            // Do not await external work in the dispatch loop: a
                            // form card wait must not block session updates.
                            cx.spawn(async move {
                                let action = match parsed {
                                    Ok(typed) => {
                                        handler
                                            .create_elicitation_with_raw_schema(
                                                typed, raw_schema,
                                            )
                                            .await
                                    }
                                    Err(err) => {
                                        // The SDK typed schema rejected this
                                        // request shape; cancel cleanly so the
                                        // agent gets a protocol-level answer
                                        // instead of a dispatcher failure.
                                        let error = crate::process::redact_for_log(
                                            &err.to_string(),
                                            256,
                                        );
                                        tracing::warn!(
                                            error = %error,
                                            "ACP elicitation/create request could not be decoded; cancelling"
                                        );
                                        ElicitationAction::Cancel
                                    }
                                };
                                let response = serde_json::to_value(
                                    CreateElicitationResponse::new(action),
                                )?;
                                responder.respond(response)?;
                                Ok(())
                            })?;
                            Ok(Handled::Yes)
                        }
                        other => Ok(Handled::No {
                            message: other,
                            retry: false,
                        }),
                    }
                },
                on_receive_dispatch!(),
            )
            .on_receive_request(
                {
                    let handler = permission_handler;
                    async move |request: RequestPermissionRequest,
                                responder: PermissionResponder,
                                cx: ClientConnection| {
                        let handler = handler.clone();
                        // Do not await external work in the dispatch loop: one
                        // async permission card wait must not block updates.
                        cx.spawn(async move {
                            let outcome = handler.request_permission(request).await;
                            responder.respond(RequestPermissionResponse::new(outcome))?;
                            Ok(())
                        })?;
                        Ok(())
                    }
                },
                on_receive_request!(),
            )
            .on_receive_notification(
                {
                    let shared = builder_shared;
                    async move |notification: UntypedMessage, _cx: ClientConnection| {
                        shared.route_notification(notification);
                        Ok(())
                    }
                },
                on_receive_notification!(),
            );

        let join = tokio::spawn(async move {
            let result = builder
                .connect_with(transport, async move |cx: ClientConnection| {
                    if let Ok(mut slot) = ready_foreground.lock()
                        && let Some(tx) = slot.take()
                    {
                        let _ = tx.send(Ok(cx.clone()));
                    }
                    tokio::select! {
                        _ = shutdown_rx => {}
                        _ = cx.incoming_closed() => {}
                    }
                    Ok(())
                })
                .await;
            let graceful_local = supervisor_shared.shutdown_requested.load(Ordering::SeqCst);
            let info = supervisor_shared.finish(result, graceful_local);
            if let Ok(mut slot) = ready_supervisor.lock()
                && let Some(tx) = slot.take()
            {
                let _ = tx.send(Err(error_from_exit_info(info)));
            }
        });

        let cx = match ready_rx.await {
            Ok(Ok(cx)) => cx,
            Ok(Err(error)) => {
                join.abort();
                let _ = join.await;
                return Err(error);
            }
            Err(_) => {
                let _ = join.await;
                let info = shared.exit_info().unwrap_or_else(|| {
                    AcpExitInfo::new("ACP connection ended before ready", shared.stderr_summary())
                });
                return Err(error_from_exit_info(info));
            }
        };

        // Give an immediately failing transport (e.g. a spawn error) a chance
        // to publish its exit so connect surfaces a spawn failure promptly.
        tokio::task::yield_now().await;
        if let Some(info) = shared.exit_info() {
            join.abort();
            let _ = join.await;
            return Err(error_from_exit_info(info));
        }

        let inner = Arc::new(RuntimeInner {
            shared,
            cx: Mutex::new(Some(cx)),
            initialize: tokio::sync::Mutex::new(None),
            shutdown_tx: Mutex::new(Some(shutdown_tx)),
            join: Mutex::new(Some(join)),
            close_lock: tokio::sync::Mutex::new(()),
            timeouts,
        });
        Ok(Self { inner })
    }

    /// Send ACP `initialize` once (cached for subsequent calls). Requires
    /// protocol version 1 and advertises larkline's client info and form
    /// elicitation capability.
    pub async fn initialize(&self) -> Result<InitializeResponse, AcpError> {
        let mut cached = self.inner.initialize.lock().await;
        if let Some(response) = cached.as_ref() {
            return Ok(response.clone());
        }
        let response = self
            .request_with_timeout(
                "initialize",
                Some(self.inner.timeouts.initialize),
                initialize_request(),
            )
            .await?;
        if response.protocol_version != PROTOCOL_VERSION {
            return Err(AcpError::Protocol(format!(
                "unsupported ACP protocol version {} (expected {})",
                response.protocol_version.as_u16(),
                PROTOCOL_VERSION.as_u16()
            )));
        }
        *cached = Some(response.clone());
        Ok(response)
    }

    /// Cached `initialize` response, if initialization has completed.
    pub fn initialize_response(&self) -> Option<InitializeResponse> {
        self.inner
            .initialize
            .try_lock()
            .ok()
            .and_then(|guard| guard.clone())
    }

    /// Subscribe to raw `session/update` JSON-RPC notification objects
    /// (`{jsonrpc, method, params}`) from all sessions. Child-session updates
    /// are forwarded too, so feed them to the translator which performs session
    /// filtering/child flattening. The receiver closes with `None` when the
    /// connection terminates.
    pub fn subscribe_session_updates(&self) -> mpsc::UnboundedReceiver<Value> {
        let (tx, rx) = mpsc::unbounded_channel();
        {
            let mut senders = match self.inner.shared.session_updates.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            if self.inner.shared.closed.load(Ordering::SeqCst) {
                drop(tx);
            } else {
                senders.push(tx);
            }
        }
        rx
    }

    /// Send `session/prompt` with no transport timeout. Notifications arrive
    /// through [`Self::subscribe_session_updates`] while this awaits.
    pub async fn session_prompt(
        &self,
        session_id: impl Into<String>,
        prompt: Vec<ContentBlock>,
    ) -> Result<PromptResponse, AcpError> {
        let session_id = SessionId::new(session_id.into());
        let request = PromptRequest::new(session_id, prompt);
        self.request_with_timeout("session/prompt", None, request)
            .await
    }

    /// Convenience text-only `session/prompt`.
    pub async fn session_prompt_text(
        &self,
        session_id: impl Into<String>,
        text: impl Into<String>,
    ) -> Result<PromptResponse, AcpError> {
        self.session_prompt(session_id, vec![ContentBlock::from(text.into())])
            .await
    }

    /// Convenience `session/prompt` returning the raw JSON result object
    /// accepted by `AcpTranslator::finish_prompt` (including `usage` when the
    /// agent reports it).
    pub async fn session_prompt_value(
        &self,
        session_id: impl Into<String>,
        prompt: Vec<ContentBlock>,
    ) -> Result<Value, AcpError> {
        let response = self.session_prompt(session_id, prompt).await?;
        prompt_response_value(&response)
    }

    /// Send `session/cancel` notification.
    pub fn cancel_session(&self, session_id: impl Into<String>) -> Result<(), AcpError> {
        let cx = self.connection()?;
        let notification = CancelNotification::new(SessionId::new(session_id.into()));
        cx.send_notification(notification)
            .map_err(|error| self.map_request_error("session/cancel", error))
    }

    /// Alias for [`Self::cancel_session`].
    pub fn cancel(&self, session_id: impl Into<String>) -> Result<(), AcpError> {
        self.cancel_session(session_id)
    }

    /// Send `session/new` with the session-configuration timeout.
    pub async fn new_session(
        &self,
        request: NewSessionRequest,
    ) -> Result<NewSessionResponse, AcpError> {
        self.request_with_timeout("session/new", Some(self.inner.timeouts.session), request)
            .await
    }

    /// Convenience `session/new` for a cwd.
    pub async fn new_session_cwd(
        &self,
        cwd: impl Into<PathBuf>,
    ) -> Result<NewSessionResponse, AcpError> {
        self.new_session(NewSessionRequest::new(cwd.into())).await
    }

    /// Send `session/load` with the session timeout.
    pub async fn load_session(
        &self,
        request: LoadSessionRequest,
    ) -> Result<LoadSessionResponse, AcpError> {
        self.request_with_timeout("session/load", Some(self.inner.timeouts.session), request)
            .await
    }

    /// Convenience `session/load`.
    pub async fn load_session_for(
        &self,
        session_id: impl Into<String>,
        cwd: impl Into<PathBuf>,
    ) -> Result<LoadSessionResponse, AcpError> {
        self.load_session(LoadSessionRequest::new(
            SessionId::new(session_id.into()),
            cwd.into(),
        ))
        .await
    }

    /// Send `session/resume` with the session timeout.
    pub async fn resume_session(
        &self,
        request: ResumeSessionRequest,
    ) -> Result<ResumeSessionResponse, AcpError> {
        self.request_with_timeout("session/resume", Some(self.inner.timeouts.session), request)
            .await
    }

    /// Convenience `session/resume`.
    pub async fn resume_session_for(
        &self,
        session_id: impl Into<String>,
        cwd: impl Into<PathBuf>,
    ) -> Result<ResumeSessionResponse, AcpError> {
        self.resume_session(ResumeSessionRequest::new(
            SessionId::new(session_id.into()),
            cwd.into(),
        ))
        .await
    }

    /// Send `session/list` with the session timeout.
    pub async fn list_sessions(
        &self,
        request: ListSessionsRequest,
    ) -> Result<ListSessionsResponse, AcpError> {
        self.request_with_timeout("session/list", Some(self.inner.timeouts.session), request)
            .await
    }

    /// Convenience `session/list` with optional cwd/cursor filters.
    pub async fn list_sessions_page(
        &self,
        cwd: Option<PathBuf>,
        cursor: Option<String>,
    ) -> Result<ListSessionsResponse, AcpError> {
        let mut request = ListSessionsRequest::new();
        if let Some(cwd) = cwd {
            request = request.cwd(cwd);
        }
        if let Some(cursor) = cursor {
            request = request.cursor(cursor);
        }
        self.list_sessions(request).await
    }

    // Note: `session/fork` is purposefully not exposed. SDK 5.9.0's stable v1
    // schema gates the typed `ForkSessionRequest`/`sessionCapabilities.fork`
    // behind the disabled `unstable_session_fork` feature, and fork is Phase 2
    // / not part of the current MVP. Do not hand-build fork parameters here.

    /// Send `session/close` with the session timeout.
    pub async fn close_session(
        &self,
        request: CloseSessionRequest,
    ) -> Result<CloseSessionResponse, AcpError> {
        self.request_with_timeout("session/close", Some(self.inner.timeouts.session), request)
            .await
    }

    /// Convenience `session/close`.
    pub async fn close_session_for(
        &self,
        session_id: impl Into<String>,
    ) -> Result<CloseSessionResponse, AcpError> {
        self.close_session(CloseSessionRequest::new(SessionId::new(session_id.into())))
            .await
    }

    /// Send `session/set_config_option`.
    pub async fn set_config_option(
        &self,
        request: SetSessionConfigOptionRequest,
    ) -> Result<SetSessionConfigOptionResponse, AcpError> {
        self.request_with_timeout(
            "session/set_config_option",
            Some(self.inner.timeouts.session),
            request,
        )
        .await
    }

    /// Convenience `session/set_config_option` with a string/config value.
    pub async fn set_config_option_value(
        &self,
        session_id: impl Into<String>,
        config_id: impl Into<String>,
        value: impl Into<SessionConfigOptionValue>,
    ) -> Result<SetSessionConfigOptionResponse, AcpError> {
        let request = SetSessionConfigOptionRequest::new(
            SessionId::new(session_id.into()),
            SessionConfigId::new(config_id.into()),
            value,
        );
        self.set_config_option(request).await
    }

    /// Send `session/set_mode`.
    pub async fn set_mode(
        &self,
        request: SetSessionModeRequest,
    ) -> Result<SetSessionModeResponse, AcpError> {
        self.request_with_timeout(
            "session/set_mode",
            Some(self.inner.timeouts.session),
            request,
        )
        .await
    }

    /// Convenience `session/set_mode`.
    pub async fn set_mode_id(
        &self,
        session_id: impl Into<String>,
        mode_id: impl Into<String>,
    ) -> Result<SetSessionModeResponse, AcpError> {
        let request = SetSessionModeRequest::new(
            SessionId::new(session_id.into()),
            SessionModeId::new(mode_id.into()),
        );
        self.set_mode(request).await
    }

    /// True once the connection has terminated or local close began/completed.
    pub fn is_closed(&self) -> bool {
        self.inner.shared.closed.load(Ordering::SeqCst)
    }

    /// True while the connection is not known to be closed.
    pub fn is_alive(&self) -> bool {
        !self.is_closed()
    }

    /// Last known termination info.
    pub fn exit_info(&self) -> Option<AcpExitInfo> {
        self.inner.shared.exit_info()
    }

    /// Subscribe to termination notifications (`None -> Some(info)`).
    pub fn subscribe_exit(&self) -> watch::Receiver<Option<AcpExitInfo>> {
        self.inner.shared.exit_rx.clone()
    }

    /// Wait until the connection terminates (crash, EOF, or close).
    pub async fn wait_for_exit(&self) -> AcpExitInfo {
        let mut rx = self.inner.shared.exit_rx.clone();
        loop {
            if let Some(info) = rx.borrow().clone() {
                return info;
            }
            if rx.changed().await.is_err() {
                return self.exit_info().unwrap_or_else(|| {
                    AcpExitInfo::new("ACP connection closed", self.stderr_summary())
                });
            }
        }
    }

    /// Bounded stderr tail captured from the agent process.
    pub fn stderr_summary(&self) -> String {
        self.inner.shared.stderr_summary()
    }

    /// Gracefully close the connection/process, returning termination info.
    /// Idempotent: later calls return the first recorded exit info. If the
    /// default grace expires, the supervisor is aborted and awaited, the child
    /// process group is terminated by dropping the SDK transport, and the
    /// returned info has `graceful == false`.
    pub async fn close(&self) -> AcpExitInfo {
        self.close_with_grace(DEFAULT_CLOSE_GRACE).await
    }

    /// Close with a custom grace period before aborting the driver (drops the
    /// SDK transport future and kills the child process group; recorded as
    /// non-graceful).
    pub async fn close_with_grace(&self, grace: Duration) -> AcpExitInfo {
        let _close_guard = self.inner.close_lock.lock().await;
        if let Some(info) = self.exit_info() {
            return info;
        }
        self.inner
            .shared
            .shutdown_requested
            .store(true, Ordering::SeqCst);
        if let Ok(mut shutdown) = self.inner.shutdown_tx.lock()
            && let Some(tx) = shutdown.take()
        {
            let _ = tx.send(());
        }
        let join = self
            .inner
            .join
            .lock()
            .ok()
            .and_then(|mut guard| guard.take());
        if let Some(mut join) = join {
            match tokio::time::timeout(grace, &mut join).await {
                Ok(_) => {}
                Err(_) => {
                    join.abort();
                    let _ = join.await;
                }
            }
        }
        if let Some(info) = self.exit_info() {
            info
        } else {
            self.inner
                .shared
                .force_local_exit("ACP connection aborted after close grace elapsed")
        }
    }

    fn connection(&self) -> Result<ClientConnection, AcpError> {
        if let Some(info) = self.exit_info() {
            return Err(error_from_exit_info(info));
        }
        let cx = self
            .inner
            .cx
            .lock()
            .map_err(|_| AcpError::Closed("ACP connection lock poisoned".to_string()))?
            .clone();
        cx.ok_or_else(|| AcpError::Closed("ACP connection is closed".to_string()))
    }

    fn map_request_error(&self, _operation: &'static str, error: SdkError) -> AcpError {
        if is_incoming_transport_closed(&error) || is_connection_terminated(&error) {
            if let Some(info) = self.exit_info() {
                return error_from_exit_info(info);
            }
            return AcpError::ProcessExited(AcpExitInfo {
                description: crate::process::redact_for_log(
                    &format_sdk_error(&error),
                    ERROR_MESSAGE_MAX_CHARS,
                ),
                stderr_summary: self.stderr_summary(),
                graceful: false,
            });
        }
        AcpError::Remote {
            code: i32::from(error.code),
            message: crate::process::redact_for_log(&error.message, ERROR_MESSAGE_MAX_CHARS),
            data: error.data.as_ref().map(crate::process::redact_json_value),
        }
    }

    async fn request_with_timeout<Req>(
        &self,
        operation: &'static str,
        timeout: Option<Duration>,
        request: Req,
    ) -> Result<Req::Response, AcpError>
    where
        Req: JsonRpcRequest,
    {
        let cx = self.connection()?;
        let future = cx.send_request(request).block_task();
        match timeout {
            Some(timeout) => match tokio::time::timeout(timeout, future).await {
                Err(_) => Err(AcpError::Timeout { operation, timeout }),
                Ok(Err(error)) => Err(self.map_request_error(operation, error)),
                Ok(Ok(response)) => Ok(response),
            },
            None => match future.await {
                Err(error) => Err(self.map_request_error(operation, error)),
                Ok(response) => Ok(response),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::time::Duration;

    use crate::acp::{AcpTranslator, InitializeResponseExt};
    use agent_client_protocol::{
        Agent, Channel,
        v1::schema::{
            CloseSessionResponse, ContentChunk, ElicitationAcceptAction, ElicitationContentValue,
            ElicitationMode, InitializeRequest, ListSessionsResponse, LoadSessionResponse,
            NewSessionResponse, PromptRequest as SdkPromptRequest, RequestPermissionRequest,
            ResumeSessionResponse, SelectedPermissionOutcome, SessionInfo, SessionNotification,
            SessionUpdate, SetSessionConfigOptionResponse, SetSessionModeResponse, StopReason,
            Usage,
        },
    };
    use larkline_kernel::domain::agent_event::AgentEvent;
    use tokio::sync::Notify;

    fn opencode_init_response() -> InitializeResponse {
        serde_json::from_value(json!({
            "protocolVersion": 1,
            "agentCapabilities": {
                "loadSession": true,
                "promptCapabilities": { "image": true, "audio": false, "embeddedContext": true },
                "sessionCapabilities": {
                    "list": {},
                    "resume": {},
                    "close": {}
                }
            },
            "authMethods": [],
            "agentInfo": { "name": "FakeOpenCode", "version": "test" }
        }))
        .expect("parse fake initialize response")
    }

    async fn await_with_timeout<F: std::future::Future>(
        future: F,
        millis: u64,
        label: &str,
    ) -> F::Output {
        // Keep the requested wait as a minimum so CPU contention cannot turn
        // a wait-for-completion helper into a false timeout failure.
        let wait = Duration::from_millis(millis.max(10_000));
        match tokio::time::timeout(wait, future).await {
            Ok(value) => value,
            Err(_) => panic!("timed out waiting for {label}"),
        }
    }

    fn text_of_update(value: &Value) -> String {
        value["params"]["update"]["content"]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn initialize_session_ops_and_prompt_stream_with_fake_agent() {
        #[derive(Default)]
        struct Observed {
            new_cwd: Option<String>,
            config: Option<(String, Value)>,
            mode: Option<String>,
        }
        let observed = Arc::new(Mutex::new(Observed::default()));

        let (client_transport, agent_transport) = Channel::duplex();
        let agent_task = tokio::spawn({
            let observed = observed.clone();
            async move {
                Agent
                    .v1()
                    .on_receive_request(
                        async |_req: InitializeRequest,
                               responder: v1::Responder<InitializeResponse>,
                               _cx: v1::ConnectionTo<Client>| {
                            responder.respond(opencode_init_response())
                        },
                        on_receive_request!(),
                    )
                    .on_receive_request(
                        {
                            let observed = observed.clone();
                            async move |req: NewSessionRequest,
                                        responder: v1::Responder<NewSessionResponse>,
                                        _cx: v1::ConnectionTo<Client>| {
                                observed.lock().unwrap().new_cwd =
                                    Some(req.cwd.to_string_lossy().into_owned());
                                responder.respond(NewSessionResponse::new("ses_1"))
                            }
                        },
                        on_receive_request!(),
                    )
                    .on_receive_request(
                        async |_req: LoadSessionRequest,
                               responder: v1::Responder<LoadSessionResponse>,
                               _cx: v1::ConnectionTo<Client>| {
                            responder.respond(LoadSessionResponse::new())
                        },
                        on_receive_request!(),
                    )
                    .on_receive_request(
                        async |_req: ResumeSessionRequest,
                               responder: v1::Responder<ResumeSessionResponse>,
                               _cx: v1::ConnectionTo<Client>| {
                            responder.respond(ResumeSessionResponse::new())
                        },
                        on_receive_request!(),
                    )
                    .on_receive_request(
                        async |_req: ListSessionsRequest,
                               responder: v1::Responder<ListSessionsResponse>,
                               _cx: v1::ConnectionTo<Client>| {
                            responder.respond(ListSessionsResponse::new(vec![SessionInfo::new(
                                "ses_1", "/repo",
                            )]))
                        },
                        on_receive_request!(),
                    )
                    .on_receive_request(
                        async |_req: CloseSessionRequest,
                               responder: v1::Responder<CloseSessionResponse>,
                               _cx: v1::ConnectionTo<Client>| {
                            responder.respond(CloseSessionResponse::new())
                        },
                        on_receive_request!(),
                    )
                    .on_receive_request(
                        {
                            let observed = observed.clone();
                            async move |req: SetSessionConfigOptionRequest,
                                        responder: v1::Responder<SetSessionConfigOptionResponse>,
                                        _cx: v1::ConnectionTo<Client>| {
                                observed.lock().unwrap().config = Some((
                                    req.config_id.0.to_string(),
                                    serde_json::to_value(&req.value).unwrap(),
                                ));
                                responder.respond(SetSessionConfigOptionResponse::new(vec![]))
                            }
                        },
                        on_receive_request!(),
                    )
                    .on_receive_request(
                        {
                            let observed = observed.clone();
                            async move |req: SetSessionModeRequest,
                                        responder: v1::Responder<SetSessionModeResponse>,
                                        _cx: v1::ConnectionTo<Client>| {
                                observed.lock().unwrap().mode = Some(req.mode_id.0.to_string());
                                responder.respond(SetSessionModeResponse::new())
                            }
                        },
                        on_receive_request!(),
                    )
                    .on_receive_request(
                        async |req: SdkPromptRequest,
                               responder: v1::Responder<PromptResponse>,
                               cx: v1::ConnectionTo<Client>| {
                            cx.send_notification(SessionNotification::new(
                                req.session_id.clone(),
                                SessionUpdate::AgentMessageChunk(ContentChunk::new(
                                    ContentBlock::from("hello"),
                                )),
                            ))?;
                            cx.send_notification(SessionNotification::new(
                                req.session_id.clone(),
                                SessionUpdate::AgentThoughtChunk(ContentChunk::new(
                                    ContentBlock::from("thinking"),
                                )),
                            ))?;
                            responder.respond(
                                PromptResponse::new(StopReason::EndTurn).usage(
                                    Usage::new(19, 12, 7)
                                        .thought_tokens(2)
                                        .cached_read_tokens(3),
                                ),
                            )
                        },
                        on_receive_request!(),
                    )
                    .connect_to(agent_transport)
                    .await
            }
        });

        let handler: Arc<dyn AcpServerRequestHandler> = Arc::new(CancelAllRequests);
        let runtime = AcpRuntime::connect_transport(client_transport, handler)
            .await
            .expect("connect fake agent");
        let mut updates = runtime.subscribe_session_updates();
        let init = runtime.initialize().await.expect("initialize");
        assert_eq!(init.protocol_version, PROTOCOL_VERSION);
        assert!(init.supports_load_session());
        assert!(init.supports_image());
        assert!(!init.supports_audio());
        assert!(init.supports_embedded_context());
        assert!(init.supports_resume());
        assert!(init.supports_list());
        assert!(init.supports_close());
        // Cached response is returned on subsequent calls.
        assert_eq!(
            runtime.initialize().await.unwrap().protocol_version,
            PROTOCOL_VERSION
        );
        assert_eq!(
            runtime.initialize_response().unwrap().protocol_version,
            PROTOCOL_VERSION
        );

        let new = runtime.new_session_cwd("/repo").await.expect("session/new");
        assert_eq!(new.session_id.0.as_ref(), "ses_1");
        runtime
            .load_session_for("ses_1", "/repo")
            .await
            .expect("session/load");
        runtime
            .resume_session_for("ses_1", "/repo")
            .await
            .expect("session/resume");
        let listed = runtime
            .list_sessions_page(Some(PathBuf::from("/repo")), None)
            .await
            .expect("session/list");
        assert_eq!(listed.sessions.len(), 1);
        assert_eq!(listed.sessions[0].session_id.0.as_ref(), "ses_1");
        runtime
            .set_config_option_value("ses_1", "model", "p/m")
            .await
            .expect("set_config_option");
        runtime
            .set_mode_id("ses_1", "plan")
            .await
            .expect("set_mode");
        runtime
            .close_session_for("ses_1")
            .await
            .expect("session/close");

        let prompt = runtime
            .session_prompt_text("ses_1", "hi")
            .await
            .expect("prompt");
        assert_eq!(prompt.stop_reason, StopReason::EndTurn);
        let usage = prompt.usage.clone().expect("prompt usage preserved");
        assert_eq!(usage.input_tokens, 12);
        assert_eq!(usage.output_tokens, 7);
        assert_eq!(usage.cached_read_tokens, Some(3));
        assert_eq!(usage.thought_tokens, Some(2));
        let prompt_json = prompt_response_value(&prompt).expect("prompt response JSON");
        assert_eq!(prompt_json["usage"]["inputTokens"], 12);
        assert_eq!(prompt_json["usage"]["outputTokens"], 7);
        let mut translator = AcpTranslator::for_session("ses_1");
        let terminal_events = translator.finish_prompt(&prompt_json);
        assert!(
            terminal_events.iter().any(|event| matches!(
                event,
                AgentEvent::UsageUpdated { usage }
                    if usage.input_tokens == Some(12)
                        && usage.output_tokens == Some(7)
                        && usage.cached_input_tokens == Some(3)
                        && usage.reasoning_output_tokens == Some(2)
            )),
            "prompt usage must reach translator/unified AgentEvent: {terminal_events:?}"
        );
        assert!(
            terminal_events
                .iter()
                .any(|event| matches!(event, AgentEvent::TurnCompleted))
        );
        let first = updates.recv().await.expect("first update");
        let second = updates.recv().await.expect("second update");
        assert_eq!(first["method"], "session/update");
        assert_eq!(first["params"]["sessionId"], "ses_1");
        assert_eq!(
            first["params"]["update"]["sessionUpdate"],
            "agent_message_chunk"
        );
        assert_eq!(text_of_update(&first), "hello");
        assert_eq!(
            second["params"]["update"]["sessionUpdate"],
            "agent_thought_chunk"
        );
        assert_eq!(text_of_update(&second), "thinking");

        {
            let observed = observed.lock().unwrap();
            assert_eq!(observed.new_cwd.as_deref(), Some("/repo"));
            assert_eq!(
                observed.config,
                Some(("model".to_string(), json!({ "value": "p/m" })))
            );
            assert_eq!(observed.mode.as_deref(), Some("plan"));
        }

        let exit = runtime.close().await;
        assert!(exit.graceful, "clean close info: {exit}");
        assert!(runtime.is_closed());
        assert!(!runtime.is_alive());
        let err = runtime.new_session_cwd("/repo").await.unwrap_err();
        assert!(matches!(
            err,
            AcpError::Closed(_) | AcpError::ProcessExited(_)
        ));
        assert_eq!(updates.recv().await, None);
        let _ = await_with_timeout(agent_task, 2000, "fake agent task to end").await;
    }

    struct InteractiveHandler {
        permission_rx: tokio::sync::Mutex<Option<oneshot::Receiver<RequestPermissionOutcome>>>,
        elicitation_rx: tokio::sync::Mutex<Option<oneshot::Receiver<ElicitationAction>>>,
        seen_permission: Arc<Mutex<Option<RequestPermissionRequest>>>,
        seen_elicitation: Arc<Mutex<Option<CreateElicitationRequest>>>,
    }

    #[async_trait]
    impl AcpServerRequestHandler for InteractiveHandler {
        async fn request_permission(
            &self,
            request: RequestPermissionRequest,
        ) -> RequestPermissionOutcome {
            *self.seen_permission.lock().unwrap() = Some(request);
            let rx = self
                .permission_rx
                .lock()
                .await
                .take()
                .expect("permission receiver");
            rx.await.unwrap_or(RequestPermissionOutcome::Cancelled)
        }

        async fn create_elicitation(&self, request: CreateElicitationRequest) -> ElicitationAction {
            *self.seen_elicitation.lock().unwrap() = Some(request);
            let rx = self
                .elicitation_rx
                .lock()
                .await
                .take()
                .expect("elicitation receiver");
            rx.await.unwrap_or(ElicitationAction::Cancel)
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn async_permission_and_elicitation_do_not_block_update_stream() {
        #[derive(Default)]
        struct Responses {
            permission: Option<Value>,
            elicitation: Option<Value>,
        }
        let responses = Arc::new(Mutex::new(Responses::default()));
        let (client_transport, agent_transport) = Channel::duplex();
        let agent_task = tokio::spawn({
            let responses = responses.clone();
            async move {
                Agent
                    .v1()
                    .on_receive_request(
                        async |_req: InitializeRequest,
                                responder: v1::Responder<InitializeResponse>,
                                _cx: v1::ConnectionTo<Client>| {
                            responder.respond(opencode_init_response())
                        },
                        on_receive_request!(),
                    )
                    .on_receive_request(
                        {
                            let responses = responses.clone();
                            async move |req: SdkPromptRequest,
                                        responder: v1::Responder<PromptResponse>,
                                        cx: v1::ConnectionTo<Client>| {
                                let responses = responses.clone();
                                let task_cx = cx.clone();
                                cx.spawn(async move {
                                    let cx = task_cx;
                                    cx.send_notification(SessionNotification::new(
                                        req.session_id.clone(),
                                        SessionUpdate::AgentMessageChunk(ContentChunk::new(
                                            ContentBlock::from("before-permission"),
                                        )),
                                    ))?;
                                    let permission_request: RequestPermissionRequest =
                                        serde_json::from_value(json!({
                                            "sessionId": "ses_1",
                                            "toolCall": {
                                                "toolCallId": "call_1",
                                                "title": "Run command",
                                                "kind": "execute",
                                                "status": "pending"
                                            },
                                            "options": [
                                                { "optionId": "opt_allow", "name": "Allow", "kind": "allow_once" },
                                                { "optionId": "opt_deny", "name": "Deny", "kind": "reject_once" }
                                            ]
                                        }))
                                        .expect("permission request shape");
                                    let permission_pending =
                                        cx.send_request(permission_request);
                                    // This update must reach the client while its
                                    // permission handler is still awaiting external input.
                                    cx.send_notification(SessionNotification::new(
                                        req.session_id.clone(),
                                        SessionUpdate::AgentMessageChunk(ContentChunk::new(
                                            ContentBlock::from("while-permission-pending"),
                                        )),
                                    ))?;
                                    let permission_response =
                                        permission_pending.block_task().await?;
                                    responses.lock().unwrap().permission =
                                        Some(serde_json::to_value(&permission_response).unwrap());

                                    let elicitation_request: CreateElicitationRequest =
                                        serde_json::from_value(json!({
                                            "sessionId": "ses_1",
                                            "toolCallId": "call_1",
                                            "mode": "form",
                                            "message": "Pick one",
                                            "requestedSchema": {
                                                "type": "object",
                                                "properties": {
                                                    "choice": { "type": "string", "enum": ["a", "b"] }
                                                },
                                                "required": ["choice"]
                                            }
                                        }))
                                        .expect("elicitation request shape");
                                    let elicitation_pending =
                                        cx.send_request(elicitation_request);
                                    cx.send_notification(SessionNotification::new(
                                        req.session_id.clone(),
                                        SessionUpdate::AgentMessageChunk(ContentChunk::new(
                                            ContentBlock::from("while-elicitation-pending"),
                                        )),
                                    ))?;
                                    let elicitation_response =
                                        elicitation_pending.block_task().await?;
                                    responses.lock().unwrap().elicitation =
                                        Some(serde_json::to_value(&elicitation_response).unwrap());

                                    cx.send_notification(SessionNotification::new(
                                        req.session_id.clone(),
                                        SessionUpdate::AgentMessageChunk(ContentChunk::new(
                                            ContentBlock::from("after-interactions"),
                                        )),
                                    ))?;
                                    responder.respond(PromptResponse::new(StopReason::EndTurn))?;
                                    Ok(())
                                })?;
                                Ok(())
                            }
                        },
                        on_receive_request!(),
                    )
                    .connect_to(agent_transport)
                    .await
            }
        });

        let (permission_tx, permission_rx) = oneshot::channel();
        let (elicitation_tx, elicitation_rx) = oneshot::channel();
        let seen_permission = Arc::new(Mutex::new(None));
        let seen_elicitation = Arc::new(Mutex::new(None));
        let handler = Arc::new(InteractiveHandler {
            permission_rx: tokio::sync::Mutex::new(Some(permission_rx)),
            elicitation_rx: tokio::sync::Mutex::new(Some(elicitation_rx)),
            seen_permission: seen_permission.clone(),
            seen_elicitation: seen_elicitation.clone(),
        });
        let runtime = AcpRuntime::connect_transport(client_transport, handler)
            .await
            .expect("connect fake agent");
        runtime.initialize().await.expect("initialize");
        let mut updates = runtime.subscribe_session_updates();
        let prompt_task = tokio::spawn({
            let runtime = runtime.clone();
            async move { runtime.session_prompt_text("ses_1", "go").await }
        });

        let u1 = await_with_timeout(updates.recv(), 2000, "pre-permission update")
            .await
            .expect("first update");
        assert_eq!(text_of_update(&u1), "before-permission");

        await_with_timeout(
            async {
                loop {
                    if seen_permission.lock().unwrap().is_some() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            },
            2000,
            "permission request handler",
        )
        .await;

        let u2 = await_with_timeout(updates.recv(), 2000, "update during permission wait")
            .await
            .expect("second update");
        assert_eq!(text_of_update(&u2), "while-permission-pending");

        let seen = seen_permission
            .lock()
            .unwrap()
            .clone()
            .expect("permission request captured");
        assert_eq!(seen.session_id.0.as_ref(), "ses_1");
        assert_eq!(seen.tool_call.tool_call_id.0.as_ref(), "call_1");
        assert_eq!(seen.options.len(), 2);

        permission_tx
            .send(RequestPermissionOutcome::Selected(
                SelectedPermissionOutcome::new("opt_allow"),
            ))
            .expect("send permission outcome");

        let u3 = await_with_timeout(updates.recv(), 2000, "update during elicitation wait")
            .await
            .expect("third update");
        assert_eq!(text_of_update(&u3), "while-elicitation-pending");

        await_with_timeout(
            async {
                loop {
                    if seen_elicitation.lock().unwrap().is_some() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            },
            2000,
            "elicitation request handler",
        )
        .await;
        let elicitation = seen_elicitation
            .lock()
            .unwrap()
            .clone()
            .expect("elicitation request captured");
        assert!(matches!(elicitation.mode, ElicitationMode::Form(_)));
        assert_eq!(elicitation.message, "Pick one");

        let accept_content = std::collections::BTreeMap::from([(
            "choice".to_string(),
            ElicitationContentValue::from("a"),
        )]);
        elicitation_tx
            .send(ElicitationAction::Accept(
                ElicitationAcceptAction::new().content(accept_content),
            ))
            .expect("send elicitation action");

        let u4 = await_with_timeout(updates.recv(), 2000, "final update")
            .await
            .expect("fourth update");
        assert_eq!(text_of_update(&u4), "after-interactions");

        let prompt = await_with_timeout(prompt_task, 2000, "prompt completion")
            .await
            .expect("prompt join")
            .expect("prompt response");
        assert_eq!(prompt.stop_reason, StopReason::EndTurn);

        {
            let responses = responses.lock().unwrap();
            assert_eq!(
                responses.permission.as_ref().unwrap()["outcome"]["outcome"],
                "selected"
            );
            assert_eq!(
                responses.permission.as_ref().unwrap()["outcome"]["optionId"],
                "opt_allow"
            );
            assert_eq!(responses.elicitation.as_ref().unwrap()["action"], "accept");
            assert_eq!(
                responses.elicitation.as_ref().unwrap()["content"]["choice"],
                "a"
            );
        }

        let _ = runtime.close().await;
        let _ = await_with_timeout(agent_task, 2000, "fake agent task to end").await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn initialize_and_session_timeouts_are_enforced_while_prompt_has_no_timeout() {
        // Initialize never responds.
        {
            let (client_transport, agent_transport) = Channel::duplex();
            let agent_task = tokio::spawn(async move {
                Agent
                    .v1()
                    .on_receive_request(
                        async |_req: InitializeRequest,
                               responder: v1::Responder<InitializeResponse>,
                               cx: v1::ConnectionTo<Client>| {
                            cx.spawn(async move {
                                tokio::time::sleep(Duration::from_secs(60)).await;
                                drop(responder);
                                Ok(())
                            })?;
                            Ok(())
                        },
                        on_receive_request!(),
                    )
                    .connect_to(agent_transport)
                    .await
            });
            let runtime = AcpRuntime::connect_transport_with_timeouts(
                client_transport,
                Arc::new(CancelAllRequests),
                AcpTimeouts {
                    initialize: Duration::from_millis(80),
                    session: Duration::from_secs(1),
                },
            )
            .await
            .expect("connect");
            let err = runtime.initialize().await.unwrap_err();
            match err {
                AcpError::Timeout { operation, timeout } => {
                    assert_eq!(operation, "initialize");
                    assert_eq!(timeout, Duration::from_millis(80));
                }
                other => panic!("expected initialize timeout, got {other:?}"),
            }
            let _ = runtime.close_with_grace(Duration::from_millis(50)).await;
            agent_task.abort();
            let _ = agent_task.await;
        }

        // session/new never responds, while session/prompt succeeds after
        // longer than the session timeout (no transport timeout on prompt).
        {
            let (client_transport, agent_transport) = Channel::duplex();
            let agent_task = tokio::spawn(async move {
                Agent
                    .v1()
                    .on_receive_request(
                        async |_req: InitializeRequest,
                               responder: v1::Responder<InitializeResponse>,
                               _cx: v1::ConnectionTo<Client>| {
                            responder.respond(opencode_init_response())
                        },
                        on_receive_request!(),
                    )
                    .on_receive_request(
                        async |_req: NewSessionRequest,
                               responder: v1::Responder<NewSessionResponse>,
                               cx: v1::ConnectionTo<Client>| {
                            cx.spawn(async move {
                                tokio::time::sleep(Duration::from_secs(60)).await;
                                drop(responder);
                                Ok(())
                            })?;
                            Ok(())
                        },
                        on_receive_request!(),
                    )
                    .on_receive_request(
                        async |_req: SdkPromptRequest,
                               responder: v1::Responder<PromptResponse>,
                               cx: v1::ConnectionTo<Client>| {
                            cx.spawn(async move {
                                tokio::time::sleep(Duration::from_millis(150)).await;
                                responder.respond(PromptResponse::new(StopReason::EndTurn))?;
                                Ok(())
                            })?;
                            Ok(())
                        },
                        on_receive_request!(),
                    )
                    .connect_to(agent_transport)
                    .await
            });
            let runtime = AcpRuntime::connect_transport_with_timeouts(
                client_transport,
                Arc::new(CancelAllRequests),
                AcpTimeouts {
                    initialize: Duration::from_secs(1),
                    session: Duration::from_millis(80),
                },
            )
            .await
            .expect("connect");
            runtime.initialize().await.expect("initialize");
            let err = runtime.new_session_cwd("/repo").await.unwrap_err();
            match err {
                AcpError::Timeout { operation, timeout } => {
                    assert_eq!(operation, "session/new");
                    assert_eq!(timeout, Duration::from_millis(80));
                }
                other => panic!("expected session timeout, got {other:?}"),
            }
            let prompt = runtime
                .session_prompt_text("ses_1", "slow but allowed")
                .await
                .expect("prompt should not be transport-timeout wrapped");
            assert_eq!(prompt.stop_reason, StopReason::EndTurn);
            let _ = runtime.close_with_grace(Duration::from_millis(50)).await;
            agent_task.abort();
            let _ = agent_task.await;
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn session_cancel_resolves_prompt_with_cancelled_stop_reason() {
        let pending: Arc<Mutex<Option<v1::Responder<PromptResponse>>>> = Arc::new(Mutex::new(None));
        let prompt_started: Arc<Notify> = Arc::new(Notify::new());
        let (client_transport, agent_transport) = Channel::duplex();
        let agent_task = tokio::spawn({
            let pending = pending.clone();
            let prompt_started = prompt_started.clone();
            async move {
                Agent
                    .v1()
                    .on_receive_request(
                        async |_req: InitializeRequest,
                               responder: v1::Responder<InitializeResponse>,
                               _cx: v1::ConnectionTo<Client>| {
                            responder.respond(opencode_init_response())
                        },
                        on_receive_request!(),
                    )
                    .on_receive_request(
                        {
                            let pending = pending.clone();
                            let prompt_started = prompt_started.clone();
                            async move |_req: SdkPromptRequest,
                                        responder: v1::Responder<PromptResponse>,
                                        _cx: v1::ConnectionTo<Client>| {
                                *pending.lock().unwrap() = Some(responder);
                                prompt_started.notify_one();
                                Ok(())
                            }
                        },
                        on_receive_request!(),
                    )
                    .on_receive_notification(
                        {
                            let pending = pending.clone();
                            async move |_notif: CancelNotification,
                                        _cx: v1::ConnectionTo<Client>| {
                                if let Some(responder) = pending.lock().unwrap().take() {
                                    responder
                                        .respond(PromptResponse::new(StopReason::Cancelled))?;
                                }
                                Ok(())
                            }
                        },
                        on_receive_notification!(),
                    )
                    .connect_to(agent_transport)
                    .await
            }
        });
        let runtime = AcpRuntime::connect_transport(client_transport, Arc::new(CancelAllRequests))
            .await
            .expect("connect");
        runtime.initialize().await.expect("initialize");
        let prompt_task = tokio::spawn({
            let runtime = runtime.clone();
            async move { runtime.session_prompt_text("ses_1", "wait").await }
        });
        await_with_timeout(prompt_started.notified(), 2000, "prompt start").await;
        runtime
            .cancel_session("ses_1")
            .expect("send session/cancel");
        let response = await_with_timeout(prompt_task, 2000, "cancelled prompt")
            .await
            .expect("join")
            .expect("prompt response");
        assert_eq!(response.stop_reason, StopReason::Cancelled);
        let _ = runtime.close().await;
        let _ = await_with_timeout(agent_task, 2000, "fake agent task to end").await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn eof_crash_fails_pending_prompt_and_notifies_exit_subscribers() {
        let pending: Arc<Mutex<Option<v1::Responder<PromptResponse>>>> = Arc::new(Mutex::new(None));
        let prompt_started: Arc<Notify> = Arc::new(Notify::new());
        let (client_transport, agent_transport) = Channel::duplex();
        let agent_task = tokio::spawn({
            let pending = pending.clone();
            let prompt_started = prompt_started.clone();
            async move {
                Agent
                    .v1()
                    .on_receive_request(
                        async |_req: InitializeRequest,
                               responder: v1::Responder<InitializeResponse>,
                               _cx: v1::ConnectionTo<Client>| {
                            responder.respond(opencode_init_response())
                        },
                        on_receive_request!(),
                    )
                    .on_receive_request(
                        {
                            let pending = pending.clone();
                            let prompt_started = prompt_started.clone();
                            async move |_req: SdkPromptRequest,
                                        responder: v1::Responder<PromptResponse>,
                                        _cx: v1::ConnectionTo<Client>| {
                                *pending.lock().unwrap() = Some(responder);
                                prompt_started.notify_one();
                                Ok(())
                            }
                        },
                        on_receive_request!(),
                    )
                    .connect_to(agent_transport)
                    .await
            }
        });
        let runtime = AcpRuntime::connect_transport(client_transport, Arc::new(CancelAllRequests))
            .await
            .expect("connect");
        runtime.initialize().await.expect("initialize");
        let mut updates = runtime.subscribe_session_updates();
        let exit_rx = runtime.subscribe_exit();
        assert!(exit_rx.borrow().is_none());

        let prompt_task = tokio::spawn({
            let runtime = runtime.clone();
            async move { runtime.session_prompt_text("ses_1", "will crash").await }
        });
        await_with_timeout(prompt_started.notified(), 2000, "prompt start").await;
        // Kill the fake agent task / drop its channel endpoint to simulate EOF/crash.
        agent_task.abort();
        let _ = agent_task.await;

        let err = await_with_timeout(prompt_task, 2000, "failed prompt")
            .await
            .expect("join")
            .unwrap_err();
        assert!(
            matches!(err, AcpError::ProcessExited(_) | AcpError::Closed(_)),
            "unexpected error: {err:?}"
        );

        let info = await_with_timeout(runtime.wait_for_exit(), 2000, "exit notification").await;
        assert!(!info.graceful);
        assert!(!info.description.is_empty());
        assert!(exit_rx.borrow().clone().is_some());
        assert_eq!(updates.recv().await, None);
        let err = runtime
            .session_prompt_text("ses_1", "after crash")
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            AcpError::ProcessExited(_) | AcpError::Closed(_)
        ));
    }

    #[cfg(unix)]
    fn write_fake_script(dir: &Path, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("fake-opencode");
        std::fs::write(&path, body).expect("write script");
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).expect("chmod script");
        path
    }

    #[test]
    fn acp_spawn_config_clears_env_and_filters_secrets() {
        let options = AcpSpawnOptions::new("opencode")
            .args(["acp"])
            .env("LARK_TEST_ENV", "value")
            .env("LARKLINE_CALLBACK_SECRET", "top-secret");
        let config = build_agent_config_with_cwd_support(&options, true).expect("posix config");
        assert!(config.command().ends_with("env"), "{:?}", config.command());
        let args = config.arguments();
        assert_eq!(args.first().map(String::as_str), Some("-i"));
        assert!(args.iter().any(|arg| arg == "LARK_TEST_ENV=value"));
        assert!(!args.iter().any(|arg| arg.contains("top-secret")));
        assert!(
            !config
                .environment()
                .contains_key("LARKLINE_CALLBACK_SECRET")
        );

        let with_cwd = AcpSpawnOptions::new("opencode")
            .cwd("/tmp/workspace")
            .env("LARK_TEST_ENV", "value");
        let config =
            build_agent_config_with_cwd_support(&with_cwd, true).expect("posix cwd config");
        assert!(config.command().ends_with("env"), "{:?}", config.command());
        assert!(
            config.arguments().iter().any(|arg| arg == "/bin/sh"),
            "{:?}",
            config.arguments()
        );
        assert!(config.arguments().iter().any(|arg| arg == "-i"));
        assert!(
            config
                .arguments()
                .iter()
                .any(|arg| arg == "LARK_TEST_ENV=value")
        );
        assert!(config.arguments().iter().any(|arg| arg == "/tmp/workspace"));
    }

    #[test]
    fn stderr_tail_and_exit_display_redact_secrets() {
        let mut tail = StderrTail::with_secrets(vec!["literal-secret".into()]);
        let line =
            tail.push_line("Authorization: Bearer tok.secret api_key=sk-live-123 literal-secret");
        assert!(!line.contains("tok.secret"));
        assert!(!line.contains("sk-live-123"));
        assert!(!line.contains("literal-secret"));
        let info = AcpExitInfo::new(
            "Authorization: Bearer exit-secret",
            "api_key=exit-api\npassword=hunter2",
        );
        let rendered = info.to_string();
        assert!(!rendered.contains("exit-secret"), "{rendered}");
        assert!(!rendered.contains("exit-api"), "{rendered}");
        assert!(!rendered.contains("hunter2"), "{rendered}");
    }

    #[test]
    fn non_unix_cwd_fails_explicitly_instead_of_using_wrong_directory() {
        let options = AcpSpawnOptions::new("opencode").cwd("/tmp/workspace");
        let err = build_agent_config_with_cwd_support(&options, false)
            .expect_err("non-Unix cwd must be rejected, not silently ignored");
        match err {
            AcpError::Unsupported(message) => {
                assert!(message.contains("cwd"), "unclear message: {message}");
                assert!(message.contains("workspace"), "missing cwd: {message}");
            }
            other => panic!("expected unsupported cwd error, got {other:?}"),
        }
        // Without cwd, non-Unix still builds a normal direct config.
        let plain = AcpSpawnOptions::new("opencode");
        let config = build_agent_config_with_cwd_support(&plain, false).expect("no-cwd config");
        assert_eq!(config.command(), Path::new("opencode"));
        assert_eq!(config.arguments(), &["acp".to_string()]);
        // The POSIX wrapper (used on Unix) clears env, chdirs via sh, then
        // execs the binary.
        let wrapped = build_agent_config_with_cwd_support(&options, true).expect("posix wrapper");
        assert!(
            wrapped.command().ends_with("env"),
            "{:?}",
            wrapped.command()
        );
        assert!(
            wrapped.arguments().iter().any(|arg| arg == "/bin/sh"),
            "{:?}",
            wrapped.arguments()
        );
    }

    #[cfg(unix)]
    fn unix_pid_is_running(pid: u32) -> bool {
        match std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
        {
            Ok(output) => {
                let state = String::from_utf8_lossy(&output.stdout);
                let state = state.trim();
                !state.is_empty() && !state.starts_with('Z')
            }
            Err(_) => false,
        }
    }

    #[cfg(unix)]
    async fn wait_for_pid_file(path: &Path) -> u32 {
        await_with_timeout(
            async {
                loop {
                    if let Ok(text) = std::fs::read_to_string(path)
                        && let Ok(pid) = text.trim().parse::<u32>()
                    {
                        break pid;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            },
            2000,
            "fake child pid file",
        )
        .await
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn forced_close_after_grace_is_not_graceful_and_kills_child_process() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pid_file = dir.path().join("child.pid");
        let grandchild_pid_file = dir.path().join("grandchild.pid");
        let script = write_fake_script(
            dir.path(),
            "#!/bin/sh\necho $$ > \"$PID_FILE\"\ntrap '' TERM\nsleep 30 &\necho $! > \"$GRANDCHILD_PID_FILE\"\nwhile :; do sleep 1; done\n",
        );
        let _guard = crate::TEST_FAKE_AGENT_LOCK.lock().await;
        let runtime = AcpRuntime::connect(
            AcpSpawnOptions::new(&script)
                .env("PID_FILE", pid_file.to_string_lossy())
                .env("GRANDCHILD_PID_FILE", grandchild_pid_file.to_string_lossy()),
            Arc::new(CancelAllRequests),
        )
        .await
        .expect("connect long-running script");
        drop(_guard);
        let pid = wait_for_pid_file(&pid_file).await;
        let grandchild_pid = wait_for_pid_file(&grandchild_pid_file).await;
        assert!(unix_pid_is_running(pid), "child {pid} should be running");
        assert!(
            unix_pid_is_running(grandchild_pid),
            "grandchild {grandchild_pid} should be running"
        );
        let info = runtime.close_with_grace(Duration::from_millis(80)).await;
        assert!(
            !info.graceful,
            "forced close after grace must not be graceful: {info}"
        );
        assert!(
            info.description.contains("abort") || info.description.contains("grace"),
            "description: {}",
            info.description
        );
        assert!(runtime.is_closed());
        assert_eq!(runtime.exit_info().as_ref(), Some(&info));
        await_with_timeout(
            async {
                loop {
                    if !unix_pid_is_running(pid) && !unix_pid_is_running(grandchild_pid) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            },
            2000,
            "forced close to kill child process tree",
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn process_cwd_env_stderr_and_crash_are_surfaced() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cwd = dir.path().join("workspace");
        std::fs::create_dir_all(&cwd).expect("create cwd");
        let script = write_fake_script(
            dir.path(),
            "#!/bin/sh\npwd >&2\nprintf '%s\\n' \"$LARK_TEST_ENV\" >&2\necho boom >&2\nexit 7\n",
        );
        let _guard = crate::TEST_FAKE_AGENT_LOCK.lock().await;
        let options = AcpSpawnOptions::new(&script)
            .cwd(&cwd)
            .env("LARK_TEST_ENV", "env-value")
            .initialize_timeout(Duration::from_secs(10));
        let err = AcpRuntime::start(options, Arc::new(CancelAllRequests))
            .await
            .expect_err("dying script must fail");
        let rendered = err.to_string();
        let stderr_or_desc = match &err {
            AcpError::ProcessExited(info) => {
                format!("{} {}", info.description, info.stderr_summary)
            }
            AcpError::Spawn(description) => description.clone(),
            other => panic!("unexpected process error: {other:?}"),
        };
        let diagnostics = format!("{stderr_or_desc} {rendered}");
        assert!(
            diagnostics.contains("env-value"),
            "stderr/env missing from diagnostics: {diagnostics}"
        );
        assert!(
            diagnostics.contains("workspace"),
            "cwd missing from diagnostics: {diagnostics}"
        );
        assert!(
            diagnostics.contains("boom")
                || diagnostics.contains("exit")
                || diagnostics.contains("status"),
            "crash diagnostics missing: {diagnostics}"
        );
        drop(_guard);
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn spawned_acp_child_clears_inherited_environment_and_redacts_stderr() {
        let dir = tempfile::tempdir().expect("tempdir");
        let script = write_fake_script(
            dir.path(),
            "#!/bin/sh\n\
             if [ -n \"$LARKLINE_CALLBACK_SECRET\" ]; then\n\
               echo \"leaked=$LARKLINE_CALLBACK_SECRET\" >&2\n\
               exit 9\n\
             fi\n\
             echo 'Authorization: Bearer top-secret-token' >&2\n\
             echo 'api_key=sk-live-secret' >&2\n\
             exit 7\n",
        );
        let _guard = crate::TEST_FAKE_AGENT_LOCK.lock().await;
        let previous = std::env::var_os("LARKLINE_CALLBACK_SECRET");
        // SAFETY: serialized with other fake-agent tests via TEST_FAKE_AGENT_LOCK.
        unsafe {
            std::env::set_var("LARKLINE_CALLBACK_SECRET", "leaked-secret");
        }
        let options = AcpSpawnOptions::new(&script).initialize_timeout(Duration::from_secs(10));
        let err = AcpRuntime::start(options, Arc::new(CancelAllRequests)).await;
        unsafe {
            match previous {
                Some(value) => std::env::set_var("LARKLINE_CALLBACK_SECRET", value),
                None => std::env::remove_var("LARKLINE_CALLBACK_SECRET"),
            }
        }
        drop(_guard);
        let err = err.expect_err("dying script must fail");
        let diagnostics = match &err {
            AcpError::ProcessExited(info) => format!("{info} {info:?}"),
            other => format!("{other} {other:?}"),
        };
        assert!(!diagnostics.contains("leaked-secret"), "{diagnostics}");
        assert!(!diagnostics.contains("top-secret-token"), "{diagnostics}");
        assert!(!diagnostics.contains("sk-live-secret"), "{diagnostics}");
    }

    #[test]
    fn spawn_error_detection_covers_windows_messages() {
        assert!(looks_like_spawn_error(
            "Internal error: The system cannot find the file specified. (os error 2)"
        ));
        assert!(looks_like_spawn_error(
            "Internal error: The system cannot find the path specified. (os error 3)"
        ));
        assert!(!looks_like_spawn_error("connection reset by peer"));
    }

    #[test]
    fn spawn_error_detection_uses_stderr_for_macos_env_failures() {
        let error = error_from_exit_info(AcpExitInfo::new(
            "Incoming transport closed: initialize",
            "env: /definitely/not/a/real/opencode-binary: No such file or directory",
        ));
        assert!(matches!(error, AcpError::Spawn(_)), "{error:?}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn missing_binary_is_reported_as_spawn_error() {
        let options = AcpSpawnOptions::new("/definitely/not/a/real/opencode-binary")
            .initialize_timeout(Duration::from_secs(2));
        let err = AcpRuntime::start(options, Arc::new(CancelAllRequests))
            .await
            .expect_err("missing binary must fail");
        assert!(
            matches!(err, AcpError::Spawn(_)),
            "missing binary should map to Spawn, got: {err:?}"
        );
        let rendered = err.to_string();
        assert!(!rendered.is_empty());
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn process_close_closes_stdin_and_waits_for_clean_exit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let script = write_fake_script(dir.path(), "#!/bin/sh\ncat >/dev/null\n");
        let _guard = crate::TEST_FAKE_AGENT_LOCK.lock().await;
        let runtime =
            AcpRuntime::connect(AcpSpawnOptions::new(&script), Arc::new(CancelAllRequests))
                .await
                .expect("connect waiting script");
        drop(_guard);
        assert!(runtime.is_alive());
        let info = runtime.close_with_grace(Duration::from_secs(3)).await;
        assert!(info.graceful, "close should be graceful: {info}");
        assert!(runtime.is_closed());
        // Idempotent close returns the same info.
        let second = runtime.close().await;
        assert_eq!(second, info);
    }

    // Drop is best-effort cancellation only; this verifies dropping does not
    // block. Deterministic child cleanup is covered by the real-process
    // explicit-close tests above.
    #[tokio::test(flavor = "current_thread")]
    async fn dropped_runtime_aborts_supervisor_without_blocking() {
        let (client_transport, agent_transport) = Channel::duplex();
        let agent_task = tokio::spawn(async move { Agent.v1().connect_to(agent_transport).await });
        let runtime = AcpRuntime::connect_transport(client_transport, Arc::new(CancelAllRequests))
            .await
            .expect("connect");
        drop(runtime);
        agent_task.abort();
        let _ = agent_task.await;
    }
}
