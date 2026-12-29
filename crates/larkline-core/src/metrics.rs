//! Structured in-process runtime metrics for diagnostics and `/ps`.
//!
//! Counters are lock-free and cheap enough to update on the event hot path.
//! They complement durable SQLite diagnostics (which describe stored state)
//! with liveness and throughput of this process.

use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

#[derive(Debug, Default)]
pub struct RuntimeMetrics {
    runs_started: AtomicU64,
    runs_completed: AtomicU64,
    runs_failed: AtomicU64,
    runs_cancelled: AtomicU64,
    duplicate_inbound: AtomicU64,
    durable_event_failures: AtomicU64,
    interactions_resolved: AtomicU64,
    outbox_enqueued: AtomicU64,
    outbox_dispatch_failures: AtomicU64,
    outbox_dead_letters: AtomicU64,
    retention_pruned_events: AtomicU64,
    transaction_failures: AtomicU64,
    cleanup_runs: AtomicU64,
    cleanup_deleted_rows: AtomicU64,
    cleanup_skipped_large_batches: AtomicU64,
    cleanup_skipped_lease: AtomicU64,
    wal_checkpoints: AtomicU64,
    wal_checkpoint_failures: AtomicU64,
    recovery_runs: AtomicU64,
    recovery_turns: AtomicU64,
    recovery_terminal_event_turns: AtomicU64,
    recovery_reconstructed_turns: AtomicU64,
    recovery_unknown_turns: AtomicU64,
    outbox_dead_letter_requeues: AtomicU64,
    outbox_dead_letter_purges: AtomicU64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeMetricsSnapshot {
    pub runs_started: u64,
    pub runs_completed: u64,
    pub runs_failed: u64,
    pub runs_cancelled: u64,
    pub duplicate_inbound: u64,
    pub durable_event_failures: u64,
    pub interactions_resolved: u64,
    pub outbox_enqueued: u64,
    pub outbox_dispatch_failures: u64,
    pub outbox_dead_letters: u64,
    pub retention_pruned_events: u64,
    pub transaction_failures: u64,
    pub cleanup_runs: u64,
    pub cleanup_deleted_rows: u64,
    pub cleanup_skipped_large_batches: u64,
    pub cleanup_skipped_lease: u64,
    pub wal_checkpoints: u64,
    pub wal_checkpoint_failures: u64,
    pub recovery_runs: u64,
    pub recovery_turns: u64,
    pub recovery_terminal_event_turns: u64,
    pub recovery_reconstructed_turns: u64,
    pub recovery_unknown_turns: u64,
    pub outbox_dead_letter_requeues: u64,
    pub outbox_dead_letter_purges: u64,
}

impl RuntimeMetrics {
    fn add(counter: &AtomicU64, value: u64) {
        counter.fetch_add(value, Ordering::Relaxed);
    }

    pub fn run_started(&self) {
        Self::add(&self.runs_started, 1);
    }

    pub fn run_finished(&self, status: larkline_kernel::domain::TurnStatus) {
        use larkline_kernel::domain::TurnStatus;
        match status {
            TurnStatus::Completed => Self::add(&self.runs_completed, 1),
            TurnStatus::Failed | TurnStatus::Unknown => Self::add(&self.runs_failed, 1),
            TurnStatus::Cancelled | TurnStatus::Interrupted => Self::add(&self.runs_cancelled, 1),
            _ => {}
        }
    }

    pub fn duplicate_inbound(&self) {
        Self::add(&self.duplicate_inbound, 1);
    }

    pub fn durable_event_failure(&self) {
        Self::add(&self.durable_event_failures, 1);
    }

    pub fn interaction_resolved(&self) {
        Self::add(&self.interactions_resolved, 1);
    }

    pub fn outbox_enqueued(&self) {
        Self::add(&self.outbox_enqueued, 1);
    }

    pub fn outbox_dispatch_failure(&self) {
        Self::add(&self.outbox_dispatch_failures, 1);
    }

    pub fn outbox_dead_letter(&self) {
        Self::add(&self.outbox_dead_letters, 1);
    }

    pub fn retention_pruned(&self, count: usize) {
        Self::add(&self.retention_pruned_events, count as u64);
    }

    pub fn transaction_failure(&self) {
        Self::add(&self.transaction_failures, 1);
    }

    pub fn cleanup_completed(&self, deleted_rows: usize) {
        Self::add(&self.cleanup_runs, 1);
        Self::add(&self.cleanup_deleted_rows, deleted_rows as u64);
    }

    pub fn cleanup_failed(&self) {
        Self::add(&self.transaction_failures, 1);
    }

    pub fn cleanup_skipped_large_batch(&self) {
        Self::add(&self.cleanup_skipped_large_batches, 1);
    }

    pub fn cleanup_skipped_lease(&self) {
        Self::add(&self.cleanup_skipped_lease, 1);
    }

    pub fn wal_checkpoint_success(&self) {
        Self::add(&self.wal_checkpoints, 1);
    }

    pub fn wal_checkpoint_failure(&self) {
        Self::add(&self.wal_checkpoints, 1);
        Self::add(&self.wal_checkpoint_failures, 1);
    }

    pub fn recovery_completed(&self, recovered_turns: usize) {
        Self::add(&self.recovery_runs, 1);
        Self::add(&self.recovery_turns, recovered_turns as u64);
    }

    pub fn recovery_outcome(
        &self,
        recovered_turns: usize,
        terminal_event_turns: usize,
        reconstructed_turns: usize,
        unknown_turns: usize,
    ) {
        self.recovery_completed(recovered_turns);
        Self::add(
            &self.recovery_terminal_event_turns,
            terminal_event_turns as u64,
        );
        Self::add(
            &self.recovery_reconstructed_turns,
            reconstructed_turns as u64,
        );
        Self::add(&self.recovery_unknown_turns, unknown_turns as u64);
    }

    pub fn outbox_dead_letter_requeued(&self) {
        Self::add(&self.outbox_dead_letter_requeues, 1);
    }

    pub fn outbox_dead_letter_purged(&self, count: usize) {
        Self::add(&self.outbox_dead_letter_purges, count as u64);
    }

    pub fn snapshot(&self) -> RuntimeMetricsSnapshot {
        RuntimeMetricsSnapshot {
            runs_started: self.runs_started.load(Ordering::Relaxed),
            runs_completed: self.runs_completed.load(Ordering::Relaxed),
            runs_failed: self.runs_failed.load(Ordering::Relaxed),
            runs_cancelled: self.runs_cancelled.load(Ordering::Relaxed),
            duplicate_inbound: self.duplicate_inbound.load(Ordering::Relaxed),
            durable_event_failures: self.durable_event_failures.load(Ordering::Relaxed),
            interactions_resolved: self.interactions_resolved.load(Ordering::Relaxed),
            outbox_enqueued: self.outbox_enqueued.load(Ordering::Relaxed),
            outbox_dispatch_failures: self.outbox_dispatch_failures.load(Ordering::Relaxed),
            outbox_dead_letters: self.outbox_dead_letters.load(Ordering::Relaxed),
            retention_pruned_events: self.retention_pruned_events.load(Ordering::Relaxed),
            transaction_failures: self.transaction_failures.load(Ordering::Relaxed),
            cleanup_runs: self.cleanup_runs.load(Ordering::Relaxed),
            cleanup_deleted_rows: self.cleanup_deleted_rows.load(Ordering::Relaxed),
            cleanup_skipped_large_batches: self
                .cleanup_skipped_large_batches
                .load(Ordering::Relaxed),
            cleanup_skipped_lease: self.cleanup_skipped_lease.load(Ordering::Relaxed),
            wal_checkpoints: self.wal_checkpoints.load(Ordering::Relaxed),
            wal_checkpoint_failures: self.wal_checkpoint_failures.load(Ordering::Relaxed),
            recovery_runs: self.recovery_runs.load(Ordering::Relaxed),
            recovery_turns: self.recovery_turns.load(Ordering::Relaxed),
            recovery_terminal_event_turns: self
                .recovery_terminal_event_turns
                .load(Ordering::Relaxed),
            recovery_reconstructed_turns: self.recovery_reconstructed_turns.load(Ordering::Relaxed),
            recovery_unknown_turns: self.recovery_unknown_turns.load(Ordering::Relaxed),
            outbox_dead_letter_requeues: self.outbox_dead_letter_requeues.load(Ordering::Relaxed),
            outbox_dead_letter_purges: self.outbox_dead_letter_purges.load(Ordering::Relaxed),
        }
    }

    pub fn format_line(&self) -> String {
        let snapshot = self.snapshot();
        format!(
            "metrics: runs={} (ok={} failed={} cancelled={}) duplicate_inbound={} durable_errors={} interactions_resolved={} outbox={} (dispatch_errors={} dead_letters={}) retention_pruned={} transaction_failures={} cleanup_runs={} cleanup_deleted={} cleanup_skipped_large={} cleanup_skipped_lease={} wal_checkpoints={} wal_checkpoint_failures={} recovery_runs={} recovery_turns={} recovery_terminal={} recovery_reconstructed={} recovery_unknown={} dead_letter_requeues={} dead_letter_purges={}",
            snapshot.runs_started,
            snapshot.runs_completed,
            snapshot.runs_failed,
            snapshot.runs_cancelled,
            snapshot.duplicate_inbound,
            snapshot.durable_event_failures,
            snapshot.interactions_resolved,
            snapshot.outbox_enqueued,
            snapshot.outbox_dispatch_failures,
            snapshot.outbox_dead_letters,
            snapshot.retention_pruned_events,
            snapshot.transaction_failures,
            snapshot.cleanup_runs,
            snapshot.cleanup_deleted_rows,
            snapshot.cleanup_skipped_large_batches,
            snapshot.cleanup_skipped_lease,
            snapshot.wal_checkpoints,
            snapshot.wal_checkpoint_failures,
            snapshot.recovery_runs,
            snapshot.recovery_turns,
            snapshot.recovery_terminal_event_turns,
            snapshot.recovery_reconstructed_turns,
            snapshot.recovery_unknown_turns,
            snapshot.outbox_dead_letter_requeues,
            snapshot.outbox_dead_letter_purges,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters_are_recorded_and_formatted() {
        let metrics = RuntimeMetrics::default();
        metrics.run_started();
        metrics.run_finished(larkline_kernel::domain::TurnStatus::Completed);
        metrics.run_finished(larkline_kernel::domain::TurnStatus::Failed);
        metrics.duplicate_inbound();
        metrics.interaction_resolved();
        metrics.outbox_enqueued();
        metrics.outbox_dispatch_failure();
        metrics.outbox_dead_letter();
        metrics.retention_pruned(3);
        metrics.transaction_failure();
        metrics.cleanup_completed(4);
        metrics.cleanup_skipped_large_batch();
        metrics.cleanup_skipped_lease();
        metrics.wal_checkpoint_success();
        metrics.wal_checkpoint_failure();
        metrics.recovery_outcome(2, 3, 1, 1);
        metrics.outbox_dead_letter_requeued();
        metrics.outbox_dead_letter_purged(2);
        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.runs_started, 1);
        assert_eq!(snapshot.runs_completed, 1);
        assert_eq!(snapshot.runs_failed, 1);
        assert_eq!(snapshot.duplicate_inbound, 1);
        assert_eq!(snapshot.interactions_resolved, 1);
        assert_eq!(snapshot.outbox_dead_letters, 1);
        assert_eq!(snapshot.retention_pruned_events, 3);
        assert_eq!(snapshot.transaction_failures, 1);
        assert_eq!(snapshot.cleanup_runs, 1);
        assert_eq!(snapshot.cleanup_deleted_rows, 4);
        assert_eq!(snapshot.cleanup_skipped_large_batches, 1);
        assert_eq!(snapshot.cleanup_skipped_lease, 1);
        assert_eq!(snapshot.wal_checkpoints, 2);
        assert_eq!(snapshot.wal_checkpoint_failures, 1);
        assert_eq!(snapshot.recovery_runs, 1);
        assert_eq!(snapshot.recovery_turns, 2);
        assert_eq!(snapshot.recovery_terminal_event_turns, 3);
        assert_eq!(snapshot.recovery_reconstructed_turns, 1);
        assert_eq!(snapshot.recovery_unknown_turns, 1);
        assert_eq!(snapshot.outbox_dead_letter_requeues, 1);
        assert_eq!(snapshot.outbox_dead_letter_purges, 2);
        let line = metrics.format_line();
        assert!(line.contains("runs=1"));
        assert!(line.contains("dead_letters=1"));
        assert!(line.contains("retention_pruned=3"));
        assert!(line.contains("transaction_failures=1"));
        assert!(line.contains("cleanup_runs=1"));
        assert!(line.contains("cleanup_deleted=4"));
        assert!(line.contains("cleanup_skipped_large=1"));
        assert!(line.contains("cleanup_skipped_lease=1"));
        assert!(line.contains("wal_checkpoints=2"));
        assert!(line.contains("wal_checkpoint_failures=1"));
        assert!(line.contains("recovery_runs=1"));
        assert!(line.contains("recovery_terminal=3"));
        assert!(line.contains("recovery_reconstructed=1"));
        assert!(line.contains("recovery_unknown=1"));
        assert!(line.contains("dead_letter_requeues=1"));
        assert!(line.contains("dead_letter_purges=2"));
    }
}
