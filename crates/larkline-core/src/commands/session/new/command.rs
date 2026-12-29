use std::sync::Arc;

use larkline_kernel::domain::message::InboundMessage;

use crate::chat::{CoreRuntime, scope_key};
use crate::commands::{CommandEffect, CommandOutcome};

use super::{NewSessionRequest, new_session_context_from_message, parse_new_session_args};

/// Migration hint for the legacy `/new chat` compatibility alias.
const NEW_CHAT_ALIAS_NOTE: &str =
    "提示：`/new chat` 已迁移为 `/new`（保留兼容别名），后续请直接使用 `/new`。";

fn with_new_chat_note(reply: impl Into<String>, aliased: bool) -> String {
    let reply = reply.into();
    if !aliased {
        return reply;
    }
    if reply.is_empty() {
        NEW_CHAT_ALIAS_NOTE.to_string()
    } else {
        format!("{reply}\n{NEW_CHAT_ALIAS_NOTE}")
    }
}

/// `/new [群名] [--project ...] [--agent ...] [--model ...] [--effort ...]`.
///
/// With no arguments this opens the Task 6 two-step wizard card (the wizard
/// sends the card itself, so the command outcome is silent). With arguments
/// it validates and creates the new group chat directly; `create_new_session`
/// sends the success reply to the source chat, so success is silent here too.
/// Legacy `/new chat ...` is rewritten before parsing and appends a migration
/// hint to the reply.
pub(crate) async fn handle_new_session_command(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    args: &str,
) -> CommandOutcome {
    let aliased = new_chat_alias_args(args).is_some();
    let rewritten = new_chat_alias_args(args).unwrap_or(args.trim());
    let scope = scope_key(message);
    if rewritten.trim().is_empty() {
        let context = new_session_context_from_message(message);
        return match bridge.open_new_session_wizard(context).await {
            Ok(opened) => CommandOutcome::applied(
                with_new_chat_note("", aliased),
                CommandEffect::SessionWizardOpened {
                    scope,
                    request_id: opened.request_id,
                },
            ),
            Err(error) => CommandOutcome::reply(with_new_chat_note(error, aliased)),
        };
    }
    let parsed = match parse_new_session_args(rewritten) {
        Ok(parsed) => parsed,
        Err(error) => return CommandOutcome::reply(with_new_chat_note(error, aliased)),
    };
    let context = new_session_context_from_message(message);
    let request = NewSessionRequest::from_context(&context).with_args(parsed);
    match bridge.create_new_session(request).await {
        Ok(created) => CommandOutcome::applied(
            with_new_chat_note("", aliased),
            CommandEffect::SessionCreated {
                scope,
                chat_id: created.chat_id,
            },
        ),
        Err(error) => CommandOutcome::reply(with_new_chat_note(error, aliased)),
    }
}

/// Rewrite the legacy `/new chat ...` alias to `/new ...` argument text.
pub fn new_chat_alias_args(args: &str) -> Option<&str> {
    let trimmed = args.trim_start();
    let rest = trimmed.strip_prefix("chat")?;
    if rest.is_empty() {
        Some("")
    } else if rest.starts_with(char::is_whitespace) {
        Some(rest.trim_start())
    } else {
        None
    }
}
