//! Compatibility run handle bridging a unified [`AgentDriver`] session to the
//! legacy [`crate::agent_runner::AgentProcess`] event surface.
//!
//! This is the dual-track seam described by the refactor plan: new drivers
//! speak `AgentDriver`/unified events while existing orchestration can keep
//! consuming the historical `AgentEvent` enum during migration.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use larkline_core::ports::agent_driver::{
    AgentDriver, AgentEventSink, AgentSessionHandle, DriverContext, SendMessageRequest,
    StartSessionRequest, TurnHandle,
};
use larkline_kernel::config::AgentKind;
use larkline_kernel::domain::agent_event::{
    AgentEvent as UnifiedEvent, AgentEventEnvelope, ContentBlock, ImageSource, NativeEventPayload,
};
use larkline_kernel::domain::{
    AgentError, AgentErrorKind, AgentSessionRecordId, ConversationScopeId as ScopeId,
    InteractionId, PermissionDecision, ProfileId, QuestionResponse, RunPermissions, SessionId,
    TurnId, WorkspaceId,
};
use tokio::sync::mpsc;

use crate::types::{
    AgentEvent as LegacyEvent, PermissionResponse, QuestionAnswer, TerminationReason, UserQuestion,
    UserQuestionOption,
};

/// Event sink that forwards unified events into an intentionally unbounded
/// channel. `DriverRun::start` publishes session lifecycle events before the
/// legacy caller can poll `next_events`, and drivers themselves govern
/// provider-side backpressure; bounding this migration seam would deadlock
/// start-up or drop lifecycle events.
pub(crate) struct ChannelEventSink {
    tx: mpsc::UnboundedSender<AgentEventEnvelope>,
}

#[async_trait]
impl AgentEventSink for ChannelEventSink {
    async fn publish(&self, event: AgentEventEnvelope) -> Result<(), AgentError> {
        self.tx
            .send(event)
            .map_err(|_| AgentError::new("legacy driver event bridge closed"))
    }
}

/// A live unified-driver run exposed as a legacy agent run.
pub struct DriverRun {
    driver: Arc<dyn AgentDriver>,
    session: AgentSessionHandle,
    turn: TurnHandle,
    rx: mpsc::UnboundedReceiver<AgentEventEnvelope>,
    pending_legacy: VecDeque<LegacyEvent>,
    terminal: bool,
    pending_interactions: std::collections::HashMap<String, InteractionKind>,
    kind: AgentKind,
    cwd: PathBuf,
    model: Option<String>,
    session_id: Option<String>,
    interactive: bool,
}

#[derive(Debug, Clone, Copy)]
enum InteractionKind {
    Permission,
    Question,
}

impl DriverRun {
    /// Start or resume a unified driver session and submit one prompt.
    #[allow(clippy::too_many_arguments)]
    pub async fn start(
        driver: Arc<dyn AgentDriver>,
        kind: AgentKind,
        cwd: PathBuf,
        prompt: String,
        native_session_id: Option<String>,
        model: Option<String>,
        effort: Option<String>,
        permissions: RunPermissions,
        approvals: bool,
        has_acp_interaction: bool,
        images: Vec<String>,
    ) -> Result<Self, AgentError> {
        let (tx, rx) = mpsc::unbounded_channel();
        let sink: Arc<dyn AgentEventSink> = Arc::new(ChannelEventSink { tx });
        let session_id = SessionId::new(uuid::Uuid::new_v4().to_string());
        let workspace_id = WorkspaceId::new(format!("workspace:{}", stable_path_key(&cwd)));
        let context = DriverContext {
            profile_id: ProfileId::new("legacy"),
            conversation_id: ScopeId::new(format!("scope:{}", stable_path_key(&cwd))),
            session_id: session_id.clone(),
            workspace_id,
            cwd: cwd.clone(),
        };
        let mut resume_notice = None;
        let session = if let Some(native_session_id) =
            native_session_id.filter(|id| !id.trim().is_empty())
        {
            let resumed = driver
                .resume_session(larkline_core::ports::agent_driver::ResumeSessionRequest {
                    context: context.clone(),
                    agent_session_id: AgentSessionRecordId::new(uuid::Uuid::new_v4().to_string()),
                    native_session_id: native_session_id.clone(),
                    cwd: cwd.clone(),
                    model: model.clone(),
                    effort: effort.clone(),
                    permissions,
                    event_sink: Arc::clone(&sink),
                })
                .await;
            match resumed {
                Ok(session) => session,
                Err(error) if error.kind == Some(AgentErrorKind::Unsupported) => {
                    resume_notice = Some(format!(
                        "{} does not support session resume (`{native_session_id}`); started a new session",
                        kind.display_name()
                    ));
                    match driver
                        .start_session(StartSessionRequest {
                            context,
                            agent_session_id: AgentSessionRecordId::new(
                                uuid::Uuid::new_v4().to_string(),
                            ),
                            cwd: cwd.clone(),
                            model: model.clone(),
                            effort: effort.clone(),
                            permissions,
                            event_sink: sink,
                        })
                        .await
                    {
                        Ok(session) => session,
                        Err(start_error) => {
                            let _ = driver.shutdown().await;
                            return Err(start_error);
                        }
                    }
                }
                Err(error) => {
                    let _ = driver.shutdown().await;
                    return Err(error);
                }
            }
        } else {
            match driver
                .start_session(StartSessionRequest {
                    context,
                    agent_session_id: AgentSessionRecordId::new(uuid::Uuid::new_v4().to_string()),
                    cwd: cwd.clone(),
                    model: model.clone(),
                    effort: effort.clone(),
                    permissions,
                    event_sink: sink,
                })
                .await
            {
                Ok(session) => session,
                Err(error) => {
                    let _ = driver.shutdown().await;
                    return Err(error);
                }
            }
        };

        let mut content = Vec::new();
        if !prompt.is_empty() {
            content.push(ContentBlock::Text { text: prompt });
        }
        for path in images {
            content.push(ContentBlock::Image {
                source: ImageSource::File {
                    path: path.clone(),
                    media_type: None,
                },
                alt: Some(path),
            });
        }
        let turn_id = TurnId::new(uuid::Uuid::new_v4().to_string());
        let send = SendMessageRequest {
            turn_id: turn_id.clone(),
            message_id: None,
            idempotency_key: uuid::Uuid::new_v4().to_string(),
            content,
        };
        let turn = match driver.send_message(&session, send).await {
            Ok(turn) => turn,
            Err(error) => {
                let _ = driver.shutdown().await;
                return Err(error);
            }
        };
        let session_native = session.native_session_id.clone();
        let pending_legacy = resume_notice
            .map(|message| VecDeque::from([LegacyEvent::Notice { message }]))
            .unwrap_or_default();
        Ok(Self {
            driver,
            session,
            turn,
            rx,
            pending_legacy,
            terminal: false,
            pending_interactions: std::collections::HashMap::new(),
            kind,
            cwd,
            model,
            session_id: session_native,
            interactive: approvals && has_acp_interaction,
        })
    }

    fn map_envelope(&mut self, envelope: AgentEventEnvelope) -> Vec<LegacyEvent> {
        let AgentEventEnvelope { event, native, .. } = envelope;
        let mut out = Vec::new();
        match event {
            UnifiedEvent::SessionStarted | UnifiedEvent::SessionResumed => {
                out.push(LegacyEvent::System {
                    session_id: self.session_id.clone(),
                    thread_id: None,
                    cwd: Some(self.cwd.to_string_lossy().to_string()),
                    model: self.model.clone(),
                });
            }
            UnifiedEvent::TurnStarted | UnifiedEvent::MessageStarted { .. } => {}
            UnifiedEvent::TextDelta { text, .. } => {
                out.push(LegacyEvent::Text { delta: text });
            }
            UnifiedEvent::ThinkingDelta { text, .. } => {
                out.push(LegacyEvent::Thinking { delta: text });
            }
            UnifiedEvent::MessageCompleted { .. } => {}
            UnifiedEvent::ToolStarted { tool } => {
                out.push(LegacyEvent::ToolUse {
                    id: tool.tool_call_id,
                    name: tool.name,
                    input: tool.input,
                });
            }
            UnifiedEvent::ToolOutput { output, .. } => {
                if let ContentBlock::Text { text } = output {
                    out.push(LegacyEvent::Text { delta: text });
                }
            }
            UnifiedEvent::ToolCompleted {
                tool_call_id,
                result,
            } => {
                let mut pieces = Vec::new();
                for block in result.content {
                    match block {
                        ContentBlock::Text { text } => pieces.push(text),
                        ContentBlock::Json { value } => pieces.push(value.to_string()),
                        ContentBlock::Resource { uri, .. } => pieces.push(uri),
                        ContentBlock::File { name, .. } => pieces.push(name),
                        ContentBlock::Image { .. } => pieces.push("[image]".into()),
                    }
                }
                out.push(LegacyEvent::ToolResult {
                    id: tool_call_id,
                    output: pieces.join("\n"),
                    is_error: result.is_error,
                });
            }
            UnifiedEvent::PermissionRequested { request } => {
                let request_id = request.id.0.clone();
                self.pending_interactions
                    .insert(request_id.clone(), InteractionKind::Permission);
                let input = serde_json::json!({
                    "command": request.command,
                    "resource": request.resource,
                    "kind": request.kind,
                });
                let suggestions = if request.options.iter().any(|option| {
                    matches!(
                        option.kind,
                        larkline_kernel::domain::PermissionOptionKind::AllowAlways
                    )
                }) {
                    vec![serde_json::json!({ "allow_session": true })]
                } else {
                    Vec::new()
                };
                out.push(LegacyEvent::PermissionRequest {
                    request_id,
                    tool_name: request.title.clone(),
                    display_name: Some(request.title),
                    input,
                    description: request.description,
                    suggestions,
                    tool_use_id: None,
                });
            }
            UnifiedEvent::QuestionRequested { request } => {
                let request_id = request.id.0.clone();
                self.pending_interactions
                    .insert(request_id.clone(), InteractionKind::Question);
                let questions = request
                    .questions
                    .into_iter()
                    .map(|question| UserQuestion {
                        id: question.id,
                        header: question.header.unwrap_or_else(|| request.title.clone()),
                        question: question.question,
                        options: question
                            .options
                            .into_iter()
                            .map(|option| UserQuestionOption {
                                label: option.label,
                                description: option.description.unwrap_or_default(),
                            })
                            .collect(),
                        multi_select: question.multi_select,
                        is_other: question.is_other,
                        is_secret: question.is_secret,
                    })
                    .collect();
                out.push(LegacyEvent::QuestionRequest {
                    request_id,
                    tool_name: request.title,
                    questions,
                    raw_input: serde_json::Value::Null,
                });
            }
            UnifiedEvent::UsageUpdated { usage } => {
                out.push(LegacyEvent::Usage {
                    input_tokens: usage.input_tokens,
                    output_tokens: usage.output_tokens,
                    cached_input_tokens: usage.cached_input_tokens,
                    reasoning_output_tokens: usage.reasoning_output_tokens,
                    cost_usd: usage.cost_usd,
                });
            }
            UnifiedEvent::TurnCompleted => {
                self.terminal = true;
                out.push(LegacyEvent::Done {
                    session_id: self.session_id.clone(),
                    thread_id: None,
                    termination_reason: TerminationReason::Normal,
                });
            }
            UnifiedEvent::TurnFailed { error } => {
                self.terminal = true;
                out.push(LegacyEvent::Error {
                    message: error.message,
                    termination_reason: TerminationReason::Failed,
                });
            }
            UnifiedEvent::TurnCancelled => {
                self.terminal = true;
                out.push(LegacyEvent::Done {
                    session_id: self.session_id.clone(),
                    thread_id: None,
                    termination_reason: TerminationReason::Interrupted,
                });
            }
            UnifiedEvent::SessionEnded => {
                self.terminal = true;
            }
            UnifiedEvent::PlanUpdated { .. }
            | UnifiedEvent::DiffUpdated { .. }
            | UnifiedEvent::ConfigOptionsUpdated { .. }
            | UnifiedEvent::SubagentUpdated { .. } => {}
            UnifiedEvent::Native => {
                if let Some(native) = native {
                    self.observe_native_event(native, &mut out);
                }
            }
        }
        out
    }

    fn observe_native_event(&mut self, native: NativeEventPayload, out: &mut Vec<LegacyEvent>) {
        if let Some(session_id) = omp_session_id_from_native(&native) {
            let changed = self.session_id.as_deref() != Some(session_id.as_str());
            self.session_id = Some(session_id.clone());
            self.session.native_session_id = Some(session_id.clone());
            if changed {
                out.push(LegacyEvent::System {
                    session_id: Some(session_id),
                    thread_id: None,
                    cwd: Some(self.cwd.to_string_lossy().to_string()),
                    model: self.model.clone(),
                });
            }
        }
    }

    async fn consume_envelope(&mut self, envelope: AgentEventEnvelope) -> Vec<LegacyEvent> {
        if !self.interactive {
            match &envelope.event {
                UnifiedEvent::PermissionRequested { request } => {
                    if let Err(error) = self
                        .driver
                        .respond_permission(
                            &self.session,
                            request.id.as_str(),
                            PermissionDecision::DenyOnce,
                            None,
                        )
                        .await
                    {
                        tracing::warn!(
                            error = %error,
                            request_id = %request.id,
                            "failed to auto-deny headless permission request"
                        );
                    }
                    return Vec::new();
                }
                UnifiedEvent::QuestionRequested { request } => {
                    if let Err(error) = self
                        .driver
                        .decline_interaction(&self.session, request.id.as_str())
                        .await
                    {
                        tracing::warn!(
                            error = %error,
                            request_id = %request.id,
                            "failed to auto-decline headless question request"
                        );
                    }
                    return Vec::new();
                }
                _ => {}
            }
        }
        self.map_envelope(envelope)
    }
}

fn omp_session_id_from_native(native: &NativeEventPayload) -> Option<String> {
    if native.protocol != "omp" {
        return None;
    }
    fn from_object(object: Option<&serde_json::Map<String, serde_json::Value>>) -> Option<String> {
        let object = object?;
        ["session_id", "sessionId", "session"]
            .iter()
            .find_map(|key| object.get(*key).and_then(serde_json::Value::as_str))
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    }
    let payload = &native.payload;
    from_object(payload.as_object())
        .or_else(|| from_object(payload.get("data").and_then(serde_json::Value::as_object)))
        .or_else(|| {
            from_object(
                payload
                    .get("payload")
                    .and_then(serde_json::Value::as_object),
            )
        })
        .or_else(|| from_object(payload.get("params").and_then(serde_json::Value::as_object)))
        .or_else(|| from_object(payload.get("result").and_then(serde_json::Value::as_object)))
}

fn stable_path_key(path: &std::path::Path) -> String {
    // Stable, non-secret identifier for legacy contexts that lack explicit
    // profile/workspace IDs.
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in path.to_string_lossy().as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

impl DriverRun {
    /// Next translated legacy event batch, or `None` at completion.
    pub async fn next_events(&mut self) -> Option<Vec<LegacyEvent>> {
        loop {
            let mut out = Vec::new();
            while let Some(event) = self.pending_legacy.pop_front() {
                out.push(event);
            }
            if !out.is_empty() {
                return Some(out);
            }
            if self.terminal {
                return None;
            }
            match self.rx.recv().await {
                Some(envelope) => {
                    let mapped = self.consume_envelope(envelope).await;
                    self.pending_legacy.extend(mapped);
                }
                None => {
                    if !self.terminal {
                        self.terminal = true;
                        return Some(vec![LegacyEvent::Error {
                            message: format!(
                                "{} driver event stream closed before turn completion",
                                self.kind.display_name()
                            ),
                            termination_reason: TerminationReason::Failed,
                        }]);
                    }
                    return None;
                }
            }
        }
    }

    /// Answer a pending permission prompt.
    pub async fn respond_to_permission(
        &mut self,
        request_id: &str,
        response: PermissionResponse,
    ) -> Result<(), AgentError> {
        let decision = match response {
            PermissionResponse::Allow { .. } => PermissionDecision::AllowOnce,
            PermissionResponse::AllowForSession { .. } => PermissionDecision::AllowAlways,
            PermissionResponse::Deny { .. } => PermissionDecision::DenyOnce,
        };
        self.pending_interactions.remove(request_id);
        self.driver
            .respond_permission(&self.session, request_id, decision, None)
            .await
    }

    /// Answer a pending user question.
    pub async fn respond_to_question(
        &mut self,
        request_id: &str,
        _raw_input: &serde_json::Value,
        answers: &[QuestionAnswer],
    ) -> Result<(), AgentError> {
        self.pending_interactions.remove(request_id);
        let response = QuestionResponse {
            id: InteractionId::new(request_id),
            answers: answers
                .iter()
                .map(
                    |answer| larkline_kernel::domain::interaction::QuestionAnswer {
                        question_id: answer.question_id.clone(),
                        answers: answer.answers.clone(),
                    },
                )
                .collect(),
        };
        self.driver.respond_question(&self.session, response).await
    }

    pub async fn close_stdin(&mut self) {}

    pub async fn finish(&mut self) -> Vec<LegacyEvent> {
        let mut out = Vec::new();
        while let Ok(envelope) = self.rx.try_recv() {
            out.extend(self.consume_envelope(envelope).await);
        }
        if !self.terminal {
            self.terminal = true;
            out.push(LegacyEvent::Error {
                message: "driver run finished without a terminal event".into(),
                termination_reason: TerminationReason::Failed,
            });
        }
        let _ = self.driver.shutdown().await;
        out
    }

    pub async fn kill(&mut self) {
        let _ = self.driver.cancel_turn(&self.session, &self.turn).await;
        let _ = self.driver.shutdown().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    use std::sync::atomic::{AtomicBool, Ordering};

    use larkline_kernel::domain::interaction::{
        PermissionKind, PermissionOption, PermissionRequest,
    };
    use larkline_kernel::domain::{PermissionOptionKind, ProviderId};

    use crate::fake_driver::{
        FakeAgentDriver, FakeTurnScript, fake_question_request, fake_user_question,
    };

    async fn collect_until_done(run: &mut DriverRun, timeout: Duration) -> Vec<LegacyEvent> {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut events = Vec::new();
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                panic!("timed out collecting legacy events; saw {events:?}");
            }
            let batch = tokio::time::timeout(remaining, run.next_events())
                .await
                .expect("driver run should produce events before timeout");
            let Some(batch) = batch else {
                break;
            };
            events.extend(batch);
            if events
                .iter()
                .any(|event| matches!(event, LegacyEvent::Done { .. } | LegacyEvent::Error { .. }))
            {
                break;
            }
        }
        events
    }

    #[tokio::test]
    async fn bridges_text_and_terminal_events_to_the_legacy_event_stream() {
        let driver = Arc::new(FakeAgentDriver::new());
        driver.push_script(FakeTurnScript::new().text("hello bridge"));
        let mut run = DriverRun::start(
            driver,
            AgentKind::Pi,
            PathBuf::from("/tmp/workspace"),
            "hi".into(),
            None,
            None,
            None,
            RunPermissions::default(),
            false,
            false,
            Vec::new(),
        )
        .await
        .expect("fake run starts");
        let events = collect_until_done(&mut run, Duration::from_secs(2)).await;
        assert!(events.iter().any(|event| matches!(
            event,
            LegacyEvent::Text { delta } if delta == "hello bridge"
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            LegacyEvent::Done {
                termination_reason: TerminationReason::Normal,
                ..
            }
        )));
    }

    #[tokio::test]
    async fn permission_responses_are_forwarded_to_the_unified_driver() {
        let driver = Arc::new(FakeAgentDriver::new());
        let request = PermissionRequest {
            id: InteractionId::new("perm-bridge"),
            session_id: SessionId::new("ignored"),
            agent_session_id: AgentSessionRecordId::new("ignored"),
            turn_id: TurnId::new("ignored"),
            provider_id: ProviderId::from_agent_kind(AgentKind::Pi),
            kind: PermissionKind::Tool,
            title: "Run tool".into(),
            description: None,
            resource: None,
            command: None,
            options: vec![PermissionOption {
                id: "allow_once".into(),
                label: "Allow".into(),
                kind: PermissionOptionKind::AllowOnce,
                provider_option_id: Some("allow_once".into()),
                description: None,
            }],
            expires_at: None,
        };
        // Build a turn script using the request's logical placeholders; the
        // FakeAgentDriver rewrites ownership fields when it emits the event.
        driver.push_script(
            FakeTurnScript::new()
                .permission(request, true)
                .text("after approval"),
        );
        let mut run = DriverRun::start(
            driver,
            AgentKind::Pi,
            PathBuf::from("/tmp/workspace"),
            "needs permission".into(),
            None,
            None,
            None,
            RunPermissions::default(),
            true,
            true,
            Vec::new(),
        )
        .await
        .expect("fake run starts");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let approval = loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let batch = tokio::time::timeout(remaining, run.next_events())
                .await
                .expect("permission event before timeout")
                .expect("event batch");
            if let Some(request) = batch.into_iter().find_map(|event| match event {
                LegacyEvent::PermissionRequest { request_id, .. } => Some(request_id),
                _ => None,
            }) {
                break request;
            }
        };
        run.respond_to_permission(
            &approval,
            PermissionResponse::Allow {
                updated_input: serde_json::json!({}),
            },
        )
        .await
        .expect("permission response delivered");
        let events = collect_until_done(&mut run, Duration::from_secs(2)).await;
        assert!(events.iter().any(|event| matches!(
            event,
            LegacyEvent::Text { delta } if delta == "after approval"
        )));
        assert!(
            events
                .iter()
                .any(|event| matches!(event, LegacyEvent::Done { .. }))
        );
    }

    fn headless_permission_request() -> PermissionRequest {
        PermissionRequest {
            id: InteractionId::new("perm-headless"),
            session_id: SessionId::new("ignored"),
            agent_session_id: AgentSessionRecordId::new("ignored"),
            turn_id: TurnId::new("ignored"),
            provider_id: ProviderId::from_agent_kind(AgentKind::Pi),
            kind: PermissionKind::Tool,
            title: "Run tool".into(),
            description: None,
            resource: None,
            command: None,
            options: vec![PermissionOption {
                id: "allow_once".into(),
                label: "Allow".into(),
                kind: PermissionOptionKind::AllowOnce,
                provider_option_id: Some("allow_once".into()),
                description: None,
            }],
            expires_at: None,
        }
    }

    #[tokio::test]
    async fn headless_permission_requests_are_auto_denied_without_emitting_cards() {
        let driver = Arc::new(FakeAgentDriver::new());
        driver.push_script(
            FakeTurnScript::new()
                .permission(headless_permission_request(), true)
                .text("after auto deny"),
        );
        let mut run = DriverRun::start(
            Arc::clone(&driver) as Arc<dyn AgentDriver>,
            AgentKind::Pi,
            PathBuf::from("/tmp/workspace"),
            "needs permission".into(),
            None,
            None,
            None,
            RunPermissions::default(),
            false,
            true,
            Vec::new(),
        )
        .await
        .expect("fake run starts");
        let events = collect_until_done(&mut run, Duration::from_secs(2)).await;
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, LegacyEvent::PermissionRequest { .. })),
            "headless run must not emit unanswered permission requests: {events:?}"
        );
        assert!(events.iter().any(|event| matches!(
            event,
            LegacyEvent::Text { delta } if delta == "after auto deny"
        )));
        let responses = driver.permission_responses();
        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0].decision, PermissionDecision::DenyOnce);
    }

    #[tokio::test]
    async fn headless_question_requests_are_declined_without_emitting_cards() {
        let driver = Arc::new(FakeAgentDriver::new());
        let request = fake_question_request(
            SessionId::new("ignored"),
            AgentSessionRecordId::new("ignored"),
            TurnId::new("ignored"),
            ProviderId::from_agent_kind(AgentKind::Pi),
            "question-headless",
            "Pick one",
            vec![fake_user_question("q1", "Which?", &["A", "B"])],
        );
        driver.push_script(
            FakeTurnScript::new()
                .question(request, true)
                .text("after auto decline"),
        );
        let mut run = DriverRun::start(
            Arc::clone(&driver) as Arc<dyn AgentDriver>,
            AgentKind::Pi,
            PathBuf::from("/tmp/workspace"),
            "ask".into(),
            None,
            None,
            None,
            RunPermissions::default(),
            true,
            false,
            Vec::new(),
        )
        .await
        .expect("fake run starts");
        let events = collect_until_done(&mut run, Duration::from_secs(2)).await;
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, LegacyEvent::QuestionRequest { .. })),
            "headless run must not emit unanswered questions: {events:?}"
        );
        assert!(events.iter().any(|event| matches!(
            event,
            LegacyEvent::Text { delta } if delta == "after auto decline"
        )));
        let responses = driver.question_responses();
        assert_eq!(responses.len(), 1);
        assert!(responses[0].response.answers.is_empty());
    }

    #[tokio::test]
    async fn unsupported_resume_falls_back_to_a_new_session_with_a_notice() {
        let driver = Arc::new(FakeAgentDriver::new().with_allow_resume(false));
        driver.push_script(FakeTurnScript::new().text("fresh session"));
        let mut run = DriverRun::start(
            Arc::clone(&driver) as Arc<dyn AgentDriver>,
            AgentKind::Pi,
            PathBuf::from("/tmp/workspace"),
            "continue".into(),
            Some("native-old".into()),
            None,
            None,
            RunPermissions::default(),
            false,
            false,
            Vec::new(),
        )
        .await
        .expect("fallback start succeeds");
        let events = collect_until_done(&mut run, Duration::from_secs(2)).await;
        assert!(
            events.iter().any(|event| matches!(
                event,
                LegacyEvent::Notice { message }
                    if message.contains("does not support session resume")
            )),
            "fallback notice missing: {events:?}"
        );
        assert!(events.iter().any(|event| matches!(
            event,
            LegacyEvent::Text { delta } if delta == "fresh session"
        )));
        assert!(
            events
                .iter()
                .any(|event| matches!(event, LegacyEvent::Done { .. }))
        );
    }

    struct SendFailDriver {
        inner: FakeAgentDriver,
        shutdown_called: Arc<AtomicBool>,
    }

    #[async_trait]
    impl AgentDriver for SendFailDriver {
        async fn describe(
            &self,
        ) -> Result<larkline_kernel::domain::ProviderDescriptor, AgentError> {
            self.inner.describe().await
        }

        async fn capabilities(
            &self,
            context: &DriverContext,
        ) -> Result<larkline_kernel::domain::AgentCapabilities, AgentError> {
            self.inner.capabilities(context).await
        }

        async fn start_session(
            &self,
            request: StartSessionRequest,
        ) -> Result<AgentSessionHandle, AgentError> {
            self.inner.start_session(request).await
        }

        async fn resume_session(
            &self,
            request: larkline_core::ports::agent_driver::ResumeSessionRequest,
        ) -> Result<AgentSessionHandle, AgentError> {
            self.inner.resume_session(request).await
        }

        async fn send_message(
            &self,
            _session: &AgentSessionHandle,
            _request: SendMessageRequest,
        ) -> Result<TurnHandle, AgentError> {
            Err(AgentError::new("synthetic send failure"))
        }

        async fn cancel_turn(
            &self,
            session: &AgentSessionHandle,
            turn: &TurnHandle,
        ) -> Result<(), AgentError> {
            self.inner.cancel_turn(session, turn).await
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

        async fn set_config(
            &self,
            session: &AgentSessionHandle,
            request: larkline_core::ports::agent_driver::SetConfigRequest,
        ) -> Result<larkline_core::ports::agent_driver::ConfigSnapshot, AgentError> {
            self.inner.set_config(session, request).await
        }

        async fn shutdown(&self) -> Result<(), AgentError> {
            self.shutdown_called.store(true, Ordering::SeqCst);
            self.inner.shutdown().await
        }
    }

    #[tokio::test]
    async fn send_message_error_shuts_down_the_driver() {
        let shutdown_called = Arc::new(AtomicBool::new(false));
        let driver: Arc<dyn AgentDriver> = Arc::new(SendFailDriver {
            inner: FakeAgentDriver::new(),
            shutdown_called: shutdown_called.clone(),
        });
        let error = match DriverRun::start(
            driver,
            AgentKind::Pi,
            PathBuf::from("/tmp/workspace"),
            "hi".into(),
            None,
            None,
            None,
            RunPermissions::default(),
            false,
            false,
            Vec::new(),
        )
        .await
        {
            Ok(_) => panic!("send failure should fail start"),
            Err(error) => error,
        };
        assert!(error.message.contains("synthetic send failure"));
        assert!(shutdown_called.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn finish_and_kill_shut_down_the_driver() {
        let driver = Arc::new(FakeAgentDriver::new());
        driver.push_script(FakeTurnScript::new().text("done"));
        let mut run = DriverRun::start(
            Arc::clone(&driver) as Arc<dyn AgentDriver>,
            AgentKind::Pi,
            PathBuf::from("/tmp/workspace"),
            "hi".into(),
            None,
            None,
            None,
            RunPermissions::default(),
            false,
            false,
            Vec::new(),
        )
        .await
        .expect("run starts");
        let _ = collect_until_done(&mut run, Duration::from_secs(2)).await;
        let _ = run.finish().await;
        assert!(driver.is_shutdown());

        let kill_driver = Arc::new(FakeAgentDriver::new());
        kill_driver.push_script(FakeTurnScript::new().delay(Duration::from_secs(5)));
        let mut kill_run = DriverRun::start(
            Arc::clone(&kill_driver) as Arc<dyn AgentDriver>,
            AgentKind::Pi,
            PathBuf::from("/tmp/workspace"),
            "wait".into(),
            None,
            None,
            None,
            RunPermissions::default(),
            false,
            false,
            Vec::new(),
        )
        .await
        .expect("killable run starts");
        kill_run.kill().await;
        assert!(kill_driver.is_shutdown());
    }

    #[tokio::test]
    async fn omp_metadata_session_id_updates_cached_id_and_terminal_events() {
        let driver = Arc::new(FakeAgentDriver::new());
        driver.push_script(
            FakeTurnScript::new()
                .unknown(
                    "omp",
                    "session_started",
                    serde_json::json!({
                        "type": "session_started",
                        "session_id": "omp_sess_9",
                        "model": "omp-model"
                    }),
                )
                .text("metadata body"),
        );
        let mut run = DriverRun::start(
            Arc::clone(&driver) as Arc<dyn AgentDriver>,
            AgentKind::Omp,
            PathBuf::from("/tmp/workspace"),
            "hello".into(),
            None,
            None,
            None,
            RunPermissions::default(),
            false,
            false,
            Vec::new(),
        )
        .await
        .expect("omp bridge starts");
        let events = collect_until_done(&mut run, Duration::from_secs(2)).await;
        assert_eq!(run.session_id.as_deref(), Some("omp_sess_9"));
        assert!(
            events.iter().any(|event| matches!(
                event,
                LegacyEvent::System {
                    session_id: Some(id),
                    ..
                } if id == "omp_sess_9"
            )),
            "learned native session id should surface as System: {events:?}"
        );
        assert!(
            events.iter().any(|event| matches!(
                event,
                LegacyEvent::Done {
                    session_id: Some(id),
                    ..
                } if id == "omp_sess_9"
            )),
            "done event should carry the learned native session id: {events:?}"
        );
    }
}
