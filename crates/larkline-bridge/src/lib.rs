//! Bridge runtime.
//!
//! Owns the run lifecycle: receive an inbound message, decide whether to act
//! (policy), render a card, spawn the agent, translate its events into card
//! updates, and persist the session so the next message can resume.

pub mod acp_client;
pub mod acp_interactions;
pub mod agent_registry;
pub mod agent_runner;
pub mod agent_settings;
pub mod callback;
pub mod callback_store;
pub mod chat_provisioner;
pub mod commands;
pub mod comments;
pub mod cot;
pub mod keepalive;
pub mod media;
pub mod meeting;
pub mod new_session;
pub mod opencode;
pub mod owner;
pub mod pending;
pub mod pending_store;
pub mod permissions;
pub mod policy;
pub mod render;
pub mod reply;
pub mod run;
pub mod run_limit;
pub mod session_settings;
pub mod text_render;
pub mod transport;

pub use acp_interactions::{
    ACP_ELICITATION_ACTION_PREFIX, ACP_ELICITATION_CANCEL, ACP_ELICITATION_DECLINE,
    ACP_ELICITATION_SUBMIT, ACP_INTERACTION_TIMEOUT, AcpAdminChecker, AcpInteractionHandler,
    AcpInteractions, AcpRunContext, AcpRunInteraction, ElicitationOutcome, ElicitationRequest,
    ElicitationRequestRejection, InteractionState, PermissionOutcome, PermissionPolicyDecision,
    PermissionRequest, ToolCategory, acp_elicitation_action, acp_permission_action,
    is_acp_elicitation_action, is_acp_permission_action, select_permission_decision,
};
pub use agent_registry::{
    AgentAdapter, AgentAvailability, AgentRegistry, AgentRunRequest, AgentSessionSummary,
};
pub use agent_settings::{
    AgentCapabilities, AgentOption, AgentSelectionValidation, FallbackSelection, SelectionError,
    ValidatedSelection, claude_efforts, claude_models, codex_efforts, codex_models,
    normalize_selection_value, resolve_selection_with_fallback, static_capabilities,
    static_efforts, static_models, validate_selection,
};
pub use callback::{
    CallbackAuth, CallbackExpected, CallbackKey, CallbackPayload, CallbackRejection,
    CallbackSignInput, CallbackTokens,
};
pub use callback_store::{CallbackNonceStore, NonceEntry, NonceState};
pub use commands::{CommandEffect, CommandOutcome};
pub use cot::{CotPlan, CotPublisher, CotRunMode, CotRunParams, CotStream};
pub use media::{
    AttachmentCandidate, AttachmentDecision, AttachmentKind, AttachmentRequiredness, MediaCache,
    MediaError, MediaPolicy, NormalizedAttachment, ResourceDownloader, SdkResourceDownloader,
    normalize_attachments, safe_extension_for_mime, to_prompt_attachments,
};
pub use meeting::{
    ImReplyTarget, MeetingApi, MeetingConfig, MeetingHandle, MeetingHost, MeetingManager,
    MeetingPush, MeetingPushHealth, MeetingSessionStatus, RestMeetingApi, can_run_meeting_command,
    config_from_profile, describe_meeting_error, meeting_enabled, parse_meeting_push,
};
pub use owner::{
    OwnerGate, OwnerRefreshState, OwnerSnapshot, OwnerSource, RestOwnerSource,
    can_run_admin_command, parse_owner_id,
};
pub use pending::{PendingQueue, PushOutcome, QueueLimits};
pub use pending_store::{DEFAULT_PENDING_TTL, LoadedPending, PendingLoadStats, PendingStore};
pub use permissions::{AccessMode, ClaudePermissionMode, RunPermissions};
pub use run::{Bridge, scope_key};
pub use run_limit::{MAX_CONCURRENT_RUNS, RunLimiter, RunPermit};
pub use session_settings::{
    EffectiveSessionSettings, MigrateReport, ProjectConflict, SettingsSources,
    migrate_legacy_state, profile_default_workspace, resolve_effective_settings,
};
pub use text_render::{TextFormat, TextRenderOptions, mask_emails, render_text};
pub use transport::{BridgeStream, BridgeTransport, ReactionTransport, StreamTarget};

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
