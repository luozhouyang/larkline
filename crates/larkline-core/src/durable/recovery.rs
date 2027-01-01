//! Startup recovery for durable runtime state.
//!
//! When larkline restarts, in-flight turns and pending interactions from the
//! previous process must not silently disappear or be replayed.
//!
//! ## Flow
//!
//! 1. Load every active turn via [`TurnRepository::list_recoverable`].
//! 2. Ask the injected [`ProviderTurnInspector`] about each turn:
//!    * `Interrupted` (provider confirms the turn/session was closed or
//!      interrupted) -> transition the turn to `Interrupted`;
//!    * `Unknown` (status cannot be confirmed) -> transition the turn to
//!      `Unknown`;
//!    * `Running` (provider confirms it is still alive) -> leave untouched.
//!      Terminal turns are never inspected and no prompt is ever replayed.
//! 3. Stale agent sessions belonging to terminalised turns are closed/failed
//!    through [`AgentSessionRepository`].
//! 4. Expire due interactions, then cancel every remaining pending
//!    interaction (a callback from the previous process can no longer be
//!    answered safely).
//! 5. Count due outbox entries so the dispatcher can drain them after startup.
//!
//! The manager only mutates state through repository ports; it holds no
//! agent driver and therefore cannot resend the original prompt.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};

use larkline_contract::ports::time::Clock;
use larkline_kernel::config::RecoveryPolicy;
use larkline_kernel::domain::agent_event::AgentEvent;
use larkline_kernel::domain::{
    AgentError, AgentErrorKind, AgentSession, AgentSessionStatus, InteractionResponse,
    InteractionStatus, SessionId, TurnStatus,
};

use crate::permissions::{expiry_response_for, interaction_deadline};
use larkline_contract::model::durable::{
    OutboxEntry, OutboxStatus, RecoverableTurn, RecoveryReport, StoredEvent, UnknownTurnReason,
};
use larkline_contract::ports::durable::{
    AgentSessionRepository, DurableTransactionPort, EventRepository, InteractionRepository,
    OutboxRepository, TurnRepository, TurnTransition,
};
use larkline_contract::ports::repositories::RepositoryError;

/// Provider-confirmed state for a turn that was active when larkline stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderTurnState {
    /// Provider reports the turn/session as interrupted or already closed.
    Interrupted,
    /// Provider confirms the turn is still running (for example an external
    /// supervisor owns it). Recovery leaves the turn untouched.
    Running,
    /// Provider state could not be confirmed (process gone, provider
    /// unavailable, no native session). The turn becomes `Unknown`.
    Unknown,
}

/// Checks provider/session state for a previously active turn.
#[async_trait]
pub trait ProviderTurnInspector: Send + Sync {
    async fn inspect(&self, turn: &RecoverableTurn) -> ProviderTurnState;
}

/// Default inspector used when no provider probe is available: every active
/// turn is treated as unconfirmable and becomes `Unknown` (never replayed).
#[derive(Debug, Default, Clone, Copy)]
pub struct UnknownProviderInspector;

#[async_trait]
impl ProviderTurnInspector for UnknownProviderInspector {
    async fn inspect(&self, _turn: &RecoverableTurn) -> ProviderTurnState {
        ProviderTurnState::Unknown
    }
}

/// Persisted terminal event found on a turn that never completed finalization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PersistedTerminalEvent {
    Completed,
    Failed { error: Option<AgentError> },
    Cancelled,
}

impl PersistedTerminalEvent {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Completed => "turn_completed",
            Self::Failed { .. } => "turn_failed",
            Self::Cancelled => "turn_cancelled",
        }
    }
}

/// Deterministic final reply reconstructed by an application-specific hook.
/// The returned outbox entry must use the turn-scoped deterministic id and
/// aggregate key so retries cannot create a duplicate final reply.
#[async_trait]
pub trait RecoveryFinalReplyReconstructor: Send + Sync {
    async fn reconstruct(
        &self,
        turn: &RecoverableTurn,
        events: &[StoredEvent],
        terminal: &PersistedTerminalEvent,
    ) -> Option<OutboxEntry>;
}

/// Production reconstructor for turns whose origin metadata and assistant
/// content were persisted before the crash. It only rebuilds text/markdown
/// replies; card replies require the original rendered card and therefore stay
/// `Unknown` rather than fabricating a different message.
#[derive(Debug, Default, Clone, Copy)]
pub struct DefaultFinalReplyReconstructor;

#[async_trait]
impl RecoveryFinalReplyReconstructor for DefaultFinalReplyReconstructor {
    async fn reconstruct(
        &self,
        turn: &RecoverableTurn,
        events: &[StoredEvent],
        terminal: &PersistedTerminalEvent,
    ) -> Option<OutboxEntry> {
        if !matches!(terminal, PersistedTerminalEvent::Completed) {
            return None;
        }
        let origin = turn.origin.as_ref()?;
        let payload = if let Some(snapshot) = turn.final_reply.as_ref() {
            let mut effect = validated_snapshot(snapshot, origin)?;
            // If a live card binding was persisted prior to the crash and the
            // snapshot did not yet capture continuation ids, attach them so
            // outbox delivery reuses/retires pre-crash continuation cards.
            if let Some(binding) = turn.card_binding.as_ref()
                && !binding.paused
                && !binding.continuation_message_ids.is_empty()
            {
                match &mut effect {
                    larkline_contract::model::OutboxEffect::CardUpdate {
                        continuation_message_ids,
                        ..
                    }
                    | larkline_contract::model::OutboxEffect::Cards {
                        message_id: Some(_),
                        continuation_message_ids,
                        ..
                    } if continuation_message_ids.is_empty() => {
                        *continuation_message_ids = binding.continuation_message_ids.clone();
                    }
                    _ => {}
                }
            }
            effect.into_payload()
        } else {
            if origin.reply_mode.eq_ignore_ascii_case("card") {
                return None;
            }
            let body = final_assistant_text(events)?;
            let route = larkline_contract::model::OutboxReplyRoute {
                scope: origin.scope.clone(),
                chat_id: origin.chat_id.clone(),
                source_message_id: (!origin.source_message_id.is_empty())
                    .then(|| origin.source_message_id.clone()),
            };
            let effect = if origin.reply_mode.eq_ignore_ascii_case("text") {
                larkline_contract::model::OutboxEffect::Text { route, text: body }
            } else if origin.reply_mode.eq_ignore_ascii_case("markdown") {
                larkline_contract::model::OutboxEffect::Markdown {
                    route,
                    markdown: body,
                }
            } else {
                return None;
            };
            effect.into_payload()
        };
        Some(OutboxEntry {
            id: format!("outbox-final-{}", turn.turn.id.as_str()),
            profile_id: origin.profile_id.clone(),
            conversation_id: None,
            aggregate_id: format!("{}:final", turn.turn.id.as_str()),
            aggregate_version: 1,
            destination: origin.chat_id.clone(),
            payload,
            status: OutboxStatus::Pending,
            attempts: 0,
            next_attempt_at: None,
            last_error: None,
            created_at: Utc::now(),
            sent_at: None,
        })
    }
}

/// Validate a persisted final reply snapshot before it can be replayed from
/// recovery. The snapshot must decode as a valid [`OutboxEffect`], target the
/// same scope/chat/source, and match the persisted reply mode; corrupt or
/// mismatched snapshots are ignored so the turn is parked in `Unknown` instead
/// of fabricating a reply.
fn validated_snapshot(
    snapshot: &serde_json::Value,
    origin: &larkline_contract::model::durable::TurnOrigin,
) -> Option<larkline_contract::model::OutboxEffect> {
    let effect = larkline_contract::model::OutboxEffect::from_payload(snapshot).ok()?;
    let route = effect.route();
    let source_message_id = route.source_message_id.as_deref().unwrap_or_default();
    if route.scope != origin.scope
        || route.chat_id != origin.chat_id
        || source_message_id != origin.source_message_id
    {
        return None;
    }
    let kind = effect.kind();
    let mode_ok = match origin.reply_mode.to_ascii_lowercase().as_str() {
        "text" => kind == "text",
        "markdown" => matches!(kind, "markdown" | "card" | "card_update" | "cards"),
        "card" => matches!(kind, "card" | "card_update" | "cards"),
        _ => false,
    };
    mode_ok.then_some(effect)
}

/// Return the last non-empty assistant message text found in the persisted
/// event stream. Tool/thinking deltas are ignored.
fn final_assistant_text(events: &[StoredEvent]) -> Option<String> {
    use larkline_kernel::domain::MessageRole;
    use larkline_kernel::domain::agent_event::AgentEvent;

    let mut in_assistant = false;
    let mut current = String::new();
    let mut last = String::new();
    for event in events {
        match &event.envelope.event {
            AgentEvent::MessageStarted { role, .. } => {
                if in_assistant && !current.trim().is_empty() {
                    last = std::mem::take(&mut current);
                } else {
                    current.clear();
                }
                in_assistant = matches!(role, MessageRole::Assistant);
            }
            AgentEvent::TextDelta { text, .. } if in_assistant => {
                current.push_str(text);
            }
            AgentEvent::MessageCompleted { .. } => {
                if in_assistant && !current.trim().is_empty() {
                    last = std::mem::take(&mut current);
                }
                in_assistant = false;
            }
            _ => {}
        }
    }
    if !in_assistant && current.trim().is_empty() {
        return (!last.trim().is_empty()).then_some(last);
    }
    if !current.trim().is_empty() {
        last = current;
    }
    (!last.trim().is_empty()).then_some(last)
}

/// Coordinates startup recovery over durable repository ports.
pub struct RecoveryManager {
    turns: Arc<dyn TurnRepository>,
    events: Option<Arc<dyn EventRepository>>,
    interactions: Arc<dyn InteractionRepository>,
    outbox: Arc<dyn OutboxRepository>,
    agent_sessions: Arc<dyn AgentSessionRepository>,
    inspector: Arc<dyn ProviderTurnInspector>,
    clock: Arc<dyn Clock>,
    policy: RecoveryPolicy,
    transactions: Option<Arc<dyn DurableTransactionPort>>,
    reconstructor: Option<Arc<dyn RecoveryFinalReplyReconstructor>>,
}

impl RecoveryManager {
    pub fn new(
        turns: Arc<dyn TurnRepository>,
        interactions: Arc<dyn InteractionRepository>,
        outbox: Arc<dyn OutboxRepository>,
        agent_sessions: Arc<dyn AgentSessionRepository>,
        inspector: Arc<dyn ProviderTurnInspector>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            turns,
            events: None,
            interactions,
            outbox,
            agent_sessions,
            inspector,
            clock,
            policy: RecoveryPolicy::default(),
            transactions: None,
            reconstructor: None,
        }
    }

    /// Attach the event repository so recovery can detect a terminal event
    /// persisted before its turn/outbox transaction completed.
    pub fn with_events(mut self, events: Arc<dyn EventRepository>) -> Self {
        self.events = Some(events);
        self
    }

    pub fn with_policy(mut self, policy: RecoveryPolicy) -> Self {
        self.policy = policy;
        self
    }

    pub fn with_transactions(mut self, transactions: Arc<dyn DurableTransactionPort>) -> Self {
        self.transactions = Some(transactions);
        self
    }

    pub fn with_reconstructor(
        mut self,
        reconstructor: Arc<dyn RecoveryFinalReplyReconstructor>,
    ) -> Self {
        self.reconstructor = Some(reconstructor);
        self
    }

    /// Run one startup recovery pass and return what changed.
    pub async fn recover(&self) -> Result<RecoveryReport, RepositoryError> {
        let now = clock_now(self.clock.as_ref());
        let mut report = RecoveryReport::default();

        let recoverable = self.turns.list_recoverable().await?;
        let mut session_cache: HashMap<SessionId, Vec<AgentSession>> = HashMap::new();

        for recoverable_turn in &recoverable {
            let persisted_terminal = self.persisted_terminal_event(recoverable_turn).await?;
            let current = recoverable_turn.turn.status;

            if let Some(terminal) = persisted_terminal.as_ref() {
                report.terminal_event_turns += 1;
                if self.policy == RecoveryPolicy::Reconcile
                    && matches!(terminal, PersistedTerminalEvent::Completed)
                    && let Some(reconstructor) = self.reconstructor.as_ref()
                    && let Some(transactions) = self.transactions.as_ref()
                {
                    let events = match self.events.as_ref() {
                        Some(events) => events.list_by_turn(&recoverable_turn.turn.id).await?,
                        None => Vec::new(),
                    };
                    if let Some(outbox) = reconstructor
                        .reconstruct(recoverable_turn, &events, terminal)
                        .await
                    {
                        let transition = TurnTransition {
                            turn_id: recoverable_turn.turn.id.clone(),
                            expected: current,
                            next: TurnStatus::Completed,
                            error: None,
                        };
                        let result = transactions
                            .finalize_turn_with_outbox(&transition, &outbox)
                            .await?;
                        if result.turn_updated {
                            report.recovered_turns += 1;
                            report.reconstructed_turns += 1;
                            self.mark_agent_session(
                                recoverable_turn,
                                AgentSessionStatus::Closed,
                                &mut session_cache,
                            )
                            .await?;
                            continue;
                        }
                    }
                }
            }

            let (next, error) = if let Some(terminal) = persisted_terminal.as_ref() {
                match self.policy {
                    RecoveryPolicy::Reconcile
                        if matches!(terminal, PersistedTerminalEvent::Failed { .. }) =>
                    {
                        let failed_error = match terminal {
                            PersistedTerminalEvent::Failed { error } => {
                                error.clone().unwrap_or_else(|| {
                                    AgentError::with_kind(
                                        AgentErrorKind::Unknown,
                                        "terminal turn_failed event persisted before finalization",
                                    )
                                })
                            }
                            _ => unreachable!(),
                        };
                        (TurnStatus::Failed, failed_error)
                    }
                    RecoveryPolicy::Reconcile
                        if matches!(terminal, PersistedTerminalEvent::Cancelled) =>
                    {
                        (
                            TurnStatus::Cancelled,
                            AgentError::with_kind(
                                AgentErrorKind::Cancelled,
                                "terminal turn_cancelled event persisted before finalization",
                            ),
                        )
                    }
                    _ => {
                        let detail = if self.policy == RecoveryPolicy::MarkUnknown {
                            "recovery policy mark_unknown"
                        } else if self.reconstructor.is_none() {
                            "reconstructor unavailable"
                        } else if recoverable_turn.origin.is_none() {
                            "missing turn origin"
                        } else {
                            "reply could not be reconstructed"
                        };
                        (
                            TurnStatus::Unknown,
                            AgentError::with_kind(
                                AgentErrorKind::Unknown,
                                format!(
                                    "terminal event `{}` was persisted before turn/outbox finalization ({detail}); replay blocked",
                                    terminal.kind()
                                ),
                            ),
                        )
                    }
                }
            } else {
                let state = self.inspector.inspect(recoverable_turn).await;
                match state {
                    ProviderTurnState::Interrupted => (
                        TurnStatus::Interrupted,
                        AgentError::with_kind(
                            AgentErrorKind::Cancelled,
                            "provider confirmed turn interrupted during recovery",
                        ),
                    ),
                    ProviderTurnState::Unknown => (
                        TurnStatus::Unknown,
                        AgentError::with_kind(
                            AgentErrorKind::Unknown,
                            "turn state could not be confirmed during recovery",
                        ),
                    ),
                    ProviderTurnState::Running => continue,
                }
            };

            let unknown_reason = (next == TurnStatus::Unknown).then(|| {
                if persisted_terminal.is_some() {
                    if self.policy == RecoveryPolicy::MarkUnknown {
                        UnknownTurnReason::TerminalEventBlocked
                    } else if self.reconstructor.is_none() {
                        UnknownTurnReason::ReconstructorUnavailable
                    } else if recoverable_turn.origin.is_none() {
                        UnknownTurnReason::MissingOrigin
                    } else {
                        UnknownTurnReason::ReplyNotReconstructable
                    }
                } else {
                    UnknownTurnReason::ProviderUnconfirmed
                }
                .as_str()
            });
            let changed = self
                .turns
                .update_status_with_reason(
                    &recoverable_turn.turn.id,
                    current,
                    next,
                    Some(&error),
                    unknown_reason,
                )
                .await?;
            if !changed {
                continue;
            }

            report.recovered_turns += 1;
            match next {
                TurnStatus::Interrupted => report.interrupted_turns += 1,
                TurnStatus::Unknown => report.unknown_turns += 1,
                _ => {}
            }

            let session_status = match next {
                TurnStatus::Interrupted | TurnStatus::Cancelled | TurnStatus::Completed => {
                    AgentSessionStatus::Closed
                }
                TurnStatus::Unknown | TurnStatus::Failed => AgentSessionStatus::Failed,
                _ => continue,
            };
            self.mark_agent_session(recoverable_turn, session_status, &mut session_cache)
                .await?;
        }

        // Expire due interactions with the same default-deny/cancel payloads
        // PermissionManager persists (never status-only), then close
        // everything still non-terminal as Cancelled. Both transitions count
        // toward `closed_interactions`.
        let mut closed_interactions = 0usize;
        for interaction in self.interactions.list_pending().await? {
            if interaction.status.is_terminal() {
                continue;
            }
            let due = interaction_deadline(&interaction).is_none_or(|deadline| now >= deadline);
            if !due {
                continue;
            }
            let response = expiry_response_for(&interaction);
            let changed = self
                .interactions
                .resolve(
                    &interaction.id,
                    InteractionStatus::Expired,
                    None,
                    Some(&response),
                    now,
                )
                .await?;
            if changed {
                closed_interactions += 1;
            }
        }
        let cancel_response = InteractionResponse::Cancelled {
            reason: "larkline restarted before the interaction was answered".to_string(),
        };
        for interaction in self.interactions.list_pending().await? {
            if interaction.status.is_terminal() {
                continue;
            }
            let changed = self
                .interactions
                .resolve(
                    &interaction.id,
                    InteractionStatus::Cancelled,
                    None,
                    Some(&cancel_response),
                    now,
                )
                .await?;
            if changed {
                closed_interactions += 1;
            }
        }
        report.closed_interactions = closed_interactions;

        let due = self.outbox.due(now, usize::MAX).await?;
        report.due_outbox = due.len();

        Ok(report)
    }

    /// Alias for [`Self::recover`].
    pub async fn run(&self) -> Result<RecoveryReport, RepositoryError> {
        self.recover().await
    }

    async fn persisted_terminal_event(
        &self,
        recoverable_turn: &RecoverableTurn,
    ) -> Result<Option<PersistedTerminalEvent>, RepositoryError> {
        let Some(events) = self.events.as_ref() else {
            return Ok(None);
        };
        for stored in events.list_by_turn(&recoverable_turn.turn.id).await? {
            let terminal = match &stored.envelope.event {
                AgentEvent::TurnCompleted => Some(PersistedTerminalEvent::Completed),
                AgentEvent::TurnFailed { error } => Some(PersistedTerminalEvent::Failed {
                    error: Some(error.clone()),
                }),
                AgentEvent::TurnCancelled => Some(PersistedTerminalEvent::Cancelled),
                _ => None,
            };
            if terminal.is_some() {
                return Ok(terminal);
            }
        }
        Ok(None)
    }

    async fn mark_agent_session(
        &self,
        recoverable_turn: &RecoverableTurn,
        status: AgentSessionStatus,
        cache: &mut HashMap<SessionId, Vec<AgentSession>>,
    ) -> Result<(), RepositoryError> {
        let session_id = &recoverable_turn.turn.session_id;
        if !cache.contains_key(session_id) {
            let sessions = self.agent_sessions.list_by_session(session_id).await?;
            cache.insert(session_id.clone(), sessions);
        }
        let Some(sessions) = cache.get_mut(session_id) else {
            return Ok(());
        };
        let Some(agent_session) = sessions
            .iter_mut()
            .find(|session| session.id == recoverable_turn.turn.agent_session_id)
        else {
            return Ok(());
        };
        // Only stale live sessions are rewritten; an already idle/closed/failed
        // session is left exactly as recorded.
        if !matches!(
            agent_session.status,
            AgentSessionStatus::Starting | AgentSessionStatus::Active
        ) {
            return Ok(());
        }
        agent_session.status = status;
        self.agent_sessions.upsert(agent_session).await?;
        Ok(())
    }
}

fn clock_now(clock: &dyn Clock) -> DateTime<Utc> {
    DateTime::<Utc>::from_timestamp_millis(clock.now_ms())
        .unwrap_or_else(|| DateTime::<Utc>::from_timestamp_millis(0).expect("epoch is valid"))
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicI64, Ordering};

    use chrono::{Duration as ChronoDuration, TimeZone};
    use serde_json::json;

    use larkline_kernel::domain::ids::{
        AgentSessionRecordId, InteractionId, ProfileId, ProviderId, TurnId,
    };
    use larkline_kernel::domain::interaction::{
        PermissionKind, PermissionOption, PermissionRequest,
    };
    use larkline_kernel::domain::permission::PermissionOptionKind;
    use larkline_kernel::domain::{
        AgentSessionRecordId as AgentSessionId, AgentTransport, InteractionPayload,
        PendingInteraction, QuestionRequest, Resumability, Turn,
    };

    struct FakeClock {
        now_ms: AtomicI64,
    }

    impl FakeClock {
        fn new(ms: i64) -> Self {
            Self {
                now_ms: AtomicI64::new(ms),
            }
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
    struct FakeState {
        turns: Mutex<Vec<Turn>>,
        agent_sessions: Mutex<Vec<AgentSession>>,
        interactions: Mutex<Vec<PendingInteraction>>,
        outbox: Mutex<Vec<larkline_contract::model::durable::OutboxEntry>>,
        inserted_turns: Mutex<usize>,
        enqueued_outbox: Mutex<usize>,
    }

    impl FakeState {
        fn turn(&self, id: &TurnId) -> Turn {
            self.turns
                .lock()
                .unwrap()
                .iter()
                .find(|turn| &turn.id == id)
                .cloned()
                .expect("turn exists")
        }

        fn interaction(&self, id: &InteractionId) -> PendingInteraction {
            self.interactions
                .lock()
                .unwrap()
                .iter()
                .find(|interaction| &interaction.id == id)
                .cloned()
                .expect("interaction exists")
        }

        fn agent_session(&self, id: &AgentSessionRecordId) -> AgentSession {
            self.agent_sessions
                .lock()
                .unwrap()
                .iter()
                .find(|session| &session.id == id)
                .cloned()
                .expect("agent session exists")
        }
    }

    #[async_trait]
    impl TurnRepository for FakeState {
        async fn insert(&self, turn: &Turn) -> Result<(), RepositoryError> {
            *self.inserted_turns.lock().unwrap() += 1;
            self.turns.lock().unwrap().push(turn.clone());
            Ok(())
        }

        async fn get(&self, id: &TurnId) -> Result<Option<Turn>, RepositoryError> {
            Ok(self
                .turns
                .lock()
                .unwrap()
                .iter()
                .find(|turn| &turn.id == id)
                .cloned())
        }

        async fn find_by_idempotency_key(
            &self,
            key: &str,
        ) -> Result<Option<Turn>, RepositoryError> {
            Ok(self
                .turns
                .lock()
                .unwrap()
                .iter()
                .find(|turn| turn.idempotency_key == key)
                .cloned())
        }

        async fn update_status(
            &self,
            id: &TurnId,
            expected: TurnStatus,
            next: TurnStatus,
            error: Option<&AgentError>,
        ) -> Result<bool, RepositoryError> {
            let mut turns = self.turns.lock().unwrap();
            let Some(turn) = turns.iter_mut().find(|turn| &turn.id == id) else {
                return Ok(false);
            };
            if turn.status != expected || !expected.can_transition_to(next) {
                return Ok(false);
            }
            turn.status = next;
            if let Some(error) = error {
                turn.error = Some(error.clone());
            }
            Ok(true)
        }

        async fn list_by_session(
            &self,
            session_id: &SessionId,
        ) -> Result<Vec<Turn>, RepositoryError> {
            Ok(self
                .turns
                .lock()
                .unwrap()
                .iter()
                .filter(|turn| &turn.session_id == session_id)
                .cloned()
                .collect())
        }

        async fn next_sequence(&self, session_id: &SessionId) -> Result<u64, RepositoryError> {
            let max = self
                .turns
                .lock()
                .unwrap()
                .iter()
                .filter(|turn| &turn.session_id == session_id)
                .map(|turn| turn.sequence)
                .max()
                .unwrap_or(0);
            Ok(max + 1)
        }

        async fn list_recoverable(&self) -> Result<Vec<RecoverableTurn>, RepositoryError> {
            let agent_sessions = self.agent_sessions.lock().unwrap().clone();
            let mut result = Vec::new();
            for turn in self.turns.lock().unwrap().iter() {
                if !turn.status.is_active() {
                    continue;
                }
                let Some(agent_session) = agent_sessions
                    .iter()
                    .find(|session| session.id == turn.agent_session_id)
                else {
                    continue;
                };
                result.push(RecoverableTurn {
                    turn: turn.clone(),
                    provider_id: agent_session.provider_id,
                    native_session_id: agent_session.native_session_id.clone(),
                    runtime_id: agent_session.runtime_id.clone(),
                    origin: None,
                    final_reply: None,
                    card_binding: None,
                });
            }
            Ok(result)
        }
    }

    #[async_trait]
    impl AgentSessionRepository for FakeState {
        async fn upsert(&self, session: &AgentSession) -> Result<(), RepositoryError> {
            let mut sessions = self.agent_sessions.lock().unwrap();
            if let Some(existing) = sessions.iter_mut().find(|s| s.id == session.id) {
                *existing = session.clone();
            } else {
                sessions.push(session.clone());
            }
            Ok(())
        }

        async fn get(
            &self,
            id: &AgentSessionRecordId,
        ) -> Result<Option<AgentSession>, RepositoryError> {
            Ok(self
                .agent_sessions
                .lock()
                .unwrap()
                .iter()
                .find(|session| &session.id == id)
                .cloned())
        }

        async fn list_by_session(
            &self,
            session_id: &SessionId,
        ) -> Result<Vec<AgentSession>, RepositoryError> {
            Ok(self
                .agent_sessions
                .lock()
                .unwrap()
                .iter()
                .filter(|session| &session.session_id == session_id)
                .cloned()
                .collect())
        }

        async fn find_resumable(
            &self,
            session_id: &SessionId,
            provider_id: &ProviderId,
        ) -> Result<Option<AgentSession>, RepositoryError> {
            Ok(self
                .agent_sessions
                .lock()
                .unwrap()
                .iter()
                .find(|session| {
                    &session.session_id == session_id
                        && &session.provider_id == provider_id
                        && session.resumability == Resumability::Resumable
                })
                .cloned())
        }
    }

    #[async_trait]
    impl InteractionRepository for FakeState {
        async fn insert(&self, interaction: &PendingInteraction) -> Result<(), RepositoryError> {
            self.interactions.lock().unwrap().push(interaction.clone());
            Ok(())
        }

        async fn get(
            &self,
            id: &InteractionId,
        ) -> Result<Option<PendingInteraction>, RepositoryError> {
            Ok(self
                .interactions
                .lock()
                .unwrap()
                .iter()
                .find(|interaction| &interaction.id == id)
                .cloned())
        }

        async fn list_pending(&self) -> Result<Vec<PendingInteraction>, RepositoryError> {
            Ok(self
                .interactions
                .lock()
                .unwrap()
                .iter()
                .filter(|interaction| !interaction.status.is_terminal())
                .cloned()
                .collect())
        }

        async fn list_by_turn(
            &self,
            turn_id: &TurnId,
        ) -> Result<Vec<PendingInteraction>, RepositoryError> {
            Ok(self
                .interactions
                .lock()
                .unwrap()
                .iter()
                .filter(|interaction| &interaction.turn_id == turn_id)
                .cloned()
                .collect())
        }

        async fn resolve(
            &self,
            id: &InteractionId,
            status: InteractionStatus,
            responder_user_id: Option<&str>,
            response: Option<&InteractionResponse>,
            responded_at: DateTime<Utc>,
        ) -> Result<bool, RepositoryError> {
            if !status.is_terminal() {
                return Ok(false);
            }
            let mut interactions = self.interactions.lock().unwrap();
            let Some(interaction) = interactions.iter_mut().find(|i| &i.id == id) else {
                return Ok(false);
            };
            if interaction.status.is_terminal() {
                return Ok(false);
            }
            interaction.status = status;
            interaction.responder_user_id = responder_user_id.map(str::to_string);
            interaction.response = response.cloned();
            interaction.responded_at = Some(responded_at);
            Ok(true)
        }

        async fn cancel_for_turn(
            &self,
            turn_id: &TurnId,
            reason: &str,
        ) -> Result<usize, RepositoryError> {
            let mut interactions = self.interactions.lock().unwrap();
            let mut count = 0;
            for interaction in interactions
                .iter_mut()
                .filter(|interaction| &interaction.turn_id == turn_id)
            {
                if interaction.status.is_terminal() {
                    continue;
                }
                interaction.status = InteractionStatus::Cancelled;
                interaction.response = Some(InteractionResponse::Cancelled {
                    reason: reason.to_string(),
                });
                count += 1;
            }
            Ok(count)
        }

        async fn expire_due(&self, now: DateTime<Utc>) -> Result<usize, RepositoryError> {
            let mut interactions = self.interactions.lock().unwrap();
            let mut count = 0;
            for interaction in interactions.iter_mut() {
                if !interaction.status.is_terminal() && interaction.is_expired(now) {
                    interaction.status = InteractionStatus::Expired;
                    interaction.responded_at = Some(now);
                    count += 1;
                }
            }
            Ok(count)
        }
    }

    #[async_trait]
    impl OutboxRepository for FakeState {
        async fn enqueue(
            &self,
            entry: &larkline_contract::model::durable::OutboxEntry,
        ) -> Result<bool, RepositoryError> {
            *self.enqueued_outbox.lock().unwrap() += 1;
            self.outbox.lock().unwrap().push(entry.clone());
            Ok(true)
        }

        async fn get(
            &self,
            id: &str,
        ) -> Result<Option<larkline_contract::model::durable::OutboxEntry>, RepositoryError>
        {
            Ok(self
                .outbox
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
        ) -> Result<Vec<larkline_contract::model::durable::OutboxEntry>, RepositoryError> {
            let mut entries: Vec<_> = self
                .outbox
                .lock()
                .unwrap()
                .iter()
                .filter(|entry| entry.is_due(now))
                .cloned()
                .collect();
            entries.truncate(limit);
            Ok(entries)
        }

        async fn claim(
            &self,
            _id: &str,
            _now: DateTime<Utc>,
        ) -> Result<Option<larkline_contract::model::durable::OutboxEntry>, RepositoryError>
        {
            Ok(None)
        }

        async fn mark_sent(&self, _id: &str, _now: DateTime<Utc>) -> Result<(), RepositoryError> {
            Ok(())
        }

        async fn mark_retry(
            &self,
            _id: &str,
            _attempts: u32,
            _next_attempt_at: DateTime<Utc>,
            _error: &str,
        ) -> Result<(), RepositoryError> {
            Ok(())
        }

        async fn mark_dead_letter(&self, _id: &str, _error: &str) -> Result<(), RepositoryError> {
            Ok(())
        }

        async fn pending_count(&self) -> Result<usize, RepositoryError> {
            Ok(self.outbox.lock().unwrap().len())
        }
    }

    struct FakeInspector {
        states: Mutex<HashMap<TurnId, ProviderTurnState>>,
        inspected: Mutex<Vec<TurnId>>,
    }

    impl FakeInspector {
        fn new(states: Vec<(&str, ProviderTurnState)>) -> Self {
            Self {
                states: Mutex::new(
                    states
                        .into_iter()
                        .map(|(id, state)| (TurnId::new(id), state))
                        .collect(),
                ),
                inspected: Mutex::new(Vec::new()),
            }
        }

        fn inspected(&self) -> Vec<TurnId> {
            self.inspected.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl ProviderTurnInspector for FakeInspector {
        async fn inspect(&self, turn: &RecoverableTurn) -> ProviderTurnState {
            self.inspected.lock().unwrap().push(turn.turn.id.clone());
            self.states
                .lock()
                .unwrap()
                .get(&turn.turn.id)
                .copied()
                .unwrap_or(ProviderTurnState::Unknown)
        }
    }

    fn turn(id: &str, sequence: u64, status: TurnStatus) -> Turn {
        Turn {
            id: TurnId::new(id),
            session_id: SessionId::new("session-1"),
            agent_session_id: AgentSessionId::new(format!("agent-{id}")),
            sequence,
            status,
            idempotency_key: format!("key-{id}"),
            started_at: None,
            completed_at: None,
            error: None,
        }
    }

    fn agent_session(id: &str, status: AgentSessionStatus) -> AgentSession {
        AgentSession {
            id: AgentSessionId::new(id),
            session_id: SessionId::new("session-1"),
            provider_id: ProviderId::new("claude"),
            transport: AgentTransport::NativeStdio,
            native_session_id: Some("native-1".to_string()),
            runtime_id: None,
            cwd_at_creation: PathBuf::from("/work"),
            resumability: Resumability::Resumable,
            status,
            metadata: json!({}),
        }
    }

    fn interaction(
        id: &str,
        turn_id: &str,
        status: InteractionStatus,
        expires_at: Option<DateTime<Utc>>,
    ) -> PendingInteraction {
        PendingInteraction {
            id: InteractionId::new(id),
            session_id: SessionId::new("session-1"),
            agent_session_id: AgentSessionId::new(format!("agent-{turn_id}")),
            turn_id: TurnId::new(turn_id),
            provider_id: ProviderId::new("claude"),
            payload: InteractionPayload::Question(QuestionRequest {
                id: InteractionId::new(id),
                session_id: SessionId::new("session-1"),
                agent_session_id: AgentSessionId::new(format!("agent-{turn_id}")),
                turn_id: TurnId::new(turn_id),
                provider_id: ProviderId::new("claude"),
                title: "Question".to_string(),
                questions: Vec::new(),
                expires_at,
            }),
            status,
            requested_at: Utc.timestamp_millis_opt(1_000_000).unwrap(),
            expires_at,
            responded_at: None,
            responder_user_id: None,
            response: None,
        }
    }

    fn outbox_entry(
        id: &str,
        status: larkline_contract::model::durable::OutboxStatus,
        next_attempt_at: Option<DateTime<Utc>>,
    ) -> larkline_contract::model::durable::OutboxEntry {
        larkline_contract::model::durable::OutboxEntry {
            id: id.to_string(),
            profile_id: ProfileId::new("bot"),
            conversation_id: None,
            aggregate_id: "turn-1".to_string(),
            aggregate_version: 1,
            destination: "feishu:card".to_string(),
            payload: json!({"ok": true}),
            status,
            attempts: 0,
            next_attempt_at,
            last_error: None,
            created_at: Utc.timestamp_millis_opt(1_000_000).unwrap(),
            sent_at: None,
        }
    }

    #[tokio::test]
    async fn recovers_active_turns_and_closes_interactions_without_replay() {
        let clock = Arc::new(FakeClock::new(2_000_000));
        let now = clock.now();
        let state = Arc::new(FakeState::default());

        // Active turns plus a terminal one that must be ignored.
        state.turns.lock().unwrap().extend([
            turn("turn-interrupted", 1, TurnStatus::Running),
            turn("turn-unknown", 2, TurnStatus::Starting),
            turn("turn-running", 3, TurnStatus::Running),
            turn("turn-completed", 4, TurnStatus::Completed),
        ]);
        state.agent_sessions.lock().unwrap().extend([
            agent_session("agent-turn-interrupted", AgentSessionStatus::Active),
            agent_session("agent-turn-unknown", AgentSessionStatus::Active),
            agent_session("agent-turn-running", AgentSessionStatus::Active),
            agent_session("agent-turn-completed", AgentSessionStatus::Closed),
        ]);

        state.interactions.lock().unwrap().extend([
            interaction(
                "interaction-pending",
                "turn-interrupted",
                InteractionStatus::Pending,
                Some(now + ChronoDuration::seconds(60)),
            ),
            interaction(
                "interaction-expired",
                "turn-unknown",
                InteractionStatus::Pending,
                Some(now - ChronoDuration::seconds(1)),
            ),
            interaction(
                "interaction-responded",
                "turn-completed",
                InteractionStatus::Responded,
                None,
            ),
        ]);

        state.outbox.lock().unwrap().extend([
            outbox_entry(
                "outbox-due",
                larkline_contract::model::durable::OutboxStatus::Pending,
                None,
            ),
            outbox_entry(
                "outbox-future",
                larkline_contract::model::durable::OutboxStatus::Retry,
                Some(now + ChronoDuration::seconds(30)),
            ),
            outbox_entry(
                "outbox-sent",
                larkline_contract::model::durable::OutboxStatus::Sent,
                None,
            ),
        ]);

        let inspector = Arc::new(FakeInspector::new(vec![
            ("turn-interrupted", ProviderTurnState::Interrupted),
            ("turn-unknown", ProviderTurnState::Unknown),
            ("turn-running", ProviderTurnState::Running),
        ]));

        let manager = RecoveryManager::new(
            state.clone(),
            state.clone(),
            state.clone(),
            state.clone(),
            inspector.clone(),
            clock.clone(),
        );

        let report = manager.recover().await.unwrap();
        assert_eq!(
            report,
            RecoveryReport {
                recovered_turns: 2,
                interrupted_turns: 1,
                unknown_turns: 1,
                terminal_event_turns: 0,
                reconstructed_turns: 0,
                closed_interactions: 2,
                due_outbox: 1,
            }
        );

        // Terminal turns are never inspected; running turn was confirmed alive.
        let inspected = inspector.inspected();
        assert!(!inspected.contains(&TurnId::new("turn-completed")));
        assert_eq!(
            state.turn(&TurnId::new("turn-interrupted")).status,
            TurnStatus::Interrupted
        );
        let unknown = state.turn(&TurnId::new("turn-unknown"));
        assert_eq!(unknown.status, TurnStatus::Unknown);
        assert!(unknown.error.is_some());
        assert_eq!(
            state.turn(&TurnId::new("turn-running")).status,
            TurnStatus::Running
        );
        assert_eq!(
            state.turn(&TurnId::new("turn-completed")).status,
            TurnStatus::Completed
        );

        // Pending interactions are cancelled with a reason; due ones expired.
        let pending = state.interaction(&InteractionId::new("interaction-pending"));
        assert_eq!(pending.status, InteractionStatus::Cancelled);
        assert!(matches!(
            pending.response,
            Some(InteractionResponse::Cancelled { .. })
        ));
        let expired = state.interaction(&InteractionId::new("interaction-expired"));
        assert_eq!(expired.status, InteractionStatus::Expired);
        assert!(
            matches!(
                expired.response,
                Some(InteractionResponse::Cancelled { .. })
            ),
            "expired question must persist a cancelled response payload"
        );
        assert_eq!(
            state
                .interaction(&InteractionId::new("interaction-responded"))
                .status,
            InteractionStatus::Responded
        );

        // Agent sessions for terminalised turns are closed/failed; alive stays.
        assert_eq!(
            state
                .agent_session(&AgentSessionId::new("agent-turn-interrupted"))
                .status,
            AgentSessionStatus::Closed
        );
        assert_eq!(
            state
                .agent_session(&AgentSessionId::new("agent-turn-unknown"))
                .status,
            AgentSessionStatus::Failed
        );
        assert_eq!(
            state
                .agent_session(&AgentSessionId::new("agent-turn-running"))
                .status,
            AgentSessionStatus::Active
        );

        // No prompt replay: no turn was inserted and no outbox entry enqueued.
        assert_eq!(*state.inserted_turns.lock().unwrap(), 0);
        assert_eq!(*state.enqueued_outbox.lock().unwrap(), 0);
        assert_eq!(state.turns.lock().unwrap().len(), 4);
        assert_eq!(state.outbox.lock().unwrap().len(), 3);
    }

    fn permission_interaction(
        id: &str,
        turn_id: &str,
        expires_at: Option<DateTime<Utc>>,
    ) -> PendingInteraction {
        PendingInteraction {
            id: InteractionId::new(id),
            session_id: SessionId::new("session-1"),
            agent_session_id: AgentSessionId::new(format!("agent-{turn_id}")),
            turn_id: TurnId::new(turn_id),
            provider_id: ProviderId::new("claude"),
            payload: InteractionPayload::Permission(PermissionRequest {
                id: InteractionId::new(id),
                session_id: SessionId::new("session-1"),
                agent_session_id: AgentSessionId::new(format!("agent-{turn_id}")),
                turn_id: TurnId::new(turn_id),
                provider_id: ProviderId::new("claude"),
                kind: PermissionKind::Command,
                title: "Run".to_string(),
                description: None,
                resource: None,
                command: None,
                options: vec![
                    PermissionOption {
                        id: "allow".into(),
                        label: "Allow".into(),
                        kind: PermissionOptionKind::AllowOnce,
                        provider_option_id: Some("prov-allow".into()),
                        description: None,
                    },
                    PermissionOption {
                        id: "reject".into(),
                        label: "Reject".into(),
                        kind: PermissionOptionKind::RejectOnce,
                        provider_option_id: Some("prov-reject".into()),
                        description: None,
                    },
                ],
                expires_at,
            }),
            status: InteractionStatus::Pending,
            requested_at: Utc.timestamp_millis_opt(1_000_000).unwrap(),
            expires_at,
            responded_at: None,
            responder_user_id: None,
            response: None,
        }
    }

    #[tokio::test]
    async fn recovery_persists_default_deny_payload_for_expired_permission() {
        let clock = Arc::new(FakeClock::new(2_000_000));
        let now = clock.now();
        let state = Arc::new(FakeState::default());
        state
            .interactions
            .lock()
            .unwrap()
            .push(permission_interaction(
                "perm-expired",
                "turn-expired",
                Some(now - ChronoDuration::seconds(1)),
            ));
        let manager = RecoveryManager::new(
            state.clone(),
            state.clone(),
            state.clone(),
            state.clone(),
            Arc::new(UnknownProviderInspector),
            clock,
        );
        let report = manager.recover().await.unwrap();
        assert_eq!(report.closed_interactions, 1);
        let stored = state.interaction(&InteractionId::new("perm-expired"));
        assert_eq!(stored.status, InteractionStatus::Expired);
        assert_eq!(
            stored.response,
            Some(InteractionResponse::Permission {
                decision: larkline_kernel::domain::interaction::PermissionDecision::DenyOnce,
                provider_option_id: Some("prov-reject".to_string()),
            })
        );
    }

    #[tokio::test]
    async fn recovery_counts_stale_sending_outbox_but_not_inflight() {
        let clock = Arc::new(FakeClock::new(2_000_000));
        let now = clock.now();
        let state = Arc::new(FakeState::default());
        state.outbox.lock().unwrap().extend([
            outbox_entry(
                "outbox-stale-sending",
                larkline_contract::model::durable::OutboxStatus::Sending,
                Some(
                    now - ChronoDuration::seconds(
                        larkline_contract::model::durable::OUTBOX_SENDING_TIMEOUT_SECS + 1,
                    ),
                ),
            ),
            outbox_entry(
                "outbox-fresh-sending",
                larkline_contract::model::durable::OutboxStatus::Sending,
                Some(now),
            ),
        ]);
        let manager = RecoveryManager::new(
            state.clone(),
            state.clone(),
            state.clone(),
            state.clone(),
            Arc::new(UnknownProviderInspector),
            clock,
        );
        let report = manager.recover().await.unwrap();
        assert_eq!(report.due_outbox, 1);
    }

    #[tokio::test]
    async fn default_unknown_inspector_marks_all_active_turns_unknown() {
        let clock = Arc::new(FakeClock::new(2_000_000));
        let state = Arc::new(FakeState::default());
        state
            .turns
            .lock()
            .unwrap()
            .push(turn("turn-1", 1, TurnStatus::WaitingForPermission));
        state
            .agent_sessions
            .lock()
            .unwrap()
            .push(agent_session("agent-turn-1", AgentSessionStatus::Active));

        let manager = RecoveryManager::new(
            state.clone(),
            state.clone(),
            state.clone(),
            state.clone(),
            Arc::new(UnknownProviderInspector),
            clock,
        );
        let report = manager.run().await.unwrap();
        assert_eq!(report.recovered_turns, 1);
        assert_eq!(report.unknown_turns, 1);
        assert_eq!(report.interrupted_turns, 0);
        assert_eq!(
            state.turn(&TurnId::new("turn-1")).status,
            TurnStatus::Unknown
        );
    }
}

#[cfg(test)]
mod cards_snapshot_tests {
    use super::*;
    use larkline_contract::model::durable::TurnOrigin;
    use larkline_kernel::domain::ids::ProfileId;
    use serde_json::json;

    fn origin(reply_mode: &str) -> TurnOrigin {
        TurnOrigin {
            profile_id: ProfileId::new("claude"),
            scope: "oc_chat".into(),
            chat_id: "oc_chat".into(),
            source_message_id: "om_src".into(),
            reply_mode: reply_mode.into(),
        }
    }

    #[test]
    fn validated_snapshot_accepts_cards_batches_for_card_and_markdown_modes() {
        for mode in ["card", "markdown"] {
            let snapshot = json!({
                "kind": "cards",
                "scope": "oc_chat",
                "chat_id": "oc_chat",
                "source_message_id": "om_src",
                "message_id": "om_stream",
                "cards": [
                    { "schema": "2.0", "body": { "elements": [] } },
                    { "schema": "2.0", "body": { "elements": [] } }
                ],
            });
            assert_eq!(
                validated_snapshot(&snapshot, &origin(mode)).map(|e| e.into_payload()),
                Some(snapshot.clone()),
                "mode={mode}"
            );
            let mut fresh = snapshot.clone();
            fresh.as_object_mut().unwrap().remove("message_id");
            assert_eq!(
                validated_snapshot(&fresh, &origin(mode)).map(|e| e.into_payload()),
                Some(fresh),
                "mode={mode} fresh send"
            );
        }
    }

    #[test]
    fn validated_snapshot_rejects_malformed_cards_batches() {
        let base = json!({
            "kind": "cards",
            "scope": "oc_chat",
            "chat_id": "oc_chat",
            "source_message_id": "om_src",
            "cards": [{ "schema": "2.0", "body": { "elements": [] } }],
        });
        assert!(validated_snapshot(&base, &origin("card")).is_some());

        let mut empty = base.clone();
        empty["cards"] = json!([]);
        assert_eq!(validated_snapshot(&empty, &origin("card")), None);

        let mut non_object = base.clone();
        non_object["cards"] = json!(["not-a-card"]);
        assert_eq!(validated_snapshot(&non_object, &origin("card")), None);

        let mut bad_message_id = base.clone();
        bad_message_id["message_id"] = json!(42);
        assert_eq!(validated_snapshot(&bad_message_id, &origin("card")), None);

        assert_eq!(validated_snapshot(&base, &origin("text")), None);
    }

    #[test]
    fn validated_snapshot_accepts_single_card_for_markdown_mode() {
        let snapshot = json!({
            "kind": "card",
            "scope": "oc_chat",
            "chat_id": "oc_chat",
            "source_message_id": "om_src",
            "card": { "schema": "2.0", "body": { "elements": [] } },
        });
        assert_eq!(
            validated_snapshot(&snapshot, &origin("markdown")).map(|e| e.into_payload()),
            Some(snapshot.clone())
        );
        assert_eq!(
            validated_snapshot(&snapshot, &origin("card")).map(|e| e.into_payload()),
            Some(snapshot)
        );
    }
}
