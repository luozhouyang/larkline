//! Concurrent run-slot quota (platform-agnostic state machine).
//!
//! The bridge wraps this quota with a `tokio::sync::Notify` so waiters wake on
//! release or when `/config maxConcurrentRuns` raises the cap.

/// `getMaxConcurrentRuns` in the TypeScript config schema.
pub const MAX_CONCURRENT_RUNS: u32 = 50;

#[derive(Debug, Default)]
pub struct RunQuota {
    cap: usize,
    active: usize,
}

impl RunQuota {
    pub fn new(cap: u32) -> Self {
        Self {
            cap: clamp_cap(cap),
            active: 0,
        }
    }

    pub fn cap(&self) -> usize {
        self.cap
    }

    pub fn active(&self) -> usize {
        self.active
    }

    pub fn available(&self) -> usize {
        self.cap.saturating_sub(self.active)
    }

    pub fn try_acquire(&mut self) -> bool {
        if self.active >= self.cap {
            return false;
        }
        self.active += 1;
        true
    }

    pub fn release(&mut self) {
        self.active = self.active.saturating_sub(1);
    }

    /// Install a new cap (clamped). Returns `(changed, raised)`.
    pub fn set_cap(&mut self, cap: u32) -> (bool, bool) {
        let cap = clamp_cap(cap);
        if self.cap == cap {
            return (false, false);
        }
        let raised = cap > self.cap;
        self.cap = cap;
        (true, raised)
    }
}

fn clamp_cap(cap: u32) -> usize {
    cap.clamp(1, MAX_CONCURRENT_RUNS) as usize
}
