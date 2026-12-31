use super::*;
use larkline_kernel::domain::PermissionDecision;
use larkline_kernel::domain::message::InboundMessage;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::Notify;
use tokio::task::AbortHandle;

pub(crate) struct ActiveRun {
    pub(crate) id: u64,
    pub(crate) abort: AbortHandle,
    pub(crate) interrupt: Option<Arc<RunInterrupt>>,
    pub(crate) interactions: Option<Arc<RunInteractions>>,
}

/// Card click payload delivered from a platform callback to the live run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InteractionDecision {
    Permission {
        request_id: String,
        decision: PermissionDecision,
        provider_option_id: Option<String>,
        by: String,
    },
    Question {
        request_id: String,
        question_index: usize,
        option_index: usize,
        submit: bool,
        texts: Vec<String>,
        by: String,
    },
}

/// Channel registered in `active` so card callbacks can reach the run loop.
pub(crate) struct RunInteractions {
    pub(crate) operator: String,
    pub(crate) tx: tokio::sync::mpsc::UnboundedSender<InteractionDecision>,
}

/// Per-run cooperative stop signal.
///
/// `/stop` and the card stop button flip the flag and wake the run loop, so
/// the run can kill its agent child, keep the partial answer and run
/// [`CoreRuntime::finalize`] (terminal card / partial text). The abort handle stays
/// as a watchdog for a finalize that does not make progress.
#[derive(Debug, Default)]
pub(crate) struct RunInterrupt {
    requested: AtomicBool,
    notify: Notify,
}

impl RunInterrupt {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub(crate) fn request(&self) {
        self.requested.store(true, Ordering::SeqCst);
        // `notify_one` stores a permit when the run loop has not registered a
        // waiter yet, so a stop that races the wait preamble can never be lost
        // (`notify_waiters` would only wake already-registered waiters).
        self.notify.notify_one();
    }

    pub(crate) fn is_requested(&self) -> bool {
        self.requested.load(Ordering::SeqCst)
    }

    /// Resolve once an interrupt was requested (including before this call).
    pub(crate) async fn wait(&self) {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_requested() {
                return;
            }
            notified.await;
        }
    }
}

/// A batch that owns a global run slot and may be spawned.
///
/// Held under the pending lock between `take_due` and registration in
/// `active`, so `/stop` can never observe a half-started run.
pub(crate) struct ClaimedBatch {
    pub(crate) scope: String,
    pub(crate) batch: Vec<InboundMessage>,
    pub(crate) permit: RunPermit,
}

/// Result of asking the pending queue for the next runnable batch.
pub(crate) enum BatchClaim {
    /// A due batch (and a slot) is ready.
    Claimed(ClaimedBatch),
    /// Nothing has finished its quiet window yet.
    NoDueBatch,
    /// A batch is due, but every global run slot is in use. The batch stays
    /// queued and the driver waits for a slot release.
    AtCapacity,
}

/// Result of [`CoreRuntime::start_due_batch`], consumed by the queue driver.
pub(crate) enum BatchStart {
    Started,
    NoDueBatch,
    AtCapacity,
}

/// Clears the queue block when a run ends, including an abort (`/stop`) that
/// never reaches the end of the spawned future. Also owns the global run slot:
/// the permit is dropped *before* `finish_run` so a waking driver sees the
/// freed capacity (declaration order alone would make that fragile).
pub(crate) struct RunGuard {
    pub(crate) bridge: Arc<CoreRuntime>,
    pub(crate) scope: String,
    pub(crate) id: u64,
    pub(crate) permit: Option<RunPermit>,
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        drop(self.permit.take());
        self.bridge.finish_run(&self.scope, self.id);
    }
}

/// Removes a non-IM (comment / meeting) run from [`CoreRuntime::active`].
///
/// Mirrors [`RunGuard`] for runs that acquire their global slot inside the
/// future: the future's drop releases the permit, then this guard removes the
/// active entry. Dropped on normal completion and on task abort (`/stop`).
pub(crate) struct TrackedRunGuard {
    pub(crate) bridge: Arc<CoreRuntime>,
    pub(crate) scope: String,
    pub(crate) id: u64,
}

impl Drop for TrackedRunGuard {
    fn drop(&mut self) {
        self.bridge.finish_run(&self.scope, self.id);
    }
}
