//! App-level keepalive — port of `src/bot/keepalive.ts`.
//!
//! The TypeScript loop is a defense-in-depth watchdog for the long connection:
//! every 15s it reads the connection status, and — only when the network can
//! reach Feishu/Lark but the WebSocket is still not connected for three
//! consecutive ticks — forces a reconnect. It also detects machine sleep,
//! guards against a timer storm on wake-up, and rate-limits "network
//! unreachable" logs.
//!
//! The pure state machine is host-agnostic; [`KeepaliveHost`] supplies
//! connection status, an HTTP reachability probe and a force-reconnect handle.
//! The CLI production host wraps the SDK WebSocket connector/connection and
//! restarts the event loop when requested (see `larkline_cli::runtime::connection`).

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
#[cfg(test)]
use std::time::Duration;
use std::time::SystemTime;

pub use crate::domain::keepalive::{
    ConnectionStatus, DEAD_THRESHOLD, HTTP_PROBE_TIMEOUT, KEEPALIVE_INTERVAL, KeepaliveState,
    NETWORK_DOWN_LOG_EVERY, ProbeDecision, SLEEP_DETECT, StatusDecision, TIMER_STORM_GUARD,
    TickGate,
};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;

/// The two connection hooks plus the probe the timer needs.
///
/// Production wiring lives in the CLI long-connection runner; tests can supply
/// a deterministic host without a network or real socket.
pub trait KeepaliveHost: Send + Sync + 'static {
    /// `channel.getConnectionStatus()`; `None` before the channel initializes.
    fn connection_status(&self) -> Option<ConnectionStatus>;

    /// Whether the API host answers at the network level. The TS issues a
    /// `HEAD` request; any answer counts. The timer wraps this in
    /// [`HTTP_PROBE_TIMEOUT`].
    fn probe_reachable(&self) -> Pin<Box<dyn Future<Output = bool> + Send + '_>>;

    /// `controls.restart()` — bounce the long connection.
    fn force_reconnect(&self) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + '_>>;
}

/// Shutdown handle for the keepalive timer.
pub struct KeepaliveHandle {
    shutdown: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl KeepaliveHandle {
    /// Stop the timer; safe to call more than once.
    pub fn stop(&self) {
        let _ = self.shutdown.send(true);
        self.task.abort();
    }
}

impl Drop for KeepaliveHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Start the 15s keepalive timer.
pub fn start_keepalive<H: KeepaliveHost>(host: Arc<H>) -> KeepaliveHandle {
    let (shutdown, receiver) = watch::channel(false);
    let task = tokio::spawn(run(host, receiver));
    KeepaliveHandle { shutdown, task }
}

async fn run<H: KeepaliveHost>(host: Arc<H>, mut shutdown: watch::Receiver<bool>) {
    let mut state = KeepaliveState::new();
    // `interval_at` skips tokio's immediate first tick, matching setInterval's
    // first fire after one full interval.
    let mut interval = tokio::time::interval_at(
        tokio::time::Instant::now() + KEEPALIVE_INTERVAL,
        KEEPALIVE_INTERVAL,
    );
    interval.set_missed_tick_behavior(MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    return;
                }
            }
            _ = interval.tick() => {}
        }

        match state.begin_tick(SystemTime::now()) {
            TickGate::Storm => continue,
            TickGate::WakeUp { slept } => {
                tracing::info!(slept_ms = slept.as_millis(), "keepalive wake-up");
                continue;
            }
            TickGate::Proceed => {}
        }

        let Some(status) = host.connection_status() else {
            continue;
        };
        match state.on_status(Some(&status)) {
            StatusDecision::NotInitialized => continue,
            StatusDecision::Connected { recovered_after } => {
                if recovered_after > 0 {
                    tracing::info!(after_ticks = recovered_after, "keepalive recovered");
                }
                continue;
            }
            StatusDecision::Probe => {}
        }

        let reachable = tokio::time::timeout(HTTP_PROBE_TIMEOUT, host.probe_reachable())
            .await
            .unwrap_or_default();
        let decision = state.on_probe(reachable);

        if let Some(after_ticks) = decision.network_recovered_after {
            tracing::info!(after_ticks, "network reachable again");
        }
        if let Some(network_down_ticks) = decision.network_down_ticks
            && decision.log_network_down
        {
            tracing::warn!(network_down_ticks, "network unreachable");
        }
        if let Some(consecutive_down) = decision.consecutive_down {
            tracing::warn!(
                state = %status.state,
                reconnect_attempts = status.reconnect_attempts,
                consecutive_down,
                "ws stuck"
            );
        }
        if decision.force_reconnect {
            tracing::warn!(state = %status.state, "keepalive force-reconnect");
            if let Err(err) = host.force_reconnect().await {
                tracing::warn!(error = %err, "force reconnect failed");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(base: SystemTime, millis: u64) -> SystemTime {
        base + Duration::from_millis(millis)
    }

    fn connected() -> ConnectionStatus {
        ConnectionStatus::new("connected", 0)
    }

    fn disconnected() -> ConnectionStatus {
        ConnectionStatus::new("reconnecting", 2)
    }

    #[test]
    fn first_tick_always_proceeds() {
        let mut state = KeepaliveState::new();
        assert_eq!(state.begin_tick(SystemTime::now()), TickGate::Proceed);
    }

    #[test]
    fn timer_storm_is_ignored_and_does_not_move_the_last_tick() {
        let t0 = SystemTime::now();
        let mut state = KeepaliveState::new();
        assert_eq!(state.begin_tick(t0), TickGate::Proceed);

        assert_eq!(state.begin_tick(at(t0, 1_000)), TickGate::Storm);
        // The crossing tick is measured from t0, not the storm tick.
        assert_eq!(state.begin_tick(at(t0, 15_000)), TickGate::Proceed);
    }

    #[test]
    fn wake_up_resets_counters_and_skips_the_tick() {
        let t0 = SystemTime::now();
        let mut state = KeepaliveState::new();
        state.begin_tick(t0);
        // Two stuck ticks before the laptop sleeps.
        state.on_status(Some(&disconnected()));
        state.on_probe(true);
        state.on_status(Some(&disconnected()));
        state.on_probe(true);
        assert_eq!(state.consecutive_down(), 2);

        let woke = at(t0, 31_000);
        assert_eq!(
            state.begin_tick(woke),
            TickGate::WakeUp {
                slept: Duration::from_secs(31)
            }
        );
        assert_eq!(state.consecutive_down(), 0);
        assert_eq!(state.network_down_ticks(), 0);
    }

    #[test]
    fn connected_status_clears_counters_and_reports_recovery() {
        let mut state = KeepaliveState::new();
        state.on_status(Some(&disconnected()));
        state.on_probe(true);

        assert_eq!(
            state.on_status(Some(&connected())),
            StatusDecision::Connected { recovered_after: 1 }
        );
        assert_eq!(state.consecutive_down(), 0);
        assert_eq!(state.network_down_ticks(), 0);
    }

    #[test]
    fn missing_status_is_ignored() {
        let mut state = KeepaliveState::new();
        state.on_status(Some(&disconnected()));
        assert_eq!(state.on_status(None), StatusDecision::NotInitialized);
        assert_eq!(state.consecutive_down(), 0);
        assert_eq!(state.network_down_ticks(), 0);
    }

    #[test]
    fn network_down_is_rate_limited_and_resets_the_ws_counter() {
        let mut state = KeepaliveState::new();
        state.on_status(Some(&disconnected()));
        state.on_probe(true); // ws down once
        assert_eq!(state.consecutive_down(), 1);

        let first = state.on_probe(false);
        assert_eq!(first.network_down_ticks, Some(1));
        assert!(first.log_network_down);
        assert_eq!(first.consecutive_down, None);
        assert_eq!(state.consecutive_down(), 0);

        let mut last = ProbeDecision::default();
        for _ in 2..=NETWORK_DOWN_LOG_EVERY {
            last = state.on_probe(false);
        }
        assert_eq!(last.network_down_ticks, Some(NETWORK_DOWN_LOG_EVERY));
        assert!(last.log_network_down);
        assert!(!state.on_probe(false).log_network_down);
    }

    #[test]
    fn reachability_returning_is_reported_once() {
        let mut state = KeepaliveState::new();
        state.on_probe(false);
        state.on_probe(false);

        let decision = state.on_probe(true);
        assert_eq!(decision.network_recovered_after, Some(2));
        assert!(!decision.force_reconnect);
        assert_eq!(state.network_down_ticks(), 0);

        // Already reachable: no repeated "recovered" event.
        let decision = state.on_probe(true);
        assert_eq!(decision.network_recovered_after, None);
    }

    #[test]
    fn three_reachable_but_down_ticks_force_a_reconnect() {
        let mut state = KeepaliveState::new();
        for _ in 0..(DEAD_THRESHOLD - 1) {
            let decision = state.on_probe(true);
            assert!(!decision.force_reconnect);
        }
        let decision = state.on_probe(true);
        assert!(decision.force_reconnect);
        assert_eq!(decision.consecutive_down, Some(DEAD_THRESHOLD));
        // The TS resets the counter right after triggering the reconnect.
        assert_eq!(state.consecutive_down(), 0);
    }

    #[test]
    fn recovery_and_force_reconnect_cannot_happen_on_the_same_tick() {
        // A failed probe resets the WS counter, so a later recover tick can
        // only be the *first* consecutive down tick — never the threshold one.
        let mut state = KeepaliveState::new();
        state.on_probe(false);
        let decision = state.on_probe(true);
        assert_eq!(decision.network_recovered_after, Some(1));
        assert_eq!(decision.consecutive_down, Some(1));
        assert!(!decision.force_reconnect);
    }

    #[test]
    fn ts_constants_are_preserved() {
        assert_eq!(KEEPALIVE_INTERVAL, Duration::from_secs(15));
        assert_eq!(SLEEP_DETECT, Duration::from_secs(30));
        assert_eq!(TIMER_STORM_GUARD, Duration::from_secs(5));
        assert_eq!(HTTP_PROBE_TIMEOUT, Duration::from_secs(5));
        assert_eq!(DEAD_THRESHOLD, 3);
        assert_eq!(NETWORK_DOWN_LOG_EVERY, 20);
    }
}
