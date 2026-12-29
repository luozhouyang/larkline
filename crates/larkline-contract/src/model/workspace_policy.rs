//! Worktree isolation DTOs shared by the workspace port and adapters.

use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeSpec {
    pub repository: PathBuf,
    pub worktree: PathBuf,
    pub branch: String,
    pub base_ref: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeInfo {
    pub path: PathBuf,
    pub branch: Option<String>,
    pub head: Option<String>,
}
