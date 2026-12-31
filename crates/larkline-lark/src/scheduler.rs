//! Per-card update scheduling for streaming conversation views.
//!
//! The scheduler is transport-agnostic: it owns coalescing, priority, version
//! checks, per-card serialization, the ~8.5 minute rollover boundary and
//! retry/failure handoff, while the actual card creation/update is delegated
//! to [`CardApplier`]. It knows nothing about `AgentDriver`, ACP or the Feishu
//! SDK.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use larkline_contract::model::view_model::ConversationView;

/// Feishu force-finalizes a CardKit entity around ten minutes after creation.
/// Roll over well before that boundary so the final frame still lands.
pub const CARD_ROLLOVER_AGE: Duration = Duration::from_secs(8 * 60 + 30);

/// Stable identifier for one logical card (for example a session or turn).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CardKey(pub String);

impl CardKey {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<&str> for CardKey {
    fn from(value: &str) -> Self {
        Self(value.to_string())
    }
}

impl From<String> for CardKey {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl fmt::Display for CardKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Tunables for [`CardUpdateScheduler`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchedulerConfig {
    /// Minimum interval between two non-critical (text/thinking) updates.
    pub coalesce_interval: Duration,
    /// Card age after which the next update opens a new card generation.
    pub rollover_age: Duration,
    /// Total attempts for one card apply/rollover before handoff.
    pub max_attempts: u32,
    /// Delay between failed apply attempts.
    pub retry_delay: Duration,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            coalesce_interval: Duration::from_millis(250),
            rollover_age: CARD_ROLLOVER_AGE,
            max_attempts: 3,
            retry_delay: Duration::from_millis(200),
        }
    }
}

/// Why an update is applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CardUpdateKind {
    /// First write for a card generation.
    Open,
    /// Regular update on the current generation.
    Update,
    /// Current generation hit the rollover age; create/switch to the next one.
    Rollover,
    /// Terminal update for the conversation.
    Final,
}

/// One card write handed to a [`CardApplier`].
#[derive(Debug, Clone)]
pub struct CardUpdate {
    pub key: CardKey,
    /// Incremented on each rollover.
    pub generation: u64,
    pub view: ConversationView,
    pub kind: CardUpdateKind,
    /// True when the update carries a permission/turn/tool/message lifecycle
    /// change rather than plain streaming text.
    pub critical: bool,
}

/// Failure handoff emitted after apply/rollover retries are exhausted.
#[derive(Debug, Clone)]
pub struct CardHandoff {
    pub key: CardKey,
    pub generation: u64,
    pub view: ConversationView,
    pub error: String,
}

/// Error returned by a transport's card apply implementation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct CardApplyError(pub String);

impl CardApplyError {
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

/// Transport boundary implemented by the Feishu/KardKit adapter (or a test
/// fake). The scheduler never touches Feishu APIs directly.
#[async_trait]
pub trait CardApplier: Send + Sync {
    /// Applies a view to the card identified by `update.key` and
    /// `update.generation`. Creates a card for `Open`.
    async fn apply(&self, update: &CardUpdate) -> Result<(), CardApplyError>;

    /// Applies a rollover update. Defaults to [`CardApplier::apply`]; a
    /// transport can finish the old card and create a new one here.
    async fn rollover(&self, update: &CardUpdate) -> Result<(), CardApplyError> {
        self.apply(update).await
    }

    /// Fallback delivery when card updates fail after retries.
    async fn handoff(&self, _handoff: &CardHandoff) {}
}

/// Result of submitting a snapshot to the scheduler.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmitOutcome {
    Accepted,
    /// The snapshot version is not newer than the last accepted version.
    Stale,
    /// The scheduler task is gone.
    Closed,
}

/// Whether moving from `previous` to `next` must bypass coalescing.
///
/// Critical transitions are permission/question interactions, turn status,
/// tool lifecycle/state, message lifecycle, plan/diff and error changes.
/// Pure streaming text/thinking and usage updates are coalesced.
pub fn is_critical_update(previous: Option<&ConversationView>, next: &ConversationView) -> bool {
    let Some(previous) = previous else {
        return true;
    };
    if previous.status != next.status {
        return true;
    }
    if previous.error != next.error {
        return true;
    }
    if previous.plan != next.plan || previous.diff != next.diff {
        return true;
    }
    if !same_tools(previous, next) {
        return true;
    }
    if !same_interactions(previous, next) {
        return true;
    }
    if !same_message_lifecycle(previous, next) {
        return true;
    }
    false
}

fn same_tools(previous: &ConversationView, next: &ConversationView) -> bool {
    previous.tools.len() == next.tools.len()
        && previous.tools.iter().zip(&next.tools).all(|(a, b)| {
            a.id == b.id && a.name == b.name && a.status == b.status && a.is_error == b.is_error
        })
}

fn same_interactions(previous: &ConversationView, next: &ConversationView) -> bool {
    previous.interactions.len() == next.interactions.len()
        && previous
            .interactions
            .iter()
            .zip(&next.interactions)
            .all(|(a, b)| a.id == b.id && a.status == b.status && a.is_pending() == b.is_pending())
}

fn same_message_lifecycle(previous: &ConversationView, next: &ConversationView) -> bool {
    previous.messages.len() == next.messages.len()
        && previous
            .messages
            .iter()
            .zip(&next.messages)
            .all(|(a, b)| a.id == b.id && a.role == b.role && a.status == b.status)
}

/// Coalesces, prioritizes, serializes and rolls over card updates.
///
/// Each card gets its own serialized worker task so a slow/failing card never
/// head-of-line blocks updates or permission prompts for other chats.
pub struct CardUpdateScheduler {
    tx: mpsc::UnboundedSender<Command>,
    task: JoinHandle<()>,
    seen_versions: Arc<Mutex<HashMap<CardKey, u64>>>,
}

const MAX_RETAINED_CARDS: usize = 512;

impl CardUpdateScheduler {
    /// Spawns the scheduler task on the current Tokio runtime.
    pub fn spawn(applier: Arc<dyn CardApplier>, config: SchedulerConfig) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let seen_versions = Arc::new(Mutex::new(HashMap::new()));
        let task = tokio::spawn(run_scheduler(
            rx,
            applier,
            config,
            Arc::clone(&seen_versions),
        ));
        Self {
            tx,
            task,
            seen_versions,
        }
    }

    /// Submits a full view snapshot for a card.
    ///
    /// Duplicate or older versions are rejected immediately. Submission is
    /// non-blocking; the worker coalesces non-critical updates and applies
    /// critical ones in order.
    pub fn submit(&self, key: impl Into<CardKey>, view: ConversationView) -> SubmitOutcome {
        let key = key.into();
        {
            let mut seen = self
                .seen_versions
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if let Some(&last) = seen.get(&key)
                && view.version <= last
            {
                return SubmitOutcome::Stale;
            }
            if seen.len() >= MAX_RETAINED_CARDS
                && !seen.contains_key(&key)
                && let Some(evict) = seen.keys().next().cloned()
            {
                seen.remove(&evict);
            }
            seen.insert(key.clone(), view.version);
        }
        if self.tx.send(Command::Submit { key, view }).is_err() {
            return SubmitOutcome::Closed;
        }
        SubmitOutcome::Accepted
    }

    /// Stops accepting work, flushes any pending updates, and waits for all
    /// per-card workers to finish.
    pub async fn shutdown(self) {
        let Self { tx, task, .. } = self;
        drop(tx);
        let _ = task.await;
    }
}

enum Command {
    Submit {
        key: CardKey,
        view: ConversationView,
    },
}

#[derive(Default)]
struct CardState {
    pending: Option<ConversationView>,
    pending_critical: bool,
    deadline: Option<Instant>,
    last_view: Option<ConversationView>,
    applied_version: Option<u64>,
    generation: u64,
    opened_at: Option<Instant>,
    handoff: bool,
    handoff_error: Option<String>,
}

async fn run_scheduler(
    mut rx: mpsc::UnboundedReceiver<Command>,
    applier: Arc<dyn CardApplier>,
    config: SchedulerConfig,
    seen_versions: Arc<Mutex<HashMap<CardKey, u64>>>,
) {
    let mut workers: HashMap<CardKey, (mpsc::UnboundedSender<ConversationView>, JoinHandle<()>)> =
        HashMap::new();
    while let Some(Command::Submit { key, view }) = rx.recv().await {
        // Reap finished per-card workers to prevent unbounded map growth.
        if workers.len() >= MAX_RETAINED_CARDS {
            let finished: Vec<CardKey> = workers
                .iter()
                .filter(|(_, (_, handle))| handle.is_finished())
                .map(|(k, _)| k.clone())
                .collect();
            for k in finished {
                workers.remove(&k);
            }
        }
        let worker_tx = match workers.get(&key) {
            Some((tx, handle)) if !handle.is_finished() && !tx.is_closed() => tx.clone(),
            _ => {
                let (wtx, wrx) = mpsc::unbounded_channel();
                let worker_key = key.clone();
                let worker_applier = Arc::clone(&applier);
                let worker_config = config;
                let worker_seen = Arc::clone(&seen_versions);
                let handle = tokio::spawn(async move {
                    run_card_worker(worker_key, wrx, worker_applier, worker_config, worker_seen)
                        .await;
                });
                workers.insert(key.clone(), (wtx.clone(), handle));
                wtx
            }
        };
        let _ = worker_tx.send(view);
    }

    // Close all per-card channels so each worker flushes its pending update
    // before exiting, then await every worker.
    let handles: Vec<JoinHandle<()>> = workers
        .into_values()
        .map(|(tx, handle)| {
            drop(tx);
            handle
        })
        .collect();
    for handle in handles {
        let _ = handle.await;
    }
}

async fn run_card_worker(
    key: CardKey,
    mut rx: mpsc::UnboundedReceiver<ConversationView>,
    applier: Arc<dyn CardApplier>,
    config: SchedulerConfig,
    seen_versions: Arc<Mutex<HashMap<CardKey, u64>>>,
) {
    let mut state = CardState::default();
    loop {
        let deadline = state.deadline;
        // Fair (non-biased) select so a continuous stream of non-critical
        // deltas cannot starve the coalesce deadline timer.
        tokio::select! {
            maybe_view = rx.recv() => {
                match maybe_view {
                    Some(view) => {
                        let now = Instant::now();
                        if handle_card_submit(&mut state, view, &config, now) {
                            flush_card_state(&key, &mut state, &applier, &config, now).await;
                        }
                    }
                    None => {
                        // Flush any remaining coalesced update on shutdown.
                        if state.pending.is_some() {
                            flush_card_state(&key, &mut state, &applier, &config, Instant::now()).await;
                        }
                        break;
                    }
                }
            }
            _ = wait_for_deadline(deadline) => {
                flush_card_state(&key, &mut state, &applier, &config, Instant::now()).await;
            }
        }
        // Exit the per-card worker once the card reached a terminal state with
        // no pending work, freeing its state and keeping memory bounded.
        if state.pending.is_none()
            && state
                .last_view
                .as_ref()
                .is_some_and(|view| view.status.is_terminal())
        {
            // Drain any immediately queued messages before exiting.
            if rx.try_recv().is_err() {
                break;
            }
        }
    }
    let _ = seen_versions;
}

async fn wait_for_deadline(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending::<()>().await,
    }
}

fn handle_card_submit(
    state: &mut CardState,
    view: ConversationView,
    config: &SchedulerConfig,
    now: Instant,
) -> bool {
    if let Some(previous) = &state.last_view
        && view.version <= previous.version
    {
        return false;
    }
    if let Some(applied) = state.applied_version
        && view.version <= applied
    {
        return false;
    }
    let critical = is_critical_update(state.last_view.as_ref(), &view);
    state.last_view = Some(view.clone());
    if critical {
        state.pending = Some(view);
        state.pending_critical = true;
        state.deadline = None;
        true
    } else {
        let had_pending = state.pending.is_some();
        state.pending = Some(view);
        state.pending_critical = false;
        if !had_pending {
            state.deadline = Some(now + config.coalesce_interval);
        }
        false
    }
}

async fn flush_card_state(
    key: &CardKey,
    state: &mut CardState,
    applier: &Arc<dyn CardApplier>,
    config: &SchedulerConfig,
    now: Instant,
) {
    state.deadline = None;
    let Some(view) = state.pending.take() else {
        return;
    };
    let critical = state.pending_critical;
    state.pending_critical = false;

    if let Some(applied) = state.applied_version
        && view.version <= applied
    {
        return;
    }

    let is_final = view.status.is_terminal();

    if state.handoff {
        let version = view.version;
        // Once in handoff mode, avoid spamming fallback deliveries on every
        // intermediate streaming delta; deliver the terminal update once.
        if is_final {
            let handoff = CardHandoff {
                key: key.clone(),
                generation: state.generation,
                view,
                error: state
                    .handoff_error
                    .clone()
                    .unwrap_or_else(|| "card applier in handoff mode".to_string()),
            };
            applier.handoff(&handoff).await;
        }
        state.applied_version = Some(version);
        return;
    }

    let rollover_due = state
        .opened_at
        .is_some_and(|opened| now.saturating_duration_since(opened) >= config.rollover_age);
    let kind = if rollover_due {
        // Even a final update must roll over when the existing CardKit entity
        // is past its safe edit age.
        CardUpdateKind::Rollover
    } else if is_final {
        // A fast turn whose very first snapshot is already terminal must emit
        // `Final` rather than `Open` so streaming does not stay open forever.
        CardUpdateKind::Final
    } else if state.opened_at.is_none() {
        CardUpdateKind::Open
    } else {
        CardUpdateKind::Update
    };
    let update_generation = if rollover_due {
        state.generation.saturating_add(1)
    } else {
        state.generation
    };
    let open_started_at = Instant::now();
    let update = CardUpdate {
        key: key.clone(),
        generation: update_generation,
        view,
        kind,
        critical,
    };
    let version = update.view.version;
    let attempts = config.max_attempts.max(1);
    let mut last_error = String::new();
    let mut succeeded = false;
    for attempt in 0..attempts {
        let result = if kind == CardUpdateKind::Rollover {
            applier.rollover(&update).await
        } else {
            applier.apply(&update).await
        };
        match result {
            Ok(()) => {
                succeeded = true;
                break;
            }
            Err(error) => {
                last_error = error.to_string();
                if attempt + 1 < attempts && !config.retry_delay.is_zero() {
                    tokio::time::sleep(config.retry_delay).await;
                }
            }
        }
    }

    if succeeded {
        state.applied_version = Some(version);
        state.generation = update_generation;
        if state.opened_at.is_none() || rollover_due {
            state.opened_at = Some(open_started_at);
        }
        state.handoff = false;
        state.handoff_error = None;
    } else {
        let handoff = CardHandoff {
            key: key.clone(),
            generation: update_generation,
            view: update.view,
            error: last_error.clone(),
        };
        applier.handoff(&handoff).await;
        state.applied_version = Some(version);
        state.generation = update_generation;
        state.handoff = true;
        state.handoff_error = Some(last_error);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use larkline_contract::model::view_model::{
        ConversationStatus, InteractionView, MessagePart, MessageStatus, MessageView, ToolView,
        ToolViewStatus,
    };
    use larkline_kernel::domain::MessageRole;
    use larkline_kernel::domain::ids::{
        AgentSessionRecordId, InteractionId, ProviderId, SessionId, TurnId,
    };
    use larkline_kernel::domain::interaction::{
        InteractionPayload, InteractionStatus, PermissionKind, PermissionRequest,
    };
    use serde_json::json;

    macro_rules! timestamp {
        () => {
            serde_json::from_value(json!("2023-11-14T22:13:20Z")).unwrap()
        };
    }

    #[derive(Debug, Clone)]
    struct RecordedCall {
        version: u64,
        kind: CardUpdateKind,
        generation: u64,
    }

    struct RecordingApplier {
        calls: Mutex<Vec<RecordedCall>>,
        handoffs: Mutex<Vec<CardHandoff>>,
        active: AtomicUsize,
        max_active: AtomicUsize,
        successes: AtomicUsize,
        fail_remaining: AtomicUsize,
        always_fail: AtomicBool,
        delay: Duration,
    }

    impl Default for RecordingApplier {
        fn default() -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                handoffs: Mutex::new(Vec::new()),
                active: AtomicUsize::new(0),
                max_active: AtomicUsize::new(0),
                successes: AtomicUsize::new(0),
                fail_remaining: AtomicUsize::new(0),
                always_fail: AtomicBool::new(false),
                delay: Duration::ZERO,
            }
        }
    }

    impl RecordingApplier {
        fn with_delay(delay: Duration) -> Self {
            Self {
                delay,
                ..Self::default()
            }
        }

        fn calls(&self) -> Vec<RecordedCall> {
            self.calls.lock().unwrap().clone()
        }

        fn versions(&self) -> Vec<u64> {
            self.calls().into_iter().map(|call| call.version).collect()
        }

        fn handoffs(&self) -> Vec<CardHandoff> {
            self.handoffs.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl CardApplier for RecordingApplier {
        async fn apply(&self, update: &CardUpdate) -> Result<(), CardApplyError> {
            let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_active.fetch_max(active, Ordering::SeqCst);
            if !self.delay.is_zero() {
                tokio::time::sleep(self.delay).await;
            }
            self.calls.lock().unwrap().push(RecordedCall {
                version: update.view.version,
                kind: update.kind,
                generation: update.generation,
            });
            let fail = if self.always_fail.load(Ordering::SeqCst) {
                true
            } else {
                let remaining = self.fail_remaining.load(Ordering::SeqCst);
                if remaining > 0 {
                    self.fail_remaining.fetch_sub(1, Ordering::SeqCst);
                    true
                } else {
                    false
                }
            };
            self.active.fetch_sub(1, Ordering::SeqCst);
            if fail {
                Err(CardApplyError::new("injected apply failure"))
            } else {
                self.successes.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }

        async fn handoff(&self, handoff: &CardHandoff) {
            self.handoffs.lock().unwrap().push(handoff.clone());
        }
    }

    fn view(version: u64) -> ConversationView {
        let mut view = ConversationView::new(
            SessionId::new("sess-1"),
            AgentSessionRecordId::new("agent-1"),
        );
        view.version = version;
        view.status = ConversationStatus::Running;
        view
    }

    fn text_view(version: u64, text: &str) -> ConversationView {
        let mut view = view(version);
        view.messages.push(MessageView {
            id: "m1".into(),
            role: MessageRole::Assistant,
            parts: vec![MessagePart::Text {
                text: text.to_string(),
            }],
            status: MessageStatus::Streaming,
            created_at: Some(timestamp!()),
            completed_at: None,
        });
        view
    }

    fn tool_view(version: u64) -> ConversationView {
        let mut view = text_view(version, "working");
        view.tools.push(ToolView {
            id: "t1".into(),
            name: "bash".into(),
            title: Some("Run".into()),
            kind: None,
            input: json!({"command": "ls"}),
            locations: vec![],
            status: ToolViewStatus::Running,
            output: vec![],
            is_error: false,
            started_at: timestamp!(),
            completed_at: None,
        });
        view
    }

    async fn wait_until<F>(mut predicate: F)
    where
        F: FnMut() -> bool,
    {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if predicate() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("scheduler condition timed out");
    }

    fn fast_config() -> SchedulerConfig {
        SchedulerConfig {
            coalesce_interval: Duration::from_millis(80),
            rollover_age: Duration::from_secs(60),
            max_attempts: 1,
            retry_delay: Duration::ZERO,
        }
    }

    #[tokio::test]
    async fn debounces_text_deltas_and_applies_latest_snapshot() {
        let applier = Arc::new(RecordingApplier::default());
        let scheduler = CardUpdateScheduler::spawn(applier.clone(), fast_config());
        assert_eq!(
            scheduler.submit("card-1", text_view(1, "a")),
            SubmitOutcome::Accepted
        );
        wait_until(|| applier.versions() == vec![1]).await;

        assert_eq!(
            scheduler.submit("card-1", text_view(2, "ab")),
            SubmitOutcome::Accepted
        );
        assert_eq!(
            scheduler.submit("card-1", text_view(3, "abc")),
            SubmitOutcome::Accepted
        );
        // Still only the initial frame immediately after submission.
        assert_eq!(applier.versions(), vec![1]);
        wait_until(|| applier.versions().contains(&3)).await;
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(applier.versions(), vec![1, 3]);
        scheduler.shutdown().await;
    }

    #[tokio::test]
    async fn critical_updates_bypass_coalescing_and_supersede_pending_text() {
        let applier = Arc::new(RecordingApplier::default());
        let mut config = fast_config();
        config.coalesce_interval = Duration::from_millis(120);
        let scheduler = CardUpdateScheduler::spawn(applier.clone(), config);
        assert_eq!(
            scheduler.submit("card-1", text_view(1, "a")),
            SubmitOutcome::Accepted
        );
        wait_until(|| applier.versions() == vec![1]).await;

        // Plain text delta is held for the coalesce interval.
        assert_eq!(
            scheduler.submit("card-1", text_view(2, "ab")),
            SubmitOutcome::Accepted
        );
        // Tool state change is critical: apply immediately with version 3.
        assert_eq!(
            scheduler.submit("card-1", tool_view(3)),
            SubmitOutcome::Accepted
        );
        tokio::time::timeout(
            Duration::from_millis(60),
            wait_until(|| applier.versions().contains(&3)),
        )
        .await
        .expect("critical update must not wait for the coalesce interval");
        // The superseded text snapshot (version 2) must never be applied.
        tokio::time::sleep(Duration::from_millis(140)).await;
        assert_eq!(applier.versions(), vec![1, 3]);
        scheduler.shutdown().await;
    }

    #[test]
    fn criticality_classification_covers_interaction_and_status_changes() {
        let base = text_view(1, "a");
        assert!(is_critical_update(None, &base));

        let more_text = text_view(2, "ab");
        assert!(!is_critical_update(Some(&base), &more_text));

        let mut tool = more_text.clone();
        tool.tools = tool_view(2).tools;
        assert!(is_critical_update(Some(&more_text), &tool));

        let mut completed = more_text.clone();
        completed.status = ConversationStatus::Completed;
        assert!(is_critical_update(Some(&more_text), &completed));

        let mut with_interaction = more_text.clone();
        let turn = TurnId::new("turn-1");
        with_interaction.interactions.push(InteractionView {
            id: InteractionId::new("perm-1"),
            provider_id: ProviderId::new("pi"),
            turn_id: turn.clone(),
            status: InteractionStatus::Pending,
            payload: InteractionPayload::Permission(PermissionRequest {
                id: InteractionId::new("perm-1"),
                session_id: SessionId::new("sess-1"),
                agent_session_id: AgentSessionRecordId::new("agent-1"),
                turn_id: turn,
                provider_id: ProviderId::new("pi"),
                kind: PermissionKind::Tool,
                title: "Run tool".into(),
                description: None,
                resource: None,
                command: None,
                options: vec![],
                expires_at: None,
            }),
            requested_at: timestamp!(),
            resolved_at: None,
        });
        assert!(is_critical_update(Some(&more_text), &with_interaction));
    }

    #[tokio::test]
    async fn rejects_stale_and_duplicate_versions() {
        let applier = Arc::new(RecordingApplier::default());
        let scheduler = CardUpdateScheduler::spawn(applier.clone(), fast_config());
        assert_eq!(
            scheduler.submit("card-1", text_view(5, "five")),
            SubmitOutcome::Accepted
        );
        assert_eq!(
            scheduler.submit("card-1", text_view(5, "same")),
            SubmitOutcome::Stale
        );
        assert_eq!(
            scheduler.submit("card-1", text_view(4, "older")),
            SubmitOutcome::Stale
        );
        assert_eq!(
            scheduler.submit("card-1", text_view(6, "six")),
            SubmitOutcome::Accepted
        );
        wait_until(|| applier.versions().contains(&6)).await;
        assert_eq!(applier.versions(), vec![5, 6]);
        scheduler.shutdown().await;
    }

    #[tokio::test]
    async fn serializes_updates_per_card() {
        let applier = Arc::new(RecordingApplier::with_delay(Duration::from_millis(30)));
        let scheduler = CardUpdateScheduler::spawn(applier.clone(), fast_config());
        assert_eq!(
            scheduler.submit("card-1", text_view(1, "a")),
            SubmitOutcome::Accepted
        );
        assert_eq!(
            scheduler.submit("card-1", tool_view(2)),
            SubmitOutcome::Accepted
        );
        wait_until(|| applier.versions().len() == 2).await;
        assert_eq!(applier.versions(), vec![1, 2]);
        assert_eq!(applier.max_active.load(Ordering::SeqCst), 1);
        scheduler.shutdown().await;
    }

    #[tokio::test]
    async fn rolls_over_after_safe_age() {
        let applier = Arc::new(RecordingApplier::default());
        let config = SchedulerConfig {
            coalesce_interval: Duration::from_millis(5),
            rollover_age: Duration::from_millis(80),
            max_attempts: 1,
            retry_delay: Duration::ZERO,
        };
        let scheduler = CardUpdateScheduler::spawn(applier.clone(), config);
        assert_eq!(
            scheduler.submit("card-1", text_view(1, "a")),
            SubmitOutcome::Accepted
        );
        wait_until(|| applier.versions() == vec![1]).await;
        assert_eq!(applier.calls()[0].kind, CardUpdateKind::Open);
        assert_eq!(applier.calls()[0].generation, 0);

        tokio::time::sleep(Duration::from_millis(110)).await;
        let mut next = tool_view(2);
        next.messages[0].parts.push(MessagePart::Text {
            text: " more".into(),
        });
        assert_eq!(scheduler.submit("card-1", next), SubmitOutcome::Accepted);
        wait_until(|| applier.versions().contains(&2)).await;
        let calls = applier.calls();
        assert_eq!(calls[1].kind, CardUpdateKind::Rollover);
        assert_eq!(calls[1].generation, 1);

        // Updates after rollover stay on the new generation.
        let mut after = text_view(3, "after");
        after.tools = tool_view(3).tools;
        assert_eq!(scheduler.submit("card-1", after), SubmitOutcome::Accepted);
        wait_until(|| applier.versions().contains(&3)).await;
        let calls = applier.calls();
        assert_eq!(calls[2].kind, CardUpdateKind::Update);
        assert_eq!(calls[2].generation, 1);
        scheduler.shutdown().await;
    }

    #[tokio::test]
    async fn retries_then_succeeds_or_hands_off_failure() {
        let applier = Arc::new(RecordingApplier::default());
        applier.fail_remaining.store(2, Ordering::SeqCst);
        let config = SchedulerConfig {
            coalesce_interval: Duration::from_millis(5),
            rollover_age: Duration::from_secs(60),
            max_attempts: 3,
            retry_delay: Duration::from_millis(1),
        };
        let scheduler = CardUpdateScheduler::spawn(applier.clone(), config);
        assert_eq!(
            scheduler.submit("card-1", text_view(1, "a")),
            SubmitOutcome::Accepted
        );
        wait_until(|| applier.successes.load(Ordering::SeqCst) == 1).await;
        assert_eq!(applier.calls().len(), 3);
        assert!(applier.handoffs().is_empty());
        scheduler.shutdown().await;

        let failing = Arc::new(RecordingApplier::default());
        failing.always_fail.store(true, Ordering::SeqCst);
        let config = SchedulerConfig {
            coalesce_interval: Duration::from_millis(5),
            rollover_age: Duration::from_secs(60),
            max_attempts: 2,
            retry_delay: Duration::from_millis(1),
        };
        let scheduler = CardUpdateScheduler::spawn(failing.clone(), config);
        assert_eq!(
            scheduler.submit("card-2", text_view(1, "boom")),
            SubmitOutcome::Accepted
        );
        wait_until(|| !failing.handoffs().is_empty()).await;
        let handoffs = failing.handoffs();
        assert_eq!(handoffs.len(), 1);
        assert_eq!(handoffs[0].key, CardKey::new("card-2"));
        assert!(handoffs[0].error.contains("injected apply failure"));
        assert_eq!(failing.calls().len(), 2);
        scheduler.shutdown().await;
    }

    #[tokio::test]
    async fn slow_card_does_not_head_of_line_block_other_cards() {
        struct SlowForCardA {
            completed: Mutex<Vec<String>>,
        }

        #[async_trait]
        impl CardApplier for SlowForCardA {
            async fn apply(&self, update: &CardUpdate) -> Result<(), CardApplyError> {
                if update.key == CardKey::new("card-slow") {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
                self.completed.lock().unwrap().push(update.key.0.clone());
                Ok(())
            }

            async fn handoff(&self, _handoff: &CardHandoff) {}
        }

        let applier = Arc::new(SlowForCardA {
            completed: Mutex::new(Vec::new()),
        });
        let scheduler = CardUpdateScheduler::spawn(applier.clone(), fast_config());
        scheduler.submit("card-slow", text_view(1, "slow"));
        // Submit card-fast immediately after card-slow.
        tokio::time::sleep(Duration::from_millis(10)).await;
        let started = std::time::Instant::now();
        scheduler.submit("card-fast", text_view(1, "fast"));

        tokio::time::timeout(
            Duration::from_millis(120),
            wait_until(|| {
                applier
                    .completed
                    .lock()
                    .unwrap()
                    .contains(&"card-fast".to_string())
            }),
        )
        .await
        .expect("card-fast must complete without waiting on card-slow");
        assert!(started.elapsed() < Duration::from_millis(150));
        scheduler.shutdown().await;
    }

    #[tokio::test]
    async fn shutdown_flushes_pending_coalesced_update_before_exiting() {
        let applier = Arc::new(RecordingApplier::default());
        let config = SchedulerConfig {
            coalesce_interval: Duration::from_secs(10),
            rollover_age: Duration::from_secs(60),
            max_attempts: 1,
            retry_delay: Duration::ZERO,
        };
        let scheduler = CardUpdateScheduler::spawn(applier.clone(), config);
        scheduler.submit("card-flush", text_view(1, "a"));
        wait_until(|| applier.versions() == vec![1]).await;

        // Enqueue a coalesced text delta that would wait 10s without shutdown.
        scheduler.submit("card-flush", text_view(2, "ab"));
        tokio::time::sleep(Duration::from_millis(15)).await;
        assert_eq!(applier.versions(), vec![1]);

        scheduler.shutdown().await;
        assert_eq!(
            applier.versions(),
            vec![1, 2],
            "shutdown must flush pending coalesced update before exiting"
        );
    }

    #[tokio::test]
    async fn fast_turn_final_and_expired_final_rollover_are_handled_correctly() {
        let fast_applier = Arc::new(RecordingApplier::default());
        let config = SchedulerConfig {
            coalesce_interval: Duration::from_millis(5),
            rollover_age: Duration::from_millis(60),
            max_attempts: 1,
            retry_delay: Duration::ZERO,
        };
        let fast_scheduler = CardUpdateScheduler::spawn(fast_applier.clone(), config);

        // Fast turn submits Completed view immediately before any Open frame.
        let mut fast_done = text_view(1, "instant answer");
        fast_done.status = ConversationStatus::Completed;
        fast_scheduler.submit("card-fast-final", fast_done);
        wait_until(|| fast_applier.calls().len() == 1).await;
        assert_eq!(fast_applier.calls()[0].kind, CardUpdateKind::Final);
        fast_scheduler.shutdown().await;

        // Expired card receiving Final must trigger Rollover on generation 1.
        let expire_applier = Arc::new(RecordingApplier::default());
        let expire_scheduler = CardUpdateScheduler::spawn(expire_applier.clone(), config);
        expire_scheduler.submit("card-expire-final", text_view(1, "working"));
        wait_until(|| expire_applier.calls().len() == 1).await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        let mut final_view = text_view(2, "done after rollover");
        final_view.status = ConversationStatus::Completed;
        expire_scheduler.submit("card-expire-final", final_view);
        wait_until(|| expire_applier.calls().len() == 2).await;
        let expire_calls = expire_applier.calls();
        assert_eq!(expire_calls[1].kind, CardUpdateKind::Rollover);
        assert_eq!(expire_calls[1].generation, 1);

        expire_scheduler.shutdown().await;
    }
}
