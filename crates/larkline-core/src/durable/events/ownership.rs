//! Session / agent-session / turn ownership validation for the event pipeline.
//!
//! Adapters are expected to register the entities they create. The ingestor
//! rejects envelopes whose identifiers are unknown or belong to another
//! session before any sequence number is allocated or any event is persisted.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use larkline_kernel::domain::agent_event::{AgentEvent, AgentEventEnvelope};
use larkline_kernel::domain::ids::{AgentSessionRecordId, SessionId, TurnId};

/// Why an event envelope failed ownership validation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OwnershipViolation {
    #[error("unknown agent session {0}")]
    UnknownAgentSession(AgentSessionRecordId),
    #[error("agent session {agent_session_id} is not owned by session {session_id}")]
    SessionMismatch {
        session_id: SessionId,
        agent_session_id: AgentSessionRecordId,
    },
    #[error("unknown turn {0}")]
    UnknownTurn(TurnId),
    #[error(
        "turn {turn_id} is not owned by session {session_id} / agent session {agent_session_id}"
    )]
    TurnMismatch {
        turn_id: TurnId,
        session_id: SessionId,
        agent_session_id: AgentSessionRecordId,
    },
    #[error("interaction request ownership does not match the event envelope")]
    InteractionOwnershipMismatch,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TurnOwner {
    session_id: SessionId,
    agent_session_id: AgentSessionRecordId,
}

#[derive(Debug, Default)]
struct OwnershipState {
    agents: HashMap<AgentSessionRecordId, SessionId>,
    turns: HashMap<TurnId, TurnOwner>,
}

/// Shared registry used by the ingestor to validate event ownership.
#[derive(Debug, Clone, Default)]
pub struct EventOwnership {
    inner: Arc<RwLock<OwnershipState>>,
}

impl EventOwnership {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers an agent session as owned by a Larkline session.
    pub fn register_session(&self, session_id: SessionId, agent_session_id: AgentSessionRecordId) {
        const MAX_AGENT_SESSIONS: usize = 512;
        let mut state = self.inner.write().expect("ownership lock poisoned");
        if state.agents.len() >= MAX_AGENT_SESSIONS && !state.agents.contains_key(&agent_session_id)
        {
            // Evict agent sessions that currently have no live turns.
            let active_agents: std::collections::HashSet<AgentSessionRecordId> = state
                .turns
                .values()
                .map(|owner| owner.agent_session_id.clone())
                .collect();
            state.agents.retain(|id, _| active_agents.contains(id));
        }
        state.agents.insert(agent_session_id, session_id);
    }

    /// Registers a turn owned by a previously registered session/agent pair.
    pub fn register_turn(
        &self,
        turn_id: TurnId,
        session_id: SessionId,
        agent_session_id: AgentSessionRecordId,
    ) -> Result<(), OwnershipViolation> {
        let mut state = self.inner.write().expect("ownership lock poisoned");
        validate_session_locked(&state, &session_id, &agent_session_id)?;
        state.turns.insert(
            turn_id,
            TurnOwner {
                session_id,
                agent_session_id,
            },
        );
        Ok(())
    }

    /// Removes an agent session and every turn owned by it.
    pub fn remove_agent_session(&self, agent_session_id: &AgentSessionRecordId) {
        let mut state = self.inner.write().expect("ownership lock poisoned");
        state.agents.remove(agent_session_id);
        state
            .turns
            .retain(|_, owner| &owner.agent_session_id != agent_session_id);
    }

    /// Removes a finished turn from the registry.
    pub fn remove_turn(&self, turn_id: &TurnId) {
        self.inner
            .write()
            .expect("ownership lock poisoned")
            .turns
            .remove(turn_id);
    }

    /// Validates all session, agent-session and turn identifiers carried by
    /// the envelope and any nested interaction request.
    pub fn validate(&self, envelope: &AgentEventEnvelope) -> Result<(), OwnershipViolation> {
        let state = self.inner.read().expect("ownership lock poisoned");
        validate_session_locked(&state, &envelope.session_id, &envelope.agent_session_id)?;

        if let Some(turn_id) = &envelope.turn_id {
            validate_turn_locked(
                &state,
                turn_id,
                &envelope.session_id,
                &envelope.agent_session_id,
            )?;
        }

        match &envelope.event {
            AgentEvent::PermissionRequested { request } => {
                validate_interaction_locked(
                    &state,
                    envelope,
                    &request.session_id,
                    &request.agent_session_id,
                    &request.turn_id,
                )?;
            }
            AgentEvent::QuestionRequested { request } => {
                validate_interaction_locked(
                    &state,
                    envelope,
                    &request.session_id,
                    &request.agent_session_id,
                    &request.turn_id,
                )?;
            }
            _ => {}
        }
        Ok(())
    }
}

fn validate_session_locked(
    state: &OwnershipState,
    session_id: &SessionId,
    agent_session_id: &AgentSessionRecordId,
) -> Result<(), OwnershipViolation> {
    let Some(owner) = state.agents.get(agent_session_id) else {
        return Err(OwnershipViolation::UnknownAgentSession(
            agent_session_id.clone(),
        ));
    };
    if owner != session_id {
        return Err(OwnershipViolation::SessionMismatch {
            session_id: session_id.clone(),
            agent_session_id: agent_session_id.clone(),
        });
    }
    Ok(())
}

fn validate_turn_locked(
    state: &OwnershipState,
    turn_id: &TurnId,
    session_id: &SessionId,
    agent_session_id: &AgentSessionRecordId,
) -> Result<(), OwnershipViolation> {
    let Some(owner) = state.turns.get(turn_id) else {
        return Err(OwnershipViolation::UnknownTurn(turn_id.clone()));
    };
    if &owner.session_id != session_id || &owner.agent_session_id != agent_session_id {
        return Err(OwnershipViolation::TurnMismatch {
            turn_id: turn_id.clone(),
            session_id: session_id.clone(),
            agent_session_id: agent_session_id.clone(),
        });
    }
    Ok(())
}

fn validate_interaction_locked(
    state: &OwnershipState,
    envelope: &AgentEventEnvelope,
    request_session: &SessionId,
    request_agent: &AgentSessionRecordId,
    request_turn: &TurnId,
) -> Result<(), OwnershipViolation> {
    if request_session != &envelope.session_id
        || request_agent != &envelope.agent_session_id
        || envelope
            .turn_id
            .as_ref()
            .is_some_and(|turn| turn != request_turn)
    {
        return Err(OwnershipViolation::InteractionOwnershipMismatch);
    }
    validate_turn_locked(
        state,
        request_turn,
        &envelope.session_id,
        &envelope.agent_session_id,
    )
}
