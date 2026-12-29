//! Application ports implemented by platform adapters and injected by the CLI.

pub mod agent;
pub mod agent_driver;
pub mod callback;
pub mod cards;
pub use larkline_kernel::ports::{AtomicIdGenerator, Clock, IdGenerator, SystemClock, time};
pub mod chat;
pub mod connection;
pub mod cot;
pub mod durable;
pub mod media;
pub mod owner;
pub mod platform;
pub mod repositories;
pub mod task;
pub mod workspace;

pub use agent::{
    AgentRuntime, AgentRuntimeSnapshot, AgentSessionSummary, HeadlessAgentOutcome,
    HeadlessAgentRequest, SessionOperation, SessionOperationOutcome,
};
pub use agent_driver::{
    AgentDriver, AgentEventSink, AgentSessionHandle, ConfigSnapshot, DriverContext,
    ResumeSessionRequest, SendMessageRequest, SetConfigRequest, StartSessionRequest, TurnHandle,
};
pub use callback::{
    CallbackAuthPort, CallbackExpected, CallbackPayload, CallbackRejection, CallbackTokenPort,
    CallbackVerifier,
};
pub use cards::CardRenderer;
pub use chat::{ChatInfo, ChatProvisionError, ChatProvisioner};
pub use connection::ConnectionControl;
pub use cot::{CotPortError, CotTransportPort};
pub use durable::{
    AgentSessionRepository, ConversationRepository, EventRepository, InteractionRepository,
    OutboxRepository, RetentionPolicy, TurnRepository, WorkspaceRecordRepository,
};
pub use media::{
    MediaAttachmentKind, MediaDecision, MediaRequiredness, MediaResolverPort, NormalizedAttachment,
    to_prompt_attachments,
};
pub use owner::{AdminPolicy, OwnerDirectory, OwnerInfo};
pub use platform::{
    PlatformError, PlatformPort, PlatformStream, ReactionPort, StreamTarget, StreamUpdate,
};
pub use repositories::{
    KeystoreStatus, PendingRepository, ProfileRepository, ProjectRepository, RepositoryError,
    ScopeSettingsRepository, SessionRepository, WorkspaceRepository,
};
pub use task::{
    AgentTaskError, AgentTaskRunner, AgentTaskSpec, AgentTaskState, AgentTaskStatus,
    SharedTaskPlanner, TaskId, TaskPlanRequest, TaskPlanner,
};
pub use workspace::{WorktreeError, WorktreeManager};
