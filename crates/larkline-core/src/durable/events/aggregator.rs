//! Per-agent-session conversation view aggregation.
//!
//! [`EventAggregator`] keeps one [`ConversationView`] per agent session and
//! folds each validated event into it. Views are shared behind [`Arc`] so a
//! dispatcher can hand snapshots to subscribers without deep copying.

use std::collections::HashMap;
use std::sync::Arc;

use larkline_kernel::domain::agent_event::AgentEventEnvelope;
use larkline_kernel::domain::ids::AgentSessionRecordId;

use larkline_contract::model::view_model::{ConversationView, FoldOutcome, ViewModelError};

/// Result of folding one envelope into an aggregated view.
#[derive(Debug, Clone, PartialEq)]
pub struct AggregateResult {
    pub outcome: FoldOutcome,
    pub view: Arc<ConversationView>,
}

/// Holds the folded conversation view for every agent session seen so far.
#[derive(Debug, Default)]
pub struct EventAggregator {
    views: HashMap<AgentSessionRecordId, Arc<ConversationView>>,
}

impl EventAggregator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the current snapshot for an agent session, if any.
    pub fn view(&self, agent_session_id: &AgentSessionRecordId) -> Option<Arc<ConversationView>> {
        self.views.get(agent_session_id).cloned()
    }

    /// All current snapshots (for recovery/rendering bootstrap).
    pub fn views(&self) -> Vec<Arc<ConversationView>> {
        self.views.values().cloned().collect()
    }

    /// Drops an agent session view (for example after its session ends).
    pub fn remove(
        &mut self,
        agent_session_id: &AgentSessionRecordId,
    ) -> Option<Arc<ConversationView>> {
        self.views.remove(agent_session_id)
    }

    /// Folds a validated event envelope into the matching session view.
    ///
    /// Duplicate and stale sequences leave the view untouched; native events
    /// advance the sequence cursor without bumping the view version.
    pub fn apply(
        &mut self,
        envelope: &AgentEventEnvelope,
    ) -> Result<AggregateResult, ViewModelError> {
        if let Some(existing) = self.views.get_mut(&envelope.agent_session_id) {
            let view = Arc::make_mut(existing);
            let outcome = view.apply(envelope)?;
            return Ok(AggregateResult {
                outcome,
                view: Arc::clone(existing),
            });
        }

        let mut view = ConversationView::new(
            envelope.session_id.clone(),
            envelope.agent_session_id.clone(),
        );
        let outcome = view.apply(envelope)?;
        let view = Arc::new(view);
        if matches!(outcome, FoldOutcome::Applied | FoldOutcome::Hidden) {
            const MAX_VIEWS: usize = 256;
            if self.views.len() >= MAX_VIEWS {
                // Evict terminal views first to prevent unbounded memory growth
                // in long-lived daemons.
                self.views.retain(|_, existing| !existing.is_terminal());
                if self.views.len() >= MAX_VIEWS
                    && let Some(key) = self.views.keys().next().cloned()
                {
                    self.views.remove(&key);
                }
            }
            self.views
                .insert(envelope.agent_session_id.clone(), Arc::clone(&view));
        }
        Ok(AggregateResult { outcome, view })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, Utc};
    use larkline_kernel::domain::agent_event::{AgentEvent, MessageRole};
    use larkline_kernel::domain::ids::{EventId, ProviderId, SessionId, TurnId};

    fn now() -> DateTime<Utc> {
        DateTime::from_timestamp(1_700_000_000, 0).unwrap()
    }

    fn envelope(sequence: u64, event: AgentEvent) -> AgentEventEnvelope {
        AgentEventEnvelope {
            event_id: EventId::new(format!("evt-{sequence}")),
            session_id: SessionId::new("sess-1"),
            agent_session_id: AgentSessionRecordId::new("agent-sess-1"),
            turn_id: Some(TurnId::new("turn-1")),
            provider_id: ProviderId::new("pi"),
            sequence,
            occurred_at: now(),
            event,
            native: None,
        }
    }

    #[test]
    fn streaming_deltas_accumulate_into_one_view() {
        let mut aggregator = EventAggregator::new();
        aggregator
            .apply(&envelope(
                1,
                AgentEvent::MessageStarted {
                    message_id: Some("m1".into()),
                    role: MessageRole::Assistant,
                },
            ))
            .unwrap();
        let first = aggregator
            .apply(&envelope(
                2,
                AgentEvent::TextDelta {
                    message_id: Some("m1".into()),
                    text: "one ".into(),
                },
            ))
            .unwrap();
        let second = aggregator
            .apply(&envelope(
                3,
                AgentEvent::TextDelta {
                    message_id: Some("m1".into()),
                    text: "two".into(),
                },
            ))
            .unwrap();
        assert_eq!(first.outcome, FoldOutcome::Applied);
        assert_eq!(second.view.version, 3);
        assert_eq!(second.view.messages[0].text(), "one two");
        assert_eq!(
            aggregator
                .view(&AgentSessionRecordId::new("agent-sess-1"))
                .unwrap()
                .version,
            3
        );
    }

    #[test]
    fn duplicate_stale_and_native_envelopes_do_not_bump_version() {
        let mut aggregator = EventAggregator::new();
        aggregator
            .apply(&envelope(1, AgentEvent::TurnStarted))
            .unwrap();
        let before = aggregator
            .view(&AgentSessionRecordId::new("agent-sess-1"))
            .unwrap()
            .version;

        let duplicate = aggregator
            .apply(&envelope(1, AgentEvent::TurnCancelled))
            .unwrap();
        assert_eq!(duplicate.outcome, FoldOutcome::Duplicate);
        assert_eq!(duplicate.view.version, before);

        // Sequence 2 is skipped but sequence 3 is newer and accepted; sequence
        // 2 arriving later is stale.
        aggregator
            .apply(&envelope(
                3,
                AgentEvent::TextDelta {
                    message_id: None,
                    text: "hi".into(),
                },
            ))
            .unwrap();
        let stale = aggregator
            .apply(&envelope(2, AgentEvent::TurnCancelled))
            .unwrap();
        assert_eq!(stale.outcome, FoldOutcome::Stale);
        assert_eq!(
            stale.view.status,
            larkline_contract::model::view_model::ConversationStatus::Running
        );

        let hidden = aggregator.apply(&envelope(4, AgentEvent::Native)).unwrap();
        assert_eq!(hidden.outcome, FoldOutcome::Hidden);
        assert_eq!(hidden.view.last_sequence, 4);
        assert_eq!(hidden.view.version, stale.view.version);
    }

    #[test]
    fn folds_turn_status_transitions_through_aggregator() {
        use larkline_contract::model::view_model::ConversationStatus;

        let mut aggregator = EventAggregator::new();
        let started = aggregator
            .apply(&envelope(1, AgentEvent::TurnStarted))
            .unwrap();
        assert_eq!(started.view.status, ConversationStatus::Running);
        let completed = aggregator
            .apply(&envelope(2, AgentEvent::TurnCompleted))
            .unwrap();
        assert_eq!(completed.view.status, ConversationStatus::Completed);
        assert!(completed.view.is_terminal());
    }
}
