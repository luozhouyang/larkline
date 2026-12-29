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
use crate::application::chat_task::ChatTaskGroup;
use crate::application::presentation::cards::{PanelCardButton, PanelCardInput};
use crate::application::task::SequentialTaskPlanner;
use crate::ports::task::{
    AgentTaskRunner, AgentTaskState, AgentTaskStatus, TaskPlanRequest, TaskPlanner,
};
use larkline_kernel::domain::ids::{ProviderId, SessionId};

const COMMAND_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const OUTPUT_LIMIT: usize = 6000;
const DIFF_LIMIT: usize = 5000;

#[derive(Debug)]
enum TaskCommand {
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

fn parse_task_command(args: &str) -> TaskCommand {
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
    locale: larkline_i18n::DisplayLocale,
) -> crate::domain::card::RenderedCard {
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
    let markdown = larkline_i18n::localize_text(locale, &task_card_markdown(group, states));
    bridge.cards.panel_card(&PanelCardInput {
        locale,
        title: "任务进度",
        markdown: &markdown,
        buttons: &buttons,
    })
}

fn render_task_card_with(
    cards: &Arc<dyn crate::ports::cards::CardRenderer>,
    tokens: &Arc<dyn crate::ports::callback::CallbackTokenPort>,
    group: &ChatTaskGroup,
    states: &[AgentTaskState],
    locale: larkline_i18n::DisplayLocale,
) -> crate::domain::card::RenderedCard {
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
    let markdown = larkline_i18n::localize_text(locale, &task_card_markdown(group, states));
    cards.panel_card(&PanelCardInput {
        locale,
        title: "任务进度",
        markdown: &markdown,
        buttons: &buttons,
    })
}

async fn task_states_for(
    executor: &Arc<crate::application::task::DriverTaskExecutor>,
    ids: &[crate::ports::task::TaskId],
) -> Vec<AgentTaskState> {
    let mut states = Vec::with_capacity(ids.len());
    for id in ids {
        if let Ok(state) = executor.status(id).await {
            states.push(state);
        }
    }
    states
}

async fn spawn_task_group(
    bridge: &Arc<CoreRuntime>,
    group: ChatTaskGroup,
    specs: Vec<crate::ports::task::AgentTaskSpec>,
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
    let locale = bridge.display_locale_for_scope(&group.scope).await;
    let initial = render_task_card(bridge, &group, &[], locale);
    let sent = crate::application::reply::send_card(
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
    let scope = group.scope.clone();
    let chat_id = group.chat_id.clone();
    let source = group.source_message_id.clone();
    let mut monitor_group = group.clone();
    let monitor_locale = locale;
    tokio::spawn(async move {
        let mut last_update = std::time::Instant::now();
        let mut card_id = message_id;
        loop {
            let states = task_states_for(&executor, &monitor_group.task_ids).await;
            let terminal =
                !states.is_empty() && states.iter().all(|state| state.status.is_terminal());
            let _ = chat_tasks.save_states(&monitor_group.id, &states);
            if last_update.elapsed() >= Duration::from_millis(700) || terminal {
                let card =
                    render_task_card_with(&cards, &tokens, &monitor_group, &states, monitor_locale);
                let updated = match card_id.as_deref() {
                    Some(id) => transport.update_card_message(id, &card).await.is_ok(),
                    None => false,
                };
                if !updated
                    && let Ok(id) = crate::application::reply::send_card(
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

async fn handle_task(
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
            let locale = bridge.display_locale_for_scope(&scope).await;
            let localized = larkline_i18n::localize_text(locale, &reply);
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
            let locale = bridge.display_locale_for_scope(&scope).await;
            let localized = larkline_i18n::localize_text(locale, &reply);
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
                Some(raw) => match crate::domain::command::parse_provider_id(raw) {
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

async fn git_output(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let output = tokio::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .output()
        .await
        .map_err(|error| error.to_string())?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        Err(if stderr.is_empty() {
            format!("git {} failed with {}", args.join(" "), output.status)
        } else {
            stderr
        })
    }
}

fn truncate_output(value: &str, limit: usize) -> (String, bool) {
    let mut chars = value.chars();
    let collected: String = chars.by_ref().take(limit).collect();
    (collected, chars.next().is_some())
}

pub(crate) async fn project_status_lines(cwd: &Path) -> Vec<String> {
    let mut lines = Vec::new();
    match git_output(cwd, &["rev-parse", "--abbrev-ref", "HEAD"]).await {
        Ok(branch) => lines.push(format!("git branch: {branch}")),
        Err(_) => lines.push("git: unavailable or not a repository".to_string()),
    }
    if let Ok(root) = git_output(cwd, &["rev-parse", "--show-toplevel"]).await {
        lines.push(format!("git root: {root}"));
    }
    if let Ok(status) = git_output(cwd, &["status", "--short"]).await {
        let changed = status.lines().count();
        lines.push(format!("changed files: {changed}"));
    }
    let mut markers = Vec::new();
    for marker in [
        "AGENTS.md",
        "Cargo.toml",
        "package.json",
        "pyproject.toml",
        "go.mod",
    ] {
        if cwd.join(marker).exists() {
            markers.push(marker);
        }
    }
    if !markers.is_empty() {
        lines.push(format!("project markers: {}", markers.join(", ")));
    }
    if let Some((program, args)) = detect_tool_command("test", cwd).await {
        lines.push(format!("test command: {program} {}", args.join(" ")));
    }
    lines
}

async fn handle_project(bridge: &Arc<CoreRuntime>, message: &InboundMessage) -> CommandOutcome {
    let scope = scope_key(message);
    let effective = bridge.resolve_effective_settings(&scope, false).await;
    let mut lines = vec![format!("📁 项目上下文：`{}`", effective.cwd.display())];
    lines.extend(project_status_lines(&effective.cwd).await);
    let reply = lines.join("\n");
    let locale = bridge.display_locale_for_scope(&scope).await;
    let localized = larkline_i18n::localize_text(locale, &reply);
    let card = bridge.cards.panel_card(&PanelCardInput {
        locale,
        title: "项目上下文",
        markdown: &localized,
        buttons: &[],
    });
    CommandOutcome::reply(reply).with_card(card)
}

async fn handle_diff(bridge: &Arc<CoreRuntime>, message: &InboundMessage) -> CommandOutcome {
    let scope = scope_key(message);
    let locale = bridge.display_locale_for_scope(&scope).await;
    let effective = bridge.resolve_effective_settings(&scope, false).await;
    let cwd = effective.cwd;
    let branch = git_output(&cwd, &["rev-parse", "--abbrev-ref", "HEAD"])
        .await
        .unwrap_or_else(|_| "(not a git repository)".to_string());
    let status = git_output(&cwd, &["status", "--short"])
        .await
        .unwrap_or_default();
    let stat = git_output(&cwd, &["diff", "--stat"])
        .await
        .unwrap_or_default();
    let cached = git_output(&cwd, &["diff", "--cached", "--stat"])
        .await
        .unwrap_or_default();
    let diff = git_output(&cwd, &["diff"]).await.unwrap_or_default();
    let mut lines = vec![
        format!("🔍 Diff review · `{branch}`"),
        format!("cwd: `{}`", cwd.display()),
    ];
    if !status.is_empty() {
        lines.push("status:".to_string());
        lines.push(format!("```\n{status}\n```"));
    }
    if !stat.is_empty() {
        lines.push("unstaged:".to_string());
        lines.push(format!("```\n{stat}\n```"));
    }
    if !cached.is_empty() {
        lines.push("staged:".to_string());
        lines.push(format!("```\n{cached}\n```"));
    }
    if diff.trim().is_empty() {
        lines.push(larkline_i18n::localize_text(locale, "没有未暂存的 diff。"));
    } else {
        let (shown, truncated) = truncate_output(&diff, DIFF_LIMIT);
        lines.push("diff:".to_string());
        lines.push(format!("```diff\n{shown}\n```"));
        if truncated {
            lines.push(larkline_i18n::localize_text(
                locale,
                "（diff 较长，已截断；完整内容请在工作机运行 `git diff`。）",
            ));
        }
    }
    if !diff.trim().is_empty() {
        let _ = bridge
            .transport
            .send_file(
                &message.chat_id.0,
                "larkline.diff".to_string(),
                diff.clone().into_bytes(),
            )
            .await;
    }
    let reply = lines.join("\n");
    let card = bridge.cards.panel_card(&PanelCardInput {
        locale,
        title: "Diff review",
        markdown: &reply,
        buttons: &[],
    });
    CommandOutcome::reply(reply).with_card(card)
}

async fn detect_tool_command(kind: &str, cwd: &Path) -> Option<(String, Vec<String>)> {
    if cwd.join("Cargo.toml").exists() {
        return Some(match kind {
            "test" => ("cargo".to_string(), vec!["test".to_string()]),
            "build" => ("cargo".to_string(), vec!["build".to_string()]),
            "lint" => (
                "cargo".to_string(),
                vec!["clippy".to_string(), "--all-targets".to_string()],
            ),
            _ => return None,
        });
    }
    let package_path = cwd.join("package.json");
    if package_path.exists() {
        let package = tokio::fs::read_to_string(&package_path)
            .await
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok());
        let scripts = package
            .as_ref()
            .and_then(|value| value.get("scripts"))
            .and_then(|value| value.as_object());
        let has_script = |name: &str| {
            scripts
                .map(|scripts| scripts.contains_key(name))
                .unwrap_or(false)
        };
        let script = match kind {
            "test" => "test",
            "build" => "build",
            "lint" => "lint",
            _ => return None,
        };
        if has_script(script) {
            return Some((
                "npm".to_string(),
                vec!["run".to_string(), script.to_string()],
            ));
        }
        if kind == "test" {
            return Some(("npm".to_string(), vec!["test".to_string()]));
        }
    }
    if cwd.join("pyproject.toml").exists() {
        return Some(match kind {
            "test" => ("pytest".to_string(), Vec::new()),
            "build" => (
                "python3".to_string(),
                vec!["-m".to_string(), "build".to_string()],
            ),
            "lint" => ("ruff".to_string(), vec!["check".to_string()]),
            _ => return None,
        });
    }
    if cwd.join("go.mod").exists() {
        return Some(match kind {
            "test" => (
                "go".to_string(),
                vec!["test".to_string(), "./...".to_string()],
            ),
            "build" => (
                "go".to_string(),
                vec!["build".to_string(), "./...".to_string()],
            ),
            "lint" => (
                "go".to_string(),
                vec!["vet".to_string(), "./...".to_string()],
            ),
            _ => return None,
        });
    }
    None
}

fn tool_stop_button(
    tokens: &Arc<dyn crate::ports::callback::CallbackTokenPort>,
    scope: &str,
) -> PanelCardButton {
    PanelCardButton::new(
        "停止",
        serde_json::json!({
            "__bridge_cb": true,
            "action": "tool_stop",
            "scope": scope,
            "token": tokens.sign(scope, "tool_stop"),
        }),
        "danger",
    )
}

#[allow(clippy::too_many_arguments)]
fn render_tool_card(
    cards: &Arc<dyn crate::ports::cards::CardRenderer>,
    tokens: &Arc<dyn crate::ports::callback::CallbackTokenPort>,
    scope: &str,
    kind: &str,
    display: &str,
    status: &str,
    body: &str,
    running: bool,
    locale: larkline_i18n::DisplayLocale,
) -> crate::domain::card::RenderedCard {
    let status = larkline_i18n::localize_text(locale, status);
    let mut markdown = format!(
        "**{kind}** `{display}`\n{}：{status}\n",
        larkline_i18n::localize_text(locale, "状态")
    );
    if !body.trim().is_empty() {
        markdown.push_str("```\n");
        markdown.push_str(body.trim());
        markdown.push_str("\n```");
    }
    let buttons = if running {
        vec![tool_stop_button(tokens, scope)]
    } else {
        Vec::new()
    };
    let title = format!("{kind} · {display}");
    cards.panel_card(&PanelCardInput {
        locale,
        title: &title,
        markdown: &markdown,
        buttons: &buttons,
    })
}

async fn read_tool_pipe<R: AsyncReadExt + Unpin>(mut reader: R, buffer: Arc<StdMutex<String>>) {
    let mut chunk = [0u8; 4096];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(count) => {
                let text = String::from_utf8_lossy(&chunk[..count]);
                let mut guard = buffer.lock().unwrap_or_else(|error| error.into_inner());
                guard.push_str(&text);
                if guard.chars().count() > OUTPUT_LIMIT * 3 {
                    let tail: String = guard
                        .chars()
                        .rev()
                        .take(OUTPUT_LIMIT * 2)
                        .collect::<String>()
                        .chars()
                        .rev()
                        .collect();
                    *guard = tail;
                }
            }
        }
    }
}

async fn handle_tool_command(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    kind: &str,
) -> CommandOutcome {
    let scope = scope_key(message);
    if bridge
        .tool_runs
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .contains_key(&scope)
    {
        return CommandOutcome::reply("当前会话已有本地命令运行中，请先点击停止或等待完成。");
    }
    let effective = bridge.resolve_effective_settings(&scope, false).await;
    let cwd = effective.cwd;
    let Some((program, args)) = detect_tool_command(kind, &cwd).await else {
        return CommandOutcome::reply(format!(
            "未在 `{}` 识别到 {} 命令。支持 Cargo、npm scripts、pyproject/pytest、go.mod。",
            cwd.display(),
            kind
        ));
    };
    let display = format!("{program} {}", args.join(" ")).trim().to_string();
    let transport = Arc::clone(&bridge.transport);
    let cards = Arc::clone(&bridge.cards);
    let tokens: Arc<dyn crate::ports::callback::CallbackTokenPort> = Arc::clone(&bridge.tokens);
    let scope_clone = scope.clone();
    let chat_id = message.chat_id.0.clone();
    let source = message.message_id.0.clone();
    let kind = kind.to_string();
    let locale = bridge.display_locale_for_scope(&scope).await;
    let initial = render_tool_card(
        &cards,
        &tokens,
        &scope,
        &kind,
        &display,
        "运行中",
        "",
        true,
        locale,
    );
    let initial_id = crate::application::reply::send_card(
        &*transport,
        &scope,
        &chat_id,
        Some(&source),
        &initial,
    )
    .await
    .ok()
    .map(|id| id.0);
    let tool_runs = Arc::clone(&bridge.tool_runs);
    let finished = Arc::new(AtomicBool::new(false));
    let finished_for_task = Arc::clone(&finished);
    let kind_for_task = kind.clone();
    let display_for_task = display.clone();
    let handle = tokio::spawn(async move {
        let kind = kind_for_task;
        let display = display_for_task;
        let locale = locale;
        let mut message_id = initial_id;
        let mut child = match TokioCommand::new(&program)
            .args(&args)
            .current_dir(&cwd)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
        {
            Ok(child) => child,
            Err(error) => {
                let markdown = format!("启动失败：{error}");
                let card = render_tool_card(
                    &cards,
                    &tokens,
                    &scope_clone,
                    &kind,
                    &display,
                    "失败",
                    &markdown,
                    false,
                    locale,
                );
                if let Some(id) = message_id.as_deref() {
                    let _ = transport.update_card_message(id, &card).await;
                } else {
                    let _ = crate::application::reply::send_card(
                        &*transport,
                        &scope_clone,
                        &chat_id,
                        Some(&source),
                        &card,
                    )
                    .await;
                }
                finished_for_task.store(true, Ordering::SeqCst);
                tool_runs
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .remove(&scope_clone);
                return;
            }
        };
        let stdout_buf = Arc::new(StdMutex::new(String::new()));
        let stderr_buf = Arc::new(StdMutex::new(String::new()));
        let stdout_reader = child
            .stdout
            .take()
            .map(|pipe| tokio::spawn(read_tool_pipe(pipe, stdout_buf.clone())));
        let stderr_reader = child
            .stderr
            .take()
            .map(|pipe| tokio::spawn(read_tool_pipe(pipe, stderr_buf.clone())));
        let started = Instant::now();
        let mut last_update = Instant::now();
        let final_status;
        let mut timed_out = false;
        loop {
            let status = child.try_wait().ok().flatten();
            if last_update.elapsed() >= Duration::from_millis(700) || status.is_some() {
                let output = {
                    let stdout = stdout_buf
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .clone();
                    let stderr = stderr_buf
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .clone();
                    if stderr.trim().is_empty() {
                        stdout
                    } else if stdout.trim().is_empty() {
                        stderr
                    } else {
                        format!("{stdout}\n{stderr}")
                    }
                };
                let (shown, _) = truncate_output(output.trim(), OUTPUT_LIMIT);
                let status_label = if status.is_some() {
                    "结束"
                } else if timed_out {
                    "超时"
                } else {
                    "运行中"
                };
                let card = render_tool_card(
                    &cards,
                    &tokens,
                    &scope_clone,
                    &kind,
                    &display,
                    status_label,
                    &shown,
                    status.is_none() && !timed_out,
                    locale,
                );
                if let Some(id) = message_id.as_deref() {
                    if transport.update_card_message(id, &card).await.is_err()
                        && let Ok(id) = crate::application::reply::send_card(
                            &*transport,
                            &scope_clone,
                            &chat_id,
                            Some(&source),
                            &card,
                        )
                        .await
                    {
                        message_id = Some(id.0);
                    }
                } else if let Ok(id) = crate::application::reply::send_card(
                    &*transport,
                    &scope_clone,
                    &chat_id,
                    Some(&source),
                    &card,
                )
                .await
                {
                    message_id = Some(id.0);
                }
                last_update = Instant::now();
            }
            if let Some(status) = status {
                final_status = Some(status);
                break;
            }
            if started.elapsed() > COMMAND_TIMEOUT {
                let _ = child.kill().await;
                timed_out = true;
                final_status = child.try_wait().ok().flatten();
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        if let Some(reader) = stdout_reader {
            let _ = tokio::time::timeout(Duration::from_secs(2), reader).await;
        }
        if let Some(reader) = stderr_reader {
            let _ = tokio::time::timeout(Duration::from_secs(2), reader).await;
        }
        let output = {
            let stdout = stdout_buf
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone();
            let stderr = stderr_buf
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone();
            if stderr.trim().is_empty() {
                stdout
            } else if stdout.trim().is_empty() {
                stderr
            } else {
                format!("{stdout}\n{stderr}")
            }
        };
        if !output.trim().is_empty() {
            let _ = transport
                .send_file(
                    &chat_id,
                    format!("larkline-{kind}.log"),
                    output.clone().into_bytes(),
                )
                .await;
        }
        let (shown, truncated) = truncate_output(output.trim(), OUTPUT_LIMIT);
        let (summary_status, label) = if timed_out {
            ("超时（10 分钟）", "⚠️")
        } else if final_status.as_ref().is_some_and(|status| status.success()) {
            ("完成", "✅")
        } else {
            ("失败", "❌")
        };
        let body = if truncated {
            format!("{shown}\n（输出较长，已截断；完整日志见附件。）")
        } else {
            shown
        };
        let status_line = final_status
            .as_ref()
            .map(|status| format!("{label} {summary_status} · {status}"))
            .unwrap_or_else(|| format!("{label} {summary_status}"));
        let card = render_tool_card(
            &cards,
            &tokens,
            &scope_clone,
            &kind,
            &display,
            &status_line,
            &body,
            false,
            locale,
        );
        if let Some(id) = message_id.as_deref() {
            let _ = transport.update_card_message(id, &card).await;
        } else {
            let _ = crate::application::reply::send_card(
                &*transport,
                &scope_clone,
                &chat_id,
                Some(&source),
                &card,
            )
            .await;
        }
        finished_for_task.store(true, Ordering::SeqCst);
        tool_runs
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&scope_clone);
    });
    bridge
        .tool_runs
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(scope.clone(), handle.abort_handle());
    if finished.load(Ordering::SeqCst) {
        bridge
            .tool_runs
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&scope);
    }
    CommandOutcome::reply(format!(
        "已提交 {kind}：`{display}`（日志卡片实时更新，完成后通知）。"
    ))
}

async fn handle_pr(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    args: &str,
) -> CommandOutcome {
    let scope = scope_key(message);
    let effective = bridge.resolve_effective_settings(&scope, false).await;
    let cwd = effective.cwd;
    let branch = match git_output(&cwd, &["rev-parse", "--abbrev-ref", "HEAD"]).await {
        Ok(branch) => branch,
        Err(error) => {
            return CommandOutcome::reply(format!("当前目录不是可用的 Git 仓库：{error}"));
        }
    };
    let remote = git_output(&cwd, &["remote"]).await.unwrap_or_default();
    if args.trim().is_empty() {
        let mut lines = vec![
            format!("PR · branch `{branch}`"),
            format!(
                "remotes: {}",
                if remote.is_empty() { "(none)" } else { &remote }
            ),
            "用法：`/pr create [title]`、`/pr view`、`/ci`".to_string(),
        ];
        if remote.trim().is_empty() {
            lines.push("没有配置 git remote，无法创建或查看 PR。".to_string());
        } else {
            lines.push(
                "可在工作机运行 `gh pr view` / `gh pr create`，或使用 `/pr create <title>`。"
                    .to_string(),
            );
        }
        return CommandOutcome::reply(lines.join("\n"));
    }
    if remote.trim().is_empty() {
        return CommandOutcome::reply("没有配置 git remote，无法执行 PR 操作。");
    }
    let gh_available = tokio::process::Command::new("gh")
        .arg("--version")
        .output()
        .await
        .map(|out| out.status.success())
        .unwrap_or(false);
    if !gh_available {
        return CommandOutcome::reply(
            "未找到 GitHub CLI `gh`；请在工作机安装并登录 `gh auth login`。",
        );
    }
    let parts: Vec<&str> = args.split_whitespace().collect();
    let (program, command_args) = match parts.first().copied() {
        Some("create") => {
            let title = parts[1..].join(" ");
            let mut args = vec!["pr".to_string(), "create".to_string(), "--fill".to_string()];
            if !title.is_empty() {
                args = vec![
                    "pr".to_string(),
                    "create".to_string(),
                    "--title".to_string(),
                    title,
                    "--body".to_string(),
                    "Created from larkline".to_string(),
                ];
            }
            ("gh".to_string(), args)
        }
        Some("view") => (
            "gh".to_string(),
            vec![
                "pr".to_string(),
                "view".to_string(),
                "--json".to_string(),
                "number,title,state,url".to_string(),
            ],
        ),
        _ => return CommandOutcome::reply("用法：`/pr create [title]` 或 `/pr view`"),
    };
    match tokio::time::timeout(
        Duration::from_secs(60),
        tokio::process::Command::new(&program)
            .args(&command_args)
            .current_dir(&cwd)
            .output(),
    )
    .await
    {
        Ok(Ok(output)) if output.status.success() => {
            let text = format!(
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout).trim(),
                String::from_utf8_lossy(&output.stderr).trim()
            );
            CommandOutcome::reply(format!(
                "PR 结果：\n{}",
                truncate_output(text.trim(), OUTPUT_LIMIT).0
            ))
        }
        Ok(Ok(output)) => CommandOutcome::reply(format!(
            "PR 命令失败：{}",
            truncate_output(String::from_utf8_lossy(&output.stderr).trim(), OUTPUT_LIMIT).0
        )),
        Ok(Err(error)) => CommandOutcome::reply(format!("PR 命令启动失败：{error}")),
        Err(_) => CommandOutcome::reply("PR 命令超时。"),
    }
}

async fn handle_ci(bridge: &Arc<CoreRuntime>, message: &InboundMessage) -> CommandOutcome {
    let scope = scope_key(message);
    let effective = bridge.resolve_effective_settings(&scope, false).await;
    let cwd = effective.cwd;
    let branch = match git_output(&cwd, &["rev-parse", "--abbrev-ref", "HEAD"]).await {
        Ok(branch) => branch,
        Err(error) => {
            return CommandOutcome::reply(format!("当前目录不是可用的 Git 仓库：{error}"));
        }
    };
    let gh_available = tokio::process::Command::new("gh")
        .arg("--version")
        .output()
        .await
        .map(|out| out.status.success())
        .unwrap_or(false);
    if !gh_available {
        return CommandOutcome::reply(
            "未找到 GitHub CLI `gh`，无法查看 CI 状态；请在工作机运行 `gh pr checks`。",
        );
    }
    match tokio::time::timeout(
        Duration::from_secs(60),
        tokio::process::Command::new("gh")
            .args(["pr", "checks"])
            .current_dir(&cwd)
            .output(),
    )
    .await
    {
        Ok(Ok(output)) => {
            let text = format!(
                "{} {}",
                String::from_utf8_lossy(&output.stdout).trim(),
                String::from_utf8_lossy(&output.stderr).trim()
            );
            CommandOutcome::reply(format!(
                "CI · `{branch}`\n{}",
                truncate_output(text.trim(), OUTPUT_LIMIT).0
            ))
        }
        Ok(Err(error)) => CommandOutcome::reply(format!("CI 查询启动失败：{error}")),
        Err(_) => CommandOutcome::reply("CI 查询超时。"),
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
    let locale = bridge.display_locale_for_scope(scope).await;
    let l = |s: String| larkline_i18n::localize_text(locale, &s);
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
                let _ = crate::application::reply::send_text(
                    &*transport,
                    &group_clone.scope,
                    &group_clone.chat_id,
                    group_clone.source_message_id.as_deref(),
                    larkline_i18n::localize_text(locale, &result),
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
                let _ = crate::application::reply::send_text(
                    &*transport,
                    &group_clone.scope,
                    &group_clone.chat_id,
                    group_clone.source_message_id.as_deref(),
                    larkline_i18n::localize_text(locale, &result),
                )
                .await;
            });
            Some(l(format!("已提交丢弃任务 `{task_id}`。")))
        }
        _ => None,
    }
}

async fn apply_task_result(
    executor: &Arc<crate::application::task::DriverTaskExecutor>,
    group: &ChatTaskGroup,
    task_id: &str,
) -> String {
    let state = match executor
        .status(&crate::ports::task::TaskId(task_id.to_string()))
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
    executor: &Arc<crate::application::task::DriverTaskExecutor>,
    group: &ChatTaskGroup,
    task_id: &str,
) -> String {
    let state = match executor
        .status(&crate::ports::task::TaskId(task_id.to_string()))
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

async fn handle_review(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    args: &str,
) -> CommandOutcome {
    let scope = scope_key(message);
    let effective = bridge.resolve_effective_settings(&scope, false).await;
    let cwd = effective.cwd.clone();
    let staged = args
        .split_whitespace()
        .any(|token| token.eq_ignore_ascii_case("--staged"));
    let (stat_args, diff_args): (&[&str], &[&str]) = if staged {
        (&["diff", "--cached", "--stat"], &["diff", "--cached"])
    } else {
        (&["diff", "HEAD", "--stat"], &["diff", "HEAD"])
    };
    let stat = match git_output(&cwd, stat_args).await {
        Ok(value) => value,
        Err(error) if !staged => {
            // A repository with no commits has no HEAD; fall back to the
            // working tree diff.
            match git_output(&cwd, &["diff"]).await {
                Ok(value) => value,
                Err(_) => {
                    return CommandOutcome::reply(format!(
                        "无法读取 Git 变更：{error}；请确认当前目录是 Git 仓库。"
                    ));
                }
            }
        }
        Err(error) => return CommandOutcome::reply(format!("无法读取 Git 变更：{error}")),
    };
    let diff = if staged {
        git_output(&cwd, diff_args).await.unwrap_or_default()
    } else {
        match git_output(&cwd, &["diff", "HEAD"]).await {
            Ok(value) => value,
            Err(_) => git_output(&cwd, &["diff"]).await.unwrap_or_default(),
        }
    };
    if stat.trim().is_empty() && diff.trim().is_empty() {
        return CommandOutcome::reply(if staged {
            "暂存区没有可审查的代码变更。"
        } else {
            "没有可审查的代码变更。"
        });
    }
    let goal = format!(
        "请审查当前{}的代码变更。\n\
         重点关注：正确性、回归风险、边界条件、并发/资源问题、测试缺口。\n\
         输出格式：先给结论，再按文件列出问题（file:line + 原因 + 建议修复）。\n\
         不要直接修改文件；只输出审查意见。\n\n\
         变更摘要：\n{}",
        if staged { "暂存区" } else { "工作区" },
        truncate_output(stat.trim(), 4000).0
    );
    let request = TaskPlanRequest {
        parent_session_id: SessionId::new(format!("chat:{scope}")),
        parent_turn_id: None,
        provider_id: ProviderId::from_agent_kind(effective.agent),
        workspace: cwd.clone(),
        goal: goal.clone(),
        worktree_isolated: false,
        max_tasks: 1,
    };
    let planner = SequentialTaskPlanner { max_tasks: 1 };
    let specs = match planner.plan(&request) {
        Ok(specs) => specs,
        Err(error) => return CommandOutcome::reply(format!("审查任务规划失败：{error}")),
    };
    let group = ChatTaskGroup {
        id: format!("task-{}", &uuid::Uuid::new_v4().to_string()[..8]),
        scope: scope.clone(),
        chat_id: message.chat_id.0.clone(),
        source_message_id: Some(message.message_id.0.clone()),
        goal: goal.clone(),
        agent: effective.agent,
        provider_id: ProviderId::from_agent_kind(effective.agent),
        cwd,
        worktree: false,
        max_tasks: 1,
        task_ids: Vec::new(),
        created_at: chrono::Utc::now().to_rfc3339(),
        card_message_id: None,
        profile_name: Some(bridge.profile_name.clone()),
        superseded_by: None,
    };
    match spawn_task_group(bridge, group, specs).await {
        Ok(group) => CommandOutcome::reply(format!(
            "已创建代码审查任务 `{}`（agent={}）。\n用 `/task show {}` 查看进度。",
            group.id,
            effective.agent.display_name(),
            group.id
        )),
        Err(error) => CommandOutcome::reply(format!("创建代码审查任务失败：{error}")),
    }
}

pub(super) async fn handle(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    command: &str,
    args: &str,
) -> Option<CommandOutcome> {
    let outcome = match command {
        "/task" => handle_task(bridge, message, args).await,
        "/review" => handle_review(bridge, message, args).await,
        "/diff" => handle_diff(bridge, message).await,
        "/project" => handle_project(bridge, message).await,
        "/test" => handle_tool_command(bridge, message, "test").await,
        "/build" => handle_tool_command(bridge, message, "build").await,
        "/lint" => handle_tool_command(bridge, message, "lint").await,
        "/pr" => handle_pr(bridge, message, args).await,
        "/ci" => handle_ci(bridge, message).await,
        _ => return None,
    };
    Some(outcome)
}

#[cfg(test)]
mod tests {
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
