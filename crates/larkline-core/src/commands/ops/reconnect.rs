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

pub(crate) fn handle_reconnect(bridge: &Arc<CoreRuntime>, args: &str) -> CommandOutcome {
    let request = parse_reconnect(args);
    if bridge.request_reconnect() {
        let mut reply = String::from("已请求重连: 正在断开当前 WebSocket 并重新连接。");
        if request.wait {
            reply.push_str("\n（`--wait` 不阻塞本轮命令；请稍后用 `/doctor` 查看连接状态。）");
        }
        return CommandOutcome::reply(reply);
    }
    let mut reply = String::from(RECONNECT_UNAVAILABLE);
    if request.wait {
        reply.push_str("\n（`--wait` 在当前宿主中不生效：没有连接控制接口。）");
    }
    CommandOutcome::reply(reply)
}
