//! Codex native provider driver (`exec --json` and `app-server`).
//!
//! The bridge chooses `codex app-server` when approvals are required
//! (read-only / workspace-write) and `codex exec --json` otherwise. This
//! module models that choice explicitly with [`CodexNativeMode`], preserves
//! the approval/sandbox/model/effort/resume behavior and exposes the driver
//! through the unified [`AgentDriver`](larkline_contract::ports::agent_driver::AgentDriver)
//! port.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;

use larkline_contract::ports::agent_driver::DriverContext;
use larkline_kernel::config::AgentKind;
use larkline_kernel::domain::agent_event::AgentEvent;
use larkline_kernel::domain::error::AgentErrorKind;
use larkline_kernel::domain::interaction::{PermissionDecision, QuestionAnswer, QuestionResponse};
use larkline_kernel::domain::permission::RunPermissions;
use larkline_kernel::domain::runtime::{AgentTransport, ProviderDescriptor};
use larkline_kernel::domain::{AgentCapabilities, AgentError, ProviderId};

use crate::codex::{CodexArgsInput, build_codex_args};
use crate::codex_app_server::{
    CodexAppServerTranslator, CodexThreadConfig, approval_response, approval_response_for_session,
    error_response, initialize_request, permissions_response, permissions_response_for_session,
    request_id_string, success_response, thread_resume_request, thread_start_request,
    turn_start_request,
};
use crate::event_context::EventContext;
use crate::prompt::{build_bridge_system_prompt, prefix_bridge_system_prompt};

use super::{
    LineRun, NativeLineDriver, NativeProvider, NativeTranslator, NativeTurnPlan, PreparedNativeRun,
    SpawnedProcess,
};

pub const CODEX_PROVIDER_ID: &str = ProviderId::CODEX;

/// Explicit Codex native runtime mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexNativeMode {
    /// `codex exec --json` over stdio.
    ExecJson,
    /// `codex app-server` JSON-RPC over stdio.
    AppServer,
}

impl CodexNativeMode {
    pub fn transport(self) -> AgentTransport {
        match self {
            Self::ExecJson => AgentTransport::NativeStdio,
            Self::AppServer => AgentTransport::NativeJsonRpc,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ExecJson => "exec_json",
            Self::AppServer => "app_server",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "exec" | "exec_json" | "exec-json" | "native_stdio" | "native-stdio" => {
                Some(Self::ExecJson)
            }
            "app_server" | "app-server" | "appserver" | "native_json_rpc" | "native-json-rpc" => {
                Some(Self::AppServer)
            }
            _ => None,
        }
    }

    /// Resolve the mode selection unless an explicit mode is configured.
    pub fn select(approvals: bool, permissions: RunPermissions, configured: Option<Self>) -> Self {
        if let Some(mode) = configured {
            return mode;
        }
        if approvals && permissions.codex_approvals_enabled() {
            Self::AppServer
        } else {
            Self::ExecJson
        }
    }
}

/// Configuration for the Codex native driver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexNativeConfig {
    pub binary: PathBuf,
    pub extra_args: Vec<String>,
    pub approvals: bool,
    /// Explicit mode; `None` keeps the approval/sandbox selection.
    pub mode: Option<CodexNativeMode>,
}

impl Default for CodexNativeConfig {
    fn default() -> Self {
        Self {
            binary: PathBuf::from("codex"),
            extra_args: Vec::new(),
            approvals: true,
            mode: None,
        }
    }
}

impl CodexNativeConfig {
    pub fn with_binary(mut self, binary: impl Into<PathBuf>) -> Self {
        self.binary = binary.into();
        self
    }

    pub fn with_args(mut self, args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.extra_args = args.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_extra_args(mut self, args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.extra_args = args.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_approvals(mut self, approvals: bool) -> Self {
        self.approvals = approvals;
        self
    }

    pub fn with_mode(mut self, mode: CodexNativeMode) -> Self {
        self.mode = Some(mode);
        self
    }

    pub fn forced_mode(mut self, mode: Option<CodexNativeMode>) -> Self {
        self.mode = mode;
        self
    }

    pub fn resolve_mode(&self, permissions: RunPermissions) -> CodexNativeMode {
        CodexNativeMode::select(self.approvals, permissions, self.mode)
    }

    pub fn descriptor(&self) -> ProviderDescriptor {
        let transport = self
            .mode
            .map(CodexNativeMode::transport)
            .unwrap_or_else(|| AgentKind::Codex.default_transport());
        ProviderDescriptor {
            id: ProviderId::new(CODEX_PROVIDER_ID),
            display_name: AgentKind::Codex.display_name().into(),
            version: None,
            transport,
            binary: self.binary.clone(),
        }
    }

    pub fn capabilities_snapshot(&self) -> AgentCapabilities {
        codex_capabilities(larkline_i18n::Localizer::default())
    }
}

/// Static capability snapshot for Codex with native protocol metadata.
pub fn codex_capabilities(locale: larkline_i18n::Localizer) -> AgentCapabilities {
    let mut caps = larkline_kernel::domain::static_capabilities(AgentKind::Codex, locale);
    caps.native_extensions = vec![
        "codex.exec_json".into(),
        "codex.app_server".into(),
        "codex.thread_resume".into(),
        "codex.approvals".into(),
        "codex.permissions_approval".into(),
        "codex.request_user_input".into(),
    ];
    caps
}

/// Build `codex exec --json` arguments for a native run.
pub fn codex_exec_args(
    permissions: RunPermissions,
    model: Option<&str>,
    effort: Option<&str>,
    session_id: Option<&str>,
    images: &[String],
    cwd: &std::path::Path,
    extra_args: &[String],
) -> Result<Vec<String>, AgentError> {
    let mut args = build_codex_args(&CodexArgsInput {
        cwd: cwd.to_string_lossy().into_owned(),
        sandbox: permissions.sandbox(),
        thread_id: session_id.map(str::to_string),
        images: images.to_vec(),
        model: model.map(str::to_string),
        effort: effort.map(str::to_string),
    })
    .map_err(|err| {
        AgentError::with_kind(
            AgentErrorKind::InvalidState,
            format!("invalid codex arguments: {err}"),
        )
    })?;
    args.extend(extra_args.iter().cloned());
    Ok(args)
}

/// Build `codex app-server` arguments.
pub fn codex_app_server_args(extra_args: &[String]) -> Vec<String> {
    // `approvals_reviewer="user"` keeps the bridge's card-driven approval
    // channel authoritative and overrides user configs written for a newer or
    // incompatible Codex release.
    let mut args = vec![
        "app-server".to_string(),
        "-c".to_string(),
        "approvals_reviewer=\"user\"".to_string(),
    ];
    args.extend(extra_args.iter().cloned());
    args
}

pub type CodexNativeDriver = NativeLineDriver<CodexNativeConfig>;

#[async_trait]
impl NativeProvider for CodexNativeConfig {
    fn kind(&self) -> AgentKind {
        AgentKind::Codex
    }

    fn descriptor(&self) -> ProviderDescriptor {
        CodexNativeConfig::descriptor(self)
    }

    fn capabilities(&self, context: &DriverContext) -> AgentCapabilities {
        codex_capabilities(larkline_i18n::Localizer::new(context.display_locale))
    }

    fn session_transport(&self, permissions: &RunPermissions) -> AgentTransport {
        self.resolve_mode(*permissions).transport()
    }

    async fn prepare_turn(
        &self,
        plan: &NativeTurnPlan,
    ) -> Result<Box<dyn PreparedNativeRun>, AgentError> {
        let session_approvals = plan
            .config_options
            .get("approvals")
            .map(|value| {
                !matches!(
                    value.trim().to_ascii_lowercase().as_str(),
                    "false" | "off" | "0" | "never"
                )
            })
            .unwrap_or(true);
        let approvals = self.approvals && session_approvals;
        let mode = CodexNativeMode::select(approvals, plan.permissions, self.mode);
        match mode {
            CodexNativeMode::ExecJson => self.prepare_exec_json(plan).await,
            CodexNativeMode::AppServer => self.prepare_app_server(plan).await,
        }
    }
}

impl CodexNativeConfig {
    async fn prepare_exec_json(
        &self,
        plan: &NativeTurnPlan,
    ) -> Result<Box<dyn PreparedNativeRun>, AgentError> {
        let args = codex_exec_args(
            plan.permissions,
            plan.model.as_deref(),
            plan.effort.as_deref(),
            plan.native_session_id.as_deref(),
            &plan.images,
            &plan.cwd,
            &self.extra_args,
        )?;
        let mut process = SpawnedProcess::spawn(&self.binary, &args, &plan.cwd)?;
        let prompt = prefix_bridge_system_prompt(&plan.prompt, None);
        process.write_raw(&prompt)?;
        process.close_stdin();
        let context = EventContext {
            session_id: plan.session_id.clone(),
            agent_session_id: plan.agent_session_id.clone(),
            turn_id: plan.turn_id.clone(),
            provider_id: plan.provider_id.clone(),
            display_locale: plan.context.display_locale,
        };
        let translator = NativeTranslator::new(AgentKind::Codex)?;
        Ok(Box::new(LineRun::new(process, translator, None, context)))
    }

    async fn prepare_app_server(
        &self,
        plan: &NativeTurnPlan,
    ) -> Result<Box<dyn PreparedNativeRun>, AgentError> {
        const SETUP_TIMEOUT: Duration = Duration::from_secs(30);
        let args = codex_app_server_args(&self.extra_args);
        let mut process = SpawnedProcess::spawn(&self.binary, &args, &plan.cwd)?;
        let mut buffered = VecDeque::new();

        process.send_value(&initialize_request(1))?;
        read_response(&mut process, 1, &mut buffered, SETUP_TIMEOUT)
            .await
            .map_err(|err| AgentError {
                message: format!("codex app-server initialize failed: {}", err.message),
                kind: err.kind.or(Some(AgentErrorKind::Protocol)),
            })?;

        let config = CodexThreadConfig {
            cwd: plan.cwd.to_string_lossy().into_owned(),
            sandbox: plan.permissions.sandbox(),
            model: plan.model.clone(),
            effort: plan.effort.clone(),
            developer_instructions: Some(build_bridge_system_prompt(None)),
        };

        let mut next_id = 2u64;
        let mut resume_notice = None;
        let thread_id = match plan.native_session_id.as_deref() {
            Some(session_id) => {
                let id = next_id;
                next_id += 1;
                process.send_value(&thread_resume_request(id, session_id, &config))?;
                match read_response(&mut process, id, &mut buffered, SETUP_TIMEOUT).await {
                    Ok(response) => response_thread_id(&response).ok_or_else(|| {
                        AgentError::with_kind(
                            AgentErrorKind::Protocol,
                            "codex app-server resume returned no thread id",
                        )
                    })?,
                    Err(err) => {
                        tracing::warn!(
                            error = %err,
                            "cannot resume the codex thread; starting a new one"
                        );
                        let reason: String = err.message.chars().take(300).collect();
                        resume_notice = Some(larkline_i18n::tr!(
                            larkline_i18n::Localizer::new(plan.context.display_locale),
                            "agent.codex.resume_failed_new_session",
                            reason = reason
                        ));
                        let id = next_id;
                        next_id += 1;
                        process.send_value(&thread_start_request(id, &config))?;
                        let response =
                            read_response(&mut process, id, &mut buffered, SETUP_TIMEOUT)
                                .await
                                .map_err(|err| AgentError {
                                    message: format!(
                                        "codex app-server thread/start failed: {}",
                                        err.message
                                    ),
                                    kind: err.kind.or(Some(AgentErrorKind::Protocol)),
                                })?;
                        response_thread_id(&response).ok_or_else(|| {
                            AgentError::with_kind(
                                AgentErrorKind::Protocol,
                                "codex app-server start returned no thread id",
                            )
                        })?
                    }
                }
            }
            None => {
                let id = next_id;
                next_id += 1;
                process.send_value(&thread_start_request(id, &config))?;
                let response = read_response(&mut process, id, &mut buffered, SETUP_TIMEOUT)
                    .await
                    .map_err(|err| AgentError {
                        message: format!("codex app-server thread/start failed: {}", err.message),
                        kind: err.kind.or(Some(AgentErrorKind::Protocol)),
                    })?;
                response_thread_id(&response).ok_or_else(|| {
                    AgentError::with_kind(
                        AgentErrorKind::Protocol,
                        "codex app-server start returned no thread id",
                    )
                })?
            }
        };

        let turn_request_id = next_id;
        process.send_value(&turn_start_request(
            turn_request_id,
            &thread_id,
            &plan.prompt,
            &plan.images,
        ))?;
        read_response(&mut process, turn_request_id, &mut buffered, SETUP_TIMEOUT)
            .await
            .map_err(|err| AgentError {
                message: format!("codex app-server turn/start failed: {}", err.message),
                kind: err.kind.or(Some(AgentErrorKind::Protocol)),
            })?;

        let context = EventContext {
            session_id: plan.session_id.clone(),
            agent_session_id: plan.agent_session_id.clone(),
            turn_id: plan.turn_id.clone(),
            provider_id: plan.provider_id.clone(),
            display_locale: plan.context.display_locale,
        };
        let mut translator = CodexAppServerTranslator::new().with_context(context);
        translator.set_thread_id(thread_id);

        let mut pending_events = VecDeque::new();
        if let Some(message) = resume_notice {
            pending_events.push_back(AgentEvent::Notice { message });
        }

        Ok(Box::new(CodexAppServerRun {
            process,
            translator,
            pending: HashMap::new(),
            buffered,
            pending_events,
            finished: false,
        }))
    }
}

fn response_thread_id(response: &Value) -> Option<String> {
    response
        .pointer("/result/thread/id")
        .and_then(Value::as_str)
        .map(str::to_string)
}

async fn read_response(
    process: &mut SpawnedProcess,
    id: u64,
    buffered: &mut VecDeque<Value>,
    timeout: Duration,
) -> Result<Value, AgentError> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        match tokio::time::timeout_at(deadline, process.next_line()).await {
            Err(_) => {
                return Err(AgentError::with_kind(
                    AgentErrorKind::Timeout,
                    format!("timed out waiting for codex response {id}"),
                ));
            }
            Ok(None) => {
                return Err(AgentError::with_kind(
                    AgentErrorKind::Protocol,
                    "codex app-server closed stdout",
                ));
            }
            Ok(Some(line)) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
                    tracing::debug!(line = %trimmed, "invalid codex app-server JSON");
                    continue;
                };
                if value.get("method").is_none()
                    && value.get("id").and_then(Value::as_u64) == Some(id)
                {
                    if let Some(error) = value.get("error") {
                        return Err(AgentError::with_kind(
                            AgentErrorKind::Protocol,
                            format!("codex app-server error: {error}"),
                        ));
                    }
                    return Ok(value);
                }
                buffered.push_back(value);
            }
        }
    }
}

struct PendingServerRequest {
    id: Value,
    method: String,
    params: Value,
}

struct CodexAppServerRun {
    process: SpawnedProcess,
    translator: CodexAppServerTranslator,
    pending: HashMap<String, PendingServerRequest>,
    buffered: VecDeque<Value>,
    pending_events: VecDeque<AgentEvent>,
    finished: bool,
}

fn codex_permission_decision(
    decision: &PermissionDecision,
    provider_option_id: Option<&str>,
) -> (bool, bool) {
    let option_id = match decision {
        PermissionDecision::ProviderOption { option_id } => option_id.as_str(),
        _ => provider_option_id.unwrap_or_default(),
    };
    match decision {
        PermissionDecision::AllowOnce => (true, false),
        PermissionDecision::AllowAlways => (true, true),
        PermissionDecision::DenyOnce | PermissionDecision::DenyAlways => (false, false),
        PermissionDecision::ProviderOption { .. } => {
            let lower = option_id.to_ascii_lowercase();
            let allow = lower.contains("allow")
                || lower.contains("approve")
                || lower.contains("accept")
                || lower == "yes";
            let session = allow && (lower.contains("session") || lower.contains("always"));
            (allow, session)
        }
    }
}

impl CodexAppServerRun {
    fn handle_approval(
        &mut self,
        request_id: &str,
        decision: &PermissionDecision,
        provider_option_id: Option<&str>,
    ) -> Result<(), AgentError> {
        let Some(pending) = self.pending.remove(request_id) else {
            return Err(AgentError::with_kind(
                AgentErrorKind::InvalidState,
                format!("no pending codex approval request with id {request_id}"),
            ));
        };
        let (allow, session) = codex_permission_decision(decision, provider_option_id);
        let frame = match pending.method.as_str() {
            "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" => {
                if session {
                    approval_response_for_session(&pending.id, allow)
                } else {
                    approval_response(&pending.id, allow)
                }
            }
            "item/permissions/requestApproval" => {
                let requested = pending.params.get("permissions").unwrap_or(&Value::Null);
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
        self.process.send_value(&frame)
    }

    fn handle_question(
        &mut self,
        request_id: &str,
        answers: &[QuestionAnswer],
    ) -> Result<(), AgentError> {
        let Some(pending) = self.pending.remove(request_id) else {
            return Err(AgentError::with_kind(
                AgentErrorKind::InvalidState,
                format!("no pending codex question request with id {request_id}"),
            ));
        };
        if pending.method != "item/tool/requestUserInput" {
            return Err(AgentError::with_kind(
                AgentErrorKind::InvalidState,
                format!(
                    "codex request {request_id} is not a user-input request: {}",
                    pending.method
                ),
            ));
        }
        let answers: serde_json::Map<String, Value> = answers
            .iter()
            .map(|answer| {
                (
                    answer.question_id.clone(),
                    serde_json::json!({ "answers": answer.answers }),
                )
            })
            .collect();
        let frame = success_response(&pending.id, serde_json::json!({ "answers": answers }));
        self.process.send_value(&frame)
    }
}

#[async_trait]
impl PreparedNativeRun for CodexAppServerRun {
    async fn next_events(&mut self) -> Option<Vec<AgentEvent>> {
        if let Some(event) = self.pending_events.pop_front() {
            return Some(vec![event]);
        }
        loop {
            let value = if let Some(value) = self.buffered.pop_front() {
                value
            } else {
                match self.process.next_line().await {
                    Some(line) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        match serde_json::from_str::<Value>(trimmed) {
                            Ok(value) => value,
                            Err(err) => {
                                tracing::debug!(error = %err, "invalid codex app-server JSON");
                                continue;
                            }
                        }
                    }
                    None => {
                        if self.finished {
                            return None;
                        }
                        self.finished = true;
                        let events = self.translator.finish();
                        if events.is_empty() {
                            return None;
                        }
                        return Some(events);
                    }
                }
            };
            let Some(method) = value.get("method").and_then(Value::as_str) else {
                tracing::debug!(?value, "unexpected codex app-server response");
                continue;
            };
            let params = value.get("params").cloned().unwrap_or(Value::Null);
            if let Some(id) = value.get("id") {
                let key = request_id_string(id);
                self.pending.insert(
                    key.clone(),
                    PendingServerRequest {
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
                let response =
                    error_response(id, -32601, "larkline does not support this codex request");
                if let Err(err) = self.process.send_value(&response) {
                    tracing::warn!(error = %err, "cannot decline unsupported codex request");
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

    async fn respond_permission(
        &mut self,
        request_id: &str,
        decision: PermissionDecision,
        provider_option_id: Option<String>,
    ) -> Result<(), AgentError> {
        self.handle_approval(request_id, &decision, provider_option_id.as_deref())
    }

    async fn respond_question(&mut self, response: QuestionResponse) -> Result<(), AgentError> {
        self.handle_question(response.id.as_str(), &response.answers)
    }

    async fn cancel(&mut self) {
        self.process.close_stdin();
        self.process.kill().await;
    }

    fn native_session_id(&self) -> Option<String> {
        self.translator.thread_id().map(str::to_string)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::build_config_snapshot;
    use larkline_kernel::domain::permission::AccessMode;

    fn permissions(access: AccessMode) -> RunPermissions {
        RunPermissions {
            default_access: access,
            max_access: access,
            claude_permission_mode: None,
        }
    }

    fn arg_after<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
        args.windows(2)
            .find(|window| window[0] == flag)
            .map(|window| window[1].as_str())
    }

    #[test]
    fn mode_selection_preserves_defaults_and_allows_explicit_override() {
        assert_eq!(
            CodexNativeMode::select(true, permissions(AccessMode::Full), None),
            CodexNativeMode::ExecJson
        );
        assert_eq!(
            CodexNativeMode::select(true, permissions(AccessMode::Workspace), None),
            CodexNativeMode::AppServer
        );
        assert_eq!(
            CodexNativeMode::select(true, permissions(AccessMode::ReadOnly), None),
            CodexNativeMode::AppServer
        );
        assert_eq!(
            CodexNativeMode::select(false, permissions(AccessMode::Workspace), None),
            CodexNativeMode::ExecJson
        );
        assert_eq!(
            CodexNativeMode::select(
                true,
                permissions(AccessMode::Full),
                Some(CodexNativeMode::AppServer)
            ),
            CodexNativeMode::AppServer
        );
        assert_eq!(
            CodexNativeMode::select(
                true,
                permissions(AccessMode::Workspace),
                Some(CodexNativeMode::ExecJson)
            ),
            CodexNativeMode::ExecJson
        );
        assert_eq!(
            CodexNativeMode::ExecJson.transport(),
            AgentTransport::NativeStdio
        );
        assert_eq!(
            CodexNativeMode::AppServer.transport(),
            AgentTransport::NativeJsonRpc
        );
    }

    #[test]
    fn exec_args_preserve_sandbox_model_effort_images_and_resume() {
        let args = codex_exec_args(
            permissions(AccessMode::Workspace),
            Some("gpt-5-codex"),
            Some("high"),
            Some("thread-1"),
            &["/tmp/a.png".to_string()],
            std::path::Path::new("/work"),
            &["--color".to_string(), "never".to_string()],
        )
        .expect("codex args");
        assert_eq!(args.first().map(String::as_str), Some("exec"));
        assert!(args.iter().any(|arg| arg == "--json"));
        assert_eq!(arg_after(&args, "--sandbox"), Some("workspace-write"));
        assert_eq!(arg_after(&args, "--model"), Some("gpt-5-codex"));
        assert!(
            args.iter()
                .any(|arg| arg == "model_reasoning_effort=\"high\"")
        );
        assert!(args.windows(2).any(|w| w == ["--image", "/tmp/a.png"]));
        assert!(args.iter().any(|arg| arg == "resume"));
        assert_eq!(arg_after(&args, "-C"), Some("/work"));
        assert_eq!(args.last().map(String::as_str), Some("never"));
    }

    #[test]
    fn app_server_args_and_config_expose_explicit_transport() {
        assert_eq!(
            codex_app_server_args(&["--verbose".to_string()]),
            vec![
                "app-server",
                "-c",
                "approvals_reviewer=\"user\"",
                "--verbose"
            ]
        );
        let config = CodexNativeConfig::default()
            .with_binary("/opt/codex")
            .with_mode(CodexNativeMode::AppServer);
        let descriptor = config.descriptor();
        assert_eq!(descriptor.id.as_str(), "codex");
        assert_eq!(descriptor.display_name, "Codex");
        assert_eq!(descriptor.transport, AgentTransport::NativeJsonRpc);
        assert_eq!(descriptor.binary, PathBuf::from("/opt/codex"));
        assert_eq!(
            config.session_transport(&permissions(AccessMode::Full)),
            AgentTransport::NativeJsonRpc
        );

        let auto = CodexNativeConfig::default();
        assert_eq!(auto.descriptor().transport, AgentTransport::NativeStdio);
        assert_eq!(
            auto.session_transport(&permissions(AccessMode::Workspace)),
            AgentTransport::NativeJsonRpc
        );
        assert_eq!(
            auto.session_transport(&permissions(AccessMode::Full)),
            AgentTransport::NativeStdio
        );
    }

    #[test]
    fn codex_capabilities_keep_static_tables_and_extensions() {
        let caps = codex_capabilities(larkline_i18n::Localizer::default());
        assert_eq!(caps.agent, AgentKind::Codex);
        assert!(caps.has_model("gpt-5-codex"));
        assert!(caps.has_effort("minimal"));
        assert!(caps.permission_requests);
        assert!(caps.user_questions);
        assert!(caps.session_resume);
        assert!(caps.native_extensions.contains(&"codex.app_server".into()));
        let snapshot =
            build_config_snapshot(&caps, &Some("gpt-5".into()), &None, &Default::default());
        assert_eq!(snapshot.options.len(), 2);
        assert_eq!(snapshot.options[0].current.as_deref(), Some("gpt-5"));
    }
}
