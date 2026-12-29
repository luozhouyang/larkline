use super::*;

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

pub(crate) async fn handle_reconnect(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    args: &str,
) -> CommandOutcome {
    let scope = scope_key(message);
    let locale = bridge.localizer_for_scope(&scope).await;
    let request = parse_reconnect(args);
    if bridge.request_reconnect() {
        let mut reply = locale.t("commands.ops.reconnect_requested", &[]);
        if request.wait {
            reply.push('\n');
            reply.push_str(&locale.t("commands.ops.reconnect_wait_note", &[]));
        }
        return CommandOutcome::reply(reply);
    }
    let mut reply = locale.t(RECONNECT_UNAVAILABLE_KEY, &[]);
    if request.wait {
        reply.push('\n');
        reply.push_str(&locale.t("commands.ops.reconnect_wait_unavailable", &[]));
    }
    CommandOutcome::reply(reply)
}
