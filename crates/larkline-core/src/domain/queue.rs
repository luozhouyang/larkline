//! Pure pending-message queue rules.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueLimits {
    pub max_pending_per_scope: usize,
    pub max_message_age: Duration,
}

impl Default for QueueLimits {
    fn default() -> Self {
        Self {
            max_pending_per_scope: 100,
            max_message_age: Duration::from_secs(24 * 60 * 60),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingEntry<T> {
    pub message: T,
    pub queued_at: Instant,
    pub attempts: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueuePushOutcome {
    Enqueued { size: usize },
    Duplicate,
    Full,
    Expired,
}

#[derive(Debug, Default)]
pub struct PendingQueue<T> {
    entries: HashMap<String, VecDeque<PendingEntry<T>>>,
    seen: HashSet<String>,
    limits: QueueLimits,
}

impl<T> PendingQueue<T> {
    pub fn new(limits: QueueLimits) -> Self {
        Self {
            entries: HashMap::new(),
            seen: HashSet::new(),
            limits,
        }
    }

    pub fn len(&self, scope: &str) -> usize {
        self.entries.get(scope).map(VecDeque::len).unwrap_or(0)
    }

    pub fn is_empty(&self, scope: &str) -> bool {
        self.len(scope) == 0
    }

    pub fn push(
        &mut self,
        scope: &str,
        message_id: &str,
        message: T,
        now: Instant,
    ) -> QueuePushOutcome {
        if self.seen.contains(message_id) {
            return QueuePushOutcome::Duplicate;
        }
        let queue = self.entries.entry(scope.to_string()).or_default();
        if queue.len() >= self.limits.max_pending_per_scope {
            return QueuePushOutcome::Full;
        }
        self.seen.insert(message_id.to_string());
        queue.push_back(PendingEntry {
            message,
            queued_at: now,
            attempts: 0,
        });
        QueuePushOutcome::Enqueued { size: queue.len() }
    }

    pub fn pop_expired(&mut self, scope: &str, now: Instant) -> Vec<PendingEntry<T>> {
        let Some(queue) = self.entries.get_mut(scope) else {
            return Vec::new();
        };
        let mut expired = Vec::new();
        while let Some(front) = queue.front() {
            if now.duration_since(front.queued_at) >= self.limits.max_message_age {
                if let Some(entry) = queue.pop_front() {
                    expired.push(entry);
                }
            } else {
                break;
            }
        }
        expired
    }

    pub fn drain_scope(&mut self, scope: &str) -> Vec<T> {
        let Some(queue) = self.entries.remove(scope) else {
            return Vec::new();
        };
        self.seen.clear();
        queue.into_iter().map(|entry| entry.message).collect()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.seen.clear();
    }
}
