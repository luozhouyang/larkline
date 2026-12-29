use std::path::PathBuf;
use std::time::Duration;

use super::git::git_output;
use super::*;
use crate::execution::task::SequentialTaskPlanner;
use larkline_contract::model::ChatTaskGroup;
use larkline_contract::ports::task::{
    AgentTaskRunner, AgentTaskState, AgentTaskStatus, TaskPlanRequest, TaskPlanner,
};
use larkline_contract::presentation::cards::{PanelCardButton, PanelCardInput};
use larkline_kernel::domain::ids::{ProviderId, SessionId};

#[derive(Debug)]
pub(super) enum TaskCommand {
    List,
    Show(String),
    Cancel(String),
    Retry(String),
    Run {
        goal: String,
        worktree: bool,
        max_tasks: usize,
        agent: Option<String>,
        cwd: Option<String>,
    },
    Usage,
}

pub(super) fn parse_task_command(args: &str) -> TaskCommand {
    let trimmed = args.trim();
    if trimmed.is_empty() || trimmed == "list" {
        return TaskCommand::List;
    }
    let mut parts = trimmed.split_whitespace();
    let first = parts.next().unwrap_or_default();
    match first {
        "show" => return TaskCommand::Show(parts.collect::<Vec<_>>().join(" ")),
        "cancel" => return TaskCommand::Cancel(parts.collect::<Vec<_>>().join(" ")),
        "retry" => return TaskCommand::Retry(parts.collect::<Vec<_>>().join(" ")),
        "help" | "usage" => return TaskCommand::Usage,
        _ => {}
    }
    let tokens: Vec<&str> = trimmed.split_whitespace().collect();
    let mut goal = Vec::new();
    let mut worktree = false;
    let mut max_tasks = 8usize;
    let mut agent = None;
    let mut cwd = None;
    let mut index = 0;
    while index < tokens.len() {
        match tokens[index] {
            "--worktree" => {
                worktree = true;
                index += 1;
            }
            "--max-tasks" => {
                let Some(value) = tokens.get(index + 1) else {
                    return TaskCommand::Usage;
                };
                match value.parse::<usize>() {
                    Ok(value) if (1..=32).contains(&value) => max_tasks = value,
                    _ => return TaskCommand::Usage,
                }
                index += 2;
            }
            "--agent" => {
                let Some(value) = tokens.get(index + 1) else {
                    return TaskCommand::Usage;
                };
                agent = Some((*value).to_string());
                index += 2;
            }
            "--cwd" => {
                let Some(value) = tokens.get(index + 1) else {
                    return TaskCommand::Usage;
                };
                cwd = Some((*value).to_string());
                index += 2;
            }
            value if value.starts_with("--") => return TaskCommand::Usage,
            value => {
                goal.push(value);
                index += 1;
            }
        }
    }
    TaskCommand::Run {
        goal: goal.join(" "),
        worktree,
        max_tasks,
        agent,
        cwd,
    }
}

fn task_status_label(status: AgentTaskStatus) -> &'static str {
    match status {
        AgentTaskStatus::Queued => "queued",
        AgentTaskStatus::Running => "running",
        AgentTaskStatus::WaitingForInput => "waiting_for_input",
        AgentTaskStatus::Completed => "completed",
        AgentTaskStatus::Failed => "failed",
        AgentTaskStatus::Cancelled => "cancelled",
    }
}

fn format_task_state(state: &AgentTaskState) -> String {
    let mut line = format!(
        "{} {} · {} · workspace={}",
        state.id,
        task_status_label(state.status),
        state.provider_id,
        state.workspace.display()
    );
    if let Some(summary) = state.result_summary.as_deref() {
        line.push_str(&format!(" · {summary}"));
    }
    if let Some(error) = state.error.as_deref() {
        line.push_str(&format!(" · error={error}"));
    }
    line
}

async fn task_states(bridge: &CoreRuntime, group: &ChatTaskGroup) -> Vec<AgentTaskState> {
    let persisted = bridge.chat_tasks.load_states(&group.id).unwrap_or_default();
    let mut by_id: std::collections::HashMap<_, _> = persisted
        .into_iter()
        .map(|state| (state.id.clone(), state))
        .collect();
    let mut states = Vec::with_capacity(group.task_ids.len());
    let mut changed = false;
    for id in &group.task_ids {
        let state = if let Ok(state) = bridge.task_executor.status(id).await {
            state
        } else if let Some(mut state) = by_id.remove(id) {
            if !state.status.is_terminal() {
                changed = true;
                state.status = AgentTaskStatus::Failed;
                state.error = Some("task interrupted by bridge restart".to_string());
            }
            state
        } else {
            continue;
        };
        states.push(state);
    }
    if changed {
        let _ = bridge.chat_tasks.save_states(&group.id, &states);
    }
    states
}

fn callback_value(
    bridge: &CoreRuntime,
    scope: &str,
    action: &str,
    group_id: &str,
    task_id: Option<&str>,
) -> serde_json::Value {
    let token = bridge.tokens.sign(scope, action);
    let mut value = serde_json::json!({
        "__bridge_cb": true,
        "action": action,
        "scope": scope,
        "token": token,
        "group_id": group_id,
    });
    if let Some(task_id) = task_id {
        value["task_id"] = serde_json::Value::String(task_id.to_string());
    }
    value
}

fn task_card_markdown(group: &ChatTaskGroup, states: &[AgentTaskState]) -> String {
    let mut lines = vec![
        format!("**任务组** `{}` · {}", group.id, group.agent.display_name()),
        format!("目标：{}", group.goal),
        format!(
            "cwd：`{}` · worktree: {}",
            group.cwd.display(),
            if group.worktree { "yes" } else { "no" }
        ),
        group.summary_status(states),
    ];
    if let Some(next) = group.superseded_by.as_deref() {
        lines.push(format!("已重试为：`{next}`"));
    }
    for state in states.iter().take(12) {
        lines.push(format_task_state(state));
    }
    lines.join("\n")
}

fn render_task_card(
    bridge: &CoreRuntime,
    group: &ChatTaskGroup,
    states: &[AgentTaskState],
    locale: larkline_i18n::Localizer,
) -> larkline_kernel::domain::card::RenderedCard {
    let mut buttons = vec![
        PanelCardButton::new(
            "取消任务",
            callback_value(bridge, &group.scope, "task_cancel", &group.id, None),
            "danger",
        ),
        PanelCardButton::new(
            "重试",
            callback_value(bridge, &group.scope, "task_retry", &group.id, None),
            "primary",
        ),
    ];
    for state in states
        .iter()
        .filter(|state| state.status == AgentTaskStatus::Completed)
        .take(4)
    {
        buttons.push(PanelCardButton::new(
            format!("应用 {}", state.id),
            callback_value(
                bridge,
                &group.scope,
                "task_apply",
                &group.id,
                Some(state.id.0.as_str()),
            ),
            "primary",
        ));
        buttons.push(PanelCardButton::new(
            format!("丢弃 {}", state.id),
            callback_value(
                bridge,
                &group.scope,
                "task_revert",
                &group.id,
                Some(state.id.0.as_str()),
            ),
            "default",
        ));
    }
    let markdown = locale.text(&task_card_markdown(group, states));
    bridge.cards.panel_card(&PanelCardInput {
        locale,
        title: "任务进度",
        markdown: &markdown,
        buttons: &buttons,
    })
}

fn render_task_card_with(
    cards: &Arc<dyn larkline_contract::ports::cards::CardRenderer>,
    tokens: &Arc<dyn larkline_contract::ports::callback::CallbackTokenPort>,
    group: &ChatTaskGroup,
    states: &[AgentTaskState],
    locale: larkline_i18n::Localizer,
) -> larkline_kernel::domain::card::RenderedCard {
    let mut buttons = vec![
        PanelCardButton::new(
            "取消任务",
            serde_json::json!({
                "__bridge_cb": true,
                "action": "task_cancel",
                "scope": group.scope,
                "token": tokens.sign(&group.scope, "task_cancel"),
                "group_id": group.id,
            }),
            "danger",
        ),
        PanelCardButton::new(
            "重试",
            serde_json::json!({
                "__bridge_cb": true,
                "action": "task_retry",
                "scope": group.scope,
                "token": tokens.sign(&group.scope, "task_retry"),
                "group_id": group.id,
            }),
            "primary",
        ),
    ];
    for state in states
        .iter()
        .filter(|state| state.status == AgentTaskStatus::Completed)
        .take(4)
    {
        buttons.push(PanelCardButton::new(
            format!("应用 {}", state.id),
            serde_json::json!({
                "__bridge_cb": true,
                "action": "task_apply",
                "scope": group.scope,
                "token": tokens.sign(&group.scope, "task_apply"),
                "group_id": group.id,
                "task_id": state.id.0,
            }),
            "primary",
        ));
        buttons.push(PanelCardButton::new(
            format!("丢弃 {}", state.id),
            serde_json::json!({
                "__bridge_cb": true,
                "action": "task_revert",
                "scope": group.scope,
                "token": tokens.sign(&group.scope, "task_revert"),
                "group_id": group.id,
                "task_id": state.id.0,
            }),
            "default",
        ));
    }
    let markdown = locale.text(&task_card_markdown(group, states));
    cards.panel_card(&PanelCardInput {
        locale,
        title: "任务进度",
        markdown: &markdown,
        buttons: &buttons,
    })
}

async fn task_states_for(
    executor: &Arc<crate::execution::task::DriverTaskExecutor>,
    ids: &[larkline_contract::ports::task::TaskId],
) -> Vec<AgentTaskState> {
    let mut states = Vec::with_capacity(ids.len());
    for id in ids {
        if let Ok(state) = executor.status(id).await {
            states.push(state);
        }
    }
    states
}

pub(super) async fn spawn_task_group(
    bridge: &Arc<CoreRuntime>,
    group: ChatTaskGroup,
    specs: Vec<larkline_contract::ports::task::AgentTaskSpec>,
) -> Result<ChatTaskGroup, String> {
    let mut task_ids = Vec::with_capacity(specs.len());
    let mut initial_states = Vec::with_capacity(specs.len());
    for spec in specs {
        let state = bridge
            .task_executor
            .submit(spec)
            .await
            .map_err(|error| error.to_string())?;
        task_ids.push(state.id.clone());
        initial_states.push(state);
    }
    let mut group = group;
    if group.profile_name.is_none() {
        group.profile_name = Some(bridge.profile_name.clone());
    }
    group.task_ids = task_ids;
    group.card_message_id = None;
    let _ = bridge.chat_tasks.save_group(&group);
    let _ = bridge.chat_tasks.save_states(&group.id, &initial_states);
    let locale = bridge.localizer_for_scope(&group.scope).await;
    let initial = render_task_card(bridge, &group, &[], locale);
    let sent = crate::presentation::reply::send_card(
        &*bridge.transport,
        &group.scope,
        &group.chat_id,
        group.source_message_id.as_deref(),
        &initial,
    )
    .await
    .ok();
    let message_id = sent.as_ref().map(|id| id.0.clone());
    group.card_message_id = message_id.clone();
    let _ = bridge.chat_tasks.save_group(&group);
    bridge
        .task_groups
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(group.id.clone(), group.clone());

    let executor = Arc::clone(&bridge.task_executor);
    let transport = Arc::clone(&bridge.transport);
    let cards = Arc::clone(&bridge.cards);
    let tokens = Arc::clone(&bridge.tokens);
    let chat_tasks = Arc::clone(&bridge.chat_tasks);
    let runtime = Arc::clone(bridge);
    let scope = group.scope.clone();
    let chat_id = group.chat_id.clone();
    let source = group.source_message_id.clone();
    let mut monitor_group = group.clone();
    tokio::spawn(async move {
        let mut last_update = std::time::Instant::now();
        let mut card_id = message_id;
        loop {
            let states = task_states_for(&executor, &monitor_group.task_ids).await;
            let terminal =
                !states.is_empty() && states.iter().all(|state| state.status.is_terminal());
            let _ = chat_tasks.save_states(&monitor_group.id, &states);
            if last_update.elapsed() >= Duration::from_millis(700) || terminal {
                let locale = runtime.localizer_for_scope(&scope).await;
                let card = render_task_card_with(&cards, &tokens, &monitor_group, &states, locale);
                let updated = match card_id.as_deref() {
                    Some(id) => transport.update_card_message(id, &card).await.is_ok(),
                    None => false,
                };
                if !updated
                    && let Ok(id) = crate::presentation::reply::send_card(
                        &*transport,
                        &scope,
                        &chat_id,
                        source.as_deref(),
                        &card,
                    )
                    .await
                {
                    card_id = Some(id.0);
                }
                if card_id != monitor_group.card_message_id {
                    monitor_group.card_message_id = card_id.clone();
                    let _ = chat_tasks.save_group(&monitor_group);
                }
                last_update = std::time::Instant::now();
            }
            if terminal {
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        // Keep the group's card id current for later actions.
        if let Some(id) = card_id {
            tracing::debug!(task_group = %monitor_group.id, card = %id, "task group finished");
        }
    });
    Ok(group)
}

pub(crate) async fn handle_task(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    args: &str,
) -> CommandOutcome {
    let scope = scope_key(message);
    match parse_task_command(args) {
        TaskCommand::Usage => CommandOutcome::reply(
            "用法：`/task <目标>`（可加 `--worktree`、`--max-tasks N`、`--agent <provider>`、`--cwd <path>`）\n\
             或 `/task list|show <id>|cancel <id>|retry <id>`",
        ),
        TaskCommand::List => {
            let groups: Vec<ChatTaskGroup> = bridge
                .task_groups
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .values()
                .filter(|group| group.scope == scope)
                .cloned()
                .collect();
            if groups.is_empty() {
                return CommandOutcome::reply("当前没有后台任务。");
            }
            let mut lines = vec![format!("📋 后台任务（{}）", groups.len())];
            for group in groups {
                let states = task_states(bridge, &group).await;
                lines.push(format!(
                    "`{}` · {} · {} · {}",
                    group.id,
                    group.agent.display_name(),
                    group.goal.chars().take(60).collect::<String>(),
                    group.summary_status(&states)
                ));
            }
            let reply = lines.join("\n");
            let locale = bridge.localizer_for_scope(&scope).await;
            let localized = locale.text(&reply);
            let card = bridge.cards.panel_card(&PanelCardInput {
                locale,
                title: "后台任务",
                markdown: &localized,
                buttons: &[],
            });
            CommandOutcome::reply(reply).with_card(card)
        }
        TaskCommand::Show(id) => {
            let group = bridge
                .task_groups
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .get(id.trim())
                .cloned();
            let Some(group) = group else {
                return CommandOutcome::reply(format!("任务组不存在：`{}`", id.trim()));
            };
            let states = task_states(bridge, &group).await;
            let mut lines = vec![
                format!("任务组 `{}`", group.id),
                format!("agent: {}", group.agent.display_name()),
                format!("goal: {}", group.goal),
                format!("cwd: `{}`", group.cwd.display()),
                format!("worktree: {}", if group.worktree { "yes" } else { "no" }),
                group.summary_status(&states),
            ];
            for state in states {
                lines.push(format_task_state(&state));
            }
            let reply = lines.join("\n");
            let locale = bridge.localizer_for_scope(&scope).await;
            let localized = locale.text(&reply);
            let card = bridge.cards.panel_card(&PanelCardInput {
                locale,
                title: "任务详情",
                markdown: &localized,
                buttons: &[],
            });
            CommandOutcome::reply(reply).with_card(card)
        }
        TaskCommand::Cancel(id) => {
            let group = bridge
                .task_groups
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .get(id.trim())
                .cloned();
            let Some(group) = group else {
                return CommandOutcome::reply(format!("任务组不存在：`{}`", id.trim()));
            };
            let cancelled = cancel_group_tasks(bridge, &group).await;
            CommandOutcome::reply(format!(
                "已请求取消任务组 `{}`（{} 个子任务）。",
                group.id, cancelled
            ))
        }
        TaskCommand::Retry(id) => {
            let group = bridge
                .task_groups
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .get(id.trim())
                .cloned();
            let Some(group) = group else {
                return CommandOutcome::reply(format!("任务组不存在：`{}`", id.trim()));
            };
            match retry_task_group(bridge, &group).await {
                Ok(created) => CommandOutcome::reply(format!(
                    "已重新提交任务组 `{}` 为 `{}`。",
                    group.id, created.id
                )),
                Err(error) => CommandOutcome::reply(format!("重试任务失败：{error}")),
            }
        }
        TaskCommand::Run {
            goal,
            worktree,
            max_tasks,
            agent,
            cwd,
        } => {
            if goal.trim().is_empty() {
                return CommandOutcome::reply("任务目标不能为空。");
            }
            let effective = bridge.resolve_effective_settings(&scope, false).await;
            let agent_kind = match agent.as_deref() {
                Some(raw) => match crate::commands::parse_provider_id(raw) {
                    Some(agent) => agent,
                    None => return CommandOutcome::reply(format!("未知 agent：`{raw}`")),
                },
                None => effective.agent,
            };
            let cwd = cwd
                .as_deref()
                .map(PathBuf::from)
                .unwrap_or_else(|| effective.cwd.clone());
            if !cwd.is_dir() {
                return CommandOutcome::reply(format!("工作目录不存在：`{}`", cwd.display()));
            }
            let request = TaskPlanRequest {
                parent_session_id: SessionId::new(format!("chat:{scope}")),
                parent_turn_id: None,
                provider_id: ProviderId::from_agent_kind(agent_kind),
                workspace: cwd.clone(),
                goal: goal.clone(),
                worktree_isolated: worktree,
                max_tasks,
            };
            let planner = SequentialTaskPlanner { max_tasks };
            let specs = match planner.plan(&request) {
                Ok(specs) => specs,
                Err(error) => return CommandOutcome::reply(format!("任务规划失败：{error}")),
            };
            let group_id = format!("task-{}", &uuid::Uuid::new_v4().to_string()[..8]);
            let group = ChatTaskGroup {
                id: group_id.clone(),
                scope: scope.clone(),
                chat_id: message.chat_id.0.clone(),
                source_message_id: Some(message.message_id.0.clone()),
                goal: goal.clone(),
                agent: agent_kind,
                provider_id: ProviderId::from_agent_kind(agent_kind),
                cwd: cwd.clone(),
                worktree,
                max_tasks,
                task_ids: Vec::new(),
                created_at: chrono::Utc::now().to_rfc3339(),
                card_message_id: None,
                profile_name: Some(bridge.profile_name.clone()),
                superseded_by: None,
            };
            match spawn_task_group(bridge, group, specs).await {
                Ok(group) => CommandOutcome::reply(format!(
                    "已创建任务组 `{}`，共 {} 个子任务（agent={}，worktree={}）。\n用 `/task show {}` 查看进度。",
                    group.id,
                    group.task_ids.len(),
                    agent_kind.display_name(),
                    if worktree { "yes" } else { "no" },
                    group.id
                )),
                Err(error) => CommandOutcome::reply(format!("创建任务失败：{error}")),
            }
        }
    }
}

async fn cancel_group_tasks(bridge: &Arc<CoreRuntime>, group: &ChatTaskGroup) -> usize {
    let mut cancelled = 0usize;
    for id in &group.task_ids {
        if let Ok(state) = bridge.task_executor.cancel(id).await
            && state.status == AgentTaskStatus::Cancelled
        {
            cancelled += 1;
        }
    }
    // Persist the resulting states, including interrupted persisted tasks.
    let states = task_states(bridge, group).await;
    let _ = bridge.chat_tasks.save_states(&group.id, &states);
    cancelled
}

async fn retry_task_group(
    bridge: &Arc<CoreRuntime>,
    group: &ChatTaskGroup,
) -> Result<ChatTaskGroup, String> {
    if let Some(next) = group.superseded_by.as_deref() {
        return Err(format!("任务组 `{}` 已重试为 `{next}`", group.id));
    }
    cancel_group_tasks(bridge, group).await;
    let request = TaskPlanRequest {
        parent_session_id: SessionId::new(format!("chat:{}", group.scope)),
        parent_turn_id: None,
        provider_id: group.provider_id.clone(),
        workspace: group.cwd.clone(),
        goal: group.goal.clone(),
        worktree_isolated: group.worktree,
        max_tasks: group.max_tasks,
    };
    let planner = SequentialTaskPlanner {
        max_tasks: group.max_tasks,
    };
    let specs = planner.plan(&request).map_err(|error| error.to_string())?;
    let fresh = ChatTaskGroup {
        id: format!("task-{}", &uuid::Uuid::new_v4().to_string()[..8]),
        task_ids: Vec::new(),
        card_message_id: None,
        created_at: chrono::Utc::now().to_rfc3339(),
        profile_name: Some(bridge.profile_name.clone()),
        superseded_by: None,
        ..group.clone()
    };
    let created = spawn_task_group(bridge, fresh, specs).await?;
    let mut old = group.clone();
    old.superseded_by = Some(created.id.clone());
    let _ = bridge.chat_tasks.save_group(&old);
    bridge
        .task_groups
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(old.id.clone(), old);
    Ok(created)
}

pub(crate) async fn handle_card_action(
    bridge: &Arc<CoreRuntime>,
    scope: &str,
    action: &str,
    value: &serde_json::Map<String, serde_json::Value>,
) -> Option<String> {
    let locale = bridge.localizer_for_scope(scope).await;
    let l = |s: String| locale.text(&s);
    let group_id = value.get("group_id").and_then(serde_json::Value::as_str)?;
    let group = bridge
        .task_groups
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(group_id)
        .cloned()?;
    if group.scope != scope {
        return Some(l("任务组不属于当前会话。".to_string()));
    }
    match action {
        "task_cancel" => {
            let cancelled = cancel_group_tasks(bridge, &group).await;
            Some(l(format!(
                "已取消任务组 `{}`（{} 个子任务）。",
                group.id, cancelled
            )))
        }
        "task_retry" => match retry_task_group(bridge, &group).await {
            Ok(created) => Some(l(format!(
                "已重新提交任务组 `{}` 为 `{}`。",
                group.id, created.id
            ))),
            Err(error) => Some(l(format!("重试任务失败：{error}"))),
        },
        "task_apply" => {
            let task_id = value
                .get("task_id")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_string();
            let transport = Arc::clone(&bridge.transport);
            let executor = Arc::clone(&bridge.task_executor);
            let group_clone = group.clone();
            let task_id_for_task = task_id.clone();
            tokio::spawn(async move {
                let result = apply_task_result(&executor, &group_clone, &task_id_for_task).await;
                let _ = crate::presentation::reply::send_text(
                    &*transport,
                    &group_clone.scope,
                    &group_clone.chat_id,
                    group_clone.source_message_id.as_deref(),
                    locale.text(&result),
                )
                .await;
            });
            Some(l(format!("已提交应用任务 `{task_id}`。")))
        }
        "task_revert" => {
            let task_id = value
                .get("task_id")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_string();
            let transport = Arc::clone(&bridge.transport);
            let executor = Arc::clone(&bridge.task_executor);
            let group_clone = group.clone();
            let task_id_for_task = task_id.clone();
            tokio::spawn(async move {
                let result = revert_task_result(&executor, &group_clone, &task_id_for_task).await;
                let _ = crate::presentation::reply::send_text(
                    &*transport,
                    &group_clone.scope,
                    &group_clone.chat_id,
                    group_clone.source_message_id.as_deref(),
                    locale.text(&result),
                )
                .await;
            });
            Some(l(format!("已提交丢弃任务 `{task_id}`。")))
        }
        _ => None,
    }
}

async fn apply_task_result(
    executor: &Arc<crate::execution::task::DriverTaskExecutor>,
    group: &ChatTaskGroup,
    task_id: &str,
) -> String {
    let state = match executor
        .status(&larkline_contract::ports::task::TaskId(task_id.to_string()))
        .await
    {
        Ok(state) => state,
        Err(error) => return format!("无法应用 `{task_id}`：{error}"),
    };
    if state.status != AgentTaskStatus::Completed {
        return format!(
            "任务 `{task_id}` 尚未完成，当前状态：{}",
            task_status_label(state.status)
        );
    }
    if !group.worktree {
        return format!(
            "任务 `{task_id}` 未使用 worktree，结果已在工作区 `{}`。",
            group.cwd.display()
        );
    }
    let branch = format!("larkline/{task_id}");
    match git_output(&group.cwd, &["merge", "--no-edit", branch.as_str()]).await {
        Ok(output) => {
            if output.is_empty() {
                format!("已应用任务 `{task_id}`（分支 `{branch}`）。")
            } else {
                format!("已应用任务 `{task_id}`：\n{output}")
            }
        }
        Err(error) => format!("应用任务 `{task_id}` 失败：{error}"),
    }
}

async fn revert_task_result(
    executor: &Arc<crate::execution::task::DriverTaskExecutor>,
    group: &ChatTaskGroup,
    task_id: &str,
) -> String {
    let state = match executor
        .status(&larkline_contract::ports::task::TaskId(task_id.to_string()))
        .await
    {
        Ok(state) => state,
        Err(error) => return format!("无法丢弃 `{task_id}`：{error}"),
    };
    if !group.worktree {
        return format!("任务 `{task_id}` 未使用 worktree，不做自动删除。");
    }
    let workspace = state.workspace.to_string_lossy().into_owned();
    let _ = git_output(
        &group.cwd,
        &["worktree", "remove", "--force", workspace.as_str()],
    )
    .await;
    let branch = format!("larkline/{task_id}");
    match git_output(&group.cwd, &["branch", "-D", branch.as_str()]).await {
        Ok(_) => format!("已丢弃任务 `{task_id}`（移除 worktree 与分支 `{branch}`）。"),
        Err(error) => format!("已移除 worktree，但删除分支失败：{error}"),
    }
}
