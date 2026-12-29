//! Expanded coding-agent command surface.
//!
//! Each submodule owns one coherent group of commands so the command router
//! stays small and provider-specific behavior stays behind the
//! [`AgentRuntime`] port.

use super::*;

pub(super) mod inspect;
pub(super) mod lifecycle;
pub(super) mod session_tools;

#[cfg(test)]
mod plan_tests;
#[cfg(test)]
mod tests;

/// Dispatch expanded commands owned by this module.
pub(super) async fn handle(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    command: &str,
    args: &str,
) -> Option<CommandOutcome> {
    match command {
        "/model" | "/models" => Some(session_tools::handle_model(bridge, message, args).await),
        "/effort" => Some(session_tools::handle_effort(bridge, message, args).await),
        "/context" => Some(session_tools::handle_context(bridge, message).await),
        "/usage" => Some(session_tools::handle_usage(bridge, message).await),
        "/compact" => Some(session_tools::handle_compact(bridge, message, args).await),
        "/permissions" => Some(inspect::handle_permissions(bridge, message).await),
        "/mcp" => Some(inspect::handle_mcp(bridge, message).await),
        "/skills" => Some(inspect::handle_skills(bridge, message).await),
        "/memory" => Some(inspect::handle_memory(bridge, message).await),
        "/agents" => Some(inspect::handle_agents(bridge, message, args).await),
        "/init" => Some(lifecycle::handle_init(bridge, message, args).await),
        "/export" => Some(lifecycle::handle_export(bridge, message, args).await),
        "/plan" => Some(lifecycle::handle_plan(bridge, message, args).await),
        "/fork" => Some(lifecycle::handle_fork(bridge, message).await),
        "/undo" => Some(lifecycle::handle_undo(bridge, message).await),
        _ => None,
    }
}
