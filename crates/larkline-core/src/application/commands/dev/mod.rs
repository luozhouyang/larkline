//! Coding-workflow commands: `/task`, `/diff`, `/test`, `/build`, `/lint`,
//! `/project`, `/pr` and `/ci`.
//!
//! These are control-plane commands. They are intercepted by the bridge before
//! the message queue, so neither the command text nor the local command output
//! is ever added to an agent conversation. Only `/task <goal>` starts agent
//! work, through the explicit subagent task API.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use tokio::io::AsyncReadExt;
use tokio::process::Command as TokioCommand;

use super::*;
use crate::application::task::SequentialTaskPlanner;
use larkline_contract::model::ChatTaskGroup;
use larkline_contract::ports::task::{
    AgentTaskRunner, AgentTaskState, AgentTaskStatus, TaskPlanRequest, TaskPlanner,
};
use larkline_contract::presentation::cards::{PanelCardButton, PanelCardInput};
use larkline_kernel::domain::ids::{ProviderId, SessionId};

const COMMAND_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const OUTPUT_LIMIT: usize = 6000;
const DIFF_LIMIT: usize = 5000;

mod git;
mod review;
mod task;
mod tools;

pub(crate) use git::project_status_lines;
pub(crate) use task::handle_card_action;

fn truncate_output(value: &str, limit: usize) -> (String, bool) {
    let mut chars = value.chars();
    let collected: String = chars.by_ref().take(limit).collect();
    (collected, chars.next().is_some())
}

pub(super) async fn handle(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    command: &str,
    args: &str,
) -> Option<CommandOutcome> {
    let outcome = match command {
        "/task" => task::handle_task(bridge, message, args).await,
        "/review" => review::handle_review(bridge, message, args).await,
        "/diff" => git::handle_diff(bridge, message).await,
        "/project" => git::handle_project(bridge, message).await,
        "/test" => tools::handle_tool_command(bridge, message, "test").await,
        "/build" => tools::handle_tool_command(bridge, message, "build").await,
        "/lint" => tools::handle_tool_command(bridge, message, "lint").await,
        "/pr" => git::handle_pr(bridge, message, args).await,
        "/ci" => git::handle_ci(bridge, message).await,
        _ => return None,
    };
    Some(outcome)
}

#[cfg(test)]
mod tests {
    use super::task::{TaskCommand, parse_task_command};
    use super::tools::detect_tool_command;
    use super::*;

    #[test]
    fn parses_task_subcommands_and_flags() {
        assert!(matches!(parse_task_command(""), TaskCommand::List));
        assert!(matches!(parse_task_command("list"), TaskCommand::List));
        assert!(matches!(
            parse_task_command("show task-abc"),
            TaskCommand::Show(id) if id == "task-abc"
        ));
        match parse_task_command("--worktree --max-tasks 3 --agent codex fix bug") {
            TaskCommand::Run {
                goal,
                worktree,
                max_tasks,
                agent,
                ..
            } => {
                assert_eq!(goal, "fix bug");
                assert!(worktree);
                assert_eq!(max_tasks, 3);
                assert_eq!(agent.as_deref(), Some("codex"));
            }
            other => panic!("unexpected parse: {other:?}"),
        }
        assert!(matches!(
            parse_task_command("--max-tasks nope x"),
            TaskCommand::Usage
        ));
    }

    #[test]
    fn truncates_command_output_without_slicing_utf8() {
        let (text, truncated) = truncate_output("你好世界", 2);
        assert_eq!(text, "你好");
        assert!(truncated);
    }

    #[tokio::test]
    async fn detects_project_tool_commands() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
        assert_eq!(
            detect_tool_command("test", dir.path()).await,
            Some(("cargo".to_string(), vec!["test".to_string()]))
        );
        assert_eq!(
            detect_tool_command("build", dir.path()).await,
            Some(("cargo".to_string(), vec!["build".to_string()]))
        );
        let other = tempfile::tempdir().unwrap();
        assert!(detect_tool_command("lint", other.path()).await.is_none());
    }
}
