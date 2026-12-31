//! Workspace concurrency policy and leased access.
//!
//! Writes from two agent runs to the same canonical workspace can corrupt each
//! other's files. [`WorkspaceLeaseManager`] makes the chosen policy explicit:
//! existing deployments may allow parallel sessions, while stricter modes
//! serialize writes or let reads run in parallel while excluding writers.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use tokio::sync::Notify;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WorkspaceConcurrencyPolicy {
    /// Backward-compatible behavior: independent runs may share a workspace.
    AllowParallel,
    /// Arbitrary concurrent readers; a writer requires exclusive access.
    #[default]
    ReadParallelWriteExclusive,
    /// Even readers are serialized; useful for providers that mutate state on open.
    SerializeAll,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceAccess {
    Read,
    Write,
}

#[derive(Debug, Default)]
struct GateState {
    readers: usize,
    writer: bool,
}

#[derive(Debug)]
struct WorkspaceGate {
    state: Mutex<GateState>,
    notify: Notify,
}

impl WorkspaceGate {
    fn new() -> Self {
        Self {
            state: Mutex::new(GateState::default()),
            notify: Notify::new(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, GateState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// One granted workspace access lease. Dropping it releases the slot.
#[derive(Debug)]
pub struct WorkspaceLease {
    gate: Arc<WorkspaceGate>,
    access: WorkspaceAccess,
}

impl Drop for WorkspaceLease {
    fn drop(&mut self) {
        let mut state = self.gate.lock();
        match self.access {
            WorkspaceAccess::Read => state.readers = state.readers.saturating_sub(1),
            WorkspaceAccess::Write => state.writer = false,
        }
        drop(state);
        self.gate.notify.notify_waiters();
    }
}

/// Canonical-path keyed lease manager shared by runs in one process.
#[derive(Debug, Clone)]
pub struct WorkspaceLeaseManager {
    policy: WorkspaceConcurrencyPolicy,
    gates: Arc<Mutex<HashMap<PathBuf, Arc<WorkspaceGate>>>>,
}

impl Default for WorkspaceLeaseManager {
    fn default() -> Self {
        Self::new(WorkspaceConcurrencyPolicy::default())
    }
}

impl WorkspaceLeaseManager {
    pub fn new(policy: WorkspaceConcurrencyPolicy) -> Self {
        Self {
            policy,
            gates: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn policy(&self) -> WorkspaceConcurrencyPolicy {
        self.policy
    }

    fn gate(&self, workspace: &Path) -> Arc<WorkspaceGate> {
        const MAX_CACHED_GATES: usize = 256;
        let key = std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
        let mut gates = self
            .gates
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(existing) = gates.get(&key) {
            return Arc::clone(existing);
        }
        if gates.len() >= MAX_CACHED_GATES {
            // Evict unreferenced gates (no active lease or waiter) to prevent
            // unbounded memory growth across ephemeral worktrees.
            gates.retain(|_, gate| Arc::strong_count(gate) > 1);
        }
        gates
            .entry(key)
            .or_insert_with(|| Arc::new(WorkspaceGate::new()))
            .clone()
    }

    /// Wait for access to `workspace` under the configured policy.
    pub async fn acquire(
        &self,
        workspace: impl AsRef<Path>,
        access: WorkspaceAccess,
    ) -> WorkspaceLease {
        if self.policy == WorkspaceConcurrencyPolicy::AllowParallel {
            // Still return a distinct gate so callers can inspect/drop uniformly.
            return WorkspaceLease {
                gate: Arc::new(WorkspaceGate::new()),
                access,
            };
        }
        let gate = self.gate(workspace.as_ref());
        loop {
            // Pin and register on `Notify` BEFORE checking the lock so a
            // concurrent `WorkspaceLease::drop -> notify_waiters()` cannot be
            // lost between releasing the lock and polling `notified.await`.
            let notified = gate.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut state = gate.lock();
                let allowed = match (self.policy, access) {
                    (WorkspaceConcurrencyPolicy::AllowParallel, _) => true,
                    (WorkspaceConcurrencyPolicy::SerializeAll, _) => {
                        state.readers == 0 && !state.writer
                    }
                    (
                        WorkspaceConcurrencyPolicy::ReadParallelWriteExclusive,
                        WorkspaceAccess::Read,
                    ) => !state.writer,
                    (
                        WorkspaceConcurrencyPolicy::ReadParallelWriteExclusive,
                        WorkspaceAccess::Write,
                    ) => state.readers == 0 && !state.writer,
                };
                if allowed {
                    match access {
                        WorkspaceAccess::Read => state.readers += 1,
                        WorkspaceAccess::Write => state.writer = true,
                    }
                    drop(state);
                    return WorkspaceLease {
                        gate: Arc::clone(&gate),
                        access,
                    };
                }
            }
            notified.await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn write_leases_serialize_and_reads_share_under_exclusive_policy() {
        let dir = tempfile::tempdir().unwrap();
        let manager =
            WorkspaceLeaseManager::new(WorkspaceConcurrencyPolicy::ReadParallelWriteExclusive);
        let read_a = manager.acquire(dir.path(), WorkspaceAccess::Read).await;
        let read_b = manager.acquire(dir.path(), WorkspaceAccess::Read).await;

        let manager_clone = manager.clone();
        let path = dir.path().to_path_buf();
        let mut writer =
            tokio::spawn(async move { manager_clone.acquire(path, WorkspaceAccess::Write).await });
        tokio::task::yield_now().await;
        assert!(!writer.is_finished(), "writer must wait for active readers");
        drop(read_a);
        assert!(
            !writer.is_finished(),
            "one reader still holds the workspace"
        );
        drop(read_b);
        let write = tokio::time::timeout(std::time::Duration::from_secs(1), &mut writer)
            .await
            .expect("writer acquires after readers release")
            .unwrap();
        drop(write);
    }

    #[tokio::test]
    async fn serialized_policy_excludes_concurrent_readers() {
        let dir = tempfile::tempdir().unwrap();
        let manager = WorkspaceLeaseManager::new(WorkspaceConcurrencyPolicy::SerializeAll);
        let first = manager.acquire(dir.path(), WorkspaceAccess::Read).await;
        let manager_clone = manager.clone();
        let path = dir.path().to_path_buf();
        let mut second =
            tokio::spawn(async move { manager_clone.acquire(path, WorkspaceAccess::Read).await });
        tokio::task::yield_now().await;
        assert!(!second.is_finished());
        drop(first);
        let lease = tokio::time::timeout(std::time::Duration::from_secs(1), &mut second)
            .await
            .unwrap()
            .unwrap();
        drop(lease);
    }

    #[tokio::test]
    async fn concurrent_readers_and_writers_never_lose_wakeup() {
        let dir = tempfile::tempdir().unwrap();
        let manager =
            WorkspaceLeaseManager::new(WorkspaceConcurrencyPolicy::ReadParallelWriteExclusive);
        let mut handles = Vec::new();
        for idx in 0..24usize {
            let manager = manager.clone();
            let path = dir.path().to_path_buf();
            let access = if idx % 3 == 0 {
                WorkspaceAccess::Write
            } else {
                WorkspaceAccess::Read
            };
            handles.push(tokio::spawn(async move {
                for _ in 0..5 {
                    let lease = manager.acquire(&path, access).await;
                    tokio::task::yield_now().await;
                    drop(lease);
                }
            }));
        }
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            for handle in handles {
                handle.await.unwrap();
            }
        })
        .await
        .expect("workspace lease waiters must never deadlock due to lost wakeups");
    }
}
