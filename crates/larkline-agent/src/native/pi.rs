//! Pi Coding Agent native RPC provider driver (`pi --mode rpc`).
//!
//! Pi 1.x does not expose an ACP endpoint; its supported long-lived
//! integration protocol is JSONL RPC over stdin/stdout. This driver owns one
//! Pi process per logical session, correlates RPC responses by request id and
//! maps Pi session events onto unified [`AgentEvent`] values.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex, MutexGuard};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use larkline_core::AgentKind;
use larkline_core::domain::AgentCapabilities;
use larkline_core::domain::agent_event::{
    AgentEvent as UnifiedEvent, ContentBlock, MessageRole, NativeEventPayload, ToolInfo,
    ToolResult, UsageInfo,
};
use larkline_core::domain::error::AgentErrorKind;
use larkline_core::domain::ids::{AgentSessionRecordId, ProviderId, SessionId, TurnId};
use larkline_core::domain::runtime::{AgentTransport, ProviderDescriptor};
use larkline_core::ports::agent_driver::{
    AgentDriver, AgentEventSink, AgentSessionHandle, ConfigSnapshot, DriverContext,
    ResumeSessionRequest, SendMessageRequest, SetConfigRequest, StartSessionRequest, TurnHandle,
};

use super::{NativeEnvelopeEmitter, SpawnedProcess, build_config_snapshot, render_prompt};

pub const PI_PROVIDER_ID: &str = ProviderId::PI;
pub const PI_DEFAULT_ARGS: &[&str] = &["--mode", "rpc"];
const PI_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);

/// Configuration for the Pi RPC native driver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiNativeConfig {
    pub binary: PathBuf,
    /// Extra CLI arguments appended after `--mode rpc` and session/model flags.
    pub args: Vec<String>,
    pub env_allowlist: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: Option<PathBuf>,
}

impl Default for PiNativeConfig {
    fn default() -> Self {
        Self {
            binary: PathBuf::from("pi"),
            args: Vec::new(),
            env_allowlist: [
                "HOME",
                "PATH",
                "USER",
                "TMPDIR",
                "TEMP",
                "TMP",
                "XDG_CONFIG_HOME",
                "XDG_DATA_HOME",
                "XDG_CACHE_HOME",
                "XDG_STATE_HOME",
                "PI_CODING_AGENT_DIR",
            ]
            .iter()
            .map(|value| (*value).to_string())
            .collect(),
            env: Vec::new(),
            cwd: None,
        }
    }
}

impl PiNativeConfig {
    pub fn with_binary(mut self, binary: impl Into<PathBuf>) -> Self {
        self.binary = binary.into();
        self
    }

    pub fn with_args(mut self, args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.args = args.into_iter().map(Into::into).collect();
        self
    }

    pub fn descriptor(&self) -> ProviderDescriptor {
        ProviderDescriptor {
            id: ProviderId::new(PI_PROVIDER_ID),
            display_name: AgentKind::Pi.display_name().into(),
            version: None,
            transport: AgentTransport::NativeJsonRpc,
            binary: self.binary.clone(),
        }
    }

    pub fn capabilities_snapshot(&self) -> AgentCapabilities {
        pi_capabilities()
    }

    fn resolved_args(&self, native_session_id: Option<&str>, model: Option<&str>) -> Vec<String> {
        let mut args = vec!["--mode".to_string(), "rpc".to_string()];
        if let Some(model) = model.map(str::trim).filter(|value| !value.is_empty()) {
            if let Some((provider, model_id)) = model.split_once('/') {
                args.extend([
                    "--provider".to_string(),
                    provider.to_string(),
                    "--model".to_string(),
                    model_id.to_string(),
                ]);
            } else {
                args.extend(["--model".to_string(), model.to_string()]);
            }
        }
        if let Some(session) = native_session_id {
            args.extend(["--session".to_string(), session.to_string()]);
        }
        args.extend(self.args.iter().cloned());
        args
    }
}

/// Static capability snapshot for the Pi RPC integration.
pub fn pi_capabilities() -> AgentCapabilities {
    let mut caps = larkline_core::domain::capabilities::static_capabilities(AgentKind::Pi);
    caps.available = true;
    caps.unavailable_reason = None;
    caps.streaming = true;
    caps.thinking = larkline_core::domain::capabilities::CapabilitySupport::Supported;
    caps.tool_updates = true;
    caps.permission_requests = false;
    caps.user_questions = false;
    caps.image_input = false;
    caps.file_attachments = false;
    caps.session_resume = true;
    caps.model_selection = true;
    caps.effort_selection = true;
    caps.mode_selection = false;
    caps.plan_updates = false;
    caps.diff_updates = false;
    caps.usage = true;
    caps.subagents = false;
    caps.native_extensions = vec![
        "pi.rpc".into(),
        "pi.jsonl".into(),
        "pi.session_resume".into(),
        "pi.extension_ui".into(),
    ];
    caps
}

#[derive(Debug, Clone)]
struct PiHandshake {
    session_id: String,
    provider: Option<String>,
}

enum PiCommand {
    StartTurn {
        turn_id: TurnId,
        message: String,
        reply: oneshot::Sender<Result<(), larkline_kernel::domain::AgentError>>,
    },
    Cancel {
        turn_id: TurnId,
        reply: oneshot::Sender<Result<(), larkline_kernel::domain::AgentError>>,
    },
    SetModel {
        provider: String,
        model_id: String,
        reply: oneshot::Sender<Result<(), larkline_kernel::domain::AgentError>>,
    },
    SetThinking {
        level: String,
        reply: oneshot::Sender<Result<(), larkline_kernel::domain::AgentError>>,
    },
    Close {
        reply: oneshot::Sender<()>,
    },
}

enum PendingReply {
    Prompt {
        turn_id: TurnId,
        reply: oneshot::Sender<Result<(), larkline_kernel::domain::AgentError>>,
    },
    Abort {
        turn_id: TurnId,
        reply: oneshot::Sender<Result<(), larkline_kernel::domain::AgentError>>,
    },
    SetModel {
        reply: oneshot::Sender<Result<(), larkline_kernel::domain::AgentError>>,
    },
    SetThinking {
        reply: oneshot::Sender<Result<(), larkline_kernel::domain::AgentError>>,
    },
}

struct PiSession {
    handle: AgentSessionHandle,
    context: DriverContext,
    cwd: PathBuf,
    event_sink: Arc<dyn AgentEventSink>,
    commands: mpsc::Sender<PiCommand>,
    state: Arc<StdMutex<PiSessionMutable>>,
}

struct PiSessionMutable {
    model: Option<String>,
    effort: Option<String>,
    options: BTreeMap<String, String>,
    provider: Option<String>,
    sequence: u64,
    active_turn: Option<TurnId>,
}

struct PiDriverState {
    sessions: HashMap<SessionId, PiSession>,
}

fn lock<T>(value: &StdMutex<T>) -> MutexGuard<'_, T> {
    value
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Native Pi Coding Agent RPC driver.
pub struct PiNativeDriver {
    config: PiNativeConfig,
    state: Arc<StdMutex<PiDriverState>>,
}

impl PiNativeDriver {
    pub fn new(config: PiNativeConfig) -> Self {
        Self {
            config,
            state: Arc::new(StdMutex::new(PiDriverState {
                sessions: HashMap::new(),
            })),
        }
    }

    pub fn config(&self) -> &PiNativeConfig {
        &self.config
    }

    fn resolve(
        &self,
        handle: &AgentSessionHandle,
    ) -> Result<PiSession, larkline_kernel::domain::AgentError> {
        let guard = lock(&self.state);
        let session = guard.sessions.get(&handle.session_id).ok_or_else(|| {
            larkline_kernel::domain::AgentError::with_kind(
                AgentErrorKind::InvalidState,
                format!("unknown Pi session {}", handle.session_id),
            )
        })?;
        if session.handle.agent_session_id != handle.agent_session_id
            || session.handle.provider_id != handle.provider_id
        {
            return Err(larkline_kernel::domain::AgentError::with_kind(
                AgentErrorKind::InvalidState,
                format!(
                    "session handle {} does not match the Pi session",
                    handle.session_id
                ),
            ));
        }
        Ok(PiSession {
            handle: session.handle.clone(),
            context: session.context.clone(),
            cwd: session.cwd.clone(),
            event_sink: session.event_sink.clone(),
            commands: session.commands.clone(),
            state: session.state.clone(),
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn register_session(
        &self,
        context: DriverContext,
        agent_session_id: AgentSessionRecordId,
        cwd: PathBuf,
        model: Option<String>,
        effort: Option<String>,
        event_sink: Arc<dyn AgentEventSink>,
        native_session_id: Option<String>,
        resumed: bool,
    ) -> Result<AgentSessionHandle, larkline_kernel::domain::AgentError> {
        let args = self
            .config
            .resolved_args(native_session_id.as_deref(), model.as_deref());
        let (mut process, handshake) = spawn_and_handshake(&self.config.binary, &args, &cwd)
            .await
            .map_err(|error| {
                larkline_kernel::domain::AgentError::with_kind(
                    AgentErrorKind::SpawnFailed,
                    format!("failed to start pi --mode rpc: {error}"),
                )
            })?;
        let resolved_cwd = self.config.cwd.clone().unwrap_or(cwd);
        let handle = AgentSessionHandle {
            session_id: context.session_id.clone(),
            agent_session_id: agent_session_id.clone(),
            provider_id: ProviderId::new(PI_PROVIDER_ID),
            transport: AgentTransport::NativeJsonRpc,
            native_session_id: Some(handshake.session_id.clone()),
        };
        let (commands_tx, commands_rx) = mpsc::channel::<PiCommand>(16);
        let mutable = Arc::new(StdMutex::new(PiSessionMutable {
            model,
            effort,
            options: BTreeMap::new(),
            provider: handshake.provider,
            sequence: 0,
            active_turn: None,
        }));
        let mut emitter = NativeEnvelopeEmitter::new(
            handle.session_id.clone(),
            handle.agent_session_id.clone(),
            handle.provider_id.clone(),
            0,
        );
        let initial = emitter.emit(
            None,
            if resumed {
                UnifiedEvent::SessionResumed
            } else {
                UnifiedEvent::SessionStarted
            },
            None,
        );
        if let Err(error) = event_sink.publish(initial).await {
            process.close_stdin();
            return Err(error);
        }
        lock(&mutable).sequence = emitter.sequence();
        let handle_for_task = handle.clone();
        let session_state = mutable.clone();
        let sink_for_task = event_sink.clone();
        {
            let mut guard = lock(&self.state);
            guard.sessions.insert(
                handle.session_id.clone(),
                PiSession {
                    handle: handle.clone(),
                    context,
                    cwd: resolved_cwd.clone(),
                    event_sink,
                    commands: commands_tx,
                    state: mutable,
                },
            );
        }
        let native_id = handshake.session_id;
        tokio::spawn(async move {
            run_pi_session(
                process,
                handle_for_task,
                sink_for_task,
                session_state,
                commands_rx,
                emitter,
                native_id,
            )
            .await;
        });
        Ok(handle)
    }
}

async fn spawn_and_handshake(
    binary: &std::path::Path,
    args: &[String],
    cwd: &std::path::Path,
) -> Result<(SpawnedProcess, PiHandshake), String> {
    let mut process =
        SpawnedProcess::spawn(binary, args, cwd).map_err(|error| error.to_string())?;
    process
        .send_value(&json!({"id": "init", "type": "get_state"}))
        .map_err(|error| error.to_string())?;
    let handshake = async {
        loop {
            let Some(line) = process.next_line().await else {
                return Err("pi exited before answering get_state".to_string());
            };
            let Ok(value) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if value.get("type").and_then(Value::as_str) != Some("response") {
                continue;
            }
            if value.get("command").and_then(Value::as_str) != Some("get_state") {
                continue;
            }
            if value
                .get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| id != "init")
            {
                continue;
            }
            if !value
                .get("success")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                return Err(value
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("get_state failed")
                    .to_string());
            }
            let data = value.get("data").cloned().unwrap_or(Value::Null);
            let session_id = data
                .get("sessionId")
                .and_then(Value::as_str)
                .ok_or_else(|| "pi get_state response has no sessionId".to_string())?
                .to_string();
            let provider = data
                .get("model")
                .and_then(|model| model.get("provider"))
                .and_then(Value::as_str)
                .map(str::to_string);
            return Ok(PiHandshake {
                session_id,
                provider,
            });
        }
    };
    match tokio::time::timeout(PI_HANDSHAKE_TIMEOUT, handshake).await {
        Ok(result) => result.map(|handshake| (process, handshake)),
        Err(_) => {
            process.close_stdin();
            let _ = process.kill().await;
            Err("timed out waiting for pi get_state".to_string())
        }
    }
}

fn text_from_content(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| {
                block
                    .get("text")
                    .and_then(Value::as_str)
                    .or_else(|| block.get("content").and_then(Value::as_str))
            })
            .collect::<Vec<_>>()
            .join(""),
        Value::Object(object) => object
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        _ => String::new(),
    }
}

fn content_blocks(value: &Value) -> Vec<ContentBlock> {
    if let Some(array) = value.get("content").and_then(Value::as_array) {
        let mut blocks = Vec::new();
        for block in array {
            if block.get("type").and_then(Value::as_str) == Some("text")
                && let Some(text) = block.get("text").and_then(Value::as_str)
            {
                blocks.push(ContentBlock::text(text));
            }
        }
        if !blocks.is_empty() {
            return blocks;
        }
    }
    let text = text_from_content(value);
    vec![ContentBlock::text(text)]
}

fn map_pi_event(value: &Value) -> Option<UnifiedEvent> {
    let kind = value.get("type").and_then(Value::as_str)?;
    match kind {
        "message_update" => {
            let update = value.get("assistantMessageEvent")?;
            match update.get("type").and_then(Value::as_str)? {
                "text_delta" => Some(UnifiedEvent::TextDelta {
                    message_id: None,
                    text: update.get("delta").and_then(Value::as_str)?.to_string(),
                }),
                "thinking_delta" => Some(UnifiedEvent::ThinkingDelta {
                    message_id: None,
                    text: update.get("delta").and_then(Value::as_str)?.to_string(),
                }),
                _ => None,
            }
        }
        "message_start" => {
            let message = value.get("message")?;
            let role = match message.get("role").and_then(Value::as_str)? {
                "assistant" => MessageRole::Assistant,
                "user" => MessageRole::User,
                "toolResult" | "tool" => MessageRole::Tool,
                _ => MessageRole::System,
            };
            Some(UnifiedEvent::MessageStarted {
                message_id: message
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                role,
            })
        }
        "message_end" => {
            let message = value.get("message")?;
            if message.get("role").and_then(Value::as_str) != Some("assistant") {
                return None;
            }
            Some(UnifiedEvent::MessageCompleted {
                message_id: message
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            })
        }
        "tool_execution_start" => {
            let tool_call_id = value.get("toolCallId").and_then(Value::as_str)?.to_string();
            let name = value.get("toolName").and_then(Value::as_str)?.to_string();
            Some(UnifiedEvent::ToolStarted {
                tool: ToolInfo {
                    tool_call_id,
                    title: Some(name.clone()),
                    name,
                    kind: None,
                    input: value.get("args").cloned().unwrap_or(Value::Null),
                    locations: Vec::new(),
                },
            })
        }
        "tool_execution_update" => {
            let tool_call_id = value.get("toolCallId").and_then(Value::as_str)?.to_string();
            let output = text_from_content(value.get("partialResult").unwrap_or(&Value::Null));
            if output.is_empty() {
                return None;
            }
            Some(UnifiedEvent::ToolOutput {
                tool_call_id,
                output: ContentBlock::text(output),
            })
        }
        "tool_execution_end" => {
            let tool_call_id = value.get("toolCallId").and_then(Value::as_str)?.to_string();
            let result = value.get("result").cloned().unwrap_or(Value::Null);
            Some(UnifiedEvent::ToolCompleted {
                tool_call_id,
                result: ToolResult {
                    content: content_blocks(&result),
                    is_error: value
                        .get("isError")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                },
            })
        }
        _ => None,
    }
}

fn usage_event(value: &Value) -> Option<UnifiedEvent> {
    let usage = value.get("usage")?.as_object()?;
    Some(UnifiedEvent::UsageUpdated {
        usage: UsageInfo {
            input_tokens: usage.get("input").and_then(Value::as_u64),
            output_tokens: usage.get("output").and_then(Value::as_u64),
            cached_input_tokens: usage.get("cacheRead").and_then(Value::as_u64),
            reasoning_output_tokens: usage.get("reasoning").and_then(Value::as_u64),
            cost_usd: usage
                .get("cost")
                .and_then(|cost| cost.get("total").and_then(Value::as_f64)),
        },
    })
}

async fn publish_event(
    emitter: &mut NativeEnvelopeEmitter,
    sink: &Arc<dyn AgentEventSink>,
    turn_id: Option<TurnId>,
    event: UnifiedEvent,
    native: Option<NativeEventPayload>,
) {
    let envelope = emitter.emit(turn_id, event, native);
    let _ = sink.publish(envelope).await;
}

async fn publish_native(
    emitter: &mut NativeEnvelopeEmitter,
    sink: &Arc<dyn AgentEventSink>,
    turn_id: Option<TurnId>,
    value: &Value,
) {
    let event_type = value
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string();
    publish_event(
        emitter,
        sink,
        turn_id,
        UnifiedEvent::Native,
        Some(NativeEventPayload {
            protocol: "pi_rpc".into(),
            event_type,
            payload: value.clone(),
        }),
    )
    .await;
}

async fn run_pi_session(
    mut process: SpawnedProcess,
    handle: AgentSessionHandle,
    sink: Arc<dyn AgentEventSink>,
    mutable: Arc<StdMutex<PiSessionMutable>>,
    mut commands: mpsc::Receiver<PiCommand>,
    mut emitter: NativeEnvelopeEmitter,
    native_session_id: String,
) {
    let _ = native_session_id;
    let mut pending: HashMap<String, PendingReply> = HashMap::new();
    let mut next_id = 1u64;
    let mut active_turn: Option<TurnId> = None;
    loop {
        tokio::select! {
            line = process.next_line() => {
                let Some(line) = line else { break };
                let Ok(value) = serde_json::from_str::<Value>(&line) else { continue };
                let kind = value.get("type").and_then(Value::as_str).unwrap_or("");
                if kind == "response" {
                    let id = value.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                    let success = value.get("success").and_then(Value::as_bool).unwrap_or(false);
                    let error_message = value.get("error").and_then(Value::as_str).unwrap_or("pi RPC command failed").to_string();
                    if let Some(pending_reply) = pending.remove(&id) {
                        match pending_reply {
                            PendingReply::Prompt { turn_id, reply } => {
                                if success {
                                    let handled = value.get("data").and_then(|data| data.get("disposition")).and_then(Value::as_str) == Some("handled");
                                    let _ = reply.send(Ok(()));
                                    if handled {
                                        if active_turn.as_ref() == Some(&turn_id) {
                                            active_turn = None;
                                            lock(&mutable).active_turn = None;
                                        }
                                        publish_event(&mut emitter, &sink, Some(turn_id), UnifiedEvent::TurnCompleted, None).await;
                                    }
                                } else {
                                    active_turn = None;
                                    lock(&mutable).active_turn = None;
                                    let error = larkline_kernel::domain::AgentError::with_kind(AgentErrorKind::InvalidState, error_message.clone());
                                    publish_event(&mut emitter, &sink, Some(turn_id), UnifiedEvent::TurnFailed { error }, None).await;
                                    let _ = reply.send(Err(larkline_kernel::domain::AgentError::with_kind(AgentErrorKind::InvalidState, error_message)));
                                }
                            }
                            PendingReply::Abort { turn_id, reply } => {
                                if success {
                                    if active_turn.as_ref() == Some(&turn_id) {
                                        active_turn = None;
                                        lock(&mutable).active_turn = None;
                                        publish_event(&mut emitter, &sink, Some(turn_id), UnifiedEvent::TurnCancelled, None).await;
                                    }
                                    let _ = reply.send(Ok(()));
                                } else {
                                    let _ = reply.send(Err(larkline_kernel::domain::AgentError::with_kind(AgentErrorKind::InvalidState, error_message)));
                                }
                            }
                            PendingReply::SetModel { reply } => {
                                let result = if success {
                                    Ok(())
                                } else {
                                    Err(larkline_kernel::domain::AgentError::with_kind(AgentErrorKind::InvalidState, error_message))
                                };
                                let _ = reply.send(result);
                            }
                            PendingReply::SetThinking { reply } => {
                                let result = if success {
                                    Ok(())
                                } else {
                                    Err(larkline_kernel::domain::AgentError::with_kind(AgentErrorKind::InvalidState, error_message))
                                };
                                let _ = reply.send(result);
                            }
                        }
                    }
                    continue;
                }
                if kind == "extension_ui_request" {
                    let method = value.get("method").and_then(Value::as_str).unwrap_or("");
                    if matches!(method, "select" | "confirm" | "input" | "editor") {
                        let id = value.get("id").cloned().unwrap_or(Value::Null);
                        let response = if method == "confirm" {
                            json!({"type": "extension_ui_response", "id": id, "confirmed": false})
                        } else {
                            json!({"type": "extension_ui_response", "id": id, "cancelled": true})
                        };
                        let _ = process.send_value(&response);
                    }
                    continue;
                }
                if let Some(usage) = usage_event(&value) {
                    publish_event(&mut emitter, &sink, active_turn.clone(), usage, None).await;
                }
                if let Some(event) = map_pi_event(&value) {
                    publish_event(&mut emitter, &sink, active_turn.clone(), event, None).await;
                    continue;
                }
                match kind {
                    "agent_settled" => {
                        if let Some(turn_id) = active_turn.take() {
                            lock(&mutable).active_turn = None;
                            let aborted = value.get("aborted").and_then(Value::as_bool).unwrap_or(false);
                            let event = if aborted { UnifiedEvent::TurnCancelled } else { UnifiedEvent::TurnCompleted };
                            publish_event(&mut emitter, &sink, Some(turn_id), event, None).await;
                        } else {
                            publish_native(&mut emitter, &sink, None, &value).await;
                        }
                    }
                    "agent_start" | "turn_start" | "agent_end" | "turn_end" => {
                        if kind == "agent_end"
                            && active_turn.is_some()
                            && let Some(message) =
                                value.get("errorMessage").and_then(Value::as_str)
                        {
                            publish_event(
                                &mut emitter,
                                &sink,
                                active_turn.clone(),
                                UnifiedEvent::Notice {
                                    message: message.to_string(),
                                },
                                None,
                            )
                            .await;
                        }
                    }
                    "message_end" | "message_start" => {}
                    "auto_retry_start" | "auto_retry_end" | "compaction_start" | "compaction_end" | "extension_error" => {
                        let message = value.get("errorMessage")
                            .or_else(|| value.get("error"))
                            .and_then(Value::as_str)
                            .unwrap_or(kind)
                            .to_string();
                        publish_event(&mut emitter, &sink, active_turn.clone(), UnifiedEvent::Notice { message }, None).await;
                    }
                    _ => publish_native(&mut emitter, &sink, active_turn.clone(), &value).await,
                }
            }
            command = commands.recv() => {
                let Some(command) = command else { break };
                match command {
                    PiCommand::StartTurn { turn_id, message, reply } => {
                        if active_turn.is_some() {
                            let _ = reply.send(Err(larkline_kernel::domain::AgentError::with_kind(AgentErrorKind::InvalidState, "a Pi turn is already active for this session")));
                            continue;
                        }
                        active_turn = Some(turn_id.clone());
                        lock(&mutable).active_turn = Some(turn_id.clone());
                        publish_event(&mut emitter, &sink, Some(turn_id.clone()), UnifiedEvent::TurnStarted, None).await;
                        let id = format!("larkline-{}", next_id);
                        next_id += 1;
                        let params = json!({"id": id, "type": "prompt", "message": message});
                        if let Err(error) = process.send_value(&params) {
                            active_turn = None;
                            lock(&mutable).active_turn = None;
                            let agent_error = larkline_kernel::domain::AgentError::with_kind(AgentErrorKind::InvalidState, error.to_string());
                            publish_event(&mut emitter, &sink, Some(turn_id), UnifiedEvent::TurnFailed { error: agent_error.clone() }, None).await;
                            let _ = reply.send(Err(agent_error));
                        } else {
                            pending.insert(id, PendingReply::Prompt { turn_id, reply });
                        }
                    }
                    PiCommand::Cancel { turn_id, reply } => {
                        if active_turn.as_ref() != Some(&turn_id) {
                            let _ = reply.send(Err(larkline_kernel::domain::AgentError::with_kind(AgentErrorKind::InvalidState, "turn is not active")));
                            continue;
                        }
                        let id = format!("larkline-{}", next_id);
                        next_id += 1;
                        if let Err(error) = process.send_value(&json!({"id": id, "type": "abort"})) {
                            let _ = reply.send(Err(larkline_kernel::domain::AgentError::with_kind(AgentErrorKind::InvalidState, error.to_string())));
                        } else {
                            pending.insert(id, PendingReply::Abort { turn_id, reply });
                        }
                    }
                    PiCommand::SetModel { provider, model_id, reply } => {
                        let id = format!("larkline-{}", next_id);
                        next_id += 1;
                        if let Err(error) = process.send_value(&json!({"id": id, "type": "set_model", "provider": provider, "modelId": model_id})) {
                            let _ = reply.send(Err(larkline_kernel::domain::AgentError::with_kind(AgentErrorKind::InvalidState, error.to_string())));
                        } else {
                            pending.insert(id, PendingReply::SetModel { reply });
                        }
                    }
                    PiCommand::SetThinking { level, reply } => {
                        let id = format!("larkline-{}", next_id);
                        next_id += 1;
                        if let Err(error) = process.send_value(&json!({"id": id, "type": "set_thinking_level", "level": level})) {
                            let _ = reply.send(Err(larkline_kernel::domain::AgentError::with_kind(AgentErrorKind::InvalidState, error.to_string())));
                        } else {
                            pending.insert(id, PendingReply::SetThinking { reply });
                        }
                    }
                    PiCommand::Close { reply } => {
                        if let Some(turn_id) = active_turn.take() {
                            lock(&mutable).active_turn = None;
                            publish_event(&mut emitter, &sink, Some(turn_id), UnifiedEvent::TurnCancelled, None).await;
                        }
                        let _ = reply.send(());
                        break;
                    }
                }
            }
        }
    }
    if let Some(turn_id) = active_turn.take() {
        lock(&mutable).active_turn = None;
        let error = larkline_kernel::domain::AgentError::with_kind(
            AgentErrorKind::ProcessExited,
            "Pi process exited during an active turn",
        );
        publish_event(
            &mut emitter,
            &sink,
            Some(turn_id),
            UnifiedEvent::TurnFailed { error },
            None,
        )
        .await;
    }
    publish_event(&mut emitter, &sink, None, UnifiedEvent::SessionEnded, None).await;
    process.close_stdin();
    if tokio::time::timeout(Duration::from_secs(3), process.wait_child())
        .await
        .is_err()
    {
        process.kill().await;
    }
    let _ = handle;
}

#[async_trait]
impl AgentDriver for PiNativeDriver {
    async fn describe(&self) -> Result<ProviderDescriptor, larkline_kernel::domain::AgentError> {
        Ok(self.config.descriptor())
    }

    async fn capabilities(
        &self,
        _context: &DriverContext,
    ) -> Result<AgentCapabilities, larkline_kernel::domain::AgentError> {
        Ok(pi_capabilities())
    }

    async fn start_session(
        &self,
        request: StartSessionRequest,
    ) -> Result<AgentSessionHandle, larkline_kernel::domain::AgentError> {
        if lock(&self.state)
            .sessions
            .contains_key(&request.context.session_id)
        {
            return Err(larkline_kernel::domain::AgentError::with_kind(
                AgentErrorKind::InvalidState,
                format!(
                    "session {} is already registered with this driver",
                    request.context.session_id
                ),
            ));
        }
        let cwd = if request.cwd.as_os_str().is_empty() {
            request.context.cwd.clone()
        } else {
            request.cwd
        };
        self.register_session(
            request.context,
            request.agent_session_id,
            cwd,
            request.model,
            request.effort,
            request.event_sink,
            None,
            false,
        )
        .await
    }

    async fn resume_session(
        &self,
        request: ResumeSessionRequest,
    ) -> Result<AgentSessionHandle, larkline_kernel::domain::AgentError> {
        if lock(&self.state)
            .sessions
            .contains_key(&request.context.session_id)
        {
            return Err(larkline_kernel::domain::AgentError::with_kind(
                AgentErrorKind::InvalidState,
                format!(
                    "session {} is already registered with this driver",
                    request.context.session_id
                ),
            ));
        }
        let cwd = if request.cwd.as_os_str().is_empty() {
            request.context.cwd.clone()
        } else {
            request.cwd
        };
        self.register_session(
            request.context,
            request.agent_session_id,
            cwd,
            request.model,
            request.effort,
            request.event_sink,
            Some(request.native_session_id),
            true,
        )
        .await
    }

    async fn end_session(
        &self,
        session: &AgentSessionHandle,
    ) -> Result<(), larkline_kernel::domain::AgentError> {
        let removed = lock(&self.state).sessions.remove(&session.session_id);
        let Some(removed) = removed else {
            return Ok(());
        };
        let (reply_tx, reply_rx) = oneshot::channel();
        if removed
            .commands
            .send(PiCommand::Close { reply: reply_tx })
            .await
            .is_ok()
        {
            let _ = tokio::time::timeout(Duration::from_secs(5), reply_rx).await;
        }
        Ok(())
    }

    async fn send_message(
        &self,
        session: &AgentSessionHandle,
        request: SendMessageRequest,
    ) -> Result<TurnHandle, larkline_kernel::domain::AgentError> {
        let resolved = self.resolve(session)?;
        let rendered = render_prompt(&request.content);
        let (reply_tx, reply_rx) = oneshot::channel();
        resolved
            .commands
            .send(PiCommand::StartTurn {
                turn_id: request.turn_id.clone(),
                message: rendered.text,
                reply: reply_tx,
            })
            .await
            .map_err(|_| {
                larkline_kernel::domain::AgentError::with_kind(
                    AgentErrorKind::InvalidState,
                    "Pi session task is not running",
                )
            })?;
        reply_rx.await.map_err(|_| {
            larkline_kernel::domain::AgentError::with_kind(
                AgentErrorKind::InvalidState,
                "Pi session ended before accepting prompt",
            )
        })??;
        Ok(TurnHandle {
            turn_id: request.turn_id,
            session_id: session.session_id.clone(),
            agent_session_id: session.agent_session_id.clone(),
        })
    }

    async fn cancel_turn(
        &self,
        session: &AgentSessionHandle,
        turn: &TurnHandle,
    ) -> Result<(), larkline_kernel::domain::AgentError> {
        let resolved = self.resolve(session)?;
        let (reply_tx, reply_rx) = oneshot::channel();
        resolved
            .commands
            .send(PiCommand::Cancel {
                turn_id: turn.turn_id.clone(),
                reply: reply_tx,
            })
            .await
            .map_err(|_| {
                larkline_kernel::domain::AgentError::with_kind(
                    AgentErrorKind::InvalidState,
                    "Pi session task is not running",
                )
            })?;
        tokio::time::timeout(Duration::from_secs(10), reply_rx)
            .await
            .map_err(|_| {
                larkline_kernel::domain::AgentError::with_kind(
                    AgentErrorKind::Timeout,
                    "Pi cancel timed out",
                )
            })?
            .map_err(|_| {
                larkline_kernel::domain::AgentError::with_kind(
                    AgentErrorKind::InvalidState,
                    "Pi session ended before abort response",
                )
            })?
    }

    async fn set_config(
        &self,
        session: &AgentSessionHandle,
        request: SetConfigRequest,
    ) -> Result<ConfigSnapshot, larkline_kernel::domain::AgentError> {
        let resolved = self.resolve(session)?;
        if let Some(model) = request.model {
            let Some(model) = model else {
                return Err(larkline_kernel::domain::AgentError::unsupported(
                    "Pi RPC cannot reset model to implicit default",
                ));
            };
            let (provider, model_id) = if let Some((provider, model_id)) = model.split_once('/') {
                (provider.to_string(), model_id.to_string())
            } else {
                let provider = lock(&resolved.state).provider.clone().ok_or_else(|| {
                    larkline_kernel::domain::AgentError::with_kind(
                        AgentErrorKind::InvalidState,
                        "Pi model must include provider/model",
                    )
                })?;
                (provider, model.clone())
            };
            let (reply_tx, reply_rx) = oneshot::channel();
            resolved
                .commands
                .send(PiCommand::SetModel {
                    provider,
                    model_id: model_id.clone(),
                    reply: reply_tx,
                })
                .await
                .map_err(|_| {
                    larkline_kernel::domain::AgentError::with_kind(
                        AgentErrorKind::InvalidState,
                        "Pi session task is not running",
                    )
                })?;
            reply_rx.await.map_err(|_| {
                larkline_kernel::domain::AgentError::with_kind(
                    AgentErrorKind::InvalidState,
                    "Pi session ended before set_model response",
                )
            })??;
            lock(&resolved.state).model = Some(model.clone());
        }
        if let Some(effort) = request.effort {
            let Some(effort) = effort else {
                return Err(larkline_kernel::domain::AgentError::unsupported(
                    "Pi RPC cannot reset effort to implicit default",
                ));
            };
            let (reply_tx, reply_rx) = oneshot::channel();
            resolved
                .commands
                .send(PiCommand::SetThinking {
                    level: effort.clone(),
                    reply: reply_tx,
                })
                .await
                .map_err(|_| {
                    larkline_kernel::domain::AgentError::with_kind(
                        AgentErrorKind::InvalidState,
                        "Pi session task is not running",
                    )
                })?;
            reply_rx.await.map_err(|_| {
                larkline_kernel::domain::AgentError::with_kind(
                    AgentErrorKind::InvalidState,
                    "Pi session ended before set_thinking_level response",
                )
            })??;
            lock(&resolved.state).effort = Some(effort);
        }
        let snapshot_state = lock(&resolved.state);
        Ok(build_config_snapshot(
            &pi_capabilities(),
            &snapshot_state.model,
            &snapshot_state.effort,
            &snapshot_state.options,
        ))
    }

    fn session_native_id(&self, session: &AgentSessionHandle) -> Option<String> {
        lock(&self.state)
            .sessions
            .get(&session.session_id)
            .and_then(|session| session.handle.native_session_id.clone())
            .or_else(|| session.native_session_id.clone())
    }

    async fn shutdown(&self) -> Result<(), larkline_kernel::domain::AgentError> {
        let sessions: Vec<AgentSessionHandle> = lock(&self.state)
            .sessions
            .values()
            .map(|session| session.handle.clone())
            .collect();
        for session in sessions {
            self.end_session(&session).await?;
        }
        Ok(())
    }
}

/// Build the default native Pi RPC driver.
pub fn driver(config: PiNativeConfig) -> PiNativeDriver {
    PiNativeDriver::new(config)
}
