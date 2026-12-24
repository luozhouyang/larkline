use super::*;

use larkline_core::application::chat_task::ChatTaskGroup;
use larkline_core::ports::task::{AgentTaskState, AgentTaskStatus, ChatTaskRepository, TaskId};
use larkline_kernel::config::AgentKind;
use larkline_kernel::domain::ProviderId;

fn task_group() -> ChatTaskGroup {
    ChatTaskGroup {
        id: "task-group-1".to_string(),
        scope: "oc_chat".to_string(),
        chat_id: "oc_chat".to_string(),
        source_message_id: Some("om_1".to_string()),
        goal: "fix the login bug".to_string(),
        agent: AgentKind::Claude,
        provider_id: ProviderId::new("claude"),
        cwd: std::path::PathBuf::from("/work/repo"),
        worktree: true,
        max_tasks: 4,
        task_ids: vec![TaskId("task-1".to_string())],
        created_at: ts(1).to_rfc3339(),
        card_message_id: Some("om_card_1".to_string()),
        profile_name: Some("test".to_string()),
        superseded_by: None,
    }
}

fn task_state() -> AgentTaskState {
    AgentTaskState {
        id: TaskId("task-1".to_string()),
        parent_session_id: SessionId::new("chat:oc_chat"),
        agent_session_id: Some(AgentSessionRecordId::new("agent-task-1")),
        provider_id: ProviderId::new("claude"),
        workspace: std::path::PathBuf::from("/work/repo-worktrees/task-1"),
        status: AgentTaskStatus::Running,
        result_summary: None,
        error: None,
    }
}

#[test]
fn chat_task_groups_and_states_persist_across_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("state.sqlite");
    let store = SqliteStore::open(&db).expect("open store");
    let group = task_group();
    let state = task_state();
    store.save_group(&group).expect("save group");
    store
        .save_states(&group.id, std::slice::from_ref(&state))
        .expect("save states");

    drop(store);
    let reopened = SqliteStore::open(&db).expect("reopen store");
    assert_eq!(reopened.load_groups().unwrap(), vec![group.clone()]);
    assert_eq!(reopened.load_states(&group.id).unwrap(), vec![state]);

    let mut done = task_state();
    done.status = AgentTaskStatus::Completed;
    done.result_summary = Some("ok".to_string());
    reopened
        .save_states(&group.id, std::slice::from_ref(&done))
        .expect("replace states");
    assert_eq!(reopened.load_states(&group.id).unwrap(), vec![done]);
    reopened.save_states(&group.id, &[]).unwrap();
    assert!(reopened.load_states(&group.id).unwrap().is_empty());
}

#[test]
fn chat_task_groups_save_upserts_group_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(dir.path().join("state.sqlite")).unwrap();
    let mut group = task_group();
    store.save_group(&group).unwrap();
    group.card_message_id = Some("om_card_2".to_string());
    store.save_group(&group).unwrap();
    assert_eq!(store.load_groups().unwrap(), vec![group]);
}
