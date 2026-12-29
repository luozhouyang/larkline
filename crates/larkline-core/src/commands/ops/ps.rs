use super::*;
// ---------------------------------------------------------------------------
// /ps
// ---------------------------------------------------------------------------

pub(crate) fn handle_ps(bridge: &Arc<CoreRuntime>) -> CommandOutcome {
    let active = bridge.active_scope_list();
    let queued = bridge.queued_scope_list();
    let queue: BTreeMap<&str, usize> = queued
        .iter()
        .map(|(scope, count)| (scope.as_str(), *count))
        .collect();
    let limiter = bridge.run_limiter();
    let profile = bridge.profile_name.clone();

    let mut lines = vec![
        format!("🧭 Bridge 运行状态（profile: {profile}）"),
        String::new(),
        format!("运行槽：{}/{} active", limiter.active(), limiter.cap()),
        bridge.metrics.format_line(),
    ];

    if active.is_empty() && queued.is_empty() {
        lines.push("当前没有正在运行或排队的任务。".to_string());
    } else if !active.is_empty() {
        lines.push(String::new());
        lines.push("活动运行：".to_string());
        for scope in &active {
            lines.push(format!(
                "- `{scope}`（排队 {} 条）",
                queue.get(scope.as_str()).copied().unwrap_or(0)
            ));
        }
    }

    let idle: Vec<&(String, usize)> = queued
        .iter()
        .filter(|(scope, _)| !active.iter().any(|active_scope| active_scope == scope))
        .collect();
    if !idle.is_empty() {
        lines.push(String::new());
        lines.push("排队中（尚未运行）：".to_string());
        for (scope, count) in idle {
            lines.push(format!("- `{scope}`：{count} 条"));
        }
    }

    lines.push(String::new());
    lines.push("用 `/stop <scope>` 中断指定运行（需管理员）。".to_string());
    lines.push(
        "本构建不支持从聊天内关闭进程；请在工作机执行 `larkline ps` / `larkline kill <id|#>`。"
            .to_string(),
    );
    CommandOutcome::reply(lines.join("\n"))
}
