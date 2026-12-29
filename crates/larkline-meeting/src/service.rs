//! In-meeting agent (VC bot) — port of `src/meeting/*` and the `/meeting`
//! command from `src/commands/index.ts`.
//!
//! The bot joins a Feishu video meeting as a real participant (path 2 / TAT),
//! receives the live transcript, in-meeting chat, participant and doc-share
//! activity, and can answer either inside the meeting or over IM. The transcript
//! is **context only**: a run needs an explicit ask (in-meeting chat prefixed
//! with the configured trigger, or `/meeting ask`/`notes` from IM), because
//! acting on an offhand remark would be expensive and unsafe.
//!
//! Agent runs (answers, `/meeting ask|notes`, end-of-meeting summaries) share
//! the bridge's global run limiter with IM and comment runs. A run waits up
//! to a bounded budget for a slot and reports a user-visible timeout instead
//! of spawning the agent over the cap.
//!
//! Every meeting run is registered under `meeting:<meeting_id>` in the
//! bridge's active-run map through [`MeetingHost::spawn_tracked_run`], and in
//! the manager's own `runs` map. `/meeting stop`, the in-meeting stop trigger
//! and an admin `/stop meeting:<meeting_id>` therefore abort the same task;
//! aborting drops the run future, which releases the global permit, kills the
//! agent child (`kill_on_drop`) and removes both map entries through their
//! guards. Meeting runs have no stop button of their own.
//!
//! # Configuration
//!
//! The Rust profile schema is deliberately closed and keeps unknown keys in
//! `profile.extra`, so the whole `meeting` object from the TypeScript schema is
//! read from `profile.extra["meeting"]` (camelCase, same keys as
//! `src/config/profile-schema.ts`). Defaults mirror `MEETING_DEFAULTS`:
//!
//! | key | default | meaning |
//! | --- | --- | --- |
//! | `enabled` | `false` | opt in to the (allowlisted-beta) capability |
//! | `autoJoinOnInvite` | `false` | join when a `meeting_invited` push arrives |
//! | `transcript.keep` | `200` | rolling transcript lines kept as context |
//! | `transcript.stabilizeMs` | `0` | debounce before a sentence is final |
//! | `respondIn` | `"meeting"` | `meeting` \| `im` \| `both` |
//! | `trigger` | `"@bot"` | chat prefix that asks the agent (plus `@<botName>`) |
//! | `pollIntervalMs` | `3000` | base `bots/events` poll interval |
//! | `summaryOnEnd` | `false` | summarize to IM when the meeting ends |
//! | `summaryTarget` | `"origin"` | `origin` (chat that ran `/meeting join`) \| `owner` |
//!
//! Rust-only keys (the TypeScript bridge resolves these from the SDK instead):
//!
//! * `botOpenId` / `botName` — overrides for the bot identity. `lark-channel`
//!   0.6 has no bot-identity accessor and the CLI constructs the bridge with
//!   `None`, so without these the transcript self-echo filter and the
//!   `@<botName>` trigger cannot work.
//! * `summaryOwnerOpenId` — the owner DM target for `summaryTarget: "owner"`.
//!   The runtime app owner resolved for `/meeting` command gating
//!   ([`larkline_lark::owner`]) is not yet handed to the meeting manager, so the
//!   summary target needs this explicit open id; when it is absent, `owner`
//!   falls back to `origin` exactly like the TypeScript
//!   `resolveSummaryTarget` fallback.
//!
//! The manager snapshots this config when it starts (`Bridge::start_meeting`).
//! The bridge `/config set` only covers run preferences, so a meeting-config
//! change takes effect after a restart; the TypeScript bridge re-reads the
//! profile on every use instead.
//!
//! # Event sources
//!
//! * **Poll**: `GET /open-apis/vc/v1/bots/events` on a per-meeting schedule
//!   with exponential backoff (idle rounds 2x, capped at 10s).
//! * **Push**: `vc.bot.meeting_{invited,activity,ended}_v1` frames arrive as
//!   `ChannelEvent::Unknown`; [`parse_meeting_push`] extracts them and the CLI
//!   hands them to `Bridge::handle_meeting_event`. Once push is observed for
//!   a meeting, polling for it stops (as in the TypeScript bridge) — the
//!   `event_id` dedupe covers the overlap window.
//!
//! Everything that decides *what* happens is pure and offline-testable: event
//! unpacking, de-duplication, transcript stabilization, backoff, trigger
//! matching, prompt building, target resolution and command parsing. The
//! network lives behind [`MeetingGateway`] and the bridge integration behind
//! [`MeetingHost`], both faked in the tests below.

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use larkline_contract::ports::agent::HeadlessAgentRequest;
use larkline_core::chat::{RUN_SLOT_TIMEOUT_REPLY_KEY, RUN_SLOT_WAIT, RUN_TIMEOUT, RunLimiter};
use larkline_i18n::Localizer;
use larkline_kernel::config::ProfileConfig;
use larkline_kernel::domain::AgentErrorKind;
use larkline_kernel::domain::ProfileId;
use larkline_kernel::domain::permission::RunPermissions;
use serde_json::Value;
use tokio::sync::{Notify, oneshot, watch};
use tokio::task::JoinHandle;

use crate::ports::{ImReplyTarget, MeetingGateway, MeetingGatewayError, MeetingHost};

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// Page size for `bots/events`.
pub const EVENTS_PAGE_SIZE: u32 = 100;

/// Reply key used for a denied sensitive command (`canRunAdminCommand` in TS).
pub const MEETING_DENIED_KEY: &str = "meeting.denied";
/// Reply key when the capability is switched off for the profile.
pub const MEETING_DISABLED_KEY: &str = "meeting.disabled";
/// Reply key when enabled but the manager is not running.
pub const MEETING_NOT_READY_KEY: &str = "meeting.not_ready";

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

pub use crate::domain::{
    ChatEvent, IngestReport, MeetingActor, MeetingEvent, MeetingEventSource, MeetingSession,
    MeetingSessionConfig, MeetingSessionStatus, ParticipantAction, ParticipantEvent,
    SessionSnapshot, ShareAction, ShareEvent, TranscriptEvent, TranscriptLine, unpack_activity,
};

pub use crate::domain::{
    MAX_POLL_BACKOFF_MS, MEETING_BETA_CHAT_URL, MEETING_REQUIRED_EVENTS, MEETING_REQUIRED_SCOPES,
    MeetingPreflight, MeetingPreflightStatus, MeetingPush, NOTES_QUESTION, PollSchedule,
    ResolvedSummaryTarget, SUMMARY_QUESTION, build_meeting_prompt, classify_preflight,
    format_summary, is_stop_word, match_trigger, meeting_scope_id, parse_meeting_push,
    push_event_type, resolve_summary_target, trigger_prefixes,
};

pub use crate::domain::{
    DEFAULT_POLL_INTERVAL_MS, DEFAULT_TRIGGER, MEETING_CONFIG_KEY, MeetingConfig,
    MeetingTranscriptConfig, RespondIn, SummaryTarget, config_from_profile, meeting_enabled,
};

/// Static-list admin gate for `/meeting`, the TypeScript
/// `canRunAdminCommand` subset *without* the runtime owner.
///
/// The bridge's command handlers call
/// [`larkline_lark::owner::can_run_admin_command`] with the resolved owner, so they
/// also accept the app owner. This helper keeps the pre-owner behaviour for
/// callers/tests that only have a profile: a configured admin always passes;
/// with an empty admin list a sender must be in `access.allowedUsers`
/// (mirroring the personal-mode allowlist). With both lists empty the command
/// fails closed, which is the safe default for a capability that exposes the
/// bot to every participant.
pub fn can_run_meeting_command(profile: &ProfileConfig, sender_id: &str) -> bool {
    larkline_core::chat::owner::can_run_admin_command(profile, None, sender_id)
}

// ---------------------------------------------------------------------------
// Push payloads (`vc.bot.*` long-connection events)
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Error hints (port of `describeMeetingError` + `preflight.ts` classification)
// ---------------------------------------------------------------------------

/// Human-readable hint for the allowlisted-beta failure, else the raw message.
pub fn describe_meeting_error(err: &MeetingGatewayError, locale: Localizer) -> String {
    if err.is_not_in_gray() {
        return larkline_i18n::tr!(
            locale,
            "meeting.error.not_in_gray",
            url = MEETING_BETA_CHAT_URL
        );
    }
    if let Some(code) = err.code {
        let lower = err.message.to_ascii_lowercase();
        if code == 99_991_672 || lower.contains("scope") || lower.contains("permission") {
            let scopes = MEETING_REQUIRED_SCOPES
                .iter()
                .map(|(scope, _)| *scope)
                .collect::<Vec<_>>()
                .join(" / ");
            return larkline_i18n::tr!(
                locale,
                "meeting.error.missing_scopes",
                scopes = scopes,
                error = err.message
            );
        }
    }
    err.to_string()
}

// ---------------------------------------------------------------------------
// Network seam
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Manager
// ---------------------------------------------------------------------------

/// Identity + binary needed to spawn a meeting run.
#[derive(Debug, Clone)]
pub struct AgentSettings {
    /// Profile-resolved access policy applied to every meeting run.
    pub permissions: RunPermissions,
    pub bot_open_id: Option<String>,
    pub bot_name: Option<String>,
}

/// Push-lane health (`/meeting` status). `received` proves the console
/// subscription works; `hooked` only says the long-connection route exists.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MeetingPushHealth {
    pub hooked: bool,
    pub reason: Option<String>,
    pub received: u64,
    pub last_at_ms: Option<i64>,
}

/// Result of `join`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JoinOutcome {
    pub session: SessionSnapshot,
    /// The bot was already in this meeting (no new join call).
    pub already_joined: bool,
}

struct ActiveMeetingRun {
    id: u64,
    handle: JoinHandle<()>,
}

struct MeetingRunGuard {
    manager: Arc<MeetingService>,
    scope: String,
    id: u64,
}

impl Drop for MeetingRunGuard {
    fn drop(&mut self) {
        let mut runs = lock(&self.manager.runs);
        if runs.get(&self.scope).map(|run| run.id) == Some(self.id) {
            runs.remove(&self.scope);
        }
    }
}

enum AnswerDelivery {
    /// Deliver per `respondIn` (in-meeting chat trigger).
    Broadcast,
    /// Return the answer to the caller (`/meeting ask|notes`), deliver nothing.
    Caller(oneshot::Sender<String>),
}

struct AnswerPlan {
    meeting_id: String,
    question: String,
    asked_by: Option<String>,
    used_prefix: Option<String>,
    deliver: AnswerDelivery,
}

/// Deferred busy reply so synchronous callers can localize in the right scope.
struct BusyHint {
    prefix: String,
}

impl BusyHint {
    fn localized(&self, locale: Localizer) -> String {
        larkline_i18n::tr!(locale, "meeting.busy", prefix = self.prefix)
    }
}

/// Owns every live meeting plus the push health and the agent runs.
///
/// Started by `Bridge::start_meeting` as a Tokio task; [`MeetingHandle`] is
/// the shutdown handle. All network calls go through [`MeetingGateway`], so the
/// whole poller can run against a scripted fake in tests.
pub struct MeetingService {
    config: MeetingConfig,
    agent: AgentSettings,
    api: Arc<dyn MeetingGateway>,
    host: Arc<dyn MeetingHost>,
    /// Global bridge run limiter. `None` in standalone/test managers, where
    /// meeting runs are not capped.
    run_limit: Option<Arc<RunLimiter>>,
    sessions: StdMutex<BTreeMap<String, MeetingSession>>,
    runs: StdMutex<HashMap<String, ActiveMeetingRun>>,
    next_run_id: AtomicU64,
    push: StdMutex<MeetingPushHealth>,
    shutdown: StdMutex<Option<watch::Sender<bool>>>,
    wake: Notify,
}

impl MeetingService {
    pub fn new(
        config: MeetingConfig,
        agent: AgentSettings,
        api: Arc<dyn MeetingGateway>,
        host: Arc<dyn MeetingHost>,
    ) -> Self {
        Self {
            config,
            agent,
            api,
            host,
            run_limit: None,
            sessions: StdMutex::new(BTreeMap::new()),
            runs: StdMutex::new(HashMap::new()),
            next_run_id: AtomicU64::new(1),
            push: StdMutex::new(MeetingPushHealth::default()),
            shutdown: StdMutex::new(None),
            wake: Notify::new(),
        }
    }

    /// Attach the bridge's global run limiter.
    ///
    /// `Bridge::start_meeting` calls this; tests that are not exercising
    /// concurrency leave it unset. The limiter is shared with IM, comment and
    /// every other meeting run.
    pub fn with_run_limit(mut self, limiter: Arc<RunLimiter>) -> Self {
        self.run_limit = Some(limiter);
        self
    }

    pub fn config(&self) -> &MeetingConfig {
        &self.config
    }

    pub fn push_health(&self) -> MeetingPushHealth {
        lock(&self.push).clone()
    }

    /// Record whether the `vc.bot.*` long-connection route exists.
    pub fn set_push_hooked(&self, hooked: bool, reason: Option<String>) {
        let mut push = lock(&self.push);
        push.hooked = hooked;
        push.reason = reason;
        if !hooked {
            push.received = 0;
            push.last_at_ms = None;
        }
    }

    fn note_push(&self) {
        let mut push = lock(&self.push);
        push.received += 1;
        push.last_at_ms = Some(now_ms());
    }

    /// Start the poll/dispatch task.
    pub fn start(self: &Arc<Self>) -> MeetingHandle {
        let (shutdown, receiver) = watch::channel(false);
        *lock(&self.shutdown) = Some(shutdown);
        let manager = Arc::clone(self);
        let task = tokio::spawn(async move { run_loop(manager, receiver).await });
        MeetingHandle {
            manager: Arc::clone(self),
            task,
        }
    }

    fn request_shutdown(&self) {
        if let Some(shutdown) = lock(&self.shutdown).as_ref() {
            let _ = shutdown.send(true);
        }
        self.wake.notify_waiters();
    }

    pub fn statuses(&self) -> Vec<MeetingSessionStatus> {
        lock(&self.sessions)
            .values()
            .map(MeetingSession::status)
            .collect()
    }

    pub fn snapshot(&self, meeting_id: &str) -> Option<SessionSnapshot> {
        lock(&self.sessions)
            .get(meeting_id)
            .map(MeetingSession::snapshot)
    }

    pub fn find_by_meeting_no(&self, meeting_no: &str) -> Option<SessionSnapshot> {
        lock(&self.sessions)
            .values()
            .find(|session| session.meeting_no() == meeting_no.trim())
            .map(MeetingSession::snapshot)
    }

    pub fn all_snapshots(&self) -> Vec<SessionSnapshot> {
        lock(&self.sessions)
            .values()
            .map(MeetingSession::snapshot)
            .collect()
    }

    /// Join a meeting by its 9-digit number and start a session.
    ///
    /// Returns the existing session when the bot is already in this meeting
    /// (the TypeScript `join` short-circuit).
    pub async fn join(
        self: &Arc<Self>,
        meeting_no: &str,
        origin_chat_id: Option<&str>,
    ) -> Result<JoinOutcome, String> {
        let locale = self
            .host
            .localizer(origin_chat_id.unwrap_or_default())
            .await;
        self.join_with_locale(meeting_no, origin_chat_id, locale)
            .await
    }

    async fn join_with_locale(
        self: &Arc<Self>,
        meeting_no: &str,
        origin_chat_id: Option<&str>,
        locale: Localizer,
    ) -> Result<JoinOutcome, String> {
        let meeting_no = meeting_no.trim();
        if !is_meeting_no(meeting_no) {
            return Err(locale.t("meeting.join.invalid_number", &[("meeting_no", meeting_no)]));
        }
        if let Some(session) = self.find_by_meeting_no(meeting_no)
            && !session.ended
        {
            return Ok(JoinOutcome {
                session,
                already_joined: true,
            });
        }

        let joined = self
            .api
            .join(meeting_no, locale)
            .await
            .map_err(|err| describe_meeting_error(&err, locale))?;
        let started_at_ms = now_ms();
        let bot_open_id = self
            .agent
            .bot_open_id
            .clone()
            .or_else(|| self.config.bot_open_id.clone());
        let session = MeetingSession::new(MeetingSessionConfig {
            meeting_id: joined.meeting_id.clone(),
            meeting_no: joined.meeting_no.clone(),
            topic: joined.topic.clone(),
            origin_chat_id: origin_chat_id.map(str::to_string),
            config: self.config.clone(),
            bot_open_id,
            started_at_ms,
        });
        let snapshot = session.snapshot();
        lock(&self.sessions).insert(joined.meeting_id.clone(), session);
        self.wake.notify_one();
        tracing::info!(
            meeting_id = %joined.meeting_id,
            meeting_no = %joined.meeting_no,
            "joined meeting"
        );
        Ok(JoinOutcome {
            session: snapshot,
            already_joined: false,
        })
    }

    /// Leave a meeting and drop its session. Idempotent.
    pub async fn leave(&self, meeting_id: &str) -> bool {
        let session = lock(&self.sessions).remove(meeting_id);
        let Some(mut session) = session else {
            return false;
        };
        session.mark_ended();
        // An explicit leave means the answer has nowhere to go; do not burn
        // tokens on a run the user just abandoned.
        self.interrupt(meeting_id);
        if let Err(err) = self.api.leave(meeting_id).await {
            tracing::warn!(
                meeting_id,
                error = %describe_meeting_error(&err, Localizer::en()),
                "cannot leave meeting"
            );
        }
        self.wake.notify_one();
        true
    }

    /// Leave every meeting (shutdown). Best-effort: failures are logged.
    pub async fn leave_all(&self) {
        let ids: Vec<String> = lock(&self.sessions).keys().cloned().collect();
        for meeting_id in ids {
            self.leave(&meeting_id).await;
        }
    }

    /// Mark a meeting ended from a push and summarize it when configured.
    pub fn end_meeting(self: &Arc<Self>, meeting_id: &str) -> Option<SessionSnapshot> {
        let snapshot = {
            let mut sessions = lock(&self.sessions);
            sessions.remove(meeting_id).map(|mut session| {
                session.mark_ended();
                session.snapshot()
            })
        };
        if let Some(snapshot) = snapshot.clone() {
            tracing::info!(meeting_id, "meeting ended");
            // The in-meeting lane is gone; abort a live answer so the summary
            // run does not race it for the same resumed agent session.
            self.interrupt(meeting_id);
            self.spawn_summary(snapshot);
        }
        self.wake.notify_one();
        snapshot
    }

    /// Abort the live agent run for a meeting. Returns whether one was running.
    ///
    /// This aborts the same task that is mirrored in the bridge's active-run
    /// map (`meeting:<id>`); the task's guards remove both entries, so
    /// `/meeting stop`, the in-meeting stop trigger and `/stop meeting:<id>`
    /// stay consistent.
    pub fn interrupt(&self, meeting_id: &str) -> bool {
        let scope = meeting_scope_id(meeting_id);
        let mut runs = lock(&self.runs);
        match runs.remove(&scope) {
            Some(run) => {
                run.handle.abort();
                true
            }
            None => false,
        }
    }

    /// Abort every live meeting run (shutdown).
    pub fn interrupt_all(&self) -> usize {
        let mut runs = lock(&self.runs);
        let count = runs.len();
        for (_, run) in runs.drain() {
            run.handle.abort();
        }
        count
    }

    /// Earliest instant the poll loop has work to do.
    pub fn next_wakeup(&self) -> Option<Duration> {
        let now = now_ms();
        let mut earliest: Option<i64> = None;
        for session in lock(&self.sessions).values() {
            for deadline in [
                session.next_poll_at_ms(),
                session.next_transcript_deadline_ms(),
            ]
            .into_iter()
            .flatten()
            {
                earliest = Some(match earliest {
                    Some(current) => current.min(deadline),
                    None => deadline,
                });
            }
        }
        earliest.map(|deadline| Duration::from_millis(deadline.saturating_sub(now).max(0) as u64))
    }

    /// Run one poll/dispatch round: commit due transcripts, poll every session
    /// whose interval elapsed, and answer triggered in-meeting chat.
    pub async fn tick(self: &Arc<Self>) {
        let now = now_ms();
        let due: Vec<String> = {
            let mut sessions = lock(&self.sessions);
            let mut due = Vec::new();
            for (meeting_id, session) in sessions.iter_mut() {
                session.flush_due_transcripts(now);
                if session.poll_due(now) {
                    due.push(meeting_id.clone());
                }
            }
            due
        };

        for meeting_id in due {
            let events = self.poll_session_once(&meeting_id).await;
            self.dispatch_events(&meeting_id, events);
        }
    }

    /// Poll one page for one session and ingest it. Exposed for offline tests;
    /// the poll loop calls it through [`Self::tick`].
    pub async fn poll_session_once(self: &Arc<Self>, meeting_id: &str) -> Vec<MeetingEvent> {
        let (cursor, should_poll) = {
            let sessions = lock(&self.sessions);
            match sessions.get(meeting_id) {
                Some(session) => (
                    session.cursor().map(str::to_string),
                    !session.is_ended() && session.source() == MeetingEventSource::Poll,
                ),
                None => return Vec::new(),
            }
        };
        if !should_poll {
            return Vec::new();
        }

        let page = self
            .api
            .events(meeting_id, EVENTS_PAGE_SIZE, cursor.as_deref())
            .await;
        let now = now_ms();
        let mut events = Vec::new();
        let mut sessions = lock(&self.sessions);
        // The session may have been left while the page was in flight.
        let Some(session) = sessions.get_mut(meeting_id) else {
            return events;
        };
        match page {
            Ok(page) => {
                session.note_page(
                    now,
                    page.page_token.clone(),
                    page.events.len(),
                    page.has_more,
                );
                for item in &page.events {
                    let report = session.ingest(item, now);
                    if report.duplicate {
                        tracing::debug!(meeting_id, "dropped duplicate meeting activity");
                    }
                    if let Some(kind) = report.unparsed_kind.as_deref() {
                        tracing::warn!(
                            meeting_id,
                            kind,
                            "meeting activity produced no event (payload shape changed?)"
                        );
                    }
                    events.extend(report.events);
                }
            }
            Err(err) => {
                session.note_error(now);
                tracing::warn!(
                    meeting_id,
                    error = %describe_meeting_error(&err, Localizer::en()),
                    "meeting poll failed"
                );
            }
        }
        events
    }

    /// Route one long-connection `vc.bot.*` frame. Returns whether it was ours.
    pub fn handle_push(self: &Arc<Self>, raw: &Value) -> bool {
        let Some(push) = parse_meeting_push(raw) else {
            return false;
        };
        self.note_push();
        match push {
            MeetingPush::Invited {
                meeting_no,
                inviter_id,
            } => {
                tracing::info!(
                    meeting_no = %meeting_no,
                    inviter = inviter_id.as_deref().unwrap_or_default(),
                    "invited to meeting"
                );
                if self.config.auto_join_on_invite {
                    let manager = Arc::clone(self);
                    tokio::spawn(async move {
                        if let Err(err) = manager
                            .join_with_locale(&meeting_no, None, Localizer::en())
                            .await
                        {
                            tracing::warn!(
                                meeting_no = %meeting_no,
                                error = %err,
                                "auto-join failed"
                            );
                        }
                    });
                }
            }
            MeetingPush::Activity(items) => {
                let now = now_ms();
                let mut routed: Vec<(String, Vec<MeetingEvent>)> = Vec::new();
                {
                    let mut sessions = lock(&self.sessions);
                    for item in &items {
                        let Some(meeting_id) = item
                            .meeting
                            .as_ref()
                            .and_then(|meeting| meeting.id.as_deref())
                        else {
                            continue;
                        };
                        let Some(session) = sessions.get_mut(meeting_id) else {
                            // Not a meeting this process manages; ignore.
                            continue;
                        };
                        session.mark_push_active();
                        let report = session.ingest(item, now);
                        if report.events.is_empty() {
                            continue;
                        }
                        match routed.iter_mut().find(|(id, _)| id.as_str() == meeting_id) {
                            Some((_, events)) => events.extend(report.events),
                            None => routed.push((meeting_id.to_string(), report.events)),
                        }
                    }
                }
                for (meeting_id, events) in routed {
                    self.dispatch_events(&meeting_id, events);
                }
            }
            MeetingPush::Ended { meeting_id } => {
                self.end_meeting(&meeting_id);
            }
        }
        // A push can enqueue a debounced transcript whose flush deadline is
        // the only reason the loop needs to wake; without this, a push-only
        // meeting with `stabilizeMs > 0` could sit on the line indefinitely.
        self.wake.notify_one();
        true
    }

    /// Turn in-meeting chat into agent runs.
    fn dispatch_events(self: &Arc<Self>, meeting_id: &str, events: Vec<MeetingEvent>) {
        for event in events {
            let MeetingEvent::Chat(chat) = event else {
                continue;
            };
            // message_type 3 is an in-meeting reaction, not text.
            if chat.message_type == Some(3) {
                continue;
            }
            let prefixes = trigger_prefixes(&self.config.trigger, self.agent.bot_name.as_deref());
            let Some(question) = match_trigger(&chat.content, &prefixes) else {
                continue; // not addressed to us
            };
            if question.is_empty() {
                continue; // addressed but empty
            }
            let used_prefix = prefixes
                .iter()
                .find(|prefix| {
                    chat.content
                        .trim()
                        .to_lowercase()
                        .starts_with(&prefix.to_lowercase())
                })
                .cloned();

            if is_stop_word(&question) {
                let stopped = self.interrupt(meeting_id);
                let key = if stopped {
                    "meeting.stop.stopped"
                } else {
                    "meeting.stop.none"
                };
                let manager = Arc::clone(self);
                let meeting_id = meeting_id.to_string();
                tokio::spawn(async move {
                    let locale = manager.host.localizer(&meeting_scope_id(&meeting_id)).await;
                    let text = locale.label(key);
                    manager.send_meeting_text(&meeting_id, &text).await;
                });
                continue;
            }

            let plan = AnswerPlan {
                meeting_id: meeting_id.to_string(),
                question,
                asked_by: chat.from.name.clone(),
                used_prefix,
                deliver: AnswerDelivery::Broadcast,
            };
            if let Err(busy) = self.spawn_answer(plan) {
                let manager = Arc::clone(self);
                let meeting_id = meeting_id.to_string();
                tokio::spawn(async move {
                    let locale = manager.host.localizer(&meeting_scope_id(&meeting_id)).await;
                    let text = busy.localized(locale);
                    manager.send_meeting_text(&meeting_id, &text).await;
                });
            }
        }
    }

    /// Spawn one agent run for a meeting, refusing when one is already live.
    ///
    /// The active-run entry is inserted while the map lock is held, so a
    /// concurrent `/meeting stop` either sees the run and aborts it or sees
    /// nothing at all.
    fn spawn_answer(self: &Arc<Self>, plan: AnswerPlan) -> Result<(), BusyHint> {
        let scope = meeting_scope_id(&plan.meeting_id);
        let mut runs = lock(&self.runs);
        if runs.contains_key(&scope) {
            return Err(self.busy_hint(plan.used_prefix.as_deref()));
        }
        let id = self.next_run_id.fetch_add(1, Ordering::Relaxed);
        let manager = Arc::clone(self);
        let task_scope = scope.clone();
        // The host registers the task in the bridge's active-run map
        // (`meeting:<id>`) before it can run, so `/stop meeting:<id>` and the
        // manager's own `interrupt` abort the same task. The run guard removes
        // the manager entry on normal completion and on abort.
        let future: Pin<Box<dyn Future<Output = ()> + Send>> = Box::pin(async move {
            let _guard = MeetingRunGuard {
                manager: Arc::clone(&manager),
                scope: task_scope,
                id,
            };
            manager.execute_answer(plan).await;
        });
        let handle = self.host.spawn_tracked_run(&scope, future);
        runs.insert(scope, ActiveMeetingRun { id, handle });
        Ok(())
    }

    /// Run the agent and deliver the answer.
    async fn execute_answer(self: Arc<Self>, plan: AnswerPlan) {
        let Some(snapshot) = self.snapshot(&plan.meeting_id) else {
            if let AnswerDelivery::Caller(sender) = plan.deliver {
                let locale_scope = meeting_scope_id(&plan.meeting_id);
                let locale = self.host.localizer(&locale_scope).await;
                let _ = sender.send(locale.label("meeting.ended"));
            }
            return;
        };
        let transcript = snapshot.recent_transcript(Some(self.config.transcript.keep));
        let prompt = build_meeting_prompt(
            &plan.question,
            &transcript,
            snapshot.topic.as_deref(),
            plan.asked_by.as_deref(),
        );
        let scope = meeting_scope_id(&snapshot.meeting_id);
        let locale_scope = snapshot.origin_chat_id.as_deref().unwrap_or(&scope);
        let locale: Localizer = self.host.localizer(locale_scope).await;
        let answer = self.run_agent(&scope, prompt).await;
        let answer = answer.trim().to_string();

        match plan.deliver {
            AnswerDelivery::Caller(sender) => {
                let answer = if answer.is_empty() {
                    locale.label("meeting.answer.empty")
                } else {
                    answer
                };
                let _ = sender.send(answer);
            }
            AnswerDelivery::Broadcast => {
                if answer.is_empty() {
                    return;
                }
                if matches!(self.config.respond_in, RespondIn::Meeting | RespondIn::Both) {
                    self.send_meeting_text(&snapshot.meeting_id, &answer).await;
                }
                if matches!(self.config.respond_in, RespondIn::Im | RespondIn::Both) {
                    match snapshot.origin_chat_id.as_deref() {
                        Some(chat_id) => self.host.send_im_text(chat_id, &answer).await,
                        None => tracing::warn!(
                            meeting_id = %snapshot.meeting_id,
                            "respondIn asks for IM delivery but the meeting has no origin chat"
                        ),
                    }
                }
            }
        }
    }

    /// Submit one prompt to the profile's agent and drain it to a string.
    async fn run_agent(&self, scope: &str, prompt: String) -> String {
        self.run_agent_with_wait(scope, prompt, RUN_SLOT_WAIT).await
    }

    /// [`Self::run_agent`] with an injectable slot-wait budget (tests use a
    /// short one to exercise the timeout without sleeping for 30s).
    ///
    /// The global run permit is held for the whole agent run and dropped on
    /// completion, spawn error, timeout or task abort. When no permit is free
    /// within the budget the user gets [`RUN_SLOT_TIMEOUT_REPLY_KEY`] instead of
    /// an over-cap spawn.
    async fn run_agent_with_wait(
        &self,
        scope: &str,
        prompt: String,
        slot_wait: Duration,
    ) -> String {
        let locale = self.host.localizer(scope).await;
        let _permit = match self.run_limit.as_ref() {
            Some(limiter) => match limiter.acquire_within(slot_wait).await {
                Some(permit) => Some(permit),
                None => {
                    tracing::warn!(
                        scope,
                        timeout_ms = slot_wait.as_millis(),
                        "meeting run timed out waiting for a global run slot"
                    );
                    return locale.t(RUN_SLOT_TIMEOUT_REPLY_KEY, &[]);
                }
            },
            None => None,
        };
        let effective = self.host.headless_settings(scope).await;
        let agent = effective.agent;
        let cwd = effective.cwd.clone();
        let cwd_str = cwd.to_string_lossy().into_owned();
        let resume = self.host.resume_session(scope, agent, &cwd_str).await;
        let request = HeadlessAgentRequest {
            profile_id: ProfileId::new(self.host.profile_name()),
            scope: scope.to_string(),
            idempotency_key: format!("meeting:{scope}:{}", uuid::Uuid::new_v4()),
            kind: agent,
            cwd,
            prompt,
            native_session_id: resume.clone(),
            model: effective.model.clone(),
            effort: effective.effort.clone(),
            permissions: self.agent.permissions,
            images: Vec::new(),
            display_locale: locale.locale(),
        };
        tracing::info!(
            scope,
            agent = agent.binary_name(),
            model = ?effective.model,
            effort = ?effective.effort,
            resume = resume.is_some(),
            cwd = %cwd_str,
            "starting meeting run"
        );
        match tokio::time::timeout(RUN_TIMEOUT, self.host.run_headless(request)).await {
            Err(_) => locale.label("meeting.run.timeout"),
            Ok(Err(error)) => {
                tracing::warn!(scope, error = %error, "meeting agent run failed");
                if error.kind == Some(AgentErrorKind::Timeout) {
                    locale.label("meeting.run.timeout")
                } else {
                    larkline_i18n::tr!(locale, "meeting.run.start_failed", error = error.message)
                }
            }
            Ok(Ok(outcome)) => {
                if let Some(native) = outcome.native_session_id.as_deref() {
                    self.host.save_session(scope, agent, native, &cwd_str).await;
                }
                outcome.answer.trim().to_string()
            }
        }
    }

    async fn send_meeting_text(&self, meeting_id: &str, text: &str) {
        if let Err(err) = self.api.send_message(meeting_id, text).await {
            tracing::warn!(
                meeting_id,
                error = %describe_meeting_error(&err, Localizer::en()),
                "cannot send in-meeting message"
            );
        }
    }

    /// Summarize a finished meeting to IM (port of `summarizeEndedMeeting`).
    fn spawn_summary(self: &Arc<Self>, snapshot: SessionSnapshot) {
        if !self.config.summary_on_end {
            return;
        }
        if snapshot.transcript.is_empty() {
            tracing::info!(
                meeting_id = %snapshot.meeting_id,
                "summary skipped: empty transcript"
            );
            return;
        }
        let Some(target) = resolve_summary_target(
            self.config.summary_target,
            snapshot.origin_chat_id.as_deref(),
            self.config.summary_owner_open_id.as_deref(),
        ) else {
            tracing::warn!(
                meeting_id = %snapshot.meeting_id,
                "summary skipped: no origin chat and no owner DM"
            );
            return;
        };
        let title = snapshot.title();
        let manager = Arc::clone(self);
        let summary_target = target.clone();
        let scope = meeting_scope_id(&snapshot.meeting_id);
        let id = self.next_run_id.fetch_add(1, Ordering::Relaxed);
        let task_scope = scope.clone();
        // Summaries are meeting runs too: register them under the same scope
        // so `/stop meeting:<id>` can abort a long summary, and so shutdown's
        // `interrupt_all` cancels it.
        let future: Pin<Box<dyn Future<Output = ()> + Send>> = Box::pin(async move {
            let _guard = MeetingRunGuard {
                manager: Arc::clone(&manager),
                scope: task_scope.clone(),
                id,
            };
            let transcript = snapshot.recent_transcript(Some(manager.config.transcript.keep));
            let prompt = build_meeting_prompt(
                SUMMARY_QUESTION,
                &transcript,
                snapshot.topic.as_deref(),
                None,
            );
            let answer = manager.run_agent(&task_scope, prompt).await;
            let answer = answer.trim().to_string();
            if answer.is_empty() {
                return;
            }
            let locale = manager.host.localizer(&summary_target.to).await;
            manager
                .host
                .send_im_text(&summary_target.to, &format_summary(&title, &answer, locale))
                .await;
            tracing::info!(
                meeting_id = %snapshot.meeting_id,
                target = summary_target.kind.as_str(),
                fell_back = summary_target.fell_back,
                "meeting summary sent"
            );
        });
        // Hold the manager map across spawn + insert: the task's guard takes
        // the same lock, so it cannot remove an entry that was never inserted.
        let mut runs = lock(&self.runs);
        // `end_meeting` already interrupted the answer run; this closes the
        // small race where a new answer was spawned between that interrupt
        // and the summary start.
        if let Some(previous) = runs.remove(&scope) {
            previous.handle.abort();
        }
        let handle = self.host.spawn_tracked_run(&scope, future);
        runs.insert(scope, ActiveMeetingRun { id, handle });
    }

    fn busy_hint(&self, used_prefix: Option<&str>) -> BusyHint {
        let prefix = used_prefix
            .map(str::to_string)
            .or_else(|| {
                trigger_prefixes(&self.config.trigger, self.agent.bot_name.as_deref())
                    .into_iter()
                    .next()
            })
            .unwrap_or_else(|| self.config.trigger.clone());
        BusyHint { prefix }
    }

    // -- commands -----------------------------------------------------------

    /// `/meeting …` from IM. Returns the reply text.
    pub async fn handle_command(
        self: &Arc<Self>,
        args: &str,
        sender_id: &str,
        chat_id: &str,
    ) -> String {
        self.handle_command_with_reply(args, sender_id, chat_id, ImReplyTarget::default())
            .await
    }

    /// [`Self::handle_command`] with an explicit IM reply target.
    ///
    /// `/meeting ask|notes` acknowledges immediately; the acknowledgement is a
    /// command reply and must follow the sender's topic, so the bridge passes
    /// the message scope and parent id here.
    pub async fn handle_command_with_reply(
        self: &Arc<Self>,
        args: &str,
        _sender_id: &str,
        chat_id: &str,
        reply_target: ImReplyTarget<'_>,
    ) -> String {
        let locale_scope = reply_target.scope.unwrap_or(chat_id);
        let locale = self.host.localizer(locale_scope).await;
        let (sub, rest) = split_command(args);
        match sub {
            "" | "status" => self.status_text(locale),
            "join" => {
                let meeting_no = strip_whitespace(rest);
                if !is_meeting_no(&meeting_no) {
                    return locale.label("meeting.join.usage");
                }
                match self
                    .join_with_locale(&meeting_no, Some(chat_id), locale)
                    .await
                {
                    Ok(outcome) => {
                        if outcome.already_joined {
                            return larkline_i18n::tr!(
                                locale,
                                "meeting.join.already_joined",
                                title = outcome.session.title(),
                                meeting_no = outcome.session.meeting_no
                            );
                        }
                        larkline_i18n::tr!(
                            locale,
                            "meeting.join.joined",
                            title = outcome.session.title(),
                            meeting_no = outcome.session.meeting_no,
                            trigger = self.config.trigger
                        )
                    }
                    Err(err) => larkline_i18n::tr!(locale, "meeting.join.failed", error = err),
                }
            }
            "leave" => match self.pick(chat_id, rest, locale) {
                Ok(session) => {
                    self.leave(&session.meeting_id).await;
                    larkline_i18n::tr!(
                        locale,
                        "meeting.leave.left",
                        meeting_no = session.meeting_no
                    )
                }
                Err(message) => message,
            },
            "transcript" => match self.pick(chat_id, rest, locale) {
                Ok(session) => self.transcript_text(&session, locale),
                Err(message) => message,
            },
            "stop" => match self.pick(chat_id, rest, locale) {
                Ok(session) => {
                    if self.interrupt(&session.meeting_id) {
                        locale.label("meeting.stop.command_stopped")
                    } else {
                        locale.label("meeting.stop.command_none")
                    }
                }
                Err(message) => message,
            },
            "notes" | "ask" => {
                let question = if sub == "notes" {
                    NOTES_QUESTION.to_string()
                } else {
                    rest.trim().to_string()
                };
                if question.is_empty() {
                    return locale.label("meeting.ask.usage");
                }
                let session =
                    match self.pick(chat_id, if sub == "notes" { rest } else { "" }, locale) {
                        Ok(session) => session,
                        Err(message) => return message,
                    };
                // Immediate acknowledgement: the run itself can take minutes,
                // and this command is detached from the event loop.
                let ack = if sub == "notes" {
                    locale.label("meeting.ack.summarizing")
                } else {
                    locale.label("meeting.ack.thinking")
                };
                self.host
                    .send_im_text_reply(chat_id, reply_target, &ack)
                    .await;
                let (sender, receiver) = oneshot::channel();
                let plan = AnswerPlan {
                    meeting_id: session.meeting_id.clone(),
                    question,
                    asked_by: None,
                    used_prefix: None,
                    deliver: AnswerDelivery::Caller(sender),
                };
                if let Err(busy) = self.spawn_answer(plan) {
                    return busy.localized(locale);
                }
                match receiver.await {
                    Ok(answer) => answer,
                    Err(_) => locale.label("meeting.task_interrupted"),
                }
            }
            _ => locale.label("meeting.usage"),
        }
    }

    fn status_text(&self, locale: Localizer) -> String {
        let sessions = self.statuses();
        let push = self.push_health();
        let push_line = if push.hooked {
            let note = if push.received == 0 {
                locale.label("meeting.status.push_note_none")
            } else {
                String::new()
            };
            larkline_i18n::tr!(
                locale,
                "meeting.status.push_connected",
                count = push.received,
                note = note
            )
        } else {
            let reason = push
                .reason
                .as_deref()
                .map(str::to_string)
                .unwrap_or_else(|| locale.label("meeting.status.unknown_reason"));
            larkline_i18n::tr!(locale, "meeting.status.push_disconnected", reason = reason)
        };

        if sessions.is_empty() {
            return larkline_i18n::tr!(locale, "meeting.status.none", push = push_line);
        }
        let mut lines = vec![larkline_i18n::tr!(
            locale,
            "meeting.status.tracking",
            count = sessions.len()
        )];
        for session in &sessions {
            let source = if session.source == MeetingEventSource::Push {
                locale.label("meeting.source.push")
            } else {
                locale.label("meeting.source.poll")
            };
            lines.push(larkline_i18n::tr!(
                locale,
                "meeting.status.session",
                title = session.topic.as_deref().unwrap_or(&session.meeting_no),
                meeting_no = session.meeting_no,
                source = source,
                transcript = session.transcript_lines,
                participants = session.participants
            ));
        }
        lines.push(String::new());
        lines.push(push_line);
        lines.join("\n")
    }

    fn transcript_text(&self, session: &SessionSnapshot, locale: Localizer) -> String {
        let lines: Vec<String> = session
            .transcript
            .iter()
            .map(TranscriptLine::render)
            .collect();
        if lines.is_empty() {
            return locale.label("meeting.transcript.empty");
        }
        let tail = lines.len().saturating_sub(30);
        let suffix = if tail > 0 {
            locale.label("meeting.transcript.latest_suffix")
        } else {
            String::new()
        };
        let mut reply = vec![larkline_i18n::tr!(
            locale,
            "meeting.transcript.buffer",
            count = lines.len(),
            suffix = suffix
        )];
        reply.push("```".to_string());
        reply.extend(lines[tail..].iter().cloned());
        reply.push("```".to_string());
        reply.join("\n")
    }

    /// Resolve which meeting a command targets when the bot may be in several.
    ///
    /// Order: explicit 9-digit number → the only meeting → the only meeting
    /// joined from *this* chat → otherwise ask, listing the candidates.
    fn pick(
        &self,
        chat_id: &str,
        explicit: &str,
        locale: Localizer,
    ) -> Result<SessionSnapshot, String> {
        let wanted = strip_whitespace(explicit);
        if !wanted.is_empty() {
            return self.find_by_meeting_no(&wanted).ok_or_else(|| {
                locale.t("meeting.pick.not_found", &[("meeting_no", wanted.as_str())])
            });
        }
        let all = self.all_snapshots();
        match all.len() {
            0 => Err(locale.label("meeting.pick.none")),
            1 => Ok(all.into_iter().next().expect("length checked")),
            _ => {
                let from_here: Vec<&SessionSnapshot> = all
                    .iter()
                    .filter(|session| session.origin_chat_id.as_deref() == Some(chat_id))
                    .collect();
                if from_here.len() == 1 {
                    return Ok(from_here[0].clone());
                }
                let list = all
                    .iter()
                    .map(|session| match session.topic.as_deref() {
                        Some(topic) => larkline_i18n::tr!(
                            locale,
                            "meeting.pick.list_item_with_topic",
                            meeting_no = session.meeting_no,
                            topic = topic
                        ),
                        None => format!("- {}", session.meeting_no),
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                Err(larkline_i18n::tr!(
                    locale,
                    "meeting.pick.ambiguous",
                    count = all.len(),
                    list = list,
                    meeting_no = all[0].meeting_no
                ))
            }
        }
    }
}

/// Shutdown handle for the meeting poll task. Dropping it stops the loop.
pub struct MeetingHandle {
    manager: Arc<MeetingService>,
    task: JoinHandle<()>,
}

impl MeetingHandle {
    /// Stop the poll/dispatch task. Safe to call more than once.
    pub fn stop(&self) {
        self.manager.request_shutdown();
        self.task.abort();
    }
}

impl Drop for MeetingHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

async fn run_loop(manager: Arc<MeetingService>, mut shutdown: watch::Receiver<bool>) {
    loop {
        let wait = manager.next_wakeup();
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    return;
                }
            }
            _ = manager.wake.notified() => {}
            _ = async {
                match wait {
                    Some(wait) => tokio::time::sleep(wait).await,
                    None => std::future::pending::<()>().await,
                }
            } => {}
        }
        manager.tick().await;
    }
}

pub fn is_meeting_no(value: &str) -> bool {
    let value = value.trim();
    value.len() == 9 && value.bytes().all(|byte| byte.is_ascii_digit())
}

fn split_command(args: &str) -> (&str, &str) {
    let args = args.trim();
    match args.find(char::is_whitespace) {
        Some(index) => (&args[..index], args[index..].trim()),
        None => (args, ""),
    }
}

fn strip_whitespace(value: &str) -> String {
    value
        .chars()
        .filter(|character| !character.is_whitespace())
        .collect()
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

fn lock<T>(mutex: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests;

/// Legacy name kept for adapter callers.
pub type MeetingManager = MeetingService;
