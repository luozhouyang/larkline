//! Subagent task planner and executor wired to unified drivers and Git
//! worktree isolation.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use larkline_kernel::domain::agent_event::{AgentEvent, ContentBlock};
use larkline_kernel::domain::interaction::{QuestionAnswer, QuestionResponse};
use larkline_kernel::domain::{
    AgentError, AgentSessionRecordId, ConversationScopeId, PermissionDecision, ProfileId,
    SessionId, TurnId, WorkspaceId,
};
use tokio::sync::mpsc;

use crate::execution::workspace_policy::{WorkspaceAccess, WorkspaceLeaseManager};
use larkline_contract::model::WorktreeSpec;
use larkline_contract::model::view_model::ConversationView;
use larkline_contract::ports::agent::AgentRuntime;
use larkline_contract::ports::agent_driver::{AgentEventSink, DriverContext, SendMessageRequest};
use larkline_contract::ports::task::{
    AgentTaskError, AgentTaskRunner, AgentTaskSpec, AgentTaskState, AgentTaskStatus,
    TaskPlanRequest, TaskPlanner,
};
use larkline_contract::ports::workspace::WorktreeManager;

/// Simple deterministic planner: splits explicit bullet/numbered goals into
/// tasks; otherwise keeps the goal as one task. It is intentionally not an AI
/// planner, but gives multi-agent orchestration a real tested boundary.
#[derive(Debug, Clone, Copy)]
pub struct SequentialTaskPlanner {
    pub max_tasks: usize,
}

impl Default for SequentialTaskPlanner {
    fn default() -> Self {
        Self { max_tasks: 8 }
    }
}

impl TaskPlanner for SequentialTaskPlanner {
    fn plan(&self, request: &TaskPlanRequest) -> Result<Vec<AgentTaskSpec>, AgentTaskError> {
        if request.goal.trim().is_empty() {
            return Err(AgentTaskError::Failed("task goal is empty".to_string()));
        }
        let limit = request.max_tasks.max(1).min(if self.max_tasks == 0 {
            1
        } else {
            self.max_tasks
        });
        let mut parts = Vec::new();
        for line in request.goal.lines() {
            let trimmed = line.trim();
            let stripped = trimmed
                .strip_prefix("- ")
                .or_else(|| trimmed.strip_prefix("* "))
                .or_else(|| {
                    let digits = trimmed.chars().take_while(char::is_ascii_digit).count();
                    if digits > 0 && trimmed[digits..].starts_with(". ") {
                        Some(&trimmed[digits + 2..])
                    } else {
                        None
                    }
                });
            if let Some(part) = stripped.map(str::trim).filter(|part| !part.is_empty()) {
                parts.push(part.to_string());
            }
        }
        if parts.len() < 2 {
            parts = vec![request.goal.trim().to_string()];
        }
        parts.truncate(limit);
        Ok(parts
            .into_iter()
            .map(|prompt| AgentTaskSpec::from_plan(request, prompt))
            .collect())
    }
}

struct TaskCancel {
    requested: AtomicBool,
    notify: tokio::sync::Notify,
}

impl TaskCancel {
    fn new() -> Self {
        Self {
            requested: AtomicBool::new(false),
            notify: tokio::sync::Notify::new(),
        }
    }

    fn request(&self) {
        self.requested.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    fn is_requested(&self) -> bool {
        self.requested.load(Ordering::SeqCst)
    }

    async fn wait(&self) {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_requested() {
                return;
            }
            notified.await;
        }
    }
}

struct TaskRecord {
    state: AgentTaskState,
    cancel: Option<Arc<TaskCancel>>,
    abort: Option<tokio::task::AbortHandle>,
    done: Arc<tokio::sync::Notify>,
    finished: bool,
}

const MAX_RETAINED_TASKS: usize = 256;

#[derive(Default)]
struct TaskTable {
    records: HashMap<larkline_contract::ports::task::TaskId, TaskRecord>,
    next_id: u64,
}

/// Executes subagent tasks through `AgentRuntime::driver`, optionally inside a
/// dedicated Git worktree per task.
pub struct DriverTaskExecutor {
    runtime: Arc<dyn AgentRuntime>,
    worktrees: Arc<dyn WorktreeManager>,
    leases: Arc<WorkspaceLeaseManager>,
    profile_id: ProfileId,
    tasks: Arc<Mutex<TaskTable>>,
}

impl DriverTaskExecutor {
    pub fn new(
        runtime: Arc<dyn AgentRuntime>,
        worktrees: Arc<dyn WorktreeManager>,
        profile_id: impl Into<ProfileId>,
    ) -> Self {
        Self {
            runtime,
            worktrees,
            leases: Arc::new(WorkspaceLeaseManager::default()),
            profile_id: profile_id.into(),
            tasks: Arc::new(Mutex::new(TaskTable::default())),
        }
    }

    /// Share the runtime's [`WorkspaceLeaseManager`] so non-worktree subagent
    /// tasks serialize against live IM runs on the same workspace.
    pub fn with_workspace_leases(mut self, leases: WorkspaceLeaseManager) -> Self {
        self.leases = Arc::new(leases);
        self
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, TaskTable> {
        self.tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn update<F: FnOnce(&mut TaskRecord)>(
        &self,
        id: &larkline_contract::ports::task::TaskId,
        update: F,
    ) {
        let mut table = self.lock();
        if let Some(record) = table.records.get_mut(id) {
            update(record);
        }
    }
}

#[async_trait]
impl AgentTaskRunner for DriverTaskExecutor {
    async fn submit(&self, spec: AgentTaskSpec) -> Result<AgentTaskState, AgentTaskError> {
        if spec.prompt.trim().is_empty() {
            return Err(AgentTaskError::Failed("task prompt is empty".to_string()));
        }
        let (id, state, task_cancel, task_done) = {
            let mut table = self.lock();
            if table.records.len() >= MAX_RETAINED_TASKS {
                table
                    .records
                    .retain(|_, record| !record.state.status.is_terminal());
            }
            table.next_id += 1;
            let short_uuid = &uuid::Uuid::new_v4().simple().to_string()[..8];
            let id = larkline_contract::ports::task::TaskId(format!(
                "task-{}-{short_uuid}",
                table.next_id
            ));
            let state = AgentTaskState {
                id: id.clone(),
                parent_session_id: spec.parent_session_id.clone(),
                agent_session_id: None,
                provider_id: spec.provider_id,
                workspace: spec.workspace.clone(),
                status: AgentTaskStatus::Queued,
                result_summary: None,
                error: None,
            };
            let cancel = Arc::new(TaskCancel::new());
            let done = Arc::new(tokio::sync::Notify::new());
            table.records.insert(
                id.clone(),
                TaskRecord {
                    state: state.clone(),
                    cancel: Some(Arc::clone(&cancel)),
                    abort: None,
                    done: Arc::clone(&done),
                    finished: false,
                },
            );
            (id, state, cancel, done)
        };
        let runtime = Arc::clone(&self.runtime);
        let worktrees = Arc::clone(&self.worktrees);
        let profile_id = self.profile_id.clone();
        let tasks = Arc::clone(&self.tasks);
        let leases = Arc::clone(&self.leases);
        let task_id = id.clone();
        let handle = tokio::spawn(async move {
            let cancelled_before_start = {
                let mut table = tasks
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Some(record) = table.records.get_mut(&task_id) {
                    if record.state.status == AgentTaskStatus::Cancelled
                        || task_cancel.is_requested()
                    {
                        record.state.status = AgentTaskStatus::Cancelled;
                        record.cancel = None;
                        record.finished = true;
                        true
                    } else {
                        record.state.status = AgentTaskStatus::Running;
                        false
                    }
                } else {
                    true
                }
            };
            if cancelled_before_start {
                task_done.notify_waiters();
                return;
            }
            let outcome = run_task(RunTaskContext {
                runtime: &runtime,
                worktrees: &worktrees,
                leases: &leases,
                profile_id: &profile_id,
                spec: &spec,
                cancel: &task_cancel,
                tasks: &tasks,
                task_id: &task_id,
            })
            .await;
            update_task(&tasks, &task_id, |record| {
                record.cancel = None;
                record.finished = true;
                // Preserve an explicit cancellation rather than letting a late
                // completion/failure overwrite `Cancelled`.
                if record.state.status == AgentTaskStatus::Cancelled {
                    return;
                }
                match outcome {
                    Ok((agent_session_id, summary)) => {
                        record.state.agent_session_id = Some(agent_session_id);
                        record.state.status = AgentTaskStatus::Completed;
                        record.state.result_summary = Some(summary);
                    }
                    Err(TaskFailure::Cancelled) => {
                        record.state.status = AgentTaskStatus::Cancelled;
                    }
                    Err(TaskFailure::Failed(error)) => {
                        record.state.status = AgentTaskStatus::Failed;
                        record.state.error = Some(error);
                    }
                }
            });
            task_done.notify_waiters();
        });
        self.update(&id, |record| record.abort = Some(handle.abort_handle()));
        Ok(state)
    }

    async fn status(
        &self,
        id: &larkline_contract::ports::task::TaskId,
    ) -> Result<AgentTaskState, AgentTaskError> {
        self.lock()
            .records
            .get(id)
            .map(|record| record.state.clone())
            .ok_or_else(|| AgentTaskError::NotFound(id.clone()))
    }

    async fn wait(
        &self,
        id: &larkline_contract::ports::task::TaskId,
    ) -> Result<AgentTaskState, AgentTaskError> {
        let done = {
            let table = self.lock();
            let record = table
                .records
                .get(id)
                .ok_or_else(|| AgentTaskError::NotFound(id.clone()))?;
            if record.finished
                || (record.state.status.is_terminal()
                    && record.abort.as_ref().is_some_and(|h| h.is_finished()))
            {
                return Ok(record.state.clone());
            }
            Arc::clone(&record.done)
        };
        loop {
            let notified = done.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let table = self.lock();
                let record = table
                    .records
                    .get(id)
                    .ok_or_else(|| AgentTaskError::NotFound(id.clone()))?;
                if record.finished
                    || (record.state.status.is_terminal()
                        && record.abort.as_ref().is_some_and(|h| h.is_finished()))
                {
                    return Ok(record.state.clone());
                }
            }
            notified.await;
        }
    }

    async fn cancel(
        &self,
        id: &larkline_contract::ports::task::TaskId,
    ) -> Result<AgentTaskState, AgentTaskError> {
        let (state, cancel, abort, done) = {
            let mut table = self.lock();
            let record = table
                .records
                .get_mut(id)
                .ok_or_else(|| AgentTaskError::NotFound(id.clone()))?;
            if record.state.status.is_terminal() {
                return Ok(record.state.clone());
            }
            record.state.status = AgentTaskStatus::Cancelled;
            (
                record.state.clone(),
                record.cancel.clone(),
                record.abort.clone(),
                Arc::clone(&record.done),
            )
        };
        if let Some(cancel) = cancel {
            cancel.request();
        }
        // Give the task a short grace window to unwind and clean up its
        // session/worktree before escalating to hard abort if it stays wedged.
        if let Some(abort) = abort {
            let tasks = Arc::clone(&self.tasks);
            let task_id = id.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                if !abort.is_finished() {
                    abort.abort();
                }
                update_task(&tasks, &task_id, |record| {
                    record.finished = true;
                });
                done.notify_waiters();
            });
        } else {
            self.update(id, |record| {
                record.finished = true;
            });
            done.notify_waiters();
        }
        Ok(state)
    }
}

fn update_task<F: FnOnce(&mut TaskRecord)>(
    tasks: &Arc<Mutex<TaskTable>>,
    id: &larkline_contract::ports::task::TaskId,
    update: F,
) {
    let mut table = tasks
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(record) = table.records.get_mut(id) {
        update(record);
    }
}

enum TaskFailure {
    Cancelled,
    Failed(String),
}

struct ChannelSink {
    tx: mpsc::UnboundedSender<larkline_kernel::domain::agent_event::AgentEventEnvelope>,
}

#[async_trait]
impl AgentEventSink for ChannelSink {
    async fn publish(
        &self,
        event: larkline_kernel::domain::agent_event::AgentEventEnvelope,
    ) -> Result<(), AgentError> {
        self.tx
            .send(event)
            .map_err(|_| AgentError::new("subagent event channel closed"))
    }
}

struct RunTaskContext<'a> {
    runtime: &'a Arc<dyn AgentRuntime>,
    worktrees: &'a Arc<dyn WorktreeManager>,
    leases: &'a Arc<WorkspaceLeaseManager>,
    profile_id: &'a ProfileId,
    spec: &'a AgentTaskSpec,
    cancel: &'a Arc<TaskCancel>,
    tasks: &'a Arc<Mutex<TaskTable>>,
    task_id: &'a larkline_contract::ports::task::TaskId,
}

async fn run_task(
    context: RunTaskContext<'_>,
) -> Result<(AgentSessionRecordId, String), TaskFailure> {
    let RunTaskContext {
        runtime,
        worktrees,
        leases,
        profile_id,
        spec,
        cancel,
        tasks,
        task_id,
    } = context;
    if cancel.is_requested() {
        return Err(TaskFailure::Cancelled);
    }
    let kind = spec.provider_id;
    let workspace = if spec.worktree_isolated {
        let worktree = spec
            .workspace
            .join(".larkline")
            .join("worktrees")
            .join(task_id.0.as_str());
        match worktrees
            .create(&WorktreeSpec {
                repository: spec.workspace.clone(),
                worktree: worktree.clone(),
                branch: format!("larkline/{}", task_id.0),
                base_ref: None,
            })
            .await
        {
            Ok(info) => info.path,
            Err(error) => return Err(TaskFailure::Failed(error.to_string())),
        }
    } else {
        spec.workspace.clone()
    };
    let cleanup_worktree = |result: &Result<(AgentSessionRecordId, String), TaskFailure>| {
        spec.worktree_isolated && result.is_err()
    };
    if cancel.is_requested() {
        if spec.worktree_isolated {
            let _ = worktrees.remove(&workspace).await;
        }
        return Err(TaskFailure::Cancelled);
    }
    update_task(tasks, task_id, |record| {
        record.state.workspace = workspace.clone();
    });
    let _lease = tokio::select! {
        biased;
        _ = cancel.wait() => {
            if spec.worktree_isolated {
                let _ = worktrees.remove(&workspace).await;
            }
            return Err(TaskFailure::Cancelled);
        }
        lease = leases.acquire(&workspace, WorkspaceAccess::Write) => lease,
    };
    let driver = match runtime.driver(kind, Some(&workspace)).await {
        Ok(driver) => driver,
        Err(error) => {
            if spec.worktree_isolated {
                let _ = worktrees.remove(&workspace).await;
            }
            return Err(TaskFailure::Failed(error.message));
        }
    };
    if cancel.is_requested() {
        if spec.worktree_isolated {
            let _ = worktrees.remove(&workspace).await;
        }
        return Err(TaskFailure::Cancelled);
    }
    let (tx, mut rx) = mpsc::unbounded_channel();
    let sink: Arc<dyn AgentEventSink> = Arc::new(ChannelSink { tx });
    let task_suffix = uuid::Uuid::new_v4();
    let agent_session_id = AgentSessionRecordId::new(format!("task-session:{task_suffix}"));
    let session_id = SessionId::new(format!("task:{task_suffix}"));
    let context = DriverContext {
        profile_id: profile_id.clone(),
        conversation_id: ConversationScopeId::new(format!("task:{}", task_id.0)),
        session_id: session_id.clone(),
        workspace_id: WorkspaceId::new(format!("workspace:{}", workspace.display())),
        cwd: workspace.clone(),
        display_locale: spec.display_locale,
    };
    let session = tokio::select! {
        biased;
        _ = cancel.wait() => {
            if spec.worktree_isolated {
                let _ = worktrees.remove(&workspace).await;
            }
            return Err(TaskFailure::Cancelled);
        }
        result = driver.start_session(
            larkline_contract::ports::agent_driver::StartSessionRequest {
                context,
                agent_session_id: agent_session_id.clone(),
                cwd: workspace.clone(),
                model: None,
                effort: None,
                permissions: spec.permissions,
                event_sink: Arc::clone(&sink),
            },
        ) => match result {
            Ok(session) => session,
            Err(error) => {
                if spec.worktree_isolated {
                    let _ = worktrees.remove(&workspace).await;
                }
                return Err(TaskFailure::Failed(error.message));
            }
        }
    };
    update_task(tasks, task_id, |record| {
        record.state.agent_session_id = Some(agent_session_id.clone());
    });
    if cancel.is_requested() {
        driver.end_session(&session).await.ok();
        if spec.worktree_isolated {
            let _ = worktrees.remove(&workspace).await;
        }
        return Err(TaskFailure::Cancelled);
    }
    let turn_id = TurnId::new(format!("task-turn:{}", uuid::Uuid::new_v4()));
    tokio::select! {
        biased;
        _ = cancel.wait() => {
            driver.end_session(&session).await.ok();
            if spec.worktree_isolated {
                let _ = worktrees.remove(&workspace).await;
            }
            return Err(TaskFailure::Cancelled);
        }
        result = driver.send_message(
            &session,
            SendMessageRequest {
                turn_id: turn_id.clone(),
                message_id: None,
                idempotency_key: task_id.0.clone(),
                content: vec![ContentBlock::text(spec.prompt.clone())],
            },
        ) => {
            if let Err(error) = result {
                driver.end_session(&session).await.ok();
                if spec.worktree_isolated {
                    let _ = worktrees.remove(&workspace).await;
                }
                return Err(TaskFailure::Failed(error.message));
            }
        }
    }
    drop(sink);
    let mut view = ConversationView::new(session_id, agent_session_id.clone());
    let mut result = Err(TaskFailure::Failed(
        "event stream closed before terminal".into(),
    ));
    loop {
        tokio::select! {
            biased;
            _ = cancel.wait() => {
                let _ = driver
                    .cancel_turn(
                        &session,
                        &larkline_contract::ports::agent_driver::TurnHandle {
                            turn_id: turn_id.clone(),
                            session_id: session.session_id.clone(),
                            agent_session_id: session.agent_session_id.clone(),
                        },
                    )
                    .await;
                result = Err(TaskFailure::Cancelled);
                break;
            }
            event = rx.recv() => {
                let Some(envelope) = event else {
                    break;
                };
                if envelope.agent_session_id != session.agent_session_id {
                    continue;
                }
                let _ = view.apply(&envelope);
                match &envelope.event {
                    AgentEvent::PermissionRequested { request } => {
                        let _ = driver
                            .respond_permission_request(&session, request, PermissionDecision::DenyOnce)
                            .await;
                    }
                    AgentEvent::QuestionRequested { request } => {
                        let _ = driver
                            .respond_question(
                                &session,
                                QuestionResponse {
                                    id: request.id.clone(),
                                    answers: request.questions.iter().map(|q| QuestionAnswer {
                                        question_id: q.id.clone(),
                                        answers: Vec::new(),
                                    }).collect(),
                                },
                            )
                            .await;
                    }
                    AgentEvent::TurnCompleted => {
                        result = Ok((agent_session_id.clone(), view.best_answer()));
                        break;
                    }
                    AgentEvent::TurnFailed { error } => {
                        result = Err(TaskFailure::Failed(error.message.clone()));
                        break;
                    }
                    AgentEvent::TurnCancelled => {
                        result = Err(TaskFailure::Cancelled);
                        break;
                    }
                    _ => {}
                }
            }
        }
    }
    driver.end_session(&session).await.ok();
    if cleanup_worktree(&result) {
        let _ = worktrees.remove(&workspace).await;
    }
    result
}

/// Combines a planner and task runner.
pub struct PlanExecutor {
    planner: Arc<dyn TaskPlanner>,
    runner: Arc<dyn AgentTaskRunner>,
}

impl PlanExecutor {
    pub fn new(planner: Arc<dyn TaskPlanner>, runner: Arc<dyn AgentTaskRunner>) -> Self {
        Self { planner, runner }
    }

    pub async fn execute(
        &self,
        request: &TaskPlanRequest,
    ) -> Result<Vec<AgentTaskState>, AgentTaskError> {
        let specs = self.planner.plan(request)?;
        let mut handles = Vec::with_capacity(specs.len());
        for spec in specs {
            handles.push(self.runner.submit(spec).await?);
        }
        let mut states = Vec::with_capacity(handles.len());
        for handle in handles {
            states.push(self.runner.wait(&handle.id).await?);
        }
        Ok(states)
    }

    pub async fn plan(
        &self,
        request: &TaskPlanRequest,
    ) -> Result<Vec<AgentTaskSpec>, AgentTaskError> {
        self.planner.plan(request)
    }
}

impl std::fmt::Debug for DriverTaskExecutor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DriverTaskExecutor")
            .field("profile_id", &self.profile_id)
            .field("tasks", &self.lock().records.len())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{FakeAgentRuntime, TestAgentAdapter};
    use larkline_contract::model::WorktreeInfo;
    use larkline_contract::ports::agent::{AgentRuntimeSnapshot, AgentSessionSummary};
    use larkline_contract::ports::agent_driver::AgentSessionHandle;
    use larkline_kernel::config::{ProfileConfig, ProviderId};
    use larkline_kernel::domain::AgentCapabilities as Caps;
    use larkline_kernel::domain::ProviderDescriptor;
    use larkline_kernel::domain::agent_event::{AgentEventEnvelope, MessageRole};
    use larkline_kernel::domain::capabilities::{AgentAvailability, AgentCapabilities};
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex as StdMutex;

    struct TinyDriver {
        sinks: StdMutex<HashMap<SessionId, Arc<dyn AgentEventSink>>>,
    }
    impl TinyDriver {
        fn new() -> Self {
            Self {
                sinks: StdMutex::new(HashMap::new()),
            }
        }
    }
    #[async_trait]
    impl larkline_contract::ports::agent_driver::AgentDriver for TinyDriver {
        async fn describe(&self) -> Result<ProviderDescriptor, AgentError> {
            Ok(ProviderDescriptor {
                id: ProviderId::new(ProviderId::CLAUDE),
                display_name: "Claude".into(),
                version: None,
                transport: larkline_kernel::domain::AgentTransport::NativeStdio,
                binary: PathBuf::from("/bin/true"),
            })
        }
        async fn capabilities(&self, _c: &DriverContext) -> Result<AgentCapabilities, AgentError> {
            Ok(Caps::from_availability(
                ProviderId::new("claude"),
                &AgentAvailability::available(PathBuf::from("/bin/true")),
                larkline_i18n::Localizer::default(),
            ))
        }
        async fn start_session(
            &self,
            request: larkline_contract::ports::agent_driver::StartSessionRequest,
        ) -> Result<AgentSessionHandle, AgentError> {
            self.sinks.lock().unwrap().insert(
                request.context.session_id.clone(),
                Arc::clone(&request.event_sink),
            );
            Ok(AgentSessionHandle {
                session_id: request.context.session_id.clone(),
                agent_session_id: request.agent_session_id.clone(),
                provider_id: ProviderId::new(ProviderId::CLAUDE),
                transport: larkline_kernel::domain::AgentTransport::NativeStdio,
                native_session_id: Some("tiny-native".into()),
            })
        }
        async fn resume_session(
            &self,
            _r: larkline_contract::ports::agent_driver::ResumeSessionRequest,
        ) -> Result<AgentSessionHandle, AgentError> {
            Err(AgentError::unsupported("no resume"))
        }
        async fn send_message(
            &self,
            session: &AgentSessionHandle,
            request: SendMessageRequest,
        ) -> Result<larkline_contract::ports::agent_driver::TurnHandle, AgentError> {
            let sink = self
                .sinks
                .lock()
                .unwrap()
                .get(&session.session_id)
                .cloned()
                .unwrap();
            for (seq, event) in [
                AgentEvent::TurnStarted,
                AgentEvent::MessageStarted {
                    message_id: Some("m".into()),
                    role: MessageRole::Assistant,
                },
                AgentEvent::TextDelta {
                    message_id: Some("m".into()),
                    text: "task answer".into(),
                },
                AgentEvent::TurnCompleted,
            ]
            .into_iter()
            .enumerate()
            {
                sink.publish(AgentEventEnvelope {
                    event_id: larkline_kernel::domain::EventId::new(format!("e-{seq}")),
                    session_id: session.session_id.clone(),
                    agent_session_id: session.agent_session_id.clone(),
                    turn_id: Some(request.turn_id.clone()),
                    provider_id: session.provider_id,
                    sequence: seq as u64 + 1,
                    occurred_at: chrono::Utc::now(),
                    event,
                    native: None,
                })
                .await?;
            }
            Ok(larkline_contract::ports::agent_driver::TurnHandle {
                turn_id: request.turn_id,
                session_id: session.session_id.clone(),
                agent_session_id: session.agent_session_id.clone(),
            })
        }
        async fn cancel_turn(
            &self,
            _s: &AgentSessionHandle,
            _t: &larkline_contract::ports::agent_driver::TurnHandle,
        ) -> Result<(), AgentError> {
            Ok(())
        }
        async fn set_config(
            &self,
            _s: &AgentSessionHandle,
            _r: larkline_contract::ports::agent_driver::SetConfigRequest,
        ) -> Result<larkline_contract::ports::agent_driver::ConfigSnapshot, AgentError> {
            Ok(larkline_contract::ports::agent_driver::ConfigSnapshot {
                options: Vec::new(),
            })
        }
        async fn shutdown(&self) -> Result<(), AgentError> {
            Ok(())
        }
    }

    struct TinyAdapter(Arc<TinyDriver>);
    #[async_trait]
    impl TestAgentAdapter for TinyAdapter {
        fn kind(&self) -> ProviderId {
            ProviderId::new("claude")
        }
        async fn availability(&self) -> AgentAvailability {
            AgentAvailability::available(PathBuf::from("/bin/true"))
        }
        async fn capabilities(
            &self,
            _p: Option<&Path>,
            locale: larkline_i18n::Localizer,
        ) -> AgentCapabilities {
            Caps::from_availability(
                ProviderId::new("claude"),
                &AgentAvailability::available(PathBuf::from("/bin/true")),
                locale,
            )
        }
        async fn list_sessions(&self, _c: &Path) -> Result<Vec<AgentSessionSummary>, AgentError> {
            Ok(Vec::new())
        }
        fn runtime_snapshot(&self, _p: Option<&Path>, _s: Option<&str>) -> AgentRuntimeSnapshot {
            AgentRuntimeSnapshot::default()
        }
        fn driver(&self) -> Option<Arc<dyn larkline_contract::ports::agent_driver::AgentDriver>> {
            Some(self.0.clone())
        }
    }

    #[derive(Default)]
    struct FakeWorktrees {
        created: StdMutex<Vec<PathBuf>>,
        removed: StdMutex<Vec<PathBuf>>,
    }
    #[async_trait]
    impl WorktreeManager for FakeWorktrees {
        async fn create(
            &self,
            spec: &WorktreeSpec,
        ) -> Result<WorktreeInfo, larkline_contract::ports::workspace::WorktreeError> {
            self.created.lock().unwrap().push(spec.worktree.clone());
            Ok(WorktreeInfo {
                path: spec.worktree.clone(),
                branch: Some(spec.branch.clone()),
                head: Some("abc".into()),
            })
        }
        async fn list(
            &self,
            _repo: &Path,
        ) -> Result<Vec<WorktreeInfo>, larkline_contract::ports::workspace::WorktreeError> {
            Ok(Vec::new())
        }
        async fn remove(
            &self,
            path: &Path,
        ) -> Result<(), larkline_contract::ports::workspace::WorktreeError> {
            self.removed.lock().unwrap().push(path.to_path_buf());
            Ok(())
        }
    }

    #[test]
    fn planner_splits_bullets_and_bounds_tasks() {
        let planner = SequentialTaskPlanner { max_tasks: 2 };
        let req = TaskPlanRequest {
            parent_session_id: SessionId::new("parent"),
            parent_turn_id: None,
            provider_id: ProviderId::new("claude"),
            workspace: PathBuf::from("/work"),
            goal: "- first\n- second\n- third".into(),
            worktree_isolated: true,
            max_tasks: 4,
            display_locale: Default::default(),
            permissions: Default::default(),
        };
        let tasks = planner.plan(&req).unwrap();
        assert_eq!(tasks.len(), 2);
        assert_eq!(tasks[0].prompt, "first");
        assert!(tasks[0].worktree_isolated);
    }

    #[tokio::test]
    async fn executor_runs_planned_tasks_in_worktrees() {
        let dir = tempfile::tempdir().unwrap();
        let profile = ProfileConfig {
            agent_kind: ProviderId::new("claude"),
            ..ProfileConfig::default()
        };
        let runtime = Arc::new(FakeAgentRuntime::new(profile, PathBuf::from("/bin/true")));
        runtime.register(Arc::new(TinyAdapter(Arc::new(TinyDriver::new()))));
        let worktrees = Arc::new(FakeWorktrees::default());
        let runner = Arc::new(DriverTaskExecutor::new(runtime, worktrees.clone(), "test"));
        let planner = Arc::new(SequentialTaskPlanner::default());
        let executor = PlanExecutor::new(planner, runner);
        let request = TaskPlanRequest {
            parent_session_id: SessionId::new("parent"),
            parent_turn_id: None,
            provider_id: ProviderId::new("claude"),
            workspace: dir.path().to_path_buf(),
            goal: "- first\n- second".into(),
            worktree_isolated: true,
            max_tasks: 4,
            display_locale: Default::default(),
            permissions: Default::default(),
        };
        let states = executor.execute(&request).await.unwrap();
        assert_eq!(states.len(), 2);
        for state in &states {
            assert_eq!(state.status, AgentTaskStatus::Completed);
            assert_eq!(state.result_summary.as_deref(), Some("task answer"));
            assert_eq!(
                state.workspace.parent().and_then(|p| p.file_name()),
                Some(std::ffi::OsStr::new("worktrees"))
            );
        }
        assert_eq!(worktrees.created.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn cancelling_task_during_execution_preserves_cancelled_status_and_cleans_worktree() {
        struct HangingDriver;

        #[async_trait]
        impl larkline_contract::ports::agent_driver::AgentDriver for HangingDriver {
            async fn describe(&self) -> Result<ProviderDescriptor, AgentError> {
                Ok(ProviderDescriptor {
                    id: ProviderId::new(ProviderId::CLAUDE),
                    display_name: "Claude".into(),
                    version: None,
                    transport: larkline_kernel::domain::AgentTransport::NativeStdio,
                    binary: PathBuf::from("/bin/true"),
                })
            }
            async fn capabilities(
                &self,
                _c: &DriverContext,
            ) -> Result<AgentCapabilities, AgentError> {
                Ok(Caps::from_availability(
                    ProviderId::new("claude"),
                    &AgentAvailability::available(PathBuf::from("/bin/true")),
                    larkline_i18n::Localizer::default(),
                ))
            }
            async fn start_session(
                &self,
                request: larkline_contract::ports::agent_driver::StartSessionRequest,
            ) -> Result<AgentSessionHandle, AgentError> {
                Ok(AgentSessionHandle {
                    session_id: request.context.session_id,
                    agent_session_id: request.agent_session_id,
                    provider_id: ProviderId::new(ProviderId::CLAUDE),
                    transport: larkline_kernel::domain::AgentTransport::NativeStdio,
                    native_session_id: None,
                })
            }
            async fn resume_session(
                &self,
                _r: larkline_contract::ports::agent_driver::ResumeSessionRequest,
            ) -> Result<AgentSessionHandle, AgentError> {
                Err(AgentError::unsupported("no resume"))
            }
            async fn send_message(
                &self,
                _session: &AgentSessionHandle,
                _request: SendMessageRequest,
            ) -> Result<larkline_contract::ports::agent_driver::TurnHandle, AgentError>
            {
                // Simulate a stuck driver that never completes.
                std::future::pending::<()>().await;
                unreachable!()
            }
            async fn cancel_turn(
                &self,
                _s: &AgentSessionHandle,
                _t: &larkline_contract::ports::agent_driver::TurnHandle,
            ) -> Result<(), AgentError> {
                Ok(())
            }
            async fn set_config(
                &self,
                _s: &AgentSessionHandle,
                _r: larkline_contract::ports::agent_driver::SetConfigRequest,
            ) -> Result<larkline_contract::ports::agent_driver::ConfigSnapshot, AgentError>
            {
                Ok(larkline_contract::ports::agent_driver::ConfigSnapshot {
                    options: Vec::new(),
                })
            }
            async fn shutdown(&self) -> Result<(), AgentError> {
                Ok(())
            }
        }

        struct HangingAdapter(Arc<HangingDriver>);
        #[async_trait]
        impl TestAgentAdapter for HangingAdapter {
            fn kind(&self) -> ProviderId {
                ProviderId::new("claude")
            }
            async fn availability(&self) -> AgentAvailability {
                AgentAvailability::available(PathBuf::from("/bin/true"))
            }
            async fn capabilities(
                &self,
                _p: Option<&Path>,
                locale: larkline_i18n::Localizer,
            ) -> AgentCapabilities {
                Caps::from_availability(
                    ProviderId::new("claude"),
                    &AgentAvailability::available(PathBuf::from("/bin/true")),
                    locale,
                )
            }
            async fn list_sessions(
                &self,
                _c: &Path,
            ) -> Result<Vec<AgentSessionSummary>, AgentError> {
                Ok(Vec::new())
            }
            fn runtime_snapshot(
                &self,
                _p: Option<&Path>,
                _s: Option<&str>,
            ) -> AgentRuntimeSnapshot {
                AgentRuntimeSnapshot::default()
            }
            fn driver(
                &self,
            ) -> Option<Arc<dyn larkline_contract::ports::agent_driver::AgentDriver>> {
                Some(self.0.clone())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let profile = ProfileConfig {
            agent_kind: ProviderId::new("claude"),
            ..ProfileConfig::default()
        };
        let runtime = Arc::new(FakeAgentRuntime::new(profile, PathBuf::from("/bin/true")));
        runtime.register(Arc::new(HangingAdapter(Arc::new(HangingDriver))));
        let worktrees = Arc::new(FakeWorktrees::default());
        let executor = Arc::new(DriverTaskExecutor::new(runtime, worktrees.clone(), "test"));
        let spec = AgentTaskSpec {
            parent_session_id: SessionId::new("parent"),
            parent_turn_id: None,
            provider_id: ProviderId::new("claude"),
            workspace: dir.path().to_path_buf(),
            prompt: "hang forever".into(),
            worktree_isolated: true,
            display_locale: Default::default(),
            permissions: Default::default(),
        };

        let submitted = executor.submit(spec).await.unwrap();
        let task_id = submitted.id;
        // Let the task create its worktree and enter send_message.
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        executor.cancel(&task_id).await.unwrap();

        let state =
            tokio::time::timeout(std::time::Duration::from_secs(2), executor.wait(&task_id))
                .await
                .expect("cancelled task must terminate promptly")
                .unwrap();
        assert_eq!(state.status, AgentTaskStatus::Cancelled);
        assert_eq!(
            worktrees.removed.lock().unwrap().len(),
            1,
            "worktree must be cleaned up when a task is cancelled"
        );
    }
}
