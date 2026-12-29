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
use base64::Engine;
use larkline_kernel::domain::interaction::{
    PermissionDecision, PermissionKind, PermissionOption, PermissionRequest, QuestionOption,
    QuestionRequest, QuestionResponse, UserQuestion,
};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use larkline_contract::ports::agent_driver::{
    AgentDriver, AgentEventSink, AgentSessionHandle, ConfigSnapshot, DriverContext,
    ResumeSessionRequest, SendMessageRequest, SetConfigRequest, StartSessionRequest, TurnHandle,
};
use larkline_kernel::config::AgentKind;
use larkline_kernel::domain::AgentCapabilities;
use larkline_kernel::domain::agent_event::{
    AgentEvent as UnifiedEvent, ContentBlock, MessageRole, NativeEventPayload, ToolInfo,
    ToolResult, UsageInfo,
};
use larkline_kernel::domain::error::AgentErrorKind;
use larkline_kernel::domain::ids::{
    AgentSessionRecordId, InteractionId, ProviderId, SessionId, TurnId,
};
use larkline_kernel::domain::permission::PermissionOptionKind;
use larkline_kernel::domain::runtime::{AgentTransport, ProviderDescriptor};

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
    /// Load the built-in tool permission gate extension.
    pub permission_gate: bool,
    /// Maximum accepted image attachment size in bytes.
    pub max_image_bytes: usize,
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
            permission_gate: true,
            max_image_bytes: 10 * 1024 * 1024,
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

    pub fn with_permission_gate(mut self, enabled: bool) -> Self {
        self.permission_gate = enabled;
        self
    }

    pub fn with_max_image_bytes(mut self, bytes: usize) -> Self {
        self.max_image_bytes = bytes;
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
        pi_capabilities(larkline_i18n::Localizer::default())
    }

    pub(crate) fn resolved_args(
        &self,
        native_session_id: Option<&str>,
        model: Option<&str>,
    ) -> Vec<String> {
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
pub fn pi_capabilities(locale: larkline_i18n::Localizer) -> AgentCapabilities {
    let mut caps =
        larkline_kernel::domain::capabilities::static_capabilities(AgentKind::Pi, locale);
    caps.available = true;
    caps.unavailable_reason = None;
    caps.streaming = true;
    caps.thinking = larkline_kernel::domain::capabilities::CapabilitySupport::Supported;
    caps.tool_updates = true;
    caps.permission_requests = true;
    caps.user_questions = true;
    caps.image_input = true;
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
        "pi.compact".into(),
        "pi.fork".into(),
        "pi.export_html".into(),
    ];
    caps
}

#[derive(Debug, Clone)]
struct PiHandshake {
    session_id: String,
    provider: Option<String>,
}

#[derive(Debug, Clone)]
struct PiImage {
    data: String,
    mime_type: String,
}

enum PendingUi {
    Permission {
        raw_id: String,
        options: Vec<PermissionOption>,
    },
    Question {
        raw_id: String,
        method: String,
    },
}

enum PiCommand {
    StartTurn {
        turn_id: TurnId,
        message: String,
        images: Vec<PiImage>,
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
    RespondPermission {
        request_id: String,
        decision: PermissionDecision,
        provider_option_id: Option<String>,
        reply: oneshot::Sender<Result<(), larkline_kernel::domain::AgentError>>,
    },
    RespondQuestion {
        response: QuestionResponse,
        reply: oneshot::Sender<Result<(), larkline_kernel::domain::AgentError>>,
    },
    DeclineInteraction {
        request_id: String,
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
    extension_path: Option<PathBuf>,
}

struct PiSessionRegistration {
    context: DriverContext,
    agent_session_id: AgentSessionRecordId,
    cwd: PathBuf,
    model: Option<String>,
    effort: Option<String>,
    event_sink: Arc<dyn AgentEventSink>,
    native_session_id: Option<String>,
    resumed: bool,
}

impl PiNativeDriver {
    pub fn new(config: PiNativeConfig) -> Self {
        let extension_path = if config.permission_gate {
            let path = std::env::temp_dir().join(format!(
                "larkline-pi-permission-gate-{}-{}.ts",
                std::process::id(),
                uuid::Uuid::new_v4()
            ));
            match std::fs::write(&path, include_str!("pi_permission_gate.ts")) {
                Ok(()) => Some(path),
                Err(error) => {
                    tracing::warn!(%error, "failed to write Pi permission gate extension");
                    None
                }
            }
        } else {
            None
        };
        Self {
            config,
            state: Arc::new(StdMutex::new(PiDriverState {
                sessions: HashMap::new(),
            })),
            extension_path,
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

    async fn register_session(
        &self,
        registration: PiSessionRegistration,
    ) -> Result<AgentSessionHandle, larkline_kernel::domain::AgentError> {
        let PiSessionRegistration {
            context,
            agent_session_id,
            cwd,
            model,
            effort,
            event_sink,
            native_session_id,
            resumed,
        } = registration;
        let mut args = self
            .config
            .resolved_args(native_session_id.as_deref(), model.as_deref());
        if let Some(extension) = &self.extension_path {
            args.push("--extension".to_string());
            args.push(extension.to_string_lossy().into_owned());
        }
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

fn permission_options(labels: &[String]) -> Vec<PermissionOption> {
    labels
        .iter()
        .enumerate()
        .map(|(index, label)| {
            let lower = label.to_ascii_lowercase();
            let kind = if lower.contains("always") || label.contains("始终") {
                if lower.contains("deny") || lower.contains("reject") || label.contains("拒绝") {
                    PermissionOptionKind::RejectAlways
                } else {
                    PermissionOptionKind::AllowAlways
                }
            } else if lower.contains("deny") || lower.contains("reject") || label.contains("拒绝")
            {
                PermissionOptionKind::RejectOnce
            } else {
                PermissionOptionKind::AllowOnce
            };
            PermissionOption {
                id: format!("option-{index}"),
                label: label.clone(),
                kind,
                provider_option_id: Some(label.clone()),
                description: None,
            }
        })
        .collect()
}

fn permission_kind_for_tool(tool: &str) -> PermissionKind {
    match tool.to_ascii_lowercase().as_str() {
        "bash" => PermissionKind::Command,
        "read" => PermissionKind::FileRead,
        "edit" | "write" => PermissionKind::FileWrite,
        _ => PermissionKind::Tool,
    }
}

fn build_question_request(
    handle: &AgentSessionHandle,
    turn_id: TurnId,
    raw_id: &str,
    title: &str,
    options: Vec<String>,
    method: &str,
) -> QuestionRequest {
    let options = options
        .into_iter()
        .map(|label| QuestionOption {
            label,
            description: None,
        })
        .collect();
    QuestionRequest {
        id: InteractionId::new(raw_id),
        session_id: handle.session_id.clone(),
        agent_session_id: handle.agent_session_id.clone(),
        turn_id,
        provider_id: handle.provider_id.clone(),
        title: title.to_string(),
        questions: vec![UserQuestion {
            id: "0".to_string(),
            header: Some(method.to_string()),
            question: title.to_string(),
            options,
            multi_select: false,
            is_other: matches!(method, "input" | "editor"),
            is_secret: false,
        }],
        expires_at: None,
    }
}

fn ui_label_for_permission(
    decision: &PermissionDecision,
    provider_option_id: Option<&str>,
    options: &[PermissionOption],
) -> String {
    let find_label = |id: &str| {
        options
            .iter()
            .find(|option| option.id == id || option.provider_option_id.as_deref() == Some(id))
            .map(|option| {
                option
                    .provider_option_id
                    .clone()
                    .unwrap_or_else(|| option.label.clone())
            })
            .unwrap_or_else(|| id.to_string())
    };
    if let Some(id) = provider_option_id {
        return find_label(id);
    }
    if let PermissionDecision::ProviderOption { option_id } = decision {
        return find_label(option_id);
    }
    if let Some(id) = decision.default_option_id(options) {
        return find_label(&id);
    }
    match decision {
        PermissionDecision::AllowOnce => "Allow once".to_string(),
        PermissionDecision::AllowAlways => "Allow always".to_string(),
        PermissionDecision::DenyOnce | PermissionDecision::DenyAlways => "Deny".to_string(),
        PermissionDecision::ProviderOption { option_id } => option_id.clone(),
    }
}

fn answer_for_question(response: &QuestionResponse, method: &str) -> Option<String> {
    let answer = response
        .answers
        .iter()
        .find(|answer| answer.question_id == "0")
        .or_else(|| response.answers.first())
        .and_then(|answer| answer.answers.first())
        .cloned();
    if method == "confirm" {
        let confirmed = answer.as_deref().is_some_and(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "yes" | "true" | "allow" | "ok" | "confirm"
            )
        });
        Some(confirmed.to_string())
    } else {
        answer
    }
}

fn infer_mime_type(path: &std::path::Path) -> String {
    match path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        _ => "application/octet-stream",
    }
    .to_string()
}

fn prepare_pi_prompt(
    content: &[ContentBlock],
    max_image_bytes: usize,
) -> Result<(String, Vec<PiImage>), larkline_kernel::domain::AgentError> {
    let rendered = render_prompt(content);
    let mut images = Vec::new();
    for block in content {
        let ContentBlock::Image { source, .. } = block else {
            continue;
        };
        match source {
            larkline_kernel::domain::agent_event::ImageSource::File { path, media_type } => {
                let bytes = std::fs::read(path).map_err(|error| {
                    larkline_kernel::domain::AgentError::with_kind(
                        AgentErrorKind::InvalidState,
                        format!("failed to read Pi image {path}: {error}"),
                    )
                })?;
                if bytes.len() > max_image_bytes {
                    return Err(larkline_kernel::domain::AgentError::with_kind(
                        AgentErrorKind::InvalidState,
                        format!(
                            "Pi image {} exceeds limit of {} bytes",
                            path, max_image_bytes
                        ),
                    ));
                }
                images.push(PiImage {
                    data: base64::engine::general_purpose::STANDARD.encode(bytes),
                    mime_type: media_type
                        .clone()
                        .unwrap_or_else(|| infer_mime_type(std::path::Path::new(path))),
                });
            }
            larkline_kernel::domain::agent_event::ImageSource::Base64 { media_type, data } => {
                let decoded = base64::engine::general_purpose::STANDARD
                    .decode(data)
                    .map_err(|error| {
                        larkline_kernel::domain::AgentError::with_kind(
                            AgentErrorKind::InvalidState,
                            format!("invalid base64 Pi image: {error}"),
                        )
                    })?;
                if decoded.len() > max_image_bytes {
                    return Err(larkline_kernel::domain::AgentError::with_kind(
                        AgentErrorKind::InvalidState,
                        format!("Pi image exceeds limit of {} bytes", max_image_bytes),
                    ));
                }
                images.push(PiImage {
                    data: data.clone(),
                    mime_type: media_type.clone(),
                });
            }
            larkline_kernel::domain::agent_event::ImageSource::Url { .. } => {
                // URL images are deliberately not fetched by the driver.
            }
        }
    }
    Ok((rendered.text, images))
}

fn cancel_pending_ui(process: &mut SpawnedProcess, pending_ui: &mut HashMap<String, PendingUi>) {
    for (_, pending) in pending_ui.drain() {
        let (id, confirm) = match pending {
            PendingUi::Permission { raw_id, .. } => (raw_id, false),
            PendingUi::Question { raw_id, method, .. } => (raw_id, method == "confirm"),
        };
        let response = if confirm {
            json!({"type": "extension_ui_response", "id": id, "confirmed": false})
        } else {
            json!({"type": "extension_ui_response", "id": id, "cancelled": true})
        };
        let _ = process.send_value(&response);
    }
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
    let mut pending_ui: HashMap<String, PendingUi> = HashMap::new();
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
                                        cancel_pending_ui(&mut process, &mut pending_ui);
                                        if active_turn.as_ref() == Some(&turn_id) {
                                            active_turn = None;
                                            lock(&mutable).active_turn = None;
                                        }
                                        publish_event(&mut emitter, &sink, Some(turn_id), UnifiedEvent::TurnCompleted, None).await;
                                    }
                                } else {
                                    cancel_pending_ui(&mut process, &mut pending_ui);
                                    active_turn = None;
                                    lock(&mutable).active_turn = None;
                                    let error = larkline_kernel::domain::AgentError::with_kind(AgentErrorKind::InvalidState, error_message.clone());
                                    publish_event(&mut emitter, &sink, Some(turn_id), UnifiedEvent::TurnFailed { error }, None).await;
                                    let _ = reply.send(Err(larkline_kernel::domain::AgentError::with_kind(AgentErrorKind::InvalidState, error_message)));
                                }
                            }
                            PendingReply::Abort { turn_id, reply } => {
                                if success {
                                    cancel_pending_ui(&mut process, &mut pending_ui);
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
                    let method = value
                        .get("method")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let raw_id = value
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let title = value
                        .get("title")
                        .or_else(|| value.get("message"))
                        .and_then(Value::as_str)
                        .unwrap_or("Pi extension request")
                        .to_string();
                    match method.as_str() {
                        "select" => {
                            let labels: Vec<String> = value
                                .get("options")
                                .and_then(Value::as_array)
                                .map(|items| {
                                    items
                                        .iter()
                                        .filter_map(|item| item.as_str().map(str::to_string))
                                        .collect()
                                })
                                .unwrap_or_default();
                            if title.starts_with("Larkline permission:") {
                                let tool = title
                                    .trim_start_matches("Larkline permission:")
                                    .trim()
                                    .to_string();
                                let turn_id = active_turn
                                    .clone()
                                    .unwrap_or_else(|| TurnId::new(""));
                                let options = permission_options(&labels);
                                let request = PermissionRequest {
                                    id: InteractionId::new(&raw_id),
                                    session_id: handle.session_id.clone(),
                                    agent_session_id: handle.agent_session_id.clone(),
                                    turn_id,
                                    provider_id: handle.provider_id.clone(),
                                    kind: permission_kind_for_tool(&tool),
                                    title: format!("Allow {tool}?"),
                                    description: Some(
                                        value
                                            .get("message")
                                            .and_then(Value::as_str)
                                            .unwrap_or(&title)
                                            .to_string(),
                                    ),
                                    resource: None,
                                    command: None,
                                    options: options.clone(),
                                    expires_at: None,
                                };
                                pending_ui.insert(
                                    raw_id.clone(),
                                    PendingUi::Permission { raw_id, options },
                                );
                                publish_event(
                                    &mut emitter,
                                    &sink,
                                    active_turn.clone(),
                                    UnifiedEvent::PermissionRequested { request },
                                    None,
                                )
                                .await;
                            } else {
                                let turn_id = active_turn
                                    .clone()
                                    .unwrap_or_else(|| TurnId::new(""));
                                let request = build_question_request(
                                    &handle,
                                    turn_id,
                                    &raw_id,
                                    &title,
                                    labels,
                                    "select",
                                );
                                pending_ui.insert(
                                    raw_id.clone(),
                                    PendingUi::Question {
                                        raw_id,
                                        method: "select".to_string(),
                                    },
                                );
                                publish_event(
                                    &mut emitter,
                                    &sink,
                                    active_turn.clone(),
                                    UnifiedEvent::QuestionRequested { request },
                                    None,
                                )
                                .await;
                            }
                        }
                        "confirm" => {
                            let turn_id = active_turn
                                .clone()
                                .unwrap_or_else(|| TurnId::new(""));
                            let request = build_question_request(
                                &handle,
                                turn_id,
                                &raw_id,
                                &title,
                                vec!["Yes".to_string(), "No".to_string()],
                                "confirm",
                            );
                            pending_ui.insert(
                                raw_id.clone(),
                                PendingUi::Question {
                                    raw_id,
                                    method: "confirm".to_string(),
                                },
                            );
                            publish_event(
                                &mut emitter,
                                &sink,
                                active_turn.clone(),
                                UnifiedEvent::QuestionRequested { request },
                                None,
                            )
                            .await;
                        }
                        "input" | "editor" => {
                            let turn_id = active_turn
                                .clone()
                                .unwrap_or_else(|| TurnId::new(""));
                            let request = build_question_request(
                                &handle,
                                turn_id,
                                &raw_id,
                                &title,
                                Vec::new(),
                                &method,
                            );
                            pending_ui.insert(
                                raw_id.clone(),
                                PendingUi::Question {
                                    raw_id,
                                    method: method.clone(),
                                },
                            );
                            publish_event(
                                &mut emitter,
                                &sink,
                                active_turn.clone(),
                                UnifiedEvent::QuestionRequested { request },
                                None,
                            )
                            .await;
                        }
                        "notify" => {
                            let message = value
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            publish_event(
                                &mut emitter,
                                &sink,
                                active_turn.clone(),
                                UnifiedEvent::Notice { message },
                                None,
                            )
                            .await;
                        }
                        _ => {}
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
                        cancel_pending_ui(&mut process, &mut pending_ui);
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
                    PiCommand::StartTurn { turn_id, message, images, reply } => {
                        if active_turn.is_some() {
                            let _ = reply.send(Err(larkline_kernel::domain::AgentError::with_kind(AgentErrorKind::InvalidState, "a Pi turn is already active for this session")));
                            continue;
                        }
                        active_turn = Some(turn_id.clone());
                        lock(&mutable).active_turn = Some(turn_id.clone());
                        publish_event(&mut emitter, &sink, Some(turn_id.clone()), UnifiedEvent::TurnStarted, None).await;
                        let id = format!("larkline-{}", next_id);
                        next_id += 1;
                        let params = if images.is_empty() {
                            json!({"id": id, "type": "prompt", "message": message})
                        } else {
                            json!({
                                "id": id,
                                "type": "prompt",
                                "message": message,
                                "images": images.iter().map(|image| json!({
                                    "type": "image",
                                    "data": image.data,
                                    "mimeType": image.mime_type,
                                })).collect::<Vec<_>>()
                            })
                        };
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
                    PiCommand::RespondPermission { request_id, decision, provider_option_id, reply } => {
                        let Some(pending) = pending_ui.remove(&request_id) else {
                            let _ = reply.send(Err(larkline_kernel::domain::AgentError::with_kind(
                                AgentErrorKind::InvalidState,
                                format!("no pending Pi permission request {request_id}"),
                            )));
                            continue;
                        };
                        let PendingUi::Permission { raw_id, options, .. } = pending else {
                            let _ = reply.send(Err(larkline_kernel::domain::AgentError::with_kind(
                                AgentErrorKind::InvalidState,
                                format!("pending Pi interaction {request_id} is not a permission request"),
                            )));
                            continue;
                        };
                        let label = ui_label_for_permission(&decision, provider_option_id.as_deref(), &options);
                        let result = process.send_value(&json!({
                            "type": "extension_ui_response",
                            "id": raw_id,
                            "value": label,
                        }));
                        let _ = reply.send(result);
                    }
                    PiCommand::RespondQuestion { response, reply } => {
                        let request_id = response.id.as_str().to_string();
                        let Some(pending) = pending_ui.remove(&request_id) else {
                            let _ = reply.send(Err(larkline_kernel::domain::AgentError::with_kind(
                                AgentErrorKind::InvalidState,
                                format!("no pending Pi question request {request_id}"),
                            )));
                            continue;
                        };
                        let PendingUi::Question { raw_id, method, .. } = pending else {
                            let _ = reply.send(Err(larkline_kernel::domain::AgentError::with_kind(
                                AgentErrorKind::InvalidState,
                                format!("pending Pi interaction {request_id} is not a question request"),
                            )));
                            continue;
                        };
                        let frame = match answer_for_question(&response, &method) {
                            Some(answer) if method == "confirm" => json!({
                                "type": "extension_ui_response",
                                "id": raw_id,
                                "confirmed": answer == "true",
                            }),
                            Some(value) => json!({
                                "type": "extension_ui_response",
                                "id": raw_id,
                                "value": value,
                            }),
                            None => json!({
                                "type": "extension_ui_response",
                                "id": raw_id,
                                "cancelled": true,
                            }),
                        };
                        let result = process.send_value(&frame);
                        let _ = reply.send(result);
                    }
                    PiCommand::DeclineInteraction { request_id, reply } => {
                        let Some(pending) = pending_ui.remove(&request_id) else {
                            let _ = reply.send(Err(larkline_kernel::domain::AgentError::with_kind(
                                AgentErrorKind::InvalidState,
                                format!("no pending Pi interaction {request_id}"),
                            )));
                            continue;
                        };
                        let frame = match pending {
                            PendingUi::Permission { raw_id, .. } => json!({
                                "type": "extension_ui_response",
                                "id": raw_id,
                                "cancelled": true,
                            }),
                            PendingUi::Question { raw_id, method, .. } if method == "confirm" => json!({
                                "type": "extension_ui_response",
                                "id": raw_id,
                                "confirmed": false,
                            }),
                            PendingUi::Question { raw_id, .. } => json!({
                                "type": "extension_ui_response",
                                "id": raw_id,
                                "cancelled": true,
                            }),
                        };
                        let result = process.send_value(&frame);
                        let _ = reply.send(result);
                    }
                    PiCommand::Close { reply } => {
                        cancel_pending_ui(&mut process, &mut pending_ui);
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
    cancel_pending_ui(&mut process, &mut pending_ui);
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
        context: &DriverContext,
    ) -> Result<AgentCapabilities, larkline_kernel::domain::AgentError> {
        Ok(pi_capabilities(larkline_i18n::Localizer::new(
            context.display_locale,
        )))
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
        self.register_session(PiSessionRegistration {
            context: request.context,
            agent_session_id: request.agent_session_id,
            cwd,
            model: request.model,
            effort: request.effort,
            event_sink: request.event_sink,
            native_session_id: None,
            resumed: false,
        })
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
        self.register_session(PiSessionRegistration {
            context: request.context,
            agent_session_id: request.agent_session_id,
            cwd,
            model: request.model,
            effort: request.effort,
            event_sink: request.event_sink,
            native_session_id: Some(request.native_session_id),
            resumed: true,
        })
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
        let (message, images) = prepare_pi_prompt(&request.content, self.config.max_image_bytes)?;
        let (reply_tx, reply_rx) = oneshot::channel();
        resolved
            .commands
            .send(PiCommand::StartTurn {
                turn_id: request.turn_id.clone(),
                message,
                images,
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

    async fn respond_permission(
        &self,
        session: &AgentSessionHandle,
        request_id: &str,
        decision: PermissionDecision,
        provider_option_id: Option<String>,
    ) -> Result<(), larkline_kernel::domain::AgentError> {
        let resolved = self.resolve(session)?;
        let (reply_tx, reply_rx) = oneshot::channel();
        resolved
            .commands
            .send(PiCommand::RespondPermission {
                request_id: request_id.to_string(),
                decision,
                provider_option_id,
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
                "Pi session ended before permission response",
            )
        })?
    }

    async fn respond_question(
        &self,
        session: &AgentSessionHandle,
        response: QuestionResponse,
    ) -> Result<(), larkline_kernel::domain::AgentError> {
        let resolved = self.resolve(session)?;
        let (reply_tx, reply_rx) = oneshot::channel();
        resolved
            .commands
            .send(PiCommand::RespondQuestion {
                response,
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
                "Pi session ended before question response",
            )
        })?
    }

    async fn decline_interaction(
        &self,
        session: &AgentSessionHandle,
        request_id: &str,
    ) -> Result<(), larkline_kernel::domain::AgentError> {
        let resolved = self.resolve(session)?;
        let (reply_tx, reply_rx) = oneshot::channel();
        resolved
            .commands
            .send(PiCommand::DeclineInteraction {
                request_id: request_id.to_string(),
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
                "Pi session ended before interaction decline",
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
            &pi_capabilities(larkline_i18n::Localizer::default()),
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

impl Drop for PiNativeDriver {
    fn drop(&mut self) {
        if let Some(path) = &self.extension_path {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Build the default native Pi RPC driver.
pub fn driver(config: PiNativeConfig) -> PiNativeDriver {
    PiNativeDriver::new(config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use larkline_kernel::domain::agent_event::ImageSource;
    use larkline_kernel::domain::interaction::QuestionAnswer;

    #[test]
    fn permission_gate_extension_file_is_created_and_cleaned_up() {
        let driver = PiNativeDriver::new(PiNativeConfig::default());
        let path = driver.extension_path.clone().expect("extension path");
        assert!(path.exists());
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("Larkline permission:")
        );
        drop(driver);
        assert!(!path.exists());
    }

    #[test]
    fn permission_option_labels_map_to_decisions() {
        let options = permission_options(&[
            "Allow once".to_string(),
            "Allow always".to_string(),
            "Deny".to_string(),
        ]);
        assert_eq!(options[0].kind, PermissionOptionKind::AllowOnce);
        assert_eq!(options[1].kind, PermissionOptionKind::AllowAlways);
        assert_eq!(options[2].kind, PermissionOptionKind::RejectOnce);
        assert_eq!(
            ui_label_for_permission(&PermissionDecision::AllowOnce, None, &options),
            "Allow once"
        );
        assert_eq!(
            ui_label_for_permission(&PermissionDecision::DenyOnce, None, &options),
            "Deny"
        );
    }

    #[test]
    fn prepare_pi_prompt_reads_file_images_and_enforces_limit() {
        let dir = tempfile::tempdir().unwrap();
        let image_path = dir.path().join("pixel.png");
        std::fs::write(&image_path, b"png-bytes").unwrap();
        let blocks = vec![
            ContentBlock::text("look"),
            ContentBlock::Image {
                source: ImageSource::File {
                    path: image_path.to_string_lossy().into_owned(),
                    media_type: None,
                },
                alt: None,
            },
        ];
        let (text, images) = prepare_pi_prompt(&blocks, 1024).unwrap();
        assert!(text.contains("look"));
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].mime_type, "image/png");
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(&images[0].data)
                .unwrap(),
            b"png-bytes"
        );
        let error = prepare_pi_prompt(&blocks, 2).unwrap_err();
        assert!(error.to_string().contains("exceeds limit"));
    }

    #[test]
    fn question_answers_map_confirm_and_free_text() {
        let confirmed = QuestionResponse {
            id: InteractionId::new("q1"),
            answers: vec![QuestionAnswer {
                question_id: "0".to_string(),
                answers: vec!["Yes".to_string()],
            }],
        };
        assert_eq!(
            answer_for_question(&confirmed, "confirm").as_deref(),
            Some("true")
        );
        let text = QuestionResponse {
            id: InteractionId::new("q2"),
            answers: vec![QuestionAnswer {
                question_id: "0".to_string(),
                answers: vec!["hello".to_string()],
            }],
        };
        assert_eq!(
            answer_for_question(&text, "input").as_deref(),
            Some("hello")
        );
    }
}
