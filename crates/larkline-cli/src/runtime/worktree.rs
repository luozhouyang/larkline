//! Git worktree isolation adapter for subagent tasks.

use std::path::{Path, PathBuf};

use async_trait::async_trait;

use larkline_contract::model::workspace_policy::{WorktreeInfo, WorktreeSpec};
use larkline_contract::ports::workspace::{WorktreeError, WorktreeManager};

#[derive(Debug, Clone, Copy, Default)]
pub struct GitWorktreeManager;

impl GitWorktreeManager {
    pub fn new() -> Self {
        Self
    }

    async fn git(args: &[&str], cwd: Option<&Path>) -> Result<String, WorktreeError> {
        let mut command = tokio::process::Command::new("git");
        command.args(args).stdin(std::process::Stdio::null());
        if let Some(cwd) = cwd {
            command.current_dir(cwd);
        }
        let output = command
            .output()
            .await
            .map_err(|error| WorktreeError::Failed(format!("spawn git: {error}")))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let detail = larkline_agent::process::redact_for_log(stderr.trim(), 1024);
            return Err(WorktreeError::Failed(format!(
                "git {} failed ({}): {detail}",
                args.join(" "),
                output.status
            )));
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }
}

#[async_trait]
impl WorktreeManager for GitWorktreeManager {
    async fn create(&self, spec: &WorktreeSpec) -> Result<WorktreeInfo, WorktreeError> {
        if !spec.repository.join(".git").exists() {
            // Bare repositories have no `.git` entry; let git validate the path.
            let check = tokio::process::Command::new("git")
                .arg("-C")
                .arg(&spec.repository)
                .args(["rev-parse", "--git-dir"])
                .output()
                .await
                .map_err(|error| WorktreeError::Failed(format!("spawn git: {error}")))?;
            if !check.status.success() {
                return Err(WorktreeError::Failed(format!(
                    "{} is not a Git repository",
                    spec.repository.display()
                )));
            }
        }
        if let Some(parent) = spec.worktree.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(|error| {
                WorktreeError::Failed(format!("create worktree parent: {error}"))
            })?;
        }
        let repository = spec.repository.to_string_lossy().into_owned();
        let worktree = spec.worktree.to_string_lossy().into_owned();
        let branch = spec.branch.clone();
        let mut args = vec![
            "-C",
            repository.as_str(),
            "worktree",
            "add",
            "-b",
            branch.as_str(),
            worktree.as_str(),
        ];
        if let Some(base) = spec.base_ref.as_deref() {
            args.push(base);
        }
        Self::git(&args, None).await?;
        let head = Self::git(
            &["-C", worktree.as_str(), "rev-parse", "--short=12", "HEAD"],
            None,
        )
        .await
        .ok();
        Ok(WorktreeInfo {
            path: spec.worktree.clone(),
            branch: Some(spec.branch.clone()),
            head,
        })
    }

    async fn list(&self, repository: &Path) -> Result<Vec<WorktreeInfo>, WorktreeError> {
        let repo = repository.to_string_lossy().into_owned();
        let output = Self::git(&["-C", &repo, "worktree", "list", "--porcelain"], None).await?;
        let mut infos = Vec::new();
        let mut path: Option<PathBuf> = None;
        let mut head: Option<String> = None;
        let mut branch: Option<String> = None;
        for line in output.lines().chain(std::iter::once("")) {
            if let Some(rest) = line.strip_prefix("worktree ") {
                path = Some(PathBuf::from(rest));
            } else if let Some(rest) = line.strip_prefix("HEAD ") {
                head = Some(rest.chars().take(12).collect());
            } else if let Some(rest) = line.strip_prefix("branch ") {
                branch = Some(rest.strip_prefix("refs/heads/").unwrap_or(rest).to_string());
            } else if line.is_empty()
                && let Some(path) = path.take()
            {
                infos.push(WorktreeInfo {
                    path,
                    branch: branch.take(),
                    head: head.take(),
                });
            }
        }
        Ok(infos)
    }

    async fn remove(&self, worktree: &Path) -> Result<(), WorktreeError> {
        let path = worktree.to_string_lossy().into_owned();
        // Never run git from inside the worktree being removed: Windows holds
        // the current directory open and `git worktree remove` then fails
        // with Permission denied. Resolve the repository's common git dir from
        // the worktree first, then remove it from outside.
        let common = Self::git(
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
            Some(worktree),
        )
        .await?;
        Self::git(
            &["worktree", "remove", "--force", &path],
            Some(Path::new(&common)),
        )
        .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn same_path(left: &Path, right: &Path) -> bool {
        let normalize =
            |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        normalize(left) == normalize(right)
    }

    async fn git(dir: &Path, args: &[&str]) {
        let status = tokio::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .await
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    #[tokio::test]
    async fn creates_lists_and_removes_worktree_in_a_real_repo() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q"]).await;
        git(&repo, &["config", "user.email", "test@example.com"]).await;
        git(&repo, &["config", "user.name", "Test"]).await;
        std::fs::write(repo.join("README.md"), "hello\n").unwrap();
        git(&repo, &["add", "."]).await;
        git(&repo, &["commit", "-qm", "init"]).await;

        let manager = GitWorktreeManager;
        let worktree = dir.path().join("wt-a");
        let info = manager
            .create(&WorktreeSpec {
                repository: repo.clone(),
                worktree: worktree.clone(),
                branch: "larkline/test-a".into(),
                base_ref: None,
            })
            .await
            .unwrap();
        assert_eq!(info.path, worktree);
        assert!(worktree.join("README.md").exists());
        let listed = manager.list(&repo).await.unwrap();
        assert!(listed.iter().any(|item| same_path(&item.path, &worktree)));
        manager.remove(&worktree).await.unwrap();
        assert!(!worktree.exists());
        let listed = manager.list(&repo).await.unwrap();
        assert!(!listed.iter().any(|item| same_path(&item.path, &worktree)));
    }
}
