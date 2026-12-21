//! Durable pending-queue snapshot types shared with repository ports.

/// Result of a load, including counts for the startup log.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PendingLoadStats {
    pub restored: usize,
    pub expired: usize,
    pub invalid: usize,
    /// The file existed but could not be parsed (treated as empty).
    pub corrupt: bool,
}

/// Result of a load: the per-scope batches plus what happened to the rest.
#[derive(Debug)]
pub struct LoadedPending<T> {
    pub scopes: Vec<(String, Vec<T>)>,
    pub stats: PendingLoadStats,
}

impl<T> Default for LoadedPending<T> {
    fn default() -> Self {
        Self {
            scopes: Vec::new(),
            stats: PendingLoadStats::default(),
        }
    }
}
