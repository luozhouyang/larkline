use super::git::git_output;
use super::task::spawn_task_group;
use super::truncate_output;
use super::*;
use crate::execution::task::SequentialTaskPlanner;
use larkline_contract::model::ChatTaskGroup;
use larkline_contract::ports::task::{TaskPlanRequest, TaskPlanner};
use larkline_kernel::domain::ids::SessionId;

#[derive(Debug, Default)]
struct ReviewOptions {
    staged: bool,
    base: Option<String>,
    target: Option<String>,
    security: bool,
    fix: bool,
    bad_flag: Option<String>,
}

fn parse_review_args(args: &str) -> ReviewOptions {
    let mut options = ReviewOptions::default();
    let mut parts = args.split_whitespace();
    while let Some(token) = parts.next() {
        match token {
            "--staged" => options.staged = true,
            "--security" => options.security = true,
            "--fix" => options.fix = true,
            "--base" => match parts.next() {
                Some(value) if !value.starts_with('-') => options.base = Some(value.to_string()),
                _ => options.bad_flag = Some("--base requires a git ref".to_string()),
            },
            value if value.starts_with('-') => {
                options.bad_flag = Some(value.to_string());
            }
            value => {
                if options.target.is_some() {
                    options.bad_flag = Some("only one review target is supported".to_string());
                } else {
                    options.target = Some(value.to_string());
                }
            }
        }
    }
    options
}

pub(crate) async fn handle_review(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    args: &str,
) -> CommandOutcome {
    let scope = scope_key(message);
    let locale = bridge.localizer_for_scope(&scope).await;
    let effective = bridge.resolve_effective_settings(&scope, false).await;
    let cwd = effective.cwd.clone();
    let options = parse_review_args(args);
    if let Some(problem) = options.bad_flag {
        return CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.coding.review.invalid_args",
            problem = problem
        ));
    }
    if options.staged && (options.base.is_some() || options.target.is_some()) {
        return CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.coding.review.invalid_args",
            problem = "--staged cannot be combined with --base or a target"
        ));
    }
    let (diff_args, stat_args, target_note): (Vec<String>, Vec<String>, String) = if options.staged
    {
        (
            vec!["diff".into(), "--cached".into()],
            vec!["diff".into(), "--cached".into(), "--stat".into()],
            "staged changes".to_string(),
        )
    } else if let Some(base) = options.base.as_deref() {
        (
            vec!["diff".into(), format!("{base}...HEAD")],
            vec!["diff".into(), format!("{base}...HEAD"), "--stat".into()],
            format!("base `{base}`"),
        )
    } else if let Some(target) = options.target.as_deref() {
        (
            vec!["diff".into(), format!("{target}...HEAD")],
            vec!["diff".into(), format!("{target}...HEAD"), "--stat".into()],
            format!("branch `{target}`"),
        )
    } else {
        (
            vec!["diff".into(), "HEAD".into()],
            vec!["diff".into(), "HEAD".into(), "--stat".into()],
            "working tree".to_string(),
        )
    };

    // PR number/URL target: use `gh pr diff` when available; otherwise treat
    // the target as a local git ref.
    let mut diff =
        if let Some(target) = options.target.as_deref().filter(|target| {
            target.chars().all(|ch| ch.is_ascii_digit()) || target.starts_with("http")
        }) {
            let output = tokio::time::timeout(
                std::time::Duration::from_secs(60),
                tokio::process::Command::new("gh")
                    .args(["pr", "diff", target])
                    .current_dir(&cwd)
                    .output(),
            )
            .await;
            match output {
                Ok(Ok(output)) if output.status.success() => {
                    String::from_utf8_lossy(&output.stdout).to_string()
                }
                _ => String::new(),
            }
        } else {
            String::new()
        };

    let stat = if !diff.is_empty() {
        format!("{} changed lines in selected PR diff", diff.lines().count())
    } else {
        let stat_refs: Vec<&str> = stat_args.iter().map(String::as_str).collect();
        match git_output(&cwd, &stat_refs).await {
            Ok(value) => value,
            Err(error) if !options.staged && options.base.is_none() && options.target.is_none() => {
                match git_output(&cwd, &["diff"]).await {
                    Ok(value) => value,
                    Err(_) => {
                        return CommandOutcome::reply(larkline_i18n::tr!(
                            locale,
                            "commands.coding.review.git_diff_failed_hint",
                            error = error
                        ));
                    }
                }
            }
            Err(error) => {
                return CommandOutcome::reply(larkline_i18n::tr!(
                    locale,
                    "commands.coding.review.git_diff_failed",
                    error = error
                ));
            }
        }
    };
    if diff.is_empty() {
        let refs: Vec<&str> = diff_args.iter().map(String::as_str).collect();
        diff = match git_output(&cwd, &refs).await {
            Ok(value) => value,
            Err(_) if !options.staged && options.base.is_none() && options.target.is_none() => {
                git_output(&cwd, &["diff"]).await.unwrap_or_default()
            }
            Err(_) => String::new(),
        };
    }
    if stat.trim().is_empty() && diff.trim().is_empty() {
        return CommandOutcome::reply(if options.staged {
            locale.t("commands.coding.review.no_staged_changes", &[])
        } else {
            locale.t("commands.coding.review.no_changes", &[])
        });
    }
    let scope_label = if options.security {
        "安全审查"
    } else {
        "代码审查"
    };
    let mut goals = vec![format!(
        "请审查当前变更（{target_note}）并给出{scope_label}。"
    )];
    if options.security {
        goals.push(
            "重点检查：认证/授权、注入、密钥泄露、路径/命令执行、依赖与供应链、越权与数据泄露。"
                .into(),
        );
    } else {
        goals.push("重点关注：正确性、回归风险、边界条件、并发/资源问题、测试缺口。".into());
    }
    if options.fix {
        goals.push("发现可确认的问题时请直接给出最小修复并验证；不要做无关重构。".into());
    } else {
        goals.push("不要直接修改文件；只输出审查意见。".into());
    }
    goals.push("输出格式：先给结论，再按文件列出问题（file:line + 原因 + 建议修复）。".into());
    goals.push(format!(
        "\n变更摘要：\n{}",
        truncate_output(stat.trim(), 4000).0
    ));
    if !diff.trim().is_empty() {
        goals.push(format!(
            "\n变更差异（截断）：\n{}",
            truncate_output(diff.trim(), 12_000).0
        ));
    }
    let goal = goals.join("\n");
    let permissions =
        crate::commands::task_run_permissions(bridge, &scope, &bridge.live_profile()).await;
    let request = TaskPlanRequest {
        parent_session_id: SessionId::new(format!("chat:{scope}")),
        parent_turn_id: None,
        provider_id: effective.agent,
        workspace: cwd.clone(),
        goal: goal.clone(),
        worktree_isolated: false,
        max_tasks: 1,
        display_locale: locale.locale(),
        permissions,
    };
    let planner = SequentialTaskPlanner { max_tasks: 1 };
    let specs = match planner.plan(&request) {
        Ok(specs) => specs,
        Err(error) => {
            return CommandOutcome::reply(larkline_i18n::tr!(
                locale,
                "commands.coding.review.plan_failed",
                error = error
            ));
        }
    };
    let group = ChatTaskGroup {
        id: format!("task-{}", &uuid::Uuid::new_v4().to_string()[..8]),
        scope: scope.clone(),
        chat_id: message.chat_id.0.clone(),
        source_message_id: Some(message.message_id.0.clone()),
        goal: goal.clone(),
        agent: effective.agent,
        provider_id: effective.agent,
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
        Ok(group) => CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.coding.review.task_created",
            id = group.id,
            agent = effective.agent.display_name()
        )),
        Err(error) => CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.coding.review.create_failed",
            error = error
        )),
    }
}

pub(crate) async fn handle_security_review(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    args: &str,
) -> CommandOutcome {
    let combined = format!("--security {args}");
    handle_review(bridge, message, combined.trim()).await
}
