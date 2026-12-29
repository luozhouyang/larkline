use super::*;
use super::{latest_session_id, provider_stats, short_session_id, usage_line};
pub(crate) async fn handle_context(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
) -> CommandOutcome {
    let scope = scope_key(message);
    let effective = bridge.resolve_effective_settings(&scope, false).await;
    let cwd_text = effective.cwd.to_string_lossy().to_string();
    let session_id = latest_session_id(bridge, &scope, effective.agent, &cwd_text).await;
    let capabilities = bridge
        .agent_registry()
        .capabilities(effective.agent, Some(effective.cwd.as_path()))
        .await;
    let stats = provider_stats(
        bridge,
        &scope,
        effective.agent,
        effective.cwd.as_path(),
        effective.model.as_deref(),
    )
    .await;
    let context_used = stats.as_ref().and_then(|value| value.context_used);
    let context_size = stats.as_ref().and_then(|value| value.context_size);
    let usage = stats
        .as_ref()
        .and_then(|value| value.usage.clone())
        .or_else(|| bridge.scope_usage(&scope));
    let mut lines = vec![
        "📐 当前上下文".to_string(),
        format!("agent: {}", effective.agent.display_name()),
        format!("cwd: {}", effective.cwd.display()),
        format!(
            "session: {}",
            session_id
                .as_deref()
                .map(short_session_id)
                .unwrap_or_else(|| "无".to_string())
        ),
        format!(
            "model: {} / effort: {}",
            effective.model.as_deref().unwrap_or("跟随默认"),
            effective.effort.as_deref().unwrap_or("跟随默认")
        ),
        format!(
            "plan mode: {}",
            if bridge.plan_mode_enabled(&scope) {
                "on（只读规划）"
            } else {
                "off"
            }
        ),
    ];
    match (context_used, context_size) {
        (Some(used), Some(size)) => lines.push(format!(
            "context: {used} / {size} tokens ({:.1}%)",
            if size == 0 {
                0.0
            } else {
                used as f64 * 100.0 / size as f64
            }
        )),
        (Some(used), None) => lines.push(format!("context: {used} tokens")),
        _ => lines
            .push("context: provider 未上报窗口用量（可用 `/usage` 查看最近运行用量）".to_string()),
    }
    if let Some(usage) = usage.as_ref() {
        lines.push(format!("最近用量: {}", usage_line(usage)));
    } else {
        lines.push("最近用量: 暂无数据".to_string());
    }
    lines.push(format!(
        "provider 能力: usage={}, session_resume={}, thinking={}",
        if capabilities.usage { "yes" } else { "no" },
        if capabilities.session_resume {
            "yes"
        } else {
            "no"
        },
        if capabilities.thinking.is_available() {
            "supported"
        } else {
            "unsupported"
        }
    ));
    CommandOutcome::reply(lines.join("\n"))
}
