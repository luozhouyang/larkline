use crate::chat::RUN_TIMEOUT;
use larkline_kernel::domain::agent_event::AgentEvent as UnifiedEvent;
use std::collections::HashSet;
use std::time::Duration;

/// Resolve this run's idle watchdog, in minutes.
///
/// Port of the resolution in `src/bot/channel.ts` (the `scopeOverride` block):
/// the per-scope `/timeout` override wins over
/// `preferences.runIdleTimeoutMinutes`. `0` disables the watchdog for either
/// source; the preference is clamped to 1-120 exactly like
/// `getRunIdleTimeoutMs`. A hand-edited sessions file can carry an override
/// above 120; TS does not clamp that value either, so it is kept as written
/// and the deadline computation saturates instead of panicking.
pub(crate) fn resolve_idle_timeout_minutes(
    scope_override: Option<u64>,
    preference: Option<u64>,
) -> Option<u64> {
    match scope_override {
        Some(0) => None,
        Some(minutes) => Some(minutes),
        None => preference
            .filter(|minutes| *minutes > 0)
            .map(|minutes| minutes.clamp(1, 120)),
    }
}

/// Convert configured idle-timeout minutes into a wall-clock duration.
///
/// `unit` is one minute in production (`60s`); the run-flow integration tests
/// use a short unit so a one-minute scope override expires in tens of
/// milliseconds while the rendered notice still reports the configured
/// minutes. An absurd hand-edited value saturates instead of panicking.
pub(crate) fn idle_timeout_duration(minutes: Option<u64>, unit: Duration) -> Option<Duration> {
    minutes.map(|minutes| unit.saturating_mul(u32::try_from(minutes).unwrap_or(u32::MAX)))
}

/// The wall-clock safety deadline for a run.
///
/// Always armed as an upper-bound backstop (at least `RUN_TIMEOUT`, or 2x the
/// configured idle timeout when larger) so a wedged tool or missing
/// `ToolCompleted` event that pauses the idle watchdog can never hang a run
/// indefinitely.
pub(crate) fn wall_clock_deadline(
    idle_minutes: Option<u64>,
    now: tokio::time::Instant,
) -> Option<tokio::time::Instant> {
    let cap = match idle_minutes {
        None => RUN_TIMEOUT,
        Some(minutes) => {
            let idle_dur = Duration::from_secs(minutes.saturating_mul(60));
            RUN_TIMEOUT.max(idle_dur.saturating_mul(2))
        }
    };
    now.checked_add(cap)
}

/// Per-run idle watchdog (port of the `armOrPauseIdle` closure in TS
/// `processAgentStream`).
///
/// The timer re-arms after every agent event as long as no tool call is in
/// flight. `tool_use` opens a window and the matching `tool_result` closes it;
/// while any tool id is unmatched the watchdog is paused, because a long
/// tool call (an OAuth flow waiting on the user, a slow build) produces no
/// agent events but is not a hang. Once the last `tool_result` drains the set,
/// the next event re-arms the timer. `None` minutes disables the watchdog.
#[derive(Debug)]
pub(crate) struct IdleWatchdog {
    /// Configured idle timeout in minutes; `None` = off.
    minutes: Option<u64>,
    /// The same timeout as a wall-clock duration.
    timeout: Option<Duration>,
    /// `tool_use` ids without a matching `tool_result` yet.
    in_flight_tools: HashSet<String>,
    /// Pending ACP interaction ids (permission/elicitation cards).
    pending_interactions: HashSet<String>,
    /// When the watchdog would fire; `None` while paused or disabled.
    deadline: Option<tokio::time::Instant>,
}

impl IdleWatchdog {
    pub(crate) fn new(minutes: Option<u64>, unit: Duration, now: tokio::time::Instant) -> Self {
        let mut watchdog = Self {
            minutes,
            timeout: idle_timeout_duration(minutes, unit),
            in_flight_tools: HashSet::new(),
            pending_interactions: HashSet::new(),
            deadline: None,
        };
        watchdog.rearm(now);
        watchdog
    }

    /// Configured timeout in minutes (`None` when the watchdog is off).
    pub(crate) fn minutes(&self) -> Option<u64> {
        self.minutes
    }

    /// The next expiry instant, or `None` while paused/disabled.
    pub(crate) fn deadline(&self) -> Option<tokio::time::Instant> {
        self.deadline
    }

    /// Fold one agent event into the in-flight tool set, then re-arm.
    ///
    /// This is the exact TS order: the tool set is updated *before* the timer
    /// is re-armed, so a `tool_use` pauses the watchdog immediately and a
    /// `tool_result` that drains the set re-arms it.
    pub(crate) fn observe(&mut self, event: &UnifiedEvent, now: tokio::time::Instant) {
        match event {
            UnifiedEvent::ToolStarted { tool } => {
                self.in_flight_tools.insert(tool.tool_call_id.clone());
            }
            UnifiedEvent::ToolCompleted { tool_call_id, .. } => {
                self.in_flight_tools.remove(tool_call_id);
            }
            UnifiedEvent::PermissionRequested { request } => {
                self.pending_interactions.insert(request.id.to_string());
            }
            UnifiedEvent::QuestionRequested { request } => {
                self.pending_interactions.insert(request.id.to_string());
            }
            _ => {}
        }
        self.rearm(now);
    }

    pub(crate) fn interaction_resolved(&mut self, request_id: &str, now: tokio::time::Instant) {
        self.pending_interactions.remove(request_id);
        self.rearm(now);
    }

    fn rearm(&mut self, now: tokio::time::Instant) {
        self.deadline = if self.in_flight_tools.is_empty() && self.pending_interactions.is_empty() {
            // `checked_add` keeps a hand-edited, absurd override from
            // panicking: an unrepresentable deadline behaves as disabled.
            self.timeout.and_then(|timeout| now.checked_add(timeout))
        } else {
            None
        };
    }
}
