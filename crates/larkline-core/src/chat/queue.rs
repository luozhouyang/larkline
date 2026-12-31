use super::*;

impl CoreRuntime {
    /// Queue a message for its scope and make sure the debounce driver runs.
    pub(crate) fn enqueue(self: &Arc<Self>, message: InboundMessage) {
        // Topic groups key their queue by `chatId:threadId`, so each thread
        // debounces and runs independently; everything else stays on chat id.
        let scope = scope_key(&message);
        let outcome = {
            let mut pending = lock(&self.pending);
            pending.push(&scope, message, Instant::now())
        };
        if outcome.dropped > 0 {
            tracing::warn!(
                scope = %scope,
                queued = outcome.queued,
                dropped = outcome.dropped,
                "pending queue full; dropped the oldest queued message"
            );
        }
        tracing::debug!(scope = %scope, queued = outcome.queued, "message queued");
        self.persist_pending();
        self.ensure_pending_driver();
        self.pending_wakeup.notify_one();
    }

    /// Start the queue driver when a persisted batch was restored at startup.
    ///
    /// [`CoreRuntime::new`] restores the messages eagerly (so `/ps` and `/status`
    /// see them immediately) but does not spawn a task in a constructor. The
    /// CLI calls this once the bridge is inside its runtime.
    pub fn resume_pending(self: &Arc<Self>) {
        let scopes: Vec<(String, usize, Option<String>)> = {
            let pending = lock(&self.pending);
            pending
                .snapshot()
                .into_iter()
                .filter(|(_, msgs)| !msgs.is_empty())
                .map(|(scope, msgs)| {
                    let source_id = msgs.first().map(|m| m.message_id.0.clone());
                    (scope, msgs.len(), source_id)
                })
                .collect()
        };
        if scopes.is_empty() {
            return;
        }
        // Tell each conversation that the bridge is continuing work queued
        // before a restart. This is best effort and must never delay the run.
        if tokio::runtime::Handle::try_current().is_ok() {
            let bridge = Arc::clone(self);
            tokio::spawn(async move {
                for (scope, count, source_id) in scopes {
                    let chat_id = scope.split(':').next().unwrap_or(scope.as_str());
                    let locale = bridge.localizer_for_scope(&scope).await;
                    let text = larkline_i18n::tr!(locale, "chat.queue.restored", count = count);
                    if let Err(err) = reply::send_text(
                        &*bridge.transport,
                        &scope,
                        chat_id,
                        source_id.as_deref(),
                        text,
                    )
                    .await
                    {
                        tracing::warn!(
                            error = %err,
                            scope,
                            "cannot announce the restored pending queue"
                        );
                    }
                }
            });
        }
        self.ensure_pending_driver();
        self.pending_wakeup.notify_one();
        tracing::info!(
            restored = self.restored_pending.load(Ordering::Relaxed),
            "resuming the persisted pending queue"
        );
    }

    /// Messages restored from the previous process, for diagnostics.
    pub fn restored_pending_count(&self) -> usize {
        self.restored_pending.load(Ordering::Relaxed)
    }

    /// Write the in-memory queue through to disk in strict snapshot order.
    ///
    /// A sequence number is assigned while holding `self.pending`, and disk
    /// writes are serialized under `pending_persist_lock` so an earlier
    /// snapshot can never overwrite a newer one on disk.
    pub fn persist_pending(&self) {
        let (seq, snapshot) = {
            let pending = lock(&self.pending);
            let seq = self.pending_persist_seq.fetch_add(1, Ordering::SeqCst) + 1;
            (seq, pending.snapshot())
        };
        let _write_guard = lock(&self.pending_persist_lock);
        if seq <= self.pending_persisted_seq.load(Ordering::SeqCst) {
            return;
        }
        if let Err(err) = self
            .pending_store
            .save(&snapshot, chrono::Utc::now().timestamp_millis())
        {
            tracing::warn!(error = %err, "cannot persist the pending queue");
        } else {
            self.pending_persisted_seq.store(seq, Ordering::SeqCst);
        }
    }

    /// Queue a message and block its scope so no run starts.
    ///
    /// Test-only fixture for `/ps`: a blocked batch is exactly the state a
    /// message reaches while another run owns the scope, and unlike a plain
    /// [`CoreRuntime::enqueue`] it cannot race the 600ms driver timer.
    #[cfg(test)]
    pub(crate) fn queue_blocked_for_test(self: &Arc<Self>, message: InboundMessage) {
        let scope = scope_key(&message);
        let mut pending = lock(&self.pending);
        pending.block(&scope);
        pending.push(&scope, message, Instant::now());
    }

    /// Start the one queue driver task on first use.
    pub(super) fn ensure_pending_driver(self: &Arc<Self>) {
        if self.pending_driver_started.swap(true, Ordering::AcqRel) {
            return;
        }
        let bridge = Arc::clone(self);
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn(bridge.pending_driver());
            }
            Err(_) => {
                self.pending_driver_started.store(false, Ordering::Release);
                tracing::warn!("no tokio runtime available to start the pending queue driver");
            }
        }
    }

    /// Wake for the earliest quiet window, then start every due batch that can
    /// get a global slot.
    ///
    /// When the cap is reached the driver parks on `pending_wakeup` instead of
    /// re-polling a deadline that is already in the past. The wake can come
    /// from a [`RunGuard`] releasing its slot, from `/config` changing the cap,
    /// or from a newly queued message (which is then re-checked harmlessly).
    pub async fn pending_driver(self: Arc<Self>) {
        loop {
            loop {
                match self.start_due_batch(Instant::now()) {
                    BatchStart::Started => continue,
                    BatchStart::NoDueBatch => break,
                    BatchStart::AtCapacity => {
                        // A slot release has its own signal in addition to the
                        // pending wakeup, so a run future aborted before its
                        // RunGuard exists still wakes us.
                        tokio::select! {
                            _ = self.pending_wakeup.notified() => {}
                            _ = self.run_limit.slot_released() => {}
                        }
                        break;
                    }
                }
            }

            let deadline = lock(&self.pending).next_deadline();
            match deadline {
                Some(deadline) => {
                    tokio::select! {
                        _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {}
                        _ = self.pending_wakeup.notified() => {}
                    }
                }
                None => self.pending_wakeup.notified().await,
            }
        }
    }

    /// Claim the next due batch *and* a global run slot, without spawning.
    ///
    /// The caller must hold the pending lock: `take_due` marks the scope
    /// blocked, and the claim has to stay atomic with `/stop` and with the
    /// registration in `active` that `start_due_batch` performs.
    ///
    /// A due batch with no free slot is **not** removed from the queue, so its
    /// messages are never dropped and the scope stays unblocked until a real
    /// run takes it.
    pub(super) fn claim_due_batch_locked(
        &self,
        pending: &mut PendingQueue<InboundMessage>,
        now: Instant,
    ) -> BatchClaim {
        let due = pending
            .next_deadline()
            .is_some_and(|deadline| deadline <= now);
        if !due {
            return BatchClaim::NoDueBatch;
        }

        let Some(permit) = self.run_limit.try_acquire() else {
            tracing::debug!(
                active = self.run_limit.active(),
                cap = self.run_limit.cap(),
                "global run cap reached; leaving due batch queued"
            );
            return BatchClaim::AtCapacity;
        };

        let Some((scope, batch)) = pending.take_due(now) else {
            // The deadline disappeared between the check and take_due (only
            // possible if another caller violates the pending-lock contract).
            drop(permit);
            return BatchClaim::NoDueBatch;
        };

        BatchClaim::Claimed(ClaimedBatch {
            scope,
            batch,
            permit,
        })
    }

    /// Take the next due batch and spawn its run, atomically with respect to
    /// `/stop`.
    ///
    /// The pending lock is held until the run is registered in `active`, so a
    /// concurrent stop either sees no run at all (and the batch stays queued)
    /// or sees the registered run and aborts it. The global slot is moved into
    /// [`RunGuard`], which releases it on normal completion *and* on abort.
    pub(super) fn start_due_batch(self: &Arc<Self>, now: Instant) -> BatchStart {
        let mut pending = lock(&self.pending);
        let ClaimedBatch {
            scope,
            batch,
            permit,
        } = match self.claim_due_batch_locked(&mut pending, now) {
            BatchClaim::Claimed(claimed) => claimed,
            BatchClaim::NoDueBatch => return BatchStart::NoDueBatch,
            BatchClaim::AtCapacity => return BatchStart::AtCapacity,
        };

        let id = self.next_run_id.fetch_add(1, Ordering::Relaxed);
        // The task waits until it is registered before doing any work, so a
        // run that finishes immediately cannot strand its block.
        let (start, ready) = tokio::sync::oneshot::channel();
        let bridge = Arc::clone(self);
        let task_scope = scope.clone();
        let interrupt = RunInterrupt::new();
        let run_interrupt = Arc::clone(&interrupt);
        // Approval decisions are delivered to the run task through this
        // channel; the broker is registered in `active` for card clicks.
        let operator = batch
            .first()
            .map(message_sender_id)
            .unwrap_or_default()
            .to_string();
        let (interaction_tx, interaction_rx) = tokio::sync::mpsc::unbounded_channel();
        let interactions = Arc::new(RunInteractions {
            operator: operator.clone(),
            tx: interaction_tx,
        });
        // Snapshot the session generation while the run is still atomically
        // registered: a `/clear`/`/session` that lands after this point bumps
        // the generation and the finishing run must not re-save its session.
        let generation = self.scope_generation(&scope);
        let handle = tokio::spawn(async move {
            let _ = ready.await;
            let _guard = RunGuard {
                bridge: Arc::clone(&bridge),
                scope: task_scope,
                id,
                permit: Some(permit),
            };
            if let Err(err) = bridge
                .run_batch(
                    batch,
                    run_interrupt,
                    generation,
                    id,
                    operator,
                    interaction_rx,
                )
                .await
            {
                tracing::error!(error = %err, "agent run failed");
            }
        });

        let mut active = lock(&self.active);
        active.retain(|_, run| !run.abort.is_finished());
        active.insert(
            scope,
            ActiveRun {
                id,
                abort: handle.abort_handle(),
                interrupt: Some(interrupt),
                interactions: Some(interactions),
            },
        );
        drop(active);
        drop(pending);
        // The batch is now owned by the run; remove it from the durable queue
        // before the agent starts (at-most-once delivery).
        self.persist_pending();
        let _ = start.send(());
        BatchStart::Started
    }

    /// Spawn and register a run that has no pending queue (comment / meeting).
    ///
    /// The task is gated on a `ready` signal until its entry is visible in
    /// [`CoreRuntime::active`], so `/stop` either sees the run and aborts it or sees
    /// nothing at all. The returned guard inside the task removes the entry on
    /// normal completion *and* on abort; the run future owns its global
    /// [`RunPermit`](crate::chat::limit::RunPermit), so aborting also releases
    /// the slot and drops the agent child (`kill_on_drop`).
    ///
    /// Returns the task handle so the meeting manager can keep its own
    /// per-meeting abort map in sync (it aborts the same task).
    pub fn spawn_tracked<F>(self: &Arc<Self>, scope: &str, future: F) -> JoinHandle<()>
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let id = self.next_run_id.fetch_add(1, Ordering::Relaxed);
        let (start, ready) = tokio::sync::oneshot::channel();
        let bridge = Arc::clone(self);
        let task_scope = scope.to_string();
        let handle = tokio::spawn(async move {
            let _ = ready.await;
            let _guard = TrackedRunGuard {
                bridge: Arc::clone(&bridge),
                scope: task_scope,
                id,
            };
            future.await;
        });

        let mut active = lock(&self.active);
        active.retain(|_, run| !run.abort.is_finished());
        if let Some(previous) = active.insert(
            scope.to_string(),
            ActiveRun {
                id,
                abort: handle.abort_handle(),
                // Comment/meeting runs own their agent loop and keep the
                // historic immediate abort; there is no shared loop to signal.
                interrupt: None,
                interactions: None,
            },
        ) {
            // Callers serialize per scope (the comment guard / meeting map),
            // but never leave an old task running unregistered if they race.
            tracing::warn!(scope, "replacing an already active run for this scope");
            previous.abort.abort();
        }
        drop(active);
        let _ = start.send(());
        handle
    }

    /// Run finished (or was aborted): release its scope for the next batch.
    ///
    /// Only the run that still owns the scope may unblock it, so a guard from
    /// a delayed abort can never clear its successor's block. Every guard
    /// still wakes the driver, because it may just have released the global
    /// run slot (the permit is dropped before this call) even when a newer run
    /// already owns the scope.
    pub fn finish_run(&self, scope: &str, id: u64) {
        let mut pending = lock(&self.pending);
        let owns = {
            let mut active = lock(&self.active);
            match active.get(scope) {
                Some(run) if run.id == id => {
                    active.remove(scope);
                    true
                }
                _ => false,
            }
        };
        if owns {
            pending.unblock(scope, Instant::now());
        }
        drop(pending);
        self.pending_wakeup.notify_one();
    }

    /// Abort or cooperatively interrupt a live run.
    ///
    /// Runs driven by [`CoreRuntime::run_batch`] carry a [`RunInterrupt`]: the flag
    /// is set and the run loop finalizes normally. Comment/meeting runs have no
    /// shared loop, so they keep the immediate abort semantics.
    ///
    /// The caller must hold the pending lock (lock order is pending -> active)
    /// when it also wants the queue cleanup to be atomic with registration.
    /// Returns `(stopped, cooperative)`.
    pub(super) fn request_stop(self: &Arc<Self>, scope: &str) -> (bool, bool) {
        let active = lock(&self.active);
        let Some((id, interrupt)) = active
            .get(scope)
            .filter(|run| !run.abort.is_finished())
            .map(|run| (run.id, run.interrupt.clone()))
        else {
            return (false, false);
        };
        drop(active);
        match interrupt {
            Some(signal) => {
                signal.request();
                self.spawn_stop_watchdog(scope.to_string(), id);
                (true, true)
            }
            None => {
                let mut active = lock(&self.active);
                // Re-check the id: a run may have finished and a successor
                // registered between the decision above and this lock.
                if active.get(scope).is_some_and(|run| run.id == id)
                    && let Some(run) = active.remove(scope)
                {
                    run.abort.abort();
                }
                (true, false)
            }
        }
    }

    /// Last-resort abort for a cooperative stop.
    ///
    /// Fires only when the same run is still registered after
    /// [`STOP_WATCHDOG`] — a normal stop has already been removed by its
    /// [`RunGuard`] and must not be touched. This exists for a hung agent kill
    /// or card write during `finalize`, not for the normal path.
    pub(super) fn spawn_stop_watchdog(self: &Arc<Self>, scope: String, id: u64) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            tracing::warn!(scope, "no tokio runtime to arm the stop watchdog");
            return;
        };
        let bridge = Arc::clone(self);
        runtime.spawn(async move {
            tokio::time::sleep(STOP_WATCHDOG).await;
            let active = lock(&bridge.active);
            if let Some(run) = active.get(&scope)
                && run.id == id
                && !run.abort.is_finished()
            {
                tracing::warn!(
                    scope,
                    run_id = id,
                    "cooperative stop did not finalize in time; aborting the run"
                );
                run.abort.abort();
            }
        });
    }

    /// Scope-level session generation, bumped by `/clear`, `/cd`,
    /// `/session project|agent` and other session resets. A run captures it at
    /// claim time and only saves a session while the generation is unchanged.
    pub fn scope_generation(&self, scope: &str) -> u64 {
        lock(&self.run_generations).get(scope).copied().unwrap_or(0)
    }

    /// Invalidate session saves from runs that started before a reset.
    pub(crate) fn bump_scope_generation(&self, scope: &str) {
        let mut generations = lock(&self.run_generations);
        let next = generations.get(scope).copied().unwrap_or(0) + 1;
        generations.insert(scope.to_string(), next);
    }

    /// Clear the scope's session and invalidate any in-flight run's save.
    pub(crate) async fn reset_scope_session(&self, scope: &str) -> Result<(), String> {
        self.bump_scope_generation(scope);
        self.scope_usage
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(scope);
        self.init_drafts
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(scope);
        self.sessions
            .clear(scope)
            .await
            .map_err(|err| err.to_string())
    }

    /// `/stop` and the card stop button: abort the run, drop its queued
    /// follow-up batch, and clear the block so the chat can be used again.
    ///
    /// Works for every run kind registered in [`CoreRuntime::active`]: an IM batch
    /// under its chat/topic scope, a comment run under `comment:<hash>`, or a
    /// meeting run under `meeting:<id>`. The pending-queue cleanup is a no-op
    /// for scopes that have no queue.
    pub fn stop_scope(self: &Arc<Self>, scope: &str) -> (bool, usize) {
        // Holding the pending lock makes stop atomic with respect to a driver
        // that is registering a new batch (same lock order as `start_due_batch`).
        let mut pending = lock(&self.pending);
        let (mut stopped, cooperative) = self.request_stop(scope);
        if let Some(handle) = self
            .tool_runs
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(scope)
        {
            handle.abort();
            stopped = true;
        }
        let dropped = pending.cancel(scope).len();
        // A cooperative run keeps the scope blocked until its `finalize` ends
        // (`RunGuard::finish_run` unblocks it). Unblocking here would let a new
        // batch replace the active entry while the stopped run is still
        // finalizing, which would also disarm its last-resort watchdog.
        if !cooperative {
            pending.unblock(scope, Instant::now());
        }
        drop(pending);
        if dropped > 0 {
            self.persist_pending();
        }
        self.pending_wakeup.notify_one();
        (stopped, dropped)
    }

    /// Whether a run is currently registered under `scope`.
    ///
    /// Used by `/status` (through the collected scope list) and by tests that
    /// assert an abort removed the entry. Finished tasks are treated as gone
    /// even if their guard has not run yet.
    pub fn is_scope_active(&self, scope: &str) -> bool {
        lock(&self.active)
            .get(scope)
            .is_some_and(|run| !run.abort.is_finished())
    }

    /// Drop the scope's queued batch (any handled command does this).
    pub fn discard_pending(&self, scope: &str) -> usize {
        let dropped = {
            let mut pending = lock(&self.pending);
            pending.cancel(scope).len()
        };
        if dropped > 0 {
            self.persist_pending();
        }
        self.pending_wakeup.notify_one();
        dropped
    }
}
