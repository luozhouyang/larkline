//! Platform-agnostic command classification and parser rules, backed by the
//! single [`super::registry`] declaration table.

use super::registry;

/// Commands known to the bridge command layer (including inline chat
/// commands whose handlers live in [`crate::chat`]).
pub fn is_owned_command(command: &str) -> bool {
    registry::is_owned(command)
}

/// Whether the dispatcher gates `command` unconditionally as an admin command.
pub fn is_admin_command(command: &str) -> bool {
    registry::is_unconditional_admin(command)
}

/// Canonical spelling for command aliases (`/work` -> `/ws`).
pub fn canonical_command(command: &str) -> &str {
    registry::canonical(command)
}

/// Whether a handled command should keep the scope's pending queue.
pub fn preserves_pending(command: &str, args: &str) -> bool {
    registry::preserves_pending(command, args)
}

pub fn specs() -> &'static [registry::CommandSpec] {
    registry::COMMANDS
}
