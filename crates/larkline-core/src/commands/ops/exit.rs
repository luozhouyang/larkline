use super::*;
// ---------------------------------------------------------------------------
// /exit and /reconnect — process control guidance
// ---------------------------------------------------------------------------

pub(crate) fn handle_exit(args: &str) -> CommandOutcome {
    match parse_exit_target(args) {
        None => CommandOutcome::reply(format!("用法：`/exit <id|#>`\n\n{EXIT_UNAVAILABLE}")),
        Some(target) => CommandOutcome::reply(format!(
            "⚠️ 当前构建不能从聊天内关闭进程 `{target}`。\n\
             请在工作机上执行 `larkline kill {target}`（先用 `larkline ps` 查看），\
             或 `larkline stop` 停止托管服务。"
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
