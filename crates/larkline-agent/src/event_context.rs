//! Pure context supplied to provider event translators.
//!
//! Translators turn provider wire frames into unified
//! [`larkline_kernel::domain::agent_event::AgentEvent`] values. Interaction
//! events need the logical Larkline session, agent-session record, turn and
//! provider ids, which are already known when a driver prepares a turn.

use larkline_i18n::{DisplayLocale, Localizer};
use larkline_kernel::domain::ids::{AgentSessionRecordId, ProviderId, SessionId, TurnId};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventContext {
    pub session_id: SessionId,
    pub agent_session_id: AgentSessionRecordId,
    pub turn_id: TurnId,
    pub provider_id: ProviderId,
    pub display_locale: DisplayLocale,
}

impl Default for EventContext {
    fn default() -> Self {
        Self {
            session_id: SessionId::new(""),
            agent_session_id: AgentSessionRecordId::new(""),
            turn_id: TurnId::new(""),
            provider_id: ProviderId::new(""),
            display_locale: DisplayLocale::default(),
        }
    }
}

impl EventContext {
    pub fn new(
        session_id: impl Into<SessionId>,
        agent_session_id: impl Into<AgentSessionRecordId>,
        turn_id: impl Into<TurnId>,
        provider_id: impl Into<ProviderId>,
    ) -> Self {
        Self {
            session_id: session_id.into(),
            agent_session_id: agent_session_id.into(),
            turn_id: turn_id.into(),
            provider_id: provider_id.into(),
            display_locale: DisplayLocale::default(),
        }
    }

    pub fn with_locale(mut self, display_locale: DisplayLocale) -> Self {
        self.display_locale = display_locale;
        self
    }

    pub fn localizer(&self) -> Localizer {
        Localizer::new(self.display_locale)
    }

    pub fn has_turn(&self) -> bool {
        !self.turn_id.as_str().is_empty()
    }
}

/// Truncate text for logs and replies while keeping char boundaries sane.
pub fn truncate_chars(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        return value.to_string();
    }
    let mut out: String = value.chars().take(max_chars).collect();
    out.push('…');
    out
}
