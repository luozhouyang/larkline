//! Outbox dispatcher for at-least-once delivery of platform side effects.
//!
//! Larkline keeps platform API calls outside SQLite transactions. Instead,
//! application code enqueues an [`OutboxEntry`] (usually a Feishu card/message
//! update) in the same transaction as the state change, and this dispatcher
//! drains due entries later.
//!
//! ## Semantics
//!
//! * **At-least-once**: an entry is marked `sent` only *after* the transport
//!   reports success. A crash between delivery and `mark_sent` redelivers the
//!   entry.
//! * **Idempotency**: every delivery carries a stable
//!   [`outbox_idempotency_key`] derived from `(destination, aggregate_id,
//!   aggregate_version)`. Transports should use that key to suppress duplicate
//!   side effects. The outbox table's unique constraint on the same triple
//!   prevents duplicate enqueue.
//! * **Crash recovery**: a row left in `sending` by a crash between claim and
//!   `mark_sent`/`mark_retry` is treated as due again after
//!   [`OUTBOX_SENDING_TIMEOUT_SECS`](larkline_contract::model::durable::OUTBOX_SENDING_TIMEOUT_SECS)
//!   and atomically reclaimed by exactly one dispatcher.
//! * **Retry/backoff**: retryable failures schedule the next attempt with
//!   exponential backoff capped by the config. Permanent failures and entries
//!   that exhaust `max_attempts` move to `dead_letter`.
//! * **No external calls here**: the transport is injected; this module never
//!   talks to Feishu or any network API.
//! * **Clock injection**: tests advance a fake [`Clock`] instead of sleeping.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Duration as ChronoDuration, Utc};

use larkline_contract::ports::time::{Clock, SystemClock};

use crate::metrics::RuntimeMetrics;
use larkline_contract::model::durable::OutboxEntry;
use larkline_contract::ports::durable::OutboxRepository;
use larkline_contract::ports::repositories::RepositoryError;

/// Failure reported by an [`OutboxTransport`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboxTransportError {
    pub message: String,
    /// `true` when retrying later may succeed. Permanent errors skip retries
    /// and dead-letter the entry immediately.
    pub retryable: bool,
    /// Optional server or rate-limiter retry hint; the dispatcher schedules
    /// the next attempt at `max(retry_after, retry_delay(attempts))`.
    pub retry_after: Option<Duration>,
}

impl OutboxTransportError {
    pub fn retryable(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: true,
            retry_after: None,
        }
    }

    pub fn retryable_after(message: impl Into<String>, retry_after: Duration) -> Self {
        Self {
            message: message.into(),
            retryable: true,
            retry_after: Some(retry_after),
        }
    }

    pub fn permanent(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: false,
            retry_after: None,
        }
    }
}

impl std::fmt::Display for OutboxTransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for OutboxTransportError {}

impl From<String> for OutboxTransportError {
    fn from(value: String) -> Self {
        Self::retryable(value)
    }
}

impl From<&str> for OutboxTransportError {
    fn from(value: &str) -> Self {
        Self::retryable(value)
    }
}

/// Destination transport for outbox entries. Implementations adapt a single
/// destination (for example a Feishu chat/card endpoint) and must treat
/// `idempotency_key` as a deduplication key.
#[async_trait]
pub trait OutboxTransport: Send + Sync {
    async fn deliver(
        &self,
        entry: &OutboxEntry,
        idempotency_key: &str,
    ) -> Result<(), OutboxTransportError>;
}

/// Stable idempotency key for one outbox effect.
///
/// It matches the outbox table's unique `(destination, aggregate_id,
/// aggregate_version)` constraint, so retries of the same effect always carry
/// the same key and a transport can dedupe them.
pub fn outbox_idempotency_key(entry: &OutboxEntry) -> String {
    format!(
        "{}:{}:{}",
        entry.destination, entry.aggregate_id, entry.aggregate_version
    )
}

/// Retry, backoff and batching configuration for [`OutboxDispatcher`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboxDispatcherConfig {
    /// Maximum delivery attempts before an entry is dead-lettered.
    pub max_attempts: u32,
    /// Delay before the first retry; doubles for each subsequent failure.
    pub base_backoff: Duration,
    /// Upper bound for the computed backoff.
    pub max_backoff: Duration,
    /// Maximum entries fetched per dispatch batch.
    pub batch_size: usize,
}

impl Default for OutboxDispatcherConfig {
    fn default() -> Self {
        Self {
            max_attempts: 5,
            base_backoff: Duration::from_secs(2),
            max_backoff: Duration::from_secs(300),
            batch_size: 50,
        }
    }
}

impl OutboxDispatcherConfig {
    /// Deterministic exponential backoff for the `attempts`-th failed attempt
    /// (1-based). No jitter is applied so tests can assert exact schedules.
    pub fn retry_delay(&self, attempts: u32) -> Duration {
        let exponent = attempts.saturating_sub(1).min(31);
        let factor = 1u32.checked_shl(exponent).unwrap_or(u32::MAX);
        self.base_backoff
            .saturating_mul(factor)
            .min(self.max_backoff)
    }
}

/// Summary of one [`OutboxDispatcher::dispatch_due`] pass.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DispatchReport {
    /// Number of due entries fetched from the repository.
    pub due: usize,
    /// Entries delivered and marked `sent`.
    pub sent: usize,
    /// Entries rescheduled for a later attempt.
    pub retried: usize,
    /// Entries moved to `dead_letter`.
    pub dead_lettered: usize,
    /// Entries another worker claimed first (conditional `claim` returned
    /// `None`).
    pub skipped: usize,
}

/// Drains due outbox entries through an injected transport.
pub struct OutboxDispatcher {
    repository: Arc<dyn OutboxRepository>,
    transport: Arc<dyn OutboxTransport>,
    clock: Arc<dyn Clock>,
    config: OutboxDispatcherConfig,
    metrics: Option<Arc<RuntimeMetrics>>,
}

impl OutboxDispatcher {
    pub fn new(
        repository: Arc<dyn OutboxRepository>,
        transport: Arc<dyn OutboxTransport>,
        clock: Arc<dyn Clock>,
        config: OutboxDispatcherConfig,
    ) -> Self {
        let config = OutboxDispatcherConfig {
            max_attempts: config.max_attempts.max(1),
            base_backoff: config.base_backoff,
            max_backoff: config.max_backoff,
            batch_size: config.batch_size.max(1),
        };
        Self {
            repository,
            transport,
            clock,
            config,
            metrics: None,
        }
    }

    /// Attach process metrics so dead-letter transitions are observable.
    pub fn with_metrics(mut self, metrics: Arc<RuntimeMetrics>) -> Self {
        self.metrics = Some(metrics);
        self
    }

    /// Convenience constructor using the system clock.
    pub fn with_system_clock(
        repository: Arc<dyn OutboxRepository>,
        transport: Arc<dyn OutboxTransport>,
        config: OutboxDispatcherConfig,
    ) -> Self {
        Self::new(repository, transport, Arc::new(SystemClock), config)
    }

    pub fn config(&self) -> &OutboxDispatcherConfig {
        &self.config
    }

    /// Fetch up to `batch_size` due entries and attempt each once.
    ///
    /// Entries targeting the same destination are delivered sequentially to
    /// preserve chat ordering, while distinct destinations run concurrently
    /// (bounded) to avoid cross-chat head-of-line blocking. Each entry samples
    /// a fresh clock timestamp and uses lease-guarded state transitions so a
    /// slow worker can never overwrite an entry already reclaimed and settled
    /// by another worker.
    pub async fn dispatch_due(&self) -> Result<DispatchReport, RepositoryError> {
        let fetch_now = clock_now(self.clock.as_ref());
        let entries = self
            .repository
            .due(fetch_now, self.config.batch_size)
            .await?;
        let mut report = DispatchReport {
            due: entries.len(),
            ..DispatchReport::default()
        };
        if entries.is_empty() {
            return Ok(report);
        }

        // Group by destination preserving FIFO order within each destination.
        let mut groups: Vec<(String, Vec<OutboxEntry>)> = Vec::new();
        for entry in entries {
            if let Some((_, bucket)) = groups
                .iter_mut()
                .find(|(dest, _)| dest == &entry.destination)
            {
                bucket.push(entry);
            } else {
                groups.push((entry.destination.clone(), vec![entry]));
            }
        }

        if groups.len() == 1 {
            let bucket = groups.into_iter().next().unwrap().1;
            let partial = self.dispatch_destination_bucket(bucket).await?;
            report.sent += partial.sent;
            report.retried += partial.retried;
            report.dead_lettered += partial.dead_lettered;
            report.skipped += partial.skipped;
            return Ok(report);
        }

        let semaphore = Arc::new(tokio::sync::Semaphore::new(8));
        let mut join_set = tokio::task::JoinSet::new();
        for (_, bucket) in groups {
            let sem = Arc::clone(&semaphore);
            let repository = Arc::clone(&self.repository);
            let transport = Arc::clone(&self.transport);
            let clock = Arc::clone(&self.clock);
            let config = self.config.clone();
            let metrics = self.metrics.clone();
            join_set.spawn(async move {
                let _permit = sem.acquire_owned().await;
                let worker = OutboxDispatcher {
                    repository,
                    transport,
                    clock,
                    config,
                    metrics,
                };
                worker.dispatch_destination_bucket(bucket).await
            });
        }

        let mut first_error: Option<RepositoryError> = None;
        while let Some(joined) = join_set.join_next().await {
            match joined {
                Ok(Ok(partial)) => {
                    report.sent += partial.sent;
                    report.retried += partial.retried;
                    report.dead_lettered += partial.dead_lettered;
                    report.skipped += partial.skipped;
                }
                Ok(Err(error)) => {
                    if first_error.is_none() {
                        first_error = Some(error);
                    }
                }
                Err(join_err) => {
                    if first_error.is_none() {
                        first_error = Some(RepositoryError::new(format!(
                            "outbox worker join error: {join_err}"
                        )));
                    }
                }
            }
        }
        if let Some(error) = first_error {
            return Err(error);
        }
        Ok(report)
    }

    async fn dispatch_destination_bucket(
        &self,
        entries: Vec<OutboxEntry>,
    ) -> Result<DispatchReport, RepositoryError> {
        let mut report = DispatchReport::default();

        for entry in entries {
            let claim_now = clock_now(self.clock.as_ref());
            let Some(claimed) = self.repository.claim(&entry.id, claim_now).await? else {
                report.skipped += 1;
                continue;
            };
            let claimed_at = claimed.next_attempt_at;

            if claimed.attempts >= self.config.max_attempts {
                let updated = self
                    .repository
                    .mark_dead_letter_if_claimed(&claimed.id, claimed_at, "max attempts exceeded")
                    .await?;
                if updated {
                    if let Some(metrics) = &self.metrics {
                        metrics.outbox_dead_letter();
                    }
                    report.dead_lettered += 1;
                } else {
                    report.skipped += 1;
                }
                continue;
            }

            let key = outbox_idempotency_key(&claimed);
            match self.transport.deliver(&claimed, &key).await {
                Ok(()) => {
                    let done_now = clock_now(self.clock.as_ref());
                    let updated = self
                        .repository
                        .mark_sent_if_claimed(&claimed.id, claimed_at, done_now)
                        .await?;
                    if updated {
                        report.sent += 1;
                    } else {
                        report.skipped += 1;
                    }
                }
                Err(error) => {
                    let done_now = clock_now(self.clock.as_ref());
                    if let Some(metrics) = &self.metrics {
                        metrics.outbox_dispatch_failure();
                    }
                    let attempts = claimed.attempts.saturating_add(1);
                    if !error.retryable || attempts >= self.config.max_attempts {
                        let updated = self
                            .repository
                            .mark_dead_letter_if_claimed(&claimed.id, claimed_at, &error.message)
                            .await?;
                        if updated {
                            if let Some(metrics) = &self.metrics {
                                metrics.outbox_dead_letter();
                            }
                            report.dead_lettered += 1;
                        } else {
                            report.skipped += 1;
                        }
                    } else {
                        let base_delay = self.config.retry_delay(attempts);
                        let delay = error
                            .retry_after
                            .map_or(base_delay, |hint| hint.max(base_delay))
                            .min(self.config.max_backoff);
                        let next_attempt_at = done_now
                            + ChronoDuration::from_std(delay)
                                .unwrap_or_else(|_| ChronoDuration::zero());
                        let updated = self
                            .repository
                            .mark_retry_if_claimed(
                                &claimed.id,
                                claimed_at,
                                attempts,
                                next_attempt_at,
                                &error.message,
                            )
                            .await?;
                        if updated {
                            report.retried += 1;
                        } else {
                            report.skipped += 1;
                        }
                    }
                }
            }
        }

        Ok(report)
    }

    /// Alias for [`Self::dispatch_due`] for callers that run one pump pass.
    pub async fn dispatch_once(&self) -> Result<DispatchReport, RepositoryError> {
        self.dispatch_due().await
    }

    /// Requeue one dead-letter entry while recording the process metric.
    pub async fn requeue_dead_letter(
        &self,
        id: &str,
        now: DateTime<Utc>,
    ) -> Result<bool, RepositoryError> {
        let requeued = self.repository.requeue_dead_letter(id, now).await?;
        if requeued && let Some(metrics) = &self.metrics {
            metrics.outbox_dead_letter_requeued();
        }
        Ok(requeued)
    }

    /// Purge one or all dead-letter entries while recording the process metric.
    pub async fn purge_dead_letters(&self, id: Option<&str>) -> Result<usize, RepositoryError> {
        let purged = self.repository.purge_dead_letters(id).await?;
        if purged > 0
            && let Some(metrics) = &self.metrics
        {
            metrics.outbox_dead_letter_purged(purged);
        }
        Ok(purged)
    }

    /// Count entries that are currently due without claiming them.
    pub async fn due_count(&self) -> Result<usize, RepositoryError> {
        let now = clock_now(self.clock.as_ref());
        Ok(self.repository.due(now, usize::MAX).await?.len())
    }
}

fn clock_now(clock: &dyn Clock) -> DateTime<Utc> {
    DateTime::<Utc>::from_timestamp_millis(clock.now_ms())
        .unwrap_or_else(|| DateTime::<Utc>::from_timestamp_millis(0).expect("epoch is valid"))
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicI64, Ordering};

    use larkline_contract::model::durable::{OUTBOX_SENDING_TIMEOUT_SECS, OutboxStatus};

    use chrono::TimeZone;
    use larkline_kernel::domain::{ConversationScopeId, ProfileId};
    use serde_json::json;

    struct FakeClock {
        now_ms: AtomicI64,
    }

    impl FakeClock {
        fn new(ms: i64) -> Self {
            Self {
                now_ms: AtomicI64::new(ms),
            }
        }

        fn advance_ms(&self, delta_ms: i64) {
            self.now_ms.fetch_add(delta_ms, Ordering::SeqCst);
        }

        fn now(&self) -> DateTime<Utc> {
            Utc.timestamp_millis_opt(self.now_ms.load(Ordering::SeqCst))
                .single()
                .expect("valid fake clock")
        }
    }

    impl Clock for FakeClock {
        fn now_ms(&self) -> i64 {
            self.now_ms.load(Ordering::SeqCst)
        }
    }

    #[derive(Default)]
    struct MemoryOutbox {
        entries: Mutex<Vec<OutboxEntry>>,
    }

    impl MemoryOutbox {
        fn snapshot(&self, id: &str) -> OutboxEntry {
            self.entries
                .lock()
                .unwrap()
                .iter()
                .find(|entry| entry.id == id)
                .cloned()
                .expect("outbox entry exists")
        }
    }

    #[async_trait]
    impl OutboxRepository for MemoryOutbox {
        async fn enqueue(&self, entry: &OutboxEntry) -> Result<bool, RepositoryError> {
            let mut entries = self.entries.lock().unwrap();
            let duplicate = entries.iter().any(|existing| {
                existing.id == entry.id
                    || (existing.destination == entry.destination
                        && existing.aggregate_id == entry.aggregate_id
                        && existing.aggregate_version == entry.aggregate_version)
            });
            if duplicate {
                return Ok(false);
            }
            entries.push(entry.clone());
            Ok(true)
        }

        async fn get(&self, id: &str) -> Result<Option<OutboxEntry>, RepositoryError> {
            Ok(self
                .entries
                .lock()
                .unwrap()
                .iter()
                .find(|entry| entry.id == id)
                .cloned())
        }

        async fn due(
            &self,
            now: DateTime<Utc>,
            limit: usize,
        ) -> Result<Vec<OutboxEntry>, RepositoryError> {
            let mut entries: Vec<OutboxEntry> = self
                .entries
                .lock()
                .unwrap()
                .iter()
                .filter(|entry| entry.is_due(now))
                .cloned()
                .collect();
            entries
                .sort_by_key(|entry| (entry.next_attempt_at, entry.created_at, entry.id.clone()));
            entries.truncate(limit);
            Ok(entries)
        }

        async fn claim(
            &self,
            id: &str,
            now: DateTime<Utc>,
        ) -> Result<Option<OutboxEntry>, RepositoryError> {
            let mut entries = self.entries.lock().unwrap();
            let Some(entry) = entries.iter_mut().find(|entry| entry.id == id) else {
                return Ok(None);
            };
            if !entry.is_due(now) {
                return Ok(None);
            }
            entry.status = OutboxStatus::Sending;
            // Claim time drives stale-sending crash recovery.
            entry.next_attempt_at = Some(now);
            Ok(Some(entry.clone()))
        }

        async fn mark_sent(&self, id: &str, now: DateTime<Utc>) -> Result<(), RepositoryError> {
            let mut entries = self.entries.lock().unwrap();
            let entry = entries
                .iter_mut()
                .find(|entry| entry.id == id)
                .ok_or_else(|| RepositoryError::new("missing outbox entry"))?;
            entry.status = OutboxStatus::Sent;
            entry.sent_at = Some(now);
            entry.last_error = None;
            Ok(())
        }

        async fn mark_retry(
            &self,
            id: &str,
            attempts: u32,
            next_attempt_at: DateTime<Utc>,
            error: &str,
        ) -> Result<(), RepositoryError> {
            let mut entries = self.entries.lock().unwrap();
            let entry = entries
                .iter_mut()
                .find(|entry| entry.id == id)
                .ok_or_else(|| RepositoryError::new("missing outbox entry"))?;
            entry.status = OutboxStatus::Retry;
            entry.attempts = attempts;
            entry.next_attempt_at = Some(next_attempt_at);
            entry.last_error = Some(error.to_string());
            Ok(())
        }

        async fn mark_dead_letter(&self, id: &str, error: &str) -> Result<(), RepositoryError> {
            let mut entries = self.entries.lock().unwrap();
            let entry = entries
                .iter_mut()
                .find(|entry| entry.id == id)
                .ok_or_else(|| RepositoryError::new("missing outbox entry"))?;
            entry.status = OutboxStatus::DeadLetter;
            entry.last_error = Some(error.to_string());
            Ok(())
        }

        async fn mark_sent_if_claimed(
            &self,
            id: &str,
            claimed_at: Option<DateTime<Utc>>,
            now: DateTime<Utc>,
        ) -> Result<bool, RepositoryError> {
            let mut entries = self.entries.lock().unwrap();
            let Some(entry) = entries.iter_mut().find(|entry| entry.id == id) else {
                return Ok(false);
            };
            if entry.status != OutboxStatus::Sending
                || claimed_at.is_some_and(|ts| entry.next_attempt_at != Some(ts))
            {
                return Ok(false);
            }
            entry.status = OutboxStatus::Sent;
            entry.sent_at = Some(now);
            entry.last_error = None;
            Ok(true)
        }

        async fn mark_retry_if_claimed(
            &self,
            id: &str,
            claimed_at: Option<DateTime<Utc>>,
            attempts: u32,
            next_attempt_at: DateTime<Utc>,
            error: &str,
        ) -> Result<bool, RepositoryError> {
            let mut entries = self.entries.lock().unwrap();
            let Some(entry) = entries.iter_mut().find(|entry| entry.id == id) else {
                return Ok(false);
            };
            if entry.status != OutboxStatus::Sending
                || claimed_at.is_some_and(|ts| entry.next_attempt_at != Some(ts))
            {
                return Ok(false);
            }
            entry.status = OutboxStatus::Retry;
            entry.attempts = attempts;
            entry.next_attempt_at = Some(next_attempt_at);
            entry.last_error = Some(error.to_string());
            Ok(true)
        }

        async fn mark_dead_letter_if_claimed(
            &self,
            id: &str,
            claimed_at: Option<DateTime<Utc>>,
            error: &str,
        ) -> Result<bool, RepositoryError> {
            let mut entries = self.entries.lock().unwrap();
            let Some(entry) = entries.iter_mut().find(|entry| entry.id == id) else {
                return Ok(false);
            };
            if entry.status != OutboxStatus::Sending
                || claimed_at.is_some_and(|ts| entry.next_attempt_at != Some(ts))
            {
                return Ok(false);
            }
            entry.status = OutboxStatus::DeadLetter;
            entry.last_error = Some(error.to_string());
            Ok(true)
        }

        async fn pending_count(&self) -> Result<usize, RepositoryError> {
            Ok(self
                .entries
                .lock()
                .unwrap()
                .iter()
                .filter(|entry| {
                    matches!(
                        entry.status,
                        OutboxStatus::Pending | OutboxStatus::Retry | OutboxStatus::Sending
                    )
                })
                .count())
        }
    }

    struct FakeTransport {
        calls: Mutex<Vec<(String, String)>>,
        responses: Mutex<VecDeque<Result<(), OutboxTransportError>>>,
    }

    impl FakeTransport {
        fn new(responses: Vec<Result<(), OutboxTransportError>>) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                responses: Mutex::new(responses.into()),
            }
        }

        fn calls(&self) -> Vec<(String, String)> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl OutboxTransport for FakeTransport {
        async fn deliver(
            &self,
            entry: &OutboxEntry,
            idempotency_key: &str,
        ) -> Result<(), OutboxTransportError> {
            self.calls
                .lock()
                .unwrap()
                .push((entry.id.clone(), idempotency_key.to_string()));
            self.responses.lock().unwrap().pop_front().unwrap_or(Ok(()))
        }
    }

    fn entry(id: &str, created: DateTime<Utc>) -> OutboxEntry {
        OutboxEntry {
            id: id.to_string(),
            profile_id: ProfileId::new("bot"),
            conversation_id: Some(ConversationScopeId::new("oc_chat")),
            aggregate_id: "turn-1".to_string(),
            aggregate_version: 1,
            destination: "feishu:card".to_string(),
            payload: json!({"card": "update"}),
            status: OutboxStatus::Pending,
            attempts: 0,
            next_attempt_at: None,
            last_error: None,
            created_at: created,
            sent_at: None,
        }
    }

    #[tokio::test]
    async fn sends_due_entry_with_stable_idempotency_key() {
        let clock = Arc::new(FakeClock::new(1_000_000));
        let repo = Arc::new(MemoryOutbox::default());
        let created = clock.now();
        let item = entry("outbox-1", created);
        assert!(repo.enqueue(&item).await.unwrap());
        // Duplicate enqueue by unique triple is rejected.
        let mut duplicate = item.clone();
        duplicate.id = "outbox-2".to_string();
        assert!(!repo.enqueue(&duplicate).await.unwrap());

        let transport = Arc::new(FakeTransport::new(vec![Ok(())]));
        let dispatcher = OutboxDispatcher::new(
            repo.clone(),
            transport.clone(),
            clock.clone(),
            OutboxDispatcherConfig::default(),
        );
        let report = dispatcher.dispatch_due().await.unwrap();
        assert_eq!(
            report,
            DispatchReport {
                due: 1,
                sent: 1,
                retried: 0,
                dead_lettered: 0,
                skipped: 0,
            }
        );
        let stored = repo.snapshot("outbox-1");
        assert_eq!(stored.status, OutboxStatus::Sent);
        assert_eq!(stored.sent_at, Some(created));
        let calls = transport.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "outbox-1");
        assert_eq!(
            calls[0].1,
            outbox_idempotency_key(&item),
            "idempotency key must be stable across attempts"
        );
        assert_eq!(repo.pending_count().await.unwrap(), 0);
    }

    #[tokio::test]
    async fn retry_backoff_then_dead_letter_at_max_attempts() {
        let start_ms = 1_000_000;
        let clock = Arc::new(FakeClock::new(start_ms));
        let repo = Arc::new(MemoryOutbox::default());
        let item = entry("outbox-1", clock.now());
        repo.enqueue(&item).await.unwrap();

        let transport = Arc::new(FakeTransport::new(vec![
            Err(OutboxTransportError::retryable("temporary 1")),
            Err(OutboxTransportError::retryable("temporary 2")),
            Err(OutboxTransportError::retryable("temporary 3")),
        ]));
        let config = OutboxDispatcherConfig {
            max_attempts: 3,
            base_backoff: Duration::from_secs(10),
            max_backoff: Duration::from_secs(60),
            batch_size: 10,
        };
        let dispatcher = OutboxDispatcher::new(
            repo.clone(),
            transport.clone(),
            clock.clone(),
            config.clone(),
        );

        // First attempt fails and schedules retry in 10s.
        let report = dispatcher.dispatch_due().await.unwrap();
        assert_eq!(report.retried, 1);
        let stored = repo.snapshot("outbox-1");
        assert_eq!(stored.status, OutboxStatus::Retry);
        assert_eq!(stored.attempts, 1);
        assert_eq!(
            stored.next_attempt_at,
            Some(clock.now() + ChronoDuration::seconds(10))
        );

        // Not due immediately.
        let report = dispatcher.dispatch_due().await.unwrap();
        assert_eq!(report.due, 0);

        clock.advance_ms(10_000);
        let report = dispatcher.dispatch_due().await.unwrap();
        assert_eq!(report.retried, 1);
        let stored = repo.snapshot("outbox-1");
        assert_eq!(stored.attempts, 2);
        assert_eq!(
            stored.next_attempt_at,
            Some(clock.now() + ChronoDuration::seconds(20))
        );

        clock.advance_ms(20_000);
        let report = dispatcher.dispatch_due().await.unwrap();
        assert_eq!(report.dead_lettered, 1);
        let stored = repo.snapshot("outbox-1");
        assert_eq!(stored.status, OutboxStatus::DeadLetter);
        assert_eq!(stored.last_error.as_deref(), Some("temporary 3"));
        assert_eq!(transport.calls().len(), 3);

        // Same transport key was reused for every attempt.
        let calls = transport.calls();
        assert!(
            calls
                .iter()
                .all(|(_, key)| key == &outbox_idempotency_key(&item))
        );
        assert_eq!(config.retry_delay(1), Duration::from_secs(10));
        assert_eq!(config.retry_delay(2), Duration::from_secs(20));
        assert_eq!(config.retry_delay(5), Duration::from_secs(60));
    }

    #[tokio::test]
    async fn permanent_error_dead_letters_immediately() {
        let clock = Arc::new(FakeClock::new(1_000_000));
        let repo = Arc::new(MemoryOutbox::default());
        let item = entry("outbox-1", clock.now());
        repo.enqueue(&item).await.unwrap();

        let transport = Arc::new(FakeTransport::new(vec![Err(
            OutboxTransportError::permanent("bad destination"),
        )]));
        let dispatcher = OutboxDispatcher::new(
            repo.clone(),
            transport,
            clock,
            OutboxDispatcherConfig::default(),
        );
        let report = dispatcher.dispatch_due().await.unwrap();
        assert_eq!(report.dead_lettered, 1);
        assert_eq!(report.retried, 0);
        let stored = repo.snapshot("outbox-1");
        assert_eq!(stored.status, OutboxStatus::DeadLetter);
        assert_eq!(stored.last_error.as_deref(), Some("bad destination"));
    }

    #[tokio::test]
    async fn crash_between_claim_and_mark_recovers_with_same_idempotency_key() {
        let clock = Arc::new(FakeClock::new(1_000_000));
        let repo = Arc::new(MemoryOutbox::default());
        let item = entry("outbox-crash", clock.now());
        repo.enqueue(&item).await.unwrap();

        // Simulate a process crash after claim and before mark_sent/mark_retry.
        let claimed = repo.claim("outbox-crash", clock.now()).await.unwrap();
        assert_eq!(claimed.expect("claimed").status, OutboxStatus::Sending);
        assert!(repo.due(clock.now(), 10).await.unwrap().is_empty());

        // Still in flight before the stale timeout.
        clock.advance_ms((OUTBOX_SENDING_TIMEOUT_SECS - 1) * 1_000);
        assert!(repo.due(clock.now(), 10).await.unwrap().is_empty());

        // After the timeout the row is due again and redelivered.
        clock.advance_ms(1_000);
        let transport = Arc::new(FakeTransport::new(vec![Ok(())]));
        let dispatcher = OutboxDispatcher::new(
            repo.clone(),
            transport.clone(),
            clock.clone(),
            OutboxDispatcherConfig::default(),
        );
        let report = dispatcher.dispatch_due().await.unwrap();
        assert_eq!(
            report,
            DispatchReport {
                due: 1,
                sent: 1,
                retried: 0,
                dead_lettered: 0,
                skipped: 0,
            }
        );
        let stored = repo.snapshot("outbox-crash");
        assert_eq!(stored.status, OutboxStatus::Sent);
        assert_eq!(stored.sent_at, Some(clock.now()));
        let calls = transport.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].1, outbox_idempotency_key(&item));
    }

    #[tokio::test]
    async fn concurrent_claim_has_a_single_winner_including_stale_sending() {
        let clock = Arc::new(FakeClock::new(1_000_000));
        let repo = Arc::new(MemoryOutbox::default());
        repo.enqueue(&entry("outbox-1", clock.now())).await.unwrap();

        let now = clock.now();
        let (left, right) = tokio::join!(repo.claim("outbox-1", now), repo.claim("outbox-1", now),);
        let winners = usize::from(left.unwrap().is_some()) + usize::from(right.unwrap().is_some());
        assert_eq!(winners, 1, "only one concurrent claim may win");

        // Reclaim the stale row after the timeout; a concurrent second claim
        // at the same instant must still lose because claim time advances.
        clock.advance_ms(OUTBOX_SENDING_TIMEOUT_SECS * 1_000);
        let stale_now = clock.now();
        let (left, right) = tokio::join!(
            repo.claim("outbox-1", stale_now),
            repo.claim("outbox-1", stale_now),
        );
        let winners = usize::from(left.unwrap().is_some()) + usize::from(right.unwrap().is_some());
        assert_eq!(winners, 1, "only one stale reclaim may win");
        let stored = repo.snapshot("outbox-1");
        assert_eq!(stored.status, OutboxStatus::Sending);
        assert_eq!(stored.next_attempt_at, Some(stale_now));
    }

    #[tokio::test]
    async fn entries_with_exhausted_attempts_dead_letter_without_delivery() {
        let clock = Arc::new(FakeClock::new(1_000_000));
        let repo = Arc::new(MemoryOutbox::default());
        let mut item = entry("outbox-1", clock.now());
        item.status = OutboxStatus::Retry;
        item.attempts = 5;
        item.next_attempt_at = Some(clock.now());
        repo.enqueue(&item).await.unwrap();

        let transport = Arc::new(FakeTransport::default());
        let dispatcher = OutboxDispatcher::new(
            repo.clone(),
            transport.clone(),
            clock,
            OutboxDispatcherConfig {
                max_attempts: 5,
                ..OutboxDispatcherConfig::default()
            },
        );
        let report = dispatcher.dispatch_due().await.unwrap();
        assert_eq!(report.dead_lettered, 1);
        assert!(transport.calls().is_empty());
        assert_eq!(repo.snapshot("outbox-1").status, OutboxStatus::DeadLetter);
    }

    impl Default for FakeTransport {
        fn default() -> Self {
            Self::new(Vec::new())
        }
    }
}
