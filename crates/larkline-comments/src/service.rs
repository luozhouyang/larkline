//! Cloud-doc comment run orchestration: event parse, policy, agent run, reply.

use std::collections::HashSet;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use larkline_core::application::run::{
    RUN_SLOT_TIMEOUT_REPLY, RUN_SLOT_WAIT, RUN_TIMEOUT, ReactionState,
};
use larkline_core::domain::event::{AgentEvent, TerminationReason};
use larkline_core::domain::permission::RunPermissions;
use larkline_core::domain::presentation::RunView;
use larkline_kernel::domain::acp::AgentRunRequest;
use serde_json::Value;

use crate::domain::*;
use crate::ports::{CommentGateway, CommentHost};

const TYPING: &str = "Typing";

pub struct CommentService {
    gateway: Arc<dyn CommentGateway>,
    host: Arc<dyn CommentHost>,
    active_runs: Arc<StdMutex<HashSet<String>>>,
}

impl CommentService {
    pub fn new(gateway: Arc<dyn CommentGateway>, host: Arc<dyn CommentHost>) -> Self {
        Self {
            gateway,
            host,
            active_runs: Arc::new(StdMutex::new(HashSet::new())),
        }
    }

    pub async fn handle_comment_mention(self: &Arc<Self>, raw: &Value) {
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

        let profile = self.host.live_profile();
        let bot_open_id = self.host.bot_open_id();
        if let Some(reason) = comment_skip(&profile, &event, bot_open_id.as_deref()) {
            tracing::info!(
                reason = reason.as_str(),
                thread = %thread_scope,
                "skipping file-comment event"
            );
            return;
        }

        let Some(run_guard) = CommentRunGuard::acquire(&self.active_runs, &thread_scope) else {
            tracing::info!(
                thread = %thread_scope,
                "comment thread already has a live run; skipping redelivery"
            );
            return;
        };

        let Some(mention) = self.fetch_mention(&event, &thread_scope).await else {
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

        let handle = self.spawn_comment_run(event, mention, thread_scope.clone(), run_guard);
        if let Err(error) = handle.await {
            tracing::info!(
                thread = %thread_scope,
                cancelled = error.is_cancelled(),
                "comment run ended without a reply"
            );
        }
    }

    fn spawn_comment_run(
        self: &Arc<Self>,
        event: RawCommentEvent,
        mention: CommentMention,
        thread_scope: String,
        run_guard: CommentRunGuard,
    ) -> tokio::task::JoinHandle<()> {
        let task_scope = thread_scope.clone();
        let service = Arc::clone(self);
        let future = async move {
            let _run_guard = run_guard;
            let reaction = CommentTypingReaction::start(Arc::clone(&service.gateway), &mention);
            let document_scope = comment_document_scope_id(&mention.file_token);
            let agent = service.host.headless_settings(&document_scope).await.agent;
            let view = service
                .run_comment_agent(&event, &mention, &task_scope)
                .await;
            let text = comment_reply_text(&view, agent.display_name());
            service.post_comment_reply(&mention, &text).await;
            reaction.finish().await;
        };
        self.host.spawn_tracked(&thread_scope, Box::pin(future))
    }

    async fn fetch_mention(
        &self,
        event: &RawCommentEvent,
        thread_scope: &str,
    ) -> Option<CommentMention> {
        let reference = CommentRef::new(
            event.file_token.clone(),
            event.file_type.clone(),
            event.comment_id.clone(),
        );
        let comment = match self.gateway.fetch_thread(&reference).await {
            Ok(Some(comment)) => comment,
            Ok(None) => {
                tracing::info!(
                    thread = %thread_scope,
                    "comment not found through get or list; skipping"
                );
                return None;
            }
            Err(error) => {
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

    async fn run_comment_agent(
        &self,
        event: &RawCommentEvent,
        mention: &CommentMention,
        thread_scope: &str,
    ) -> RunView {
        self.run_comment_agent_with_wait(event, mention, thread_scope, RUN_SLOT_WAIT)
            .await
    }

    async fn run_comment_agent_with_wait(
        &self,
        event: &RawCommentEvent,
        mention: &CommentMention,
        thread_scope: &str,
        slot_wait: Duration,
    ) -> RunView {
        let _permit = match self.host.run_limiter().acquire_within(slot_wait).await {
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
        let effective = self.host.headless_settings(&document_scope).await;
        let agent = effective.agent;
        let cwd = effective.cwd.clone();
        let cwd_str = cwd.to_string_lossy().into_owned();
        let resume = self
            .host
            .resume_session(&document_scope, agent, &cwd_str)
            .await
            .or(self
                .host
                .resume_session(&legacy_scope, agent, &cwd_str)
                .await);

        let bot_open_id = self.host.bot_open_id();
        let bot_name = self.host.bot_name();
        let context = comment_prompt_context(
            &event.operator_open_id,
            thread_scope,
            bot_open_id.as_deref(),
        );
        let section = CommentPromptSection::new(mention, thread_scope);
        let prompt = build_comment_agent_prompt(&context, &section, &build_comment_prompt(mention));
        let profile = self.host.live_profile();
        let request = AgentRunRequest {
            kind: agent,
            binary: None,
            cwd,
            prompt,
            session_id: resume.clone(),
            model: effective.model.clone(),
            effort: effective.effort.clone(),
            permissions: RunPermissions::from_profile(&profile),
            approvals: false,
            images: Vec::new(),
            bot_open_id,
            bot_name,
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
        let mut process = match self.host.start_run(request).await {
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
            self.host
                .save_session(&document_scope, agent, &key, &cwd_str)
                .await;
        }
        view
    }

    async fn post_comment_reply(&self, mention: &CommentMention, text: &str) {
        let result = if mention.is_whole_document {
            self.gateway
                .reply_top_level(&mention.file_token, &mention.file_type, text)
                .await
        } else {
            self.gateway.reply(&mention.reference(), text).await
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
}

/// One-run-per-thread guard.
struct CommentRunGuard {
    active: Arc<StdMutex<HashSet<String>>>,
    scope: String,
}

impl CommentRunGuard {
    fn acquire(active: &Arc<StdMutex<HashSet<String>>>, thread_scope: &str) -> Option<Self> {
        let mut runs = active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        runs.insert(thread_scope.to_string()).then(|| Self {
            active: Arc::clone(active),
            scope: thread_scope.to_string(),
        })
    }
}

impl Drop for CommentRunGuard {
    fn drop(&mut self) {
        let mut runs = self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        runs.remove(&self.scope);
    }
}

async fn remove_comment_reaction(
    gateway: &Arc<dyn CommentGateway>,
    file_token: &str,
    file_type: &str,
    reply_id: &str,
) {
    if let Err(error) = gateway
        .remove_reaction(file_token, file_type, reply_id, TYPING)
        .await
    {
        tracing::debug!(error = %error, "cannot remove comment reaction");
    }
}

fn lock_reaction(state: &StdMutex<ReactionState>) -> std::sync::MutexGuard<'_, ReactionState> {
    state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

struct CommentTypingReaction {
    gateway: Arc<dyn CommentGateway>,
    file_token: String,
    file_type: String,
    reply_id: Option<String>,
    state: Arc<StdMutex<ReactionState>>,
}

impl CommentTypingReaction {
    fn start(gateway: Arc<dyn CommentGateway>, mention: &CommentMention) -> Self {
        let reply_id = mention.target_reply_id.clone();
        let guard = Self {
            gateway,
            file_token: mention.file_token.clone(),
            file_type: mention.file_type.clone(),
            reply_id: reply_id.clone(),
            state: Arc::new(StdMutex::new(ReactionState::default())),
        };
        let Some(reply_id) = reply_id else {
            lock_reaction(&guard.state).add_failed();
            return guard;
        };
        lock_reaction(&guard.state).begin_add();

        let gateway = Arc::clone(&guard.gateway);
        let file_token = guard.file_token.clone();
        let file_type = guard.file_type.clone();
        let state = Arc::clone(&guard.state);
        tokio::spawn(async move {
            match gateway
                .add_reaction(&file_token, &file_type, &reply_id, TYPING)
                .await
            {
                Ok(()) => {
                    let remove_now = lock_reaction(&state).added(TYPING);
                    if remove_now {
                        remove_comment_reaction(&gateway, &file_token, &file_type, &reply_id).await;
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

    async fn finish(self) {
        let Some(reply_id) = self.reply_id.as_deref() else {
            return;
        };
        if lock_reaction(&self.state).finish().is_some() {
            remove_comment_reaction(&self.gateway, &self.file_token, &self.file_type, reply_id)
                .await;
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
        let gateway = Arc::clone(&self.gateway);
        let file_token = self.file_token.clone();
        let file_type = self.file_type.clone();
        let removal = async move {
            remove_comment_reaction(&gateway, &file_token, &file_type, &reply_id).await;
        };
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
