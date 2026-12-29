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

use larkline_contract::ports::agent_driver::{AgentDriver, DriverContext};
use larkline_kernel::domain::{
    AgentCapabilities, AgentError, AgentErrorKind, AgentSessionRecordId, ProviderId,
    ProviderSnapshot, RuntimeHealth, RuntimeId, RuntimeKey, SessionId, TurnId, TurnStatus,
};

/// Per-runtime concurrency limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuntimeLimits {
    pub max_sessions: usize,
    pub max_active_turns: usize,
}

impl RuntimeLimits {
    pub fn new(max_sessions: usize, max_active_turns: usize) -> Self {
        Self {
            max_sessions: max_sessions.max(1),
            max_active_turns: max_active_turns.max(1),
        }
    }
}

impl Default for RuntimeLimits {
    fn default() -> Self {
        Self {
            max_sessions: 16,
            max_active_turns: 16,
        }
    }
}

/// Public snapshot of one registered runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeInfo {
    pub runtime_id: RuntimeId,
    pub key: RuntimeKey,
    pub limits: RuntimeLimits,
    pub alive: bool,
    pub shutting_down: bool,
    pub active_sessions: usize,
    pub active_turns: usize,
    pub version: Option<String>,
    pub last_error: Option<String>,
}

/// A turn interrupted by runtime exit/crash and parked in `Unknown`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterruptedTurn {
    pub runtime_id: RuntimeId,
    pub session_id: SessionId,
    pub turn_id: TurnId,
    pub status: TurnStatus,
    /// Always `false` for unknown turns: replay requires explicit operator
    /// reconciliation.
    pub replay_allowed: bool,
}

impl InterruptedTurn {
    fn unknown(runtime_id: RuntimeId, session_id: SessionId, turn_id: TurnId) -> Self {
        Self {
            runtime_id,
            session_id,
            turn_id,
            status: TurnStatus::Unknown,
            replay_allowed: false,
        }
    }
}

/// Notification delivered to subscribers when a runtime exits or shuts down.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessExitNotification {
    pub runtime_id: RuntimeId,
    pub key: RuntimeKey,
    pub error: Option<AgentError>,
    pub interrupted_turns: Vec<InterruptedTurn>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeNotification {
    ProcessExited(ProcessExitNotification),
    Shutdown(ProcessExitNotification),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeShutdownFailure {
    pub runtime_id: RuntimeId,
    pub error: AgentError,
}

/// Outcome of `shutdown_all`. Every runtime is attempted even if some fail.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ShutdownReport {
    pub total: usize,
    pub succeeded: Vec<RuntimeId>,
    pub failed: Vec<RuntimeShutdownFailure>,
    pub interrupted_turns: Vec<InterruptedTurn>,
}

impl ShutdownReport {
    pub fn is_ok(&self) -> bool {
        self.failed.is_empty()
    }
}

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

    // ------------------------------------------------------------------
    // Provider snapshot / capability cache
    // ------------------------------------------------------------------

    /// Refresh and cache a provider/capability snapshot for one runtime
    /// instance. The snapshot is keyed by runtime id (which itself contains a
    /// unique runtime process identity) and stores the provider version in
    /// runtime health.
    pub async fn refresh_provider_snapshot(
        &self,
        runtime_id: &RuntimeId,
        context: &DriverContext,
    ) -> Result<ProviderSnapshot, AgentError> {
        let driver = {
            let state = self.lock_state();
            let entry = state
                .runtimes
                .get(runtime_id)
                .ok_or_else(|| runtime_error(format!("unknown runtime `{runtime_id}`")))?;
            if !entry.alive || entry.shutting_down {
                return Err(runtime_error(format!(
                    "runtime `{runtime_id}` is not alive"
                )));
            }
            entry.driver.clone()
        };

        let descriptor = driver.describe().await?;
        let capabilities = driver.capabilities(context).await?;
        let snapshot = ProviderSnapshot {
            descriptor,
            capabilities,
        };

        let mut state = self.lock_state();
        let entry = state
            .runtimes
            .get_mut(runtime_id)
            .ok_or_else(|| runtime_error(format!("runtime `{runtime_id}` has exited")))?;
        if !entry.alive || entry.shutting_down {
            return Err(runtime_error(format!("runtime `{runtime_id}` has exited")));
        }
        entry.version = snapshot.descriptor.version.clone();
        state
            .snapshot_latest
            .insert(snapshot.descriptor.id.clone(), runtime_id.clone());
        state
            .snapshot_cached_at
            .insert(runtime_id.clone(), Utc::now());
        state.snapshots.insert(runtime_id.clone(), snapshot.clone());
        Ok(snapshot)
    }

    /// Store a pre-fetched snapshot (for example loaded from disk or produced
    /// by a probe).
    pub fn store_provider_snapshot(
        &self,
        runtime_id: &RuntimeId,
        snapshot: ProviderSnapshot,
    ) -> Result<(), AgentError> {
        let mut state = self.lock_state();
        let entry = state
            .runtimes
            .get_mut(runtime_id)
            .ok_or_else(|| runtime_error(format!("unknown runtime `{runtime_id}`")))?;
        entry.version = snapshot.descriptor.version.clone();
        state
            .snapshot_latest
            .insert(snapshot.descriptor.id.clone(), runtime_id.clone());
        state
            .snapshot_cached_at
            .insert(runtime_id.clone(), Utc::now());
        state.snapshots.insert(runtime_id.clone(), snapshot);
        Ok(())
    }

    pub fn provider_snapshot(&self, runtime_id: &RuntimeId) -> Option<ProviderSnapshot> {
        self.lock_state().snapshots.get(runtime_id).cloned()
    }

    pub fn latest_provider_snapshot(&self, provider_id: &ProviderId) -> Option<ProviderSnapshot> {
        let state = self.lock_state();
        let runtime_id = state.snapshot_latest.get(provider_id)?;
        state.snapshots.get(runtime_id).cloned()
    }

    /// Age in seconds of the most recent cached provider snapshot.
    pub fn latest_snapshot_age_secs(&self, provider_id: &ProviderId) -> Option<i64> {
        let state = self.lock_state();
        let runtime_id = state.snapshot_latest.get(provider_id)?;
        let cached_at = state.snapshot_cached_at.get(runtime_id)?;
        Some((Utc::now() - *cached_at).num_seconds().max(0))
    }

    pub fn provider_capabilities(&self, runtime_id: &RuntimeId) -> Option<AgentCapabilities> {
        self.provider_snapshot(runtime_id)
            .map(|snapshot| snapshot.capabilities)
    }

    pub fn provider_capabilities_for(&self, provider_id: &ProviderId) -> Option<AgentCapabilities> {
        self.latest_provider_snapshot(provider_id)
            .map(|snapshot| snapshot.capabilities)
    }

    /// Invalidate the cached snapshot for one runtime.
    pub fn invalidate_runtime_snapshot(&self, runtime_id: &RuntimeId) -> bool {
        let mut state = self.lock_state();
        let Some(removed) = state.snapshots.remove(runtime_id) else {
            return false;
        };
        state.snapshot_cached_at.remove(runtime_id);
        if state.snapshot_latest.get(&removed.descriptor.id) == Some(runtime_id) {
            let replacement = state
                .snapshots
                .iter()
                .find(|(_, snapshot)| snapshot.descriptor.id == removed.descriptor.id)
                .map(|(id, _)| id.clone());
            match replacement {
                Some(id) => {
                    state.snapshot_latest.insert(removed.descriptor.id, id);
                }
                None => {
                    state.snapshot_latest.remove(&removed.descriptor.id);
                }
            }
        }
        true
    }

    /// Invalidate every cached snapshot for a provider.
    pub fn invalidate_provider_snapshots(&self, provider_id: &ProviderId) -> usize {
        let mut state = self.lock_state();
        let runtime_ids: Vec<RuntimeId> = state
            .snapshots
            .iter()
            .filter(|(_, snapshot)| &snapshot.descriptor.id == provider_id)
            .map(|(id, _)| id.clone())
            .collect();
        for runtime_id in &runtime_ids {
            state.snapshots.remove(runtime_id);
            state.snapshot_cached_at.remove(runtime_id);
        }
        if state
            .snapshot_latest
            .get(provider_id)
            .is_some_and(|id| runtime_ids.contains(id))
        {
            state.snapshot_latest.remove(provider_id);
        }
        runtime_ids.len()
    }

    /// Invalidate cached snapshots for one provider matching `version`.
    pub fn invalidate_snapshots_by_version(
        &self,
        provider_id: &ProviderId,
        version: &str,
    ) -> usize {
        let mut state = self.lock_state();
        let runtime_ids: Vec<RuntimeId> = state
            .snapshots
            .iter()
            .filter(|(_, snapshot)| {
                &snapshot.descriptor.id == provider_id
                    && snapshot.descriptor.version.as_deref() == Some(version)
            })
            .map(|(id, _)| id.clone())
            .collect();
        for runtime_id in &runtime_ids {
            state.snapshots.remove(runtime_id);
            state.snapshot_cached_at.remove(runtime_id);
        }
        if state
            .snapshot_latest
            .get(provider_id)
            .is_some_and(|id| runtime_ids.contains(id))
        {
            state.snapshot_latest.remove(provider_id);
        }
        runtime_ids.len()
    }

    /// Invalidate a runtime snapshot only when an observed provider version
    /// differs from the cached descriptor version. Returns `true` if the cache
    /// entry was removed.
    pub fn invalidate_snapshot_if_version_changed(
        &self,
        runtime_id: &RuntimeId,
        observed_version: Option<&str>,
    ) -> bool {
        let cached_version = {
            let state = self.lock_state();
            let Some(snapshot) = state.snapshots.get(runtime_id) else {
                return false;
            };
            snapshot.descriptor.version.clone()
        };
        if cached_version.as_deref() == observed_version {
            return false;
        }
        self.invalidate_runtime_snapshot(runtime_id)
    }
}

fn runtime_error(message: impl Into<String>) -> AgentError {
    AgentError::with_kind(AgentErrorKind::InvalidState, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    use crate::fake_driver::{FakeAgentDriver, FakeTurnScript, RecordingEventSink};

    fn key(profile: &str, provider: &str, workspace: &str, fingerprint: &str) -> RuntimeKey {
        RuntimeKey {
            profile_id: profile.into(),
            provider_id: provider.into(),
            workspace_id: workspace.into(),
            launch_fingerprint: fingerprint.to_string(),
        }
    }

    fn fake_driver() -> Arc<FakeAgentDriver> {
        Arc::new(FakeAgentDriver::new())
    }

    #[test]
    fn runtime_key_isolation_and_lookup() {
        let manager = AgentRuntimeManager::new();
        let key_a = key("p", "claude", "w1", "fp");
        let key_b = key("p", "claude", "w2", "fp");
        let id_a = manager
            .register_runtime(key_a.clone(), fake_driver())
            .unwrap();
        let id_b = manager
            .register_runtime(key_b.clone(), fake_driver())
            .unwrap();
        assert_ne!(id_a, id_b);
        assert_eq!(manager.runtime_id_for_key(&key_a), Some(id_a.clone()));
        assert_eq!(manager.runtime_id_for_key(&key_b), Some(id_b.clone()));
        assert_eq!(
            manager
                .register_runtime(key_a.clone(), fake_driver())
                .unwrap(),
            id_a,
            "same runtime key reuses the runtime id"
        );
        assert_eq!(manager.runtime_ids().len(), 2);
        assert_eq!(manager.runtime_key(&id_a), Some(key_a));
        assert!(manager.health(&id_a).unwrap().process_alive);
    }

    #[test]
    fn crashed_runtime_is_replaced_for_same_key_without_forgetting_unknown_turns() {
        let manager = AgentRuntimeManager::new();
        let key = key("p", "claude", "w1", "fp");
        let first = manager
            .register_runtime(key.clone(), fake_driver())
            .unwrap();
        let session = SessionId::from("s1");
        manager.acquire_session(&first, &session).unwrap();
        let turn = TurnId::from("t1");
        manager.register_turn(&first, &session, &turn).unwrap();
        manager.notify_process_exit(&first, None).unwrap();
        assert!(!manager.is_runtime_alive(&first));

        let replacement = manager
            .register_runtime(key.clone(), fake_driver())
            .unwrap();
        assert_ne!(replacement, first, "dead runtime must not be reused");
        assert_eq!(manager.runtime_id_for_key(&key), Some(replacement.clone()));
        assert!(manager.is_runtime_alive(&replacement));
        assert!(manager.is_unknown_turn(&turn));
        assert!(!manager.can_replay_turn(&turn));
    }

    #[test]
    fn session_and_turn_limits_are_enforced_per_runtime() {
        let manager = AgentRuntimeManager::new();
        let key_a = key("p", "claude", "w", "a");
        let key_b = key("p", "claude", "w", "b");
        let id_a = manager
            .register_runtime_with_limits(key_a, fake_driver(), RuntimeLimits::new(1, 1))
            .unwrap();
        let id_b = manager
            .register_runtime_with_limits(key_b, fake_driver(), RuntimeLimits::new(1, 1))
            .unwrap();

        let s1 = SessionId::from("s1");
        let s2 = SessionId::from("s2");
        manager.acquire_session(&id_a, &s1).unwrap();
        assert!(manager.acquire_session(&id_a, &s1).is_ok(), "idempotent");
        assert!(manager.acquire_session(&id_a, &s2).is_err());
        // A different runtime has its own quota and cannot take another
        // runtime's session.
        assert!(manager.acquire_session(&id_b, &s1).is_err());
        manager.acquire_session(&id_b, &s2).unwrap();

        let t1 = TurnId::from("t1");
        let t2 = TurnId::from("t2");
        manager.register_turn(&id_a, &s1, &t1).unwrap();
        assert!(
            manager.register_turn(&id_a, &s1, &t2).is_err(),
            "turn limit"
        );
        assert!(
            manager.register_turn(&id_b, &s2, &t1).is_err(),
            "turn ids are globally unique"
        );
        manager.register_turn(&id_b, &s2, &t2).unwrap();
        manager
            .complete_turn(&id_a, &t1, TurnStatus::Completed)
            .unwrap();
        let t3 = TurnId::from("t3");
        manager.register_turn(&id_a, &s1, &t3).unwrap();
        assert_eq!(manager.active_turn_count(&id_a), 1);
        manager.release_session(&id_a, &s1).unwrap();
        assert_eq!(manager.active_session_count(&id_a), 0);
        manager.acquire_session(&id_a, &s1).unwrap();
        assert_eq!(manager.active_session_count(&id_a), 1);
    }

    #[test]
    fn completion_requires_terminal_status() {
        let manager = AgentRuntimeManager::new();
        let id = manager
            .register_runtime(key("p", "claude", "w", "fp"), fake_driver())
            .unwrap();
        let session = SessionId::from("s");
        let turn = TurnId::from("t");
        manager.acquire_session(&id, &session).unwrap();
        manager.register_turn(&id, &session, &turn).unwrap();
        assert!(
            manager
                .complete_turn(&id, &turn, TurnStatus::Running)
                .is_err()
        );
        manager
            .complete_turn(&id, &turn, TurnStatus::Cancelled)
            .unwrap();
        assert!(!manager.is_turn_active(&turn));
        assert!(!manager.is_unknown_turn(&turn));
        assert!(manager.can_replay_turn(&turn));
    }

    #[tokio::test]
    async fn exit_marks_turns_unknown_and_blocks_replay_until_reconciled() {
        let manager = AgentRuntimeManager::new();
        let mut receiver = manager.subscribe();
        let id = manager
            .register_runtime(key("p", "claude", "w", "fp"), fake_driver())
            .unwrap();
        let session = SessionId::from("s");
        let turn = TurnId::from("t");
        manager.acquire_session(&id, &session).unwrap();
        manager.register_turn(&id, &session, &turn).unwrap();
        let mut info = manager.runtime_info(&id).unwrap();
        assert_eq!(info.active_sessions, 1);
        assert_eq!(info.active_turns, 1);

        let notification = manager
            .notify_process_exit(
                &id,
                Some(AgentError::with_kind(AgentErrorKind::ProcessExited, "boom")),
            )
            .unwrap();
        assert_eq!(notification.interrupted_turns.len(), 1);
        assert_eq!(notification.interrupted_turns[0].turn_id, turn);
        assert_eq!(
            notification.interrupted_turns[0].status,
            TurnStatus::Unknown
        );
        assert!(!notification.interrupted_turns[0].replay_allowed);
        assert!(manager.is_unknown_turn(&turn));
        assert!(!manager.can_replay_turn(&turn));
        assert!(manager.register_turn(&id, &session, &turn).is_err());

        let received = match receiver.try_recv().unwrap() {
            RuntimeNotification::ProcessExited(event) => event,
            other => panic!("unexpected notification: {other:?}"),
        };
        assert_eq!(received.runtime_id, id);
        assert_eq!(received.interrupted_turns.len(), 1);

        info = manager.runtime_info(&id).unwrap();
        assert!(!info.alive);
        assert_eq!(info.active_sessions, 0);
        assert_eq!(info.active_turns, 0);
        assert_eq!(info.last_error.as_deref(), Some("boom"));
        // Unknown turns stay in the blocked set even on a new runtime key.
        assert_eq!(manager.unknown_turns().len(), 1);
        manager
            .complete_turn(&id, &turn, TurnStatus::Unknown)
            .unwrap_err();
        assert!(receiver.try_recv().is_err());
    }

    #[tokio::test]
    async fn crash_marks_unknown_and_notifies_subscribers() {
        let manager = AgentRuntimeManager::new();
        let mut receiver = manager.subscribe();
        let id = manager
            .register_runtime(key("p", "claude", "w", "fp"), fake_driver())
            .unwrap();
        let session = SessionId::from("s");
        let turn = TurnId::from("t");
        manager.acquire_session(&id, &session).unwrap();
        manager.register_turn(&id, &session, &turn).unwrap();
        let notification = manager
            .notify_process_exit(
                &id,
                Some(AgentError::with_kind(
                    AgentErrorKind::ProcessExited,
                    "crash",
                )),
            )
            .unwrap();
        assert_eq!(notification.interrupted_turns.len(), 1);
        match receiver.try_recv().unwrap() {
            RuntimeNotification::ProcessExited(event) => {
                assert_eq!(event.runtime_id, id);
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[tokio::test]
    async fn shutdown_all_attempts_every_runtime_and_records_outcomes() {
        let manager = AgentRuntimeManager::new();
        let id_a = manager
            .register_runtime(key("p", "claude", "w", "a"), fake_driver())
            .unwrap();
        let id_b = manager
            .register_runtime(key("p", "claude", "w", "b"), fake_driver())
            .unwrap();
        let session = SessionId::from("s");
        let turn = TurnId::from("t");
        manager.acquire_session(&id_a, &session).unwrap();
        manager.register_turn(&id_a, &session, &turn).unwrap();

        let report = manager.shutdown_all().await;
        assert_eq!(report.total, 2);
        assert!(report.is_ok());
        assert_eq!(report.succeeded.len(), 2);
        assert_eq!(report.interrupted_turns.len(), 1);
        assert!(manager.is_shutting_down());
        assert!(
            manager
                .register_runtime(key("p", "claude", "w", "c"), fake_driver())
                .is_err()
        );
        assert!(!manager.is_runtime_alive(&id_a));
        assert!(!manager.is_runtime_alive(&id_b));
        assert!(manager.health(&id_a).is_some());
        assert!(!manager.health(&id_a).unwrap().process_alive);
    }

    #[tokio::test]
    async fn provider_snapshots_cache_tracks_runtime_and_version() {
        let manager = AgentRuntimeManager::new();
        let id_a = manager
            .register_runtime(key("p", "fake", "w", "a"), fake_driver())
            .unwrap();
        let id_b = manager
            .register_runtime(key("p", "fake", "w", "b"), fake_driver())
            .unwrap();
        let context = DriverContext {
            profile_id: "p".into(),
            conversation_id: "c".into(),
            session_id: "s".into(),
            workspace_id: "w".into(),
            cwd: std::env::temp_dir(),
        };
        let snapshot = manager
            .refresh_provider_snapshot(&id_a, &context)
            .await
            .unwrap();
        assert_eq!(snapshot.descriptor.id, ProviderId::from("fake"));
        assert!(manager.provider_snapshot(&id_a).is_some());
        assert_eq!(
            manager.latest_provider_snapshot(&snapshot.descriptor.id),
            Some(snapshot.clone())
        );
        assert!(
            manager
                .latest_snapshot_age_secs(&snapshot.descriptor.id)
                .is_some()
        );
        assert_eq!(
            manager.provider_capabilities_for(&snapshot.descriptor.id),
            Some(snapshot.capabilities.clone())
        );
        assert_eq!(
            manager.runtime_info(&id_a).unwrap().version,
            snapshot.descriptor.version
        );

        // Runtime-scoped invalidation doesn't touch other runtimes.
        let snapshot_b = manager
            .refresh_provider_snapshot(&id_b, &context)
            .await
            .unwrap();
        assert!(manager.invalidate_runtime_snapshot(&id_a));
        assert!(manager.provider_snapshot(&id_a).is_none());
        assert_eq!(manager.provider_snapshot(&id_b), Some(snapshot_b.clone()));

        // Version-scoped invalidation matches the descriptor version.
        let mut versioned = snapshot_b.clone();
        versioned.descriptor.version = Some("1.2.3".into());
        manager.store_provider_snapshot(&id_b, versioned).unwrap();
        assert_eq!(
            manager.invalidate_snapshots_by_version(&snapshot.descriptor.id, "1.2.3"),
            1
        );
        assert!(manager.provider_snapshot(&id_b).is_none());

        let stored = snapshot.clone();
        manager.store_provider_snapshot(&id_b, stored).unwrap();
        assert!(
            !manager.invalidate_snapshot_if_version_changed(
                &id_b,
                snapshot.descriptor.version.as_deref()
            )
        );
        assert!(manager.invalidate_snapshot_if_version_changed(&id_b, Some("9.9.9")));
        assert!(manager.provider_snapshot(&id_b).is_none());
    }

    #[tokio::test]
    async fn exit_invalidates_cached_snapshot() {
        let manager = AgentRuntimeManager::new();
        let id = manager
            .register_runtime(key("p", "fake", "w", "a"), fake_driver())
            .unwrap();
        let context = DriverContext {
            profile_id: "p".into(),
            conversation_id: "c".into(),
            session_id: "s".into(),
            workspace_id: "w".into(),
            cwd: std::env::temp_dir(),
        };
        manager
            .refresh_provider_snapshot(&id, &context)
            .await
            .unwrap();
        assert!(manager.provider_snapshot(&id).is_some());
        manager.notify_process_exit(&id, None).unwrap();
        assert!(manager.provider_snapshot(&id).is_none());
        assert!(
            manager
                .latest_provider_snapshot(&ProviderId::from("fake"))
                .is_none()
        );
    }

    #[tokio::test]
    async fn manager_integrates_fake_driver_turn_lifecycle() {
        let manager = AgentRuntimeManager::new();
        let driver = fake_driver();
        let id = manager
            .register_runtime(key("p", "fake", "w", "fp"), driver.clone())
            .unwrap();
        let session = SessionId::from("s");
        let turn = TurnId::from("t");
        manager.acquire_session(&id, &session).unwrap();
        manager.register_turn(&id, &session, &turn).unwrap();
        let sink = Arc::new(RecordingEventSink::default());
        let mut script = FakeTurnScript::new().delay(Duration::from_millis(10));
        script.steps.push(crate::fake_driver::FakeStep::Emit(
            larkline_kernel::domain::agent_event::AgentEvent::TextDelta {
                message_id: None,
                text: "hi".into(),
            },
        ));
        driver.push_script(script);
        let _ = sink;
        manager
            .complete_turn(&id, &turn, TurnStatus::Completed)
            .unwrap();
        let report = manager.shutdown_all().await;
        assert!(report.is_ok());
    }

    #[tokio::test]
    async fn shutdown_all_is_idempotent() {
        let manager = AgentRuntimeManager::new();
        manager
            .register_runtime(key("p", "claude", "w", "a"), fake_driver())
            .unwrap();
        let first = manager.shutdown_all().await;
        assert_eq!(first.total, 1);
        let second = manager.shutdown_all().await;
        assert_eq!(second.total, 0);
    }
    #[test]
    fn end_session_releases_slot_and_parks_active_turns_unknown() {
        let manager = AgentRuntimeManager::new();
        let runtime_id = manager
            .register_runtime(key("p", "fake", "w", "fp"), fake_driver())
            .unwrap();
        let session = SessionId::from("session-end");
        let turn = TurnId::from("turn-end");
        manager.acquire_session(&runtime_id, &session).unwrap();
        manager.register_turn(&runtime_id, &session, &turn).unwrap();
        assert_eq!(manager.active_session_count(&runtime_id), 1);
        assert!(manager.is_turn_active(&turn));

        manager.end_session(&runtime_id, &session).unwrap();
        assert_eq!(manager.active_session_count(&runtime_id), 0);
        assert!(!manager.is_turn_active(&turn));
        assert!(manager.is_unknown_turn(&turn));
        assert!(!manager.can_replay_turn(&turn));
        // Idempotent second end.
        manager.end_session(&runtime_id, &session).unwrap();
    }
}
