//! End-to-end managed runtime lifecycle coverage: real fake provider process,
//! shared AgentRuntimeManager, sequential tasks and concurrent limits.

#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use larkline_agent::DriverAgentRuntime;
use larkline_cli::runtime::worktree::GitWorktreeManager;
use larkline_contract::ports::agent::AgentRuntime;
use larkline_contract::ports::agent_driver::{AgentEventSink, DriverContext, StartSessionRequest};
use larkline_contract::ports::task::{
    AgentTaskRunner, AgentTaskSpec, AgentTaskStatus, TaskPlanRequest, TaskPlanner,
};
use larkline_contract::ports::workspace::WorktreeManager;
use larkline_core::agent_runtime::ManagedAgentRuntime;
use larkline_core::agent_runtime::{AgentRuntimeManager, RuntimeLimits};
use larkline_core::execution::task::{DriverTaskExecutor, PlanExecutor};
use larkline_kernel::config::{AgentsConfig, ProfileConfig, ProviderId};
use larkline_kernel::domain::RunPermissions;
use larkline_kernel::domain::ids::{
    AgentSessionRecordId, ConversationScopeId, ProfileId, SessionId, WorkspaceId,
};

fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, body).expect("write fake provider script");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

async fn wait_state(
    executor: &DriverTaskExecutor,
    id: &larkline_contract::ports::task::TaskId,
) -> larkline_contract::ports::task::AgentTaskState {
    executor.wait(id).await.expect("task wait")
}

#[tokio::test]
async fn managed_task_runtime_recovers_crash_and_enforces_session_limit() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    let binary = write_script(
        dir.path(),
        "fake-claude-lifecycle",
        r#"#!/bin/sh
input=$(cat)
case "$input" in
  *CRASH*) exit 7 ;;
esac
printf '%s\n' '{"type":"system","subtype":"init","session_id":"native-lifecycle"}'
printf '%s\n' '{"type":"assistant","message":{"id":"m1","content":[{"type":"text","text":"handled"}]}}'
printf '%s\n' '{"type":"result","subtype":"success","is_error":false}'
"#,
    );
    let profile = ProfileConfig {
        agents: Some(AgentsConfig {
            enabled: Some(vec![ProviderId::new("claude")]),
            ..AgentsConfig::default()
        }),
        ..ProfileConfig::default()
    };
    let manager = AgentRuntimeManager::new();
    let runtime = Arc::new(ManagedAgentRuntime::with_limits(
        Arc::new(
            DriverAgentRuntime::with_default_registry(
                profile,
                BTreeMap::from([(ProviderId::new("claude"), binary)]),
            )
            .with_profile_id("lifecycle"),
        ),
        manager.clone(),
        RuntimeLimits::new(1, 1),
    ));
    let worktrees: Arc<dyn WorktreeManager> = Arc::new(GitWorktreeManager::new());
    let executor = DriverTaskExecutor::new(runtime.clone(), worktrees, ProfileId::new("lifecycle"));
    let spec = |prompt: &str| AgentTaskSpec {
        parent_session_id: SessionId::new("parent"),
        parent_turn_id: None,
        provider_id: ProviderId::new("claude"),
        prompt: prompt.to_string(),
        workspace: workspace.clone(),
        worktree_isolated: false,
        display_locale: Default::default(),
        permissions: Default::default(),
    };

    // First real child process crashes: manager marks the runtime dead and
    // parks the interrupted turn Unknown.
    let crash = executor.submit(spec("CRASH now")).await.unwrap();
    let crash = wait_state(&executor, &crash.id).await;
    assert_eq!(crash.status, AgentTaskStatus::Failed, "{crash:?}");
    assert_eq!(manager.unknown_turns().len(), 1);
    assert!(
        manager.runtime_infos().iter().all(|info| !info.alive),
        "crashed runtime must be marked dead"
    );

    // Next task rebuilds a fresh runtime in the same process and releases
    // its session once the task finishes (max_sessions = 1).
    let recovered = executor.submit(spec("RECOVER now")).await.unwrap();
    let recovered = wait_state(&executor, &recovered.id).await;
    assert_eq!(
        recovered.status,
        AgentTaskStatus::Completed,
        "{recovered:?}"
    );
    assert_eq!(recovered.result_summary.as_deref(), Some("handled"));
    let infos = manager.runtime_infos();
    assert_eq!(infos.len(), 2, "crash runtime + replacement runtime");
    let live = infos.iter().find(|info| info.alive).expect("live runtime");
    assert_eq!(manager.active_session_count(&live.runtime_id), 0);

    // The reused runtime has max_sessions = 1; a second live session is
    // rejected before it can reach the provider process.
    let driver = runtime
        .driver(ProviderId::new("claude"), Some(&workspace))
        .await
        .expect("reused managed driver");
    let sink: Arc<dyn AgentEventSink> = Arc::new(larkline_agent::RecordingEventSink::default());
    let start_request = |suffix: &str| StartSessionRequest {
        context: DriverContext {
            profile_id: ProfileId::new("lifecycle"),
            conversation_id: ConversationScopeId::new("conversation"),
            session_id: SessionId::new(format!("limit-{suffix}")),
            workspace_id: WorkspaceId::new(workspace.display().to_string()),
            cwd: workspace.clone(),
            display_locale: larkline_i18n::DisplayLocale::default(),
        },
        agent_session_id: AgentSessionRecordId::new(format!("agent-limit-{suffix}")),
        cwd: workspace.clone(),
        model: None,
        effort: None,
        permissions: RunPermissions::default(),
        event_sink: Arc::clone(&sink),
    };
    let first_session = driver
        .start_session(start_request("one"))
        .await
        .expect("first session");
    assert_eq!(manager.active_session_count(&live.runtime_id), 1);
    let overflow = driver.start_session(start_request("two")).await;
    assert!(
        overflow
            .as_ref()
            .unwrap_err()
            .message
            .contains("session limit reached"),
        "{overflow:?}"
    );
    driver.end_session(&first_session).await.unwrap();
    assert_eq!(manager.active_session_count(&live.runtime_id), 0);

    runtime.close_all().await;
    assert!(manager.runtime_infos().iter().all(|info| !info.alive));
}

#[tokio::test]
async fn sequential_planner_executes_multiple_tasks_on_reused_runtime() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    let binary = write_script(
        dir.path(),
        "fake-claude-tasks",
        r#"#!/bin/sh
cat >/dev/null
printf '%s\n' '{"type":"system","subtype":"init","session_id":"native-multi"}'
printf '%s\n' '{"type":"assistant","message":{"id":"m1","content":[{"type":"text","text":"ok"}]}}'
printf '%s\n' '{"type":"result","subtype":"success","is_error":false}'
"#,
    );
    let profile = ProfileConfig {
        agents: Some(AgentsConfig {
            enabled: Some(vec![ProviderId::new("claude")]),
            ..AgentsConfig::default()
        }),
        ..ProfileConfig::default()
    };
    let manager = AgentRuntimeManager::new();
    let runtime = Arc::new(ManagedAgentRuntime::new(
        Arc::new(
            DriverAgentRuntime::with_default_registry(
                profile,
                BTreeMap::from([(ProviderId::new("claude"), binary)]),
            )
            .with_profile_id("multi"),
        ),
        manager.clone(),
    ));
    let worktrees: Arc<dyn WorktreeManager> = Arc::new(GitWorktreeManager::new());
    let executor = Arc::new(DriverTaskExecutor::new(
        runtime.clone(),
        worktrees,
        ProfileId::new("multi"),
    ));
    let planner = larkline_core::execution::task::SequentialTaskPlanner { max_tasks: 3 };
    let plan = planner
        .plan(&TaskPlanRequest {
            parent_session_id: SessionId::new("parent"),
            parent_turn_id: None,
            provider_id: ProviderId::new("claude"),
            workspace: workspace.clone(),
            goal: "- first\n- second\n- third".into(),
            worktree_isolated: false,
            max_tasks: 3,
            display_locale: Default::default(),
            permissions: Default::default(),
        })
        .unwrap();
    assert_eq!(plan.len(), 3);
    let executor = PlanExecutor::new(Arc::new(planner), executor);
    let states = executor
        .execute(&TaskPlanRequest {
            parent_session_id: SessionId::new("parent"),
            parent_turn_id: None,
            provider_id: ProviderId::new("claude"),
            workspace,
            goal: "- first\n- second\n- third".into(),
            worktree_isolated: false,
            max_tasks: 3,
            display_locale: Default::default(),
            permissions: Default::default(),
        })
        .await
        .unwrap();
    assert_eq!(states.len(), 3);
    assert!(
        states
            .iter()
            .all(|state| state.status == AgentTaskStatus::Completed)
    );
    assert_eq!(
        manager.runtime_infos().len(),
        1,
        "same workspace key reuses runtime"
    );
    let runtime_id = &manager.runtime_ids()[0];
    assert_eq!(manager.active_session_count(runtime_id), 0);
    runtime.close_all().await;
}
