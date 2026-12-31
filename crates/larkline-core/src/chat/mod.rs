//! Run flow: policy -> queue -> card -> agent -> card updates -> session.
//!
//! Working directories are per session scope: `/cd` persists an override in
//! the workspace store, and every run snapshots the effective cwd before
//! spawning the agent. Changing the cwd mid-run therefore never moves an
//! already running agent; the next message picks up the new directory.
//!
//! A scope is the chat id for p2p / regular-group messages and
//! `chatId:threadId` for topic-group messages (see [`scope_key`]); each topic
//! thread therefore has its own session, cwd, pending queue and live run.
//! Every scope is also a debounce scope (see [`crate::chat::pending_queue`], a port of
//! `src/bot/pending-queue.ts`): a message opens a 600ms quiet window and
//! messages arriving inside it merge into one agent run. While that run is
//! live the scope is blocked, so later messages keep accumulating instead of
//! spawning a competing agent; when the run ends the window re-arms and the
//! next batch starts. `/stop` interrupts the live run and drops the queued
//! batch. The run flow itself (`run_batch`) is cooperative: the stop signal, the
//! idle watchdog, the 30-minute wall-clock safety net and the 8.5-minute
//! progress-card pause are all waited on with `tokio::select!`, and an
//! interrupt always reaches `finalize`.
//!
//! ## Idle watchdog
//!
//! A run is stopped when the agent stays silent for the configured idle
//! timeout (port of `runIdleTimeoutMs` / `/timeout` in `src/bot/channel.ts`):
//! the per-scope `/timeout` override (`0` = off) wins over
//! `preferences.runIdleTimeoutMinutes` (clamped 1-120, absent/0 = off). The
//! timer re-arms on every agent event and pauses while any `tool_use` id has
//! no matching `tool_result` — a long-running tool (for example an OAuth flow
//! blocked on a browser) is legitimate agent silence, not a hang. On expiry
//! the agent child is killed, the partial answer is kept and the card reports
//! the idle-timeout notice (TS `markIdleTimeout`). TypeScript has no wall
//! clock at all; the Rust bridge keeps [`RUN_TIMEOUT`] only as a final safety
//! net for runs where the watchdog is disabled, so an actively streaming run
//! is never cut at 30 minutes when a timeout is configured.
//!
//! ## `/stop` targeting
//!
//! Every live run is registered in [`CoreRuntime::active`] by scope, so `/stop`
//! works for all three run kinds:
//!
//! * **Plain `/stop`** aborts exactly the scope of the message that sent it:
//!   the chat for p2p / regular groups, or `chatId:threadId` for a topic, and
//!   drops that scope's queued batch. This matches the TypeScript bridge.
//! * **`/stop <scope>`** (admin-only, like TypeScript's `handleStop`) aborts
//!   the run registered under that exact scope. This is how a user aborts a
//!   run that has no chat scope of its own: a cloud-doc comment run under
//!   `comment:<16-hex digest>` or a meeting run under `meeting:<meeting_id>`.
//!   `/status` lists every live scope so the id is discoverable.
//! * **The card stop button** signs the run scope into its callback token and
//!   calls the same `stop_scope`, so it aborts the same runs (IM runs have the
//!   only cards; comment/meeting runs have no stop button of their own).
//!
//! IM runs are interrupted cooperatively: `stop_scope` sets the run's
//! [`RunInterrupt`], the loop kills the agent child, keeps the partial answer,
//! finalizes the progress card with the interrupted notice and the run guard then removes
//! the `active` entry and releases the global permit. A 5-second abort watchdog
//! covers a hung finalize. Comment and meeting runs keep the immediate abort
//! path (their own loops own the agent); their guard and permit cleanup is
//! unchanged.
//!
//! A second, global limit caps how many agent runs may be live at once across
//! every scope ([`crate::chat::limit`], the port of `src/bot/process-pool.ts`).
//! The cap comes from the live profile's `preferences.maxConcurrentRuns` and is
//! refreshed by `reload_profile` after `/config set maxConcurrentRuns`. A due
//! batch that cannot get a slot stays in the pending queue — blocked only once
//! it actually starts — and the queue driver retries when a run releases its
//! slot. Comment and meeting runs, which have no pending queue, take a permit
//! with a bounded wait instead. Per-scope serialization is unchanged: one run
//! per scope, always.
//!
//! `/config set`, `/cd`, `/ws` and `/meeting` use a shared admin gate
//! ([`crate::chat::owner::can_run_admin_command`]): configured admins (or the legacy
//! allowed-users fallback) plus the runtime app owner resolved from
//! `application/v6/applications/<app_id>`. The owner lookup fails closed for
//! non-admins; see [`crate::chat::owner`] for the cache/refresh semantics.
//!
//! The long-connection runner starts the keepalive watchdog around the
//! WebSocket `EventLoop`; the CLI host supplies connection status, an HTTP
//! reachability probe and a force-reconnect handle.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use crate::durable::DurableRuntime;
use crate::durable::outbox::{OutboxDispatcher, OutboxTransport};
use crate::execution::render::{
    card_click_allowed, card_click_message, reply_mode_label, strip_callback_markers, tenant_label,
};
use crate::execution::state::{
    ActiveRun, BatchClaim, BatchStart, ClaimedBatch, InteractionDecision, RunGuard,
    RunInteractions, RunInterrupt, TrackedRunGuard,
};
use crate::execution::watchdog::resolve_idle_timeout_minutes;
use crate::permissions::PermissionManager;
use crate::policy;
use crate::presentation::reply;
use larkline_contract::model::action::CardActionEvent;
use larkline_contract::model::settings::EffectiveSessionSettings;
use larkline_contract::ports::agent::AgentRuntime;
use larkline_contract::ports::callback::{CallbackAuthPort, CallbackExpected, CallbackTokenPort};
use larkline_contract::ports::connection::ConnectionControl;
use larkline_contract::ports::cot::CotTransportPort;
use larkline_contract::ports::media::MediaResolverPort;
use larkline_contract::ports::platform::{PlatformPort, ReactionPort};
use larkline_contract::ports::repositories::{
    PendingRepository, ProfileRepository, ProjectRepository, ScopeSettingsRepository,
    SessionRepository, WorkspaceRepository,
};
use larkline_kernel::config::{Preferences, ProfileConfig, ProviderId};
use larkline_kernel::domain::message::InboundMessage;
use owner::OwnerGate;
use pending_queue::{PendingQueue, QueueLimits};
pub(crate) const CARD_SAFE_AGE: Duration = Duration::from_secs(8 * 60 + 30);
pub(crate) const STREAMING_ELEMENT_ID: &str = "stream_md";
pub const TYPING: &str = "Typing";

/// Card updates are throttled; Feishu rate-limits card writes and a token
/// stream would otherwise produce dozens of updates per second.
pub(crate) const CARD_UPDATE_INTERVAL: Duration = Duration::from_millis(900);
/// Hard wall-clock cap for one agent run.
///
/// TypeScript has no wall clock: it relies on the idle watchdog alone. The
/// Rust bridge keeps this cap only as a final safety net when the watchdog is
/// disabled for the run (no `/timeout` override and no
/// `preferences.runIdleTimeoutMinutes`); with the watchdog enabled the run is
/// governed by agent activity instead, so a long but active run is not cut at
/// 30 minutes. Comment and meeting runs (which have their own loops) still use
/// it as their only cap.
pub const RUN_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// How long a comment / meeting run waits for a global run slot before it
/// gives up. Those runs have no pending queue, so waiting forever would leave
/// the user without an answer; the queue-driven IM path still waits
/// indefinitely because its messages stay queued.
pub const RUN_SLOT_WAIT: Duration = Duration::from_secs(30);
/// Locale key for the user-visible result when [`RUN_SLOT_WAIT`] expires.
pub const RUN_SLOT_TIMEOUT_REPLY_KEY: &str = "chat.run_slot_timeout_reply";
/// Quiet window before a batch of messages starts a run. The TypeScript bridge
/// uses the same 600ms (`DEBOUNCE_MS` in `src/bot/channel.ts`).
const DEBOUNCE: Duration = Duration::from_millis(600);
/// Last-resort abort if a cooperatively interrupted run has not finished its
/// finalize within this window. Normal `/stop` always goes through finalize;
/// this only covers a hung agent kill or card write.
#[cfg(not(test))]
const STOP_WATCHDOG: Duration = Duration::from_secs(5);
/// Unit tests must not sleep for the production watchdog window; the behaviour
/// (abort only while the same run is still registered) is identical.
#[cfg(test)]
const STOP_WATCHDOG: Duration = Duration::from_millis(50);
/// Final frame written when a progress card reaches [`CARD_SAFE_AGE`] while the
/// run is still live (port of TS `STREAM_CARD_PAUSE_NOTE`). The answer is then
/// delivered as a separate message/card when the run finishes.
pub(crate) const STREAM_PAUSED_NOTE_KEY: &str = "chat.stream_paused_note";
/// Upper bound on messages queued per scope.
///
/// The TypeScript queue is unbounded; this is a Rust-only memory guard for a
/// bridge whose runs may last up to [`RUN_TIMEOUT`]. On overflow the oldest
/// message is dropped (the newest user intent survives) and a warning is
/// logged; [`QueueLimits::unbounded`] restores exact TS semantics.
const MAX_PENDING_PER_SCOPE: usize = 100;
/// How long a permission prompt waits for a user decision before the bridge
/// denies it automatically. The approval card is a separate non-streaming
/// message, so this is unrelated to the 8.5-minute progress-card window.
const DEFAULT_APPROVAL_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Marker the bridge (and bridge-aware agents) put on callback button values.
pub(crate) const BRIDGE_CALLBACK_MARKER: &str =
    larkline_contract::ports::callback::BRIDGE_CALLBACK_MARKER;
/// Token field of an agent-rendered callback button.
pub(crate) const BRIDGE_TOKEN_FIELD: &str = larkline_contract::ports::callback::BRIDGE_TOKEN_FIELD;
/// Action bound into v1 tokens for agent-rendered callbacks.
pub(crate) const AGENT_CALLBACK_ACTION: &str =
    larkline_contract::ports::callback::AGENT_CALLBACK_ACTION;

/// Key for the reply to a `/config set` from a sender outside the admin gate.
const CONFIG_DENIED_KEY: &str = "chat.config_admin_only";

/// Key for the reply to `/stop <scope>` from a sender outside the admin gate.
const STOP_SCOPE_DENIED_KEY: &str = "chat.stop_scope_admin_only";

/// Callback used by `/stop <scope>` so external run owners can synchronously
/// abort their own tracked runs (for example the meeting manager).
pub trait ScopeStopHook: Send + Sync {
    fn interrupt_scope(&self, scope: &str) -> bool;
}

pub struct CoreRuntime {
    /// Outbound message/card transport port.
    pub transport: Arc<dyn larkline_contract::ports::platform::PlatformPort>,
    /// Adapter-owned card renderer.
    pub cards: Arc<dyn larkline_contract::ports::cards::CardRenderer>,
    /// Working-reaction calls.
    pub reaction_transport: Arc<dyn larkline_contract::ports::platform::ReactionPort>,
    pub profile: ProfileConfig,
    pub agent_binary: PathBuf,
    pub bot_open_id: Option<String>,
    pub bot_name: Option<String>,
    /// Dynamically resolved bot identity (updated once `/open-apis/bot/v3/info`
    /// succeeds at startup). Falls back to static `bot_open_id`/`bot_name`.
    pub(crate) bot_identity: StdMutex<(Option<String>, Option<String>)>,
    pub(crate) profile_repo: Arc<dyn larkline_contract::ports::repositories::ProfileRepository>,
    pub(crate) profile_name: String,
    pub(crate) default_workspace_dir: PathBuf,
    pub(crate) tokens: Arc<dyn larkline_contract::ports::callback::CallbackTokenPort>,
    /// Unified permission/question manager backed by durable interactions.
    pub(crate) permissions: Arc<PermissionManager>,
    /// At-least-once platform effect dispatcher.
    pub(crate) outbox_dispatcher: Arc<OutboxDispatcher>,
    /// Verifier for agent-rendered card callbacks.
    pub(crate) callback_auth: Option<Arc<dyn larkline_contract::ports::callback::CallbackAuthPort>>,
    /// Live profile used by the run flow.
    pub(crate) live_profile: StdMutex<ProfileConfig>,
    /// Global cap on concurrent runs.
    pub(crate) run_limit: Arc<RunLimiter>,
    /// Cached application-owner lookup used by the admin command gate.
    pub(crate) owner: OwnerGate,
    pub(crate) sessions: Arc<dyn larkline_contract::ports::repositories::SessionRepository>,
    pub(crate) workspaces: Arc<dyn larkline_contract::ports::repositories::WorkspaceRepository>,
    pub(crate) projects: Arc<dyn larkline_contract::ports::repositories::ProjectRepository>,
    pub(crate) scope_settings:
        Arc<dyn larkline_contract::ports::repositories::ScopeSettingsRepository>,
    /// Display-language resolution at request/render boundaries.
    pub(crate) locale_service: crate::chat::locale::LocaleService,
    pub(crate) agent_registry: Arc<dyn larkline_contract::ports::agent::AgentRuntime>,
    /// Chat-command subagent task runner.
    pub(crate) task_executor: Arc<crate::execution::task::DriverTaskExecutor>,
    /// Background task groups created by `/task`.
    pub(crate) task_groups: StdMutex<HashMap<String, larkline_contract::model::ChatTaskGroup>>,
    /// Durable persistence for `/task` groups and subagent states.
    pub(crate) chat_tasks: Arc<dyn larkline_contract::ports::task::ChatTaskRepository>,
    /// Active local tool commands started by `/test`, `/build` or `/lint`.
    pub(crate) tool_runs: Arc<StdMutex<HashMap<String, tokio::task::AbortHandle>>>,
    /// Creates Feishu group chats for `/new` sessions.
    pub(crate) chat_provisioner: Arc<dyn larkline_contract::ports::chat::ChatProvisioner>,
    /// In-memory `/new` wizard state keyed by request id.
    pub(crate) new_session_wizards: Arc<crate::commands::session::new::NewSessionBroker>,
    /// Inbound attachment resolver port.
    pub(crate) media: Arc<dyn larkline_contract::ports::media::MediaResolverPort>,
    /// Live run per scope. A run keeps its scope's pending queue blocked.
    pub(crate) active: StdMutex<HashMap<String, ActiveRun>>,
    /// Debounced per-scope message queue (pure structure; no timers inside).
    pub(crate) pending: StdMutex<PendingQueue<InboundMessage>>,
    /// Wakes the queue driver when a batch is armed, cancelled or unblocked.
    pub(crate) pending_wakeup: Notify,
    /// Whether the queue driver task has been spawned (lazily, on first push).
    pub(crate) pending_driver_started: AtomicBool,
    /// Id for the next run; guards [`CoreRuntime::finish_run`] against a late guard
    /// from an aborted run clearing its successor's block.
    pub(crate) next_run_id: AtomicU64,
    /// Per-scope session generation.
    pub(crate) run_generations: StdMutex<HashMap<String, u64>>,
    /// Transport for COT process messages.
    pub(crate) cot_transport: Arc<dyn larkline_contract::ports::cot::CotTransportPort>,
    /// Wall-clock length of one configured idle-timeout minute.
    pub(crate) idle_timeout_unit: Duration,
    /// How long one progress card stays updatable before rollover.
    pub(crate) card_safe_age: Duration,
    /// SQLite-backed durable event/turn/interaction pipeline.
    pub(crate) durable: DurableRuntime,
    /// Structured in-process runtime counters for diagnostics.
    pub(crate) metrics: Arc<crate::metrics::RuntimeMetrics>,
    /// Per-workspace concurrency policy applied to durable runtime runs.
    pub(crate) workspace_leases: crate::execution::workspace_policy::WorkspaceLeaseManager,
    /// Durable copy of the pending queue.
    pub(crate) pending_store:
        Arc<dyn larkline_contract::ports::repositories::PendingRepository<InboundMessage>>,
    /// Serializes disk writes to `pending.json` and rejects stale snapshots.
    pub(crate) pending_persist_lock: Arc<StdMutex<()>>,
    pub(crate) pending_persist_seq: Arc<AtomicU64>,
    pub(crate) pending_persisted_seq: Arc<AtomicU64>,
    /// Messages restored from pending.json at startup.
    pub(crate) restored_pending: AtomicUsize,
    /// How long one permission prompt waits for a user decision.
    pub(crate) approval_timeout: Duration,
    /// Optional adapter hook invoked for explicit `/stop <scope>` targets.
    pub(crate) scope_stop_hook: StdMutex<Option<Arc<dyn ScopeStopHook>>>,
    /// Optional long-connection control injected by the CLI host.
    pub(crate) connection_control: StdMutex<Option<Arc<dyn ConnectionControl>>>,
    /// Last event-retention pruning outcome for `/doctor`.
    pub(crate) retention_status: StdMutex<crate::durable::retention::RetentionStatus>,
    /// Last reported provider token usage for each chat scope.
    pub(crate) scope_usage: StdMutex<HashMap<String, larkline_kernel::domain::UsageInfo>>,
    /// Scopes whose next runs are restricted to read-only planning mode.
    pub(crate) plan_modes: StdMutex<HashSet<String>>,
    /// Pending `/init` previews keyed by scope: `(path, content)`.
    pub(crate) init_drafts: StdMutex<HashMap<String, (PathBuf, String)>>,
    /// Pending `/commit <message>` drafts keyed by scope (message only).
    pub(crate) commit_drafts: StdMutex<HashMap<String, String>>,
}

pub mod limit;
pub use limit::{RunLimiter, RunPermit};
mod card_actions;
mod handlers;
mod lifecycle;
pub(crate) mod locale;
mod maintenance;
mod message;
pub mod owner;
pub(crate) mod path;
pub mod pending_queue;
mod queue;
mod quota;
mod scope;
mod settings;
pub use lifecycle::CoreRuntimeDeps;
pub use scope::scope_key;
pub(crate) use scope::*;

/// Lock a queue/map, recovering the guard if a panic poisoned it.
fn lock<T>(mutex: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Profile-configured default cwd (`workspaces.default`), shared with the
/// effective-settings resolver in `session_settings`.
pub(crate) use larkline_contract::model::settings::profile_default_workspace;

pub(crate) use crate::commands::settings::config::{PreferenceEdit, parse_config_set};
pub(crate) use path::validate_cd_target_with_locale;
