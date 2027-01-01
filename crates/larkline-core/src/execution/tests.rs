mod card_click_auth;

use super::*;
use crate::test_support::{TestAgentAdapter, TestBridge};
use larkline_contract::ports::agent_driver::{
    AgentSessionHandle, ConfigSnapshot, SetConfigRequest, StartSessionRequest,
};
use larkline_contract::ports::platform::PlatformStream;
use larkline_kernel::config::{Preferences, ProfileConfig, ProviderId};
use larkline_kernel::domain::agent_event::{AgentEvent as Event, MessageRole};
use larkline_kernel::domain::interaction::{PermissionOption, QuestionOption, UserQuestion};
use larkline_kernel::domain::{
    AgentAvailability, AgentCapabilities, AgentSessionRecordId, AgentTransport, ProviderDescriptor,
    SessionId, TurnId,
};
use serde_json::json;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

struct EchoDriver {
    sinks: Mutex<HashMap<SessionId, Arc<dyn AgentEventSink>>>,
    ended_sessions: std::sync::atomic::AtomicUsize,
    failure: Option<AgentError>,
    resume_failure: Option<AgentError>,
}

impl EchoDriver {
    fn new() -> Self {
        Self {
            sinks: Mutex::new(HashMap::new()),
            ended_sessions: std::sync::atomic::AtomicUsize::new(0),
            failure: None,
            resume_failure: None,
        }
    }

    fn crashing(failure: AgentError) -> Self {
        Self {
            failure: Some(failure),
            ..Self::new()
        }
    }

    fn with_resume_failure(resume_failure: AgentError) -> Self {
        Self {
            resume_failure: Some(resume_failure),
            ..Self::new()
        }
    }

    fn ended_sessions(&self) -> usize {
        self.ended_sessions
            .load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[async_trait]
impl larkline_contract::ports::agent_driver::AgentDriver for EchoDriver {
    async fn describe(&self) -> Result<ProviderDescriptor, AgentError> {
        Ok(ProviderDescriptor {
            id: ProviderId::new(ProviderId::CLAUDE),
            display_name: "Claude Code".into(),
            version: Some("test-1".into()),
            transport: AgentTransport::NativeStdio,
            binary: PathBuf::from("/bin/true"),
        })
    }
    async fn capabilities(
        &self,
        _context: &DriverContext,
    ) -> Result<AgentCapabilities, AgentError> {
        Ok(AgentCapabilities::from_availability(
            ProviderId::new("claude"),
            &AgentAvailability::available(PathBuf::from("/bin/true")),
            larkline_i18n::Localizer::default(),
        ))
    }
    async fn start_session(
        &self,
        request: StartSessionRequest,
    ) -> Result<AgentSessionHandle, AgentError> {
        self.sinks.lock().unwrap().insert(
            request.context.session_id.clone(),
            Arc::clone(&request.event_sink),
        );
        Ok(AgentSessionHandle {
            session_id: request.context.session_id.clone(),
            agent_session_id: request.agent_session_id.clone(),
            provider_id: ProviderId::new(ProviderId::CLAUDE),
            transport: AgentTransport::NativeStdio,
            native_session_id: Some("native-test-1".into()),
        })
    }
    async fn resume_session(
        &self,
        _request: larkline_contract::ports::agent_driver::ResumeSessionRequest,
    ) -> Result<AgentSessionHandle, AgentError> {
        if let Some(error) = &self.resume_failure {
            return Err(error.clone());
        }
        Err(AgentError::unsupported(
            "resume not implemented by test driver",
        ))
    }
    async fn end_session(&self, session: &AgentSessionHandle) -> Result<(), AgentError> {
        self.sinks.lock().unwrap().remove(&session.session_id);
        self.ended_sessions
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
    async fn send_message(
        &self,
        session: &AgentSessionHandle,
        request: SendMessageRequest,
    ) -> Result<larkline_contract::ports::agent_driver::TurnHandle, AgentError> {
        // Emit synchronously into the unbounded sink; the run loop reads
        // them after send_message returns.
        let sink = self
            .sinks
            .lock()
            .unwrap()
            .get(&session.session_id)
            .cloned()
            .unwrap();
        if let Some(error) = &self.failure {
            let mut sequence = 0u64;
            for event in [
                Event::TurnStarted,
                Event::TurnFailed {
                    error: error.clone(),
                },
            ] {
                sequence += 1;
                sink.publish(AgentEventEnvelope {
                    event_id: larkline_kernel::domain::EventId::new(format!(
                        "evt-crash-{sequence}"
                    )),
                    session_id: session.session_id.clone(),
                    agent_session_id: session.agent_session_id.clone(),
                    turn_id: Some(request.turn_id.clone()),
                    provider_id: session.provider_id,
                    sequence,
                    occurred_at: Utc::now(),
                    event,
                    native: None,
                })
                .await?;
            }
            return Ok(larkline_contract::ports::agent_driver::TurnHandle {
                turn_id: request.turn_id,
                session_id: session.session_id.clone(),
                agent_session_id: session.agent_session_id.clone(),
            });
        }
        let mut sequence = 0u64;
        for event in [
            Event::TurnStarted,
            Event::MessageStarted {
                message_id: Some("m1".into()),
                role: MessageRole::Assistant,
            },
            Event::TextDelta {
                message_id: Some("m1".into()),
                text: "hello unified".into(),
            },
            Event::MessageCompleted {
                message_id: Some("m1".into()),
            },
            Event::TurnCompleted,
        ] {
            sequence += 1;
            sink.publish(AgentEventEnvelope {
                event_id: larkline_kernel::domain::EventId::new(format!("evt-{sequence}")),
                session_id: session.session_id.clone(),
                agent_session_id: session.agent_session_id.clone(),
                turn_id: Some(request.turn_id.clone()),
                provider_id: session.provider_id,
                sequence,
                occurred_at: Utc::now(),
                event,
                native: None,
            })
            .await?;
        }
        Ok(larkline_contract::ports::agent_driver::TurnHandle {
            turn_id: request.turn_id,
            session_id: session.session_id.clone(),
            agent_session_id: session.agent_session_id.clone(),
        })
    }
    async fn cancel_turn(
        &self,
        _session: &AgentSessionHandle,
        _turn: &larkline_contract::ports::agent_driver::TurnHandle,
    ) -> Result<(), AgentError> {
        Ok(())
    }
    async fn set_config(
        &self,
        _session: &AgentSessionHandle,
        _request: SetConfigRequest,
    ) -> Result<ConfigSnapshot, AgentError> {
        Ok(ConfigSnapshot {
            options: Vec::new(),
        })
    }
    async fn shutdown(&self) -> Result<(), AgentError> {
        Ok(())
    }
}

struct EchoAdapter(Arc<EchoDriver>);

#[async_trait]
impl TestAgentAdapter for EchoAdapter {
    fn kind(&self) -> ProviderId {
        ProviderId::new("claude")
    }
    async fn availability(&self) -> AgentAvailability {
        AgentAvailability::available(PathBuf::from("/bin/true"))
    }
    async fn capabilities(
        &self,
        _project: Option<&Path>,
        locale: larkline_i18n::Localizer,
    ) -> AgentCapabilities {
        AgentCapabilities::from_availability(
            ProviderId::new("claude"),
            &AgentAvailability::available(PathBuf::from("/bin/true")),
            locale,
        )
    }
    async fn list_sessions(
        &self,
        _cwd: &Path,
    ) -> Result<Vec<larkline_contract::ports::agent::AgentSessionSummary>, AgentError> {
        Ok(Vec::new())
    }
    fn runtime_snapshot(
        &self,
        _project: Option<&Path>,
        _session_id: Option<&str>,
    ) -> larkline_contract::ports::agent::AgentRuntimeSnapshot {
        larkline_contract::ports::agent::AgentRuntimeSnapshot::default()
    }
    fn driver(&self) -> Option<Arc<dyn larkline_contract::ports::agent_driver::AgentDriver>> {
        Some(self.0.clone())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InteractionMode {
    Permission,
    Question,
    Blocking,
}

struct InteractionDriver {
    mode: InteractionMode,
    sinks: Mutex<HashMap<SessionId, Arc<dyn AgentEventSink>>>,
    turns: Mutex<HashMap<SessionId, TurnId>>,
    sequence: std::sync::atomic::AtomicU64,
    permission_decision: Mutex<Option<(String, PermissionDecision, Option<String>)>>,
    question_response: Mutex<Option<KernelQuestionResponse>>,
    canceled: std::sync::atomic::AtomicBool,
    started: tokio::sync::Notify,
}

impl InteractionDriver {
    fn new(mode: InteractionMode) -> Self {
        Self {
            mode,
            sinks: Mutex::new(HashMap::new()),
            turns: Mutex::new(HashMap::new()),
            sequence: std::sync::atomic::AtomicU64::new(0),
            permission_decision: Mutex::new(None),
            question_response: Mutex::new(None),
            canceled: std::sync::atomic::AtomicBool::new(false),
            started: tokio::sync::Notify::new(),
        }
    }

    async fn emit(
        &self,
        sink: &Arc<dyn AgentEventSink>,
        session: &AgentSessionHandle,
        turn_id: &TurnId,
        event: Event,
    ) -> Result<(), AgentError> {
        let sequence = self
            .sequence
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        let envelope = AgentEventEnvelope {
            event_id: larkline_kernel::domain::EventId::new(format!("interaction-evt-{sequence}")),
            session_id: session.session_id.clone(),
            agent_session_id: session.agent_session_id.clone(),
            turn_id: Some(turn_id.clone()),
            provider_id: session.provider_id,
            sequence,
            occurred_at: Utc::now(),
            event,
            native: None,
        };
        sink.publish(envelope).await
    }

    fn sink_for(&self, session: &AgentSessionHandle) -> Arc<dyn AgentEventSink> {
        self.sinks
            .lock()
            .unwrap()
            .get(&session.session_id)
            .cloned()
            .expect("session sink")
    }

    fn turn_for(&self, session: &AgentSessionHandle) -> TurnId {
        self.turns
            .lock()
            .unwrap()
            .get(&session.session_id)
            .cloned()
            .expect("active turn")
    }

    fn permission_request(
        &self,
        session: &AgentSessionHandle,
        turn_id: &TurnId,
    ) -> UnifiedPermissionRequest {
        UnifiedPermissionRequest {
            id: larkline_kernel::domain::InteractionId::new("perm-core-1"),
            session_id: session.session_id.clone(),
            agent_session_id: session.agent_session_id.clone(),
            turn_id: turn_id.clone(),
            provider_id: session.provider_id,
            kind: larkline_kernel::domain::PermissionKind::Command,
            title: "Run shell".into(),
            description: Some("run a command".into()),
            resource: None,
            command: Some("echo hi".into()),
            options: vec![
                PermissionOption {
                    id: "allow_once".into(),
                    label: "Allow once".into(),
                    kind: larkline_kernel::domain::PermissionOptionKind::AllowOnce,
                    provider_option_id: Some("allow_once".into()),
                    description: None,
                },
                PermissionOption {
                    id: "reject_once".into(),
                    label: "Deny".into(),
                    kind: larkline_kernel::domain::PermissionOptionKind::RejectOnce,
                    provider_option_id: Some("reject_once".into()),
                    description: None,
                },
            ],
            expires_at: None,
        }
    }

    fn question_request(
        &self,
        session: &AgentSessionHandle,
        turn_id: &TurnId,
    ) -> UnifiedQuestionRequest {
        UnifiedQuestionRequest {
            id: larkline_kernel::domain::InteractionId::new("q-core-1"),
            session_id: session.session_id.clone(),
            agent_session_id: session.agent_session_id.clone(),
            turn_id: turn_id.clone(),
            provider_id: session.provider_id,
            title: "Pick a fruit".into(),
            questions: vec![UserQuestion {
                id: "fruit".into(),
                header: Some("Fruit".into()),
                question: "Which fruit?".into(),
                options: vec![
                    QuestionOption {
                        label: "Apple".into(),
                        description: None,
                    },
                    QuestionOption {
                        label: "Banana".into(),
                        description: None,
                    },
                ],
                multi_select: false,
                is_other: false,
                is_secret: false,
            }],
            expires_at: None,
        }
    }
}

#[async_trait]
impl larkline_contract::ports::agent_driver::AgentDriver for InteractionDriver {
    async fn describe(&self) -> Result<ProviderDescriptor, AgentError> {
        Ok(ProviderDescriptor {
            id: ProviderId::new(ProviderId::CLAUDE),
            display_name: "Claude Code".into(),
            version: Some("test-interaction".into()),
            transport: AgentTransport::NativeStdio,
            binary: PathBuf::from("/bin/true"),
        })
    }
    async fn capabilities(
        &self,
        _context: &DriverContext,
    ) -> Result<AgentCapabilities, AgentError> {
        Ok(AgentCapabilities::from_availability(
            ProviderId::new("claude"),
            &AgentAvailability::available(PathBuf::from("/bin/true")),
            larkline_i18n::Localizer::default(),
        ))
    }
    async fn start_session(
        &self,
        request: StartSessionRequest,
    ) -> Result<AgentSessionHandle, AgentError> {
        self.sinks.lock().unwrap().insert(
            request.context.session_id.clone(),
            Arc::clone(&request.event_sink),
        );
        Ok(AgentSessionHandle {
            session_id: request.context.session_id.clone(),
            agent_session_id: request.agent_session_id.clone(),
            provider_id: ProviderId::new(ProviderId::CLAUDE),
            transport: AgentTransport::NativeStdio,
            native_session_id: Some("native-interaction-1".into()),
        })
    }
    async fn resume_session(
        &self,
        _request: larkline_contract::ports::agent_driver::ResumeSessionRequest,
    ) -> Result<AgentSessionHandle, AgentError> {
        Err(AgentError::unsupported(
            "resume not implemented by test driver",
        ))
    }
    async fn send_message(
        &self,
        session: &AgentSessionHandle,
        request: SendMessageRequest,
    ) -> Result<larkline_contract::ports::agent_driver::TurnHandle, AgentError> {
        self.turns
            .lock()
            .unwrap()
            .insert(session.session_id.clone(), request.turn_id.clone());
        let sink = self.sink_for(session);
        self.emit(&sink, session, &request.turn_id, Event::TurnStarted)
            .await?;
        match self.mode {
            InteractionMode::Permission => {
                let request = self.permission_request(session, &request.turn_id);
                self.emit(
                    &sink,
                    session,
                    &request.turn_id.clone(),
                    Event::PermissionRequested { request },
                )
                .await?;
            }
            InteractionMode::Question => {
                let request = self.question_request(session, &request.turn_id);
                self.emit(
                    &sink,
                    session,
                    &request.turn_id.clone(),
                    Event::QuestionRequested { request },
                )
                .await?;
            }
            InteractionMode::Blocking => {
                self.emit(
                    &sink,
                    session,
                    &request.turn_id,
                    Event::TextDelta {
                        message_id: Some("partial".into()),
                        text: "partial answer".into(),
                    },
                )
                .await?;
                self.started.notify_one();
            }
        }
        Ok(larkline_contract::ports::agent_driver::TurnHandle {
            turn_id: request.turn_id,
            session_id: session.session_id.clone(),
            agent_session_id: session.agent_session_id.clone(),
        })
    }
    async fn cancel_turn(
        &self,
        _session: &AgentSessionHandle,
        _turn: &larkline_contract::ports::agent_driver::TurnHandle,
    ) -> Result<(), AgentError> {
        self.canceled
            .store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
    async fn respond_permission(
        &self,
        session: &AgentSessionHandle,
        request_id: &str,
        decision: PermissionDecision,
        provider_option_id: Option<String>,
    ) -> Result<(), AgentError> {
        *self.permission_decision.lock().unwrap() =
            Some((request_id.to_string(), decision.clone(), provider_option_id));
        let turn_id = self.turn_for(session);
        let sink = self.sink_for(session);
        self.emit(
            &sink,
            session,
            &turn_id,
            Event::TextDelta {
                message_id: Some("permission-answer".into()),
                text: "permission allowed".into(),
            },
        )
        .await?;
        self.emit(&sink, session, &turn_id, Event::TurnCompleted)
            .await
    }
    async fn respond_question(
        &self,
        session: &AgentSessionHandle,
        response: KernelQuestionResponse,
    ) -> Result<(), AgentError> {
        *self.question_response.lock().unwrap() = Some(response);
        let turn_id = self.turn_for(session);
        let sink = self.sink_for(session);
        self.emit(
            &sink,
            session,
            &turn_id,
            Event::TextDelta {
                message_id: Some("question-answer".into()),
                text: "question answered".into(),
            },
        )
        .await?;
        self.emit(&sink, session, &turn_id, Event::TurnCompleted)
            .await
    }
    async fn set_config(
        &self,
        _session: &AgentSessionHandle,
        _request: SetConfigRequest,
    ) -> Result<ConfigSnapshot, AgentError> {
        Ok(ConfigSnapshot {
            options: Vec::new(),
        })
    }
    async fn shutdown(&self) -> Result<(), AgentError> {
        Ok(())
    }
}

struct InteractionAdapter(Arc<InteractionDriver>);

#[async_trait]
impl TestAgentAdapter for InteractionAdapter {
    fn kind(&self) -> ProviderId {
        ProviderId::new("claude")
    }
    async fn availability(&self) -> AgentAvailability {
        AgentAvailability::available(PathBuf::from("/bin/true"))
    }
    async fn capabilities(
        &self,
        _project: Option<&Path>,
        locale: larkline_i18n::Localizer,
    ) -> AgentCapabilities {
        AgentCapabilities::from_availability(
            ProviderId::new("claude"),
            &AgentAvailability::available(PathBuf::from("/bin/true")),
            locale,
        )
    }
    async fn list_sessions(
        &self,
        _cwd: &Path,
    ) -> Result<Vec<larkline_contract::ports::agent::AgentSessionSummary>, AgentError> {
        Ok(Vec::new())
    }
    fn runtime_snapshot(
        &self,
        _project: Option<&Path>,
        _session_id: Option<&str>,
    ) -> larkline_contract::ports::agent::AgentRuntimeSnapshot {
        larkline_contract::ports::agent::AgentRuntimeSnapshot::default()
    }
    fn driver(&self) -> Option<Arc<dyn larkline_contract::ports::agent_driver::AgentDriver>> {
        Some(self.0.clone())
    }
}

fn interaction_bridge(
    root: &Path,
    mode: InteractionMode,
) -> (Arc<TestBridge>, Arc<InteractionDriver>) {
    let mut profile = ProfileConfig::new(
        ProviderId::new("claude"),
        "cli_test_app",
        larkline_kernel::config::SecretInput::Plain("secret".into()),
        larkline_kernel::config::TenantBrand::Feishu,
    );
    profile.preferences = Some(Preferences {
        message_reply: Some(larkline_kernel::config::MessageReplyMode::Text),
        message_reply_migrated: Some(true),
        ..Default::default()
    });
    let bridge = TestBridge::new(root, profile);
    let driver = Arc::new(InteractionDriver::new(mode));
    bridge
        .agent_registry()
        .register(Arc::new(InteractionAdapter(driver.clone())));
    (bridge, driver)
}

fn test_message(id: &str, chat: &str) -> InboundMessage {
    serde_json::from_value(json!({
        "message_id": id,
        "chat_id": chat,
        "chat_type": "p2p",
        "sender_id": "ou_user",
        "sender": { "open_id": "ou_user", "sender_type": "user" },
        "text": "hi",
    }))
    .unwrap()
}

#[tokio::test]
async fn unified_run_roundtrips_permission_and_question_and_persists_status() {
    use larkline_contract::ports::durable::InteractionRepository;

    let root = tempfile::tempdir().unwrap();
    let (bridge, driver) = interaction_bridge(root.path(), InteractionMode::Permission);
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let interrupt = Arc::new(crate::execution::state::RunInterrupt::default());
    let run = tokio::spawn(bridge.core.clone().run_batch(
        vec![test_message("om_perm", "oc_perm")],
        interrupt,
        bridge.core.scope_generation("oc_perm"),
        1,
        "ou_user".into(),
        rx,
    ));
    // The production card callback resolves the persisted interaction
    // before forwarding the decision to the live run. Wait for the
    // handler to persist it, then perform the same resolution.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(interaction) = InteractionRepository::get(
            bridge.durable.as_ref(),
            &larkline_kernel::domain::InteractionId::new("perm-core-1"),
        )
        .await
        .unwrap()
            && interaction.status == larkline_kernel::domain::InteractionStatus::Pending
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "permission was not persisted"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let resolution = bridge
        .core
        .permissions
        .resolve_permission(
            &larkline_kernel::domain::InteractionId::new("perm-core-1"),
            "ou_user",
            PermissionDecision::AllowOnce,
            Some("allow_once"),
        )
        .await
        .unwrap();
    assert!(resolution.applied);
    tx.send(InteractionDecision::Permission {
        request_id: "perm-core-1".into(),
        decision: resolution.decision,
        provider_option_id: resolution.provider_option_id,
        by: "ou_user".into(),
    })
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), run)
        .await
        .expect("permission run timed out")
        .expect("run task")
        .expect("permission run");
    let recorded = driver.permission_decision.lock().unwrap().clone().unwrap();
    assert_eq!(recorded.0, "perm-core-1");
    assert_eq!(recorded.1, PermissionDecision::AllowOnce);
    assert_eq!(recorded.2.as_deref(), Some("allow_once"));
    let interaction = InteractionRepository::get(
        bridge.durable.as_ref(),
        &larkline_kernel::domain::InteractionId::new("perm-core-1"),
    )
    .await
    .unwrap()
    .expect("permission interaction persisted");
    assert_eq!(
        interaction.status,
        larkline_kernel::domain::InteractionStatus::Responded
    );
    assert_eq!(bridge.durable.turn_statuses(), vec![TurnStatus::Completed]);
    let deliveries = bridge.delivered_outbox();
    assert_eq!(deliveries.len(), 1);
    assert!(
        deliveries[0].payload["text"]
            .as_str()
            .is_some_and(|text| text.contains("permission allowed"))
    );

    let root = tempfile::tempdir().unwrap();
    let (bridge, driver) = interaction_bridge(root.path(), InteractionMode::Question);
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let interrupt = Arc::new(crate::execution::state::RunInterrupt::default());
    let run = tokio::spawn(bridge.core.clone().run_batch(
        vec![test_message("om_question", "oc_question")],
        interrupt,
        bridge.core.scope_generation("oc_question"),
        2,
        "ou_user".into(),
        rx,
    ));
    tx.send(InteractionDecision::Question {
        request_id: "q-core-1".into(),
        question_index: 0,
        option_index: 1,
        submit: false,
        texts: Vec::new(),
        by: "ou_user".into(),
    })
    .unwrap();
    tx.send(InteractionDecision::Question {
        request_id: "q-core-1".into(),
        question_index: 0,
        option_index: 1,
        submit: true,
        texts: Vec::new(),
        by: "ou_user".into(),
    })
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), run)
        .await
        .expect("question run timed out")
        .expect("run task")
        .expect("question run");
    let response = driver.question_response.lock().unwrap().clone().unwrap();
    assert_eq!(response.answers[0].question_id, "fruit");
    assert_eq!(response.answers[0].answers, vec!["Banana"]);
    let interaction = InteractionRepository::get(
        bridge.durable.as_ref(),
        &larkline_kernel::domain::InteractionId::new("q-core-1"),
    )
    .await
    .unwrap()
    .expect("question interaction persisted");
    assert_eq!(
        interaction.status,
        larkline_kernel::domain::InteractionStatus::Responded
    );
    assert_eq!(bridge.durable.turn_statuses(), vec![TurnStatus::Completed]);
    assert!(
        bridge.delivered_outbox()[0].payload["text"]
            .as_str()
            .is_some_and(|text| text.contains("question answered"))
    );
}

#[tokio::test]
async fn unified_run_cancellation_preserves_partial_answer_and_cancels_turn() {
    let root = tempfile::tempdir().unwrap();
    let (bridge, driver) = interaction_bridge(root.path(), InteractionMode::Blocking);
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    drop(tx);
    let interrupt = Arc::new(crate::execution::state::RunInterrupt::default());
    let run = tokio::spawn(bridge.core.clone().run_batch(
        vec![test_message("om_cancel", "oc_cancel")],
        Arc::clone(&interrupt),
        bridge.core.scope_generation("oc_cancel"),
        3,
        "ou_user".into(),
        rx,
    ));
    tokio::time::timeout(Duration::from_secs(5), driver.started.notified())
        .await
        .expect("driver did not start");
    interrupt.request();
    tokio::time::timeout(Duration::from_secs(5), run)
        .await
        .expect("cancel run timed out")
        .expect("run task")
        .expect("cancel run");
    assert!(driver.canceled.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(bridge.durable.turn_statuses(), vec![TurnStatus::Cancelled]);
    let deliveries = bridge.delivered_outbox();
    assert_eq!(deliveries.len(), 1);
    let text = deliveries[0].payload["text"].as_str().unwrap_or_default();
    assert!(text.contains("partial answer"), "{text}");
}

#[tokio::test]
async fn unified_run_persists_events_turn_outbox_and_native_session() {
    let root = tempfile::tempdir().unwrap();
    let mut profile = ProfileConfig::new(
        ProviderId::new("claude"),
        "cli_test_app",
        larkline_kernel::config::SecretInput::Plain("secret".into()),
        larkline_kernel::config::TenantBrand::Feishu,
    );
    profile.preferences = Some(Preferences {
        message_reply: Some(larkline_kernel::config::MessageReplyMode::Text),
        message_reply_migrated: Some(true),
        ..Default::default()
    });
    let bridge = TestBridge::new(root.path(), profile);
    let driver = Arc::new(EchoDriver::new());
    bridge
        .agent_registry()
        .register(Arc::new(EchoAdapter(driver.clone())));
    let message: InboundMessage = serde_json::from_value(json!({
        "message_id": "om_live_1",
        "chat_id": "oc_live",
        "chat_type": "p2p",
        "sender_id": "ou_user",
        "sender": { "open_id": "ou_user", "sender_type": "user" },
        "text": "hi",
    }))
    .unwrap();
    let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let interrupt = Arc::new(crate::execution::state::RunInterrupt::default());
    bridge
        .core
        .clone()
        .run_batch(
            vec![message],
            interrupt,
            bridge.core.scope_generation("oc_live"),
            7,
            "ou_user".into(),
            rx,
        )
        .await
        .unwrap();

    assert_eq!(bridge.durable.turn_count(), 1);
    assert_eq!(bridge.durable.turn_statuses(), vec![TurnStatus::Completed]);
    assert!(bridge.durable.event_count() >= 5);
    let deliveries = bridge.delivered_outbox();
    assert_eq!(deliveries.len(), 1);
    assert!(
        deliveries[0].payload["text"]
            .as_str()
            .is_some_and(|text| text.contains("hello unified")),
        "{:?}",
        deliveries[0].payload
    );
    let snapshots = bridge.durable.final_replies();
    assert_eq!(snapshots.len(), 1, "final reply snapshot must be persisted");
    assert!(
        snapshots[0].1["text"]
            .as_str()
            .is_some_and(|text| text.contains("hello unified")),
        "{:?}",
        snapshots[0].1
    );
    let session = bridge
        .durable
        .agent_session(&AgentSessionRecordId::new("agent-session:oc_live:claude"))
        .expect("agent session persisted");
    assert_eq!(session.native_session_id.as_deref(), Some("native-test-1"));
    assert_eq!(driver.ended_sessions(), 1, "core run must end its session");
}

#[tokio::test]
async fn stale_resume_failure_clears_binding_and_starts_new_session() {
    let root = tempfile::tempdir().unwrap();
    let mut profile = ProfileConfig::new(
        ProviderId::new("claude"),
        "cli_test_app",
        larkline_kernel::config::SecretInput::Plain("secret".into()),
        larkline_kernel::config::TenantBrand::Feishu,
    );
    profile.preferences = Some(Preferences {
        message_reply: Some(larkline_kernel::config::MessageReplyMode::Text),
        message_reply_migrated: Some(true),
        ..Default::default()
    });
    let bridge = TestBridge::new(root.path(), profile);
    let driver = Arc::new(EchoDriver::with_resume_failure(AgentError::protocol(
        "ACP remote error -32603: Internal error",
    )));
    bridge
        .agent_registry()
        .register(Arc::new(EchoAdapter(driver.clone())));
    let message: InboundMessage = serde_json::from_value(json!({
        "message_id": "om_stale",
        "chat_id": "oc_stale",
        "chat_type": "p2p",
        "sender_id": "ou_user",
        "sender": { "open_id": "ou_user", "sender_type": "user" },
        "text": "hi",
    }))
    .unwrap();
    let cwd = bridge
        .core
        .ensure_run_cwd(
            bridge
                .core
                .resolve_effective_settings("oc_stale", false)
                .await
                .cwd,
        )
        .await
        .to_string_lossy()
        .into_owned();
    bridge
        .sessions
        .lock()
        .await
        .set_agent("oc_stale", ProviderId::new("claude"), "stale-session", &cwd)
        .unwrap();
    let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let interrupt = Arc::new(crate::execution::state::RunInterrupt::default());
    bridge
        .core
        .clone()
        .run_batch(
            vec![message],
            interrupt,
            bridge.core.scope_generation("oc_stale"),
            1,
            "ou_user".into(),
            rx,
        )
        .await
        .unwrap();

    assert_eq!(bridge.durable.turn_statuses(), vec![TurnStatus::Completed]);
    let deliveries = bridge.delivered_outbox();
    assert_eq!(deliveries.len(), 1);
    let text = deliveries[0].payload["text"].as_str().unwrap_or_default();
    assert!(text.contains("hello unified"), "{text}");
    assert!(text.contains("恢复旧会话失败"), "{text}");
    assert_eq!(
        bridge
            .sessions
            .lock()
            .await
            .resume_for_agent("oc_stale", ProviderId::new("claude"), &cwd),
        Some("native-test-1")
    );
}

#[tokio::test]
async fn duplicate_idempotency_turn_is_rejected() {
    let root = tempfile::tempdir().unwrap();
    let mut profile = ProfileConfig::new(
        ProviderId::new("claude"),
        "cli_test_app",
        larkline_kernel::config::SecretInput::Plain("secret".into()),
        larkline_kernel::config::TenantBrand::Feishu,
    );
    profile.preferences = Some(Preferences {
        message_reply: Some(larkline_kernel::config::MessageReplyMode::Text),
        message_reply_migrated: Some(true),
        ..Default::default()
    });
    let bridge = TestBridge::new(root.path(), profile);
    let driver = Arc::new(EchoDriver::new());
    bridge
        .agent_registry()
        .register(Arc::new(EchoAdapter(driver)));
    let message: InboundMessage = serde_json::from_value(json!({
        "message_id": "om_dup",
        "chat_id": "oc_dup",
        "chat_type": "p2p",
        "sender_id": "ou_user",
        "sender": { "open_id": "ou_user", "sender_type": "user" },
        "text": "hi",
    }))
    .unwrap();
    let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let interrupt = Arc::new(crate::execution::state::RunInterrupt::default());
    bridge
        .core
        .clone()
        .run_batch(
            vec![message.clone()],
            Arc::clone(&interrupt),
            bridge.core.scope_generation("oc_dup"),
            1,
            "ou_user".into(),
            rx,
        )
        .await
        .unwrap();
    let (_tx2, rx2) = tokio::sync::mpsc::unbounded_channel();
    bridge
        .core
        .clone()
        .run_batch(
            vec![message],
            interrupt,
            bridge.core.scope_generation("oc_dup"),
            2,
            "ou_user".into(),
            rx2,
        )
        .await
        .unwrap();
    assert_eq!(
        bridge.durable.turn_count(),
        1,
        "duplicate run idempotency key must not create or execute another turn"
    );
    assert_eq!(bridge.delivered_outbox().len(), 1);
}
#[tokio::test]
async fn unified_run_retries_transient_outbox_failure_without_losing_reply() {
    use larkline_contract::ports::durable::OutboxRepository;

    let root = tempfile::tempdir().unwrap();
    let mut profile = ProfileConfig::new(
        ProviderId::new("claude"),
        "cli_test_app",
        larkline_kernel::config::SecretInput::Plain("secret".into()),
        larkline_kernel::config::TenantBrand::Feishu,
    );
    profile.preferences = Some(Preferences {
        message_reply: Some(larkline_kernel::config::MessageReplyMode::Text),
        message_reply_migrated: Some(true),
        ..Default::default()
    });
    let bridge = TestBridge::new(root.path(), profile);
    let driver = Arc::new(EchoDriver::new());
    bridge
        .agent_registry()
        .register(Arc::new(EchoAdapter(driver)));
    bridge.outbox_transport.fail_next(1);
    let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let interrupt = Arc::new(crate::execution::state::RunInterrupt::default());
    bridge
        .core
        .clone()
        .run_batch(
            vec![test_message("om_outbox", "oc_outbox")],
            interrupt,
            bridge.core.scope_generation("oc_outbox"),
            4,
            "ou_user".into(),
            rx,
        )
        .await
        .unwrap();
    assert_eq!(bridge.durable.turn_statuses(), vec![TurnStatus::Completed]);
    assert!(bridge.delivered_outbox().is_empty());
    assert_eq!(
        OutboxRepository::pending_count(bridge.durable.as_ref())
            .await
            .unwrap(),
        1,
        "failed delivery must remain durable for retry"
    );

    let due = OutboxRepository::due(
        bridge.durable.as_ref(),
        Utc::now() + chrono::Duration::seconds(10),
        10,
    )
    .await
    .unwrap();
    assert_eq!(due.len(), 1);
    OutboxRepository::mark_retry(
        bridge.durable.as_ref(),
        &due[0].id,
        1,
        Utc::now() - chrono::Duration::seconds(1),
        "made due for test",
    )
    .await
    .unwrap();
    let report = bridge.core.dispatch_outbox_due().await.unwrap();
    assert_eq!(report.sent, 1);
    let deliveries = bridge.delivered_outbox();
    assert_eq!(deliveries.len(), 1);
    assert!(
        deliveries[0].payload["text"]
            .as_str()
            .is_some_and(|text| text.contains("hello unified"))
    );
    assert_eq!(
        OutboxRepository::pending_count(bridge.durable.as_ref())
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn unified_runtime_store_recovery_marks_inflight_unknown_without_replay() {
    use crate::durable::recovery::{RecoveryManager, UnknownProviderInspector};
    use crate::durable::{BeginRun, DurableRuntime};
    use larkline_contract::ports::durable::{
        AgentSessionRepository, EventRepository, InboundMessageRepository, InteractionRepository,
        OutboxRepository, TurnRepository,
    };
    use larkline_kernel::domain::agent_event::AgentEvent as Event;
    use larkline_kernel::domain::{AgentTransport, EventId};

    let root = tempfile::tempdir().unwrap();
    let (bridge, _) = interaction_bridge(root.path(), InteractionMode::Blocking);
    let turns: Arc<dyn TurnRepository> = bridge.durable.clone();
    let events: Arc<dyn EventRepository> = bridge.durable.clone();
    let interactions: Arc<dyn InteractionRepository> = bridge.durable.clone();
    let outbox: Arc<dyn OutboxRepository> = bridge.durable.clone();
    let agent_sessions: Arc<dyn AgentSessionRepository> = bridge.durable.clone();
    let inbound: Arc<dyn InboundMessageRepository> = bridge.durable.clone();
    let durable = DurableRuntime::new(
        Arc::clone(&turns),
        events,
        Arc::clone(&interactions),
        Arc::clone(&outbox),
        Arc::clone(&agent_sessions),
        inbound,
    );
    let BeginRun::Active(mut run) = durable
        .begin_run(
            "oc_recovery",
            ProviderId::new("claude"),
            AgentTransport::NativeStdio,
            root.path().to_path_buf(),
            "message:om_recovery",
            Duration::from_secs(60),
        )
        .await
        .unwrap()
    else {
        panic!("fresh idempotency key must create an active run");
    };
    run.record(AgentEventEnvelope {
        event_id: EventId::new("recovery-evt-1"),
        session_id: run.session_id().clone(),
        agent_session_id: run.agent_session_id().clone(),
        turn_id: Some(run.turn_id().clone()),
        provider_id: *run.provider_id(),
        sequence: 0,
        occurred_at: Utc::now(),
        event: Event::TurnStarted,
        native: None,
    })
    .await
    .unwrap();
    let recovery = RecoveryManager::new(
        turns,
        interactions,
        outbox,
        agent_sessions,
        Arc::new(UnknownProviderInspector),
        Arc::new(larkline_contract::ports::time::SystemClock),
    );
    let report = recovery.recover().await.unwrap();
    assert_eq!(report.unknown_turns, 1);
    assert_eq!(report.due_outbox, 0);
    assert_eq!(bridge.durable.turn_statuses(), vec![TurnStatus::Unknown]);
    let session = bridge
        .durable
        .agent_session(&AgentSessionRecordId::new(
            "agent-session:oc_recovery:claude",
        ))
        .unwrap();
    assert_eq!(session.status, AgentSessionStatus::Failed);
    assert!(
        bridge.delivered_outbox().is_empty(),
        "recovery must not replay a prompt or deliver a fabricated reply"
    );
}

#[tokio::test]
async fn unified_run_records_process_exit_as_unknown_durable_turn() {
    let root = tempfile::tempdir().unwrap();
    let mut profile = ProfileConfig::new(
        ProviderId::new("claude"),
        "cli_test_app",
        larkline_kernel::config::SecretInput::Plain("secret".into()),
        larkline_kernel::config::TenantBrand::Feishu,
    );
    profile.preferences = Some(Preferences {
        message_reply: Some(larkline_kernel::config::MessageReplyMode::Text),
        message_reply_migrated: Some(true),
        ..Default::default()
    });
    let bridge = TestBridge::new(root.path(), profile);
    let driver = Arc::new(EchoDriver::crashing(AgentError::with_kind(
        larkline_kernel::domain::error::AgentErrorKind::ProcessExited,
        "fake provider crashed",
    )));
    bridge
        .agent_registry()
        .register(Arc::new(EchoAdapter(driver.clone())));
    let message: InboundMessage = serde_json::from_value(json!({
        "message_id": "om_crash_1",
        "chat_id": "oc_crash",
        "chat_type": "p2p",
        "sender_id": "ou_user",
        "sender": { "open_id": "ou_user", "sender_type": "user" },
        "text": "hi",
    }))
    .unwrap();
    let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let interrupt = Arc::new(crate::execution::state::RunInterrupt::default());
    bridge
        .core
        .clone()
        .run_batch(
            vec![message],
            interrupt,
            bridge.core.scope_generation("oc_crash"),
            9,
            "ou_user".into(),
            rx,
        )
        .await
        .unwrap();
    assert_eq!(
        bridge.durable.turn_statuses(),
        vec![TurnStatus::Unknown],
        "process exit must be recorded as Unknown, not Failed"
    );
    assert_eq!(driver.ended_sessions(), 1);
}

#[tokio::test]
async fn doctor_echo_runs_opt_in_probe_without_durable_side_effects() {
    let root = tempfile::tempdir().unwrap();
    let mut profile = ProfileConfig::new(
        ProviderId::new("claude"),
        "cli_test_app",
        larkline_kernel::config::SecretInput::Plain("secret".into()),
        larkline_kernel::config::TenantBrand::Feishu,
    );
    profile.access = Some(crate::config::Access {
        admins: vec!["ou_user".into()],
        ..crate::config::Access::default()
    });
    let bridge = TestBridge::new(root.path(), profile);
    let driver = Arc::new(EchoDriver::new());
    bridge
        .agent_registry()
        .register(Arc::new(EchoAdapter(driver.clone())));
    let message: InboundMessage = serde_json::from_value(json!({
        "message_id": "om_doctor_echo",
        "chat_id": "oc_doctor",
        "chat_type": "group",
        "sender_id": "ou_user",
        "sender": { "open_id": "ou_user", "sender_type": "user" },
        "text": "/doctor echo",
    }))
    .unwrap();
    let before_turns = bridge.durable.turn_count();
    let outcome = crate::commands::handle(&bridge.core, &message, "/doctor", "echo")
        .await
        .expect("doctor command handled");
    assert!(
        outcome
            .reply
            .contains("agent echo check: ok (hello unified)"),
        "{}",
        outcome.reply
    );
    assert_eq!(driver.ended_sessions(), 1);
    assert_eq!(
        bridge.durable.turn_count(),
        before_turns,
        "opt-in echo probe must not write a durable turn"
    );
}

#[test]
fn card_metadata_note_includes_agent_elapsed_model_effort_and_output_tokens() {
    let profile = ProfileConfig {
        agent_kind: ProviderId::new("claude"),
        ..ProfileConfig::default()
    };
    let mut view = larkline_contract::model::view_model::ConversationView::new(
        SessionId::new("sess-meta"),
        AgentSessionRecordId::new("agent-meta"),
    );
    view.status = larkline_contract::model::view_model::ConversationStatus::Completed;
    view.model = Some("opencode-go/deepseek-v4.1-flash".into());
    view.effort = Some("high".into());
    view.usage.output_tokens = Some(1234);

    let started = std::time::Instant::now() - std::time::Duration::from_millis(2500);
    let note =
        CoreRuntime::card_metadata_note(&profile, &view, started, larkline_i18n::Localizer::zh());
    assert!(note.contains("Claude Code"), "{note}");
    assert!(note.contains("已完成"), "{note}");
    assert!(note.contains("2.5s"), "{note}");
    assert!(
        note.contains("模型：opencode-go/deepseek-v4.1-flash"),
        "{note}"
    );
    assert!(note.contains("effort：high"), "{note}");
    assert!(note.contains("输出：1234 tokens"), "{note}");

    view.model = None;
    view.effort = None;
    view.config_options = vec![
        larkline_kernel::domain::agent_event::ConfigOption {
            id: "model".into(),
            name: "Model".into(),
            current: Some("configured-model".into()),
            choices: Vec::new(),
        },
        larkline_kernel::domain::agent_event::ConfigOption {
            id: "effort".into(),
            name: "Effort".into(),
            current: Some("medium".into()),
            choices: Vec::new(),
        },
    ];
    let fallback =
        CoreRuntime::card_metadata_note(&profile, &view, started, larkline_i18n::Localizer::zh());
    assert!(fallback.contains("模型：configured-model"), "{fallback}");
    assert!(fallback.contains("effort：medium"), "{fallback}");
}

#[test]
fn answer_only_view_remaps_timeline_for_cot_reply() {
    use larkline_contract::model::view_model::{
        ConversationView, MessagePart, MessageStatus, MessageView, TimelineEntry,
    };

    let mut view = ConversationView::new(
        SessionId::new("sess-answer-only"),
        AgentSessionRecordId::new("agent-answer-only"),
    );
    view.messages.push(MessageView {
        id: "m1".into(),
        role: MessageRole::Assistant,
        parts: vec![
            MessagePart::Thinking {
                text: "plan".into(),
            },
            MessagePart::Text {
                text: "answer".into(),
            },
            MessagePart::Text {
                text: "follow-up".into(),
            },
        ],
        status: MessageStatus::Completed,
        created_at: None,
        completed_at: None,
    });
    view.messages.push(MessageView {
        id: "m2".into(),
        role: MessageRole::User,
        parts: vec![MessagePart::Text {
            text: "question".into(),
        }],
        status: MessageStatus::Completed,
        created_at: None,
        completed_at: None,
    });
    view.timeline = vec![
        TimelineEntry::MessagePart {
            message_index: 0,
            part_index: 0,
        },
        TimelineEntry::MessagePart {
            message_index: 0,
            part_index: 1,
        },
        TimelineEntry::Tool {
            tool_call_id: "tool-1".into(),
        },
        TimelineEntry::MessagePart {
            message_index: 0,
            part_index: 2,
        },
        TimelineEntry::MessagePart {
            message_index: 1,
            part_index: 0,
        },
        TimelineEntry::Notice { notice_index: 0 },
    ];
    view.notices.push("tip".into());

    let answer_only = super::answer_only_view(&view);
    assert_eq!(answer_only.messages.len(), 1);
    assert_eq!(answer_only.messages[0].parts.len(), 2);
    assert_eq!(
        answer_only.timeline,
        vec![
            TimelineEntry::MessagePart {
                message_index: 0,
                part_index: 0,
            },
            TimelineEntry::MessagePart {
                message_index: 0,
                part_index: 1,
            },
            TimelineEntry::Notice { notice_index: 0 },
        ]
    );
}

#[test]
fn english_card_metadata_note_is_localized() {
    let profile = ProfileConfig {
        agent_kind: ProviderId::new("claude"),
        ..ProfileConfig::default()
    };
    let mut view = larkline_contract::model::view_model::ConversationView::new(
        SessionId::new("sess-meta-en"),
        AgentSessionRecordId::new("agent-meta-en"),
    );
    view.status = larkline_contract::model::view_model::ConversationStatus::Completed;
    view.model = Some("deepseek-v4.1-flash".into());
    view.effort = Some("high".into());
    view.usage.output_tokens = Some(1234);
    let started = std::time::Instant::now() - std::time::Duration::from_millis(2500);
    let note =
        CoreRuntime::card_metadata_note(&profile, &view, started, larkline_i18n::Localizer::en());
    assert!(note.contains("Claude Code"), "{note}");
    assert!(note.contains("Completed"), "{note}");
    assert!(note.contains("Model: deepseek-v4.1-flash"), "{note}");
    assert!(note.contains("effort: high"), "{note}");
    assert!(note.contains("Output: 1234 tokens"), "{note}");
    assert!(
        !note.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)),
        "{note}"
    );
}

#[derive(Default)]
struct StreamCalls {
    content: Mutex<Vec<String>>,
    cards: Mutex<Vec<serde_json::Value>>,
}

struct RecordingStream(Arc<StreamCalls>);

use larkline_contract::ports::platform::PlatformError;

#[async_trait]
impl PlatformStream for RecordingStream {
    fn message_id(&self) -> &str {
        "om_stream"
    }
    fn is_live(&self) -> bool {
        true
    }
    async fn set_content(&mut self, content: &str) -> Result<bool, PlatformError> {
        self.0.content.lock().unwrap().push(content.to_string());
        Ok(true)
    }
    async fn set_card(&mut self, card: &RenderedCard) -> Result<bool, PlatformError> {
        self.0.cards.lock().unwrap().push(card.as_value().clone());
        Ok(true)
    }
    async fn finish(&mut self, _content: &str) -> Result<bool, PlatformError> {
        Ok(true)
    }
}

fn stream_text_view(text: &str) -> ConversationView {
    use larkline_contract::model::view_model::{
        ConversationStatus, MessagePart, MessageStatus, MessageView, TimelineEntry,
    };
    let mut view = ConversationView::new(
        SessionId::new("stream-session"),
        AgentSessionRecordId::new("stream-agent"),
    );
    view.status = ConversationStatus::Running;
    view.messages.push(MessageView {
        id: "m1".into(),
        role: MessageRole::Assistant,
        parts: vec![MessagePart::Text { text: text.into() }],
        status: MessageStatus::Streaming,
        created_at: None,
        completed_at: None,
    });
    view.timeline.push(TimelineEntry::MessagePart {
        message_index: 0,
        part_index: 0,
    });
    view
}

#[tokio::test]
async fn text_delta_streaming_updates_only_the_answer_element() {
    use super::deck::CardDeckSession;

    let root = tempfile::tempdir().unwrap();
    let profile = ProfileConfig::new(
        ProviderId::new("claude"),
        "cli_test_app",
        larkline_kernel::config::SecretInput::Plain("secret".into()),
        larkline_kernel::config::TenantBrand::Feishu,
    );
    let bridge = TestBridge::new(root.path(), profile.clone());
    let calls = Arc::new(StreamCalls::default());
    let mut deck =
        CardDeckSession::with_primary_stream(Box::new(RecordingStream(Arc::clone(&calls))));
    let started = std::time::Instant::now();
    let view = stream_text_view("hello");
    bridge
        .core
        .refresh_conversation_card(RefreshConversationCard {
            scope: "oc_chat",
            chat_id: "oc_chat",
            source_message_id: "om_source",
            deck: &mut deck,
            durable_run: None,
            profile: &profile,
            view: &view,
            format: CardFormat::Markdown,
            started,
            stop: None,
            content_only: false,
        })
        .await;
    assert_eq!(calls.cards.lock().unwrap().len(), 1);
    assert!(calls.content.lock().unwrap().is_empty());
    assert!(!deck.full_refresh_needed());

    deck.observe_event(
        &view,
        &Event::TextDelta {
            message_id: Some("m1".into()),
            text: " world".into(),
        },
    );
    assert!(
        !deck.full_refresh_needed(),
        "plain text continuation stays element-only"
    );
    let updated = stream_text_view("hello world");
    let content_only = !deck.full_refresh_needed();
    bridge
        .core
        .refresh_conversation_card(RefreshConversationCard {
            scope: "oc_chat",
            chat_id: "oc_chat",
            source_message_id: "om_source",
            deck: &mut deck,
            durable_run: None,
            profile: &profile,
            view: &updated,
            format: CardFormat::Markdown,
            started,
            stop: None,
            content_only,
        })
        .await;
    assert_eq!(calls.cards.lock().unwrap().len(), 1, "no full card rewrite");
    assert_eq!(
        calls.content.lock().unwrap().as_slice(),
        ["hello world".to_string()]
    );

    // Thinking/tool structure changes still schedule a full card update so the
    // new sections render as collapsible panels.
    deck.observe_event(
        &updated,
        &Event::ThinkingDelta {
            message_id: Some("m1".into()),
            text: "thinking".into(),
        },
    );
    assert!(deck.full_refresh_needed());

    // A new text part after a tool starts a new timeline block, not an append
    // to the streamed element.
    use larkline_contract::model::view_model::TimelineEntry;
    let mut tool_view = updated.clone();
    tool_view.timeline.push(TimelineEntry::Tool {
        tool_call_id: "tool-1".into(),
    });
    use super::cards::StreamingAnswerTracker;
    let mut tracker = StreamingAnswerTracker::new();
    let saved_card = RenderedCard::from_value(calls.cards.lock().unwrap()[0].clone())
        .expect("recording stream stores valid cards");
    tracker.record_full(&updated, &saved_card);
    tracker.observe_event(
        &tool_view,
        &Event::TextDelta {
            message_id: Some("m1".into()),
            text: "next".into(),
        },
    );
    assert!(tracker.full_refresh_needed());
}

#[tokio::test]
async fn live_card_growth_creates_continuation_cards_and_final_payload_reuses_them() {
    use super::deck::CardDeckSession;
    use larkline_contract::model::durable::CardDeckBinding;

    let root = tempfile::tempdir().unwrap();
    let profile = ProfileConfig::new(
        ProviderId::new("claude"),
        "cli_test_app",
        larkline_kernel::config::SecretInput::Plain("secret".into()),
        larkline_kernel::config::TenantBrand::Feishu,
    );
    let bridge = TestBridge::new(root.path(), profile.clone());
    bridge
        .platform
        .allow_streaming
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let calls = Arc::new(StreamCalls::default());
    let mut deck =
        CardDeckSession::with_primary_stream(Box::new(RecordingStream(Arc::clone(&calls))));
    let started = std::time::Instant::now();

    let first = stream_text_view(&"a".repeat(200));
    bridge
        .core
        .refresh_conversation_card(RefreshConversationCard {
            scope: "oc_chat",
            chat_id: "oc_chat",
            source_message_id: "om_source",
            deck: &mut deck,
            durable_run: None,
            profile: &profile,
            view: &first,
            format: CardFormat::Markdown,
            started,
            stop: None,
            content_only: false,
        })
        .await;
    assert_eq!(
        calls.cards.lock().unwrap().len(),
        1,
        "first card updated in place"
    );
    assert_eq!(
        bridge.platform.sent_cards.lock().unwrap().len(),
        0,
        "continuations start as CardKit streaming entities, not plain cards"
    );
    assert_eq!(deck.continuation_count(), 3);
    let started_streams = bridge
        .platform
        .streamed_cards
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, op, _)| op == "start")
        .count();
    assert_eq!(started_streams, 3, "all continuations are streaming cards");
    assert!(
        deck.full_refresh_needed(),
        "multi-card frames disable element-only updates"
    );

    let grown = stream_text_view(&"a".repeat(260));
    bridge
        .core
        .refresh_conversation_card(RefreshConversationCard {
            scope: "oc_chat",
            chat_id: "oc_chat",
            source_message_id: "om_source",
            deck: &mut deck,
            durable_run: None,
            profile: &profile,
            view: &grown,
            format: CardFormat::Markdown,
            started,
            stop: None,
            content_only: false,
        })
        .await;
    assert_eq!(
        calls.cards.lock().unwrap().len(),
        1,
        "first card is unchanged once growth only appends to continuations"
    );
    assert_eq!(
        deck.continuation_count(),
        4,
        "growth appends one continuation card"
    );
    assert_eq!(
        bridge.platform.sent_cards.lock().unwrap().len(),
        0,
        "continuation growth still uses CardKit streaming cards"
    );
    assert_eq!(
        bridge.platform.updated_cards.lock().unwrap().len(),
        0,
        "live continuation updates go through streaming handles"
    );
    let log = bridge.platform.streamed_cards.lock().unwrap().clone();
    assert_eq!(
        log.iter().filter(|(_, op, _)| op == "start").count(),
        4,
        "four continuation cards were started as rich streaming cards"
    );
    assert_eq!(
        log.iter().filter(|(_, op, _)| op == "live").count(),
        1,
        "only the continuation whose slice changed was updated live"
    );

    // Repeating an identical refresh must send ZERO duplicate updates (proves
    // updated continuation slots record their new content hash).
    bridge
        .core
        .refresh_conversation_card(RefreshConversationCard {
            scope: "oc_chat",
            chat_id: "oc_chat",
            source_message_id: "om_source",
            deck: &mut deck,
            durable_run: None,
            profile: &profile,
            view: &grown,
            format: CardFormat::Markdown,
            started,
            stop: None,
            content_only: false,
        })
        .await;
    let log_after_repeat = bridge.platform.streamed_cards.lock().unwrap().clone();
    assert_eq!(
        log_after_repeat
            .iter()
            .filter(|(_, op, _)| op == "live")
            .count(),
        1,
        "unchanged continuation slots must not be re-pushed on subsequent ticks"
    );

    for (_, op, card) in log
        .iter()
        .filter(|(_, op, _)| op == "start" || op == "live")
    {
        assert_eq!(
            card["schema"], "2.0",
            "continuation must be a rich card: {op}"
        );
        assert!(card.get("body").is_some(), "rich card body missing");
    }

    let shrunk = stream_text_view(&"a".repeat(70));
    bridge
        .core
        .refresh_conversation_card(RefreshConversationCard {
            scope: "oc_chat",
            chat_id: "oc_chat",
            source_message_id: "om_source",
            deck: &mut deck,
            durable_run: None,
            profile: &profile,
            view: &shrunk,
            format: CardFormat::Markdown,
            started,
            stop: None,
            content_only: false,
        })
        .await;
    assert_eq!(
        calls.cards.lock().unwrap().len(),
        1,
        "shrink did not change the first card slice"
    );
    assert_eq!(
        deck.continuation_count(),
        1,
        "shrink retires orphaned continuation slots"
    );
    let log = bridge.platform.streamed_cards.lock().unwrap().clone();
    assert_eq!(
        log.iter().filter(|(_, op, _)| op == "live").count(),
        2,
        "one remaining continuation updated live during shrink"
    );
    assert_eq!(
        log.iter().filter(|(_, op, _)| op == "card").count(),
        3,
        "three orphaned continuation cards were retired via their streams"
    );
    assert_eq!(
        log.iter().filter(|(_, op, _)| op == "finish").count(),
        3,
        "retired streams were closed"
    );
    assert_eq!(
        bridge.platform.updated_cards.lock().unwrap().len(),
        0,
        "streaming slots never fall back to message updates"
    );

    let binding = CardDeckBinding {
        primary_message_id: Some("om_stream".into()),
        continuation_message_ids: vec!["om_c1".into(), "om_c2".into()],
        paused: false,
    };
    let payload = bridge
        .core
        .build_final_reply_payload(FinalReplyPayload {
            profile: &profile,
            scope: "oc_chat",
            chat_id: "oc_chat",
            source_message_id: "om_source",
            binding: &binding,
            view: &stream_text_view("final"),
            reply_mode: larkline_kernel::config::MessageReplyMode::Markdown,
            started,
        })
        .await;
    assert_eq!(payload["kind"], "card_update", "{payload}");
    assert_eq!(
        payload["continuation_message_ids"],
        serde_json::json!(["om_c1", "om_c2"])
    );
    assert!(payload.get("retired_card").is_some(), "{payload}");
}

#[tokio::test]
async fn paused_deck_blocks_later_refreshes_and_rate_limit_preserves_live_stream() {
    use super::deck::{CardDeckSession, DeckRoute};
    use larkline_contract::ports::platform::{PlatformError, PlatformStream};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct RateLimitedOnceStream {
        live: AtomicBool,
        fail_next: AtomicBool,
        writes: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl PlatformStream for RateLimitedOnceStream {
        fn message_id(&self) -> &str {
            "om_rl_stream"
        }
        fn is_live(&self) -> bool {
            self.live.load(Ordering::SeqCst)
        }
        async fn set_content(&mut self, _: &str) -> Result<bool, PlatformError> {
            Err(PlatformError::RateLimited("429".into()))
        }
        async fn set_card(&mut self, _: &RenderedCard) -> Result<bool, PlatformError> {
            if self.fail_next.swap(false, Ordering::SeqCst) {
                return Err(PlatformError::RateLimited("429".into()));
            }
            self.writes.fetch_add(1, Ordering::SeqCst);
            Ok(true)
        }
        async fn finish(&mut self, _: &str) -> Result<bool, PlatformError> {
            self.live.store(false, Ordering::SeqCst);
            Ok(true)
        }
    }

    let root = tempfile::tempdir().unwrap();
    let profile = ProfileConfig::new(
        ProviderId::new("claude"),
        "cli_test_app",
        larkline_kernel::config::SecretInput::Plain("secret".into()),
        larkline_kernel::config::TenantBrand::Feishu,
    );
    let bridge = TestBridge::new(root.path(), profile.clone());
    let writes = Arc::new(AtomicUsize::new(0));
    let stream = RateLimitedOnceStream {
        live: AtomicBool::new(true),
        fail_next: AtomicBool::new(true),
        writes: Arc::clone(&writes),
    };
    let mut deck = CardDeckSession::with_primary_stream(Box::new(stream));
    let started = std::time::Instant::now();
    let view = stream_text_view("hello rate limit");

    // 1. Rate-limited update must keep the stream live, skip fallback
    //    `update_card_message`, and engage cooldown.
    bridge
        .core
        .refresh_conversation_card(RefreshConversationCard {
            scope: "oc_chat",
            chat_id: "oc_chat",
            source_message_id: "om_src",
            deck: &mut deck,
            durable_run: None,
            profile: &profile,
            view: &view,
            format: CardFormat::Markdown,
            started,
            stop: None,
            content_only: false,
        })
        .await;
    assert!(
        deck.has_live_primary_stream(),
        "429 rate limit must never kill a live CardKit stream"
    );
    assert!(
        bridge.platform.updated_cards.lock().unwrap().is_empty(),
        "429 rate limit must not hammer fallback update_card_message"
    );
    assert_eq!(writes.load(Ordering::SeqCst), 0);

    // 2. While cooling down, refreshes are skipped cleanly.
    bridge
        .core
        .refresh_conversation_card(RefreshConversationCard {
            scope: "oc_chat",
            chat_id: "oc_chat",
            source_message_id: "om_src",
            deck: &mut deck,
            durable_run: None,
            profile: &profile,
            view: &view,
            format: CardFormat::Markdown,
            started,
            stop: None,
            content_only: false,
        })
        .await;
    assert_eq!(writes.load(Ordering::SeqCst), 0);

    // 3. Once cooldown elapses, the same live stream resumes cleanly.
    deck.clear_cooldown_for_test();
    bridge
        .core
        .refresh_conversation_card(RefreshConversationCard {
            scope: "oc_chat",
            chat_id: "oc_chat",
            source_message_id: "om_src",
            deck: &mut deck,
            durable_run: None,
            profile: &profile,
            view: &view,
            format: CardFormat::Markdown,
            started,
            stop: None,
            content_only: false,
        })
        .await;
    assert_eq!(writes.load(Ordering::SeqCst), 1);

    // 4. Pausing freezes the deck so later refreshes (e.g. post-permission)
    //    cannot overwrite the paused card.
    let locale = larkline_i18n::Localizer::default();
    deck.pause(
        &*bridge.platform,
        DeckRoute {
            scope: "oc_chat",
            chat_id: "oc_chat",
            source_message_id: Some("om_src"),
        },
        None,
        locale,
    )
    .await;
    assert!(deck.is_paused());
    let after_pause = stream_text_view("should not overwrite paused snapshot");
    bridge
        .core
        .refresh_conversation_card(RefreshConversationCard {
            scope: "oc_chat",
            chat_id: "oc_chat",
            source_message_id: "om_src",
            deck: &mut deck,
            durable_run: None,
            profile: &profile,
            view: &after_pause,
            format: CardFormat::Markdown,
            started,
            stop: None,
            content_only: false,
        })
        .await;
    assert!(bridge.platform.updated_cards.lock().unwrap().is_empty());
}

#[tokio::test]
async fn continuation_open_failure_stops_prefix_growth_without_shifting_slots() {
    use super::deck::{CardDeckSession, DeckRoute};
    use larkline_contract::ports::platform::{
        PlatformError, PlatformPort, PlatformStream, StreamTarget,
    };
    use larkline_kernel::domain::ids::MessageId;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct FailFirstContinuationPlatform {
        send_calls: AtomicUsize,
    }

    #[async_trait]
    impl PlatformPort for FailFirstContinuationPlatform {
        async fn send_text(&self, _: &str, _: String) -> Result<MessageId, PlatformError> {
            Err(PlatformError::other("unused"))
        }
        async fn send_dm_text(&self, _: &str, _: String) -> Result<MessageId, PlatformError> {
            Err(PlatformError::other("unused"))
        }
        async fn send_markdown(&self, _: &str, _: String) -> Result<MessageId, PlatformError> {
            Err(PlatformError::other("unused"))
        }
        async fn send_card(&self, _: &str, _: &RenderedCard) -> Result<MessageId, PlatformError> {
            let n = self.send_calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                Err(PlatformError::other("transient failure on slot 1"))
            } else {
                Ok(MessageId(format!("om_unexpected_{n}")))
            }
        }
        async fn reply_text(&self, _: &MessageId, _: String) -> Result<MessageId, PlatformError> {
            Err(PlatformError::other("unused"))
        }
        async fn reply_markdown(
            &self,
            _: &MessageId,
            _: String,
        ) -> Result<MessageId, PlatformError> {
            Err(PlatformError::other("unused"))
        }
        async fn reply_card(
            &self,
            _: &MessageId,
            _: &RenderedCard,
        ) -> Result<MessageId, PlatformError> {
            Err(PlatformError::other("unused"))
        }
        async fn send_card_reference(&self, _: &str, _: &str) -> Result<MessageId, PlatformError> {
            Err(PlatformError::other("unused"))
        }
        async fn reply_card_reference(
            &self,
            _: &MessageId,
            _: &str,
        ) -> Result<MessageId, PlatformError> {
            Err(PlatformError::other("unused"))
        }
        async fn update_card_message(
            &self,
            _: &str,
            _: &RenderedCard,
        ) -> Result<(), PlatformError> {
            Ok(())
        }
        async fn create_card_entity(&self, _: &RenderedCard) -> Result<String, PlatformError> {
            Err(PlatformError::other("unused"))
        }
        async fn start_stream(
            &self,
            _: StreamTarget<'_>,
            _: RenderedCard,
            _: &str,
        ) -> Result<Box<dyn PlatformStream>, PlatformError> {
            Err(PlatformError::other("streaming disabled"))
        }
    }

    let platform = FailFirstContinuationPlatform {
        send_calls: AtomicUsize::new(0),
    };
    let mut deck = CardDeckSession::with_primary_message("om_primary");
    let make_card = |label: &str| {
        RenderedCard::from_value(serde_json::json!({
            "schema": "2.0",
            "body": { "elements": [{ "tag": "markdown", "content": label }] }
        }))
        .unwrap()
    };
    let cards = vec![make_card("c0"), make_card("c1"), make_card("c2")];
    let view = stream_text_view("text");
    deck.refresh(
        &platform,
        DeckRoute {
            scope: "oc_chat",
            chat_id: "oc_chat",
            source_message_id: Some("om_src"),
        },
        &view,
        &cards,
        false,
        larkline_i18n::Localizer::default(),
    )
    .await;
    assert_eq!(
        platform.send_calls.load(Ordering::SeqCst),
        1,
        "must stop immediately when slot 1 fails instead of opening slot 2 out of order"
    );
    assert_eq!(deck.continuation_count(), 0);
}

#[test]
fn streaming_content_update_falls_back_when_panel_structure_changes() {
    let view = stream_text_view("hello");
    let card = |content: &str, note: &str, with_panel: bool| {
        let mut elements = vec![
            serde_json::json!({
                "tag": "markdown",
                "element_id": "stream_md",
                "content": content,
            }),
            serde_json::json!({
                "tag": "markdown",
                "text_size": "notation",
                "content": note,
            }),
        ];
        if with_panel {
            elements.push(serde_json::json!({
                "tag": "collapsible_panel",
                "expanded": false,
                "header": { "title": { "tag": "plain_text", "content": "工具调用" } },
                "elements": [{ "tag": "markdown", "content": "tool" }],
            }));
        }
        RenderedCard::from_value(serde_json::json!({
            "schema": "2.0",
            "body": { "elements": elements },
        }))
        .expect("valid card")
    };
    use super::cards::StreamingAnswerTracker;
    let mut tracker = StreamingAnswerTracker::new();
    tracker.record_full(&view, &card("hello", "Claude · 运行中 · 0.1s", true));

    // Same panels/footers with new answer text and elapsed time stay eligible.
    assert!(tracker.structure_matches(&card("hello world", "Claude · 运行中 · 0.2s", true)));
    // A size-policy change that drops the tools panel requires a full update.
    assert!(!tracker.structure_matches(&card("hello world", "Claude · 运行中 · 0.2s", false)));
}

#[tokio::test]
async fn paused_markdown_final_reply_is_delivered_as_card() {
    use larkline_contract::model::view_model::{
        ConversationStatus, ConversationView, MessagePart, MessageStatus, MessageView,
        TimelineEntry,
    };
    use larkline_kernel::config::MessageReplyMode;

    let root = tempfile::tempdir().unwrap();
    let profile = ProfileConfig::new(
        ProviderId::new("claude"),
        "cli_test_app",
        larkline_kernel::config::SecretInput::Plain("secret".into()),
        larkline_kernel::config::TenantBrand::Feishu,
    );
    let bridge = TestBridge::new(root.path(), profile.clone());
    let started = std::time::Instant::now();
    let build_view = |text: String, session: &str| {
        let mut view = ConversationView::new(
            SessionId::new(session),
            AgentSessionRecordId::new(format!("agent-{session}")),
        );
        view.status = ConversationStatus::Completed;
        view.messages.push(MessageView {
            id: "m1".into(),
            role: MessageRole::Assistant,
            parts: vec![MessagePart::Text { text }],
            status: MessageStatus::Completed,
            created_at: None,
            completed_at: None,
        });
        view.timeline = vec![TimelineEntry::MessagePart {
            message_index: 0,
            part_index: 0,
        }];
        view
    };

    // A short answer after the 8.5-minute pause still goes out as a card, not
    // as a bare markdown message.
    let short = build_view("short answer".into(), "paused-short");
    let paused_binding = larkline_contract::model::durable::CardDeckBinding {
        primary_message_id: Some("om_stream".into()),
        continuation_message_ids: Vec::new(),
        paused: true,
    };
    let payload = bridge
        .core
        .build_final_reply_payload(FinalReplyPayload {
            profile: &profile,
            scope: "oc_chat",
            chat_id: "oc_chat",
            source_message_id: "om_src",
            binding: &paused_binding,
            view: &short,
            reply_mode: MessageReplyMode::Markdown,
            started,
        })
        .await;
    assert_eq!(payload["kind"], "card", "{payload}");

    assert!(payload.get("markdown").is_none());
    assert_eq!(payload["card"]["schema"], "2.0");
}

#[tokio::test]
async fn silent_driver_sink_drop_marks_turn_unknown_without_hanging() {
    use larkline_contract::ports::{AgentDriver, ResumeSessionRequest};

    struct SilentDropDriver;

    #[async_trait]
    impl AgentDriver for SilentDropDriver {
        async fn describe(&self) -> Result<ProviderDescriptor, AgentError> {
            Ok(ProviderDescriptor {
                id: ProviderId::new(ProviderId::CLAUDE),
                display_name: "Claude".into(),
                version: None,
                transport: AgentTransport::NativeStdio,
                binary: PathBuf::from("/bin/true"),
            })
        }
        async fn capabilities(
            &self,
            _ctx: &DriverContext,
        ) -> Result<AgentCapabilities, AgentError> {
            Ok(AgentCapabilities::from_availability(
                ProviderId::new("claude"),
                &AgentAvailability::available(PathBuf::from("/bin/true")),
                larkline_i18n::Localizer::default(),
            ))
        }
        async fn start_session(
            &self,
            request: StartSessionRequest,
        ) -> Result<AgentSessionHandle, AgentError> {
            // Drop request.event_sink immediately without storing or publishing
            // any terminal event.
            let session_id = request.context.session_id;
            let agent_session_id = request.agent_session_id;
            drop(request.event_sink);
            Ok(AgentSessionHandle {
                session_id,
                agent_session_id,
                provider_id: ProviderId::new(ProviderId::CLAUDE),
                transport: AgentTransport::NativeStdio,
                native_session_id: None,
            })
        }
        async fn resume_session(
            &self,
            _request: ResumeSessionRequest,
        ) -> Result<AgentSessionHandle, AgentError> {
            Err(AgentError::unsupported("no resume"))
        }
        async fn send_message(
            &self,
            session: &AgentSessionHandle,
            request: SendMessageRequest,
        ) -> Result<larkline_contract::ports::agent_driver::TurnHandle, AgentError> {
            Ok(larkline_contract::ports::agent_driver::TurnHandle {
                turn_id: request.turn_id,
                session_id: session.session_id.clone(),
                agent_session_id: session.agent_session_id.clone(),
            })
        }
        async fn cancel_turn(
            &self,
            _session: &AgentSessionHandle,
            _turn: &larkline_contract::ports::agent_driver::TurnHandle,
        ) -> Result<(), AgentError> {
            Ok(())
        }
        async fn set_config(
            &self,
            _session: &AgentSessionHandle,
            _request: SetConfigRequest,
        ) -> Result<ConfigSnapshot, AgentError> {
            Ok(ConfigSnapshot {
                options: Vec::new(),
            })
        }
        async fn shutdown(&self) -> Result<(), AgentError> {
            Ok(())
        }
    }

    struct SilentDropAdapter(Arc<SilentDropDriver>);
    #[async_trait]
    impl TestAgentAdapter for SilentDropAdapter {
        fn kind(&self) -> ProviderId {
            ProviderId::new("claude")
        }
        async fn availability(&self) -> AgentAvailability {
            AgentAvailability::available(PathBuf::from("/bin/true"))
        }
        async fn capabilities(
            &self,
            _project: Option<&Path>,
            locale: larkline_i18n::Localizer,
        ) -> AgentCapabilities {
            AgentCapabilities::from_availability(
                ProviderId::new("claude"),
                &AgentAvailability::available(PathBuf::from("/bin/true")),
                locale,
            )
        }
        async fn list_sessions(
            &self,
            _cwd: &Path,
        ) -> Result<Vec<larkline_contract::ports::agent::AgentSessionSummary>, AgentError> {
            Ok(Vec::new())
        }
        fn runtime_snapshot(
            &self,
            _project: Option<&Path>,
            _session_id: Option<&str>,
        ) -> larkline_contract::ports::agent::AgentRuntimeSnapshot {
            larkline_contract::ports::agent::AgentRuntimeSnapshot::default()
        }
        fn driver(&self) -> Option<Arc<dyn AgentDriver>> {
            Some(self.0.clone())
        }
    }

    let root = tempfile::tempdir().unwrap();
    let mut profile = ProfileConfig::new(
        ProviderId::new("claude"),
        "cli_test_app",
        larkline_kernel::config::SecretInput::Plain("secret".into()),
        larkline_kernel::config::TenantBrand::Feishu,
    );
    profile.preferences = Some(Preferences {
        message_reply: Some(larkline_kernel::config::MessageReplyMode::Text),
        message_reply_migrated: Some(true),
        ..Default::default()
    });
    let bridge = TestBridge::new(root.path(), profile);
    bridge
        .agent_registry()
        .register(Arc::new(SilentDropAdapter(Arc::new(SilentDropDriver))));
    let message: InboundMessage = serde_json::from_value(json!({
        "message_id": "om_silent_drop",
        "chat_id": "oc_silent_drop",
        "chat_type": "p2p",
        "sender_id": "ou_user",
        "sender": { "open_id": "ou_user", "sender_type": "user" },
        "text": "hello",
    }))
    .unwrap();
    let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let interrupt = Arc::new(crate::execution::state::RunInterrupt::default());

    tokio::time::timeout(
        std::time::Duration::from_secs(3),
        bridge.core.clone().run_batch(
            vec![message],
            interrupt,
            bridge.core.scope_generation("oc_silent_drop"),
            1,
            "ou_user".into(),
            rx,
        ),
    )
    .await
    .expect("run_batch must terminate promptly via RunTick::Closed instead of hanging")
    .unwrap();

    assert_eq!(bridge.durable.turn_statuses(), vec![TurnStatus::Unknown]);
}

#[test]
fn card_click_message_generates_unique_ids_per_click_and_preserves_thread_id() {
    use larkline_contract::model::action::{
        CardActionContext, CardActionEvent, CardActionOperator, CardActionPayload,
    };

    let action = CardActionEvent {
        operator: CardActionOperator {
            tenant_key: None,
            user_id: Some("u_1".into()),
            open_id: Some("ou_user".into()),
            union_id: None,
        },
        action: CardActionPayload {
            value: serde_json::json!({}),
            form_value: None,
            raw: serde_json::json!({}),
        },
        card_context: Some(CardActionContext {
            url: None,
            preview_token: None,
            open_message_id: Some("om_card".into()),
            open_chat_id: Some("oc_chat".into()),
            raw: serde_json::json!({}),
        }),
        raw: serde_json::json!({}),
    };
    let first = crate::execution::render::card_click_message(
        &action,
        "oc_chat",
        Some("omt_thread_1".into()),
        "ou_user",
        Some("nonce-1"),
        "click 1".into(),
    );
    let second = crate::execution::render::card_click_message(
        &action,
        "oc_chat",
        Some("omt_thread_1".into()),
        "ou_user",
        Some("nonce-2"),
        "click 2".into(),
    );
    assert_ne!(
        first.message_id, second.message_id,
        "distinct card clicks on the same card must produce unique message_ids"
    );
    assert_eq!(first.thread_id.as_deref(), Some("omt_thread_1"));
    assert_eq!(second.thread_id.as_deref(), Some("omt_thread_1"));
    assert_eq!(first.parent_id.as_deref(), Some("om_card"));
}

#[tokio::test]
async fn run_headless_returns_error_on_turn_failed() {
    let root = tempfile::tempdir().unwrap();
    let profile = ProfileConfig::new(
        ProviderId::new("claude"),
        "cli_test_app",
        larkline_kernel::config::SecretInput::Plain("secret".into()),
        larkline_kernel::config::TenantBrand::Feishu,
    );
    let bridge = TestBridge::new(root.path(), profile);
    let driver = Arc::new(EchoDriver::crashing(AgentError::protocol(
        "provider crashed",
    )));
    bridge
        .agent_registry()
        .register(Arc::new(EchoAdapter(driver)));

    let err = bridge
        .core
        .run_headless(larkline_contract::ports::agent::HeadlessAgentRequest {
            profile_id: larkline_kernel::domain::ids::ProfileId::new("default"),
            scope: "meeting:m1".into(),
            idempotency_key: "headless-fail-1".into(),
            kind: ProviderId::new("claude"),
            cwd: root.path().to_path_buf(),
            prompt: "boom".into(),
            native_session_id: None,
            model: None,
            effort: None,
            permissions: Default::default(),
            images: Vec::new(),
            display_locale: Default::default(),
        })
        .await
        .expect_err("TurnFailed in run_headless must return Err, not Ok");
    assert!(
        err.to_string().contains("provider crashed"),
        "unexpected error: {err}"
    );
}
