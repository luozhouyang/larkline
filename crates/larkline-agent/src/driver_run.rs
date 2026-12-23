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
    AgentEvent as UnifiedEvent, AgentEventEnvelope, ContentBlock, ImageSource,
};
use larkline_kernel::domain::{
    AgentError, AgentSessionRecordId, ConversationScopeId as ScopeId, InteractionId,
    PermissionDecision, ProfileId, QuestionResponse, RunPermissions, SessionId, TurnId,
    WorkspaceId,
};
use tokio::sync::mpsc;

use crate::types::{
    AgentEvent as LegacyEvent, PermissionResponse, QuestionAnswer, TerminationReason, UserQuestion,
    UserQuestionOption,
};

/// Event sink that forwards unified events into a bounded channel.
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
        let session = if let Some(native_session_id) =
            native_session_id.filter(|id| !id.trim().is_empty())
        {
            driver
                .resume_session(larkline_core::ports::agent_driver::ResumeSessionRequest {
                    context: context.clone(),
                    agent_session_id: AgentSessionRecordId::new(uuid::Uuid::new_v4().to_string()),
                    native_session_id,
                    cwd: cwd.clone(),
                    model: model.clone(),
                    effort: effort.clone(),
                    permissions,
                    event_sink: Arc::clone(&sink),
                })
                .await?
        } else {
            driver
                .start_session(StartSessionRequest {
                    context,
                    cwd: cwd.clone(),
                    model: model.clone(),
                    effort: effort.clone(),
                    permissions,
                    event_sink: sink,
                })
                .await?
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
        let turn = driver.send_message(&session, send).await?;
        let session_native = session.native_session_id.clone();
        Ok(Self {
            driver,
            session,
            turn,
            rx,
            pending_legacy: VecDeque::new(),
            terminal: false,
            pending_interactions: std::collections::HashMap::new(),
            kind,
            cwd,
            model,
            session_id: session_native,
        })
    }

    fn map_envelope(&mut self, envelope: AgentEventEnvelope) -> Vec<LegacyEvent> {
        let mut out = Vec::new();
        match envelope.event {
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
                    session_id: self.session.native_session_id.clone(),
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
                    session_id: self.session.native_session_id.clone(),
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
            | UnifiedEvent::SubagentUpdated { .. }
            | UnifiedEvent::Native => {}
        }
        out
    }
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
                    let mapped = self.map_envelope(envelope);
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
            out.extend(self.map_envelope(envelope));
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

    use larkline_kernel::domain::interaction::{
        PermissionKind, PermissionOption, PermissionRequest,
    };
    use larkline_kernel::domain::{PermissionOptionKind, ProviderId};

    use crate::fake_driver::{FakeAgentDriver, FakeTurnScript};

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
}
