//! COT (chain-of-thought) process-message publishing.
//!
//! Port of `CotPublisher` + `consumeCotEvents` from `src/bot/cot.ts`. One
//! publisher exists per agent run:
//!
//! 1. it creates a single `message_cot` bubble addressed to the chat, with the
//!    triggering message as `origin_message_id` (that is what places the
//!    bubble inside a topic — `message_cot` has no `thread_id` receive type);
//! 2. it folds agent events into COT events (see [`CotStream`]) and ships them
//!    to the bubble in **batches**, at most one `update` per
//!    [`COT_UPDATE_THROTTLE`] window, so a fast reasoning stream cannot turn
//!    into one HTTP request per token;
//! 3. when the run settles it flushes the pending batch and completes the
//!    bubble (`done` for a normal finish, `error` for failure/interrupt/
//!    timeout).
//!
//! Failure is always *soft*. A rejected `create` disables the publisher and
//! the run falls back to the normal progress card; a rejected `update`
//! disables it and no further calls are made (a retry could duplicate or
//! corrupt the bubble); a rejected `complete` is logged. None of these paths
//! return an error to the run, and every HTTP call is bounded by
//! [`COT_REQUEST_TIMEOUT`] so a hung COT endpoint can never pin a run — the
//! same guard the TypeScript `AbortSignal.timeout(COT_REQUEST_TIMEOUT_MS)`
//! provides.
//!
//! ## Which runs publish
//!
//! [`CotPlan::for_profile`] resolves the TypeScript interaction between
//! `cotMessages` and `reasoningDisplay`:
//!
//! | `cotMessages` | `reasoningDisplay` | plan |
//! | --- | --- | --- |
//! | `off` | anything but `bubble` | none |
//! | `off` | `bubble` | reasoning-only bubble, lazily created |
//! | `brief`/`detailed` | `off` | process bubble without reasoning |
//! | `brief`/`detailed` | `auto`/`inline`/`bubble` | process bubble with reasoning |
//!
//! A reasoning-only bubble is created on the first reasoning event so a run
//! without thinking leaves no empty "understand" step bubble behind (TS
//! `ensureStarted`). When a process bubble is live, reasoning is *not*
//! published twice: the caller skips the progress card for the run (the
//! TypeScript COT branch returns before the card branch), and the final answer
//! is rendered without the reasoning/tool panels.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use larkline_contract::ports::cot::CotTransportPort;
use larkline_kernel::domain::agent_event::AgentEvent;
use tokio::sync::{mpsc, oneshot};

mod folding;

pub use folding::{
    COT_DEGRADED_NOTICE_KEY, COT_FINISH_TIMEOUT, COT_REQUEST_TIMEOUT, COT_TEXT_MAX_CHARS,
    COT_TOOL_OUTPUT_MAX_CHARS, COT_UPDATE_THROTTLE, CotCompleteReason, CotEvent, CotEventType,
    CotPlan, CotRef, CotRunMode, CotRunParams, CotStream, CotTermination, CotToolStatus,
    FINAL_STEP_NAME_KEY, TOOL_FALLBACK_RESULT_KEY, UNDERSTAND_STEP_NAME_KEY, cot_brief_tool_title,
    cot_tool_icon,
};
pub use larkline_contract::model::cot::now_ms;

#[derive(Default)]
struct PublishState {
    started: AtomicBool,
    disabled: AtomicBool,
    degraded_reason: StdMutex<Option<String>>,
}

enum Command {
    Events(Vec<CotEvent>),
    Finish {
        reason: CotCompleteReason,
        ack: oneshot::Sender<()>,
    },
}

/// Handle to one run's COT bubble.
///
/// Dropping the handle without [`CotPublisher::finish`] (for example when a
/// run future is aborted) flushes what was already buffered and leaves the
/// bubble open, mirroring the TypeScript process being killed.
pub struct CotPublisher {
    stream: CotStream,
    tx: Option<mpsc::UnboundedSender<Command>>,
    state: Arc<PublishState>,
    reference: Option<CotRef>,
}

impl CotPublisher {
    /// Create the bubble and start the debounce worker.
    ///
    /// Never fails: a rejected `create` returns a disabled publisher so the
    /// caller can fall back to the normal reply path.
    pub async fn start(
        transport: Arc<dyn CotTransportPort>,
        params: CotRunParams,
        plan: CotPlan,
    ) -> Self {
        Self::start_with_throttle(transport, params, plan, COT_UPDATE_THROTTLE).await
    }

    async fn start_with_throttle(
        transport: Arc<dyn CotTransportPort>,
        params: CotRunParams,
        plan: CotPlan,
        throttle: Duration,
    ) -> Self {
        let state = Arc::new(PublishState::default());
        let stream = CotStream::new(&params, plan);
        let started_events = stream.started_events();

        let created = tokio::time::timeout(
            COT_REQUEST_TIMEOUT,
            transport.create(&params.chat_id, Some(&params.origin_message_id)),
        )
        .await;
        let reference = match created {
            Ok(Ok(reference)) => reference,
            Ok(Err(error)) => {
                disable(&state, error.to_string());
                tracing::warn!(
                    chat = %params.chat_id,
                    error = %error,
                    "cannot create COT message; falling back to the normal reply path"
                );
                return Self {
                    stream,
                    tx: None,
                    state,
                    reference: None,
                };
            }
            Err(_) => {
                let reason = format!(
                    "message_cot create timed out after {}s",
                    COT_REQUEST_TIMEOUT.as_secs()
                );
                disable(&state, reason.clone());
                tracing::warn!(chat = %params.chat_id, reason = %reason, "cannot create COT message");
                return Self {
                    stream,
                    tx: None,
                    state,
                    reference: None,
                };
            }
        };

        let (tx, rx) = mpsc::unbounded_channel();
        state.started.store(true, Ordering::SeqCst);
        tracing::info!(
            cot_id = %reference.cot_id,
            message_id = %reference.message_id,
            "COT message created"
        );
        tokio::spawn(run_worker(
            transport,
            reference.clone(),
            rx,
            state.clone(),
            throttle,
        ));
        let publisher = Self {
            stream,
            tx: Some(tx),
            state,
            reference: Some(reference),
        };
        // RUN_STARTED + the "understand" step are part of `create`, like TS.
        publisher.enqueue(started_events);
        publisher
    }

    /// The live bubble reference, once created.
    pub fn reference(&self) -> Option<&CotRef> {
        self.reference.as_ref()
    }

    /// Whether `create` succeeded.
    pub fn is_started(&self) -> bool {
        self.state.started.load(Ordering::SeqCst)
    }

    /// Whether a COT call failed and publishing stopped.
    pub fn is_disabled(&self) -> bool {
        self.state.disabled.load(Ordering::SeqCst)
    }

    /// Whether there is a live, usable bubble.
    pub fn is_enabled(&self) -> bool {
        self.is_started() && !self.is_disabled()
    }

    /// The first failure that disabled the publisher, if any.
    pub fn degraded_reason(&self) -> Option<String> {
        lock(&self.state.degraded_reason).clone()
    }

    /// Fold one agent event and queue the resulting COT events.
    ///
    /// Non-blocking: the worker batches and flushes them.
    pub fn observe(&mut self, event: &AgentEvent) {
        if !self.is_enabled() {
            return;
        }
        let events = self.stream.observe(event);
        self.enqueue(events);
    }

    /// Flush the buffer and complete the bubble.
    ///
    /// Consumes the handle; call it on every terminal path (normal finish,
    /// interrupt, timeout and failure). Bounded by [`COT_FINISH_TIMEOUT`] so a
    /// hung endpoint cannot delay the final reply indefinitely. Returns the
    /// degraded reason when an update failed and the bubble was left open, so
    /// the caller can tell the user (TS `sendCotDegradedNotice`).
    pub async fn finish(
        mut self,
        termination: CotTermination,
        error: Option<&str>,
    ) -> Option<String> {
        self.finish_inner(termination, error).await;
        self.degraded_reason()
    }

    async fn finish_inner(&mut self, termination: CotTermination, error: Option<&str>) {
        if !self.is_started() {
            // No bubble was ever created (reasoning-only run without thinking).
            return;
        }
        let tail = self.stream.terminal(termination, error);
        let reason = CotStream::complete_reason(termination);
        let Some(tx) = self.tx.take() else {
            return;
        };
        if tx.send(Command::Events(tail)).is_err() {
            return;
        }
        let (ack, ack_rx) = oneshot::channel();
        if tx.send(Command::Finish { reason, ack }).is_err() {
            return;
        }
        match tokio::time::timeout(COT_FINISH_TIMEOUT, ack_rx).await {
            Ok(Ok(())) => {
                if self.is_disabled() {
                    tracing::warn!(
                        reason = ?self.degraded_reason(),
                        "COT message left open: publishing was disabled"
                    );
                } else {
                    tracing::info!(reason = reason.as_str(), "COT message completed");
                }
            }
            Ok(Err(_)) => {}
            Err(_) => {
                tracing::warn!(
                    timeout_secs = COT_FINISH_TIMEOUT.as_secs(),
                    "timed out waiting for the COT worker to finish"
                );
            }
        }
    }

    fn enqueue(&self, events: Vec<CotEvent>) {
        if events.is_empty() {
            return;
        }
        let Some(tx) = self.tx.as_ref() else {
            return;
        };
        // An unbounded send only fails when the worker is gone; that is not a
        // run failure, so it is ignored like every other COT error.
        let _ = tx.send(Command::Events(events));
    }
}

/// Per-run COT wiring: plan resolution, eager/lazy start and terminal completion.
///
/// This is the piece the run flow owns. It exists so the exact TypeScript
/// branch in `channel.ts` (`cotEnabled || reasoningBubble`, eager `start` for a
/// process bubble, lazy `ensureStarted` for a reasoning bubble) can be unit
/// tested with a fake transport, without a [`crate::chat::CoreRuntime`] or a network:
///
/// * `prepare` returns `None` when the profile publishes no COT message, in
///   which case the run uses the normal progress card and no COT call is ever
///   made;
/// * `start` creates the process bubble (eager) and reports whether the run
///   may use the COT path; a rejected create means "fall back to the card";
/// * `observe` forwards agent events and creates a reasoning-only bubble on
///   the first reasoning delta;
/// * `finish` completes the bubble on every terminal path.
pub struct CotRun {
    transport: Arc<dyn CotTransportPort>,
    params: CotRunParams,
    /// The plan, until publishing starts. A process plan is consumed by
    /// [`CotRun::start`]; a reasoning-only plan waits for the first reasoning
    /// event in [`CotRun::observe`].
    pending_plan: Option<CotPlan>,
    /// Detail of the plan that owns this run (process or reasoning-only).
    mode: CotRunMode,
    publisher: Option<CotPublisher>,
}

impl CotRun {
    /// Prepare the COT path for one run, or `None` when it publishes nothing.
    pub fn prepare(
        plan: Option<CotPlan>,
        transport: Arc<dyn CotTransportPort>,
        params: CotRunParams,
    ) -> Option<Self> {
        let plan = plan?;
        Some(Self {
            transport,
            params,
            mode: plan.mode,
            pending_plan: Some(plan),
            publisher: None,
        })
    }

    /// Whether the run publishes a COT message (process or reasoning-only).
    pub fn is_active(&self) -> bool {
        self.publisher.is_some() || self.pending_plan.is_some()
    }

    /// Start publishing.
    ///
    /// A process plan creates the bubble now; a reasoning-only plan stays
    /// lazy. Returns `false` only when an eager create was rejected, which is
    /// the caller's signal to fall back to the progress card (TS
    /// `fallback-existing-reply`).
    pub async fn start(&mut self) -> bool {
        if self.mode == CotRunMode::ReasoningOnly {
            return true;
        }
        let Some(plan) = self.pending_plan.take() else {
            // Already started (or a previous attempt failed); keep the current
            // state instead of creating a second bubble.
            return self
                .publisher
                .as_ref()
                .is_some_and(CotPublisher::is_enabled);
        };
        let publisher =
            CotPublisher::start(self.transport.clone(), self.params.clone(), plan).await;
        if publisher.is_enabled() {
            self.publisher = Some(publisher);
            true
        } else {
            tracing::warn!(
                reason = ?publisher.degraded_reason(),
                "COT create failed; falling back to the progress card"
            );
            false
        }
    }

    /// Fold one agent event into the bubble, starting a reasoning-only bubble
    /// on the first reasoning delta.
    pub async fn observe(&mut self, event: &AgentEvent) {
        if self.publisher.is_none()
            && self.mode == CotRunMode::ReasoningOnly
            && self.pending_plan.is_some()
            && matches!(event, AgentEvent::ThinkingDelta { .. })
            && let Some(plan) = self.pending_plan.take()
        {
            let publisher =
                CotPublisher::start(self.transport.clone(), self.params.clone(), plan).await;
            if publisher.is_enabled() {
                self.publisher = Some(publisher);
            } else {
                tracing::warn!(
                    reason = ?publisher.degraded_reason(),
                    "cannot create the reasoning COT bubble"
                );
            }
        }
        if let Some(publisher) = self.publisher.as_mut() {
            publisher.observe(event);
        }
    }

    /// Complete the bubble on a terminal path (normal, interrupt, timeout or
    /// failure). A reasoning-only run that never received reasoning has no
    /// bubble and completes nothing. Never fails the run; returns the degraded
    /// reason when publishing stopped mid-run (the caller sends the TS
    /// degraded notice).
    pub async fn finish(self, termination: CotTermination, error: Option<&str>) -> Option<String> {
        self.publisher?.finish(termination, error).await
    }
}

/// Worker: batch queued events and flush at most once per `throttle` window.
async fn run_worker(
    transport: Arc<dyn CotTransportPort>,
    reference: CotRef,
    mut rx: mpsc::UnboundedReceiver<Command>,
    state: Arc<PublishState>,
    throttle: Duration,
) {
    let mut buffer: Vec<CotEvent> = Vec::new();
    let mut deadline: Option<tokio::time::Instant> = None;
    loop {
        let tick = async {
            match deadline {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            command = rx.recv() => {
                match command {
                    Some(Command::Events(events)) => {
                        buffer.extend(events);
                        if deadline.is_none() {
                            deadline = Some(tokio::time::Instant::now() + throttle);
                        }
                    }
                    Some(Command::Finish { reason, ack }) => {
                        flush(&transport, &reference, &mut buffer, &state).await;
                        if !state.disabled.load(Ordering::SeqCst) {
                            complete(&transport, &reference, reason).await;
                        }
                        let _ = ack.send(());
                        return;
                    }
                    None => {
                        // Handle dropped without finish: flush what was
                        // buffered and leave the bubble open.
                        flush(&transport, &reference, &mut buffer, &state).await;
                        return;
                    }
                }
            }
            _ = tick => {
                deadline = None;
                flush(&transport, &reference, &mut buffer, &state).await;
            }
        }
    }
}

async fn flush(
    transport: &Arc<dyn CotTransportPort>,
    reference: &CotRef,
    buffer: &mut Vec<CotEvent>,
    state: &Arc<PublishState>,
) {
    if buffer.is_empty() {
        return;
    }
    if state.disabled.load(Ordering::SeqCst) {
        buffer.clear();
        return;
    }
    let events = std::mem::take(buffer);
    match tokio::time::timeout(COT_REQUEST_TIMEOUT, transport.update(reference, &events)).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            // TS disables on the first failed update and never retries: a
            // rejected batch may already have been partially applied, and a
            // retry would duplicate events in the bubble.
            disable(state, error.to_string());
            tracing::warn!(error = %error, "COT update failed; stopping process messages");
        }
        Err(_) => {
            let reason = format!(
                "message_cot update timed out after {}s",
                COT_REQUEST_TIMEOUT.as_secs()
            );
            disable(state, reason.clone());
            tracing::warn!(reason = %reason, "COT update timed out");
        }
    }
}

async fn complete(
    transport: &Arc<dyn CotTransportPort>,
    reference: &CotRef,
    reason: CotCompleteReason,
) {
    match tokio::time::timeout(COT_REQUEST_TIMEOUT, transport.complete(reference, reason)).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            tracing::warn!(error = %error, "COT complete failed");
        }
        Err(_) => {
            tracing::warn!(
                timeout_secs = COT_REQUEST_TIMEOUT.as_secs(),
                "COT complete timed out"
            );
        }
    }
}

fn disable(state: &PublishState, reason: String) {
    state.disabled.store(true, Ordering::SeqCst);
    *lock(&state.degraded_reason) = Some(reason);
}

fn lock<T>(mutex: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}
