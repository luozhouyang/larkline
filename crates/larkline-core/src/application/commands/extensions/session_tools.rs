use std::sync::Arc;

use larkline_kernel::domain::agent_event::UsageInfo;

use crate::application::commands::session::{handle_session_effort, handle_session_model};
use crate::application::commands::{ADMIN_DENIED_REPLY, CommandOutcome};
use crate::application::run::{CoreRuntime, message_sender_id, scope_key};
use larkline_contract::ports::agent::SessionOperation;
use larkline_kernel::domain::message::InboundMessage;

async fn require_admin(bridge: &Arc<CoreRuntime>, message: &InboundMessage) -> bool {
    bridge
        .can_run_admin_command(message_sender_id(message))
        .await
}

pub(super) async fn handle_model(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    args: &str,
) -> CommandOutcome {
    let scope = scope_key(message);
    let trimmed = args.trim();
    if trimmed.is_empty() {
        let effective = bridge.resolve_effective_settings(&scope, false).await;
        let capabilities = bridge
            .agent_registry()
            .capabilities(effective.agent, Some(effective.cwd.as_path()))
            .await;
        let options = larkline_kernel::domain::capabilities::format_options(&capabilities.models);
        return CommandOutcome::reply(format!(
            "🧠 当前模型: {}\n可选: {options}\n用 `/model <模型|default>` 修改。",
            effective.model.as_deref().unwrap_or("跟随默认")
        ));
    }
    if !require_admin(bridge, message).await {
        return CommandOutcome::reply(ADMIN_DENIED_REPLY);
    }
    handle_session_model(bridge, &scope, trimmed).await
}

pub(super) async fn handle_effort(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    args: &str,
) -> CommandOutcome {
    let scope = scope_key(message);
    let trimmed = args.trim();
    if trimmed.is_empty() {
        let effective = bridge.resolve_effective_settings(&scope, false).await;
        let capabilities = bridge
            .agent_registry()
            .capabilities(effective.agent, Some(effective.cwd.as_path()))
            .await;
        let options = larkline_kernel::domain::capabilities::format_options(&capabilities.efforts);
        return CommandOutcome::reply(format!(
            "⚙️ 当前思考强度: {}\n可选: {options}\n用 `/effort <强度|default>` 修改。",
            effective.effort.as_deref().unwrap_or("跟随默认")
        ));
    }
    if !require_admin(bridge, message).await {
        return CommandOutcome::reply(ADMIN_DENIED_REPLY);
    }
    handle_session_effort(bridge, &scope, trimmed).await
}

fn usage_line(usage: &UsageInfo) -> String {
    let mut parts = Vec::new();
    if let Some(value) = usage.input_tokens {
        parts.push(format!("输入 {value}"));
    }
    if let Some(value) = usage.output_tokens {
        parts.push(format!("输出 {value}"));
    }
    if let Some(value) = usage.cached_input_tokens {
        parts.push(format!("缓存 {value}"));
    }
    if let Some(value) = usage.reasoning_output_tokens {
        parts.push(format!("推理 {value}"));
    }
    if let Some(value) = usage.cost_usd {
        parts.push(format!("费用 ${value:.4}"));
    }
    if parts.is_empty() {
        "无".to_string()
    } else {
        parts.join(" · ")
    }
}

async fn latest_session_id(
    bridge: &Arc<CoreRuntime>,
    scope: &str,
    agent: crate::config::AgentKind,
    cwd: &str,
) -> Option<String> {
    bridge
        .sessions
        .raw(scope)
        .await
        .ok()
        .flatten()
        .and_then(|entry| entry.resume_for_agent(agent, cwd).map(str::to_string))
}

async fn provider_stats(
    bridge: &Arc<CoreRuntime>,
    scope: &str,
    agent: crate::config::AgentKind,
    cwd: &std::path::Path,
    model: Option<&str>,
) -> Option<larkline_contract::ports::agent::SessionOperationOutcome> {
    let cwd_text = cwd.to_string_lossy();
    let session_id = latest_session_id(bridge, scope, agent, &cwd_text).await?;
    bridge
        .agent_registry()
        .session_operation(
            agent,
            cwd,
            Some(&session_id),
            model,
            SessionOperation::GetStats,
        )
        .await
        .ok()
}

pub(super) async fn handle_context(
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

pub(super) async fn handle_usage(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
) -> CommandOutcome {
    let scope = scope_key(message);
    let effective = bridge.resolve_effective_settings(&scope, false).await;
    let stats = provider_stats(
        bridge,
        &scope,
        effective.agent,
        effective.cwd.as_path(),
        effective.model.as_deref(),
    )
    .await;
    let usage = stats
        .as_ref()
        .and_then(|value| value.usage.clone())
        .or_else(|| bridge.scope_usage(&scope));
    let Some(usage) = usage else {
        return CommandOutcome::reply(
            "📊 当前会话暂无用量数据。provider 可能尚未报告 usage，或本会话还没有完成一次运行。"
                .to_string(),
        );
    };
    let total = usage
        .input_tokens
        .unwrap_or(0)
        .saturating_add(usage.output_tokens.unwrap_or(0));
    CommandOutcome::reply(format!(
        "📊 最近一次运行用量\n{}\n总 token: {total}",
        usage_line(&usage)
    ))
}

pub(super) async fn handle_compact(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    args: &str,
) -> CommandOutcome {
    let scope = scope_key(message);
    if bridge.is_scope_active(&scope) {
        return CommandOutcome::reply(
            "当前有任务运行，请先 `/stop` 或等待完成后执行 `/compact`。".to_string(),
        );
    }
    let effective = bridge.resolve_effective_settings(&scope, false).await;
    let cwd_text = effective.cwd.to_string_lossy().to_string();
    let Some(session_id) = latest_session_id(bridge, &scope, effective.agent, &cwd_text).await
    else {
        return CommandOutcome::reply(
            "当前会话还没有可压缩的 provider session；请先发送一条消息。".to_string(),
        );
    };
    let instructions = (!args.trim().is_empty()).then(|| args.trim().to_string());
    match bridge
        .agent_registry()
        .session_operation(
            effective.agent,
            effective.cwd.as_path(),
            Some(&session_id),
            effective.model.as_deref(),
            SessionOperation::Compact { instructions },
        )
        .await
    {
        Ok(outcome) => CommandOutcome::reply(format!(
            "✅ {}\n继续在当前会话发送消息即可。",
            outcome.message
        )),
        Err(error)
            if error.kind == Some(larkline_kernel::domain::AgentErrorKind::Unsupported)
                || error.message.to_ascii_lowercase().contains("unsupported") =>
        {
            CommandOutcome::reply(format!(
                "⚠️ {} 当前 transport 不支持 bridge 侧 `/compact`。\n可改用 `/clear` 开始新上下文；当前会话设置和目录会保留。",
                effective.agent.display_name()
            ))
        }
        Err(error) => CommandOutcome::reply(format!("压缩失败：{}", error.message)),
    }
}

fn short_session_id(id: &str) -> String {
    let short: String = id.chars().take(8).collect();
    format!("{short}…")
}
