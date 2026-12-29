//! Agent Task / Subagent planning and execution extension points.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use larkline_i18n::DisplayLocale;

use larkline_kernel::domain::{AgentSessionRecordId, ProviderId, SessionId, TurnId};

use crate::model::chat_task::ChatTaskGroup;
use crate::ports::repositories::RepositoryError;

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TaskId(pub String);

impl std::fmt::Display for TaskId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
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

impl AgentTaskStatus {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
}

/// Planner input for decomposing one user goal into subagent tasks.
#[derive(Debug, Clone)]
pub struct TaskPlanRequest {
    pub parent_session_id: SessionId,
    pub parent_turn_id: Option<TurnId>,
    pub provider_id: ProviderId,
    pub workspace: PathBuf,
    pub goal: String,
    /// Run each task in its own Git worktree created by `WorktreeManager`.
    pub worktree_isolated: bool,
    pub max_tasks: usize,
    pub display_locale: DisplayLocale,
    /// Run permissions enforced by the task executor.
    pub permissions: larkline_kernel::domain::RunPermissions,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentTaskSpec {
    pub parent_session_id: SessionId,
    pub parent_turn_id: Option<TurnId>,
    pub provider_id: ProviderId,
    pub prompt: String,
    pub workspace: PathBuf,
    #[serde(default)]
    pub worktree_isolated: bool,
    #[serde(default)]
    pub display_locale: DisplayLocale,
    #[serde(default)]
    pub permissions: larkline_kernel::domain::RunPermissions,
}

impl AgentTaskSpec {
    pub fn from_plan(request: &TaskPlanRequest, prompt: String) -> Self {
        Self {
            parent_session_id: request.parent_session_id.clone(),
            parent_turn_id: request.parent_turn_id.clone(),
            provider_id: request.provider_id,
            prompt,
            workspace: request.workspace.clone(),
            worktree_isolated: request.worktree_isolated,
            display_locale: request.display_locale,
            permissions: request.permissions,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentTaskState {
    pub id: TaskId,
    pub parent_session_id: SessionId,
    pub agent_session_id: Option<AgentSessionRecordId>,
    pub provider_id: ProviderId,
    pub workspace: PathBuf,
    pub status: AgentTaskStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AgentTaskError {
    #[error("task {0} not found")]
    NotFound(TaskId),
    #[error("task operation unsupported: {0}")]
    Unsupported(String),
    #[error("task failed: {0}")]
    Failed(String),
}

#[async_trait]
pub trait AgentTaskRunner: Send + Sync {
    async fn submit(&self, spec: AgentTaskSpec) -> Result<AgentTaskState, AgentTaskError>;
    async fn status(&self, id: &TaskId) -> Result<AgentTaskState, AgentTaskError>;
    async fn wait(&self, id: &TaskId) -> Result<AgentTaskState, AgentTaskError>;
    async fn cancel(&self, id: &TaskId) -> Result<AgentTaskState, AgentTaskError>;
}

/// Decomposes a goal into bounded subagent tasks.
pub trait TaskPlanner: Send + Sync {
    fn plan(&self, request: &TaskPlanRequest) -> Result<Vec<AgentTaskSpec>, AgentTaskError>;
}

/// Convenience bound for storing a planner in an orchestrator.
pub type SharedTaskPlanner = Arc<dyn TaskPlanner>;

/// Persistence for chat-created task groups and their subagent states.
///
/// Synchronous because adapters are local SQLite/JSON stores and `/task`
/// command handlers persist small snapshots before/after spawning work.
pub trait ChatTaskRepository: Send + Sync {
    fn save_group(&self, group: &ChatTaskGroup) -> Result<(), RepositoryError>;
    fn load_groups(&self) -> Result<Vec<ChatTaskGroup>, RepositoryError>;
    fn save_states(&self, group_id: &str, states: &[AgentTaskState])
    -> Result<(), RepositoryError>;
    fn load_states(&self, group_id: &str) -> Result<Vec<AgentTaskState>, RepositoryError>;
}
