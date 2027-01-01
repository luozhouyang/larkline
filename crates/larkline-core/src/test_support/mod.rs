//! Test-only in-memory fakes and a lightweight runtime harness for core tests.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use serde_json::json;

use larkline_kernel::config::{ProfileConfig, ProviderId, RootConfig};
use larkline_kernel::domain::agent_event::AgentEventEnvelope;
use larkline_kernel::domain::capabilities::{AgentAvailability, AgentCapabilities};
use larkline_kernel::domain::message::InboundMessage;

use crate::chat::owner::OwnerGate;
use crate::chat::{CoreRuntime, CoreRuntimeDeps, RunLimiter};
use crate::durable::DurableRuntime;
use crate::durable::outbox::{OutboxTransport, OutboxTransportError};
use larkline_contract::model::cot::{CotCompleteReason, CotEvent, CotRef};
use larkline_contract::model::durable::{
    OutboxEntry, OutboxStatus, RecoverableTurn, StoredEvent, TurnOrigin,
};
use larkline_contract::model::pending::LoadedPending;
use larkline_contract::model::project::ProjectEntry;
use larkline_contract::model::scope_session::SessionEntry;
use larkline_contract::model::scope_settings::ScopeSettings;
use larkline_contract::ports::agent::{
    AgentError, AgentRuntime, AgentRuntimeSnapshot, AgentSessionSummary,
};
use larkline_contract::ports::agent_driver::AgentDriver;
use larkline_contract::ports::callback::{CallbackAuthPort, CallbackTokenPort};
use larkline_contract::ports::cards::CardRenderer;
use larkline_contract::ports::chat::{ChatInfo, ChatProvisionError, ChatProvisioner};
use larkline_contract::ports::cot::{CotPortError, CotTransportPort};
use larkline_contract::ports::durable::{
    AgentSessionRepository, CleanupReport, DurableMaintenancePort, DurableTransactionPort,
    EventRepository, EventWriteResult, InboundMessageRepository, InteractionRepository,
    InteractionWriteResult, OutboxRepository, TurnFinalizeResult, TurnRepository, TurnTransition,
};
use larkline_contract::ports::media::{MediaResolverPort, NormalizedAttachment};
use larkline_contract::ports::owner::{OwnerDirectory, OwnerInfo};
use larkline_contract::ports::platform::{
    PlatformError, PlatformPort, PlatformStream, ReactionPort, StreamTarget,
};
use larkline_contract::ports::repositories::{
    KeystoreStatus, PendingRepository, ProfileRepository, ProjectRepository, RepositoryError,
    ScopeSettingsRepository, SessionRepository, WorkspaceRepository,
};
use larkline_contract::presentation::cards::*;
use larkline_kernel::domain::card::RenderedCard as CoreRenderedCard;
use larkline_kernel::domain::ids::MessageId;
use larkline_kernel::domain::{
    AgentError as KernelAgentError, AgentSession, AgentSessionRecordId, EventId, InteractionId,
    InteractionResponse, InteractionStatus, PendingInteraction, SessionId, Turn, TurnId,
    TurnStatus,
};

mod durable;
pub use durable::*;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

fn validate_non_empty(kind: &str, key: &str) -> Result<(), RepositoryError> {
    if key.trim().is_empty() {
        return Err(RepositoryError::new(format!("invalid {kind}: {key:?}")));
    }
    Ok(())
}

fn path_string(path: &Path) -> Result<String, RepositoryError> {
    path.to_str()
        .map(str::to_string)
        .ok_or_else(|| RepositoryError::new("path is not valid UTF-8"))
}

// ---------------------------------------------------------------------------
// In-memory stores exposed through handles with the legacy lock().await shape.
// ---------------------------------------------------------------------------

#[derive(Default)]
pub struct TestSessionStore {
    data: BTreeMap<String, SessionEntry>,
    fail_save: bool,
}

impl TestSessionStore {
    fn save(&self) -> Result<(), RepositoryError> {
        if self.fail_save {
            Err(RepositoryError::new("injected session save failure"))
        } else {
            Ok(())
        }
    }

    pub fn entries(&self) -> &BTreeMap<String, SessionEntry> {
        &self.data
    }

    pub fn resume_for(&self, chat_id: &str, cwd: &str) -> Option<&str> {
        self.data
            .get(chat_id)
            .filter(|entry| entry.cwd.as_deref() == Some(cwd))
            .and_then(|entry| entry.session_id.as_deref())
    }

    pub fn resume_for_agent(&self, chat_id: &str, agent: ProviderId, cwd: &str) -> Option<&str> {
        self.data
            .get(chat_id)
            .and_then(|entry| entry.resume_for_agent(agent, cwd))
    }

    pub fn raw(&self, chat_id: &str) -> Option<&SessionEntry> {
        self.data.get(chat_id)
    }

    pub fn set(
        &mut self,
        chat_id: &str,
        session_id: &str,
        cwd: &str,
    ) -> Result<(), RepositoryError> {
        let existing = self.data.get(chat_id);
        let idle = existing.and_then(|entry| entry.idle_timeout_minutes);
        let agent_sessions = existing
            .map(|entry| entry.agent_sessions.clone())
            .unwrap_or_default();
        let title = existing.and_then(|entry| entry.title.clone());
        self.data.insert(
            chat_id.to_string(),
            SessionEntry {
                session_id: Some(session_id.to_string()),
                cwd: Some(cwd.to_string()),
                agent_id: None,
                updated_at: now_ms(),
                idle_timeout_minutes: idle,
                agent_sessions,
                title,
            },
        );
        self.save()
    }

    pub fn set_agent(
        &mut self,
        chat_id: &str,
        agent: ProviderId,
        session_id: &str,
        cwd: &str,
    ) -> Result<(), RepositoryError> {
        let existing = self.data.get(chat_id);
        let idle = existing.and_then(|entry| entry.idle_timeout_minutes);
        let mut agent_sessions = existing
            .map(|entry| entry.agent_sessions.clone())
            .unwrap_or_default();
        let title = existing.and_then(|entry| entry.title.clone());
        let now = now_ms();
        agent_sessions.insert(
            agent,
            larkline_contract::model::scope_session::AgentSessionSlot {
                session_id: session_id.to_string(),
                cwd: cwd.to_string(),
                updated_at: now,
            },
        );
        self.data.insert(
            chat_id.to_string(),
            SessionEntry {
                session_id: Some(session_id.to_string()),
                cwd: Some(cwd.to_string()),
                agent_id: Some(agent),
                updated_at: now,
                idle_timeout_minutes: idle,
                agent_sessions,
                title,
            },
        );
        self.save()
    }

    pub fn fill_legacy_agent(&mut self, fallback_agent: ProviderId) -> usize {
        let mut filled = 0;
        for entry in self.data.values_mut() {
            if entry.agent_id.is_none() {
                entry.agent_id = Some(fallback_agent);
                filled += 1;
            }
        }
        filled
    }

    pub fn migrate_legacy_agent(
        &mut self,
        fallback_agent: ProviderId,
    ) -> Result<usize, RepositoryError> {
        let filled = self.fill_legacy_agent(fallback_agent);
        if filled > 0 {
            self.save()?;
        }
        Ok(filled)
    }

    pub fn idle_timeout_minutes(&self, chat_id: &str) -> Option<u64> {
        self.data
            .get(chat_id)
            .and_then(|entry| entry.idle_timeout_minutes)
    }

    pub fn set_idle_timeout_minutes(
        &mut self,
        chat_id: &str,
        minutes: u64,
    ) -> Result<(), RepositoryError> {
        let minutes = minutes.min(120);
        let entry = self
            .data
            .entry(chat_id.to_string())
            .or_insert_with(|| SessionEntry {
                session_id: None,
                cwd: None,
                agent_id: None,
                updated_at: now_ms(),
                idle_timeout_minutes: None,
                ..Default::default()
            });
        entry.idle_timeout_minutes = Some(minutes);
        entry.updated_at = now_ms();
        self.save()
    }

    pub fn clear_idle_timeout_override(&mut self, chat_id: &str) -> Result<bool, RepositoryError> {
        let Some(entry) = self.data.get_mut(chat_id) else {
            return Ok(false);
        };
        if entry.idle_timeout_minutes.take().is_none() {
            return Ok(false);
        }
        entry.updated_at = now_ms();
        if !entry.has_state() {
            self.data.remove(chat_id);
        }
        self.save()?;
        Ok(true)
    }

    pub fn clear(&mut self, chat_id: &str) -> Result<(), RepositoryError> {
        match self.data.get(chat_id).cloned() {
            None => Ok(()),
            Some(entry)
                if entry.idle_timeout_minutes.is_some()
                    || entry.agent_id.is_some()
                    || entry.title.is_some() =>
            {
                let mut agent_sessions = entry.agent_sessions.clone();
                if let Some(agent) = entry.agent_id {
                    agent_sessions.remove(&agent);
                }
                self.data.insert(
                    chat_id.to_string(),
                    SessionEntry {
                        session_id: None,
                        cwd: None,
                        agent_id: entry.agent_id,
                        updated_at: now_ms(),
                        idle_timeout_minutes: entry.idle_timeout_minutes,
                        agent_sessions,
                        title: entry.title.clone(),
                    },
                );
                self.save()
            }
            Some(_) => {
                self.data.remove(chat_id);
                self.save()
            }
        }
    }

    pub fn set_title(&mut self, chat_id: &str, title: Option<&str>) -> Result<(), RepositoryError> {
        let cleaned = title
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
            .map(|value| value.chars().take(120).collect::<String>());
        match (cleaned, self.data.get_mut(chat_id)) {
            (Some(title), Some(entry)) => {
                entry.title = Some(title);
                entry.updated_at = now_ms();
                self.save()
            }
            (Some(title), None) => {
                self.data.insert(
                    chat_id.to_string(),
                    SessionEntry {
                        title: Some(title),
                        updated_at: now_ms(),
                        ..Default::default()
                    },
                );
                self.save()
            }
            (None, Some(entry)) => {
                if entry.title.take().is_none() {
                    return Ok(());
                }
                entry.updated_at = now_ms();
                if !entry.has_state() {
                    self.data.remove(chat_id);
                }
                self.save()
            }
            (None, None) => Ok(()),
        }
    }

    pub fn clear_all_sessions(&mut self, chat_id: &str) -> Result<(), RepositoryError> {
        let Some(entry) = self.data.get(chat_id) else {
            return Ok(());
        };
        let idle = entry.idle_timeout_minutes;
        if idle.is_some() {
            self.data.insert(
                chat_id.to_string(),
                SessionEntry {
                    idle_timeout_minutes: idle,
                    updated_at: now_ms(),
                    ..Default::default()
                },
            );
        } else {
            self.data.remove(chat_id);
        }
        self.save()
    }

    pub fn clear_agent(&mut self, chat_id: &str, agent: ProviderId) -> Result<(), RepositoryError> {
        let Some(mut entry) = self.data.get(chat_id).cloned() else {
            return Ok(());
        };
        let mut changed = entry.agent_sessions.remove(&agent).is_some();
        if entry.agent_id.as_ref() == Some(&agent)
            && (entry.session_id.is_some() || entry.cwd.is_some())
        {
            entry.session_id = None;
            entry.cwd = None;
            changed = true;
        }
        if !changed {
            return Ok(());
        }
        entry.updated_at = now_ms();
        if entry.has_state() {
            self.data.insert(chat_id.to_string(), entry);
        } else {
            self.data.remove(chat_id);
        }
        self.save()
    }
}

#[derive(Clone)]
pub struct TestSessionHandle(Arc<StdMutex<TestSessionStore>>);

impl Default for TestSessionHandle {
    fn default() -> Self {
        Self::new()
    }
}

impl TestSessionHandle {
    pub fn new() -> Self {
        Self(Arc::new(StdMutex::new(TestSessionStore::default())))
    }

    pub async fn lock(&self) -> std::sync::MutexGuard<'_, TestSessionStore> {
        self.0.lock().unwrap_or_else(|error| error.into_inner())
    }
}

struct TestSessionRepository(TestSessionHandle);

#[async_trait]
impl SessionRepository for TestSessionRepository {
    async fn raw(&self, scope: &str) -> Result<Option<SessionEntry>, RepositoryError> {
        Ok(self.0.lock().await.raw(scope).cloned())
    }

    async fn resume_for_agent(
        &self,
        scope: &str,
        agent: ProviderId,
        cwd: &str,
    ) -> Result<Option<String>, RepositoryError> {
        Ok(self
            .0
            .lock()
            .await
            .resume_for_agent(scope, agent, cwd)
            .map(str::to_string))
    }

    async fn entries(&self) -> Result<BTreeMap<String, SessionEntry>, RepositoryError> {
        Ok(self.0.lock().await.entries().clone())
    }

    async fn set(&self, scope: &str, session_id: &str, cwd: &str) -> Result<(), RepositoryError> {
        self.0.lock().await.set(scope, session_id, cwd)
    }

    async fn set_agent(
        &self,
        scope: &str,
        agent: ProviderId,
        session_id: &str,
        cwd: &str,
    ) -> Result<(), RepositoryError> {
        self.0.lock().await.set_agent(scope, agent, session_id, cwd)
    }

    async fn clear(&self, scope: &str) -> Result<(), RepositoryError> {
        self.0.lock().await.clear(scope)
    }

    async fn clear_agent(&self, scope: &str, agent: ProviderId) -> Result<(), RepositoryError> {
        self.0.lock().await.clear_agent(scope, agent)
    }

    async fn set_title(&self, scope: &str, title: Option<&str>) -> Result<(), RepositoryError> {
        self.0.lock().await.set_title(scope, title)
    }

    async fn clear_all_sessions(&self, scope: &str) -> Result<(), RepositoryError> {
        self.0.lock().await.clear_all_sessions(scope)
    }

    async fn idle_timeout_minutes(&self, scope: &str) -> Result<Option<u64>, RepositoryError> {
        Ok(self.0.lock().await.idle_timeout_minutes(scope))
    }

    async fn set_idle_timeout_minutes(
        &self,
        scope: &str,
        minutes: u64,
    ) -> Result<(), RepositoryError> {
        self.0.lock().await.set_idle_timeout_minutes(scope, minutes)
    }

    async fn clear_idle_timeout_override(&self, scope: &str) -> Result<bool, RepositoryError> {
        self.0.lock().await.clear_idle_timeout_override(scope)
    }

    async fn fill_legacy_agent(&self, fallback: ProviderId) -> Result<usize, RepositoryError> {
        let mut store = self.0.lock().await;
        let filled = store.fill_legacy_agent(fallback);
        if filled > 0 {
            store.save()?;
        }
        Ok(filled)
    }

    async fn migrate_legacy_agent(&self, fallback: ProviderId) -> Result<usize, RepositoryError> {
        self.0.lock().await.migrate_legacy_agent(fallback)
    }

    async fn save(&self) -> Result<(), RepositoryError> {
        self.0.lock().await.save()
    }
}

#[derive(Default)]
pub struct TestWorkspaceStore {
    default_dir: Option<String>,
    chats: BTreeMap<String, String>,
    named: BTreeMap<String, String>,
    fail_save: bool,
}

impl TestWorkspaceStore {
    fn save(&self) -> Result<(), RepositoryError> {
        if self.fail_save {
            Err(RepositoryError::new("injected workspace save failure"))
        } else {
            Ok(())
        }
    }

    pub fn set_default_dir(&mut self, dir: &Path) -> Result<(), RepositoryError> {
        self.default_dir = Some(path_string(dir)?);
        Ok(())
    }

    pub fn default_dir(&self) -> Option<&str> {
        self.default_dir.as_deref()
    }

    pub fn cwd_for(&self, chat_id: &str) -> Option<&str> {
        self.chats.get(chat_id).map(String::as_str)
    }

    pub fn set(&mut self, chat_id: &str, path: impl AsRef<Path>) -> Result<(), RepositoryError> {
        validate_non_empty("chat id", chat_id)?;
        let cwd = path_string(path.as_ref())?;
        self.chats.insert(chat_id.to_string(), cwd);
        self.save()
    }

    pub fn clear(&mut self, chat_id: &str) -> Result<bool, RepositoryError> {
        if self.chats.remove(chat_id).is_none() {
            return Ok(false);
        }
        self.save()?;
        Ok(true)
    }

    pub fn list_cwds(&self, prefix: Option<&str>) -> BTreeMap<String, String> {
        self.chats
            .iter()
            .filter(|(chat_id, _)| prefix.is_none_or(|p| chat_id.starts_with(p)))
            .map(|(chat_id, cwd)| (chat_id.clone(), cwd.clone()))
            .collect()
    }

    pub fn list_named(&self) -> BTreeMap<String, String> {
        self.named.clone()
    }

    pub fn get_named(&self, name: &str) -> Option<&str> {
        self.named.get(name).map(String::as_str)
    }

    pub fn save_named(
        &mut self,
        name: &str,
        path: impl AsRef<Path>,
    ) -> Result<(), RepositoryError> {
        validate_non_empty("workspace name", name)?;
        let cwd = path_string(path.as_ref())?;
        self.named.insert(name.to_string(), cwd);
        self.save()
    }

    pub fn remove_named(&mut self, name: &str) -> Result<bool, RepositoryError> {
        if self.named.remove(name).is_none() {
            return Ok(false);
        }
        self.save()?;
        Ok(true)
    }

    pub fn flush(&self) -> Result<(), RepositoryError> {
        self.save()
    }
}

#[derive(Clone)]
pub struct TestWorkspaceHandle(Arc<StdMutex<TestWorkspaceStore>>);

impl TestWorkspaceHandle {
    pub fn new(default_dir: impl AsRef<Path>) -> Self {
        let store = TestWorkspaceStore {
            default_dir: Some(path_string(default_dir.as_ref()).unwrap_or_default()),
            ..TestWorkspaceStore::default()
        };
        Self(Arc::new(StdMutex::new(store)))
    }

    pub async fn lock(&self) -> std::sync::MutexGuard<'_, TestWorkspaceStore> {
        self.0.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub fn fail_saves(&self, fail: bool) {
        self.0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .fail_save = fail;
    }
}

struct TestWorkspaceRepository(TestWorkspaceHandle);

#[async_trait]
impl WorkspaceRepository for TestWorkspaceRepository {
    async fn default_dir(&self) -> Option<String> {
        self.0.lock().await.default_dir().map(str::to_string)
    }

    async fn set_default_dir(&self, dir: &str) -> Result<(), RepositoryError> {
        self.0.lock().await.set_default_dir(Path::new(dir))
    }

    async fn cwd_for(&self, scope: &str) -> Option<String> {
        self.0.lock().await.cwd_for(scope).map(str::to_string)
    }

    async fn set(&self, scope: &str, path: &str) -> Result<(), RepositoryError> {
        self.0.lock().await.set(scope, path)
    }

    async fn clear(&self, scope: &str) -> Result<bool, RepositoryError> {
        self.0.lock().await.clear(scope)
    }

    async fn list_cwds(
        &self,
        prefix: Option<&str>,
    ) -> Result<BTreeMap<String, String>, RepositoryError> {
        Ok(self.0.lock().await.list_cwds(prefix))
    }

    async fn list_named(&self) -> Result<BTreeMap<String, String>, RepositoryError> {
        Ok(self.0.lock().await.list_named())
    }

    async fn get_named(&self, name: &str) -> Option<String> {
        self.0.lock().await.get_named(name).map(str::to_string)
    }

    async fn save_named(&self, name: &str, path: &str) -> Result<(), RepositoryError> {
        self.0.lock().await.save_named(name, path)
    }

    async fn remove_named(&self, name: &str) -> Result<bool, RepositoryError> {
        self.0.lock().await.remove_named(name)
    }

    async fn flush(&self) -> Result<(), RepositoryError> {
        self.0.lock().await.flush()
    }
}

#[derive(Default)]
pub struct TestProjectStore {
    entries: BTreeMap<String, ProjectEntry>,
    fail_save: bool,
}

impl TestProjectStore {
    fn save(&self) -> Result<(), RepositoryError> {
        if self.fail_save {
            Err(RepositoryError::new("injected project save failure"))
        } else {
            Ok(())
        }
    }

    pub fn get(&self, name: &str) -> Option<&ProjectEntry> {
        self.entries.get(name)
    }

    pub fn list(&self) -> Vec<&ProjectEntry> {
        self.entries.values().collect()
    }

    pub fn upsert(
        &mut self,
        name: impl AsRef<str>,
        path: impl AsRef<str>,
        realpath: impl AsRef<str>,
        now_ms: u64,
    ) -> Result<(), RepositoryError> {
        let name = name.as_ref();
        larkline_contract::model::project::validate_project_name(name)
            .map_err(|error| RepositoryError::new(error.to_string()))?;
        let path = path.as_ref();
        let realpath = realpath.as_ref();
        if path.trim().is_empty() || realpath.trim().is_empty() {
            return Err(RepositoryError::new("empty project path"));
        }
        self.entries.insert(
            name.to_string(),
            ProjectEntry {
                name: name.to_string(),
                path: path.to_string(),
                realpath: realpath.to_string(),
                updated_at: now_ms,
            },
        );
        self.save()
    }

    pub fn remove(&mut self, name: &str) -> Result<bool, RepositoryError> {
        if self.entries.remove(name).is_none() {
            return Ok(false);
        }
        self.save()?;
        Ok(true)
    }
}

#[derive(Clone)]
pub struct TestProjectHandle(Arc<StdMutex<TestProjectStore>>);

impl Default for TestProjectHandle {
    fn default() -> Self {
        Self::new()
    }
}

impl TestProjectHandle {
    pub fn new() -> Self {
        Self(Arc::new(StdMutex::new(TestProjectStore::default())))
    }

    pub async fn lock(&self) -> std::sync::MutexGuard<'_, TestProjectStore> {
        self.0.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub fn fail_saves(&self, fail: bool) {
        self.0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .fail_save = fail;
    }
}

struct TestProjectRepository(TestProjectHandle);

#[async_trait]
impl ProjectRepository for TestProjectRepository {
    async fn get(&self, name: &str) -> Result<Option<ProjectEntry>, RepositoryError> {
        Ok(self.0.lock().await.get(name).cloned())
    }

    async fn list(&self) -> Result<Vec<ProjectEntry>, RepositoryError> {
        Ok(self.0.lock().await.list().into_iter().cloned().collect())
    }

    async fn upsert(
        &self,
        name: &str,
        path: &str,
        realpath: &str,
        now_ms: u64,
    ) -> Result<ProjectEntry, RepositoryError> {
        let mut store = self.0.lock().await;
        store.upsert(name, path, realpath, now_ms)?;
        Ok(store.get(name).cloned().expect("upserted project exists"))
    }

    async fn remove(&self, name: &str) -> Result<bool, RepositoryError> {
        self.0.lock().await.remove(name)
    }

    async fn save(&self) -> Result<(), RepositoryError> {
        self.0.lock().await.save()
    }
}

#[derive(Default)]
pub struct TestScopeSettingsStore {
    entries: BTreeMap<String, ScopeSettings>,
    fail_save: bool,
}

impl TestScopeSettingsStore {
    fn save(&self) -> Result<(), RepositoryError> {
        if self.fail_save {
            Err(RepositoryError::new("injected scope-settings save failure"))
        } else {
            Ok(())
        }
    }

    pub fn get(&self, scope: &str) -> Option<&ScopeSettings> {
        self.entries.get(scope)
    }

    pub fn entries(&self) -> &BTreeMap<String, ScopeSettings> {
        &self.entries
    }

    pub fn set(&mut self, scope: &str, settings: ScopeSettings) -> Result<(), RepositoryError> {
        if scope.trim().is_empty() {
            return Err(RepositoryError::new("invalid scope"));
        }
        if settings.is_empty() {
            if self.entries.remove(scope).is_some() {
                self.save()?;
            }
            return Ok(());
        }
        self.entries.insert(scope.to_string(), settings);
        self.save()
    }

    pub fn remove(&mut self, scope: &str) -> Result<bool, RepositoryError> {
        if self.entries.remove(scope).is_none() {
            return Ok(false);
        }
        self.save()?;
        Ok(true)
    }
}

#[derive(Clone)]
pub struct TestScopeSettingsHandle(Arc<StdMutex<TestScopeSettingsStore>>);

impl Default for TestScopeSettingsHandle {
    fn default() -> Self {
        Self::new()
    }
}

impl TestScopeSettingsHandle {
    pub fn new() -> Self {
        Self(Arc::new(StdMutex::new(TestScopeSettingsStore::default())))
    }

    pub async fn lock(&self) -> std::sync::MutexGuard<'_, TestScopeSettingsStore> {
        self.0.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub fn fail_saves(&self, fail: bool) {
        self.0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .fail_save = fail;
    }
}

struct TestScopeSettingsRepository(TestScopeSettingsHandle);

#[async_trait]
impl ScopeSettingsRepository for TestScopeSettingsRepository {
    async fn get(&self, scope: &str) -> Result<Option<ScopeSettings>, RepositoryError> {
        Ok(self.0.lock().await.get(scope).cloned())
    }

    async fn entries(&self) -> Result<BTreeMap<String, ScopeSettings>, RepositoryError> {
        Ok(self.0.lock().await.entries().clone())
    }

    async fn set(&self, scope: &str, settings: ScopeSettings) -> Result<(), RepositoryError> {
        self.0.lock().await.set(scope, settings)
    }

    async fn remove(&self, scope: &str) -> Result<bool, RepositoryError> {
        self.0.lock().await.remove(scope)
    }

    async fn save(&self) -> Result<(), RepositoryError> {
        self.0.lock().await.save()
    }
}

// ---------------------------------------------------------------------------
// Profile repository + path helper.
// ---------------------------------------------------------------------------

pub struct TestProfileRepository {
    state: Arc<StdMutex<RootConfig>>,
    profile_name: String,
    default_workspace_dir: PathBuf,
    secrets_file: PathBuf,
}

impl TestProfileRepository {
    pub fn new(
        profile_name: &str,
        profile: ProfileConfig,
        default_workspace_dir: PathBuf,
        root: &Path,
    ) -> Self {
        let mut root_config = RootConfig {
            active_profile: profile_name.to_string(),
            ..RootConfig::default()
        };
        root_config
            .profiles
            .insert(profile_name.to_string(), profile);
        Self {
            state: Arc::new(StdMutex::new(root_config)),
            profile_name: profile_name.to_string(),
            default_workspace_dir,
            secrets_file: root.join("profiles").join(profile_name).join("secrets.enc"),
        }
    }
}

impl ProfileRepository for TestProfileRepository {
    fn load_root(&self) -> Result<Option<RootConfig>, RepositoryError> {
        Ok(Some(
            self.state
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone(),
        ))
    }

    fn load_profile(&self, profile: &str) -> Result<Option<ProfileConfig>, RepositoryError> {
        Ok(self
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .profile(profile)
            .cloned())
    }

    fn with_config_lock(
        &self,
        mutation: &mut dyn FnMut(&mut RootConfig) -> Result<(), RepositoryError>,
    ) -> Result<(), RepositoryError> {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let mut candidate = state.clone();
        mutation(&mut candidate)?;
        *state = candidate;
        Ok(())
    }

    fn profile_name(&self) -> String {
        self.profile_name.clone()
    }

    fn default_workspace_dir(&self) -> PathBuf {
        self.default_workspace_dir.clone()
    }

    fn keystore_status(&self) -> KeystoreStatus {
        KeystoreStatus {
            exists: false,
            secrets_file: self.secrets_file.clone(),
        }
    }
}

pub struct TestAppPaths {
    pub pending_file: PathBuf,
}

impl TestAppPaths {
    pub fn resolve(root: impl Into<PathBuf>, profile: &str) -> Self {
        let root_dir = root.into();
        Self {
            pending_file: root_dir.join("profiles").join(profile).join("pending.json"),
        }
    }
}

// Global registry so tests can inspect persisted profile access lists by root.
type ProfileStateEntry = (Arc<StdMutex<RootConfig>>, String);

fn profile_registry() -> &'static StdMutex<HashMap<PathBuf, ProfileStateEntry>> {
    static REGISTRY: OnceLock<StdMutex<HashMap<PathBuf, ProfileStateEntry>>> = OnceLock::new();
    REGISTRY.get_or_init(|| StdMutex::new(HashMap::new()))
}

pub fn register_profile_state(root: &Path, state: Arc<StdMutex<RootConfig>>, profile_name: &str) {
    profile_registry()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(root.to_path_buf(), (state, profile_name.to_string()));
}

pub fn persisted_profile(root: &Path) -> Option<ProfileConfig> {
    let registry = profile_registry()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let (state, profile_name) = registry.get(root)?;
    state
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .profile(profile_name)
        .cloned()
}

// ---------------------------------------------------------------------------
// Pending store, transport/cards/tokens/admin/agent fakes.
// ---------------------------------------------------------------------------

struct TestPendingStore {
    path: PathBuf,
}

impl TestPendingStore {
    fn new(path: PathBuf) -> Self {
        Self { path }
    }
}

impl PendingRepository<InboundMessage> for TestPendingStore {
    fn load(&self, _now_ms: i64) -> LoadedPending<InboundMessage> {
        let Ok(bytes) = std::fs::read(&self.path) else {
            return LoadedPending::default();
        };
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            return LoadedPending::default();
        };
        let Some(scopes) = value.get("scopes").and_then(serde_json::Value::as_object) else {
            return LoadedPending::default();
        };
        let mut loaded = LoadedPending::default();
        for (scope, messages) in scopes {
            let Ok(messages) = serde_json::from_value::<Vec<InboundMessage>>(messages.clone())
            else {
                continue;
            };
            if messages.is_empty() {
                continue;
            }
            loaded.stats.restored += messages.len();
            loaded.scopes.push((scope.clone(), messages));
        }
        loaded
    }

    fn save(&self, scopes: &[(String, Vec<InboundMessage>)], _now_ms: i64) -> Result<(), String> {
        let scopes: BTreeMap<_, _> = scopes
            .iter()
            .filter(|(_, messages)| !messages.is_empty())
            .map(|(scope, messages)| (scope.clone(), messages.clone()))
            .collect();
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("cannot create pending dir: {error}"))?;
        }
        let bytes = serde_json::to_vec(&json!({ "version": 1, "scopes": scopes }))
            .map_err(|error| format!("cannot encode pending queue: {error}"))?;
        std::fs::write(&self.path, bytes)
            .map_err(|error| format!("cannot write pending queue: {error}"))
    }

    fn ttl(&self) -> Duration {
        Duration::from_secs(24 * 60 * 60)
    }
}

#[derive(Default)]
pub struct TestPlatform {
    pub sent_text: StdMutex<Vec<(String, String)>>,
    pub sent_cards: StdMutex<Vec<String>>,
    pub sent_card_values: StdMutex<Vec<serde_json::Value>>,
    pub updated_cards: StdMutex<Vec<String>>,
    pub reply_text: StdMutex<Vec<(String, String)>>,
    pub sent_files: StdMutex<Vec<(String, String, Vec<u8>)>>,
    /// Opt-in CardKit streaming support for tests that exercise continuation
    /// streaming cards. Off by default so unrelated tests keep the historical
    /// message-card fallback.
    pub allow_streaming: AtomicBool,
    /// `(message_id, op, card)` for every streaming-card operation, where op
    /// is `start`, `live`, `card`, or `content`.
    pub streamed_cards: Arc<StdMutex<Vec<(String, String, serde_json::Value)>>>,
    stream_counter: AtomicUsize,
}

impl TestPlatform {
    pub fn new() -> Self {
        Self::default()
    }
}

struct TestStream {
    message_id: String,
    live: bool,
    log: Arc<StdMutex<Vec<(String, String, serde_json::Value)>>>,
}

impl TestStream {
    fn record(&self, op: &str, card: Option<&CoreRenderedCard>) {
        self.log.lock().unwrap().push((
            self.message_id.clone(),
            op.to_string(),
            card.map(|card| card.as_value().clone())
                .unwrap_or(serde_json::Value::Null),
        ));
    }
}

#[async_trait]
impl PlatformStream for TestStream {
    fn message_id(&self) -> &str {
        &self.message_id
    }

    fn is_live(&self) -> bool {
        self.live
    }

    async fn set_content(&mut self, content: &str) -> Result<bool, PlatformError> {
        if !self.live {
            return Ok(false);
        }
        self.log.lock().unwrap().push((
            self.message_id.clone(),
            "content".to_string(),
            serde_json::Value::String(content.to_string()),
        ));
        Ok(true)
    }

    async fn set_card(&mut self, card: &CoreRenderedCard) -> Result<bool, PlatformError> {
        if !self.live {
            return Ok(false);
        }
        self.record("card", Some(card));
        Ok(true)
    }

    async fn set_live_card(&mut self, card: &CoreRenderedCard) -> Result<bool, PlatformError> {
        if !self.live {
            return Ok(false);
        }
        self.record("live", Some(card));
        Ok(true)
    }

    async fn finish(&mut self, _content: &str) -> Result<bool, PlatformError> {
        self.record("finish", None);
        self.live = false;
        Ok(true)
    }
}

#[async_trait]
impl PlatformPort for TestPlatform {
    async fn send_text(&self, chat_id: &str, text: String) -> Result<MessageId, PlatformError> {
        self.sent_text
            .lock()
            .unwrap()
            .push((chat_id.to_string(), text));
        Ok(MessageId("om_text".to_string()))
    }

    async fn send_dm_text(&self, open_id: &str, text: String) -> Result<MessageId, PlatformError> {
        self.sent_text
            .lock()
            .unwrap()
            .push((open_id.to_string(), text));
        Ok(MessageId("om_dm".to_string()))
    }

    async fn send_markdown(
        &self,
        chat_id: &str,
        markdown: String,
    ) -> Result<MessageId, PlatformError> {
        self.sent_text
            .lock()
            .unwrap()
            .push((chat_id.to_string(), markdown));
        Ok(MessageId("om_md".to_string()))
    }

    async fn send_card(
        &self,
        _chat_id: &str,
        card: &CoreRenderedCard,
    ) -> Result<MessageId, PlatformError> {
        self.sent_cards.lock().unwrap().push("om_card".to_string());
        self.sent_card_values
            .lock()
            .unwrap()
            .push(card.as_value().clone());
        Ok(MessageId("om_card".to_string()))
    }

    async fn reply_text(
        &self,
        parent: &MessageId,
        text: String,
    ) -> Result<MessageId, PlatformError> {
        self.reply_text
            .lock()
            .unwrap()
            .push((parent.0.clone(), text));
        Ok(MessageId("om_reply_text".to_string()))
    }

    async fn reply_markdown(
        &self,
        parent: &MessageId,
        markdown: String,
    ) -> Result<MessageId, PlatformError> {
        self.reply_text
            .lock()
            .unwrap()
            .push((parent.0.clone(), markdown));
        Ok(MessageId("om_reply_md".to_string()))
    }

    async fn reply_card(
        &self,
        _parent: &MessageId,
        card: &CoreRenderedCard,
    ) -> Result<MessageId, PlatformError> {
        self.sent_card_values
            .lock()
            .unwrap()
            .push(card.as_value().clone());
        Ok(MessageId("om_reply_card".to_string()))
    }

    async fn send_card_reference(
        &self,
        _chat_id: &str,
        _card_id: &str,
    ) -> Result<MessageId, PlatformError> {
        Ok(MessageId("om_ref".to_string()))
    }

    async fn reply_card_reference(
        &self,
        _parent: &MessageId,
        _card_id: &str,
    ) -> Result<MessageId, PlatformError> {
        Ok(MessageId("om_reply_ref".to_string()))
    }

    async fn send_file(
        &self,
        chat_id: &str,
        file_name: String,
        bytes: Vec<u8>,
    ) -> Result<MessageId, PlatformError> {
        self.sent_files
            .lock()
            .unwrap()
            .push((chat_id.to_string(), file_name, bytes));
        Ok(MessageId("om_file".to_string()))
    }

    async fn update_card_message(
        &self,
        message_id: &str,
        _card: &CoreRenderedCard,
    ) -> Result<(), PlatformError> {
        self.updated_cards
            .lock()
            .unwrap()
            .push(message_id.to_string());
        Ok(())
    }

    async fn create_card_entity(&self, _card: &CoreRenderedCard) -> Result<String, PlatformError> {
        Ok("card_1".to_string())
    }

    async fn start_stream(
        &self,
        _target: StreamTarget<'_>,
        card: CoreRenderedCard,
        _element_id: &str,
    ) -> Result<Box<dyn PlatformStream>, PlatformError> {
        if !self.allow_streaming.load(Ordering::SeqCst) {
            return Err(PlatformError::Other(
                "test transport has no stream".to_string(),
            ));
        }
        let message_id = format!(
            "om_stream_{}",
            self.stream_counter.fetch_add(1, Ordering::SeqCst) + 1
        );
        self.streamed_cards.lock().unwrap().push((
            message_id.clone(),
            "start".to_string(),
            card.as_value().clone(),
        ));
        Ok(Box::new(TestStream {
            message_id,
            live: true,
            log: Arc::clone(&self.streamed_cards),
        }))
    }
}

struct TestReaction;

#[async_trait]
impl ReactionPort for TestReaction {
    async fn add(&self, _message_id: &str, _emoji_type: &str) -> Result<String, PlatformError> {
        Ok("reaction_1".to_string())
    }

    async fn remove(&self, _message_id: &str, _reaction_id: &str) -> Result<(), PlatformError> {
        Ok(())
    }
}

struct TestCot;

#[async_trait]
impl CotTransportPort for TestCot {
    async fn create(
        &self,
        _chat_id: &str,
        _origin_message_id: Option<&str>,
    ) -> Result<CotRef, CotPortError> {
        Ok(CotRef::new("cot_1", "om_cot"))
    }

    async fn update(&self, _reference: &CotRef, _events: &[CotEvent]) -> Result<(), CotPortError> {
        Ok(())
    }

    async fn complete(
        &self,
        _reference: &CotRef,
        _reason: CotCompleteReason,
    ) -> Result<(), CotPortError> {
        Ok(())
    }
}

struct TestTokens;

impl CallbackTokenPort for TestTokens {
    fn sign(&self, scope: &str, action: &str) -> String {
        format!("test-token|{scope}|{action}")
    }

    fn verify(&self, scope: &str, action: &str, token: &str) -> bool {
        token == self.sign(scope, action)
    }
}

struct TestCards;

fn empty_card() -> CoreRenderedCard {
    CoreRenderedCard::from_value(json!({
        "schema": "2.0",
        "config": { "update_multi": true, "streaming_mode": false },
        "body": { "elements": [] },
    }))
    .expect("valid empty card")
}

fn test_streaming_cards(
    view: &larkline_contract::model::view_model::ConversationView,
    options: &CardRenderOptions,
) -> Vec<CoreRenderedCard> {
    let answer = view.best_answer();
    let chunks: Vec<String> = if answer.chars().count() <= 64 {
        vec![answer]
    } else {
        let chars: Vec<char> = answer.chars().collect();
        chars
            .chunks(64)
            .map(|chunk| chunk.iter().collect())
            .collect()
    };
    if chunks.len() <= 1 {
        return vec![test_streaming_card(view, options)];
    }
    chunks
        .into_iter()
        .enumerate()
        .map(|(index, chunk)| {
            let mut element = json!({
                "tag": "markdown",
                "content": chunk,
            });
            if index == 0
                && let Some(element_id) = options.answer_element_id.as_deref()
            {
                element["element_id"] = json!(element_id);
            }
            CoreRenderedCard::from_value(json!({
                "schema": "2.0",
                "config": { "update_multi": true, "streaming_mode": true },
                "body": { "elements": [element] },
            }))
            .expect("valid test card")
        })
        .collect()
}

fn test_streaming_card(
    view: &larkline_contract::model::view_model::ConversationView,
    options: &CardRenderOptions,
) -> CoreRenderedCard {
    let mut elements = Vec::new();
    if let Some(element_id) = options.answer_element_id.as_deref() {
        let answer = view.best_answer();
        if !answer.is_empty() {
            elements.push(json!({
                "tag": "markdown",
                "element_id": element_id,
                "content": answer,
            }));
        }
    }
    CoreRenderedCard::from_value(json!({
        "schema": "2.0",
        "config": { "update_multi": true, "streaming_mode": true },
        "body": { "elements": elements },
    }))
    .expect("valid test card")
}

impl CardRenderer for TestCards {
    fn render_conversation_card(
        &self,
        view: &larkline_contract::model::view_model::ConversationView,
        options: &CardRenderOptions,
    ) -> CoreRenderedCard {
        test_streaming_card(view, options)
    }
    fn render_markdown_card(
        &self,
        view: &larkline_contract::model::view_model::ConversationView,
        options: &CardRenderOptions,
    ) -> CoreRenderedCard {
        test_streaming_card(view, options)
    }
    fn render_conversation_cards(
        &self,
        view: &larkline_contract::model::view_model::ConversationView,
        options: &CardRenderOptions,
    ) -> Vec<CoreRenderedCard> {
        test_streaming_cards(view, options)
    }
    fn render_markdown_cards(
        &self,
        view: &larkline_contract::model::view_model::ConversationView,
        options: &CardRenderOptions,
    ) -> Vec<CoreRenderedCard> {
        test_streaming_cards(view, options)
    }
    fn permission_card(&self, _input: &PermissionCardInput<'_>) -> CoreRenderedCard {
        empty_card()
    }
    fn permission_decided_card(
        &self,
        _locale: larkline_i18n::Localizer,
        _title: &str,
        _status: &str,
    ) -> CoreRenderedCard {
        empty_card()
    }
    fn question_card(&self, _input: &QuestionCardInput<'_>) -> CoreRenderedCard {
        empty_card()
    }
    fn question_decided_card(
        &self,
        _locale: larkline_i18n::Localizer,
        _status: &str,
        _answers: &[(String, String)],
    ) -> CoreRenderedCard {
        empty_card()
    }
    fn new_session_step1_card(&self, input: &NewSessionStep1CardInput<'_>) -> CoreRenderedCard {
        let elements: Vec<serde_json::Value> = input
            .agents
            .iter()
            .map(|button| {
                json!({
                    "tag": "button",
                    "text": { "tag": "plain_text", "content": button.label },
                    "disabled": button.disabled,
                    "selected": button.selected,
                    "action": button.action,
                })
            })
            .collect();
        CoreRenderedCard::from_value(json!({
            "schema": "2.0",
            "config": { "update_multi": true, "streaming_mode": false },
            "body": { "elements": elements },
        }))
        .expect("valid step1 test card")
    }
    fn new_session_step2_card(&self, _input: &NewSessionStep2CardInput<'_>) -> CoreRenderedCard {
        empty_card()
    }
    fn new_session_error_card(&self, _input: &NewSessionErrorCardInput<'_>) -> CoreRenderedCard {
        empty_card()
    }
    fn new_session_created_card(
        &self,
        _input: &NewSessionSummaryCardInput<'_>,
    ) -> CoreRenderedCard {
        empty_card()
    }
    fn new_session_committed_error_card(
        &self,
        _input: &NewSessionSummaryCardInput<'_>,
        _error: &str,
    ) -> CoreRenderedCard {
        empty_card()
    }
    fn new_session_welcome_card(
        &self,
        _input: &NewSessionSummaryCardInput<'_>,
    ) -> CoreRenderedCard {
        empty_card()
    }
    fn new_session_cancelled_card(
        &self,
        _locale: larkline_i18n::Localizer,
        _message: &str,
    ) -> CoreRenderedCard {
        empty_card()
    }
    fn panel_card(&self, input: &PanelCardInput<'_>) -> CoreRenderedCard {
        CoreRenderedCard::from_value(json!({
            "schema": "2.0",
            "config": { "update_multi": true, "streaming_mode": false },
            "body": {
                "elements": [
                    {
                        "tag": "markdown",
                        "content": format!("{}\n{}", input.title, input.markdown),
                    }
                ]
            },
        }))
        .expect("valid test panel card")
    }
}

struct TestWorktrees;

#[async_trait]
impl larkline_contract::ports::workspace::WorktreeManager for TestWorktrees {
    async fn create(
        &self,
        spec: &larkline_contract::model::WorktreeSpec,
    ) -> Result<
        larkline_contract::model::WorktreeInfo,
        larkline_contract::ports::workspace::WorktreeError,
    > {
        Ok(larkline_contract::model::WorktreeInfo {
            path: spec.worktree.clone(),
            branch: Some(spec.branch.clone()),
            head: None,
        })
    }

    async fn list(
        &self,
        _repository: &std::path::Path,
    ) -> Result<
        Vec<larkline_contract::model::WorktreeInfo>,
        larkline_contract::ports::workspace::WorktreeError,
    > {
        Ok(Vec::new())
    }

    async fn remove(
        &self,
        _worktree: &std::path::Path,
    ) -> Result<(), larkline_contract::ports::workspace::WorktreeError> {
        Ok(())
    }
}

struct TestChatProvisioner;

#[async_trait]
impl ChatProvisioner for TestChatProvisioner {
    async fn create_group(
        &self,
        _name: &str,
        _member_open_ids: &[String],
        _locale: larkline_i18n::Localizer,
    ) -> Result<ChatInfo, ChatProvisionError> {
        Err(ChatProvisionError::Failed("offline test".to_string()))
    }
}

struct TestMedia;

#[async_trait]
impl MediaResolverPort for TestMedia {
    async fn resolve(
        &self,
        _resources: &[larkline_kernel::domain::message::ResourceDescriptor],
        _profile: &ProfileConfig,
    ) -> Vec<NormalizedAttachment> {
        Vec::new()
    }
}

pub struct FailingOwnerDirectory {
    message: String,
}

impl FailingOwnerDirectory {
    pub fn failure(message: &str) -> Self {
        Self {
            message: message.to_string(),
        }
    }
}

#[async_trait]
impl OwnerDirectory for FailingOwnerDirectory {
    async fn fetch_owner(&self, _app_id: &str) -> Result<Option<OwnerInfo>, String> {
        Err(self.message.clone())
    }
}

#[async_trait]
pub trait TestAgentAdapter: Send + Sync {
    fn kind(&self) -> ProviderId;
    async fn availability(&self) -> AgentAvailability;
    async fn capabilities(
        &self,
        project: Option<&Path>,
        locale: larkline_i18n::Localizer,
    ) -> AgentCapabilities;
    async fn list_sessions(&self, cwd: &Path) -> Result<Vec<AgentSessionSummary>, AgentError>;
    fn runtime_snapshot(
        &self,
        project: Option<&Path>,
        session_id: Option<&str>,
    ) -> AgentRuntimeSnapshot;
    async fn session_operation(
        &self,
        _cwd: &Path,
        _native_session_id: Option<&str>,
        _model: Option<&str>,
        operation: larkline_contract::ports::agent::SessionOperation,
    ) -> Result<larkline_contract::ports::agent::SessionOperationOutcome, AgentError> {
        Err(AgentError::unsupported(format!(
            "{} test adapter does not support {:?}",
            self.kind().display_name(),
            operation
        )))
    }
    fn driver(&self) -> Option<Arc<dyn AgentDriver>> {
        None
    }
    async fn close(&self) -> Result<(), AgentError> {
        Ok(())
    }
}

pub struct FakeAgentRuntime {
    profile: StdMutex<ProfileConfig>,
    default_binary: PathBuf,
    overrides: StdMutex<BTreeMap<ProviderId, Arc<dyn TestAgentAdapter>>>,
}

impl FakeAgentRuntime {
    pub fn new(profile: ProfileConfig, default_binary: PathBuf) -> Self {
        Self {
            profile: StdMutex::new(profile),
            default_binary,
            overrides: StdMutex::new(BTreeMap::new()),
        }
    }

    fn profile_snapshot(&self) -> ProfileConfig {
        self.profile
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub fn register(&self, adapter: Arc<dyn TestAgentAdapter>) {
        self.overrides
            .lock()
            .unwrap()
            .insert(adapter.kind(), adapter);
    }

    fn override_for(&self, kind: ProviderId) -> Option<Arc<dyn TestAgentAdapter>> {
        self.overrides.lock().unwrap().get(&kind).cloned()
    }

    fn binary_for(&self, kind: ProviderId) -> Option<PathBuf> {
        let profile = self.profile_snapshot();
        if let Some(binaries) = profile
            .agents
            .as_ref()
            .and_then(|agents| agents.binaries.as_ref())
            && let Some(path) = binaries.get(&kind)
        {
            return Some(PathBuf::from(path));
        }
        if kind == profile.default_agent() {
            return Some(self.default_binary.clone());
        }
        None
    }
}

#[async_trait]
impl AgentRuntime for FakeAgentRuntime {
    fn is_enabled(&self, kind: ProviderId) -> bool {
        self.profile_snapshot().enabled_agents().contains(&kind)
    }

    fn refresh_profile(&self, profile: &ProfileConfig) {
        *self
            .profile
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = profile.clone();
    }

    async fn availability(&self, kind: ProviderId) -> AgentAvailability {
        if !self.is_enabled(kind) {
            return AgentAvailability::unavailable("not enabled");
        }
        if let Some(adapter) = self.override_for(kind) {
            return adapter.availability().await;
        }
        match self.binary_for(kind) {
            Some(binary) if binary.exists() => AgentAvailability::available(binary),
            Some(binary) => {
                AgentAvailability::unavailable(format!("binary not found: {}", binary.display()))
            }
            None => AgentAvailability::unavailable("binary not configured"),
        }
    }

    async fn capabilities(
        &self,
        kind: ProviderId,
        project: Option<&Path>,
        locale: larkline_i18n::Localizer,
    ) -> AgentCapabilities {
        if let Some(adapter) = self.override_for(kind) {
            return adapter.capabilities(project, locale).await;
        }
        let availability = self.availability(kind).await;
        AgentCapabilities::from_availability(kind, &availability, locale)
    }

    async fn runtime_snapshot(
        &self,
        kind: ProviderId,
        project: Option<&Path>,
        session_id: Option<&str>,
    ) -> AgentRuntimeSnapshot {
        if let Some(adapter) = self.override_for(kind) {
            return adapter.runtime_snapshot(project, session_id);
        }
        AgentRuntimeSnapshot::default()
    }

    async fn session_operation(
        &self,
        kind: ProviderId,
        cwd: &Path,
        native_session_id: Option<&str>,
        model: Option<&str>,
        operation: larkline_contract::ports::agent::SessionOperation,
    ) -> Result<larkline_contract::ports::agent::SessionOperationOutcome, AgentError> {
        if let Some(adapter) = self.override_for(kind) {
            return adapter
                .session_operation(cwd, native_session_id, model, operation)
                .await;
        }
        Err(AgentError::unsupported(format!(
            "{} test adapter is not registered",
            kind.display_name()
        )))
    }

    async fn list_sessions(
        &self,
        kind: ProviderId,
        cwd: &Path,
    ) -> Result<Vec<AgentSessionSummary>, AgentError> {
        if let Some(adapter) = self.override_for(kind) {
            return adapter.list_sessions(cwd).await;
        }
        Err(AgentError::new(
            "session listing is not supported by test agent",
        ))
    }

    async fn apply_session_config(
        &self,
        _kind: ProviderId,
        _session_id: &str,
        _cwd: &Path,
        _model: Option<&str>,
        _effort: Option<&str>,
    ) -> Result<(), AgentError> {
        Ok(())
    }

    async fn driver(
        &self,
        kind: ProviderId,
        _project: Option<&Path>,
    ) -> Result<Arc<dyn AgentDriver>, AgentError> {
        if let Some(adapter) = self.override_for(kind)
            && let Some(driver) = adapter.driver()
        {
            return Ok(driver);
        }
        Err(AgentError::new(
            "test agent adapter has no driver registered",
        ))
    }

    async fn close_all(&self) {
        let adapters: Vec<_> = self.overrides.lock().unwrap().values().cloned().collect();
        for adapter in adapters {
            let _ = adapter.close().await;
        }
    }
}

// ---------------------------------------------------------------------------
// Bridge-shaped harness used by commands/run unit tests.
// ---------------------------------------------------------------------------

pub struct TestBridge {
    pub core: Arc<CoreRuntime>,
    pub agent: Arc<FakeAgentRuntime>,
    pub durable: Arc<TestDurableStore>,
    pub outbox_transport: Arc<TestOutboxTransport>,
    pub platform: Arc<TestPlatform>,
    pub sessions: TestSessionHandle,
    pub workspaces: TestWorkspaceHandle,
    pub projects: TestProjectHandle,
    pub scope_settings: TestScopeSettingsHandle,
}

impl std::ops::Deref for TestBridge {
    type Target = Arc<CoreRuntime>;

    fn deref(&self) -> &Arc<CoreRuntime> {
        &self.core
    }
}

struct TestBridgeParts {
    profile: ProfileConfig,
    owner_source: Arc<dyn OwnerDirectory>,
    agent_binary: PathBuf,
    tokens: Arc<dyn CallbackTokenPort>,
    callback_auth: Option<Arc<dyn CallbackAuthPort>>,
    media: Arc<dyn MediaResolverPort>,
    platform: Arc<TestPlatform>,
}

impl TestBridge {
    pub fn new(root: &Path, profile: ProfileConfig) -> Arc<Self> {
        Self::with_owner(
            root,
            profile,
            Arc::new(FailingOwnerDirectory::failure("offline test")),
        )
    }

    pub fn with_owner(
        root: &Path,
        profile: ProfileConfig,
        owner_source: Arc<dyn OwnerDirectory>,
    ) -> Arc<Self> {
        Self::with_options(
            root,
            profile,
            owner_source,
            root.join("nonexistent-agent"),
            TestTokens,
        )
    }

    pub fn with_options(
        root: &Path,
        profile: ProfileConfig,
        owner_source: Arc<dyn OwnerDirectory>,
        agent_binary: PathBuf,
        tokens: impl CallbackTokenPort + 'static,
    ) -> Arc<Self> {
        Self::build(
            root,
            TestBridgeParts {
                profile,
                owner_source,
                agent_binary,
                tokens: Arc::new(tokens),
                callback_auth: None,
                media: Arc::new(TestMedia),
                platform: Arc::new(TestPlatform::new()),
            },
        )
    }

    pub fn with_owner_and_callback_auth(
        root: &Path,
        profile: ProfileConfig,
        owner_source: Arc<dyn OwnerDirectory>,
        callback_auth: Arc<dyn CallbackAuthPort>,
    ) -> Arc<Self> {
        Self::build(
            root,
            TestBridgeParts {
                profile,
                owner_source,
                agent_binary: root.join("nonexistent-agent"),
                tokens: Arc::new(TestTokens),
                callback_auth: Some(callback_auth),
                media: Arc::new(TestMedia),
                platform: Arc::new(TestPlatform::new()),
            },
        )
    }

    fn build(root: &Path, parts: TestBridgeParts) -> Arc<Self> {
        let TestBridgeParts {
            profile,
            owner_source,
            agent_binary,
            tokens,
            callback_auth,
            media,
            platform,
        } = parts;
        let paths = TestAppPaths::resolve(root, "test");
        let default_workspace_dir = root.join("workspace");
        let sessions = TestSessionHandle::new();
        let workspaces = TestWorkspaceHandle::new(&default_workspace_dir);
        let projects = TestProjectHandle::new();
        let scope_settings = TestScopeSettingsHandle::new();
        let profile_repo = Arc::new(TestProfileRepository::new(
            "test",
            profile.clone(),
            default_workspace_dir.clone(),
            root,
        ));
        register_profile_state(root, profile_repo.state.clone(), "test");
        let agent = Arc::new(FakeAgentRuntime::new(profile.clone(), agent_binary.clone()));
        let run_limit = Arc::new(RunLimiter::new(profile.max_concurrent_runs()));
        let durable_store = Arc::new(TestDurableStore::default());
        let outbox_transport = Arc::new(TestOutboxTransport::default());
        let durable = DurableRuntime::with_transactions(
            durable_store.clone(),
            durable_store.clone(),
            durable_store.clone(),
            durable_store.clone(),
            durable_store.clone(),
            durable_store.clone(),
            durable_store.clone(),
        )
        .with_maintenance(durable_store.clone());

        let core = Arc::new(CoreRuntime::new(CoreRuntimeDeps {
            transport: platform.clone(),
            cards: Arc::new(TestCards),
            reaction_transport: Arc::new(TestReaction),
            cot_transport: Arc::new(TestCot),
            profile: profile.clone(),
            profile_repo: profile_repo.clone(),
            profile_name: "test".to_string(),
            default_workspace_dir,
            agent_binary,
            bot_open_id: None,
            bot_name: None,
            tokens,
            callback_auth,
            run_limit,
            owner: OwnerGate::new(owner_source),
            sessions: Arc::new(TestSessionRepository(sessions.clone())),
            workspaces: Arc::new(TestWorkspaceRepository(workspaces.clone())),
            projects: Arc::new(TestProjectRepository(projects.clone())),
            scope_settings: Arc::new(TestScopeSettingsRepository(scope_settings.clone())),
            agent_registry: agent.clone(),
            worktrees: Arc::new(TestWorktrees),
            chat_provisioner: Arc::new(TestChatProvisioner),
            media,
            pending_store: Arc::new(TestPendingStore::new(paths.pending_file.clone())),
            durable,
            outbox_transport: outbox_transport.clone(),
            chat_tasks: durable_store.clone(),
        }));
        Arc::new(Self {
            core,
            agent,
            durable: durable_store,
            outbox_transport,
            platform,
            sessions,
            workspaces,
            projects,
            scope_settings,
        })
    }

    pub fn workspace_store(&self) -> TestWorkspaceHandle {
        self.workspaces.clone()
    }

    pub fn projects_store(&self) -> TestProjectHandle {
        self.projects.clone()
    }

    pub fn scope_settings_store(&self) -> TestScopeSettingsHandle {
        self.scope_settings.clone()
    }

    pub fn agent_registry(&self) -> &Arc<FakeAgentRuntime> {
        &self.agent
    }

    pub fn delivered_outbox(&self) -> Vec<OutboxEntry> {
        self.outbox_transport
            .deliveries
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }
}

// ---------------------------------------------------------------------------
// Real-provider harness: same fake platform/cards/durable fakes as TestBridge,
// but with an injected AgentRuntime.
// ---------------------------------------------------------------------------

/// Minimal bridge-shaped harness for tests that inject a real AgentRuntime.
pub struct RuntimeHarness {
    pub core: Arc<CoreRuntime>,
    pub durable: Arc<TestDurableStore>,
    pub outbox_transport: Arc<TestOutboxTransport>,
    pub platform: Arc<TestPlatform>,
    pub sessions: TestSessionHandle,
}

impl std::ops::Deref for RuntimeHarness {
    type Target = Arc<CoreRuntime>;

    fn deref(&self) -> &Arc<CoreRuntime> {
        &self.core
    }
}

impl RuntimeHarness {
    pub fn delivered_outbox(&self) -> Vec<OutboxEntry> {
        self.outbox_transport
            .deliveries
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }
}

/// Build a CoreRuntime wired to fake platform/cards/storage but the supplied
/// real or custom `AgentRuntime`.
pub fn build_runtime_harness(
    root: &Path,
    profile: ProfileConfig,
    agent_registry: Arc<dyn AgentRuntime>,
    platform: Arc<TestPlatform>,
) -> Arc<RuntimeHarness> {
    build_runtime_harness_with_store(
        root,
        profile,
        agent_registry,
        platform,
        Arc::new(TestDurableStore::default()),
    )
}

pub fn build_runtime_harness_with_store(
    root: &Path,
    profile: ProfileConfig,
    agent_registry: Arc<dyn AgentRuntime>,
    platform: Arc<TestPlatform>,
    durable_store: Arc<TestDurableStore>,
) -> Arc<RuntimeHarness> {
    build_runtime_harness_with_store_and_sessions(
        root,
        profile,
        agent_registry,
        platform,
        durable_store,
        TestSessionHandle::new(),
    )
}

pub fn build_runtime_harness_with_store_and_sessions(
    root: &Path,
    profile: ProfileConfig,
    agent_registry: Arc<dyn AgentRuntime>,
    platform: Arc<TestPlatform>,
    durable_store: Arc<TestDurableStore>,
    sessions: TestSessionHandle,
) -> Arc<RuntimeHarness> {
    let paths = TestAppPaths::resolve(root, "test");
    let default_workspace_dir = root.join("workspace");
    let workspaces = TestWorkspaceHandle::new(&default_workspace_dir);
    let projects = TestProjectHandle::new();
    let scope_settings = TestScopeSettingsHandle::new();
    let profile_repo = Arc::new(TestProfileRepository::new(
        "test",
        profile.clone(),
        default_workspace_dir.clone(),
        root,
    ));
    register_profile_state(root, profile_repo.state.clone(), "test");
    let run_limit = Arc::new(RunLimiter::new(profile.max_concurrent_runs()));
    let outbox_transport = Arc::new(TestOutboxTransport::default());
    let durable = DurableRuntime::with_transactions(
        durable_store.clone(),
        durable_store.clone(),
        durable_store.clone(),
        durable_store.clone(),
        durable_store.clone(),
        durable_store.clone(),
        durable_store.clone(),
    )
    .with_maintenance(durable_store.clone());
    let core = Arc::new(CoreRuntime::new(CoreRuntimeDeps {
        transport: platform.clone(),
        cards: Arc::new(TestCards),
        reaction_transport: Arc::new(TestReaction),
        cot_transport: Arc::new(TestCot),
        profile: profile.clone(),
        profile_repo,
        profile_name: "test".to_string(),
        default_workspace_dir,
        agent_binary: root.join("real-agent-binary"),
        bot_open_id: None,
        bot_name: None,
        tokens: Arc::new(TestTokens),
        callback_auth: None,
        run_limit,
        owner: OwnerGate::new(Arc::new(FailingOwnerDirectory::failure("offline test"))),
        sessions: Arc::new(TestSessionRepository(sessions.clone())),
        workspaces: Arc::new(TestWorkspaceRepository(workspaces.clone())),
        projects: Arc::new(TestProjectRepository(projects.clone())),
        scope_settings: Arc::new(TestScopeSettingsRepository(scope_settings.clone())),
        agent_registry,
        worktrees: Arc::new(TestWorktrees),
        chat_provisioner: Arc::new(TestChatProvisioner),
        media: Arc::new(TestMedia),
        pending_store: Arc::new(TestPendingStore::new(paths.pending_file.clone())),
        durable,
        outbox_transport: outbox_transport.clone(),
        chat_tasks: durable_store.clone(),
    }));
    Arc::new(RuntimeHarness {
        core,
        durable: durable_store,
        outbox_transport,
        platform,
        sessions,
    })
}
