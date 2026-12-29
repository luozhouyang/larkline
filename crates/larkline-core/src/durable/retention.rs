//! Event retention policy and pruning helpers.
//!
//! Ordinary streaming events are pruned after a configurable window while
//! critical lifecycle events (turn/session/tool/permission/interaction state)
//! are retained for recovery, audit and diagnostics. Setting
//! `preferences.eventRetentionDays = 0` disables pruning.

use std::time::Duration;

use chrono::{DateTime, Utc};

use larkline_kernel::config::ProfileConfig;

use larkline_contract::ports::durable::{CleanupReport, EventRepository, RetentionPolicy};
use larkline_contract::ports::repositories::RepositoryError;

/// Default number of days non-critical events are retained.
pub const DEFAULT_EVENT_RETENTION_DAYS: u64 = 30;
/// Default cadence for background event pruning.
pub const DEFAULT_PRUNE_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);

/// Resolved retention policy for one profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EventRetentionPolicy {
    pub days: u64,
}

impl EventRetentionPolicy {
    pub fn from_profile(profile: &ProfileConfig) -> Self {
        let days = profile
            .preferences
            .as_ref()
            .and_then(|preferences| preferences.event_retention_days)
            .unwrap_or(DEFAULT_EVENT_RETENTION_DAYS);
        Self { days }
    }

    pub fn is_enabled(&self) -> bool {
        self.days > 0
    }

    pub fn cutoff(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        self.is_enabled()
            .then(|| now - chrono::Duration::days(self.days.min(i64::MAX as u64) as i64))
    }
}

impl Default for EventRetentionPolicy {
    fn default() -> Self {
        Self {
            days: DEFAULT_EVENT_RETENTION_DAYS,
        }
    }
}

impl RetentionPolicy for EventRetentionPolicy {
    fn retention(&self) -> Duration {
        Duration::from_secs(self.days.saturating_mul(24 * 60 * 60))
    }
}

/// Resolved cleanup policy for terminal sessions and settled outbox rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DurableCleanupPolicy {
    pub session_days: u64,
    pub outbox_days: u64,
    pub operations_days: u64,
    pub inbound_days: u64,
    /// Maximum rows one automatic cleanup pass may delete; `0` disables.
    pub max_batch: usize,
    /// Whether the runtime performs durable cleanup once at startup.
    pub on_startup: bool,
}

impl DurableCleanupPolicy {
    pub fn from_profile(profile: &ProfileConfig) -> Self {
        let preferences = profile.preferences.as_ref();
        Self {
            session_days: preferences
                .and_then(|preferences| preferences.session_retention_days)
                .unwrap_or(0),
            outbox_days: preferences
                .and_then(|preferences| preferences.outbox_audit_retention_days)
                .unwrap_or(0),
            operations_days: preferences
                .and_then(|preferences| {
                    preferences
                        .audit_operation_retention_days
                        .or(preferences.outbox_audit_retention_days)
                })
                .unwrap_or(0),
            inbound_days: preferences
                .and_then(|preferences| preferences.inbound_dedup_retention_days)
                .unwrap_or(0),
            max_batch: preferences
                .and_then(|preferences| preferences.cleanup_max_batch)
                .unwrap_or(1000),
            on_startup: preferences
                .and_then(|preferences| preferences.cleanup_on_startup)
                .unwrap_or(true),
        }
    }

    pub fn cutoffs(&self, now: DateTime<Utc>) -> CleanupCutoffs {
        let cutoff = |days: u64| {
            (days > 0).then(|| now - chrono::Duration::days(days.min(i64::MAX as u64) as i64))
        };
        (
            cutoff(self.session_days),
            cutoff(self.outbox_days),
            cutoff(self.inbound_days),
            cutoff(self.operations_days),
        )
    }

    pub fn is_enabled(&self) -> bool {
        self.session_days > 0
            || self.outbox_days > 0
            || self.operations_days > 0
            || self.inbound_days > 0
    }
}

/// Session, outbox, inbound-dedup and operator-audit cleanup cutoffs.
pub type CleanupCutoffs = (
    Option<DateTime<Utc>>,
    Option<DateTime<Utc>>,
    Option<DateTime<Utc>>,
    Option<DateTime<Utc>>,
);

/// Result of one retention/pruning pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RetentionReport {
    pub pruned_events: usize,
    pub retention_days: u64,
}

/// Why an automatic durable cleanup pass did not run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CleanupSkipReason {
    Disabled,
    NoMaintenancePort,
    StartupDisabled,
    LeaseHeld,
    BatchLimitExceeded { projected: usize, max: usize },
}

impl std::fmt::Display for CleanupSkipReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Disabled => write!(f, "disabled"),
            Self::NoMaintenancePort => write!(f, "no maintenance port"),
            Self::StartupDisabled => write!(f, "startup cleanup disabled"),
            Self::LeaseHeld => write!(f, "maintenance lease held by another process"),
            Self::BatchLimitExceeded { projected, max } => {
                write!(f, "projected {projected} rows exceeds max batch {max}")
            }
        }
    }
}

/// Last retention outcome surfaced by in-chat `/doctor`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RetentionStatus {
    pub last_pruned_events: Option<usize>,
    pub last_run_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    pub last_cleanup_at: Option<DateTime<Utc>>,
    pub last_cleanup: Option<CleanupReport>,
    pub last_cleanup_error: Option<String>,
    pub last_cleanup_skip: Option<CleanupSkipReason>,
}

/// Prune non-critical events older than the configured policy window.
pub async fn prune_expired_events(
    events: &dyn EventRepository,
    policy: EventRetentionPolicy,
    now: DateTime<Utc>,
) -> Result<RetentionReport, RepositoryError> {
    let Some(cutoff) = policy.cutoff(now) else {
        return Ok(RetentionReport {
            pruned_events: 0,
            retention_days: policy.days,
        });
    };
    let pruned_events = events.prune_before(cutoff, true).await?;
    Ok(RetentionReport {
        pruned_events,
        retention_days: policy.days,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestDurableStore;
    use larkline_kernel::config::{MessageReplyMode, Preferences};
    use larkline_kernel::domain::agent_event::{AgentEvent, AgentEventEnvelope};
    use larkline_kernel::domain::{AgentSessionRecordId, EventId, ProviderId, SessionId, TurnId};
    use std::sync::Arc;

    fn profile(days: Option<u64>) -> ProfileConfig {
        ProfileConfig {
            preferences: Some(Preferences {
                message_reply: Some(MessageReplyMode::Markdown),
                event_retention_days: days,
                ..Preferences::default()
            }),
            ..ProfileConfig::default()
        }
    }

    fn envelope(prefix: &str, sequence: u64, event: AgentEvent) -> AgentEventEnvelope {
        AgentEventEnvelope {
            event_id: EventId::new(format!("{prefix}-{sequence}")),
            session_id: SessionId::new("s"),
            agent_session_id: AgentSessionRecordId::new("a"),
            turn_id: Some(TurnId::new("t")),
            provider_id: ProviderId::new(ProviderId::CLAUDE),
            sequence,
            occurred_at: Utc::now(),
            event,
            native: None,
        }
    }

    #[test]
    fn policy_uses_default_custom_and_disabled_windows() {
        assert_eq!(
            EventRetentionPolicy::from_profile(&profile(None)).days,
            DEFAULT_EVENT_RETENTION_DAYS
        );
        let custom = EventRetentionPolicy::from_profile(&profile(Some(7)));
        assert_eq!(custom.days, 7);
        assert_eq!(custom.retention(), Duration::from_secs(7 * 24 * 60 * 60));
        let disabled = EventRetentionPolicy::from_profile(&profile(Some(0)));
        assert!(!disabled.is_enabled());
        assert!(disabled.cutoff(Utc::now()).is_none());
    }

    #[tokio::test]
    async fn pruning_removes_old_non_critical_events_and_keeps_critical() {
        use larkline_contract::ports::durable::EventRepository;
        use larkline_kernel::domain::agent_event::MessageRole;

        let store = Arc::new(TestDurableStore::default());
        let base = Utc::now() - chrono::Duration::days(60);
        EventRepository::append(
            store.as_ref(),
            &envelope(
                "delta",
                1,
                AgentEvent::TextDelta {
                    message_id: None,
                    text: "old".into(),
                },
            ),
            base,
        )
        .await
        .unwrap();
        EventRepository::append(
            store.as_ref(),
            &envelope(
                "critical",
                2,
                AgentEvent::MessageStarted {
                    message_id: Some("m".into()),
                    role: MessageRole::Assistant,
                },
            ),
            base,
        )
        .await
        .unwrap();
        EventRepository::append(
            store.as_ref(),
            &envelope(
                "fresh",
                3,
                AgentEvent::TextDelta {
                    message_id: None,
                    text: "fresh".into(),
                },
            ),
            Utc::now(),
        )
        .await
        .unwrap();

        let report = prune_expired_events(
            store.as_ref(),
            EventRetentionPolicy { days: 30 },
            Utc::now(),
        )
        .await
        .unwrap();
        assert_eq!(report.pruned_events, 1);
        let remaining = EventRepository::list_by_session(store.as_ref(), &SessionId::new("s"))
            .await
            .unwrap();
        assert_eq!(remaining.len(), 2);
        assert!(
            remaining
                .iter()
                .any(|event| { matches!(event.envelope.event, AgentEvent::MessageStarted { .. }) })
        );
        assert!(
            remaining
                .iter()
                .any(|event| { event.envelope.event_id.as_str() == "fresh-3" })
        );
    }

    #[tokio::test]
    async fn disabled_policy_does_not_prune() {
        use larkline_contract::ports::durable::EventRepository;

        let store = Arc::new(TestDurableStore::default());
        EventRepository::append(
            store.as_ref(),
            &envelope(
                "delta",
                1,
                AgentEvent::TextDelta {
                    message_id: None,
                    text: "old".into(),
                },
            ),
            Utc::now() - chrono::Duration::days(365),
        )
        .await
        .unwrap();
        let report =
            prune_expired_events(store.as_ref(), EventRetentionPolicy { days: 0 }, Utc::now())
                .await
                .unwrap();
        assert_eq!(report.pruned_events, 0);
        assert_eq!(
            EventRepository::list_by_session(store.as_ref(), &SessionId::new("s"))
                .await
                .unwrap()
                .len(),
            1
        );
    }
}
