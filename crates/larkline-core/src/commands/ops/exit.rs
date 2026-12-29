use super::*;
// ---------------------------------------------------------------------------
// /exit and /reconnect — process control guidance
// ---------------------------------------------------------------------------

pub(crate) async fn handle_exit(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    args: &str,
) -> CommandOutcome {
    let scope = scope_key(message);
    let locale = bridge.localizer_for_scope(&scope).await;
    match parse_exit_target(args) {
        None => {
            let unavailable = locale.t(EXIT_UNAVAILABLE_KEY, &[]);
            CommandOutcome::reply(larkline_i18n::tr!(
                locale,
                "commands.ops.exit_usage",
                unavailable = unavailable
            ))
        }
        Some(target) => CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.ops.exit_target_unavailable",
            target = target
        )),
    }
}

/// Pure `/reconnect` parser. `--wait` exists in the TS command; the request
/// is asynchronous, so the flag only changes the wording.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReconnectRequest {
    pub wait: bool,
}

pub fn parse_reconnect(args: &str) -> ReconnectRequest {
    ReconnectRequest {
        wait: args.split_whitespace().any(|token| token == "--wait"),
    }
}

/// Pure `/exit` parser: the target, or `None` for the usage reply.
pub fn parse_exit_target(args: &str) -> Option<String> {
    let target = args.trim();
    (!target.is_empty()).then(|| target.to_string())
}
