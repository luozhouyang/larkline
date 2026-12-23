//! Unified event pipeline: ingestion, aggregation and dispatch.
//!
//! ```text
//! AgentEventEnvelope
//!   -> EventIngestor (ownership, sequence, durable append, bounded channel)
//!   -> EventAggregator (fold into ConversationView)
//!   -> EventDispatcher (publish versioned snapshots to subscribers)
//! ```
//!
//! Nothing in this module knows about Feishu cards, ACP SDK types or
//! provider-native payloads beyond the opaque envelope field.

pub mod aggregator;
pub mod dispatcher;
pub mod ingestor;
pub mod legacy;
pub mod ownership;

pub use aggregator::{AggregateResult, EventAggregator};
pub use dispatcher::{DispatchReport, EventDispatcher, SubscriptionId, ViewSubscriber, ViewUpdate};
pub use ingestor::{
    BackpressureStatus, EventIngestor, EventPipelineError, IngestOutcome, is_critical_event,
};
pub use ownership::{EventOwnership, OwnershipViolation};
