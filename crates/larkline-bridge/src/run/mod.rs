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
//! Every scope is also a debounce scope (see [`larkline_core::domain::queue`], a port of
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
//! `⏱ N 分钟无响应,已自动终止` (TS `markIdleTimeout`). TypeScript has no wall
//! clock at all; the Rust bridge keeps [`RUN_TIMEOUT`] only as a final safety
//! net for runs where the watchdog is disabled, so an actively streaming run
//! is never cut at 30 minutes when a timeout is configured.
//!
//! ## `/stop` targeting
//!
//! Every live run is registered in [`Bridge::active`] by scope, so `/stop`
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
//! finalizes the progress card with `⏹ 已被中断` and the run guard then removes
//! the `active` entry and releases the global permit. A 5-second abort watchdog
//! covers a hung finalize. Comment and meeting runs keep the immediate abort
//! path (their own loops own the agent); their guard and permit cleanup is
//! unchanged.
//!
//! A second, global limit caps how many agent runs may be live at once across
//! every scope ([`crate::run_limit`], the port of `src/bot/process-pool.ts`).
//! The cap comes from the live profile's `preferences.maxConcurrentRuns` and is
//! refreshed by `reload_profile` after `/config set maxConcurrentRuns`. A due
//! batch that cannot get a slot stays in the pending queue — blocked only once
//! it actually starts — and the queue driver retries when a run releases its
//! slot. Comment and meeting runs, which have no pending queue, take a permit
//! with a bounded wait instead. Per-scope serialization is unchanged: one run
//! per scope, always.
//!
//! `/config set`, `/cd`, `/ws` and `/meeting` use a shared admin gate
//! ([`larkline_lark::owner::can_run_admin_command`]): configured admins (or the legacy
//! allowed-users fallback) plus the runtime app owner resolved from
//! `application/v6/applications/<app_id>`. The owner lookup fails closed for
//! non-admins; see [`larkline_lark::owner`] for the cache/refresh semantics.
//!
//! The TypeScript keepalive watchdog is **not** started here: its decisions
//! need a WebSocket connection status and a force-reconnect hook that
//! `larkline-lark` does not expose yet. See
//! [`crate::keepalive::KEEPALIVE_GAPS`] for the typed gap.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use async_trait::async_trait;
use lark_channel::event::CardActionEvent;
use lark_channel::message::{
    MessageChatType, MessageSenderInfo, MessageSenderType, NormalizedMessage, Recipient,
};
use larkline_agent::{
    AgentEvent, PermissionResponse, PromptContext, PromptMention, QuestionAnswer,
    TerminationReason, build_agent_prompt_with_attachments,
};
use larkline_core::{
    AppPaths, CoreError, MessageReplyMode, Preferences, ProfileConfig, ProjectStore,
    ScopeSettingsStore, SessionStore, TenantBrand, WorkspaceStore,
    config::{AgentKind, ProfileMode, ReasoningDisplay},
};
use larkline_lark::cot::{CotClient, CotTransport};
use larkline_lark::reactions::TYPING;
use larkline_lark::{CARD_SAFE_AGE, Channel, RestClient, STREAMING_ELEMENT_ID};
use serde_json::{Value, json};
use tokio::sync::{Mutex, Notify};
use tokio::task::{AbortHandle, JoinHandle};

use crate::acp_interactions::{
    ACP_INTERACTION_TIMEOUT, AcpAdminChecker, AcpInteractionHandler, AcpInteractions,
    AcpRunContext, AcpRunInteraction, is_acp_elicitation_action, is_acp_permission_action,
};
use crate::cot::{COT_DEGRADED_NOTICE, CotPlan, CotRun, CotRunParams};
use crate::meeting::{self, AgentSettings, MeetingHandle, MeetingHost, MeetingManager};
use crate::pending_store::PendingStore;
use crate::policy;
use crate::render::{
    ApprovalCardInput, Block, CardRenderOptions, MAX_CARD_TEXT_CHARS, QuestionCardInput,
    QuestionHybridCardInput, QuestionTextCardInput, RunView, approval_card, approval_decided_card,
    card_status, card_summary, question_card, question_card_questions, question_decided_card,
    question_hybrid_card, question_text_card, render_card,
};
use crate::run_limit::{RunLimiter, RunPermit};
use crate::text_render::{TextFormat, TextRenderOptions, render_text, render_text_without_footer};
use larkline_agent::agent_registry::{AgentRegistry, AgentRunRequest};
use larkline_agent::agent_runner::AgentProcess;
use larkline_core::domain::permission::RunPermissions;
use larkline_core::domain::queue::{PendingQueue, QueueLimits};
use larkline_core::domain::settings::{
    EffectiveSessionSettings, SettingsSources, migrate_legacy_state,
};
use larkline_lark::callback::{CallbackAuth, CallbackExpected, CallbackTokens};
use larkline_lark::media::{
    AttachmentDecision, AttachmentKind, MediaCache, MediaPolicy, NormalizedAttachment,
    to_prompt_attachments,
};
use larkline_lark::owner::{self, OwnerGate, RestOwnerSource};
use larkline_lark::reply;
use larkline_lark::transport::{BridgeStream, BridgeTransport, ReactionTransport};

/// Card updates are throttled; Feishu rate-limits card writes and a token
/// stream would otherwise produce dozens of updates per second.
const CARD_UPDATE_INTERVAL: Duration = Duration::from_millis(900);
/// Hard wall-clock cap for one agent run.
///
/// TypeScript has no wall clock: it relies on the idle watchdog alone. The
/// Rust bridge keeps this cap only as a final safety net when the watchdog is
/// disabled for the run (no `/timeout` override and no
/// `preferences.runIdleTimeoutMinutes`); with the watchdog enabled the run is
/// governed by agent activity instead, so a long but active run is not cut at
/// 30 minutes. Comment and meeting runs (which have their own loops) still use
/// it as their only cap.
pub(crate) const RUN_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// How long a comment / meeting run waits for a global run slot before it
/// gives up. Those runs have no pending queue, so waiting forever would leave
/// the user without an answer; the queue-driven IM path still waits
/// indefinitely because its messages stay queued.
pub(crate) const RUN_SLOT_WAIT: Duration = Duration::from_secs(30);
/// User-visible result when [`RUN_SLOT_WAIT`] expires.
pub(crate) const RUN_SLOT_TIMEOUT_REPLY: &str =
    "⏳ 当前并发任务已达上限，等待空闲运行槽超时，请稍后重试。";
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
const STREAM_PAUSED_NOTE: &str = "⏳ 任务仍在运行，过程消息已停止更新；完成后会单独发送最终答案。";
/// Final note on a progress card whose safe age elapsed while the run is
/// still live: the next card continues the same run.
const STREAM_ROLLOVER_NOTE: &str = "⏭ 过程已接续到下一张卡片。";
/// First line of a continuation card.
const STREAM_CONTINUATION_NOTE: &str = "↪ 接续上一张卡片。";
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
const BRIDGE_CALLBACK_MARKER: &str = larkline_lark::callback::BRIDGE_CALLBACK_MARKER;
/// Token field of an agent-rendered callback button.
const BRIDGE_TOKEN_FIELD: &str = larkline_lark::callback::BRIDGE_TOKEN_FIELD;
/// Action bound into v1 tokens for agent-rendered callbacks.
const AGENT_CALLBACK_ACTION: &str = larkline_lark::callback::AGENT_CALLBACK_ACTION;

/// `/config` usage text (also returned for unknown keys/values).
const CONFIG_USAGE: &str = "用法：\n\
     /config 查看当前配置\n\
     /config set messageReply <card|markdown|text>\n\
     /config set showToolCalls <true|false>\n\
     /config set maxConcurrentRuns <1-50>\n\
     （修改需管理员）";

/// Reply for a `/config set` from a sender outside the admin gate.
const CONFIG_DENIED_REPLY: &str = "❌ 只有管理员可以修改配置。";

/// Reply for `/stop <scope>` from a sender outside the admin gate.
const STOP_SCOPE_DENIED_REPLY: &str = "❌ 指定 scope 停止任务仅管理员可用。";

/// Session / pending-queue / active-run scope for an inbound message.
///
/// Port of the TypeScript `scopeFor` (`src/bot/scope.ts`), minus the chat-mode
/// API lookup: the Rust SDK already normalizes `thread_id` from the message
/// event, and a present thread id is the authoritative topic signal there too.
///
/// * **p2p / regular group** (no thread id): the chat id, exactly the key
///   `sessions.json` and `workspaces.json` have always used.
/// * **topic group** (thread id present): `chatId:threadId`, so every topic
///   thread gets its own session, cwd, pending queue and live run.
///
/// A topic-group message whose event dropped `thread_id` falls back to the
/// chat id (the same fallback `scopeFor` applies; the TypeScript intake path
/// additionally backfills the id through a message lookup, which the Rust
/// bridge does not do). Pure: no I/O, no cache lookup.
pub fn scope_key(message: &NormalizedMessage) -> String {
    match message.thread_id.as_deref().filter(|id| !id.is_empty()) {
        Some(thread_id) => format!("{}:{thread_id}", message.chat_id),
        None => message.chat_id.clone(),
    }
}

/// Whether a run scope belongs to `chat_id` (the chat itself or a topic in it).
///
/// Card callbacks carry only the chat id, while a topic run's stop button is
/// signed with the full `${chatId}:${threadId}` scope, so the click check has
/// to accept both shapes without letting a different chat through.
fn scope_belongs_to_chat(scope: &str, chat_id: &str) -> bool {
    scope == chat_id
        || scope
            .strip_prefix(chat_id)
            .is_some_and(|rest| rest.starts_with(':'))
}

pub struct Bridge {
    /// Outbound message/card transport. Production wraps the `lark-channel`
    /// [`Channel`]; tests inject a fake so the run flow stays offline.
    pub transport: Arc<dyn BridgeTransport>,
    /// Authenticated REST client for comments, COT, meetings and owner lookup.
    rest: RestClient,
    /// Working-reaction calls. Production reuses [`Bridge::rest`]; tests inject
    /// a no-op so a run never touches the network.
    reaction_transport: Arc<dyn ReactionTransport>,
    pub profile: ProfileConfig,
    pub agent_binary: PathBuf,
    pub bot_open_id: Option<String>,
    pub bot_name: Option<String>,
    paths: AppPaths,
    tokens: Arc<CallbackTokens>,
    /// ACP permission/elicitation approval broker (cards, timeout, cleanup).
    acp_interactions: Arc<AcpInteractions>,
    /// Verifier for agent-rendered (lark-cli signed) card callbacks. `None`
    /// when no callback key is configured: those clicks are then rejected.
    callback_auth: Option<CallbackAuth>,
    /// Live profile used by the run flow. `/config set` persists to
    /// `config.json` and swaps this snapshot, so preference changes apply
    /// without a restart. The public `profile` field stays the startup
    /// snapshot for modules that only need the agent identity/kind.
    live_profile: StdMutex<ProfileConfig>,
    /// Global cap on concurrent bridge runs (port of `ProcessPool`). Sized
    /// from the live profile and resized by `/config set maxConcurrentRuns`.
    run_limit: Arc<RunLimiter>,
    /// Cached application-owner lookup used by the admin command gate.
    owner: OwnerGate,
    /// Sessions are keyed by scope — the chat id, `chatId:threadId` for topic
    /// messages, or `doc:`/`comment:` scopes for comment runs. See
    /// [`scope_key`] and [`crate::comments`].
    pub(crate) sessions: Mutex<SessionStore>,
    workspaces: Mutex<WorkspaceStore>,
    /// Saved project aliases (projects.json). Shared with the run flow and
    /// command handlers so effective settings resolve the same project table.
    projects: Mutex<ProjectStore>,
    /// Per-scope session settings (scope-settings.json): project/cwd,
    /// agent, model and effort overrides.
    scope_settings: Mutex<ScopeSettingsStore>,
    /// Agent adapters and binary overrides for this bridge. All run flows
    /// (IM, comments, meetings) start agents through this registry.
    agent_registry: Arc<AgentRegistry>,
    /// Creates Feishu group chats for `/new` sessions. Injectable for tests.
    chat_provisioner: Arc<dyn larkline_lark::chat_provisioner::ChatProvisioner>,
    /// In-memory `/new` wizard state keyed by request id.
    new_session_wizards: Arc<crate::new_session::NewSessionBroker>,
    /// Inbound attachment downloader + bounded on-disk cache
    /// (`<profile>/media/`). Downloads are best-effort and never fail a run.
    media: MediaCache,
    /// Live run per scope. A run keeps its scope's pending queue blocked.
    active: StdMutex<HashMap<String, ActiveRun>>,
    /// Debounced per-scope message queue (pure structure; no timers inside).
    pending: StdMutex<PendingQueue<NormalizedMessage>>,
    /// Wakes the queue driver when a batch is armed, cancelled or unblocked.
    pending_wakeup: Notify,
    /// Whether the queue driver task has been spawned (lazily, on first push).
    pending_driver_started: AtomicBool,
    /// Id for the next run; guards [`Bridge::finish_run`] against a late guard
    /// from an aborted run clearing its successor's block.
    next_run_id: AtomicU64,
    /// Per-scope session generation. `/clear`, `/cd`, `/session project|agent`
    /// and other session resets bump it, and a finishing run only persists its
    /// session when the generation it started with is still current. This stops
    /// a slow run from resurrecting the context a command just cleared.
    run_generations: StdMutex<HashMap<String, u64>>,
    /// In-meeting agent runtime; `Some` only while `extra.meeting.enabled` is
    /// on and [`Bridge::start_meeting`] ran inside a Tokio runtime.
    meeting: StdMutex<Option<MeetingRuntime>>,
    /// Transport for COT process messages (`im/v1/message_cot`). The default
    /// wraps the channel's REST client; tests inject a fake so no COT call
    /// ever reaches the network.
    cot_transport: Arc<dyn CotTransport>,
    /// Wall-clock length of one configured idle-timeout minute.
    ///
    /// Production always uses [`Duration::from_secs(60)`]; the run-flow
    /// integration tests set a short unit so the watchdog can be exercised
    /// deterministically without waiting a real minute.
    idle_timeout_unit: Duration,
    /// How long one progress card stays updatable before it is rolled over
    /// (or paused). Production uses [`CARD_SAFE_AGE`]; run-flow tests shorten
    /// it to exercise the rollover without waiting 8.5 minutes.
    card_safe_age: Duration,
    /// Durable copy of the pending queue. Written through on every queue
    /// mutation so a process restart (or a crash followed by the service
    /// manager's restart) does not silently lose queued messages.
    pending_store: PendingStore,
    /// Messages restored from `pending.json` at startup, for diagnostics.
    restored_pending: AtomicUsize,
    /// How long one permission prompt waits for a user decision.
    approval_timeout: Duration,
}

/// Admin checker for ACP permission callbacks backed by the bridge's live
/// admin gate (configured admins / legacy allowed users / runtime owner).
struct BridgeAcpAdminChecker {
    bridge: std::sync::Weak<Bridge>,
}

#[async_trait]
impl AcpAdminChecker for BridgeAcpAdminChecker {
    async fn is_admin(&self, sender_id: &str) -> bool {
        match self.bridge.upgrade() {
            Some(bridge) => bridge.can_run_admin_command(sender_id).await,
            None => false,
        }
    }
}

/// The running VC-bot manager and the handle that stops its poll task.
struct MeetingRuntime {
    manager: Arc<MeetingManager>,
    handle: MeetingHandle,
}

/// One live agent run, keyed by its run scope.
///
/// IM batch runs (`start_due_batch`), comment runs (`comment:<hash>`) and
/// meeting runs (`meeting:<id>`) all live in [`Bridge::active`], so `/stop`
/// and the card stop button can abort any of them by scope. The handle is an
/// [`AbortHandle`] rather than a [`JoinHandle`] so a caller that already owns
/// the task handle (the meeting manager) can hand over abort rights without
/// giving up its own handle.
struct ActiveRun {
    id: u64,
    abort: AbortHandle,
    /// Cooperative stop signal for runs driven by [`Bridge::run_batch`].
    ///
    /// `None` for tracked runs (comment / meeting) that own their own loop and
    /// cancellation semantics; those keep the historic immediate abort.
    interrupt: Option<Arc<RunInterrupt>>,
    /// Pending card interactions (permission prompts and user questions) for
    /// an IM run. `None` for comment/meeting runs, which have no card flow.
    interactions: Option<Arc<InteractionBroker>>,
}

/// One choice on a permission card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PermissionChoice {
    Allow,
    AllowSession,
    Deny,
}

/// A click delivered to the run task.
#[derive(Debug, Clone, PartialEq, Eq)]
enum InteractionDecision {
    Approval {
        request_id: String,
        choice: PermissionChoice,
        by: String,
    },
    Answer {
        request_id: String,
        question_index: usize,
        option_index: usize,
        submit: bool,
        texts: Vec<String>,
        by: String,
    },
}

/// The bridge side of one IM run's interaction queue.
///
/// The run loop owns the receiver; this broker is registered in
/// [`Bridge::active`] so [`Bridge::handle_card_action`] can deliver a click
/// without knowing the run task. Only one card interaction is active at a
/// time; the enum keeps permission and question clicks on one channel.
struct InteractionBroker {
    run_id: u64,
    operator: String,
    tx: tokio::sync::mpsc::UnboundedSender<InteractionDecision>,
}

/// A permission request the run loop is waiting on.
struct PendingApproval {
    request_id: String,
    tool_name: String,
    input: Value,
    description: Option<String>,
    /// Claude `permission_suggestions`; enables the session button.
    suggestions: Vec<Value>,
}

/// A user-question request the run loop is waiting on.
struct PendingQuestion {
    request_id: String,
    questions: Vec<larkline_agent::UserQuestion>,
    raw_input: Value,
    /// Selected option indices per question.
    selected: Vec<Vec<usize>>,
    /// Single-select questions already answered.
    locked: Vec<bool>,
    /// Free-text answers for form questions, in question order.
    text_answers: Vec<String>,
    card_message_id: Option<String>,
}

/// Result of waiting for one approval decision.
enum ApprovalWait {
    Answered {
        choice: PermissionChoice,
        by: String,
    },
    TimedOut,
    Interrupted,
}

/// Result of waiting for one question card.
enum QuestionOutcome {
    Answered,
    TimedOut,
    Interrupted,
}

/// Per-run cooperative stop signal.
///
/// `/stop` and the card stop button flip the flag and wake the run loop, so
/// the run can kill its agent child, keep the partial answer and run
/// [`Bridge::finalize`] (terminal card / partial text). The abort handle stays
/// as a watchdog for a finalize that does not make progress.
#[derive(Debug, Default)]
struct RunInterrupt {
    requested: AtomicBool,
    notify: Notify,
}

impl RunInterrupt {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn request(&self) {
        self.requested.store(true, Ordering::SeqCst);
        // `notify_one` stores a permit when the run loop has not registered a
        // waiter yet, so a stop that races the wait preamble can never be lost
        // (`notify_waiters` would only wake already-registered waiters).
        self.notify.notify_one();
    }

    fn is_requested(&self) -> bool {
        self.requested.load(Ordering::SeqCst)
    }

    /// Resolve once an interrupt was requested (including before this call).
    async fn wait(&self) {
        let notified = self.notify.notified();
        if self.is_requested() {
            return;
        }
        notified.await;
    }
}

/// How the progress message is rendered for a reply mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CardFormat {
    /// Full interactive card: answer, tool panel, footer and stop button.
    Rich,
    /// Lightweight streaming markdown card: one markdown element, no controls.
    Markdown,
}

#[derive(Debug, Clone, Copy)]
struct CardStyle {
    format: CardFormat,
    agent: AgentKind,
}

impl CardFormat {
    fn for_reply_mode(mode: MessageReplyMode) -> Option<Self> {
        match mode {
            MessageReplyMode::Card => Some(Self::Rich),
            MessageReplyMode::Markdown => Some(Self::Markdown),
            MessageReplyMode::Text => None,
        }
    }
}

/// One tick of the agent run loop.
#[derive(Debug)]
enum LoopTick {
    /// A batch of translated agent events.
    Events(Vec<AgentEvent>),
    /// The agent closed stdout.
    Eof,
    /// The user asked to stop the run.
    Interrupted,
    /// The 8.5-minute progress-card safe age elapsed.
    PauseElapsed,
    /// The idle watchdog expired (no agent activity for the configured
    /// timeout and no tool call in flight).
    IdleTimeout,
    /// [`RUN_TIMEOUT`] elapsed; only armed when the idle watchdog is disabled.
    TimedOut,
}

/// The agent event source the run loop drains.
///
/// [`AgentProcess`] is the production implementation; tests use a fake source
/// to exercise the cooperative interrupt and pause decisions without an agent
/// binary or a network.
#[async_trait]
trait EventSource: Send {
    async fn next_events(&mut self) -> Option<Vec<AgentEvent>>;
}

#[async_trait]
impl EventSource for AgentProcess {
    async fn next_events(&mut self) -> Option<Vec<AgentEvent>> {
        AgentProcess::next_events(self).await
    }
}

/// Wait for the next event while honouring the interrupt, the run deadline,
/// the progress-card pause deadline and the idle watchdog.
///
/// `pending` is the pinned `next_events()` future, created by the caller and
/// kept across timer ticks. It must not be recreated when a timer wins:
/// dropping a partially-read line would lose part of a JSON event at the
/// 8.5-minute boundary (or on an idle re-arm).
///
/// `deadline` is `None` while the idle watchdog is enabled (the watchdog
/// replaces the wall clock, like TS; see [`RUN_TIMEOUT`]). `pause_deadline` is
/// `None` once the pause frame was written, so a paused run never writes a
/// second frame. `idle_deadline` is `None` while a tool call is in flight or
/// the watchdog is disabled. `biased` makes a pending stop win over a stream
/// event that arrived in the same poll.
async fn next_tick(
    pending: &mut Pin<Box<dyn Future<Output = Option<Vec<AgentEvent>>> + Send + '_>>,
    interrupt: &RunInterrupt,
    deadline: Option<tokio::time::Instant>,
    pause_deadline: Option<tokio::time::Instant>,
    idle_deadline: Option<tokio::time::Instant>,
) -> LoopTick {
    if interrupt.is_requested() {
        return LoopTick::Interrupted;
    }
    let events = async {
        match deadline {
            Some(deadline) => match tokio::time::timeout_at(deadline, &mut *pending).await {
                Err(_) => LoopTick::TimedOut,
                Ok(None) => LoopTick::Eof,
                Ok(Some(events)) => LoopTick::Events(events),
            },
            None => match (&mut *pending).await {
                None => LoopTick::Eof,
                Some(events) => LoopTick::Events(events),
            },
        }
    };
    tokio::select! {
        biased;
        _ = interrupt.wait() => LoopTick::Interrupted,
        _ = wait_until_optional(idle_deadline) => LoopTick::IdleTimeout,
        _ = wait_until_optional(pause_deadline) => LoopTick::PauseElapsed,
        tick = events => tick,
    }
}

/// Resolve at `deadline`, or never when the timer is not armed.
///
/// `tokio::select!` has no optional branches; a pending future models an
/// unarmed timer without a second select variant for every combination.
async fn wait_until_optional(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// Resolve this run's idle watchdog, in minutes.
///
/// Port of the resolution in `src/bot/channel.ts` (the `scopeOverride` block):
/// the per-scope `/timeout` override wins over
/// `preferences.runIdleTimeoutMinutes`. `0` disables the watchdog for either
/// source; the preference is clamped to 1-120 exactly like
/// `getRunIdleTimeoutMs`. A hand-edited sessions file can carry an override
/// above 120; TS does not clamp that value either, so it is kept as written
/// and the deadline computation saturates instead of panicking.
fn resolve_idle_timeout_minutes(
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
fn idle_timeout_duration(minutes: Option<u64>, unit: Duration) -> Option<Duration> {
    minutes.map(|minutes| unit.saturating_mul(u32::try_from(minutes).unwrap_or(u32::MAX)))
}

/// The wall-clock deadline for a run.
///
/// TS has no wall clock, so the 30-minute cap is armed only when the idle
/// watchdog is disabled; otherwise the idle deadline governs the run.
fn wall_clock_deadline(
    idle_minutes: Option<u64>,
    now: tokio::time::Instant,
) -> Option<tokio::time::Instant> {
    idle_minutes.is_none().then(|| now + RUN_TIMEOUT)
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
struct IdleWatchdog {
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
    fn new(minutes: Option<u64>, unit: Duration, now: tokio::time::Instant) -> Self {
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
    fn minutes(&self) -> Option<u64> {
        self.minutes
    }

    /// The next expiry instant, or `None` while paused/disabled.
    fn deadline(&self) -> Option<tokio::time::Instant> {
        self.deadline
    }

    /// Fold one agent event into the in-flight tool set, then re-arm.
    ///
    /// This is the exact TS order: the tool set is updated *before* the timer
    /// is re-armed, so a `tool_use` pauses the watchdog immediately and a
    /// `tool_result` that drains the set re-arms it.
    fn observe(&mut self, event: &AgentEvent, now: tokio::time::Instant) {
        match event {
            AgentEvent::ToolUse { id, .. } => {
                self.in_flight_tools.insert(id.clone());
            }
            AgentEvent::ToolResult { id, .. } => {
                self.in_flight_tools.remove(id);
            }
            AgentEvent::InteractionPending { request_id } => {
                self.pending_interactions.insert(request_id.clone());
            }
            AgentEvent::InteractionResolved { request_id } => {
                self.pending_interactions.remove(request_id);
            }
            _ => {}
        }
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

/// A batch that owns a global run slot and may be spawned.
///
/// Held under the pending lock between `take_due` and registration in
/// `active`, so `/stop` can never observe a half-started run.
struct ClaimedBatch {
    scope: String,
    batch: Vec<NormalizedMessage>,
    permit: RunPermit,
}

/// Result of asking the pending queue for the next runnable batch.
enum BatchClaim {
    /// A due batch (and a slot) is ready.
    Claimed(ClaimedBatch),
    /// Nothing has finished its quiet window yet.
    NoDueBatch,
    /// A batch is due, but every global run slot is in use. The batch stays
    /// queued and the driver waits for a slot release.
    AtCapacity,
}

/// Result of [`Bridge::start_due_batch`], consumed by the queue driver.
enum BatchStart {
    Started,
    NoDueBatch,
    AtCapacity,
}

/// Clears the queue block when a run ends, including an abort (`/stop`) that
/// never reaches the end of the spawned future. Also owns the global run slot:
/// the permit is dropped *before* `finish_run` so a waking driver sees the
/// freed capacity (declaration order alone would make that fragile).
struct RunGuard {
    bridge: Arc<Bridge>,
    scope: String,
    id: u64,
    permit: Option<RunPermit>,
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        drop(self.permit.take());
        self.bridge.finish_run(&self.scope, self.id);
    }
}

/// Cancels pending ACP permission cards if a run task is aborted before its
/// normal end-of-run cleanup runs.
struct AcpRunCancelGuard {
    broker: Arc<AcpInteractions>,
    ctx: AcpRunContext,
    armed: bool,
}

impl AcpRunCancelGuard {
    fn new(broker: Arc<AcpInteractions>, ctx: AcpRunContext) -> Self {
        Self {
            broker,
            ctx,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for AcpRunCancelGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let broker = Arc::clone(&self.broker);
        let ctx = self.ctx.clone();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                broker.cancel_run(&ctx).await;
            });
        }
    }
}

/// Removes a non-IM (comment / meeting) run from [`Bridge::active`].
///
/// Mirrors [`RunGuard`] for runs that acquire their global slot inside the
/// future: the future's drop releases the permit, then this guard removes the
/// active entry. Dropped on normal completion and on task abort (`/stop`).
struct TrackedRunGuard {
    bridge: Arc<Bridge>,
    scope: String,
    id: u64,
}

impl Drop for TrackedRunGuard {
    fn drop(&mut self) {
        self.bridge.finish_run(&self.scope, self.id);
    }
}

mod events;
mod executor;
mod handlers;
mod lifecycle;

/// [`MeetingHost`] adapter that borrows the bridge weakly.
///
/// The manager lives inside the bridge, so a strong `Arc<Bridge>` here would
/// be a reference cycle (bridge -> manager -> bridge). The CLI stops the
/// manager explicitly; the weak handle also keeps the cycle from leaking when
/// a bridge is dropped first.
pub(crate) struct BridgeMeetingHost {
    pub(crate) bridge: std::sync::Weak<Bridge>,
}

#[async_trait]
impl MeetingHost for BridgeMeetingHost {
    async fn headless_settings(&self, scope: &str) -> EffectiveSessionSettings {
        match self.bridge.upgrade() {
            Some(bridge) => bridge.resolve_headless_settings(scope).await,
            None => EffectiveSessionSettings {
                project_name: None,
                cwd: std::env::temp_dir(),
                agent: AgentKind::Claude,
                model: None,
                effort: None,
                headless: true,
                notices: Vec::new(),
            },
        }
    }

    async fn start_headless_run(&self, request: AgentRunRequest) -> anyhow::Result<AgentProcess> {
        match self.bridge.upgrade() {
            Some(bridge) => bridge.agent_registry.start_run(request).await,
            None => Err(anyhow::anyhow!("bridge is no longer available")),
        }
    }

    async fn resume_session(&self, scope: &str, agent: AgentKind, cwd: &str) -> Option<String> {
        let bridge = self.bridge.upgrade()?;
        bridge
            .sessions
            .lock()
            .await
            .resume_for_agent(scope, agent, cwd)
            .map(str::to_string)
    }

    async fn save_session(&self, scope: &str, agent: AgentKind, session_key: &str, cwd: &str) {
        let Some(bridge) = self.bridge.upgrade() else {
            return;
        };
        if let Err(err) = bridge
            .sessions
            .lock()
            .await
            .set_agent(scope, agent, session_key, cwd)
        {
            tracing::warn!(error = %err, "cannot persist meeting session");
        }
    }

    fn spawn_tracked_run(
        &self,
        scope: &str,
        future: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>,
    ) -> JoinHandle<()> {
        match self.bridge.upgrade() {
            Some(bridge) => bridge.spawn_tracked(scope, future),
            None => tokio::spawn(future),
        }
    }

    async fn send_im_text_reply(
        &self,
        to: &str,
        target: crate::meeting::ImReplyTarget<'_>,
        text: &str,
    ) {
        let Some(bridge) = self.bridge.upgrade() else {
            return;
        };
        // The thread path only applies to chat ids; `ou_*` is a DM and has no
        // thread to reply into.
        if let (Some(scope), true) = (target.scope, to.starts_with("oc_")) {
            match reply::send_text(
                &*bridge.transport,
                scope,
                to,
                target.parent_message_id,
                text,
            )
            .await
            {
                Ok(_) => tracing::info!(
                    to = %to,
                    chars = text.chars().count(),
                    "meeting reply sent over IM"
                ),
                Err(err) => tracing::warn!(
                    to = %to,
                    error = %err,
                    "cannot send meeting reply over IM"
                ),
            }
            return;
        }
        self.send_im_text(to, text).await;
    }

    async fn send_im_text(&self, to: &str, text: &str) {
        let Some(bridge) = self.bridge.upgrade() else {
            return;
        };
        // `ou_*` is an open id (a direct message), anything else is a chat id —
        // the TypeScript `channel.send` accepts both in one call.
        let recipient = if to.starts_with("ou_") {
            Recipient::User(to.to_string())
        } else {
            Recipient::Chat(to.to_string())
        };
        let result = match recipient {
            Recipient::User(open_id) => {
                bridge
                    .transport
                    .send_dm_text(&open_id, text.to_string())
                    .await
            }
            Recipient::Chat(chat_id) => {
                bridge.transport.send_text(&chat_id, text.to_string()).await
            }
        };
        match result {
            Ok(_) => tracing::info!(
                to = %to,
                chars = text.chars().count(),
                "meeting message sent over IM"
            ),
            Err(err) => tracing::warn!(
                to = %to,
                error = %err,
                "cannot send meeting message over IM"
            ),
        }
    }
}

/// True for `/meeting` and `/meeting <sub…>` — the command whose `ask`/`notes`
/// subcommands await an agent run.
fn is_meeting_command(text: &str) -> bool {
    text.split_whitespace().next() == Some("/meeting")
}

/// Join a batch's text into the `<user_input>` body.
/// Mirrors the TS `buildPrompt`: single-message batches stay verbatim; merged
/// batches prefix each non-empty segment with `[sender]:` so the agent can tell
/// who said what, and segments are separated by a blank line. A batch whose
/// messages carry only attachments gets the TS "请看下面的附件。" fallback.
fn batch_user_input(batch: &[NormalizedMessage], has_attachments: bool) -> String {
    let annotate = batch.len() > 1;
    let texts: Vec<String> = batch
        .iter()
        .filter_map(|message| {
            let text = message.text.trim();
            if text.is_empty() {
                return None;
            }
            Some(if annotate {
                format!("{} {text}", sender_annotation(message))
            } else {
                text.to_string()
            })
        })
        .collect();

    if !texts.is_empty() {
        texts.join("\n\n")
    } else if has_attachments {
        "请看下面的附件。".to_string()
    } else {
        // Also the TS fallback; the bridge drops empty-text messages at intake,
        // so this mainly keeps the helper total.
        "（对方发来一条没有正文的消息——通常是只 @ 了你的唤醒（ping）。请简短回应。）".to_string()
    }
}

/// Image paths forwarded to Codex via `--image`.
///
/// TS (`run-flow.ts`) filters the policy attachments to accepted images and
/// passes them only to Codex; Claude receives the paths in the prompt text
/// instead. Skipped/rejected images never reach argv.
fn accepted_image_paths(attachments: &[NormalizedAttachment]) -> Vec<String> {
    attachments
        .iter()
        .filter(|attachment| {
            attachment.kind == AttachmentKind::Image
                && attachment.decision == AttachmentDecision::Accepted
        })
        .map(|attachment| attachment.path.to_string_lossy().into_owned())
        .collect()
}

/// `[name (type)]:` prefix used when a batch merges several senders.
///
/// The Rust `NormalizedMessage` has no `senderName`, so the sender open id is
/// the stable label.
fn sender_annotation(message: &NormalizedMessage) -> String {
    let name = message.sender_id.as_str();
    match message.sender.sender_type {
        MessageSenderType::User => format!("[{name} (user)]:"),
        MessageSenderType::Bot => format!("[{name} (bot)]:"),
        MessageSenderType::Unknown => format!("[{name}]:"),
    }
}

/// Merge mentions from every message in the batch, deduplicating like the TS
/// `mergeMentions` (by `open_id`, else by `name:key`).
fn merge_mentions(batch: &[NormalizedMessage]) -> Vec<PromptMention> {
    let mut seen = HashSet::new();
    let mut mentions = Vec::new();
    for message in batch {
        for mention in &message.mentions {
            let key = if mention.open_id.is_empty() {
                format!(
                    "{}:{}",
                    mention.name.as_deref().unwrap_or_default(),
                    mention.key
                )
            } else {
                mention.open_id.clone()
            };
            if !seen.insert(key) {
                continue;
            }
            mentions.push(PromptMention {
                open_id: Some(mention.open_id.clone()).filter(|id| !id.is_empty()),
                name: mention.name.clone(),
                is_bot: Some(mention.mentioned_type == MessageSenderType::Bot),
            });
        }
    }
    mentions
}

/// Lifecycle of the "working" reaction on the triggering message.
///
/// The add request is asynchronous and the run can end before it completes —
/// notably `/stop`, which aborts the run task and skips every remaining
/// `await`. This state machine decides who deletes the reaction: the run's
/// cleanup normally, or the add task itself when it observes that the run is
/// already over.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) enum ReactionState {
    /// No reaction was requested yet.
    #[default]
    Idle,
    /// The add request is in flight; no reaction id is known yet.
    Adding,
    /// The reaction exists and must be deleted on cleanup.
    Active(String),
    /// The run ended while the add was in flight; the add task deletes it.
    Abandoned,
    /// Cleanup finished (or is owned by the add task).
    Done,
}

impl ReactionState {
    pub(crate) fn begin_add(&mut self) {
        *self = Self::Adding;
    }

    /// Record the id returned by the add call.
    ///
    /// Returns `true` when the run already ended while the request was in
    /// flight, so the caller must delete the reaction itself.
    pub(crate) fn added(&mut self, reaction_id: &str) -> bool {
        match self {
            Self::Adding => {
                *self = Self::Active(reaction_id.to_string());
                false
            }
            // Abandoned, or an unexpected state: never leave a live reaction
            // behind, so let the caller delete it right away.
            _ => {
                *self = Self::Done;
                true
            }
        }
    }

    pub(crate) fn add_failed(&mut self) {
        *self = Self::Done;
    }

    /// End the run and return the reaction id to delete now, if known.
    ///
    /// When the add is still in flight the state becomes [`Abandoned`] and
    /// the add task is responsible for the deletion once it lands.
    ///
    /// [`Abandoned`]: ReactionState::Abandoned
    pub(crate) fn finish(&mut self) -> Option<String> {
        match std::mem::replace(self, Self::Done) {
            Self::Active(reaction_id) => Some(reaction_id),
            Self::Adding => {
                *self = Self::Abandoned;
                None
            }
            Self::Abandoned | Self::Idle | Self::Done => None,
        }
    }
}

/// Owns the "Typing" reaction for one run.
///
/// [`WorkingReaction::start`] launches the add without delaying the run; the
/// id is remembered in shared state. Dropping the guard ends the decoration,
/// so every exit path of [`Bridge::run_batch`] — success, error, timeout and
/// task abort — is covered. `Drop` cannot await, so the delete is detached:
/// it is best-effort, and a process exit before it runs can leave the
/// reaction behind.
struct WorkingReaction {
    reactions: Arc<dyn ReactionTransport>,
    message_id: String,
    state: Arc<StdMutex<ReactionState>>,
}

impl WorkingReaction {
    fn start(reactions: Arc<dyn ReactionTransport>, message_id: String) -> Self {
        let guard = Self {
            reactions,
            message_id,
            state: Arc::new(StdMutex::new(ReactionState::default())),
        };
        lock_state(&guard.state).begin_add();

        let reactions = Arc::clone(&guard.reactions);
        let message_id = guard.message_id.clone();
        let state = Arc::clone(&guard.state);
        tokio::spawn(async move {
            match reactions.add(&message_id, TYPING).await {
                Ok(reaction_id) => {
                    tracing::debug!(
                        message_id = %message_id,
                        reaction_id = %reaction_id,
                        "added working reaction"
                    );
                    let remove_now = lock_state(&state).added(&reaction_id);
                    if remove_now {
                        // The run ended before the add landed; clean up here.
                        if let Err(err) = reactions.remove(&message_id, &reaction_id).await {
                            tracing::warn!(
                                error = %err,
                                message_id = %message_id,
                                "cannot remove working reaction"
                            );
                        }
                    }
                }
                Err(err) => {
                    lock_state(&state).add_failed();
                    tracing::warn!(
                        error = %err,
                        message_id = %message_id,
                        "cannot add working reaction"
                    );
                }
            }
        });
        guard
    }
}

impl Drop for WorkingReaction {
    fn drop(&mut self) {
        let Some(reaction_id) = lock_state(&self.state).finish() else {
            return;
        };
        let reactions = Arc::clone(&self.reactions);
        let message_id = self.message_id.clone();
        let removal = async move {
            if let Err(err) = reactions.remove(&message_id, &reaction_id).await {
                tracing::warn!(
                    error = %err,
                    message_id = %message_id,
                    "cannot remove working reaction"
                );
            }
        };
        // `/stop` aborts the run task, so this detached task is the only
        // cleanup path available there.
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn(removal);
            }
            Err(_) => {
                tracing::warn!(
                    message_id = %self.message_id,
                    "no tokio runtime to remove working reaction"
                );
            }
        }
    }
}

/// Lock the reaction state, recovering the guard if a panic poisoned it.
fn lock_state(state: &StdMutex<ReactionState>) -> std::sync::MutexGuard<'_, ReactionState> {
    state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Lock a queue/map, recovering the guard if a panic poisoned it.
fn lock<T>(mutex: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Build the rich card for the current view.
///
/// Thin adapter around [`render::render_card`]: it maps the profile preferences
/// and the bridge's signed stop token onto [`CardRenderOptions`] and appends the
/// bridge-only metadata note (agent · status · elapsed/tokens). The 30KB
/// degradation policy and every panel/collapse rule live in the renderer; the
/// final/paused frames keep `streaming_mode: false`, and the live CardKit path
/// re-enables streaming with `enable_streaming`.
fn build_card(
    profile: &ProfileConfig,
    view: &RunView,
    status: &str,
    started: Instant,
    stop: Option<(&str, &str)>,
) -> lark_channel::Card {
    let options = CardRenderOptions {
        reasoning: card_reasoning(profile),
        tool_panels: profile.show_tool_calls(),
        metadata_note: Some(format!(
            "{} · {} · {}",
            profile.agent_kind.display_name(),
            status,
            view.footer(started.elapsed())
        )),
        stop_value: stop.map(|(scope, token)| {
            json!({
                "__bridge_cb": true,
                "action": "stop",
                "scope": scope,
                "token": token
            })
        }),
        // Stable id so CardKit can also stream just the answer element later;
        // the run flow currently uses whole-card updates.
        answer_element_id: Some(STREAMING_ELEMENT_ID.to_string()),
        ..CardRenderOptions::default()
    };
    let value = render_card(view, &options);
    lark_channel::Card::from_value(value).expect("run card is valid")
}

/// Lightweight markdown progress card (`MessageReplyMode::Markdown`).
///
/// A single markdown element rendered by [`render_text`]: no tool panel, no
/// footer element and no stop button. `paused` renders the one-time 8.5-minute
/// pause frame (footer removed, pause note appended) and finalizes streaming.
fn build_markdown_card(
    profile: &ProfileConfig,
    view: &RunView,
    paused: bool,
) -> lark_channel::Card {
    let options = markdown_render_options(profile);
    let mut body = if paused {
        render_text_without_footer(view, options)
    } else {
        render_text(view, options)
    };
    if let Some(note) = view
        .continuation_note
        .as_deref()
        .filter(|note| !note.trim().is_empty())
    {
        body = if body.trim().is_empty() {
            note.to_string()
        } else {
            format!("{note}\n\n{body}")
        };
    }
    if let Some(tool) = view
        .pending_approval
        .as_deref()
        .filter(|tool| !tool.trim().is_empty())
    {
        body = if body.trim().is_empty() {
            format!("⏳ 等待授权：{tool}")
        } else {
            format!("⏳ 等待授权：{tool}\n\n{body}")
        };
    }
    if let Some(notice) = view
        .notice
        .as_deref()
        .filter(|notice| !notice.trim().is_empty())
    {
        body = if body.trim().is_empty() {
            format!("⚠️ {notice}")
        } else {
            format!("⚠️ {notice}\n\n{body}")
        };
    }
    if paused {
        body = append_pause_note(body);
    }
    if body.trim().is_empty() {
        body = "（没有输出）".to_string();
    }
    let summary = if paused {
        "仍在运行".to_string()
    } else {
        card_summary(view).to_string()
    };
    markdown_card_from_body(body, &summary)
}

/// Final frame of a markdown progress card that is handing over to the next
/// card: the running footer is dropped and a short pointer is appended.
fn rollover_markdown_card(profile: &ProfileConfig, view: &RunView) -> lark_channel::Card {
    let options = markdown_render_options(profile);
    let body = render_text_without_footer(view, options);
    let body = if body.trim().is_empty() {
        STREAM_ROLLOVER_NOTE.to_string()
    } else {
        format!("{body}\n\n{STREAM_ROLLOVER_NOTE}")
    };
    markdown_card_from_body(body, "仍在运行")
}

fn markdown_card_from_body(body: String, summary: &str) -> lark_channel::Card {
    let body = truncate_chars(&body, MAX_CARD_TEXT_CHARS);
    let value = json!({
        "schema": "2.0",
        "config": {
            "update_multi": true,
            "streaming_mode": false,
            "summary": { "content": summary }
        },
        "body": {
            "elements": [{
                "tag": "markdown",
                "content": body,
                "element_id": STREAMING_ELEMENT_ID,
            }]
        }
    });
    lark_channel::Card::from_value(value).expect("markdown run card is valid")
}

/// The one-time paused frame for the rich card.
fn paused_rich_card(
    profile: &ProfileConfig,
    view: &RunView,
    started: Instant,
) -> lark_channel::Card {
    closed_rich_card(profile, view, started, STREAM_PAUSED_NOTE)
}

/// A final progress frame written just before a new card takes over: footer
/// removed, streaming off, no live button, and a short pointer to the card
/// that continues the run.
fn rollover_rich_card(
    profile: &ProfileConfig,
    view: &RunView,
    started: Instant,
) -> lark_channel::Card {
    closed_rich_card(profile, view, started, STREAM_ROLLOVER_NOTE)
}

fn closed_rich_card(
    profile: &ProfileConfig,
    view: &RunView,
    started: Instant,
    note: &str,
) -> lark_channel::Card {
    // The TS pause frame renders with `footer: null` so a paused card never
    // claims the process is still updating: clone the view without the status
    // phrase instead of teaching `build_card` about paused frames.
    let mut paused_view = view.clone();
    paused_view.footer_status = None;
    paused_view.continuation_note = None;
    let mut value =
        build_card(profile, &paused_view, card_status(view), started, None).into_value();
    if let Some(config) = value["config"].as_object_mut() {
        config.insert("streaming_mode".to_string(), Value::Bool(false));
        config.insert("summary".to_string(), json!({ "content": "仍在运行" }));
    }
    if let Some(elements) = value["body"]["elements"].as_array_mut() {
        // A live stop button would outlive the paused frame; build_card was
        // called without one, but keep the filter explicit like the TS code.
        elements.retain(|element| element["tag"] != "button");
        elements.push(json!({
            "tag": "markdown",
            "content": note,
            "text_size": "notation"
        }));
    }
    lark_channel::Card::from_value(value).expect("paused run card is valid")
}

fn append_pause_note(body: String) -> String {
    if body.trim().is_empty() {
        STREAM_PAUSED_NOTE.to_string()
    } else {
        format!("{body}\n\n{STREAM_PAUSED_NOTE}")
    }
}

/// Whether the rich card renders the reasoning panel.
///
/// Mirrors the TS `showCardReasoning = reasoningDisplay === 'auto' || 'inline'`:
/// the default (`None`, i.e. auto) and `inline` show the panel, `off` and
/// `bubble` (COT stream) do not.
fn card_reasoning(profile: &ProfileConfig) -> bool {
    matches!(
        profile
            .preferences
            .as_ref()
            .and_then(|prefs| prefs.reasoning_display),
        None | Some(ReasoningDisplay::Auto) | Some(ReasoningDisplay::Inline)
    )
}

/// Whether the profile shows inline reasoning outside the card panel.
fn inline_reasoning(profile: &ProfileConfig) -> bool {
    matches!(
        profile
            .preferences
            .as_ref()
            .and_then(|prefs| prefs.reasoning_display),
        Some(ReasoningDisplay::Inline)
    )
}

/// Map the profile's reply preferences onto text-renderer options.
///
/// Text replies are plain-text messages, so markdown markers added by the
/// renderer would show up literally. Reasoning follows the TS text renderer:
/// only `inline` is included; `auto` is card-only, `off` disables it, and
/// `bubble` is streamed through the COT client instead.
fn text_render_options(profile: &ProfileConfig) -> TextRenderOptions {
    TextRenderOptions {
        format: TextFormat::Plain,
        show_tool_calls: profile.show_tool_calls(),
        reasoning: inline_reasoning(profile),
        ..TextRenderOptions::default()
    }
}

/// Markdown options for `MessageReplyMode::Markdown` progress cards.
fn markdown_render_options(profile: &ProfileConfig) -> TextRenderOptions {
    TextRenderOptions {
        format: TextFormat::Markdown,
        show_tool_calls: profile.show_tool_calls(),
        reasoning: inline_reasoning(profile),
        ..TextRenderOptions::default()
    }
}

/// Final body for `MessageReplyMode::Text`.
fn text_final_body(profile: &ProfileConfig, view: &RunView) -> String {
    // TS `renderText` reads `state.idleTimeoutMinutes` itself, so the notice
    // reports the watchdog minutes rather than the options default.
    let options = TextRenderOptions {
        idle_timeout_minutes: view.idle_timeout_minutes.unwrap_or(0),
        ..text_render_options(profile)
    };
    let body = render_text(view, options);
    let body = if let Some(notice) = view
        .notice
        .as_deref()
        .filter(|notice| !notice.trim().is_empty())
    {
        format!("⚠️ {notice}\n\n{body}")
    } else {
        body
    };
    if body.trim().is_empty() {
        "（没有输出）".to_string()
    } else {
        body
    }
}

/// The state a COT run's final reply is rendered from (TS
/// `finalAnswerOnlyState`).
///
/// The COT bubble already streamed the reasoning and every tool call, so the
/// final answer keeps only the text blocks: reasoning is cleared, tool panels
/// are dropped and the running footer is removed (the run is terminal anyway).
fn final_answer_only_view(view: &RunView) -> RunView {
    let mut final_view = view.clone();
    final_view.reasoning.clear();
    final_view.reasoning_active = false;
    final_view.footer_status = None;
    final_view.continuation_note = None;
    final_view.pending_approval = None;
    final_view.tools.clear();
    final_view.tool_calls.clear();
    final_view.tool_errors = 0;
    final_view
        .blocks
        .retain(|block| matches!(block, Block::Text { .. }));
    final_view
}

/// Final body for `MessageReplyMode::Markdown`.
fn markdown_final_body(profile: &ProfileConfig, view: &RunView) -> String {
    let options = TextRenderOptions {
        idle_timeout_minutes: view.idle_timeout_minutes.unwrap_or(0),
        ..markdown_render_options(profile)
    };
    let body = render_text(view, options);
    let body = if let Some(notice) = view
        .notice
        .as_deref()
        .filter(|notice| !notice.trim().is_empty())
    {
        format!("⚠️ {notice}\n\n{body}")
    } else {
        body
    };
    if body.trim().is_empty() {
        "（没有输出）".to_string()
    } else {
        body
    }
}

/// Action string signed into an approval button token.
fn approval_action(decision: &str, request_id: &str, operator: &str, run_id: u64) -> String {
    format!("approval:{decision}:{request_id}:{operator}:{run_id}")
}

/// Action string signed into a question option/submit button.
fn answer_action(
    request_id: &str,
    question_index: usize,
    option_index: usize,
    submit: bool,
    operator: &str,
    run_id: u64,
) -> String {
    format!(
        "answer:{request_id}:{question_index}:{option_index}:{}:{operator}:{run_id}",
        if submit { "submit" } else { "option" }
    )
}

/// Pretty-print the full tool input within Feishu's card budget.
///
/// The card itself has a ~30KB serialized limit; 16KB of raw JSON leaves room
/// for escaping, buttons and notes. Inputs that fit are shown in full; larger
/// ones are cut on a char boundary with an explicit notice.
fn approval_input_json(input: &Value) -> (String, bool) {
    const MAX_BYTES: usize = 12_000;
    let pretty = serde_json::to_string_pretty(input).unwrap_or_else(|_| input.to_string());
    if pretty.len() <= MAX_BYTES {
        return (pretty, false);
    }
    let mut out = String::with_capacity(MAX_BYTES);
    let mut used = 0;
    for ch in pretty.chars() {
        if used + ch.len_utf8() > MAX_BYTES {
            break;
        }
        out.push(ch);
        used += ch.len_utf8();
    }
    out.push_str("\n…（完整参数超过飞书卡片上限，已截断）");
    (out, true)
}

/// One-line preview of the tool input for the approval card.
fn approval_input_preview(tool_name: &str, input: &Value) -> String {
    let Some(object) = input.as_object() else {
        return String::new();
    };
    let pick = |key: &str| object.get(key).and_then(Value::as_str).unwrap_or_default();
    let preview = match tool_name {
        "Bash" => pick("command").to_string(),
        "Read" | "Edit" | "Write" | "NotebookEdit" => pick("file_path").to_string(),
        "apply_patch" => input
            .get("changes")
            .and_then(Value::as_array)
            .map(|changes| {
                changes
                    .iter()
                    .filter_map(|change| change.get("path").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default(),
        "WebFetch" => pick("url").to_string(),
        "WebSearch" => pick("query").to_string(),
        _ => String::new(),
    };
    if preview.trim().is_empty() {
        truncate_chars(&serde_json::to_string(input).unwrap_or_default(), 400)
    } else {
        truncate_chars(&preview, 400)
    }
}

fn truncate_chars(value: &str, max: usize) -> String {
    if value.chars().count() <= max {
        value.to_string()
    } else {
        let mut out: String = value.chars().take(max).collect();
        out.push_str("\n\n…（内容过长已截断）");
        out
    }
}

/// Profile-configured default cwd (`workspaces.default`), shared with the
/// effective-settings resolver in `session_settings`.
pub(crate) use larkline_core::domain::settings::profile_default_workspace;

/// Validate and canonicalize a `/cd` argument.
///
/// Accepts an absolute path or the TS-style `~` / `~/<subpath>` form (expanded
/// with the current user's home). The path must exist and be a directory.
/// Returns the canonical path (symlinks and `..` resolved) on success, or a
/// user-facing message on failure.
pub(crate) fn validate_cd_target(input: &str) -> Result<PathBuf, String> {
    validate_cd_target_with_home(input, home_directory().as_deref())
}

/// The current user's home directory for `~` expansion.
fn home_directory() -> Option<PathBuf> {
    fn non_empty(value: std::ffi::OsString) -> Option<PathBuf> {
        let path = PathBuf::from(value);
        (!path.as_os_str().is_empty()).then_some(path)
    }
    #[cfg(windows)]
    {
        if let Some(profile) = std::env::var_os("USERPROFILE").and_then(non_empty) {
            return Some(profile);
        }
        if let (Some(drive), Some(tail)) =
            (std::env::var_os("HOMEDRIVE"), std::env::var_os("HOMEPATH"))
        {
            return Some(PathBuf::from(drive).join(tail));
        }
        None
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME").and_then(non_empty)
    }
}

/// Expand a leading `~` / `~/…` with an explicitly supplied home directory.
///
/// Pure so the tilde contract is testable without mutating `HOME`; the real
/// `/cd` path calls [`validate_cd_target`], which uses [`home_directory`].
pub(crate) fn expand_tilde_with_home(input: &str, home: Option<&Path>) -> Result<PathBuf, String> {
    let input = input.trim();
    if input == "~" {
        return home
            .map(Path::to_path_buf)
            .ok_or_else(|| "无法定位用户主目录，请使用绝对路径。".to_string());
    }
    if let Some(rest) = input.strip_prefix("~/") {
        let Some(home) = home else {
            return Err("无法定位用户主目录，请使用绝对路径。".to_string());
        };
        return Ok(home.join(rest));
    }
    if input.starts_with('~') {
        return Err(format!(
            "请使用绝对路径，或 `~/xxx` 表示 home 下的子路径：`{input}`"
        ));
    }
    Ok(PathBuf::from(input))
}

/// [`validate_cd_target`] with an explicit home, for tests.
pub(crate) fn validate_cd_target_with_home(
    input: &str,
    home: Option<&Path>,
) -> Result<PathBuf, String> {
    let input = input.trim();
    if input.is_empty() {
        return Err("用法：`/cd <绝对路径>` 或 `/cd ~/子路径`".to_string());
    }
    let expanded = expand_tilde_with_home(input, home)?;
    if !expanded.is_absolute() {
        return Err(format!(
            "请使用绝对路径，或 `~/xxx` 表示 home 下的子路径：`{input}`"
        ));
    }

    let canonical = fs::canonicalize(&expanded)
        .map_err(|_| format!("工作目录不存在或不可访问：`{}`", expanded.display()))?;
    if !canonical.is_dir() {
        return Err(format!("路径不是目录：`{}`", canonical.display()));
    }
    Ok(canonical)
}

/// Effective cwd for a scope: explicit `/cd` override, else the profile
/// default, else `fallback` when the store was loaded without a default.
fn effective_cwd(store: &WorkspaceStore, scope: &str, fallback: &Path) -> PathBuf {
    store
        .workspace_for(scope)
        .map(PathBuf::from)
        .unwrap_or_else(|| fallback.to_path_buf())
}

/// The store's profile default, with the same fallback as [`effective_cwd`].
fn default_cwd(store: &WorkspaceStore, fallback: &Path) -> PathBuf {
    store
        .default_dir()
        .map(PathBuf::from)
        .unwrap_or_else(|| fallback.to_path_buf())
}

fn tenant_label(tenant: TenantBrand) -> &'static str {
    match tenant {
        TenantBrand::Feishu => "feishu",
        TenantBrand::Lark => "lark",
    }
}

fn reply_mode_label(mode: MessageReplyMode) -> &'static str {
    match mode {
        MessageReplyMode::Card => "card",
        MessageReplyMode::Markdown => "markdown",
        MessageReplyMode::Text => "text",
    }
}

/// One preference that `/config set` may persist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreferenceEdit {
    MessageReply(MessageReplyMode),
    ShowToolCalls(bool),
    MaxConcurrentRuns(u32),
}

/// Validate a `/config set <key> <value>` pair.
///
/// Only the writable subset is accepted; everything else returns the usage
/// text or a value-specific error so a typo never silently no-ops.
fn parse_config_set(key: &str, value: &str) -> Result<PreferenceEdit, String> {
    let value = value.trim();
    match key {
        "messageReply" => {
            let mode = match value.to_ascii_lowercase().as_str() {
                "card" => MessageReplyMode::Card,
                "markdown" => MessageReplyMode::Markdown,
                "text" => MessageReplyMode::Text,
                _ => {
                    return Err(format!(
                        "messageReply 只接受 card|markdown|text，收到 `{value}`。\n\n{CONFIG_USAGE}"
                    ));
                }
            };
            Ok(PreferenceEdit::MessageReply(mode))
        }
        "showToolCalls" => match value.to_ascii_lowercase().as_str() {
            "true" => Ok(PreferenceEdit::ShowToolCalls(true)),
            "false" => Ok(PreferenceEdit::ShowToolCalls(false)),
            _ => Err(format!(
                "showToolCalls 只接受 true|false，收到 `{value}`。\n\n{CONFIG_USAGE}"
            )),
        },
        "maxConcurrentRuns" => {
            // Match the TypeScript config card: numbers are floored and
            // clamped to 1..=50. A non-number is a typo, not a clamp target.
            let parsed = value.parse::<f64>().map_err(|_| {
                format!("maxConcurrentRuns 只接受 1-50 的整数，收到 `{value}`。\n\n{CONFIG_USAGE}")
            })?;
            if !parsed.is_finite() || parsed < 1.0 {
                return Err(format!(
                    "maxConcurrentRuns 只接受 1-50 的整数，收到 `{value}`。\n\n{CONFIG_USAGE}"
                ));
            }
            Ok(PreferenceEdit::MaxConcurrentRuns(
                (parsed.floor() as u64).clamp(1, 50) as u32,
            ))
        }
        "" => Err(CONFIG_USAGE.to_string()),
        other => Err(format!("未知配置项 `{other}`。\n\n{CONFIG_USAGE}")),
    }
}

/// Access check for an agent-rendered card click.
///
/// Mirrors the TypeScript dispatcher's `canUseDm`/`canUseGroup` union: the card
/// action event carries no chat mode, so the operator may pass through either
/// the DM allowlist (`allowedUsers`) or the group allowlist (`allowedChats`).
/// Team mode opens usage to everyone. Empty lists fail closed. The runtime app
/// owner is not wired into card-click checks yet ([`larkline_lark::owner`] currently
/// gates admin commands only), so this stays a static-list check.
fn card_click_allowed(profile: &ProfileConfig, chat_id: &str, operator: &str) -> bool {
    if profile.mode == ProfileMode::Team {
        return true;
    }
    let Some(access) = profile.access.as_ref() else {
        return false;
    };
    access.admins.iter().any(|id| id == operator)
        || access.allowed_users.iter().any(|id| id == operator)
        || access.allowed_chats.iter().any(|id| id == chat_id)
}

/// Remove the bridge markers from a signed agent callback and merge CardKit
/// form values, matching the TypeScript `forwardToAgent`.
fn strip_callback_markers(
    value: &serde_json::Map<String, Value>,
    form_value: Option<&Value>,
) -> Value {
    let mut payload: serde_json::Map<String, Value> = value
        .iter()
        .filter(|(key, _)| {
            key.as_str() != BRIDGE_CALLBACK_MARKER && key.as_str() != BRIDGE_TOKEN_FIELD
        })
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    if let Some(form_value) = form_value {
        payload.insert("form_value".to_string(), form_value.clone());
    }
    Value::Object(payload)
}

/// Synthetic user message carrying a verified card click into the run flow.
fn card_click_message(
    action: &CardActionEvent,
    chat_id: &str,
    operator: &str,
    text: String,
) -> NormalizedMessage {
    NormalizedMessage {
        message_id: action
            .card_context
            .as_ref()
            .and_then(|context| context.open_message_id.clone())
            .unwrap_or_default(),
        chat_id: chat_id.to_string(),
        // Card action events carry no chat mode; the run prompt reports
        // "unknown" rather than guessing p2p/group.
        chat_type: MessageChatType::Unknown,
        sender_id: operator.to_string(),
        sender: MessageSenderInfo {
            open_id: operator.to_string(),
            user_id: action.operator.user_id.clone(),
            union_id: action.operator.union_id.clone(),
            sender_type: MessageSenderType::User,
        },
        message_type: "interactive".to_string(),
        text,
        raw_content: String::new(),
        content: None,
        root_id: None,
        parent_id: None,
        thread_id: None,
        mentions: Vec::new(),
        resources: Vec::new(),
        raw: Value::Null,
    }
}

/// Sender id used by commands: the open id when present, else `sender_id`.
pub(crate) fn message_sender_id(message: &NormalizedMessage) -> &str {
    if message.sender.open_id.is_empty() {
        message.sender_id.as_str()
    } else {
        message.sender.open_id.as_str()
    }
}

#[cfg(test)]
mod tests;
