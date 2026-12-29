//! Platform-agnostic command classification and parser rules.

use super::agent::{AgentCommand, parse_agent};
use super::session::{SessionCommand, parse_session};

/// Commands dispatched by the built-in command module.
pub fn is_owned_command(command: &str) -> bool {
    matches!(
        command,
        "/account"
            | "/agent"
            | "/cd"
            | "/clear"
            | "/doc"
            | "/doctor"
            | "/exit"
            | "/invite"
            | "/new"
            | "/ps"
            | "/reconnect"
            | "/remove"
            | "/reset"
            | "/resume"
            | "/session"
            | "/timeout"
            | "/ws"
            | "/task"
            | "/diff"
            | "/test"
            | "/build"
            | "/lint"
            | "/project"
            | "/pr"
            | "/ci"
            | "/lang"
            | "/model"
            | "/effort"
            | "/context"
            | "/usage"
            | "/compact"
            | "/review"
            | "/init"
            | "/permissions"
            | "/mcp"
            | "/skills"
            | "/memory"
            | "/export"
            | "/plan"
            | "/fork"
            | "/undo"
            | "/agents"
    )
}

/// Whether the dispatcher gates `command` as an admin command.
pub fn is_admin_command(command: &str) -> bool {
    matches!(
        command,
        "/account"
            | "/cd"
            | "/doctor"
            | "/exit"
            | "/invite"
            | "/ps"
            | "/reconnect"
            | "/remove"
            | "/ws"
    )
}

/// Canonical spelling for command aliases (`/work` -> `/ws`).
pub fn canonical_command(command: &str) -> &str {
    match command {
        "/work" => "/ws",
        "/language" => "/lang",
        "/models" => "/model",
        other => other,
    }
}
/// Whether a handled command should keep the scope's pending queue.
pub fn preserves_pending(command: &str, args: &str) -> bool {
    match command {
        "/session" => matches!(
            parse_session(args),
            SessionCommand::Show
                | SessionCommand::Model(_)
                | SessionCommand::Effort(_)
                | SessionCommand::Usage
        ),
        "/agent" => !matches!(parse_agent(args), AgentCommand::Use(_)),
        "/diff" | "/project" | "/pr" | "/ci" => true,
        "/task" => {
            let trimmed = args.trim();
            trimmed.is_empty()
                || trimmed == "list"
                || trimmed.starts_with("show ")
                || trimmed.starts_with("cancel ")
                || trimmed.starts_with("retry ")
        }
        // `/resume` intentionally interrupts the live run via
        // `interrupt_scope` without dropping queued messages; queued work
        // should continue in the resumed session.
        "/resume" => true,
        "/test" | "/build" | "/lint" => true,
        "/lang" | "/language" => true,
        "/model" | "/models" | "/effort" | "/context" | "/usage" => true,
        "/permissions" | "/mcp" | "/skills" | "/memory" | "/export" | "/agents" => true,
        "/compact" => true,
        "/plan" if args.trim().is_empty() || args.trim().eq_ignore_ascii_case("show") => true,
        _ => false,
    }
}
