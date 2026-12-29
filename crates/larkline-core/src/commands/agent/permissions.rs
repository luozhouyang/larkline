use super::*;
use larkline_kernel::domain::permission::RunPermissions;
pub(crate) async fn handle_permissions(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
) -> CommandOutcome {
    let _scope = scope_key(message);
    let profile = bridge.live_profile();
    let permissions = RunPermissions::from_profile(&profile);
    let pending = bridge
        .permissions
        .list_pending()
        .await
        .map(|items| items.len())
        .unwrap_or(0);
    let mut lines = vec![
        "🔐 当前运行权限（只读查看）".to_string(),
        format!("default access: {}", permissions.default_access.as_str()),
        format!("max access: {}", permissions.max_access.as_str()),
        format!(
            "effective access: {}",
            permissions.effective_access().as_str()
        ),
        format!("codex sandbox: {}", permissions.sandbox().as_str()),
        format!(
            "claude permission mode: {}",
            permissions.claude_permission_mode().as_str()
        ),
        format!("pending interactions: {pending}"),
        "修改策略请调整 profile 的 permissions/sandbox 配置；运行时工具审批仍通过交互卡片处理。"
            .to_string(),
    ];
    let audit = bridge.permissions.audit_events();
    if !audit.is_empty() {
        lines.push("最近决策:".to_string());
        for event in audit.iter().rev().take(5) {
            lines.push(format!(
                "- {} · {} · {} · {}{}",
                event.at.format("%Y-%m-%d %H:%M:%S UTC"),
                event.interaction_kind,
                event.action,
                event.result,
                event
                    .operator
                    .as_deref()
                    .map(|operator| format!(" · {operator}"))
                    .unwrap_or_default()
            ));
        }
    }
    CommandOutcome::reply(lines.join("\n"))
}
