//! Historical event mapper, now owned by Core so the application event
//! pipeline and legacy AgentRunner share one provider-neutral translation.

pub use larkline_core::application::events::legacy::{
    EventMapContext, EventMapper, legacy_response_is_allow, map_legacy_event,
};
