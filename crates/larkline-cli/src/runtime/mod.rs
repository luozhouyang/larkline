//! CLI composition root, platform event conversion and cross-context routing.

pub mod channel;
pub mod composition;
pub mod connection;
pub mod keepalive;
pub mod outbox;
pub mod router;
pub mod worktree;

pub use composition::{Runtime, build_runtime};
pub use router::RuntimeEventRouter;
