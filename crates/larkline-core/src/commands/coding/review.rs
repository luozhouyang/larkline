use super::git::git_output;
use super::task::spawn_task_group;
use super::truncate_output;
use super::*;
use crate::execution::task::SequentialTaskPlanner;
use larkline_contract::model::ChatTaskGroup;
use larkline_contract::ports::task::{TaskPlanRequest, TaskPlanner};
use larkline_kernel::domain::ids::{ProviderId, SessionId};

pub(crate) async fn handle_review(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    args: &str,
) -> CommandOutcome {
    let scope = scope_key(message);
    let locale = bridge.localizer_for_scope(&scope).await;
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
            locale.t("commands.coding.review.no_staged_changes", &[])
        } else {
            locale.t("commands.coding.review.no_changes", &[])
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
        display_locale: locale.locale(),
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
