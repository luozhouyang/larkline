use super::*;
use super::{provider_stats, usage_line};
pub(crate) async fn handle_usage(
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
