//! WebSocket connection tracking and keepalive host for `larkline run`.
//!
//! `lark-channel`'s `EventLoop` owns the socket internally and has no public
//! status or restart API. The bridge wraps its connector/connection instead:
//! the wrapper observes every connection attempt, item and failure, and the
//! runner can drop the active `EventLoop::run` future to force a fresh
//! connection. That gives the core keepalive watchdog the two hooks the
//! TypeScript loop used (`getConnectionStatus()` and `controls.restart()`).

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::runtime::keepalive::{ConnectionStatus, KeepaliveHost};
use lark_channel::event::{
    EventConnection, EventConnectionItem, EventLoop, EventStreamConnector, ReceivedEvent,
};
use lark_channel::lark_openapi::{
    WebSocketClientConfig, WebSocketEvent, WebSocketEventAck, WebSocketEventFrame,
};
use larkline_contract::ports::connection::ConnectionControl;
use tokio::sync::Notify;

#[derive(Debug, Default)]
struct TrackerState {
    initialized: bool,
    connected: bool,
    reconnect_attempts: u32,
    /// True when `disconnected()` already counted the disconnect transition so
    /// the immediately following `begin_attempt()` does not double-count it.
    counted_disconnect: bool,
}

/// Shared connection state plus the force-reconnect signal consumed by the
/// `EventLoop` supervisor.
#[derive(Debug, Default)]
pub struct ConnectionTracker {
    state: Mutex<TrackerState>,
    reconnect: Notify,
}

impl ConnectionTracker {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, TrackerState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn begin_attempt(&self) {
        let mut state = self.lock();
        if !state.initialized {
            state.initialized = true;
        } else if !state.connected {
            if state.counted_disconnect {
                state.counted_disconnect = false;
            } else {
                state.reconnect_attempts = state.reconnect_attempts.saturating_add(1);
            }
        }
        state.connected = false;
    }

    fn connected(&self) {
        let mut state = self.lock();
        state.initialized = true;
        state.connected = true;
        state.reconnect_attempts = 0;
        state.counted_disconnect = false;
    }

    fn disconnected(&self) {
        let mut state = self.lock();
        state.initialized = true;
        if state.connected {
            state.reconnect_attempts = state.reconnect_attempts.saturating_add(1);
            state.counted_disconnect = true;
        }
        state.connected = false;
    }

    /// Snapshot used by [`KeepaliveHost::connection_status`].
    pub fn status(&self) -> Option<ConnectionStatus> {
        let state = self.lock();
        if !state.initialized {
            return None;
        }
        Some(ConnectionStatus::new(
            if state.connected {
                "connected"
            } else {
                "reconnecting"
            },
            state.reconnect_attempts,
        ))
    }

    /// Request that the supervisor abandon the current socket and reconnect.
    pub fn request_reconnect(&self) {
        self.disconnected();
        self.reconnect.notify_one();
    }

    pub async fn wait_for_reconnect(&self) {
        self.reconnect.notified().await;
    }

    pub fn is_connected(&self) -> bool {
        self.lock().connected
    }
}

/// Connector wrapper that records successful and failed connection attempts.
pub struct TrackedConnector<C> {
    inner: C,
    tracker: Arc<ConnectionTracker>,
}

impl<C> TrackedConnector<C> {
    pub fn new(inner: C, tracker: Arc<ConnectionTracker>) -> Self {
        Self { inner, tracker }
    }
}

impl<C> EventStreamConnector for TrackedConnector<C>
where
    C: EventStreamConnector + Send,
    C::Connection: Send,
{
    type Connection = TrackedConnection<C::Connection>;

    async fn connect_event_stream(&mut self) -> lark_channel::Result<Self::Connection> {
        self.tracker.begin_attempt();
        match self.inner.connect_event_stream().await {
            Ok(connection) => {
                self.tracker.connected();
                Ok(TrackedConnection {
                    inner: connection,
                    tracker: Arc::clone(&self.tracker),
                })
            }
            Err(error) => {
                self.tracker.disconnected();
                Err(error)
            }
        }
    }

    fn websocket_client_config(&self) -> Option<WebSocketClientConfig> {
        self.inner.websocket_client_config()
    }
}

/// Connection wrapper that observes closure/errors reported while receiving.
pub struct TrackedConnection<C> {
    inner: C,
    tracker: Arc<ConnectionTracker>,
}

impl<C> EventConnection for TrackedConnection<C>
where
    C: EventConnection + Send,
{
    async fn next_websocket_event(
        &mut self,
    ) -> lark_channel::Result<Option<(WebSocketEventFrame, WebSocketEvent)>> {
        let result = self.inner.next_websocket_event().await;
        match &result {
            Ok(Some(_)) => self.tracker.connected(),
            Ok(None) => self.tracker.disconnected(),
            Err(_) => self.tracker.disconnected(),
        }
        result
    }

    async fn next_websocket_item(&mut self) -> lark_channel::Result<EventConnectionItem> {
        let result = self.inner.next_websocket_item().await;
        match &result {
            Ok(EventConnectionItem::Event(_, _)) => self.tracker.connected(),
            Ok(EventConnectionItem::Closed) | Err(_) => self.tracker.disconnected(),
            Ok(EventConnectionItem::Activity) => {}
        }
        result
    }

    async fn ack_websocket_event(
        &mut self,
        frame: &WebSocketEventFrame,
        ack: WebSocketEventAck,
    ) -> lark_channel::Result<()> {
        let result = self.inner.ack_websocket_event(frame, ack).await;
        if result.is_err() {
            self.tracker.disconnected();
        }
        result
    }

    fn heartbeat_interval(&self) -> Option<Duration> {
        self.inner.heartbeat_interval()
    }

    fn websocket_client_config(&self) -> Option<WebSocketClientConfig> {
        self.inner.websocket_client_config()
    }

    async fn send_heartbeat(&mut self) -> lark_channel::Result<()> {
        let result = self.inner.send_heartbeat().await;
        if result.is_err() {
            self.tracker.disconnected();
        }
        result
    }
}

fn is_fatal_event_loop_error(error: &lark_channel::Error) -> bool {
    matches!(
        error,
        lark_channel::Error::Config(_) | lark_channel::Error::Url(_)
    )
}

fn supervisor_backoff(consecutive_errors: u32) -> Duration {
    let shift = consecutive_errors.saturating_sub(1).min(5);
    let base_secs = (1u64 << shift).min(30);
    // Deterministic lightweight jitter derived from current subsec nanos.
    let jitter_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| u64::from(d.subsec_millis()) % 500)
        .unwrap_or(0);
    Duration::from_secs(base_secs) + Duration::from_millis(jitter_ms)
}

/// Run an `EventLoop` until shutdown, recovering from transient non-transport
/// errors with bounded exponential backoff, and rebuilding the active
/// connection whenever the tracker receives a force-reconnect request.
///
/// Tracks in-flight handler execution via a mutex guard so a force-reconnect
/// or shutdown waits briefly for an active event handler to finish instead of
/// abruptly dropping it mid-`mark_inbound_seen` / mid-callback-nonce persist.
pub async fn run_supervised<C, H, F, S>(
    event_loop: &mut EventLoop<C>,
    tracker: &ConnectionTracker,
    mut handler: H,
    shutdown: S,
) -> lark_channel::Result<()>
where
    C: EventStreamConnector,
    C::Connection: Send,
    H: FnMut(ReceivedEvent) -> F,
    F: Future<Output = lark_channel::Result<WebSocketEventAck>> + Send,
    S: Future<Output = ()>,
{
    tokio::pin!(shutdown);
    let inflight = Arc::new(tokio::sync::Mutex::new(()));
    let mut consecutive_errors: u32 = 0;

    loop {
        // Register the reconnect waiter BEFORE starting `event_loop.run` and
        // clear any stale buffered permit from a reconnect requested while we
        // were already restarting.
        let reconnect = tracker.wait_for_reconnect();
        tokio::pin!(reconnect);

        let wrapped_handler = {
            let inflight = Arc::clone(&inflight);
            let handler_ref = &mut handler;
            move |event: ReceivedEvent| {
                let inflight = Arc::clone(&inflight);
                let fut = (handler_ref)(event);
                async move {
                    let _guard = inflight.lock().await;
                    fut.await
                }
            }
        };

        enum LoopExit {
            Done(lark_channel::Result<()>),
            Reconnect,
            Shutdown,
        }

        let exit = tokio::select! {
            result = event_loop.run(wrapped_handler) => LoopExit::Done(result.map(|_| ())),
            _ = async {
                reconnect.await;
                // Wait briefly for any in-flight event handler to finish
                // committing its state before dropping the socket future.
                let _ = tokio::time::timeout(Duration::from_secs(3), inflight.lock()).await;
            } => LoopExit::Reconnect,
            _ = async {
                (&mut shutdown).await;
                let _ = tokio::time::timeout(Duration::from_secs(3), inflight.lock()).await;
            } => LoopExit::Shutdown,
        };

        match exit {
            LoopExit::Shutdown => return Ok(()),
            LoopExit::Reconnect => {
                consecutive_errors = 0;
                tracing::warn!("connection supervisor forcing WebSocket reconnect");
            }
            LoopExit::Done(Ok(())) => return Ok(()),
            LoopExit::Done(Err(error)) => {
                if is_fatal_event_loop_error(&error) {
                    return Err(error);
                }
                tracker.disconnected();
                consecutive_errors = consecutive_errors.saturating_add(1);
                let delay = supervisor_backoff(consecutive_errors);
                tracing::warn!(
                    %error,
                    attempt = consecutive_errors,
                    delay_ms = delay.as_millis() as u64,
                    "event loop exited with recoverable error; restarting after backoff"
                );
                tokio::select! {
                    _ = tokio::time::sleep(delay) => {}
                    _ = tracker.wait_for_reconnect() => {}
                    _ = &mut shutdown => return Ok(()),
                }
            }
        }
    }
}

/// Production keepalive host for the CLI long-connection runner.
pub struct RunKeepaliveHost {
    tracker: Arc<ConnectionTracker>,
    base_url: String,
    client: reqwest::Client,
}

impl RunKeepaliveHost {
    pub fn new(tracker: Arc<ConnectionTracker>, base_url: impl Into<String>) -> Self {
        Self {
            tracker,
            base_url: base_url.into(),
            client: reqwest::Client::builder()
                .build()
                .expect("keepalive HTTP client"),
        }
    }
}

impl KeepaliveHost for RunKeepaliveHost {
    fn connection_status(&self) -> Option<ConnectionStatus> {
        self.tracker.status()
    }

    fn probe_reachable(&self) -> Pin<Box<dyn Future<Output = bool> + Send + '_>> {
        Box::pin(async move {
            // Any answer, including an HTTP 4xx, means the API host is
            // reachable at the network level; only transport failure counts
            // as a network outage.
            self.client.head(&self.base_url).send().await.is_ok()
        })
    }

    fn force_reconnect(&self) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + '_>> {
        Box::pin(async move {
            self.tracker.request_reconnect();
            Ok(())
        })
    }
}

impl ConnectionControl for ConnectionTracker {
    fn connection_status(&self) -> Option<ConnectionStatus> {
        self.status()
    }

    fn request_reconnect(&self) {
        ConnectionTracker::request_reconnect(self);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct FakeConnection {
        items: VecDeque<Result<EventConnectionItem, ()>>,
    }

    impl EventConnection for FakeConnection {
        async fn next_websocket_event(
            &mut self,
        ) -> lark_channel::Result<Option<(WebSocketEventFrame, WebSocketEvent)>> {
            Ok(None)
        }

        async fn next_websocket_item(&mut self) -> lark_channel::Result<EventConnectionItem> {
            match self.items.pop_front() {
                Some(Ok(item)) => Ok(item),
                Some(Err(())) => Err(lark_channel::Error::Transport("closed".into())),
                None => Ok(EventConnectionItem::Closed),
            }
        }

        async fn ack_websocket_event(
            &mut self,
            _frame: &WebSocketEventFrame,
            _ack: WebSocketEventAck,
        ) -> lark_channel::Result<()> {
            Ok(())
        }
    }

    struct FakeConnector {
        fail: Arc<AtomicBool>,
        attempts: Arc<AtomicUsize>,
    }

    impl EventStreamConnector for FakeConnector {
        type Connection = FakeConnection;

        async fn connect_event_stream(&mut self) -> lark_channel::Result<Self::Connection> {
            self.attempts.fetch_add(1, Ordering::SeqCst);
            if self.fail.load(Ordering::SeqCst) {
                return Err(lark_channel::Error::Transport("connect failed".into()));
            }
            Ok(FakeConnection {
                items: VecDeque::from([Ok(EventConnectionItem::Activity)]),
            })
        }
    }

    #[tokio::test]
    async fn tracker_reports_status_and_notifies_force_reconnect() {
        let tracker = Arc::new(ConnectionTracker::new());
        assert!(tracker.status().is_none());
        assert!(!tracker.is_connected());

        tracker.request_reconnect();
        tokio::time::timeout(Duration::from_secs(1), tracker.wait_for_reconnect())
            .await
            .expect("reconnect signal");
        assert_eq!(tracker.status().unwrap().state, "reconnecting");
    }

    #[tokio::test]
    async fn tracked_connector_observes_connect_success_failure_and_closure() {
        let tracker = Arc::new(ConnectionTracker::new());
        let fail = Arc::new(AtomicBool::new(true));
        let attempts = Arc::new(AtomicUsize::new(0));
        let mut connector = TrackedConnector::new(
            FakeConnector {
                fail: Arc::clone(&fail),
                attempts: Arc::clone(&attempts),
            },
            Arc::clone(&tracker),
        );

        assert!(connector.connect_event_stream().await.is_err());
        let status = tracker.status().expect("initialized after attempt");
        assert_eq!(status.state, "reconnecting");
        assert_eq!(status.reconnect_attempts, 0);

        fail.store(false, Ordering::SeqCst);
        let mut connection = connector.connect_event_stream().await.unwrap();
        let status = tracker.status().unwrap();
        assert_eq!(status.state, "connected");
        assert_eq!(status.reconnect_attempts, 0);

        // Activity keeps the connection marked connected; closure marks it
        // reconnecting so the keepalive probe starts counting.
        assert!(matches!(
            connection.next_websocket_item().await.unwrap(),
            EventConnectionItem::Activity
        ));
        assert!(tracker.is_connected());
        assert!(matches!(
            connection.next_websocket_item().await.unwrap(),
            EventConnectionItem::Closed
        ));
        assert!(!tracker.is_connected());
        assert_eq!(tracker.status().unwrap().reconnect_attempts, 1);
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn supervised_loop_restarts_connection_after_force_reconnect() {
        struct HangingConnection;
        impl EventConnection for HangingConnection {
            async fn next_websocket_event(
                &mut self,
            ) -> lark_channel::Result<Option<(WebSocketEventFrame, WebSocketEvent)>> {
                std::future::pending().await
            }
            async fn ack_websocket_event(
                &mut self,
                _frame: &WebSocketEventFrame,
                _ack: WebSocketEventAck,
            ) -> lark_channel::Result<()> {
                Ok(())
            }
        }
        struct CountingConnector {
            attempts: Arc<AtomicUsize>,
        }
        impl EventStreamConnector for CountingConnector {
            type Connection = HangingConnection;
            async fn connect_event_stream(&mut self) -> lark_channel::Result<Self::Connection> {
                self.attempts.fetch_add(1, Ordering::SeqCst);
                Ok(HangingConnection)
            }
        }

        let tracker = Arc::new(ConnectionTracker::new());
        let attempts = Arc::new(AtomicUsize::new(0));
        let connector = TrackedConnector::new(
            CountingConnector {
                attempts: Arc::clone(&attempts),
            },
            Arc::clone(&tracker),
        );
        let mut event_loop = EventLoop::new(connector);
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn({
            let tracker = Arc::clone(&tracker);
            async move {
                run_supervised(
                    &mut event_loop,
                    &tracker,
                    |_| async { Ok(WebSocketEventAck::ok()) },
                    async {
                        let _ = shutdown_rx.await;
                    },
                )
                .await
            }
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while attempts.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("initial connection");
        tracker.request_reconnect();
        tokio::time::timeout(Duration::from_secs(2), async {
            while attempts.load(Ordering::SeqCst) < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("forced reconnect");
        shutdown_tx.send(()).unwrap();
        task.await.unwrap().unwrap();
        assert!(attempts.load(Ordering::SeqCst) >= 2);
    }
    #[tokio::test]
    async fn keepalive_host_forwards_force_reconnect_to_tracker() {
        let tracker = Arc::new(ConnectionTracker::new());
        let host = RunKeepaliveHost::new(Arc::clone(&tracker), "http://127.0.0.1:1");
        assert!(host.connection_status().is_none());
        host.force_reconnect().await.unwrap();
        tokio::time::timeout(Duration::from_secs(1), tracker.wait_for_reconnect())
            .await
            .expect("host force reconnect signal");
        assert_eq!(tracker.status().unwrap().state, "reconnecting");
    }

    #[test]
    fn disconnect_is_not_double_counted_before_next_connect() {
        let tracker = ConnectionTracker::new();
        tracker.connected();
        assert_eq!(tracker.status().unwrap().reconnect_attempts, 0);

        tracker.disconnected();
        tracker.disconnected();
        tracker.disconnected();
        assert_eq!(
            tracker.status().unwrap().reconnect_attempts,
            1,
            "repeated disconnect notifications before reconnect must count once"
        );

        // A fresh connect resets reconnect_attempts; the next disconnect starts at 1 again.
        tracker.connected();
        assert_eq!(tracker.status().unwrap().reconnect_attempts, 0);
        tracker.disconnected();
        assert_eq!(tracker.status().unwrap().reconnect_attempts, 1);
    }

    #[tokio::test]
    async fn supervised_loop_recovers_from_transient_non_transport_error() {
        struct FlakyHttpConnector {
            attempts: Arc<AtomicUsize>,
        }

        struct HangingConn;
        impl EventConnection for HangingConn {
            async fn next_websocket_event(
                &mut self,
            ) -> lark_channel::Result<Option<(WebSocketEventFrame, WebSocketEvent)>> {
                std::future::pending().await
            }
            async fn ack_websocket_event(
                &mut self,
                _frame: &WebSocketEventFrame,
                _ack: WebSocketEventAck,
            ) -> lark_channel::Result<()> {
                Ok(())
            }
        }

        impl EventStreamConnector for FlakyHttpConnector {
            type Connection = HangingConn;
            async fn connect_event_stream(&mut self) -> lark_channel::Result<Self::Connection> {
                let attempt = self.attempts.fetch_add(1, Ordering::SeqCst);
                if attempt == 0 {
                    return Err(lark_channel::Error::HttpStatus { status: 503 });
                }
                Ok(HangingConn)
            }
        }

        let tracker = Arc::new(ConnectionTracker::new());
        let attempts = Arc::new(AtomicUsize::new(0));
        let connector = TrackedConnector::new(
            FlakyHttpConnector {
                attempts: Arc::clone(&attempts),
            },
            Arc::clone(&tracker),
        );
        let mut event_loop = EventLoop::new(connector);
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn({
            let tracker = Arc::clone(&tracker);
            async move {
                run_supervised(
                    &mut event_loop,
                    &tracker,
                    |_| async { Ok(WebSocketEventAck::ok()) },
                    async {
                        let _ = shutdown_rx.await;
                    },
                )
                .await
            }
        });

        tokio::time::timeout(Duration::from_secs(4), async {
            while attempts.load(Ordering::SeqCst) < 2 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("run_supervised must recover from recoverable non-Transport errors");
        shutdown_tx.send(()).unwrap();
        task.await.unwrap().unwrap();
        assert!(attempts.load(Ordering::SeqCst) >= 2);
    }
}
