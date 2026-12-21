//! Cloud-doc file-comment mentions (`drive.notice.comment_add_v1`).
//!
//! Port of `src/bot/comments.ts` plus the platform-event normalization the
//! TypeScript bridge got for free from `@larksuite/channel`.
//!
//! ## How the event reaches the Rust bridge
//!
//! The TypeScript SDK had a built-in handler for `drive.notice.comment_add_v1`
//! that normalized the platform payload into a `CommentEvent` and fanned it
//! out to the `comment` handler. The Rust SDK (`lark-channel` 0.6) models only
//! `Message`, `CardAction` and `Unknown`, so a comment event arrives as
//!
//! ```text
//! ChannelEvent::Unknown { context: Some(EventContext), raw: Value }
//! ```
//!
//! `raw` is the **whole** decrypted event envelope, not a stripped payload:
//!
//! ```json
//! {
//!   "schema": "2.0",
//!   "header": {
//!     "event_id": "…",
//!     "event_type": "drive.notice.comment_add_v1",
//!     "create_time": "169…",
//!     "tenant_key": "…"
//!   },
//!   "event": {
//!     "file_token": "doccn…",          // or notice_meta.file_token
//!     "file_type": "docx",            // or notice_meta.file_type
//!     "comment_id": "6…",
//!     "reply_id": "6…",
//!     "is_mentioned": true,           // or notice_meta.is_mentioned / is_mention
//!     "notice_meta": {
//!       "file_token": "doccn…",
//!       "file_type": "docx",
//!       "from_user_id": { "open_id": "ou_…", "user_id": "…", "union_id": "…" },
//!       "timestamp": "169…",
//!       "is_mentioned": true
//!     }
//!   }
//! }
//! ```
//!
//! Unlike the TypeScript SDK's dispatcher, `lark-channel` does not filter by
//! event type: every payload the server pushes is parsed and handed to the
//! handler, and the header survives. So the information the TypeScript bridge
//! used is all there — it is merely untyped. [`parse_comment_event`]
//! re-implements the SDK's `normalizeComment` on top of `raw`;
//! [`CommentEventParse`] describes the three outcomes. Nothing is faked: an
//! event that does not match the comment event type is reported as
//! [`CommentEventParse::NotAComment`], and a comment event missing a required
//! field as [`CommentEventParse::Incomplete`].
//!
//! The one operational prerequisite is the same as for the TypeScript bridge:
//! the Feishu app must subscribe to the 云文档评论 event
//! (`drive.notice.comment_add_v1`) in the developer console. The long
//! connection only pushes subscribed event types; `EventLoopOptions` and the
//! WebSocket endpoint request carry no event-type list of their own.
//!
//! ## Flow
//!
//! 1. [`parse_comment_event`] → [`RawCommentEvent`] (file token/type, comment
//!    id, reply id, `is_mentioned`, operator).
//! 2. [`comment_skip`] applies the same gates as the IM path: an @-mention is
//!    required, unsupported file types are skipped, the bot's own replies are
//!    ignored, and `access.allowed_users` (when non-empty) must contain the
//!    operator.
//! 3. `comments::fetch` pulls the thread and [`CommentMention`] keeps the
//!    question (the reply that @-ed the bot), the quoted selection, whether it
//!    is a whole-document comment, and the replies before it.
//! 4. The run takes a slot from the bridge's global run limiter (bounded wait)
//!    and a `<comment_context>` prompt section plus the plain-text comment
//!    prompt are handed to the shared agent runner.
//! 5. The answer is replied into the same comment thread through
//!    `larkline_lark::comments` (in-thread, or a fresh top-level comment for
//!    whole-document comments) — never into IM.
//!
//! ## Gaps vs. the TypeScript bridge
//!
//! * **Wiki nodes**: TS's `CommentSurface.resolveTarget` resolved a wiki token
//!   to the underlying `obj_token` before any comment call. `larkline-lark`
//!   has no wiki accessor, so `file_type: "wiki"` events are logged and
//!   skipped instead of being resolved (see [`SUPPORTED_FILE_TYPES`]).
//! * **`/stop`**: comment runs are registered in `Bridge::active` under their
//!   thread scope (`comment:<16-hex digest>`), so an admin can abort one with
//!   `/stop comment:<hash>`; plain `/stop` only targets the sender's IM scope.
//!   `/status` lists live scopes. Aborting drops the run future, which
//!   releases the global permit, kills the agent child (`kill_on_drop`) and
//!   removes the "Typing" reaction through the guard. The run is also bounded
//!   by `RUN_TIMEOUT`. Registration starts once the comment thread has been
//!   fetched (the fetch itself is a short, bounded API call); a `/stop` during
//!   that fetch is a no-op.
//! * **Acknowledgement**: the CLI acknowledges the WebSocket frame immediately
//!   and runs the comment in a spawned task (a run may take up to
//!   `RUN_TIMEOUT`; holding the event loop for that long would stall
//!   heartbeats and every other event). Feishu can therefore not redeliver a
//!   comment while its run is in flight; `CommentRunGuard` still keeps a
//!   redelivery from starting a second concurrent run in the same thread.

use std::collections::HashSet;
use std::sync::{Arc, LazyLock, Mutex as StdMutex};
use std::time::Duration;

use larkline_agent::{AgentEvent, TerminationReason};
use larkline_lark::comments;
use larkline_lark::reactions::TYPING;
use larkline_lark::rest::RestClient;
use serde_json::Value;

use crate::render::RunView;
use crate::run::{Bridge, RUN_SLOT_TIMEOUT_REPLY, RUN_SLOT_WAIT, RUN_TIMEOUT, ReactionState};
use larkline_agent::agent_registry::AgentRunRequest;
use larkline_core::domain::permission::RunPermissions;

/// Comment runs in flight, keyed by comment thread scope.
///
/// The TypeScript bridge got this serialization from the SDK's per-scope
/// safety queue; the Rust SDK has no such queue for `Unknown` events, so a
/// redelivered comment would otherwise start a second agent on the same
/// thread.
static ACTIVE_COMMENT_RUNS: LazyLock<StdMutex<HashSet<String>>> =
    LazyLock::new(|| StdMutex::new(HashSet::new()));

pub use larkline_core::domain::comment::{
    COMMENT_EVENT_TYPE, Comment, CommentEventParse, CommentMention, CommentPromptSection,
    CommentRef, CommentReply, CommentSkip, REPLY_MAX_CHARS, RawCommentEvent, SUPPORTED_FILE_TYPES,
    build_comment_agent_prompt, build_comment_prompt, comment_document_scope_id,
    comment_prompt_context, comment_reply_text, comment_scope_id, comment_skip,
    comment_token_digest, extract_question, is_file_comment_event,
    legacy_comment_document_scope_id, parse_comment_event, strip_markdown,
};

// ---------------------------------------------------------------------------
// Run flow
// ---------------------------------------------------------------------------

/// One-run-per-thread guard; see [`ACTIVE_COMMENT_RUNS`].
struct CommentRunGuard(String);

impl CommentRunGuard {
    fn acquire(thread_scope: &str) -> Option<Self> {
        let mut active = ACTIVE_COMMENT_RUNS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        active
            .insert(thread_scope.to_string())
            .then(|| Self(thread_scope.to_string()))
    }
}

impl Drop for CommentRunGuard {
    fn drop(&mut self) {
        let mut active = ACTIVE_COMMENT_RUNS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        active.remove(&self.0);
    }
}

/// Best-effort "Typing" reaction on the reply that @-mentioned the bot.
///
/// Mirrors [`crate::run`]'s `WorkingReaction`: the add is detached, and a
/// shared state machine decides who removes the reaction when the run is
/// aborted mid-flight (`/stop comment:<hash>`). The comment API identifies a
/// reaction by its emoji type rather than by an id, so [`ReactionState`]'s id
/// is the emoji constant here.
struct CommentTypingReaction {
    rest: RestClient,
    file_token: String,
    file_type: String,
    reply_id: Option<String>,
    state: Arc<StdMutex<ReactionState>>,
}

impl CommentTypingReaction {
    /// Start the reaction without delaying the run.
    fn start(rest: RestClient, mention: &CommentMention) -> Self {
        let reply_id = mention.target_reply_id.clone();
        let guard = Self {
            rest,
            file_token: mention.file_token.clone(),
            file_type: mention.file_type.clone(),
            reply_id: reply_id.clone(),
            state: Arc::new(StdMutex::new(ReactionState::default())),
        };
        let Some(reply_id) = reply_id else {
            // Whole-document comments have no reply to decorate.
            lock_reaction(&guard.state).add_failed();
            return guard;
        };
        lock_reaction(&guard.state).begin_add();

        let rest = guard.rest.clone();
        let file_token = guard.file_token.clone();
        let file_type = guard.file_type.clone();
        let state = Arc::clone(&guard.state);
        tokio::spawn(async move {
            match comments::add_reaction(&rest, &file_token, &file_type, &reply_id, TYPING).await {
                Ok(()) => {
                    // The comment API has no reaction id; the emoji type is
                    // the stable key used by the delete call.
                    let remove_now = lock_reaction(&state).added(TYPING);
                    if remove_now {
                        remove_comment_reaction(&rest, &file_token, &file_type, &reply_id).await;
                    }
                }
                Err(error) => {
                    lock_reaction(&state).add_failed();
                    tracing::debug!(error = %error, "cannot add comment reaction");
                }
            }
        });
        guard
    }

    /// Remove the reaction on the normal path.
    async fn finish(self) {
        let Some(reply_id) = self.reply_id.as_deref() else {
            return;
        };
        if lock_reaction(&self.state).finish().is_some() {
            remove_comment_reaction(&self.rest, &self.file_token, &self.file_type, reply_id).await;
        }
    }
}

impl Drop for CommentTypingReaction {
    fn drop(&mut self) {
        if lock_reaction(&self.state).finish().is_none() {
            return;
        }
        let Some(reply_id) = self.reply_id.clone() else {
            return;
        };
        let rest = self.rest.clone();
        let file_token = self.file_token.clone();
        let file_type = self.file_type.clone();
        let removal = async move {
            remove_comment_reaction(&rest, &file_token, &file_type, &reply_id).await;
        };
        // `/stop` aborts the comment run task, so this detached task is the
        // only cleanup path available there.
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn(removal);
            }
            Err(_) => tracing::warn!(
                file_token = %self.file_token,
                "no tokio runtime to remove comment reaction"
            ),
        }
    }
}

async fn remove_comment_reaction(
    rest: &RestClient,
    file_token: &str,
    file_type: &str,
    reply_id: &str,
) {
    if let Err(error) =
        comments::remove_reaction(rest, file_token, file_type, reply_id, TYPING).await
    {
        tracing::debug!(error = %error, "cannot remove comment reaction");
    }
}

/// Lock the reaction state, recovering the guard if a panic poisoned it.
fn lock_reaction(state: &StdMutex<ReactionState>) -> std::sync::MutexGuard<'_, ReactionState> {
    state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Handle one untyped event: parse, gate, fetch the thread, run the agent and
/// reply into the comment thread. Every failure is logged and swallowed — a
/// bad comment event must never take the bridge down.
pub async fn handle_comment_mention(bridge: &std::sync::Arc<Bridge>, raw: &Value) {
    let event = match parse_comment_event(raw) {
        CommentEventParse::Parsed(event) => event,
        CommentEventParse::NotAComment => return,
        CommentEventParse::Incomplete { missing } => {
            tracing::warn!(
                missing,
                "ignoring incomplete file-comment event (payload shape changed?)"
            );
            return;
        }
    };
    let thread_scope = comment_scope_id(&event.file_token, &event.comment_id);
    tracing::info!(
        document = %comment_document_scope_id(&event.file_token),
        thread = %thread_scope,
        file_type = %event.file_type,
        reply_id = event.reply_id.as_deref().unwrap_or_default(),
        mentioned = event.is_mentioned,
        operator = %event.operator_open_id,
        "inbound file-comment event"
    );

    if let Some(reason) = comment_skip(&bridge.profile, &event, bridge.bot_open_id.as_deref()) {
        tracing::info!(
            reason = reason.as_str(),
            thread = %thread_scope,
            "skipping file-comment event"
        );
        return;
    }

    let Some(run_guard) = CommentRunGuard::acquire(&thread_scope) else {
        tracing::info!(
            thread = %thread_scope,
            "comment thread already has a live run; skipping redelivery"
        );
        return;
    };

    let Some(mention) = fetch_mention(bridge, &event, &thread_scope).await else {
        return;
    };
    tracing::info!(
        thread = %thread_scope,
        whole_document = mention.is_whole_document,
        has_quote = mention.quote.is_some(),
        prior_replies = mention.prior_replies.len(),
        question = %preview(&mention.question),
        "file-comment mention parsed"
    );

    let handle = spawn_comment_run(bridge, event, mention, thread_scope.clone(), run_guard);
    if let Err(error) = handle.await {
        tracing::info!(
            thread = %thread_scope,
            cancelled = error.is_cancelled(),
            "comment run ended without a reply"
        );
    }
}

/// Spawn the agent + reply task for one comment and register it for `/stop`.
///
/// The run is registered in `Bridge::active` under its thread scope before the
/// task can run, so `/stop comment:<hash>` aborts it. The guard inside the
/// task removes the entry on normal completion and on abort; the run future
/// owns its global permit and its agent child (`kill_on_drop`), so
/// cancellation releases both. `run_guard` keeps a redelivery from starting a
/// second run for the same thread and is released when the task is dropped.
fn spawn_comment_run(
    bridge: &std::sync::Arc<Bridge>,
    event: RawCommentEvent,
    mention: CommentMention,
    thread_scope: String,
    run_guard: CommentRunGuard,
) -> tokio::task::JoinHandle<()> {
    let task_scope = thread_scope.clone();
    let bridge = Arc::clone(bridge);
    Arc::clone(&bridge).spawn_tracked(&thread_scope, async move {
        let _run_guard = run_guard;
        let reaction = CommentTypingReaction::start(bridge.rest().clone(), &mention);
        let document_scope = comment_document_scope_id(&mention.file_token);
        let agent = bridge
            .resolve_effective_settings(&document_scope, true)
            .await
            .agent;
        let view = run_comment_agent(&bridge, &event, &mention, &task_scope).await;
        let text = comment_reply_text(&view, agent.display_name());
        post_comment_reply(&bridge, &mention, &text).await;
        reaction.finish().await;
    })
}

/// Fetch the comment thread and turn it into a [`CommentMention`].
async fn fetch_mention(
    bridge: &Bridge,
    event: &RawCommentEvent,
    thread_scope: &str,
) -> Option<CommentMention> {
    let reference = CommentRef::new(
        event.file_token.clone(),
        event.file_type.clone(),
        event.comment_id.clone(),
    );
    let comment = match comments::fetch(bridge.rest(), &reference).await {
        Ok(Some(comment)) => comment,
        Ok(None) => {
            tracing::info!(
                thread = %thread_scope,
                "comment not found through get or list; skipping"
            );
            return None;
        }
        Err(error) => {
            // 1069307 = no read access to the document.
            tracing::warn!(
                thread = %thread_scope,
                error = %error,
                "cannot fetch file comment; skipping"
            );
            return None;
        }
    };
    let mention = CommentMention::from_thread(event, &comment);
    if mention.question.is_empty() {
        tracing::info!(thread = %thread_scope, "comment has no question text; skipping");
        return None;
    }
    Some(mention)
}

/// Run the agent for one comment. Mirrors the IM `run_batch` lifetime, minus
/// the card: a comment has no streaming surface, so only the final answer is
/// used.
async fn run_comment_agent(
    bridge: &Bridge,
    event: &RawCommentEvent,
    mention: &CommentMention,
    thread_scope: &str,
) -> RunView {
    run_comment_agent_with_wait(bridge, event, mention, thread_scope, RUN_SLOT_WAIT).await
}

/// [`run_comment_agent`] with an injectable slot-wait budget (tests use a
/// short one to exercise the timeout without sleeping for 30s).
async fn run_comment_agent_with_wait(
    bridge: &Bridge,
    event: &RawCommentEvent,
    mention: &CommentMention,
    thread_scope: &str,
    slot_wait: Duration,
) -> RunView {
    // Comment runs have no pending queue to park in, so they wait a bounded
    // time for a global run slot instead of bypassing the cap. The permit is
    // held until this function returns (normal completion, spawn error, or a
    // dropped/aborted run); dropping it releases the slot for the queue
    // driver and other bounded waiters.
    let _permit = match bridge.run_limiter().acquire_within(slot_wait).await {
        Some(permit) => permit,
        None => {
            tracing::warn!(
                thread = %thread_scope,
                timeout_ms = slot_wait.as_millis(),
                "comment run timed out waiting for a global run slot"
            );
            let mut view = RunView::default();
            view.apply(&AgentEvent::Error {
                message: RUN_SLOT_TIMEOUT_REPLY.to_string(),
                termination_reason: TerminationReason::Failed,
            });
            return view;
        }
    };
    let document_scope = comment_document_scope_id(&mention.file_token);
    let legacy_scope = legacy_comment_document_scope_id(&mention.file_token);
    // Headless settings: robot defaults (ignoring interactive per-scope
    // overrides), with cwd still keyed by the document scope so a document's
    // runs stay in one directory.
    let effective = bridge.resolve_headless_settings(&document_scope).await;
    let agent = effective.agent;
    let cwd = effective.cwd.clone();
    let cwd_str = cwd.to_string_lossy().into_owned();
    let resume = {
        let sessions = bridge.sessions.lock().await;
        sessions
            .resume_for_agent(&document_scope, agent, &cwd_str)
            .or_else(|| sessions.resume_for_agent(&legacy_scope, agent, &cwd_str))
            .map(str::to_string)
    };

    let context = comment_prompt_context(
        &event.operator_open_id,
        thread_scope,
        bridge.bot_open_id.as_deref(),
    );
    let section = CommentPromptSection::new(mention, thread_scope);
    let prompt = build_comment_agent_prompt(&context, &section, &build_comment_prompt(mention));

    let request = AgentRunRequest {
        kind: agent,
        binary: None,
        cwd,
        prompt,
        session_id: resume.clone(),
        model: effective.model.clone(),
        effort: effective.effort.clone(),
        permissions: RunPermissions::from_profile(&bridge.live_profile()),
        approvals: false,
        images: Vec::new(),
        bot_open_id: bridge.bot_open_id.clone(),
        bot_name: bridge.bot_name.clone(),
        acp_interaction: None,
    };
    tracing::info!(
        thread = %thread_scope,
        document = %document_scope,
        agent = agent.binary_name(),
        model = ?effective.model,
        effort = ?effective.effort,
        resume = resume.is_some(),
        cwd = %cwd_str,
        "starting comment run"
    );

    let mut view = RunView::default();
    let mut process = match bridge.agent_registry().start_run(request).await {
        Ok(process) => process,
        Err(error) => {
            tracing::warn!(error = %error, "cannot start agent for comment run");
            view.apply(&AgentEvent::Error {
                message: error.to_string(),
                termination_reason: TerminationReason::Failed,
            });
            return view;
        }
    };

    let deadline = tokio::time::Instant::now() + RUN_TIMEOUT;
    loop {
        match tokio::time::timeout_at(deadline, process.next_events()).await {
            Err(_) => {
                process.kill().await;
                view.apply(&AgentEvent::Error {
                    message: "运行超时（30 分钟），已终止。".to_string(),
                    termination_reason: TerminationReason::Timeout,
                });
                break;
            }
            Ok(None) => {
                for event in process.finish().await {
                    view.apply(&event);
                }
                break;
            }
            Ok(Some(events)) => {
                for event in &events {
                    view.apply(event);
                }
                if view.finished {
                    break;
                }
            }
        }
    }

    if let Some(key) = view.session_key() {
        let key = key.to_string();
        if let Err(error) =
            bridge
                .sessions
                .lock()
                .await
                .set_agent(&document_scope, agent, &key, &cwd_str)
        {
            tracing::warn!(error = %error, "cannot persist comment session");
        }
    }
    view
}

/// Reply into the comment thread, never into IM.
///
/// Whole-document comments have no thread (`fileCommentReply.create` answers
/// 1069302), so they go straight to a fresh top-level comment; that is the
/// TypeScript bridge's `topLevel: true` fast path. In-thread replies still use
/// `comments::reply`, which falls back to top-level on 1069302.
async fn post_comment_reply(bridge: &Bridge, mention: &CommentMention, text: &str) {
    let rest = bridge.rest();
    let result = if mention.is_whole_document {
        comments::reply_top_level(rest, &mention.file_token, &mention.file_type, text).await
    } else {
        comments::reply(rest, &mention.reference(), text).await
    };
    match result {
        Ok(()) => tracing::info!(
            comment = %mention.comment_id,
            whole_document = mention.is_whole_document,
            chars = text.chars().count(),
            "replied to file comment"
        ),
        Err(error) => tracing::warn!(
            comment = %mention.comment_id,
            whole_document = mention.is_whole_document,
            error = %error,
            "cannot reply to file comment"
        ),
    }
}

fn preview(text: &str) -> String {
    if text.chars().count() > 80 {
        let head: String = text.chars().take(80).collect();
        format!("{head}…")
    } else {
        text.to_string()
    }
}

#[cfg(test)]
mod tests;
