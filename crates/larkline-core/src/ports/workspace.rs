//! Workspace isolation extension points (Git Worktree can be added without
//! changing Session/Turn orchestration contracts).

use std::path::PathBuf;

use async_trait::async_trait;

use crate::domain::workspace_policy::{WorktreeInfo, WorktreeSpec};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WorktreeError {
    #[error("git worktree isolation is not supported by this adapter")]
    Unsupported,
    #[error("worktree operation failed: {0}")]
    Failed(String),
}

#[async_trait]
pub trait WorktreeManager: Send + Sync {
    async fn create(&self, spec: &WorktreeSpec) -> Result<WorktreeInfo, WorktreeError>;
    async fn list(&self, repository: &std::path::Path) -> Result<Vec<WorktreeInfo>, WorktreeError>;
    async fn remove(&self, worktree: &std::path::Path) -> Result<(), WorktreeError>;
    async fn cleanup(&self, worktree: &std::path::Path) -> Result<PathBuf, WorktreeError> {
        self.remove(worktree).await?;
        Ok(worktree.to_path_buf())
    }
}
