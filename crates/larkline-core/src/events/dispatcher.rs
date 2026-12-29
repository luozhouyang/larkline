//! In-process publisher of aggregated conversation views.
//!
//! The dispatcher owns the [`EventAggregator`] and fans each visible view
//! update out to subscribers registered for the session. Duplicate, stale and
//! hidden native events never reach subscribers.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use async_trait::async_trait;

use larkline_kernel::domain::agent_event::AgentEventEnvelope;
use larkline_kernel::domain::ids::{AgentSessionRecordId, SessionId};

use larkline_contract::model::view_model::{ConversationView, FoldOutcome, ViewModelError};

use super::aggregator::EventAggregator;

/// Identifier returned by [`EventDispatcher::subscribe`].
pub type SubscriptionId = u64;

/// One view update delivered to subscribers.
#[derive(Debug, Clone)]
pub struct ViewUpdate {
    pub session_id: SessionId,
    pub agent_session_id: AgentSessionRecordId,
    pub sequence: u64,
    pub outcome: FoldOutcome,
    pub view: Arc<ConversationView>,
}

/// Consumer of view updates (for example a card scheduler).
#[async_trait]
pub trait ViewSubscriber: Send + Sync {
    async fn on_view_update(&self, update: &ViewUpdate);
}

/// Outcome summary of one dispatch call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchReport {
    pub outcome: FoldOutcome,
    pub version: u64,
    pub sequence: u64,
    pub published: usize,
}

#[derive(Clone)]
struct Subscription {
    id: SubscriptionId,
    subscriber: Arc<dyn ViewSubscriber>,
}

/// Applies events to conversation views and publishes them to subscribers.
pub struct EventDispatcher {
    aggregator: Mutex<EventAggregator>,
    subscribers: RwLock<HashMap<SessionId, Vec<Subscription>>>,
    next_subscription: AtomicU64,
}

impl Default for EventDispatcher {
    fn default() -> Self {
        Self::new()
    }
}

impl EventDispatcher {
    pub fn new() -> Self {
        Self {
            aggregator: Mutex::new(EventAggregator::new()),
            subscribers: RwLock::new(HashMap::new()),
            next_subscription: AtomicU64::new(0),
        }
    }

    /// Subscribes to updates for one session.
    pub fn subscribe(
        &self,
        session_id: SessionId,
        subscriber: Arc<dyn ViewSubscriber>,
    ) -> SubscriptionId {
        let id = self
            .next_subscription
            .fetch_add(1, Ordering::Relaxed)
            .saturating_add(1);
        self.subscribers
            .write()
            .expect("subscriber lock poisoned")
            .entry(session_id)
            .or_default()
            .push(Subscription { id, subscriber });
        id
    }

    /// Removes a subscription; returns whether it existed.
    pub fn unsubscribe(&self, session_id: &SessionId, id: SubscriptionId) -> bool {
        let mut map = self.subscribers.write().expect("subscriber lock poisoned");
        let Some(entries) = map.get_mut(session_id) else {
            return false;
        };
        let before = entries.len();
        entries.retain(|entry| entry.id != id);
        let removed = entries.len() != before;
        if entries.is_empty() {
            map.remove(session_id);
        }
        removed
    }

    /// Current view snapshot for an agent session.
    pub fn view(&self, agent_session_id: &AgentSessionRecordId) -> Option<Arc<ConversationView>> {
        self.aggregator
            .lock()
            .expect("aggregator lock poisoned")
            .view(agent_session_id)
    }

    /// Aggregates one envelope and publishes the resulting view if visible.
    ///
    /// Subscribers are awaited sequentially per session; the aggregator lock
    /// is not held while awaiting them.
    pub async fn dispatch(
        &self,
        envelope: &AgentEventEnvelope,
    ) -> Result<DispatchReport, ViewModelError> {
        let result = self
            .aggregator
            .lock()
            .expect("aggregator lock poisoned")
            .apply(envelope)?;

        let mut published = 0;
        if result.outcome == FoldOutcome::Applied {
            let subscribers = self
                .subscribers
                .read()
                .expect("subscriber lock poisoned")
                .get(&result.view.session_id)
                .cloned()
                .unwrap_or_default();
            let update = ViewUpdate {
                session_id: result.view.session_id.clone(),
                agent_session_id: result.view.agent_session_id.clone(),
                sequence: result.view.last_sequence,
                outcome: result.outcome,
                view: Arc::clone(&result.view),
            };
            for subscription in &subscribers {
                subscription.subscriber.on_view_update(&update).await;
                published += 1;
            }
        }

        Ok(DispatchReport {
            outcome: result.outcome,
            version: result.view.version,
            sequence: result.view.last_sequence,
            published,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::DateTime;
    use larkline_kernel::domain::agent_event::AgentEvent;
    use larkline_kernel::domain::ids::{EventId, ProviderId, TurnId};

    #[derive(Default)]
    struct RecordingSubscriber {
        updates: Mutex<Vec<(u64, u64)>>,
    }

    #[async_trait]
    impl ViewSubscriber for RecordingSubscriber {
        async fn on_view_update(&self, update: &ViewUpdate) {
            self.updates
                .lock()
                .unwrap()
                .push((update.view.version, update.sequence));
        }
    }

    fn envelope(sequence: u64, event: AgentEvent) -> AgentEventEnvelope {
        AgentEventEnvelope {
            event_id: EventId::new(format!("evt-{sequence}")),
            session_id: SessionId::new("sess-1"),
            agent_session_id: AgentSessionRecordId::new("agent-1"),
            turn_id: Some(TurnId::new("turn-1")),
            provider_id: ProviderId::new("pi"),
            sequence,
            occurred_at: DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
            event,
            native: None,
        }
    }

    #[tokio::test]
    async fn publishes_visible_updates_and_skips_hidden_or_duplicate_events() {
        let dispatcher = EventDispatcher::new();
        let subscriber = Arc::new(RecordingSubscriber::default());
        let id = dispatcher.subscribe(SessionId::new("sess-1"), subscriber.clone());

        let first = dispatcher
            .dispatch(&envelope(1, AgentEvent::TurnStarted))
            .await
            .unwrap();
        assert_eq!(first.outcome, FoldOutcome::Applied);
        assert_eq!(first.published, 1);

        let hidden = dispatcher
            .dispatch(&envelope(2, AgentEvent::Native))
            .await
            .unwrap();
        assert_eq!(hidden.outcome, FoldOutcome::Hidden);
        assert_eq!(hidden.published, 0);

        let duplicate = dispatcher
            .dispatch(&envelope(2, AgentEvent::TurnCancelled))
            .await
            .unwrap();
        assert_eq!(duplicate.outcome, FoldOutcome::Duplicate);
        assert_eq!(duplicate.published, 0);

        let text = dispatcher
            .dispatch(&envelope(
                3,
                AgentEvent::TextDelta {
                    message_id: None,
                    text: "hi".into(),
                },
            ))
            .await
            .unwrap();
        assert_eq!(text.outcome, FoldOutcome::Applied);
        assert_eq!(text.published, 1);
        assert_eq!(text.version, 2);

        assert_eq!(*subscriber.updates.lock().unwrap(), vec![(1, 1), (2, 3)]);

        assert!(dispatcher.unsubscribe(&SessionId::new("sess-1"), id));
        let after = dispatcher
            .dispatch(&envelope(
                4,
                AgentEvent::TextDelta {
                    message_id: None,
                    text: "!".into(),
                },
            ))
            .await
            .unwrap();
        assert_eq!(after.published, 0);
        assert_eq!(subscriber.updates.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn unknown_session_events_do_not_reach_other_session_subscribers() {
        let dispatcher = EventDispatcher::new();
        let subscriber = Arc::new(RecordingSubscriber::default());
        dispatcher.subscribe(SessionId::new("sess-1"), subscriber.clone());
        let mut other = envelope(1, AgentEvent::TurnStarted);
        other.session_id = SessionId::new("sess-2");
        other.agent_session_id = AgentSessionRecordId::new("agent-2");
        dispatcher.dispatch(&other).await.unwrap();
        assert!(subscriber.updates.lock().unwrap().is_empty());
    }
}
