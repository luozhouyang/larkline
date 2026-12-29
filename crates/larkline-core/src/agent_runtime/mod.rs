//! Runtime orchestration: runtime identity, concurrency limits, health and
//! crash notification.
//!
//! An [`AgentRuntimeManager`] owns the lifecycle table for reusable provider
//! runtimes keyed by [`RuntimeKey`] (profile + provider + workspace + launch
//! fingerprint). It enforces per-runtime session/turn limits, caches
//! provider/capability snapshots, and marks in-flight turns `Unknown` when a
//! runtime exits or crashes. Unknown turns are never automatically replayed;
//! callers must inspect the exit notification and reconcile them explicitly.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, MutexGuard};

use chrono::{DateTime, Utc};
use tokio::sync::broadcast;

use larkline_contract::ports::agent_driver::AgentDriver;
use larkline_kernel::domain::{
    AgentError, AgentErrorKind, AgentSessionRecordId, ProviderId, ProviderSnapshot, RuntimeHealth,
    RuntimeId, RuntimeKey, SessionId, TurnId, TurnStatus,
};

mod managed;
mod types;
pub use managed::ManagedAgentRuntime;
pub use types::*;

struct RuntimeEntry {
    id: RuntimeId,
    key: RuntimeKey,
    driver: Arc<dyn AgentDriver>,
    limits: RuntimeLimits,
    alive: bool,
    shutting_down: bool,
    last_error: Option<String>,
    version: Option<String>,
    sessions: BTreeMap<SessionId, Option<AgentSessionRecordId>>,
    active_turns: BTreeMap<TurnId, SessionId>,
}

impl RuntimeEntry {
    fn new(
        id: RuntimeId,
        key: RuntimeKey,
        driver: Arc<dyn AgentDriver>,
        limits: RuntimeLimits,
    ) -> Self {
        Self {
            id,
            key,
            driver,
            limits,
            alive: true,
            shutting_down: false,
            last_error: None,
            version: None,
            sessions: BTreeMap::new(),
            active_turns: BTreeMap::new(),
        }
    }

    fn info(&self) -> RuntimeInfo {
        RuntimeInfo {
            runtime_id: self.id.clone(),
            key: self.key.clone(),
            limits: self.limits,
            alive: self.alive,
            shutting_down: self.shutting_down,
            active_sessions: self.sessions.len(),
            active_turns: self.active_turns.len(),
            version: self.version.clone(),
            last_error: self.last_error.clone(),
        }
    }

    fn health(&self) -> RuntimeHealth {
        RuntimeHealth {
            runtime_id: self.id.clone(),
            key: self.key.clone(),
            process_alive: self.alive && !self.shutting_down,
            active_sessions: self.sessions.len(),
            version: self.version.clone(),
            last_error: self.last_error.clone(),
        }
    }
}

#[derive(Default)]
struct ManagerState {
    runtimes: BTreeMap<RuntimeId, RuntimeEntry>,
    by_key: HashMap<RuntimeKey, RuntimeId>,
    /// Global session ownership prevents one logical session from being
    /// acquired by two runtimes (for example after a provider switch before
    /// the old session is released).
    session_owner: HashMap<SessionId, RuntimeId>,
    /// Global turn ownership and active-turn uniqueness.
    turn_owner: HashMap<TurnId, RuntimeId>,
    /// Turns parked in `Unknown` after a crash/exit. Kept even if the runtime
    /// entry is later reconciled so automatic replay remains blocked.
    unknown_turns: BTreeMap<TurnId, InterruptedTurn>,
    /// Cached provider/capability snapshots keyed by runtime instance.
    snapshots: BTreeMap<RuntimeId, ProviderSnapshot>,
    /// Most recent cached snapshot per provider id.
    snapshot_latest: BTreeMap<ProviderId, RuntimeId>,
    /// When each cached runtime snapshot was produced.
    snapshot_cached_at: BTreeMap<RuntimeId, DateTime<Utc>>,
    shutting_down: bool,
}

struct ManagerShared {
    state: Mutex<ManagerState>,
    notifications: broadcast::Sender<RuntimeNotification>,
}

/// Owns runtime registrations, limits, health and capability caches.
#[derive(Clone)]
pub struct AgentRuntimeManager {
    shared: Arc<ManagerShared>,
}

impl std::fmt::Debug for AgentRuntimeManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = self.lock_state();
        f.debug_struct("AgentRuntimeManager")
            .field("runtimes", &state.runtimes.len())
            .field("unknown_turns", &state.unknown_turns.len())
            .field("shutting_down", &state.shutting_down)
            .finish()
    }
}

impl Default for AgentRuntimeManager {
    fn default() -> Self {
        Self::new()
    }
}

impl AgentRuntimeManager {
    pub fn new() -> Self {
        let (notifications, _) = broadcast::channel(256);
        Self {
            shared: Arc::new(ManagerShared {
                state: Mutex::new(ManagerState::default()),
                notifications,
            }),
        }
    }

    fn lock_state(&self) -> MutexGuard<'_, ManagerState> {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Subscribe to runtime exit/shutdown notifications.
    pub fn subscribe(&self) -> broadcast::Receiver<RuntimeNotification> {
        self.shared.notifications.subscribe()
    }

    pub fn is_shutting_down(&self) -> bool {
        self.lock_state().shutting_down
    }

    // ------------------------------------------------------------------
    // Runtime registration and lookup
    // ------------------------------------------------------------------

    pub fn register_runtime(
        &self,
        key: RuntimeKey,
        driver: Arc<dyn AgentDriver>,
    ) -> Result<RuntimeId, AgentError> {
        self.register_runtime_with_limits(key, driver, RuntimeLimits::default())
    }

    /// Register a runtime for `key`, reusing the existing runtime id when the
    /// current runtime for that key is still alive. A crashed or shut-down
    /// runtime is replaced by a fresh id; the old entry is retained so its
    /// unknown-turn replay guards and crash diagnostics remain inspectable.
    pub fn register_runtime_with_limits(
        &self,
        key: RuntimeKey,
        driver: Arc<dyn AgentDriver>,
        limits: RuntimeLimits,
    ) -> Result<RuntimeId, AgentError> {
        let mut state = self.lock_state();
        if state.shutting_down {
            return Err(runtime_error("runtime manager is shutting down"));
        }
        if let Some(existing) = state.by_key.get(&key).cloned()
            && state
                .runtimes
                .get(&existing)
                .is_some_and(|entry| entry.alive && !entry.shutting_down)
        {
            return Ok(existing);
        }
        let runtime_id = RuntimeId::new(format!("runtime-{}", uuid::Uuid::new_v4()));
        state.runtimes.insert(
            runtime_id.clone(),
            RuntimeEntry::new(runtime_id.clone(), key.clone(), driver, limits),
        );
        state.by_key.insert(key, runtime_id.clone());
        Ok(runtime_id)
    }

    pub fn runtime_id_for_key(&self, key: &RuntimeKey) -> Option<RuntimeId> {
        self.lock_state().by_key.get(key).cloned()
    }

    pub fn runtime_key(&self, runtime_id: &RuntimeId) -> Option<RuntimeKey> {
        self.lock_state()
            .runtimes
            .get(runtime_id)
            .map(|entry| entry.key.clone())
    }

    pub fn driver(&self, runtime_id: &RuntimeId) -> Option<Arc<dyn AgentDriver>> {
        self.lock_state()
            .runtimes
            .get(runtime_id)
            .map(|entry| entry.driver.clone())
    }

    pub fn runtime_info(&self, runtime_id: &RuntimeId) -> Option<RuntimeInfo> {
        self.lock_state()
            .runtimes
            .get(runtime_id)
            .map(RuntimeEntry::info)
    }

    pub fn runtime_infos(&self) -> Vec<RuntimeInfo> {
        self.lock_state()
            .runtimes
            .values()
            .map(RuntimeEntry::info)
            .collect()
    }

    pub fn runtime_ids(&self) -> Vec<RuntimeId> {
        self.lock_state().runtimes.keys().cloned().collect()
    }

    pub fn is_runtime_alive(&self, runtime_id: &RuntimeId) -> bool {
        self.lock_state()
            .runtimes
            .get(runtime_id)
            .is_some_and(|entry| entry.alive && !entry.shutting_down)
    }

    // ------------------------------------------------------------------
    // Runtime health
    // ------------------------------------------------------------------

    pub fn health(&self, runtime_id: &RuntimeId) -> Option<RuntimeHealth> {
        self.lock_state()
            .runtimes
            .get(runtime_id)
            .map(RuntimeEntry::health)
    }

    pub fn health_snapshots(&self) -> Vec<RuntimeHealth> {
        self.lock_state()
            .runtimes
            .values()
            .map(RuntimeEntry::health)
            .collect()
    }

    pub fn health_for_key(&self, key: &RuntimeKey) -> Option<RuntimeHealth> {
        let state = self.lock_state();
        let runtime_id = state.by_key.get(key)?;
        state.runtimes.get(runtime_id).map(RuntimeEntry::health)
    }

    // ------------------------------------------------------------------
    // Session registration / bounded concurrency
    // ------------------------------------------------------------------

    pub fn acquire_session(
        &self,
        runtime_id: &RuntimeId,
        session_id: &SessionId,
    ) -> Result<(), AgentError> {
        let mut state = self.lock_state();
        if state.shutting_down {
            return Err(runtime_error("runtime manager is shutting down"));
        }
        if let Some(owner) = state.session_owner.get(session_id)
            && owner != runtime_id
        {
            return Err(runtime_error(format!(
                "session `{session_id}` is bound to runtime `{owner}`, not `{runtime_id}`"
            )));
        }
        let limit = {
            let entry = state
                .runtimes
                .get(runtime_id)
                .ok_or_else(|| runtime_error(format!("unknown runtime `{runtime_id}`")))?;
            if !entry.alive || entry.shutting_down {
                return Err(runtime_error(format!(
                    "runtime `{runtime_id}` is not alive"
                )));
            }
            if entry.sessions.contains_key(session_id) {
                return Ok(());
            }
            entry.limits.max_sessions
        };
        let count = state
            .runtimes
            .get(runtime_id)
            .map(|entry| entry.sessions.len())
            .unwrap_or(0);
        if count >= limit {
            return Err(runtime_error(format!(
                "runtime `{runtime_id}` session limit reached ({limit})"
            )));
        }
        state
            .runtimes
            .get_mut(runtime_id)
            .expect("runtime checked above")
            .sessions
            .insert(session_id.clone(), None);
        state
            .session_owner
            .insert(session_id.clone(), runtime_id.clone());
        Ok(())
    }

    pub fn release_session(
        &self,
        runtime_id: &RuntimeId,
        session_id: &SessionId,
    ) -> Result<(), AgentError> {
        let mut state = self.lock_state();
        let Some(entry) = state.runtimes.get_mut(runtime_id) else {
            return Err(runtime_error(format!("unknown runtime `{runtime_id}`")));
        };
        if entry.sessions.remove(session_id).is_none() {
            return Err(runtime_error(format!(
                "session `{session_id}` is not registered on runtime `{runtime_id}`"
            )));
        }
        if state.session_owner.get(session_id) == Some(runtime_id) {
            state.session_owner.remove(session_id);
        }
        Ok(())
    }

    /// End one logical session, releasing its slot and parking any still
    /// active turns in the replay-blocked `Unknown` set.
    ///
    /// Idempotent: ending an already removed session or an entry whose
    /// runtime has exited returns `Ok(())`.
    pub fn end_session(
        &self,
        runtime_id: &RuntimeId,
        session_id: &SessionId,
    ) -> Result<(), AgentError> {
        let mut state = self.lock_state();
        let active_turns = {
            let Some(entry) = state.runtimes.get_mut(runtime_id) else {
                return Ok(());
            };
            if entry.sessions.remove(session_id).is_none() {
                return Ok(());
            }
            let active_turns: Vec<TurnId> = entry
                .active_turns
                .iter()
                .filter(|(_, owner)| *owner == session_id)
                .map(|(turn_id, _)| turn_id.clone())
                .collect();
            active_turns
        };
        if state.session_owner.get(session_id) == Some(runtime_id) {
            state.session_owner.remove(session_id);
        }
        for turn_id in active_turns {
            if let Some(entry) = state.runtimes.get_mut(runtime_id) {
                entry.active_turns.remove(&turn_id);
            }
            if state.turn_owner.get(&turn_id) == Some(runtime_id) {
                state.turn_owner.remove(&turn_id);
            }
            state.unknown_turns.insert(
                turn_id.clone(),
                InterruptedTurn::unknown(runtime_id.clone(), session_id.clone(), turn_id),
            );
        }
        Ok(())
    }

    pub fn bind_agent_session(
        &self,
        runtime_id: &RuntimeId,
        session_id: &SessionId,
        agent_session_id: AgentSessionRecordId,
    ) -> Result<(), AgentError> {
        let mut state = self.lock_state();
        let entry = state
            .runtimes
            .get_mut(runtime_id)
            .ok_or_else(|| runtime_error(format!("unknown runtime `{runtime_id}`")))?;
        let session = entry.sessions.get_mut(session_id).ok_or_else(|| {
            runtime_error(format!(
                "session `{session_id}` is not registered on runtime `{runtime_id}`"
            ))
        })?;
        *session = Some(agent_session_id);
        Ok(())
    }

    pub fn bound_agent_session(
        &self,
        runtime_id: &RuntimeId,
        session_id: &SessionId,
    ) -> Option<AgentSessionRecordId> {
        self.lock_state()
            .runtimes
            .get(runtime_id)?
            .sessions
            .get(session_id)?
            .clone()
    }

    pub fn active_session_count(&self, runtime_id: &RuntimeId) -> usize {
        self.lock_state()
            .runtimes
            .get(runtime_id)
            .map(|entry| entry.sessions.len())
            .unwrap_or(0)
    }

    // ------------------------------------------------------------------
    // Turn tracking / bounded concurrency
    // ------------------------------------------------------------------

    pub fn register_turn(
        &self,
        runtime_id: &RuntimeId,
        session_id: &SessionId,
        turn_id: &TurnId,
    ) -> Result<(), AgentError> {
        let mut state = self.lock_state();
        if state.shutting_down {
            return Err(runtime_error("runtime manager is shutting down"));
        }
        if let Some(owner) = state.turn_owner.get(turn_id) {
            return Err(runtime_error(format!(
                "turn `{turn_id}` is already active on runtime `{owner}`"
            )));
        }
        if state.unknown_turns.contains_key(turn_id) {
            return Err(runtime_error(format!(
                "turn `{turn_id}` ended in an unknown state and must not be replayed automatically"
            )));
        }
        let limit = {
            let entry = state
                .runtimes
                .get(runtime_id)
                .ok_or_else(|| runtime_error(format!("unknown runtime `{runtime_id}`")))?;
            if !entry.alive || entry.shutting_down {
                return Err(runtime_error(format!(
                    "runtime `{runtime_id}` is not alive"
                )));
            }
            if !entry.sessions.contains_key(session_id) {
                return Err(runtime_error(format!(
                    "session `{session_id}` is not registered on runtime `{runtime_id}`"
                )));
            }
            if entry.active_turns.len() >= entry.limits.max_active_turns {
                return Err(runtime_error(format!(
                    "runtime `{runtime_id}` active turn limit reached ({})",
                    entry.limits.max_active_turns
                )));
            }
            entry.limits.max_active_turns
        };
        let _ = limit;
        state
            .runtimes
            .get_mut(runtime_id)
            .expect("runtime checked above")
            .active_turns
            .insert(turn_id.clone(), session_id.clone());
        state.turn_owner.insert(turn_id.clone(), runtime_id.clone());
        Ok(())
    }

    /// Finish an active turn. `Unknown` turns are parked in the replay-blocked
    /// set so recovery cannot accidentally resubmit their prompt.
    pub fn complete_turn(
        &self,
        runtime_id: &RuntimeId,
        turn_id: &TurnId,
        status: TurnStatus,
    ) -> Result<(), AgentError> {
        if !status.is_terminal() {
            return Err(runtime_error(format!(
                "turn completion requires a terminal status, got {status:?}"
            )));
        }
        let mut state = self.lock_state();
        let session_id = {
            let entry = state
                .runtimes
                .get_mut(runtime_id)
                .ok_or_else(|| runtime_error(format!("unknown runtime `{runtime_id}`")))?;
            entry.active_turns.remove(turn_id).ok_or_else(|| {
                runtime_error(format!(
                    "turn `{turn_id}` is not active on runtime `{runtime_id}`"
                ))
            })?
        };
        if state.turn_owner.get(turn_id) == Some(runtime_id) {
            state.turn_owner.remove(turn_id);
        }
        if status == TurnStatus::Unknown {
            state.unknown_turns.insert(
                turn_id.clone(),
                InterruptedTurn::unknown(runtime_id.clone(), session_id, turn_id.clone()),
            );
        }
        Ok(())
    }

    pub fn mark_turn_unknown(
        &self,
        runtime_id: &RuntimeId,
        turn_id: &TurnId,
    ) -> Result<(), AgentError> {
        self.complete_turn(runtime_id, turn_id, TurnStatus::Unknown)
    }

    pub fn active_turn_count(&self, runtime_id: &RuntimeId) -> usize {
        self.lock_state()
            .runtimes
            .get(runtime_id)
            .map(|entry| entry.active_turns.len())
            .unwrap_or(0)
    }

    pub fn active_turns(&self, runtime_id: &RuntimeId) -> Vec<TurnId> {
        self.lock_state()
            .runtimes
            .get(runtime_id)
            .map(|entry| entry.active_turns.keys().cloned().collect())
            .unwrap_or_default()
    }

    pub fn is_turn_active(&self, turn_id: &TurnId) -> bool {
        self.lock_state().turn_owner.contains_key(turn_id)
    }

    /// Whether a prompt for `turn_id` may be submitted/replayed.
    ///
    /// Active and unknown turns return `false`; only turns that never entered
    /// the unknown state are eligible.
    pub fn can_replay_turn(&self, turn_id: &TurnId) -> bool {
        let state = self.lock_state();
        !state.unknown_turns.contains_key(turn_id) && !state.turn_owner.contains_key(turn_id)
    }

    pub fn is_unknown_turn(&self, turn_id: &TurnId) -> bool {
        self.lock_state().unknown_turns.contains_key(turn_id)
    }

    pub fn unknown_turns(&self) -> Vec<InterruptedTurn> {
        self.lock_state().unknown_turns.values().cloned().collect()
    }

    // ------------------------------------------------------------------
    // Exit / crash notification and shutdown
    // ------------------------------------------------------------------

    /// Record a process crash/exit: mark the runtime dead, mark all active
    /// turns `Unknown` (never scheduled for automatic replay), clear session
    /// slots and broadcast the event.
    pub fn notify_process_exit(
        &self,
        runtime_id: &RuntimeId,
        error: Option<AgentError>,
    ) -> Result<ProcessExitNotification, AgentError> {
        let notification = {
            let mut state = self.lock_state();
            let notification = Self::mark_exited_locked(&mut state, runtime_id, error)?;
            let _ = self
                .shared
                .notifications
                .send(RuntimeNotification::ProcessExited(notification.clone()));
            notification
        };
        Ok(notification)
    }

    pub fn notify_process_exit_by_key(
        &self,
        key: &RuntimeKey,
        error: Option<AgentError>,
    ) -> Result<ProcessExitNotification, AgentError> {
        let runtime_id = self
            .runtime_id_for_key(key)
            .ok_or_else(|| runtime_error(format!("unknown runtime key `{key:?}`")))?;
        self.notify_process_exit(&runtime_id, error)
    }

    fn mark_exited_locked(
        state: &mut ManagerState,
        runtime_id: &RuntimeId,
        error: Option<AgentError>,
    ) -> Result<ProcessExitNotification, AgentError> {
        let (key, cleared_sessions, active) = {
            let entry = state
                .runtimes
                .get_mut(runtime_id)
                .ok_or_else(|| runtime_error(format!("unknown runtime `{runtime_id}`")))?;
            entry.alive = false;
            entry.shutting_down = false;
            if let Some(error) = &error {
                entry.last_error = Some(error.message.clone());
            }
            let cleared_sessions: Vec<SessionId> = entry.sessions.keys().cloned().collect();
            entry.sessions.clear();
            let active: Vec<(TurnId, SessionId)> = entry
                .active_turns
                .iter()
                .map(|(turn_id, session_id)| (turn_id.clone(), session_id.clone()))
                .collect();
            entry.active_turns.clear();
            (entry.key.clone(), cleared_sessions, active)
        };

        for session_id in cleared_sessions {
            if state.session_owner.get(&session_id) == Some(runtime_id) {
                state.session_owner.remove(&session_id);
            }
        }

        let mut interrupted_turns = Vec::with_capacity(active.len());
        for (turn_id, session_id) in active {
            if state.turn_owner.get(&turn_id) == Some(runtime_id) {
                state.turn_owner.remove(&turn_id);
            }
            let interrupted =
                InterruptedTurn::unknown(runtime_id.clone(), session_id, turn_id.clone());
            state.unknown_turns.insert(turn_id, interrupted.clone());
            interrupted_turns.push(interrupted);
        }

        // A dead runtime's cached capabilities belong to that process and must
        // not be handed out again.
        state.snapshots.remove(runtime_id);
        state.snapshot_cached_at.remove(runtime_id);
        if state.snapshot_latest.get(&key.provider_id) == Some(runtime_id) {
            let replacement = state
                .snapshots
                .iter()
                .find(|(_, snapshot)| snapshot.descriptor.id == key.provider_id)
                .map(|(id, _)| id.clone());
            match replacement {
                Some(id) => {
                    state.snapshot_latest.insert(key.provider_id.clone(), id);
                }
                None => {
                    state.snapshot_latest.remove(&key.provider_id);
                }
            }
        }

        Ok(ProcessExitNotification {
            runtime_id: runtime_id.clone(),
            key,
            error,
            interrupted_turns,
        })
    }

    async fn shutdown_one(
        &self,
        runtime_id: &RuntimeId,
    ) -> Result<ProcessExitNotification, AgentError> {
        let driver = {
            let mut state = self.lock_state();
            let entry = state
                .runtimes
                .get_mut(runtime_id)
                .ok_or_else(|| runtime_error(format!("unknown runtime `{runtime_id}`")))?;
            if entry.shutting_down {
                return Err(runtime_error(format!(
                    "runtime `{runtime_id}` is already shutting down"
                )));
            }
            entry.shutting_down = true;
            entry.driver.clone()
        };

        let result = driver.shutdown().await;
        let error = result.as_ref().err().cloned();
        let notification = {
            let mut state = self.lock_state();
            let notification = Self::mark_exited_locked(&mut state, runtime_id, error)?;
            let _ = self
                .shared
                .notifications
                .send(RuntimeNotification::Shutdown(notification.clone()));
            notification
        };
        match result {
            Ok(()) => Ok(notification),
            Err(error) => Err(error),
        }
    }

    /// Shut down one runtime and mark its in-flight turns `Unknown`.
    pub async fn shutdown_runtime(
        &self,
        runtime_id: &RuntimeId,
    ) -> Result<ProcessExitNotification, AgentError> {
        self.shutdown_one(runtime_id).await
    }

    /// Best-effort shutdown of every registered runtime. All drivers are
    /// attempted even if an earlier one fails.
    pub async fn shutdown_all(&self) -> ShutdownReport {
        let targets: Vec<(RuntimeId, Arc<dyn AgentDriver>)> = {
            let mut state = self.lock_state();
            state.shutting_down = true;
            state
                .runtimes
                .values_mut()
                .filter(|entry| entry.alive && !entry.shutting_down)
                .map(|entry| {
                    entry.shutting_down = true;
                    (entry.id.clone(), entry.driver.clone())
                })
                .collect()
        };

        let mut report = ShutdownReport {
            total: targets.len(),
            ..ShutdownReport::default()
        };

        for (runtime_id, driver) in targets {
            let result = driver.shutdown().await;
            let error = result.as_ref().err().cloned();
            let notification = {
                let mut state = self.lock_state();
                match Self::mark_exited_locked(&mut state, &runtime_id, error.clone()) {
                    Ok(notification) => {
                        let _ = self
                            .shared
                            .notifications
                            .send(RuntimeNotification::Shutdown(notification.clone()));
                        notification
                    }
                    Err(err) => {
                        report.failed.push(RuntimeShutdownFailure {
                            runtime_id: runtime_id.clone(),
                            error: err,
                        });
                        continue;
                    }
                }
            };
            report
                .interrupted_turns
                .extend(notification.interrupted_turns);
            match result {
                Ok(()) => report.succeeded.push(runtime_id),
                Err(error) => report
                    .failed
                    .push(RuntimeShutdownFailure { runtime_id, error }),
            }
        }

        report
    }
}

mod snapshots;

fn runtime_error(message: impl Into<String>) -> AgentError {
    AgentError::with_kind(AgentErrorKind::InvalidState, message)
}

#[cfg(test)]
mod tests;
