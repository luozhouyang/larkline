//! Application ports implemented by platform adapters and injected by the CLI.

pub mod callback;
pub mod chat;
pub mod owner;
pub mod platform;

pub use callback::CallbackVerifier;
pub use chat::{ChatInfo, ChatProvisionError, ChatProvisioner};
pub use owner::{AdminPolicy, OwnerDirectory, OwnerInfo};
pub use platform::{PlatformError, PlatformPort, PlatformStream};
