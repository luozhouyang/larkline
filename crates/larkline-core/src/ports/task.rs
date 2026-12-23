//! Agent Task / Subagent extension points.
//!
//! This defines a stable boundary for future multi-agent orchestration without
//! embedding a planner or execution policy into the current runtime.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use larkline_kernel::domain::{AgentSessionRecordId, ProviderId, SessionId, TurnId};

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TaskId(pub String);

impl std::fmt::Display for TaskId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentTaskStatus {
    Queued,
    Running,
    WaitingForInput,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentTaskSpec {
    pub parent_session_id: SessionId,
    pub parent_turn_id: Option<TurnId>,
    pub provider_id: ProviderId,
    pub prompt: String,
    pub workspace: std::path::PathBuf,
    #[serde(default)]
    pub worktree_isolated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentTaskState {
    pub id: TaskId,
    pub parent_session_id: SessionId,
    pub agent_session_id: Option<AgentSessionRecordId>,
    pub status: AgentTaskStatus,
    #[serde(default)]
    pub result_summary: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AgentTaskError {
    #[error("task {0} not found")]
    NotFound(TaskId),
    #[error("task operation unsupported: {0}")]
    Unsupported(String),
}

#[async_trait]
pub trait AgentTaskRunner: Send + Sync {
    async fn submit(&self, spec: AgentTaskSpec) -> Result<AgentTaskState, AgentTaskError>;
    async fn status(&self, id: &TaskId) -> Result<AgentTaskState, AgentTaskError>;
    async fn cancel(&self, id: &TaskId) -> Result<AgentTaskState, AgentTaskError>;
}
