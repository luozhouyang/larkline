//! Background task groups started from in-chat commands.

use std::path::PathBuf;

use larkline_kernel::config::AgentKind;
use larkline_kernel::domain::ids::ProviderId;
use serde::{Deserialize, Serialize};

use crate::ports::task::{AgentTaskState, AgentTaskStatus, TaskId};

/// One `/task` request and the subagent task ids it spawned.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatTaskGroup {
    pub id: String,
    pub scope: String,
    pub chat_id: String,
    pub source_message_id: Option<String>,
    pub goal: String,
    pub agent: AgentKind,
    pub provider_id: ProviderId,
    pub cwd: PathBuf,
    pub worktree: bool,
    pub max_tasks: usize,
    pub task_ids: Vec<TaskId>,
    pub created_at: String,
    pub card_message_id: Option<String>,
    /// Owning profile name; `None` for legacy rows loaded without isolation.
    #[serde(default)]
    pub profile_name: Option<String>,
    /// Set when this group was retried and superseded by a new group.
    #[serde(default)]
    pub superseded_by: Option<String>,
}

impl ChatTaskGroup {
    pub fn summary_status(&self, states: &[AgentTaskState]) -> String {
        let mut running = 0usize;
        let mut completed = 0usize;
        let mut failed = 0usize;
        let mut cancelled = 0usize;
        for state in states {
            match state.status {
                AgentTaskStatus::Running | AgentTaskStatus::Queued => running += 1,
                AgentTaskStatus::Completed => completed += 1,
                AgentTaskStatus::Failed => failed += 1,
                AgentTaskStatus::Cancelled => cancelled += 1,
                AgentTaskStatus::WaitingForInput => running += 1,
            }
        }
        format!(
            "running={running} completed={completed} failed={failed} cancelled={cancelled} total={}",
            self.task_ids.len()
        )
    }
}
