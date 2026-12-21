//! Keepalive state machine (platform- and runtime-agnostic): cadence,
//! timer-storm guard, sleep detection, probe result accounting and reconnect
//! decisions.

use std::time::{Duration, SystemTime};

/// Independent probe cadence (TS `KEEPALIVE_INTERVAL_MS`).
pub const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);
/// A gap larger than this since the previous tick means the machine slept
/// (TS `SLEEP_DETECT_MS`).
pub const SLEEP_DETECT: Duration = Duration::from_secs(30);
/// Ticks closer together than this are a wake-up timer storm
/// (TS `TIMER_STORM_GUARD_MS`).
pub const TIMER_STORM_GUARD: Duration = Duration::from_secs(5);
/// Reachability probe timeout (TS `HTTP_PROBE_TIMEOUT_MS`).
pub const HTTP_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// Consecutive stuck ticks before a force reconnect (TS `DEAD_THRESHOLD`).
pub const DEAD_THRESHOLD: u32 = 3;
/// Log "network unreachable" at most every this many ticks while it is down
/// (TS `NETWORK_DOWN_LOG_EVERY`, roughly every 5 minutes).
pub const NETWORK_DOWN_LOG_EVERY: u32 = 20;

/// SDK facilities the TypeScript keepalive relies on and `larkline-lark` lacks.
///
/// This is the typed TODO for wiring the watchdog: until at least the status
/// hook exists, the timer cannot make a decision and is not started by the
/// Bridge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum KeepaliveGap {
    /// TS `channel.getConnectionStatus()` — no equivalent in `lark-channel`
    /// 0.6; the connection lives inside `EventLoop::run`.
    #[error(
        "lark-channel exposes no WebSocket connection status, so the keepalive cannot detect a stuck socket"
    )]
    NoConnectionStatus,
    /// TS `controls.restart()` — `larkline-lark` has no in-process reconnect
    /// handle (only the OS-service `larkline restart`).
    #[error(
        "larkline-lark has no in-process force-reconnect handle, so the keepalive cannot bounce a stuck socket"
    )]
    NoForceReconnect,
}

/// All missing hooks, for callers that want to report the full gap.
pub const KEEPALIVE_GAPS: [KeepaliveGap; 2] = [
    KeepaliveGap::NoConnectionStatus,
    KeepaliveGap::NoForceReconnect,
];

/// A snapshot of the connection, mirroring the TS `getConnectionStatus()`
/// result closely enough for the watchdog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionStatus {
    /// SDK state string; only `"connected"` is special-cased, as in the TS.
    pub state: String,
    pub reconnect_attempts: u32,
}

impl ConnectionStatus {
    pub fn new(state: impl Into<String>, reconnect_attempts: u32) -> Self {
        Self {
            state: state.into(),
            reconnect_attempts,
        }
    }

    pub fn is_connected(&self) -> bool {
        self.state == "connected"
    }
}

/// Timing/filter phase of one timer tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TickGate {
    /// Time to read the connection status.
    Proceed,
    /// Another timer fired less than [`TIMER_STORM_GUARD`] after the last one;
    /// ignore it (and do not move the last-tick timestamp, as in the TS).
    Storm,
    /// The machine likely slept; counters were reset and this tick is skipped.
    WakeUp { slept: Duration },
}

/// Result of reading the connection status for a tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusDecision {
    /// `getConnectionStatus()` returned null: channel not initialized yet.
    NotInitialized,
    Connected {
        /// Ticks the socket had been counted as down before recovering.
        recovered_after: u32,
    },
    /// Not connected: probe whether the network can reach the API host.
    Probe,
}

/// Result of finishing a tick with (or without) the reachability probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ProbeDecision {
    /// Present when reachability returned after an outage; the caller logs
    /// "reachable again" with this many down ticks.
    pub network_recovered_after: Option<u32>,
    /// Present when the probe failed (the WS-side counter was reset).
    pub network_down_ticks: Option<u32>,
    /// True on the first failure and every [`NETWORK_DOWN_LOG_EVERY`]th.
    pub log_network_down: bool,
    /// Present when the network is reachable but the socket is still down;
    /// value is the consecutive-down count *before* any threshold reset.
    pub consecutive_down: Option<u32>,
    /// True when [`DEAD_THRESHOLD`] was reached and the caller must force a
    /// reconnect. The TS resets the counter at this point, and so does this.
    pub force_reconnect: bool,
}

/// Pure state behind the keepalive loop.
///
/// Call [`Self::begin_tick`] first, then [`Self::on_status`]; if that returns
/// [`StatusDecision::Probe`], probe and feed the result to [`Self::on_probe`].
/// Keeping the clock and the two async hooks outside makes the logic testable
/// without a runtime.
#[derive(Debug, Default)]
pub struct KeepaliveState {
    last_tick: Option<SystemTime>,
    consecutive_down: u32,
    network_down_ticks: u32,
}

impl KeepaliveState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Storm guard and wake-up detection for one timer tick.
    pub fn begin_tick(&mut self, now: SystemTime) -> TickGate {
        if let Some(last) = self.last_tick {
            let since = now.duration_since(last).unwrap_or_default();
            if !since.is_zero() && since < TIMER_STORM_GUARD {
                return TickGate::Storm;
            }
            if since > SLEEP_DETECT {
                // Don't trust counters captured pre-sleep.
                self.last_tick = Some(now);
                self.consecutive_down = 0;
                self.network_down_ticks = 0;
                return TickGate::WakeUp { slept: since };
            }
        }
        self.last_tick = Some(now);
        TickGate::Proceed
    }

    /// Account for the connection status (TS step after the timing checks).
    pub fn on_status(&mut self, status: Option<&ConnectionStatus>) -> StatusDecision {
        let Some(status) = status else {
            return StatusDecision::NotInitialized;
        };
        if status.is_connected() {
            let recovered_after = self.consecutive_down;
            self.consecutive_down = 0;
            self.network_down_ticks = 0;
            return StatusDecision::Connected { recovered_after };
        }
        StatusDecision::Probe
    }

    /// Account for the reachability probe of an unconnected socket.
    pub fn on_probe(&mut self, reachable: bool) -> ProbeDecision {
        let mut decision = ProbeDecision::default();

        if !reachable {
            // Blocked at the network level, not the WS: force-reconnect would
            // not help, so the WS-side counter is reset.
            self.network_down_ticks = self.network_down_ticks.saturating_add(1);
            self.consecutive_down = 0;
            decision.network_down_ticks = Some(self.network_down_ticks);
            decision.log_network_down = self.network_down_ticks == 1
                || self
                    .network_down_ticks
                    .is_multiple_of(NETWORK_DOWN_LOG_EVERY);
            return decision;
        }

        if self.network_down_ticks > 0 {
            decision.network_recovered_after = Some(std::mem::take(&mut self.network_down_ticks));
        }

        // Network is fine but the socket is not → the WS is stuck.
        self.consecutive_down = self.consecutive_down.saturating_add(1);
        decision.consecutive_down = Some(self.consecutive_down);
        if self.consecutive_down >= DEAD_THRESHOLD {
            decision.force_reconnect = true;
            self.consecutive_down = 0;
        }
        decision
    }

    /// Consecutive ticks the socket has been counted as down.
    pub fn consecutive_down(&self) -> u32 {
        self.consecutive_down
    }

    /// Consecutive probe failures while the network is unreachable.
    pub fn network_down_ticks(&self) -> u32 {
        self.network_down_ticks
    }
}
