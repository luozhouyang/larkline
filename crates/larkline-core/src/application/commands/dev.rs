//! Coding-workflow commands: `/task`, `/diff`, `/test`, `/build`, `/lint`,
//! `/project`, `/pr` and `/ci`.
//!
//! These are control-plane commands. They are intercepted by the bridge before
//! the message queue, so neither the command text nor the local command output
//! is ever added to an agent conversation. Only `/task <goal>` starts agent
//! work, through the explicit subagent task API.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use super::*;
use crate::application::chat_task::ChatTaskGroup;
use crate::application::presentation::cards::PanelCardInput;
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
    let mut states = Vec::with_capacity(group.task_ids.len());
    for id in &group.task_ids {
        if let Ok(state) = bridge.task_executor.status(id).await {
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
    for spec in specs {
        let state = bridge
            .task_executor
            .submit(spec)
            .await
            .map_err(|error| error.to_string())?;
        task_ids.push(state.id);
    }
    let mut group = group;
    group.task_ids = task_ids;
    bridge
        .task_groups
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(group.id.clone(), group.clone());

    let executor = Arc::clone(&bridge.task_executor);
    let transport = Arc::clone(&bridge.transport);
    let scope = group.scope.clone();
    let chat_id = group.chat_id.clone();
    let source = group.source_message_id.clone();
    let group_id = group.id.clone();
    let ids = group.task_ids.clone();
    tokio::spawn(async move {
        let mut states = Vec::with_capacity(ids.len());
        for id in ids {
            let state = executor
                .wait(&id)
                .await
                .unwrap_or_else(|error| AgentTaskState {
                    id: id.clone(),
                    parent_session_id: SessionId::new("unknown"),
                    agent_session_id: None,
                    provider_id: ProviderId::new("unknown"),
                    workspace: PathBuf::new(),
                    status: AgentTaskStatus::Failed,
                    result_summary: None,
                    error: Some(error.to_string()),
                });
            states.push(state);
        }
        let completed = states
            .iter()
            .filter(|state| state.status == AgentTaskStatus::Completed)
            .count();
        let failed = states
            .iter()
            .filter(|state| state.status == AgentTaskStatus::Failed)
            .count();
        let cancelled = states
            .iter()
            .filter(|state| state.status == AgentTaskStatus::Cancelled)
            .count();
        let header = if failed == 0 && cancelled == 0 {
            format!("✅ 任务 {group_id} 完成：{completed}/{}", states.len())
        } else {
            format!(
                "⚠️ 任务 {group_id} 结束：完成 {completed}，失败 {failed}，取消 {cancelled}，共 {}",
                states.len()
            )
        };
        let mut text = header;
        for state in states.iter().take(12) {
            text.push('\n');
            text.push_str(&format_task_state(state));
        }
        let _ = crate::application::reply::send_text(
            &*transport,
            &scope,
            &chat_id,
            source.as_deref(),
            text,
        )
        .await;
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
            let card = bridge.cards.panel_card(&PanelCardInput {
                title: "后台任务",
                markdown: &reply,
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
            let card = bridge.cards.panel_card(&PanelCardInput {
                title: "任务详情",
                markdown: &reply,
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
            let mut cancelled = 0usize;
            for id in &group.task_ids {
                if let Ok(state) = bridge.task_executor.cancel(id).await
                    && matches!(
                        state.status,
                        AgentTaskStatus::Cancelled | AgentTaskStatus::Completed
                    )
                {
                    cancelled += 1;
                }
            }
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
            let request = TaskPlanRequest {
                parent_session_id: SessionId::new(format!("chat:{scope}")),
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
            let specs = match planner.plan(&request) {
                Ok(specs) => specs,
                Err(error) => return CommandOutcome::reply(format!("重试规划失败：{error}")),
            };
            let mut fresh = ChatTaskGroup {
                task_ids: Vec::new(),
                created_at: chrono::Utc::now().to_rfc3339(),
                scope: scope.clone(),
                chat_id: message.chat_id.0.clone(),
                source_message_id: Some(message.message_id.0.clone()),
                ..group
            };
            match spawn_task_group(bridge, fresh.clone(), specs).await {
                Ok(_) => {
                    fresh.task_ids = bridge
                        .task_groups
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .get(&fresh.id)
                        .map(|group| group.task_ids.clone())
                        .unwrap_or_default();
                    CommandOutcome::reply(format!("已重新提交任务组 `{}`。", fresh.id))
                }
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
    let card = bridge.cards.panel_card(&PanelCardInput {
        title: "项目上下文",
        markdown: &reply,
    });
    CommandOutcome::reply(reply).with_card(card)
}

async fn handle_diff(bridge: &Arc<CoreRuntime>, message: &InboundMessage) -> CommandOutcome {
    let scope = scope_key(message);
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
        lines.push("没有未暂存的 diff。".to_string());
    } else {
        let (shown, truncated) = truncate_output(&diff, DIFF_LIMIT);
        lines.push("diff:".to_string());
        lines.push(format!("```diff\n{shown}\n```"));
        if truncated {
            lines.push("（diff 较长，已截断；完整内容请在工作机运行 `git diff`。）".to_string());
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
        title: "Diff review",
        markdown: &reply,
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

async fn handle_tool_command(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    kind: &str,
) -> CommandOutcome {
    let scope = scope_key(message);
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
    let scope_clone = scope.clone();
    let chat_id = message.chat_id.0.clone();
    let source = message.message_id.0.clone();
    let kind = kind.to_string();
    let kind_for_task = kind.clone();
    let display_for_task = display.clone();
    tokio::spawn(async move {
        let kind = kind_for_task;
        let display = display_for_task;
        let result = tokio::time::timeout(
            COMMAND_TIMEOUT,
            tokio::process::Command::new(&program)
                .args(&args)
                .current_dir(&cwd)
                .output(),
        )
        .await;
        let text = match result {
            Ok(Ok(output)) => {
                let mut body = String::new();
                if !output.stdout.is_empty() {
                    body.push_str(&String::from_utf8_lossy(&output.stdout));
                }
                if !output.stderr.is_empty() {
                    if !body.is_empty() {
                        body.push('\n');
                    }
                    body.push_str(&String::from_utf8_lossy(&output.stderr));
                }
                let (shown, truncated) = truncate_output(body.trim(), OUTPUT_LIMIT);
                let status = if output.status.success() {
                    "✅".to_string()
                } else {
                    format!("❌ exit {status}", status = output.status)
                };
                let mut text = format!("{status} {kind} `{display}`\n```\n{shown}\n```");
                if truncated {
                    text.push_str("\n（输出较长，已截断。）");
                }
                text
            }
            Ok(Err(error)) => format!("❌ {kind} `{display}` 启动失败：{error}"),
            Err(_) => format!("⚠️ {kind} `{display}` 超时（10 分钟）。"),
        };
        let _ = crate::application::reply::send_text(
            &*transport,
            &scope_clone,
            &chat_id,
            Some(&source),
            text,
        )
        .await;
    });
    CommandOutcome::reply(format!(
        "已提交 {kind}：`{display}`（完成后在会话中通知）。"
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

pub(super) async fn handle(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    command: &str,
    args: &str,
) -> Option<CommandOutcome> {
    let outcome = match command {
        "/task" => handle_task(bridge, message, args).await,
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
