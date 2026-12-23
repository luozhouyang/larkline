//! Spawn and stream a local agent CLI.
//!
//! The bridge never links an agent: it runs the installed `claude`/`codex`
//! binary, writes the prompt on stdin, and translates line-delimited JSON.
//! The process is killed when the handle is dropped, which is what makes
//! `/stop` and daemon shutdown predictable.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use crate::{
    AgentEvent, BridgePromptContext, ClaudeArgsInput, ClaudeStreamTranslator,
    CodexAppServerTranslator, CodexArgsInput, CodexFinishReason, CodexJsonlTranslator,
    CodexThreadConfig, PermissionResponse, QuestionAnswer, approval_response,
    approval_response_for_session, build_bridge_system_prompt, build_claude_args, build_codex_args,
    error_response, initialize_request, permissions_response, permissions_response_for_session,
    prefix_bridge_system_prompt, request_id_string, success_response, thread_resume_request,
    thread_start_request, turn_start_request, user_message_json,
};
use anyhow::{Context as _, anyhow};
use larkline_core::AgentKind;
use tokio::io::AsyncWriteExt;
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

/// Maximum accepted protocol line on an agent's stdout.
const AGENT_PROTOCOL_MAX_LINE_BYTES: usize = 4 * 1024 * 1024;

use crate::driver_run::DriverRun;
use crate::opencode::AcpRun;
use larkline_core::domain::permission::RunPermissions;

#[derive(Debug, Clone)]
pub struct AgentSpec {
    pub kind: AgentKind,
    /// Whether this run can present an approval card.
    ///
    /// IM runs do; comment and meeting runs have their own loops and no card
    /// flow, so they keep the agent's one-shot behavior (Claude print-mode
    /// auto-deny / Codex `approval_policy=never`) instead of blocking on a
    /// prompt nobody can answer.
    pub approvals: bool,
    pub binary: PathBuf,
    pub cwd: PathBuf,
    pub prompt: String,
    pub session_id: Option<String>,
    pub model: Option<String>,
    /// Reasoning effort level forwarded to the adapter (`--effort` for Claude,
    /// `-c model_reasoning_effort="..."` for Codex).
    pub effort: Option<String>,
    /// Profile-resolved access policy for this run. The adapters turn it into
    /// Codex's `--sandbox` and Claude's `--permission-mode`.
    pub permissions: RunPermissions,
    /// Image paths for Codex's `--image`. Empty for Claude: the TS bridge
    /// passes image paths to Claude in the prompt text instead.
    pub images: Vec<String>,
    pub bot_open_id: Option<String>,
    pub bot_name: Option<String>,
    /// Extra CLI arguments from `agents.providers.<id>.args`.
    pub extra_args: Vec<String>,
    /// Explicit Codex native mode from `agents.providers.codex.mode` or the
    /// configured transport. `None` keeps the legacy approval/sandbox choice.
    pub codex_mode: Option<crate::native::codex::CodexNativeMode>,
}

enum Translator {
    Claude(ClaudeStreamTranslator),
    Codex(CodexJsonlTranslator),
}

impl Translator {
    fn translate(&mut self, line: &str) -> Vec<AgentEvent> {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            let preview = crate::process::redact_for_log(line, 512);
            tracing::debug!(line = %preview, "non-json agent output");
            return Vec::new();
        };
        match self {
            Translator::Claude(translator) => translator.translate(&value),
            Translator::Codex(translator) => translator.translate(&value),
        }
    }

    fn finish(&mut self) -> Vec<AgentEvent> {
        match self {
            Translator::Claude(_) => Vec::new(),
            Translator::Codex(translator) => translator.finish(CodexFinishReason::Failed),
        }
    }
}

pub struct AgentProcess {
    backend: Backend,
}

// One instance lives inside `AgentProcess`; the size difference between the
// line and app-server states is irrelevant next to the child process.
// `Backend::Acp` wraps the shared OpenCode ACP run handle; every public
// handle method matches on this enum so the caller-facing API stays stable.
#[allow(clippy::large_enum_variant)]
enum Backend {
    /// `claude -p` or `codex exec --json`: newline-delimited output, optional
    /// control-protocol stdin for Claude approvals.
    Line {
        child: Child,
        pid: u32,
        stdout: crate::process::ProtocolLineReader<ChildStdout>,
        translator: Translator,
        stdin: Option<ChildStdin>,
        /// Removed on drop: the agent has already read it by then.
        _system_prompt: Option<TempFile>,
    },
    /// `codex app-server`: JSON-RPC over stdio with server-initiated approval
    /// requests.
    CodexAppServer {
        child: Child,
        pid: u32,
        server: Box<CodexAppServer>,
        /// Removed on drop: the agent has already read it by then.
        _system_prompt: Option<TempFile>,
    },
    /// One OpenCode ACP run on the adapter's lazily started shared process.
    Acp(AcpRun),
    /// A run owned by a unified `AgentDriver` (Pi/OMP and future providers).
    Driver(DriverRun),
}

/// Kills a spawned child's process tree if setup fails before the handle is
/// constructed. Disarm once ownership is handed to [`AgentProcess`].
struct SpawnGuard {
    pid: u32,
}

impl SpawnGuard {
    fn new(pid: u32) -> Self {
        Self { pid }
    }

    fn disarm(&mut self) {
        self.pid = 0;
    }
}

impl Drop for SpawnGuard {
    fn drop(&mut self) {
        if self.pid != 0 {
            crate::process::kill_process_tree_sync(self.pid, true);
        }
    }
}

struct CodexServerRequest {
    id: serde_json::Value,
    method: String,
    params: serde_json::Value,
}

struct CodexAppServer {
    /// `None` after the run closes stdin (dropping the handle is what lets the
    /// child see EOF; `shutdown` alone does not close a process pipe).
    stdin: Option<ChildStdin>,
    stdout: crate::process::ProtocolLineReader<ChildStdout>,
    translator: CodexAppServerTranslator,
    /// Server requests waiting for a card decision, keyed by the request id as
    /// rendered into the card payload.
    pending: HashMap<String, CodexServerRequest>,
    /// Messages read while waiting for a setup response; processed in order by
    /// `next_events` so nothing is lost.
    buffered: std::collections::VecDeque<serde_json::Value>,
    /// A synthetic `System` event emitted after `thread/start` succeeds.
    pending_events: std::collections::VecDeque<AgentEvent>,
    next_id: u64,
}

impl CodexAppServer {
    fn new(stdin: ChildStdin, stdout: crate::process::ProtocolLineReader<ChildStdout>) -> Self {
        Self {
            stdin: Some(stdin),
            stdout,
            translator: CodexAppServerTranslator::new(),
            pending: HashMap::new(),
            buffered: std::collections::VecDeque::new(),
            pending_events: std::collections::VecDeque::new(),
            // 1 is used by `initialize`.
            next_id: 2,
        }
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    async fn send(&mut self, frame: &serde_json::Value) -> anyhow::Result<()> {
        let Some(stdin) = self.stdin.as_mut() else {
            anyhow::bail!("codex app-server stdin is closed");
        };
        let mut line = frame.to_string();
        line.push('\n');
        stdin
            .write_all(line.as_bytes())
            .await
            .context("failed to write a codex app-server frame")?;
        stdin.flush().await.ok();
        Ok(())
    }

    async fn read_value(&mut self) -> anyhow::Result<serde_json::Value> {
        let line = match self.stdout.next_line().await {
            Ok(Some(line)) => line,
            Ok(None) => anyhow::bail!("codex app-server closed stdout"),
            Err(err) => {
                anyhow::bail!(
                    "failed to read codex app-server stdout: {}",
                    crate::process::redact_for_log(&err.message, 512)
                )
            }
        };
        serde_json::from_str(line.trim()).with_context(|| {
            format!(
                "invalid codex app-server JSON: {}",
                crate::process::redact_for_log(line.trim(), 512)
            )
        })
    }

    /// Send one request and wait for its response, buffering notifications and
    /// server requests that arrive in between.
    async fn request(
        &mut self,
        frame: serde_json::Value,
        timeout: Duration,
    ) -> anyhow::Result<serde_json::Value> {
        let id = frame.get("id").cloned().unwrap_or(serde_json::Value::Null);
        self.send(&frame).await?;
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let value = tokio::time::timeout_at(deadline, self.read_value())
                .await
                .context("timed out waiting for a codex app-server response")??;
            if value.get("method").is_none() && value.get("id") == Some(&id) {
                if let Some(error) = value.get("error") {
                    anyhow::bail!(
                        "codex app-server error: {}",
                        crate::process::redact_json_for_log(error, 512)
                    );
                }
                return Ok(value);
            }
            self.buffered.push_back(value);
        }
    }

    async fn respond_to_permission(
        &mut self,
        request_id: &str,
        response: PermissionResponse,
    ) -> anyhow::Result<()> {
        let Some(pending) = self.pending.remove(request_id) else {
            anyhow::bail!("no pending codex approval request with id {request_id}");
        };
        let allow = !matches!(response, PermissionResponse::Deny { .. });
        let session = matches!(response, PermissionResponse::AllowForSession { .. });
        let frame = match pending.method.as_str() {
            "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" => {
                if session {
                    approval_response_for_session(&pending.id, allow)
                } else {
                    approval_response(&pending.id, allow)
                }
            }
            "item/permissions/requestApproval" => {
                let requested = pending
                    .params
                    .get("permissions")
                    .unwrap_or(&serde_json::Value::Null);
                if session {
                    permissions_response_for_session(&pending.id, allow, requested)
                } else {
                    permissions_response(&pending.id, allow, requested)
                }
            }
            other => error_response(
                &pending.id,
                -32601,
                &format!("unsupported codex approval request: {other}"),
            ),
        };
        self.send(&frame).await
    }

    async fn respond_to_question(
        &mut self,
        request_id: &str,
        answers: &[QuestionAnswer],
    ) -> anyhow::Result<()> {
        let Some(pending) = self.pending.remove(request_id) else {
            anyhow::bail!("no pending codex question request with id {request_id}");
        };
        if pending.method != "item/tool/requestUserInput" {
            anyhow::bail!(
                "codex request {request_id} is not a user-input request: {}",
                pending.method
            );
        }
        let answers: serde_json::Map<String, serde_json::Value> = answers
            .iter()
            .map(|answer| {
                (
                    answer.question_id.clone(),
                    serde_json::json!({ "answers": answer.answers }),
                )
            })
            .collect();
        let frame = success_response(&pending.id, serde_json::json!({ "answers": answers }));
        self.send(&frame).await
    }

    async fn next_events(&mut self) -> Option<Vec<AgentEvent>> {
        if let Some(event) = self.pending_events.pop_front() {
            return Some(vec![event]);
        }
        loop {
            let value = if let Some(value) = self.buffered.pop_front() {
                value
            } else {
                match self.read_value().await {
                    Ok(value) => value,
                    Err(err) => {
                        tracing::warn!(error = %err, "codex app-server read failed");
                        return None;
                    }
                }
            };
            let Some(method) = value.get("method").and_then(serde_json::Value::as_str) else {
                // A response to a client request that setup did not consume.
                let preview = crate::process::redact_json_for_log(&value, 512);
                tracing::debug!(response = %preview, "unexpected codex app-server response");
                continue;
            };
            let params = value
                .get("params")
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            if let Some(id) = value.get("id") {
                let key = request_id_string(id);
                self.pending.insert(
                    key.clone(),
                    CodexServerRequest {
                        id: id.clone(),
                        method: method.to_string(),
                        params: params.clone(),
                    },
                );
                if let Some(event) = self
                    .translator
                    .translate_server_request(id, method, &params)
                {
                    return Some(vec![event]);
                }
                // A request the bridge cannot surface still needs an answer,
                // otherwise the turn waits forever.
                let response =
                    error_response(id, -32601, "larkline does not support this codex request");
                if let Err(err) = self.send(&response).await {
                    tracing::warn!(error = %err, "cannot decline an unsupported codex request");
                }
                self.pending.remove(&key);
                continue;
            }
            let events = self.translator.translate_notification(method, &params);
            if !events.is_empty() {
                return Some(events);
            }
        }
    }
}

/// Build the adapter argv and the stdin prompt for one run.
///
/// Extracted from [`AgentProcess::spawn`] so argv construction is testable
/// without spawning a process. The permission policy flows through
/// [`AgentSpec::permissions`] into `build_claude_args` /
/// `build_codex_args`; TypeScript does the same through `AgentRunOptions`.
fn build_agent_args(
    spec: &AgentSpec,
    system_prompt_file: &Path,
) -> anyhow::Result<(Vec<String>, String)> {
    match spec.kind {
        AgentKind::Pi | AgentKind::Omp => {
            anyhow::bail!(
                "{} runs require the unified AgentDriver runtime",
                spec.kind.display_name()
            )
        }
        AgentKind::Claude => {
            let approvals = spec.approvals && spec.permissions.claude_approvals_enabled();
            let mut args = build_claude_args(&ClaudeArgsInput {
                permission_mode: Some(spec.permissions.claude_permission_mode().as_str()),
                system_prompt_file: Some(system_prompt_file),
                session_id: spec.session_id.as_deref(),
                model: spec.model.as_deref(),
                effort: spec.effort.as_deref(),
                stream_json_input: approvals,
                permission_prompt_tool: approvals,
            });
            args.extend(spec.extra_args.iter().cloned());
            Ok((
                args,
                if approvals {
                    user_message_json(&spec.prompt)
                } else {
                    spec.prompt.clone()
                },
            ))
        }
        AgentKind::Opencode => {
            anyhow::bail!("opencode runs require the OpenCode ACP adapter")
        }
        AgentKind::Codex => {
            let args = build_codex_args(&CodexArgsInput {
                cwd: spec.cwd.to_string_lossy().into_owned(),
                sandbox: spec.permissions.sandbox(),
                thread_id: spec.session_id.clone(),
                images: spec.images.clone(),
                ignore_user_config: false,
                ignore_rules: None,
                model: spec.model.clone(),
                effort: spec.effort.clone(),
            })
            .map_err(|e| anyhow!("invalid codex arguments: {e}"))?;
            let mut args = args;
            args.extend(spec.extra_args.iter().cloned());
            // Codex has no `--append-system-prompt-file`; the system prompt is
            // prepended to the stdin prompt instead.
            Ok((
                args,
                prefix_bridge_system_prompt(
                    &spec.prompt,
                    Some(&BridgePromptContext {
                        bot_open_id: spec.bot_open_id.clone(),
                        bot_name: spec.bot_name.clone(),
                    }),
                ),
            ))
        }
    }
}

fn response_thread_id(response: &serde_json::Value) -> Option<String> {
    response
        .pointer("/result/thread/id")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
}

impl AgentProcess {
    /// Wrap an ACP run handle created by `OpenCodeAdapter`.
    pub fn from_acp(run: AcpRun) -> Self {
        Self {
            backend: Backend::Acp(run),
        }
    }

    /// Wrap a unified-driver run behind the legacy process handle.
    pub fn from_driver(run: DriverRun) -> Self {
        Self {
            backend: Backend::Driver(run),
        }
    }

    pub async fn spawn(spec: AgentSpec) -> anyhow::Result<Self> {
        let system_prompt = build_bridge_system_prompt(Some(&BridgePromptContext {
            bot_open_id: spec.bot_open_id.clone(),
            bot_name: spec.bot_name.clone(),
        }));

        let system_prompt_file = TempFile::new(&system_prompt)?;
        let use_codex_app_server = if spec.kind == AgentKind::Codex {
            match spec.codex_mode {
                Some(crate::native::codex::CodexNativeMode::AppServer) => true,
                Some(crate::native::codex::CodexNativeMode::ExecJson) => false,
                None => spec.approvals && spec.permissions.codex_approvals_enabled(),
            }
        } else {
            false
        };
        if use_codex_app_server {
            return Self::spawn_codex_app_server(spec, system_prompt, system_prompt_file).await;
        }
        let (args, stdin_prompt) = build_agent_args(&spec, &system_prompt_file.path)?;

        tracing::info!(
            agent = spec.kind.binary_name(),
            cwd = %spec.cwd.display(),
            resume = spec.session_id.is_some(),
            access = spec.permissions.effective_access().as_str(),
            sandbox = spec.permissions.sandbox().as_str(),
            claude_permission_mode = spec.permissions.claude_permission_mode().as_str(),
            "spawning agent"
        );

        let mut command = command_for(&spec.binary, &args, &spec.cwd)?;
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut attempts = 0u8;
        let mut child = loop {
            match command.spawn() {
                Ok(child) => break child,
                Err(err) if err.raw_os_error() == Some(26) && attempts < 10 => {
                    attempts += 1;
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                Err(err) => {
                    return Err(err)
                        .with_context(|| format!("failed to spawn {}", spec.binary.display()));
                }
            }
        };

        let pid = child.id().unwrap_or(0);
        let mut spawn_guard = SpawnGuard::new(pid);
        let stdout = match child.stdout.take() {
            Some(stdout) => stdout,
            None => {
                if pid != 0 {
                    crate::process::kill_process_tree(pid, true).await;
                }
                return Err(anyhow!("agent stdout was not captured"));
            }
        };
        if let Some(stderr) = child.stderr.take() {
            crate::process::spawn_stderr_log_drain(stderr, "agent stderr");
        }
        // Claude approval runs keep stdin open: the control protocol writes
        // `control_response` frames there while the agent is blocked on a
        // permission prompt. Everything else remains a one-shot prompt.
        let approvals = spec.approvals
            && spec.kind == AgentKind::Claude
            && spec.permissions.claude_approvals_enabled();
        let stdin = if let Some(mut stdin) = child.stdin.take() {
            // `stream-json` input is newline-delimited; a one-shot text prompt
            // is written verbatim (the CLI reads it until EOF).
            let mut payload = stdin_prompt.into_bytes();
            if approvals {
                payload.push(b'\n');
            }
            stdin
                .write_all(&payload)
                .await
                .context("failed to write prompt to agent stdin")?;
            if approvals {
                Some(stdin)
            } else {
                stdin.shutdown().await.ok();
                None
            }
        } else {
            None
        };

        let translator = match spec.kind {
            AgentKind::Claude => Translator::Claude(ClaudeStreamTranslator::new()),
            AgentKind::Codex => Translator::Codex(CodexJsonlTranslator::new()),
            AgentKind::Opencode | AgentKind::Pi | AgentKind::Omp => {
                return Err(anyhow!(
                    "{} runs require a dedicated runtime adapter",
                    spec.kind.display_name()
                ));
            }
        };

        spawn_guard.disarm();
        Ok(Self {
            backend: Backend::Line {
                child,
                pid,
                stdout: crate::process::ProtocolLineReader::new(
                    stdout,
                    AGENT_PROTOCOL_MAX_LINE_BYTES,
                ),
                translator,
                stdin,
                _system_prompt: Some(system_prompt_file),
            },
        })
    }

    /// Start `codex app-server`, initialize it, open (or resume) a thread and
    /// start the turn. The prompt travels in `turn/start`, not on stdin.
    async fn spawn_codex_app_server(
        spec: AgentSpec,
        system_prompt: String,
        system_prompt_file: TempFile,
    ) -> anyhow::Result<Self> {
        tracing::info!(
            agent = "codex",
            cwd = %spec.cwd.display(),
            resume = spec.session_id.is_some(),
            access = spec.permissions.effective_access().as_str(),
            sandbox = spec.permissions.sandbox().as_str(),
            approval_policy = "on-request",
            "spawning codex app-server"
        );
        let args = vec!["app-server".to_string()];
        let mut command = command_for(&spec.binary, &args, &spec.cwd)?;
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut attempts = 0u8;
        let mut child = loop {
            match command.spawn() {
                Ok(child) => break child,
                Err(err) if err.raw_os_error() == Some(26) && attempts < 10 => {
                    attempts += 1;
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                Err(err) => {
                    return Err(err).with_context(|| {
                        format!("failed to spawn {} app-server", spec.binary.display())
                    });
                }
            }
        };
        let pid = child.id().unwrap_or(0);
        let mut spawn_guard = SpawnGuard::new(pid);
        let stdout = match child.stdout.take() {
            Some(stdout) => stdout,
            None => {
                if pid != 0 {
                    crate::process::kill_process_tree(pid, true).await;
                }
                return Err(anyhow!("codex app-server stdout was not captured"));
            }
        };
        if let Some(stderr) = child.stderr.take() {
            crate::process::spawn_stderr_log_drain(stderr, "codex app-server stderr");
        }
        let stdin = match child.stdin.take() {
            Some(stdin) => stdin,
            None => {
                if pid != 0 {
                    crate::process::kill_process_tree(pid, true).await;
                }
                return Err(anyhow!("codex app-server stdin was not captured"));
            }
        };
        let mut server = CodexAppServer::new(
            stdin,
            crate::process::ProtocolLineReader::new(stdout, AGENT_PROTOCOL_MAX_LINE_BYTES),
        );

        const SETUP_TIMEOUT: Duration = Duration::from_secs(30);
        server
            .request(initialize_request(1), SETUP_TIMEOUT)
            .await
            .context("codex app-server initialize failed")?;

        let config = CodexThreadConfig {
            cwd: spec.cwd.to_string_lossy().into_owned(),
            sandbox: spec.permissions.sandbox(),
            model: spec.model.clone(),
            effort: spec.effort.clone(),
            developer_instructions: Some(system_prompt),
        };
        let mut resume_notice = None;
        let thread_id = match spec.session_id.as_deref() {
            Some(session_id) => {
                let id = server.alloc_id();
                match server
                    .request(
                        thread_resume_request(id, session_id, &config),
                        SETUP_TIMEOUT,
                    )
                    .await
                {
                    Ok(response) => response_thread_id(&response)
                        .ok_or_else(|| anyhow!("codex app-server resume returned no thread id"))?,
                    Err(err) => {
                        let reason = crate::process::redact_for_log(&err.to_string(), 300);
                        tracing::warn!(
                            error = %reason,
                            "cannot resume the codex thread; starting a new one"
                        );
                        resume_notice = Some(format!(
                            "上次 Codex 会话无法恢复，已开启新会话。原因：{reason}"
                        ));
                        let id = server.alloc_id();
                        let response = server
                            .request(thread_start_request(id, &config), SETUP_TIMEOUT)
                            .await
                            .context("codex app-server thread/start failed")?;
                        response_thread_id(&response).ok_or_else(|| {
                            anyhow!("codex app-server start returned no thread id")
                        })?
                    }
                }
            }
            None => {
                let id = server.alloc_id();
                let response = server
                    .request(thread_start_request(id, &config), SETUP_TIMEOUT)
                    .await
                    .context("codex app-server thread/start failed")?;
                response_thread_id(&response)
                    .ok_or_else(|| anyhow!("codex app-server start returned no thread id"))?
            }
        };

        let turn_request_id = server.alloc_id();
        server
            .request(
                turn_start_request(turn_request_id, &thread_id, &spec.prompt, &spec.images),
                SETUP_TIMEOUT,
            )
            .await
            .context("codex app-server turn/start failed")?;

        server.pending_events.push_back(AgentEvent::System {
            session_id: Some(thread_id.clone()),
            thread_id: Some(thread_id),
            cwd: Some(spec.cwd.to_string_lossy().into_owned()),
            model: spec.model,
        });
        if let Some(message) = resume_notice {
            server
                .pending_events
                .push_back(AgentEvent::Notice { message });
        }

        spawn_guard.disarm();
        Ok(Self {
            backend: Backend::CodexAppServer {
                child,
                pid,
                server: Box::new(server),
                _system_prompt: Some(system_prompt_file),
            },
        })
    }

    /// Next translated event batch, or `None` at EOF.
    pub async fn next_events(&mut self) -> Option<Vec<AgentEvent>> {
        match &mut self.backend {
            Backend::Line {
                stdout, translator, ..
            } => match stdout.next_line().await {
                Ok(Some(line)) => Some(translator.translate(line.trim_end())),
                Ok(None) => None,
                Err(err) => {
                    tracing::warn!(
                        error = %crate::process::redact_for_log(&err.message, 512),
                        "agent stdout read failed"
                    );
                    None
                }
            },
            Backend::CodexAppServer { server, .. } => server.next_events().await,
            Backend::Acp(run) => run.next_events().await,
            Backend::Driver(run) => run.next_events().await,
        }
    }

    /// Answer a pending permission prompt.
    pub async fn respond_to_permission(
        &mut self,
        request_id: &str,
        response: PermissionResponse,
    ) -> anyhow::Result<()> {
        match &mut self.backend {
            Backend::Line { stdin, .. } => {
                let Some(stdin) = stdin.as_mut() else {
                    anyhow::bail!("agent stdin is closed; cannot answer the permission request");
                };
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
                let mut line = frame.to_string();
                line.push('\n');
                stdin
                    .write_all(line.as_bytes())
                    .await
                    .context("failed to write a permission response to agent stdin")?;
                stdin.flush().await.ok();
                Ok(())
            }
            Backend::CodexAppServer { server, .. } => {
                server.respond_to_permission(request_id, response).await
            }
            Backend::Acp(_) => {
                let _ = (request_id, response);
                anyhow::bail!(
                    "ACP permission responses are handled by the ACP interaction broker, not AgentProcess::respond_to_permission"
                )
            }
            Backend::Driver(run) => run
                .respond_to_permission(request_id, response)
                .await
                .map_err(|err| anyhow!(err.message)),
        }
    }

    /// Answer a user-question request (Claude `AskUserQuestion`, Codex
    /// `request_user_input`).
    pub async fn respond_to_question(
        &mut self,
        request_id: &str,
        raw_input: &serde_json::Value,
        answers: &[QuestionAnswer],
    ) -> anyhow::Result<()> {
        match &mut self.backend {
            Backend::Line { stdin, .. } => {
                let Some(stdin) = stdin.as_mut() else {
                    anyhow::bail!("agent stdin is closed; cannot answer the question");
                };
                let mut updated = raw_input.clone();
                let map: serde_json::Map<String, serde_json::Value> = answers
                    .iter()
                    .map(|answer| {
                        (
                            answer.question_id.clone(),
                            serde_json::Value::String(answer.answers.join(", ")),
                        )
                    })
                    .collect();
                updated["answers"] = serde_json::Value::Object(map);
                let frame = serde_json::json!({
                    "type": "control_response",
                    "response": {
                        "subtype": "success",
                        "request_id": request_id,
                        "response": { "behavior": "allow", "updatedInput": updated }
                    }
                });
                let mut line = frame.to_string();
                line.push('\n');
                stdin
                    .write_all(line.as_bytes())
                    .await
                    .context("failed to write a question answer to agent stdin")?;
                stdin.flush().await.ok();
                Ok(())
            }
            Backend::CodexAppServer { server, .. } => {
                server.respond_to_question(request_id, answers).await
            }
            Backend::Acp(_) => {
                let _ = (request_id, raw_input, answers);
                anyhow::bail!(
                    "ACP interactions are handled by the ACP interaction broker, not AgentProcess::respond_to_question"
                )
            }
            Backend::Driver(run) => run
                .respond_to_question(request_id, raw_input, answers)
                .await
                .map_err(|err| anyhow!(err.message)),
        }
    }

    /// Close the agent stdin so a finished process can exit.
    ///
    /// Idempotent; a non-approval run already closed stdin at spawn.
    pub async fn close_stdin(&mut self) {
        match &mut self.backend {
            Backend::Line { stdin, .. } => {
                if let Some(mut stdin) = stdin.take() {
                    stdin.shutdown().await.ok();
                }
            }
            Backend::CodexAppServer { server, .. } => {
                if let Some(mut stdin) = server.stdin.take() {
                    stdin.shutdown().await.ok();
                }
            }
            Backend::Acp(_) => {
                // The shared ACP process stays alive across runs; stdin is
                // owned by the adapter and closed by `OpenCodeAdapter::close`.
            }
            Backend::Driver(run) => run.close_stdin().await,
        }
    }

    /// Flush a terminal event when the child exits without one.
    pub async fn finish(&mut self) -> Vec<AgentEvent> {
        match &mut self.backend {
            Backend::Acp(run) => return run.finish().await,
            Backend::Driver(run) => return run.finish().await,
            Backend::Line {
                translator,
                child,
                pid,
                ..
            } => {
                let events = translator.finish();
                match child.wait().await {
                    Ok(status) => tracing::info!(%status, "agent exited"),
                    Err(err) => tracing::warn!(error = %err, "agent wait failed"),
                }
                if *pid != 0 {
                    crate::process::cleanup_process_group(*pid).await;
                    *pid = 0;
                }
                events
            }
            Backend::CodexAppServer {
                server, child, pid, ..
            } => {
                let events = server.translator.finish();
                match child.wait().await {
                    Ok(status) => tracing::info!(%status, "agent exited"),
                    Err(err) => tracing::warn!(error = %err, "agent wait failed"),
                }
                if *pid != 0 {
                    crate::process::cleanup_process_group(*pid).await;
                    *pid = 0;
                }
                events
            }
        }
    }

    pub async fn kill(&mut self) {
        match &mut self.backend {
            Backend::Acp(run) => run.kill().await,
            Backend::Driver(run) => run.kill().await,
            Backend::Line { child, pid, .. } | Backend::CodexAppServer { child, pid, .. } => {
                if *pid != 0 {
                    crate::process::kill_process_tree(*pid, true).await;
                    let _ = child.kill().await;
                    *pid = 0;
                } else {
                    let _ = child.kill().await;
                }
            }
        }
    }
}

impl Drop for AgentProcess {
    fn drop(&mut self) {
        match &mut self.backend {
            Backend::Line { pid, .. } | Backend::CodexAppServer { pid, .. } => {
                if *pid != 0 {
                    crate::process::kill_process_tree_sync(*pid, true);
                    *pid = 0;
                }
            }
            Backend::Acp(_) | Backend::Driver(_) => {}
        }
    }
}

fn command_for(binary: &Path, args: &[String], cwd: &Path) -> anyhow::Result<Command> {
    #[cfg(windows)]
    {
        if crate::detect::needs_cmd_shim(binary) {
            // `.cmd` shims cannot be executed directly by CreateProcess;
            // route through cmd.exe with BatBadBut-safe escaping.
            let mut command = crate::process::cmd_shim_tokio_command(binary, args, cwd)
                .map_err(anyhow::Error::msg)?;
            crate::process::apply_agent_env(&mut command, &std::collections::BTreeMap::new());
            crate::process::configure_process_group(&mut command);
            return Ok(command);
        }
    }
    let mut command = Command::new(binary);
    command.args(args).current_dir(cwd);
    crate::process::apply_agent_env(&mut command, &std::collections::BTreeMap::new());
    crate::process::configure_process_group(&mut command);
    Ok(command)
}

struct TempFile {
    path: PathBuf,
}

impl TempFile {
    fn new(contents: &str) -> std::io::Result<Self> {
        let path = std::env::temp_dir().join(format!(
            "larkline-system-{}-{}.md",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)?;
            use std::io::Write as _;
            file.write_all(contents.as_bytes())?;
        }
        #[cfg(not(unix))]
        {
            std::fs::write(&path, contents)?;
        }
        Ok(Self { path })
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use larkline_core::domain::permission::AccessMode;

    fn spec(kind: AgentKind, permissions: RunPermissions) -> AgentSpec {
        AgentSpec {
            kind,
            approvals: true,
            binary: PathBuf::from("/nonexistent/agent"),
            cwd: PathBuf::from("/work"),
            prompt: "hello".into(),
            session_id: None,
            model: None,
            effort: None,
            permissions,
            images: Vec::new(),
            bot_open_id: None,
            bot_name: None,
            extra_args: Vec::new(),
            codex_mode: None,
        }
    }

    fn permissions(default_access: AccessMode, max_access: AccessMode) -> RunPermissions {
        RunPermissions {
            default_access,
            max_access,
            claude_permission_mode: None,
        }
    }

    #[test]
    fn extra_provider_args_are_appended_to_claude_and_codex_argv() {
        let claude = AgentSpec {
            extra_args: vec!["--configured-flag".into()],
            ..spec(AgentKind::Claude, RunPermissions::default())
        };
        let (args, _) = build_agent_args(&claude, Path::new("/tmp/system.md")).unwrap();
        assert_eq!(args.last().map(String::as_str), Some("--configured-flag"));

        let codex = AgentSpec {
            extra_args: vec!["--configured-flag".into()],
            ..spec(AgentKind::Codex, RunPermissions::default())
        };
        let (args, _) = build_agent_args(&codex, Path::new("/tmp/system.md")).unwrap();
        assert_eq!(args.last().map(String::as_str), Some("--configured-flag"));
    }

    fn arg_after<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
        args.windows(2)
            .find(|window| window[0] == flag)
            .map(|window| window[1].as_str())
    }

    #[test]
    fn claude_argv_reflects_the_effective_access() {
        for (access, expected) in [
            (AccessMode::ReadOnly, "plan"),
            (AccessMode::Workspace, "acceptEdits"),
            (AccessMode::Full, "bypassPermissions"),
        ] {
            let (args, stdin) = build_agent_args(
                &spec(AgentKind::Claude, permissions(access, access)),
                Path::new("/tmp/system.md"),
            )
            .expect("claude args");
            assert_eq!(
                arg_after(&args, "--permission-mode"),
                Some(expected),
                "access {access:?}"
            );
            // Claude gets the prompt on stdin, not argv. Workspace/acceptEdits
            // enables the approval protocol, so the prompt is a stream-json
            // user frame instead of plain text.
            if access == AccessMode::Workspace {
                assert!(stdin.contains("\"text\":\"hello\""), "{stdin}");
                assert!(
                    args.windows(2)
                        .any(|w| w == ["--input-format", "stream-json"])
                );
            } else {
                assert_eq!(stdin, "hello");
                assert!(!args.iter().any(|arg| arg == "--input-format"));
            }
            assert!(!args.iter().any(|arg| arg == "hello"));
        }
    }

    #[test]
    fn non_im_runs_disable_the_approval_protocol() {
        let mut spec = spec(
            AgentKind::Claude,
            permissions(AccessMode::Workspace, AccessMode::Workspace),
        );
        spec.approvals = false;
        let (args, stdin) =
            build_agent_args(&spec, Path::new("/tmp/system.md")).expect("claude args");
        assert_eq!(stdin, "hello");
        assert!(!args.iter().any(|arg| arg == "--input-format"));
        assert!(!args.iter().any(|arg| arg == "--permission-prompt-tool"));
    }

    #[test]
    fn codex_argv_reflects_the_effective_access() {
        for (access, expected) in [
            (AccessMode::ReadOnly, "read-only"),
            (AccessMode::Workspace, "workspace-write"),
            (AccessMode::Full, "danger-full-access"),
        ] {
            let (args, stdin) = build_agent_args(
                &spec(AgentKind::Codex, permissions(access, access)),
                Path::new("/tmp/system.md"),
            )
            .expect("codex args");
            assert_eq!(
                arg_after(&args, "--sandbox"),
                Some(expected),
                "access {access:?}"
            );
            // The Codex system prompt is prepended to stdin.
            assert!(stdin.contains("hello"));
        }
    }

    #[test]
    fn codex_argv_carries_attachment_images_before_the_prompt() {
        let mut spec = spec(
            AgentKind::Codex,
            permissions(AccessMode::Workspace, AccessMode::Workspace),
        );
        spec.images = vec!["/tmp/a.png".into(), "/tmp/b.jpg".into()];
        let (args, _) = build_agent_args(&spec, Path::new("/tmp/system.md")).expect("codex args");

        let images: Vec<_> = args
            .windows(2)
            .filter(|window| window[0] == "--image")
            .map(|window| window[1].as_str())
            .collect();
        assert_eq!(images, ["/tmp/a.png", "/tmp/b.jpg"]);
        // Images live before the `--` separator, which itself precedes stdin.
        let first_image = args.iter().position(|arg| arg == "--image").unwrap();
        let separator = args.iter().position(|arg| arg == "--").unwrap();
        assert!(first_image < separator);
        assert_eq!(args.last().map(String::as_str), Some("-"));
    }

    #[test]
    fn codex_resume_carries_attachment_images_before_the_thread_id() {
        let mut spec = spec(
            AgentKind::Codex,
            permissions(AccessMode::Workspace, AccessMode::Workspace),
        );
        spec.session_id = Some("thread-1".into());
        spec.images = vec!["/tmp/a.png".into()];
        let (args, _) = build_agent_args(&spec, Path::new("/tmp/system.md")).expect("codex args");

        let image = args.iter().position(|arg| arg == "--image").unwrap();
        let thread = args.iter().position(|arg| arg == "thread-1").unwrap();
        assert!(image < thread);
        assert_eq!(args.get(image + 1).map(String::as_str), Some("/tmp/a.png"));
    }

    #[test]
    fn claude_argv_never_receives_image_flags() {
        let mut spec = spec(
            AgentKind::Claude,
            permissions(AccessMode::Workspace, AccessMode::Workspace),
        );
        // Even if the caller fills the field, Claude only gets paths in the
        // prompt text (the TS bridge does the same).
        spec.images = vec!["/tmp/a.png".into()];
        let (args, _) = build_agent_args(&spec, Path::new("/tmp/system.md")).expect("claude args");
        assert!(!args.iter().any(|arg| arg == "--image"));
    }

    #[test]
    fn claude_and_codex_argv_carry_effort_when_selected() {
        let claude = build_agent_args(
            &spec(
                AgentKind::Claude,
                permissions(AccessMode::Full, AccessMode::Full),
            ),
            Path::new("/tmp/system.md"),
        )
        .expect("claude args");
        assert!(!claude.0.iter().any(|arg| arg == "--effort"));

        let codex = build_agent_args(
            &spec(
                AgentKind::Codex,
                permissions(AccessMode::Full, AccessMode::Full),
            ),
            Path::new("/tmp/system.md"),
        )
        .expect("codex args");
        assert!(
            !codex
                .0
                .iter()
                .any(|arg| arg.contains("model_reasoning_effort"))
        );

        let mut claude_spec = spec(
            AgentKind::Claude,
            permissions(AccessMode::Full, AccessMode::Full),
        );
        claude_spec.effort = Some("high".into());
        let (args, _) = build_agent_args(&claude_spec, Path::new("/tmp/system.md"))
            .expect("claude effort args");
        assert!(args.windows(2).any(|w| w == ["--effort", "high"]));

        let mut codex_spec = spec(
            AgentKind::Codex,
            permissions(AccessMode::Full, AccessMode::Full),
        );
        codex_spec.effort = Some("medium".into());
        let (args, _) =
            build_agent_args(&codex_spec, Path::new("/tmp/system.md")).expect("codex effort args");
        assert!(
            args.windows(2)
                .any(|w| w == ["-c", "model_reasoning_effort=\"medium\""])
        );
    }

    #[cfg(target_os = "linux")]
    fn linux_pid_running(pid: u32) -> bool {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            return false;
        };
        let Some(end) = stat.rfind(')') else {
            return false;
        };
        let state = stat[end + 1..].trim_start().chars().next();
        !matches!(state, Some('Z' | 'X' | 'x'))
    }

    #[cfg(target_os = "linux")]
    async fn wait_for_grandchild_pid(dir: &Path) -> u32 {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            if let Ok(entries) = std::fs::read_dir(dir) {
                for entry in entries.flatten() {
                    let name = entry.file_name();
                    if name.to_string_lossy().starts_with("grandchild-")
                        && let Ok(text) = std::fs::read_to_string(entry.path())
                        && let Ok(pid) = text.trim().parse::<u32>()
                    {
                        return pid;
                    }
                }
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "grandchild pid file was not written"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    #[cfg(target_os = "linux")]
    async fn wait_until_dead(pid: u32) {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        while linux_pid_running(pid) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "descendant {pid} was not terminated with the agent process tree"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn killing_and_dropping_agent_process_terminates_descendants() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let script = dir.path().join("fake-claude");
        std::fs::write(
            &script,
            "#!/bin/sh\nd=\"$(dirname \"$0\")\"\nsleep 30 &\necho $! > \"$d/grandchild-$$.pid\"\nwait\n",
        )
        .expect("write script");
        let mut file_perms = std::fs::metadata(&script).unwrap().permissions();
        file_perms.set_mode(0o755);
        std::fs::set_permissions(&script, file_perms).unwrap();

        let make_spec = || {
            let mut spec = spec(
                AgentKind::Claude,
                permissions(AccessMode::Workspace, AccessMode::Workspace),
            );
            spec.binary = script.clone();
            spec.cwd = dir.path().to_path_buf();
            spec.approvals = false;
            spec
        };

        let mut process = AgentProcess::spawn(make_spec())
            .await
            .expect("spawn fake claude");
        let grandchild = wait_for_grandchild_pid(dir.path()).await;
        assert!(
            linux_pid_running(grandchild),
            "grandchild {grandchild} should run"
        );
        process.kill().await;
        wait_until_dead(grandchild).await;

        for entry in std::fs::read_dir(dir.path()).unwrap().flatten() {
            if entry
                .file_name()
                .to_string_lossy()
                .starts_with("grandchild-")
            {
                let _ = std::fs::remove_file(entry.path());
            }
        }

        let process = AgentProcess::spawn(make_spec())
            .await
            .expect("spawn fake claude for drop");
        let grandchild = wait_for_grandchild_pid(dir.path()).await;
        assert!(
            linux_pid_running(grandchild),
            "grandchild {grandchild} should run"
        );
        drop(process);
        wait_until_dead(grandchild).await;
    }

    #[test]
    fn clamping_applies_before_argv_is_built() {
        // Requested full, capped at workspace: both adapters must see the cap.
        let capped = permissions(AccessMode::Full, AccessMode::Workspace);
        let (claude, _) = build_agent_args(
            &spec(AgentKind::Claude, capped),
            Path::new("/tmp/system.md"),
        )
        .expect("claude args");
        assert_eq!(arg_after(&claude, "--permission-mode"), Some("acceptEdits"));

        let (codex, _) =
            build_agent_args(&spec(AgentKind::Codex, capped), Path::new("/tmp/system.md"))
                .expect("codex args");
        assert_eq!(arg_after(&codex, "--sandbox"), Some("workspace-write"));
    }
}
