//! Unified runtime entities, state machines and runtime identity.

use std::path::PathBuf;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::domain::agent_event::{ContentBlock, MessageRole};
use crate::domain::capabilities::AgentCapabilities;
use crate::domain::error::AgentError;
use crate::domain::ids::{
    AgentSessionRecordId, ConversationScopeId, ProfileId, ProviderId, RuntimeId, SessionId, TurnId,
    WorkspaceId,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentTransport {
    AcpStdio,
    NativeStdio,
    NativeJsonRpc,
    NativeHttp,
}

impl AgentTransport {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AcpStdio => "acp_stdio",
            Self::NativeStdio => "native_stdio",
            Self::NativeJsonRpc => "native_json_rpc",
            Self::NativeHttp => "native_http",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "acp" | "acp_stdio" | "acp-stdio" => Some(Self::AcpStdio),
            "native" | "native_stdio" | "native-stdio" => Some(Self::NativeStdio),
            "native_json_rpc" | "native-json-rpc" | "app_server" => Some(Self::NativeJsonRpc),
            "native_http" | "native-http" => Some(Self::NativeHttp),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderDescriptor {
    pub id: ProviderId,
    pub display_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub transport: AgentTransport,
    pub binary: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderSnapshot {
    pub descriptor: ProviderDescriptor,
    pub capabilities: AgentCapabilities,
}

impl RuntimeKey {
    pub fn new(
        profile_id: impl Into<ProfileId>,
        provider_id: impl Into<ProviderId>,
        workspace_id: impl Into<WorkspaceId>,
        launch_fingerprint: impl Into<String>,
    ) -> Self {
        Self {
            profile_id: profile_id.into(),
            provider_id: provider_id.into(),
            workspace_id: workspace_id.into(),
            launch_fingerprint: launch_fingerprint.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Workspace {
    pub id: WorkspaceId,
    pub profile_id: ProfileId,
    pub name: String,
    pub canonical_path: PathBuf,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Conversation {
    pub id: ConversationScopeId,
    pub profile_id: ProfileId,
    pub chat_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_user_id: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    Active,
    Idle,
    Closed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    pub id: SessionId,
    pub conversation_id: ConversationScopeId,
    pub workspace_id: WorkspaceId,
    pub active_provider: ProviderId,
    pub status: SessionStatus,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Resumability {
    Unknown,
    Resumable,
    NotResumable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentSessionStatus {
    Starting,
    Active,
    Idle,
    Closed,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentSession {
    pub id: AgentSessionRecordId,
    pub session_id: SessionId,
    pub provider_id: ProviderId,
    pub transport: AgentTransport,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_id: Option<RuntimeId>,
    pub cwd_at_creation: PathBuf,
    pub resumability: Resumability,
    pub status: AgentSessionStatus,
    #[serde(default)]
    pub metadata: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnStatus {
    Created,
    Queued,
    Starting,
    Running,
    WaitingForPermission,
    WaitingForUserInput,
    Cancelling,
    Completed,
    Failed,
    Cancelled,
    Interrupted,
    Unknown,
}

impl TurnStatus {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Failed | Self::Cancelled | Self::Interrupted | Self::Unknown
        )
    }

    pub fn is_active(self) -> bool {
        matches!(
            self,
            Self::Created
                | Self::Queued
                | Self::Starting
                | Self::Running
                | Self::WaitingForPermission
                | Self::WaitingForUserInput
                | Self::Cancelling
        )
    }

    /// Whether a state transition is legal according to the plan's state
    /// machine. Terminal states never transition back to active states.
    pub fn can_transition_to(self, next: Self) -> bool {
        use TurnStatus::*;
        if self == next {
            return true;
        }
        match self {
            Created => matches!(next, Queued | Failed | Cancelled),
            Queued => matches!(next, Starting | Failed | Cancelled),
            Starting => matches!(next, Running | Failed | Cancelled | Unknown),
            Running => matches!(
                next,
                WaitingForPermission
                    | WaitingForUserInput
                    | Cancelling
                    | Completed
                    | Failed
                    | Interrupted
                    | Unknown
            ),
            WaitingForPermission => matches!(next, Running | Cancelling | Failed | Unknown),
            WaitingForUserInput => matches!(next, Running | Cancelling | Failed | Unknown),
            Cancelling => matches!(next, Cancelled | Failed | Interrupted | Unknown),
            Completed | Failed | Cancelled | Interrupted | Unknown => false,
        }
    }

    pub fn transition_to(self, next: Self) -> Result<Self, AgentError> {
        if self.can_transition_to(next) {
            Ok(next)
        } else {
            Err(AgentError::with_kind(
                crate::domain::error::AgentErrorKind::InvalidState,
                format!("illegal turn transition {self:?} -> {next:?}"),
            ))
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Turn {
    pub id: TurnId,
    pub session_id: SessionId,
    pub agent_session_id: AgentSessionRecordId,
    pub sequence: u64,
    pub status: TurnStatus,
    pub idempotency_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<AgentError>,
}

impl Turn {
    pub fn mark_started(&mut self, now: DateTime<Utc>) -> Result<(), AgentError> {
        let next = self.status.transition_to(TurnStatus::Running)?;
        self.status = next;
        self.started_at.get_or_insert(now);
        Ok(())
    }

    pub fn transition(
        &mut self,
        next: TurnStatus,
        now: DateTime<Utc>,
        error: Option<AgentError>,
    ) -> Result<(), AgentError> {
        let next = self.status.transition_to(next)?;
        self.status = next;
        if next == TurnStatus::Running {
            self.started_at.get_or_insert(now);
        }
        if next.is_terminal() {
            self.completed_at = Some(now);
            self.error = error.or_else(|| {
                if next == TurnStatus::Failed {
                    Some(AgentError::new("turn failed"))
                } else {
                    None
                }
            });
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageSource {
    Feishu,
    Comment,
    Meeting,
    Agent,
    System,
    Internal,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub id: crate::domain::ids::MessageId,
    pub session_id: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<TurnId>,
    pub role: MessageRole,
    pub content: Vec<ContentBlock>,
    pub source: MessageSource,
    pub created_at: DateTime<Utc>,
}

/// Identity of a reusable provider process. A process must never be shared
/// across different profiles, workspaces or launch configurations.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RuntimeKey {
    pub profile_id: ProfileId,
    pub provider_id: ProviderId,
    pub workspace_id: WorkspaceId,
    pub launch_fingerprint: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeHealth {
    pub runtime_id: RuntimeId,
    pub key: RuntimeKey,
    pub process_alive: bool,
    pub active_sessions: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}
