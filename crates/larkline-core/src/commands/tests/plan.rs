use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use serde_json::json;

use crate::commands::{CommandOutcome, handle};
use crate::config::{Access, ProfileConfig, ProviderId, SecretInput, TenantBrand};
use crate::test_support::{TestAgentAdapter, TestBridge};
use larkline_contract::ports::agent::{
    AgentRuntimeSnapshot, AgentSessionSummary, SessionOperation, SessionOperationOutcome,
};
use larkline_contract::ports::agent_driver::{
    AgentDriver, AgentEventSink, AgentSessionHandle, ConfigSnapshot, DriverContext,
    ResumeSessionRequest, SendMessageRequest, SetConfigRequest, StartSessionRequest, TurnHandle,
};
use larkline_kernel::domain::agent_event::{
    AgentEvent, AgentEventEnvelope, ContentBlock, UsageInfo,
};
use larkline_kernel::domain::message::InboundMessage;
use larkline_kernel::domain::permission::{AccessMode, ClaudePermissionMode, RunPermissions};
use larkline_kernel::domain::{
    AgentAvailability, AgentCapabilities, AgentError, EventId, SessionId,
};

struct PlanProbeDriver {
    sinks: Mutex<HashMap<SessionId, Arc<dyn AgentEventSink>>>,
    permissions: Mutex<Vec<RunPermissions>>,
    prompts: Mutex<Vec<String>>,
}

impl PlanProbeDriver {
    fn new() -> Self {
        Self {
            sinks: Mutex::new(HashMap::new()),
            permissions: Mutex::new(Vec::new()),
            prompts: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl AgentDriver for PlanProbeDriver {
    async fn describe(&self) -> Result<larkline_kernel::domain::ProviderDescriptor, AgentError> {
        Ok(larkline_kernel::domain::ProviderDescriptor {
            id: ProviderId::new(ProviderId::CLAUDE),
            display_name: "Claude Code".into(),
            version: Some("test".into()),
            transport: larkline_kernel::domain::AgentTransport::NativeStdio,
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
        self.permissions.lock().unwrap().push(request.permissions);
        self.sinks
            .lock()
            .unwrap()
            .insert(request.context.session_id.clone(), request.event_sink);
        Ok(AgentSessionHandle {
            session_id: request.context.session_id,
            agent_session_id: request.agent_session_id,
            provider_id: ProviderId::new(ProviderId::CLAUDE),
            transport: larkline_kernel::domain::AgentTransport::NativeStdio,
            native_session_id: Some("plan-native-1".into()),
        })
    }

    async fn resume_session(
        &self,
        _request: ResumeSessionRequest,
    ) -> Result<AgentSessionHandle, AgentError> {
        Err(AgentError::unsupported("resume not implemented by probe"))
    }

    async fn end_session(&self, session: &AgentSessionHandle) -> Result<(), AgentError> {
        self.sinks.lock().unwrap().remove(&session.session_id);
        Ok(())
    }

    async fn send_message(
        &self,
        session: &AgentSessionHandle,
        request: SendMessageRequest,
    ) -> Result<TurnHandle, AgentError> {
        let text = request
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text } => Some(text.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        self.prompts.lock().unwrap().push(text);
        let sink = self
            .sinks
            .lock()
            .unwrap()
            .get(&session.session_id)
            .cloned()
            .expect("session sink");
        for (index, event) in [
            AgentEvent::TurnStarted,
            AgentEvent::UsageUpdated {
                usage: UsageInfo {
                    input_tokens: Some(7),
                    output_tokens: Some(3),
                    cached_input_tokens: None,
                    reasoning_output_tokens: None,
                    cost_usd: None,
                },
            },
            AgentEvent::TextDelta {
                message_id: Some("m1".into()),
                text: "planned".into(),
            },
            AgentEvent::TurnCompleted,
        ]
        .into_iter()
        .enumerate()
        {
            sink.publish(AgentEventEnvelope {
                event_id: EventId::new(format!("plan-evt-{}", index + 1)),
                session_id: session.session_id.clone(),
                agent_session_id: session.agent_session_id.clone(),
                turn_id: Some(request.turn_id.clone()),
                provider_id: session.provider_id,
                sequence: (index + 1) as u64,
                occurred_at: Utc::now(),
                event,
                native: None,
            })
            .await?;
        }
        Ok(TurnHandle {
            turn_id: request.turn_id,
            session_id: session.session_id.clone(),
            agent_session_id: session.agent_session_id.clone(),
        })
    }

    async fn cancel_turn(
        &self,
        _session: &AgentSessionHandle,
        _turn: &TurnHandle,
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

struct PlanProbeAdapter(Arc<PlanProbeDriver>);

#[async_trait]
impl TestAgentAdapter for PlanProbeAdapter {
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

    async fn list_sessions(&self, _cwd: &Path) -> Result<Vec<AgentSessionSummary>, AgentError> {
        Ok(Vec::new())
    }

    fn runtime_snapshot(
        &self,
        _project: Option<&Path>,
        _session_id: Option<&str>,
    ) -> AgentRuntimeSnapshot {
        AgentRuntimeSnapshot::default()
    }

    async fn session_operation(
        &self,
        _cwd: &Path,
        _native_session_id: Option<&str>,
        _model: Option<&str>,
        _operation: SessionOperation,
    ) -> Result<SessionOperationOutcome, AgentError> {
        Err(AgentError::unsupported("not needed"))
    }

    fn driver(&self) -> Option<Arc<dyn AgentDriver>> {
        Some(self.0.clone())
    }
}

fn message(text: &str) -> InboundMessage {
    serde_json::from_value(json!({
        "message_id": if text == "hi" { "om_plan_agent" } else { "om_plan_cmd" },
        "chat_id": "oc_1",
        "chat_type": "p2p",
        "sender_id": "ou_admin",
        "sender": { "open_id": "ou_admin", "sender_type": "user" },
        "text": text,
    }))
    .unwrap()
}

async fn dispatch(bridge: &Arc<TestBridge>, text: &str) -> CommandOutcome {
    let command = text.split_whitespace().next().unwrap();
    let args = text.get(command.len()..).unwrap_or_default().trim();
    handle(&bridge.core, &message(text), command, args)
        .await
        .expect("owned command")
}

#[tokio::test]
async fn plan_mode_applies_read_only_permissions_and_plan_prefix_to_next_run() {
    let root = tempfile::tempdir().unwrap();
    let mut profile = ProfileConfig::new(
        ProviderId::new("claude"),
        "cli_test",
        SecretInput::Plain("secret".into()),
        TenantBrand::Feishu,
    );
    profile.access = Some(Access {
        admins: vec!["ou_admin".into()],
        ..Access::default()
    });
    let bridge = TestBridge::new(root.path(), profile);
    let driver = Arc::new(PlanProbeDriver::new());
    bridge
        .agent
        .register(Arc::new(PlanProbeAdapter(driver.clone())));

    let on = dispatch(&bridge, "/plan on").await;
    assert!(on.reply.contains("Plan mode"), "{}", on.reply);

    bridge.core.handle_message(message("hi")).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    loop {
        if !driver.prompts.lock().unwrap().is_empty()
            && !driver.permissions.lock().unwrap().is_empty()
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "plan-mode run did not start"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let prompt = driver.prompts.lock().unwrap().first().cloned().unwrap();
    assert!(prompt.contains("Plan mode is enabled"), "{prompt}");
    let permissions = driver.permissions.lock().unwrap().first().copied().unwrap();
    assert_eq!(permissions.default_access, AccessMode::ReadOnly);
    assert_eq!(permissions.max_access, AccessMode::ReadOnly);
    assert_eq!(
        permissions.claude_permission_mode,
        Some(ClaudePermissionMode::Plan)
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    loop {
        if bridge.core.scope_usage("oc_1").is_some() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "usage was not recorded"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let usage = bridge.core.scope_usage("oc_1").unwrap();
    assert_eq!(usage.input_tokens, Some(7));
    assert_eq!(usage.output_tokens, Some(3));
}
