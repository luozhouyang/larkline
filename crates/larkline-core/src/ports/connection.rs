//! Connection-control port for the long-connection host.

use crate::domain::keepalive::ConnectionStatus;

/// Host-side live connection status and manual reconnect trigger.
///
/// The CLI long-connection runner injects an implementation so `/doctor` can
/// report the watchdog's view and `/reconnect` can bounce the socket without
/// restarting the OS service.
pub trait ConnectionControl: Send + Sync {
    fn connection_status(&self) -> Option<ConnectionStatus>;
    fn request_reconnect(&self);
}
