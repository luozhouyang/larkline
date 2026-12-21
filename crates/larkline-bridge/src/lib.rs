//! Bridge runtime.
//!
//! Owns the run lifecycle: receive an inbound message, decide whether to act
//! (policy), render a card, spawn the agent, translate its events into card
//! updates, and persist the session so the next message can resume.

pub mod acp_interactions;
pub mod commands;
pub mod comments;
pub mod cot;
pub mod keepalive;
pub mod meeting;
pub mod new_session;
pub mod pending_store;
pub mod policy;
pub mod render;
pub mod run;
pub mod run_limit;

pub use acp_interactions::{
    ACP_ELICITATION_ACTION_PREFIX, ACP_ELICITATION_CANCEL, ACP_ELICITATION_DECLINE,
    ACP_ELICITATION_SUBMIT, ACP_INTERACTION_TIMEOUT, AcpAdminChecker, AcpInteractionHandler,
    AcpInteractions, AcpRunContext, AcpRunInteraction, ElicitationOutcome, ElicitationRequest,
    ElicitationRequestRejection, InteractionState, PermissionOutcome, PermissionPolicyDecision,
    PermissionRequest, ToolCategory, acp_elicitation_action, acp_permission_action,
    is_acp_elicitation_action, is_acp_permission_action, select_permission_decision,
};
pub use commands::{CommandEffect, CommandOutcome};
pub use cot::{CotPlan, CotPublisher, CotRunMode, CotRunParams, CotStream};
pub use larkline_agent::agent_registry::{
    AgentAdapter, AgentAvailability, AgentRegistry, AgentRunRequest, AgentSessionSummary,
};
pub use larkline_agent::agent_settings::{
    AgentCapabilities, AgentOption, AgentSelectionValidation, FallbackSelection, SelectionError,
    ValidatedSelection, claude_efforts, claude_models, codex_efforts, codex_models,
    normalize_selection_value, resolve_selection_with_fallback, static_capabilities,
    static_efforts, static_models, validate_selection,
};
pub use larkline_core::domain::permission::{AccessMode, ClaudePermissionMode, RunPermissions};
pub use larkline_core::domain::queue::{PendingQueue, PushOutcome, QueueLimits};
pub use larkline_core::domain::settings::{
    EffectiveSessionSettings, MigrateReport, ProjectConflict, SettingsSources,
    migrate_legacy_state, profile_default_workspace, resolve_effective_settings,
};
pub use larkline_core::domain::text as text_render;
pub use larkline_core::domain::text::{TextFormat, TextRenderOptions, mask_emails, render_text};
pub use larkline_lark::callback::{
    CallbackAuth, CallbackExpected, CallbackKey, CallbackPayload, CallbackRejection,
    CallbackSignInput, CallbackTokens,
};
pub use larkline_lark::callback_store::{CallbackNonceStore, NonceEntry, NonceState};
pub use larkline_lark::media::{
    AttachmentCandidate, AttachmentDecision, AttachmentKind, AttachmentRequiredness, MediaCache,
    MediaError, MediaPolicy, NormalizedAttachment, ResourceDownloader, SdkResourceDownloader,
    normalize_attachments, safe_extension_for_mime, to_prompt_attachments,
};
pub use larkline_lark::owner::{
    OwnerGate, OwnerRefreshState, OwnerSnapshot, OwnerSource, RestOwnerSource,
    can_run_admin_command, parse_owner_id,
};
pub use larkline_lark::transport::{
    BridgeStream, BridgeTransport, ReactionTransport, StreamTarget,
};
pub use meeting::{
    ImReplyTarget, MeetingApi, MeetingConfig, MeetingHandle, MeetingHost, MeetingManager,
    MeetingPush, MeetingPushHealth, MeetingSessionStatus, RestMeetingApi, can_run_meeting_command,
    config_from_profile, describe_meeting_error, meeting_enabled, parse_meeting_push,
};
pub use pending_store::{DEFAULT_PENDING_TTL, LoadedPending, PendingLoadStats, PendingStore};
pub use run::{Bridge, scope_key};
pub use run_limit::{MAX_CONCURRENT_RUNS, RunLimiter, RunPermit};

/// Serializes fake-agent script creation and spawning in unit tests.
///
/// Several tests write a `#!/bin/sh` fake agent and then spawn it. On Unix a
/// concurrent `fork` can inherit the script's open-for-write fd and make a
/// later `exec` of that script fail with `ETXTBSY` under parallel test
/// execution. Taking this lock around write-then-spawn (and holding it until
/// the child is running) keeps those test-only scripts reliable without
/// affecting production code.
#[cfg(test)]
pub(crate) static TEST_FAKE_AGENT_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
