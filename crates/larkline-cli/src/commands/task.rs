//! `larkline task` — plan and execute subagent tasks through the unified
//! driver runtime, optionally in isolated Git worktrees.

use std::collections::BTreeMap;
use std::sync::Arc;

use anyhow::Context as _;
use larkline_agent::DriverAgentRuntime;
use larkline_contract::ports::task::{AgentTaskStatus, TaskPlanRequest};
use larkline_contract::ports::workspace::WorktreeManager;
use larkline_core::agent_runtime::AgentRuntimeManager;
use larkline_core::agent_runtime::ManagedAgentRuntime;
use larkline_core::execution::task::{DriverTaskExecutor, PlanExecutor, SequentialTaskPlanner};
use larkline_kernel::domain::ids::{ProfileId, SessionId};

use crate::cli::{Cli, TaskArgs};
use crate::context::AppContext;
use crate::runtime::worktree::GitWorktreeManager;

pub async fn execute(cli: &Cli, args: &TaskArgs) -> anyhow::Result<()> {
    let ctx = AppContext::load(cli)?;
    let mut profile = ctx.require_profile()?.clone();
    let display_locale = profile.display_locale();
    let agent =
        crate::commands::run::apply_run_agent_override(&mut profile, args.agent.as_deref())?;
    let workspace = args
        .cwd
        .clone()
        .or_else(|| larkline_contract::model::settings::profile_default_workspace(&profile))
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    std::fs::create_dir_all(&workspace)
        .with_context(|| format!("create workspace {}", workspace.display()))?;
    let workspace = std::fs::canonicalize(&workspace)
        .with_context(|| format!("canonicalize workspace {}", workspace.display()))?;

    let permissions = larkline_kernel::domain::RunPermissions::from_profile(&profile);
    let runtime = Arc::new(ManagedAgentRuntime::new(
        Arc::new(DriverAgentRuntime::with_default_registry(
            profile,
            BTreeMap::new(),
        )),
        AgentRuntimeManager::new(),
    ));
    let worktrees: Arc<dyn WorktreeManager> = Arc::new(GitWorktreeManager::new());
    let runner = Arc::new(DriverTaskExecutor::new(
        runtime,
        worktrees,
        ProfileId::new(ctx.profile_name()),
    ));
    let planner = Arc::new(SequentialTaskPlanner {
        max_tasks: args.max_tasks,
    });
    let executor = PlanExecutor::new(planner, runner);
    let request = TaskPlanRequest {
        parent_session_id: SessionId::new(format!("cli:{}", ctx.profile_name())),
        parent_turn_id: None,
        provider_id: agent,
        workspace,
        goal: args.prompt.clone(),
        worktree_isolated: args.worktree,
        max_tasks: args.max_tasks,
        display_locale,
        permissions,
    };
    let states = executor.execute(&request).await?;
    let mut failed = false;
    for state in &states {
        failed |= matches!(
            state.status,
            AgentTaskStatus::Failed | AgentTaskStatus::Cancelled
        );
        println!(
            "task={} provider={} status={:?} workspace={}",
            state.id,
            state.provider_id,
            state.status,
            state.workspace.display()
        );
        if let Some(summary) = state.result_summary.as_deref() {
            println!("{summary}");
        }
        if let Some(error) = state.error.as_deref() {
            eprintln!("error: {error}");
        }
    }
    if failed {
        anyhow::bail!("one or more subagent tasks did not complete");
    }
    Ok(())
}
