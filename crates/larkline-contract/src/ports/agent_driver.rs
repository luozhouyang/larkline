//! Provider-neutral Agent Driver Port.
//!
//! Core orchestrators depend on this trait only. Concrete drivers live in
//! `larkline-agent`; ACP and native protocol types never cross this boundary.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use larkline_i18n::DisplayLocale;
use larkline_kernel::domain::interaction::PermissionRequest;
use larkline_kernel::domain::{
    AgentCapabilities, AgentError, AgentEventEnvelope, AgentSessionRecordId, AgentTransport,
    ContentBlock, ConversationScopeId, PermissionDecision, ProfileId, ProviderDescriptor,
    ProviderId, QuestionResponse, RunPermissions, SessionId, TurnId, WorkspaceId,
};

/// Sink injected into a driver session. Implementations must apply
/// backpressure rather than silently dropping critical events.
#[async_trait]
pub trait AgentEventSink: Send + Sync {
    async fn publish(&self, event: AgentEventEnvelope) -> Result<(), AgentError>;
}

/// Identity and workspace context for one logical Larkline Session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriverContext {
    pub profile_id: ProfileId,
    pub conversation_id: ConversationScopeId,
    pub session_id: SessionId,
    pub workspace_id: WorkspaceId,
    pub cwd: PathBuf,
    /// Effective display language for Larkline-authored notices and errors
    /// emitted by the driver.
    #[serde(default)]
    pub display_locale: DisplayLocale,
}

#[derive(Clone)]
pub struct StartSessionRequest {
    pub context: DriverContext,
    /// Agent-session record the caller has reserved (or will register in its
    /// ownership map before consuming events). Drivers must use this exact id
    /// and must never overwrite another registered session record.
    pub agent_session_id: AgentSessionRecordId,
    pub cwd: PathBuf,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub permissions: RunPermissions,
    pub event_sink: Arc<dyn AgentEventSink>,
}

impl std::fmt::Debug for StartSessionRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StartSessionRequest")
            .field("context", &self.context)
            .field("agent_session_id", &self.agent_session_id)
            .field("cwd", &self.cwd)
            .field("model", &self.model)
            .field("effort", &self.effort)
            .finish_non_exhaustive()
    }
}

#[derive(Clone)]
pub struct ResumeSessionRequest {
    pub context: DriverContext,
    pub agent_session_id: AgentSessionRecordId,
    pub native_session_id: String,
    pub cwd: PathBuf,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub permissions: RunPermissions,
    pub event_sink: Arc<dyn AgentEventSink>,
}

impl std::fmt::Debug for ResumeSessionRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResumeSessionRequest")
            .field("context", &self.context)
            .field("agent_session_id", &self.agent_session_id)
            .field("native_session_id", &self.native_session_id)
            .field("cwd", &self.cwd)
            .finish_non_exhaustive()
    }
}

#[derive(Clone)]
pub struct SendMessageRequest {
    pub turn_id: TurnId,
    pub message_id: Option<String>,
    pub idempotency_key: String,
    pub content: Vec<ContentBlock>,
}

impl std::fmt::Debug for SendMessageRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SendMessageRequest")
            .field("turn_id", &self.turn_id)
            .field("idempotency_key", &self.idempotency_key)
            .field("content_blocks", &self.content.len())
            .finish()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetConfigRequest {
    pub model: Option<Option<String>>,
    pub effort: Option<Option<String>>,
    pub options: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigSnapshot {
    pub options: Vec<larkline_kernel::domain::agent_event::ConfigOption>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSessionHandle {
    pub session_id: SessionId,
    pub agent_session_id: AgentSessionRecordId,
    pub provider_id: ProviderId,
    pub transport: AgentTransport,
    pub native_session_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnHandle {
    pub turn_id: TurnId,
    pub session_id: SessionId,
    pub agent_session_id: AgentSessionRecordId,
}

#[async_trait]
pub trait AgentDriver: Send + Sync {
    async fn describe(&self) -> Result<ProviderDescriptor, AgentError>;

    async fn capabilities(&self, context: &DriverContext) -> Result<AgentCapabilities, AgentError>;

    async fn start_session(
        &self,
        request: StartSessionRequest,
    ) -> Result<AgentSessionHandle, AgentError>;

    async fn resume_session(
        &self,
        request: ResumeSessionRequest,
    ) -> Result<AgentSessionHandle, AgentError>;

    /// End one logical session and release its provider resources.
    ///
    /// Drivers must be idempotent for unknown/already-ended sessions and
    /// should emit [`larkline_kernel::domain::AgentEvent::SessionEnded`] when
    /// they still hold an event sink. The default is a no-op for test drivers.
    async fn end_session(&self, session: &AgentSessionHandle) -> Result<(), AgentError> {
        let _ = session;
        Ok(())
    }

    async fn send_message(
        &self,
        session: &AgentSessionHandle,
        request: SendMessageRequest,
    ) -> Result<TurnHandle, AgentError>;

    async fn cancel_turn(
        &self,
        session: &AgentSessionHandle,
        turn: &TurnHandle,
    ) -> Result<(), AgentError>;

    async fn respond_permission(
        &self,
        session: &AgentSessionHandle,
        request_id: &str,
        decision: PermissionDecision,
        provider_option_id: Option<String>,
    ) -> Result<(), AgentError> {
        let _ = (session, request_id, decision, provider_option_id);
        Err(AgentError::unsupported(
            "driver does not support permission responses",
        ))
    }

    async fn respond_question(
        &self,
        session: &AgentSessionHandle,
        response: QuestionResponse,
    ) -> Result<(), AgentError> {
        let _ = (session, response);
        Err(AgentError::unsupported(
            "driver does not support user question responses",
        ))
    }

    /// Decline or cancel a pending permission/question interaction without a
    /// user answer. Drivers with a protocol-native decline should override;
    /// the default sends an empty question response so headless callers do not
    /// hang waiting for an answer that will never arrive.
    async fn decline_interaction(
        &self,
        session: &AgentSessionHandle,
        request_id: &str,
    ) -> Result<(), AgentError> {
        self.respond_question(
            session,
            QuestionResponse {
                id: larkline_kernel::domain::InteractionId::new(request_id),
                answers: Vec::new(),
            },
        )
        .await
    }

    async fn respond_permission_request(
        &self,
        session: &AgentSessionHandle,
        request: &PermissionRequest,
        decision: PermissionDecision,
    ) -> Result<(), AgentError> {
        let option_id = decision.default_option_id(&request.options);
        self.respond_permission(session, request.id.as_str(), decision, option_id)
            .await
    }

    async fn set_config(
        &self,
        session: &AgentSessionHandle,
        request: SetConfigRequest,
    ) -> Result<ConfigSnapshot, AgentError>;

    /// Current native provider session id, which may become known only
    /// after the first provider metadata event (for example Oh My Pi).
    fn session_native_id(&self, session: &AgentSessionHandle) -> Option<String> {
        session.native_session_id.clone()
    }

    async fn shutdown(&self) -> Result<(), AgentError>;
}
