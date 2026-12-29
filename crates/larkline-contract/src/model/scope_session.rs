//! Scope session domain model.

use std::collections::BTreeMap;

use larkline_kernel::config::ProviderId;
use serde::{Deserialize, Serialize};

/// Stored native session binding for one provider, independent from the
/// currently active provider's primary fields above.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AgentSessionSlot {
    pub session_id: String,
    pub cwd: String,
    pub updated_at: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SessionEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<ProviderId>,
    pub updated_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_timeout_minutes: Option<u64>,
    /// Per-provider native session bindings. Provider switching must not
    /// overwrite another provider's native session id.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub agent_sessions: BTreeMap<ProviderId, AgentSessionSlot>,
    /// Optional user-visible title for this scope's session (local metadata).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

impl SessionEntry {
    pub fn is_resumable(&self) -> bool {
        self.session_id.is_some() && self.cwd.is_some()
    }

    pub fn has_state(&self) -> bool {
        self.is_resumable()
            || self.idle_timeout_minutes.is_some()
            || self.agent_id.is_some()
            || !self.agent_sessions.is_empty()
            || self.title.is_some()
    }

    pub fn record_agent_session(
        &mut self,
        agent: ProviderId,
        session_id: impl Into<String>,
        cwd: impl Into<String>,
        updated_at: u64,
    ) {
        self.agent_sessions.insert(
            agent,
            AgentSessionSlot {
                session_id: session_id.into(),
                cwd: cwd.into(),
                updated_at,
            },
        );
    }

    pub fn resume_for_agent(&self, agent: ProviderId, cwd: &str) -> Option<&str> {
        if let Some(slot) = self.agent_sessions.get(&agent)
            && slot.cwd == cwd
        {
            return Some(slot.session_id.as_str());
        }
        (self.agent_id == Some(agent) && self.cwd.as_deref() == Some(cwd))
            .then_some(self.session_id.as_deref())
            .flatten()
    }
}

/// Aggregate view of one scope's effective context state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScopeSession {
    pub scope: String,
    pub session_id: Option<String>,
    pub cwd: Option<String>,
    pub project_name: Option<String>,
    pub agent: Option<ProviderId>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub idle_timeout_minutes: Option<u64>,
    pub generation: u64,
}
