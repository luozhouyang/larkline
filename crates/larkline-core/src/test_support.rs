//! Test-only in-memory fakes and a lightweight runtime harness for core tests.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use serde_json::json;

use larkline_kernel::config::{AgentKind, ProfileConfig, RootConfig};
use larkline_kernel::domain::agent_event::AgentEventEnvelope;
use larkline_kernel::domain::capabilities::{AgentAvailability, AgentCapabilities};
use larkline_kernel::domain::message::InboundMessage;

use crate::application::durable_runtime::DurableRuntime;
use crate::application::outbox::{OutboxTransport, OutboxTransportError};
use crate::application::owner::OwnerGate;
use crate::application::presentation::cards::*;
use crate::application::run::{CoreRuntime, CoreRuntimeDeps, RunLimiter};
use crate::domain::cot::{CotCompleteReason, CotEvent, CotRef};
use crate::domain::durable::{OutboxEntry, OutboxStatus, RecoverableTurn, StoredEvent, TurnOrigin};
use crate::domain::ids::MessageId;
use crate::domain::pending::LoadedPending;
use crate::domain::project::ProjectEntry;
use crate::domain::scope_session::SessionEntry;
use crate::domain::scope_settings::ScopeSettings;
use crate::ports::agent::{AgentError, AgentRuntime, AgentRuntimeSnapshot, AgentSessionSummary};
use crate::ports::agent_driver::AgentDriver;
use crate::ports::callback::{CallbackAuthPort, CallbackTokenPort};
use crate::ports::cards::CardRenderer;
use crate::ports::chat::{ChatInfo, ChatProvisionError, ChatProvisioner};
use crate::ports::cot::{CotPortError, CotTransportPort};
use crate::ports::durable::{
    AgentSessionRepository, CleanupReport, DurableMaintenancePort, DurableTransactionPort,
    EventRepository, EventWriteResult, InboundMessageRepository, InteractionRepository,
    InteractionWriteResult, OutboxRepository, TurnFinalizeResult, TurnRepository, TurnTransition,
};
use crate::ports::media::{MediaResolverPort, NormalizedAttachment};
use crate::ports::owner::{OwnerDirectory, OwnerInfo};
use crate::ports::platform::{
    PlatformError, PlatformPort, PlatformStream, ReactionPort, StreamTarget,
};
use crate::ports::repositories::{
    KeystoreStatus, PendingRepository, ProfileRepository, ProjectRepository, RepositoryError,
    ScopeSettingsRepository, SessionRepository, WorkspaceRepository,
};
use larkline_kernel::domain::card::RenderedCard as CoreRenderedCard;
use larkline_kernel::domain::{
    AgentError as KernelAgentError, AgentSession, AgentSessionRecordId, EventId, InteractionId,
    InteractionResponse, InteractionStatus, PendingInteraction, ProviderId, SessionId, Turn,
    TurnId, TurnStatus,
};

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

    pub fn resume_for_agent(&self, chat_id: &str, agent: AgentKind, cwd: &str) -> Option<&str> {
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
        self.data.insert(
            chat_id.to_string(),
            SessionEntry {
                session_id: Some(session_id.to_string()),
                cwd: Some(cwd.to_string()),
                agent_id: None,
                updated_at: now_ms(),
                idle_timeout_minutes: idle,
                agent_sessions,
            },
        );
        self.save()
    }

    pub fn set_agent(
        &mut self,
        chat_id: &str,
        agent: AgentKind,
        session_id: &str,
        cwd: &str,
    ) -> Result<(), RepositoryError> {
        let existing = self.data.get(chat_id);
        let idle = existing.and_then(|entry| entry.idle_timeout_minutes);
        let mut agent_sessions = existing
            .map(|entry| entry.agent_sessions.clone())
            .unwrap_or_default();
        let now = now_ms();
        agent_sessions.insert(
            agent,
            crate::domain::scope_session::AgentSessionSlot {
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
            },
        );
        self.save()
    }

    pub fn fill_legacy_agent(&mut self, fallback_agent: AgentKind) -> usize {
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
        fallback_agent: AgentKind,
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
            Some(entry) if entry.idle_timeout_minutes.is_some() || entry.agent_id.is_some() => {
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
        agent: AgentKind,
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
        agent: AgentKind,
        session_id: &str,
        cwd: &str,
    ) -> Result<(), RepositoryError> {
        self.0.lock().await.set_agent(scope, agent, session_id, cwd)
    }

    async fn clear(&self, scope: &str) -> Result<(), RepositoryError> {
        self.0.lock().await.clear(scope)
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

    async fn fill_legacy_agent(&self, fallback: AgentKind) -> Result<usize, RepositoryError> {
        let mut store = self.0.lock().await;
        let filled = store.fill_legacy_agent(fallback);
        if filled > 0 {
            store.save()?;
        }
        Ok(filled)
    }

    async fn migrate_legacy_agent(&self, fallback: AgentKind) -> Result<usize, RepositoryError> {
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
        crate::domain::project::validate_project_name(name)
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
    pub updated_cards: StdMutex<Vec<String>>,
    pub reply_text: StdMutex<Vec<(String, String)>>,
}

impl TestPlatform {
    pub fn new() -> Self {
        Self::default()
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
        _card: &CoreRenderedCard,
    ) -> Result<MessageId, PlatformError> {
        self.sent_cards.lock().unwrap().push("om_card".to_string());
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
        _card: &CoreRenderedCard,
    ) -> Result<MessageId, PlatformError> {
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
        _card: CoreRenderedCard,
        _element_id: &str,
    ) -> Result<Box<dyn PlatformStream>, PlatformError> {
        Err(PlatformError::Other(
            "test transport has no stream".to_string(),
        ))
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

impl CardRenderer for TestCards {
    fn render_conversation_card(
        &self,
        _view: &crate::domain::view_model::ConversationView,
        _options: &CardRenderOptions,
    ) -> CoreRenderedCard {
        empty_card()
    }
    fn render_markdown_card(
        &self,
        _view: &crate::domain::view_model::ConversationView,
        _options: &CardRenderOptions,
    ) -> CoreRenderedCard {
        empty_card()
    }
    fn permission_card(&self, _input: &PermissionCardInput<'_>) -> CoreRenderedCard {
        empty_card()
    }
    fn permission_decided_card(
        &self,
        _locale: larkline_i18n::DisplayLocale,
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
        _locale: larkline_i18n::DisplayLocale,
        _status: &str,
        _answers: &[(String, String)],
    ) -> CoreRenderedCard {
        empty_card()
    }
    fn new_session_step1_card(&self, _input: &NewSessionStep1CardInput<'_>) -> CoreRenderedCard {
        empty_card()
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
        _locale: larkline_i18n::DisplayLocale,
        _message: &str,
    ) -> CoreRenderedCard {
        empty_card()
    }
    fn panel_card(&self, _input: &PanelCardInput<'_>) -> CoreRenderedCard {
        empty_card()
    }
}

struct TestWorktrees;

#[async_trait]
impl crate::ports::workspace::WorktreeManager for TestWorktrees {
    async fn create(
        &self,
        spec: &crate::domain::workspace_policy::WorktreeSpec,
    ) -> Result<crate::domain::workspace_policy::WorktreeInfo, crate::ports::workspace::WorktreeError>
    {
        Ok(crate::domain::workspace_policy::WorktreeInfo {
            path: spec.worktree.clone(),
            branch: Some(spec.branch.clone()),
            head: None,
        })
    }

    async fn list(
        &self,
        _repository: &std::path::Path,
    ) -> Result<
        Vec<crate::domain::workspace_policy::WorktreeInfo>,
        crate::ports::workspace::WorktreeError,
    > {
        Ok(Vec::new())
    }

    async fn remove(
        &self,
        _worktree: &std::path::Path,
    ) -> Result<(), crate::ports::workspace::WorktreeError> {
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
    fn kind(&self) -> AgentKind;
    async fn availability(&self) -> AgentAvailability;
    async fn capabilities(&self, project: Option<&Path>) -> AgentCapabilities;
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
        operation: crate::ports::agent::SessionOperation,
    ) -> Result<crate::ports::agent::SessionOperationOutcome, AgentError> {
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
    profile: ProfileConfig,
    default_binary: PathBuf,
    overrides: StdMutex<BTreeMap<AgentKind, Arc<dyn TestAgentAdapter>>>,
}

impl FakeAgentRuntime {
    pub fn new(profile: ProfileConfig, default_binary: PathBuf) -> Self {
        Self {
            profile,
            default_binary,
            overrides: StdMutex::new(BTreeMap::new()),
        }
    }

    pub fn register(&self, adapter: Arc<dyn TestAgentAdapter>) {
        self.overrides
            .lock()
            .unwrap()
            .insert(adapter.kind(), adapter);
    }

    fn override_for(&self, kind: AgentKind) -> Option<Arc<dyn TestAgentAdapter>> {
        self.overrides.lock().unwrap().get(&kind).cloned()
    }

    fn binary_for(&self, kind: AgentKind) -> Option<PathBuf> {
        if let Some(binaries) = self
            .profile
            .agents
            .as_ref()
            .and_then(|agents| agents.binaries.as_ref())
            && let Some(path) = binaries.get(&kind)
        {
            return Some(PathBuf::from(path));
        }
        if kind == self.profile.default_agent() {
            return Some(self.default_binary.clone());
        }
        None
    }
}

#[async_trait]
impl AgentRuntime for FakeAgentRuntime {
    fn is_enabled(&self, kind: AgentKind) -> bool {
        self.profile.enabled_agents().contains(&kind)
    }

    async fn availability(&self, kind: AgentKind) -> AgentAvailability {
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

    async fn capabilities(&self, kind: AgentKind, project: Option<&Path>) -> AgentCapabilities {
        if let Some(adapter) = self.override_for(kind) {
            return adapter.capabilities(project).await;
        }
        let availability = self.availability(kind).await;
        AgentCapabilities::from_availability(kind, &availability)
    }

    async fn runtime_snapshot(
        &self,
        kind: AgentKind,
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
        kind: AgentKind,
        cwd: &Path,
        native_session_id: Option<&str>,
        model: Option<&str>,
        operation: crate::ports::agent::SessionOperation,
    ) -> Result<crate::ports::agent::SessionOperationOutcome, AgentError> {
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
        kind: AgentKind,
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
        _kind: AgentKind,
        _session_id: &str,
        _cwd: &Path,
        _model: Option<&str>,
        _effort: Option<&str>,
    ) -> Result<(), AgentError> {
        Ok(())
    }

    async fn driver(
        &self,
        kind: AgentKind,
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

#[derive(Default)]
struct TestDurableData {
    turns: Vec<Turn>,
    turn_origins: HashMap<TurnId, TurnOrigin>,
    final_replies: HashMap<TurnId, serde_json::Value>,
    unknown_reasons: HashMap<TurnId, String>,
    events: Vec<StoredEvent>,
    interactions: HashMap<InteractionId, PendingInteraction>,
    outbox: Vec<OutboxEntry>,
    agent_sessions: HashMap<AgentSessionRecordId, AgentSession>,
    inbound: HashSet<String>,
    chat_task_groups: HashMap<String, crate::application::chat_task::ChatTaskGroup>,
    chat_task_states: HashMap<String, Vec<crate::ports::task::AgentTaskState>>,
}

#[derive(Default)]
pub struct TestDurableStore {
    data: StdMutex<TestDurableData>,
}

impl TestDurableStore {
    fn lock(&self) -> std::sync::MutexGuard<'_, TestDurableData> {
        self.data.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub fn turn_count(&self) -> usize {
        self.lock().turns.len()
    }

    pub fn event_count(&self) -> usize {
        self.lock().events.len()
    }

    pub fn turn_statuses(&self) -> Vec<TurnStatus> {
        self.lock().turns.iter().map(|turn| turn.status).collect()
    }

    pub fn agent_session(&self, id: &AgentSessionRecordId) -> Option<AgentSession> {
        self.lock().agent_sessions.get(id).cloned()
    }

    pub fn final_replies(&self) -> Vec<(TurnId, serde_json::Value)> {
        self.lock()
            .final_replies
            .iter()
            .map(|(id, payload)| (id.clone(), payload.clone()))
            .collect()
    }
}

#[async_trait]
impl TurnRepository for TestDurableStore {
    async fn insert(&self, turn: &Turn) -> Result<(), RepositoryError> {
        let mut data = self.lock();
        if data.turns.iter().any(|existing| {
            existing.id == turn.id || existing.idempotency_key == turn.idempotency_key
        }) {
            return Err(RepositoryError::new("duplicate turn"));
        }
        data.turns.push(turn.clone());
        Ok(())
    }
    async fn get(&self, id: &TurnId) -> Result<Option<Turn>, RepositoryError> {
        Ok(self
            .lock()
            .turns
            .iter()
            .find(|turn| &turn.id == id)
            .cloned())
    }
    async fn find_by_idempotency_key(&self, key: &str) -> Result<Option<Turn>, RepositoryError> {
        Ok(self
            .lock()
            .turns
            .iter()
            .find(|turn| turn.idempotency_key == key)
            .cloned())
    }
    async fn update_status(
        &self,
        id: &TurnId,
        expected: TurnStatus,
        next: TurnStatus,
        error: Option<&KernelAgentError>,
    ) -> Result<bool, RepositoryError> {
        let mut data = self.lock();
        let Some(turn) = data.turns.iter_mut().find(|turn| &turn.id == id) else {
            return Ok(false);
        };
        if turn.status != expected {
            return Ok(false);
        }
        turn.status = next;
        turn.error = error.cloned();
        if next.is_terminal() {
            turn.completed_at = Some(chrono::Utc::now());
        }
        Ok(true)
    }
    async fn list_by_session(&self, session_id: &SessionId) -> Result<Vec<Turn>, RepositoryError> {
        Ok(self
            .lock()
            .turns
            .iter()
            .filter(|turn| &turn.session_id == session_id)
            .cloned()
            .collect())
    }
    async fn next_sequence(&self, session_id: &SessionId) -> Result<u64, RepositoryError> {
        Ok(self
            .lock()
            .turns
            .iter()
            .filter(|turn| &turn.session_id == session_id)
            .map(|turn| turn.sequence)
            .max()
            .unwrap_or(0)
            + 1)
    }
    async fn list_recoverable(&self) -> Result<Vec<RecoverableTurn>, RepositoryError> {
        let data = self.lock();
        Ok(data
            .turns
            .iter()
            .filter(|turn| !turn.status.is_terminal())
            .map(|turn| RecoverableTurn {
                turn: turn.clone(),
                provider_id: data
                    .agent_sessions
                    .get(&turn.agent_session_id)
                    .map(|session| session.provider_id.clone())
                    .unwrap_or_else(|| ProviderId::new("unknown")),
                native_session_id: data
                    .agent_sessions
                    .get(&turn.agent_session_id)
                    .and_then(|session| session.native_session_id.clone()),
                runtime_id: None,
                origin: data.turn_origins.get(&turn.id).cloned(),
                final_reply: data.final_replies.get(&turn.id).cloned(),
            })
            .collect())
    }
    async fn update_status_with_reason(
        &self,
        id: &TurnId,
        expected: TurnStatus,
        next: TurnStatus,
        error: Option<&KernelAgentError>,
        unknown_reason: Option<&str>,
    ) -> Result<bool, RepositoryError> {
        let changed = self.update_status(id, expected, next, error).await?;
        if changed {
            let mut data = self.lock();
            if next == TurnStatus::Unknown {
                if let Some(reason) = unknown_reason {
                    data.unknown_reasons.insert(id.clone(), reason.to_string());
                }
            } else {
                data.unknown_reasons.remove(id);
            }
        }
        Ok(changed)
    }
    async fn save_final_reply(
        &self,
        id: &TurnId,
        payload: &serde_json::Value,
    ) -> Result<(), RepositoryError> {
        self.lock()
            .final_replies
            .insert(id.clone(), payload.clone());
        Ok(())
    }
    async fn final_reply(&self, id: &TurnId) -> Result<Option<serde_json::Value>, RepositoryError> {
        Ok(self.lock().final_replies.get(id).cloned())
    }
    async fn unknown_reasons(
        &self,
        limit: usize,
    ) -> Result<Vec<(TurnId, String)>, RepositoryError> {
        Ok(self
            .lock()
            .unknown_reasons
            .iter()
            .take(limit)
            .map(|(id, reason)| (id.clone(), reason.clone()))
            .collect())
    }
    async fn save_origin(&self, id: &TurnId, origin: &TurnOrigin) -> Result<(), RepositoryError> {
        self.lock().turn_origins.insert(id.clone(), origin.clone());
        Ok(())
    }

    async fn origin(&self, id: &TurnId) -> Result<Option<TurnOrigin>, RepositoryError> {
        Ok(self.lock().turn_origins.get(id).cloned())
    }

    async fn count_unknown(&self) -> Result<usize, RepositoryError> {
        Ok(self
            .lock()
            .turns
            .iter()
            .filter(|turn| turn.status == TurnStatus::Unknown)
            .count())
    }

    async fn unknown_ids(&self, limit: usize) -> Result<Vec<TurnId>, RepositoryError> {
        Ok(self
            .lock()
            .turns
            .iter()
            .filter(|turn| turn.status == TurnStatus::Unknown)
            .take(limit)
            .map(|turn| turn.id.clone())
            .collect())
    }
}

#[async_trait]
impl EventRepository for TestDurableStore {
    async fn append(
        &self,
        event: &AgentEventEnvelope,
        persisted_at: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, RepositoryError> {
        let mut data = self.lock();
        if data
            .events
            .iter()
            .any(|existing| existing.envelope.event_id == event.event_id)
        {
            return Ok(false);
        }
        if data.events.iter().any(|existing| {
            existing.envelope.agent_session_id == event.agent_session_id
                && existing.envelope.sequence == event.sequence
        }) {
            return Err(RepositoryError::new("event sequence conflict"));
        }
        data.events.push(StoredEvent {
            envelope: event.clone(),
            persisted_at,
        });
        Ok(true)
    }
    async fn list_by_session(
        &self,
        session_id: &SessionId,
    ) -> Result<Vec<StoredEvent>, RepositoryError> {
        let mut events: Vec<_> = self
            .lock()
            .events
            .iter()
            .filter(|event| &event.envelope.session_id == session_id)
            .cloned()
            .collect();
        events.sort_by_key(|event| event.envelope.sequence);
        Ok(events)
    }
    async fn list_by_turn(&self, turn_id: &TurnId) -> Result<Vec<StoredEvent>, RepositoryError> {
        let mut events: Vec<_> = self
            .lock()
            .events
            .iter()
            .filter(|event| event.envelope.turn_id.as_ref() == Some(turn_id))
            .cloned()
            .collect();
        events.sort_by_key(|event| event.envelope.sequence);
        Ok(events)
    }
    async fn get(&self, event_id: &EventId) -> Result<Option<StoredEvent>, RepositoryError> {
        Ok(self
            .lock()
            .events
            .iter()
            .find(|event| &event.envelope.event_id == event_id)
            .cloned())
    }
    async fn latest_sequence(
        &self,
        agent_session_id: &AgentSessionRecordId,
    ) -> Result<Option<u64>, RepositoryError> {
        Ok(self
            .lock()
            .events
            .iter()
            .filter(|event| &event.envelope.agent_session_id == agent_session_id)
            .map(|event| event.envelope.sequence)
            .max())
    }
    async fn prune_before(
        &self,
        cutoff: chrono::DateTime<chrono::Utc>,
        retain_critical: bool,
    ) -> Result<usize, RepositoryError> {
        let mut data = self.lock();
        let before = data.events.len();
        data.events.retain(|event| {
            event.persisted_at >= cutoff
                || (retain_critical
                    && crate::application::events::ingestor::is_critical_event(
                        &event.envelope.event,
                    ))
        });
        Ok(before - data.events.len())
    }
}

#[async_trait]
impl InteractionRepository for TestDurableStore {
    async fn insert(&self, interaction: &PendingInteraction) -> Result<(), RepositoryError> {
        let mut data = self.lock();
        if data.interactions.contains_key(&interaction.id) {
            return Err(RepositoryError::new("interaction already exists"));
        }
        data.interactions
            .insert(interaction.id.clone(), interaction.clone());
        Ok(())
    }
    async fn get(&self, id: &InteractionId) -> Result<Option<PendingInteraction>, RepositoryError> {
        Ok(self.lock().interactions.get(id).cloned())
    }
    async fn list_pending(&self) -> Result<Vec<PendingInteraction>, RepositoryError> {
        Ok(self
            .lock()
            .interactions
            .values()
            .filter(|interaction| !interaction.status.is_terminal())
            .cloned()
            .collect())
    }
    async fn list_by_turn(
        &self,
        turn_id: &TurnId,
    ) -> Result<Vec<PendingInteraction>, RepositoryError> {
        Ok(self
            .lock()
            .interactions
            .values()
            .filter(|interaction| &interaction.turn_id == turn_id)
            .cloned()
            .collect())
    }
    async fn resolve(
        &self,
        id: &InteractionId,
        status: InteractionStatus,
        responder_user_id: Option<&str>,
        response: Option<&InteractionResponse>,
        responded_at: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, RepositoryError> {
        let mut data = self.lock();
        let Some(interaction) = data.interactions.get_mut(id) else {
            return Ok(false);
        };
        if interaction.status.is_terminal() {
            return Ok(false);
        }
        interaction.status = status;
        interaction.responder_user_id = responder_user_id.map(str::to_string);
        interaction.response = response.cloned();
        interaction.responded_at = Some(responded_at);
        Ok(true)
    }
    async fn cancel_for_turn(
        &self,
        turn_id: &TurnId,
        reason: &str,
    ) -> Result<usize, RepositoryError> {
        let mut data = self.lock();
        let now = chrono::Utc::now();
        let mut count = 0;
        for interaction in data.interactions.values_mut() {
            if &interaction.turn_id == turn_id && !interaction.status.is_terminal() {
                interaction.status = InteractionStatus::Cancelled;
                interaction.response = Some(InteractionResponse::Cancelled {
                    reason: reason.to_string(),
                });
                interaction.responded_at = Some(now);
                count += 1;
            }
        }
        Ok(count)
    }
    async fn expire_due(
        &self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<usize, RepositoryError> {
        let mut data = self.lock();
        let mut count = 0;
        for interaction in data.interactions.values_mut() {
            if !interaction.status.is_terminal()
                && interaction.expires_at.is_some_and(|expires| expires <= now)
            {
                interaction.status = InteractionStatus::Expired;
                interaction.responded_at = Some(now);
                count += 1;
            }
        }
        Ok(count)
    }
}

#[async_trait]
impl OutboxRepository for TestDurableStore {
    async fn enqueue(&self, entry: &OutboxEntry) -> Result<bool, RepositoryError> {
        let mut data = self.lock();
        if data.outbox.iter().any(|existing| {
            existing.destination == entry.destination
                && existing.aggregate_id == entry.aggregate_id
                && existing.aggregate_version == entry.aggregate_version
        }) {
            return Ok(false);
        }
        data.outbox.push(entry.clone());
        Ok(true)
    }
    async fn oldest_active_created_at(
        &self,
    ) -> Result<Option<chrono::DateTime<chrono::Utc>>, RepositoryError> {
        Ok(self
            .lock()
            .outbox
            .iter()
            .filter(|entry| entry.status != OutboxStatus::Sent)
            .map(|entry| entry.created_at)
            .min())
    }

    async fn get(&self, id: &str) -> Result<Option<OutboxEntry>, RepositoryError> {
        Ok(self
            .lock()
            .outbox
            .iter()
            .find(|entry| entry.id == id)
            .cloned())
    }
    async fn due(
        &self,
        now: chrono::DateTime<chrono::Utc>,
        limit: usize,
    ) -> Result<Vec<OutboxEntry>, RepositoryError> {
        Ok(self
            .lock()
            .outbox
            .iter()
            .filter(|entry| entry.is_due(now))
            .take(limit)
            .cloned()
            .collect())
    }
    async fn claim(
        &self,
        id: &str,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Option<OutboxEntry>, RepositoryError> {
        let mut data = self.lock();
        let Some(entry) = data.outbox.iter_mut().find(|entry| entry.id == id) else {
            return Ok(None);
        };
        if !entry.is_due(now) {
            return Ok(None);
        }
        entry.status = OutboxStatus::Sending;
        entry.next_attempt_at = Some(now);
        Ok(Some(entry.clone()))
    }
    async fn mark_sent(
        &self,
        id: &str,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), RepositoryError> {
        if let Some(entry) = self.lock().outbox.iter_mut().find(|entry| entry.id == id) {
            entry.status = OutboxStatus::Sent;
            entry.sent_at = Some(now);
        }
        Ok(())
    }
    async fn mark_retry(
        &self,
        id: &str,
        attempts: u32,
        next: chrono::DateTime<chrono::Utc>,
        error: &str,
    ) -> Result<(), RepositoryError> {
        if let Some(entry) = self.lock().outbox.iter_mut().find(|entry| entry.id == id) {
            entry.status = OutboxStatus::Retry;
            entry.attempts = attempts;
            entry.next_attempt_at = Some(next);
            entry.last_error = Some(error.to_string());
        }
        Ok(())
    }
    async fn mark_dead_letter(&self, id: &str, error: &str) -> Result<(), RepositoryError> {
        if let Some(entry) = self.lock().outbox.iter_mut().find(|entry| entry.id == id) {
            entry.status = OutboxStatus::DeadLetter;
            entry.last_error = Some(error.to_string());
        }
        Ok(())
    }
    async fn pending_count(&self) -> Result<usize, RepositoryError> {
        Ok(self
            .lock()
            .outbox
            .iter()
            .filter(|entry| !matches!(entry.status, OutboxStatus::Sent | OutboxStatus::DeadLetter))
            .count())
    }

    async fn dead_letters(&self, limit: usize) -> Result<Vec<OutboxEntry>, RepositoryError> {
        Ok(self
            .lock()
            .outbox
            .iter()
            .filter(|entry| entry.status == OutboxStatus::DeadLetter)
            .take(limit)
            .cloned()
            .collect())
    }

    async fn dead_letter_count(&self) -> Result<usize, RepositoryError> {
        Ok(self
            .lock()
            .outbox
            .iter()
            .filter(|entry| entry.status == OutboxStatus::DeadLetter)
            .count())
    }

    async fn requeue_dead_letter(
        &self,
        id: &str,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, RepositoryError> {
        let mut data = self.lock();
        let Some(entry) = data
            .outbox
            .iter_mut()
            .find(|entry| entry.id == id && entry.status == OutboxStatus::DeadLetter)
        else {
            return Ok(false);
        };
        entry.status = OutboxStatus::Pending;
        entry.attempts = 0;
        entry.next_attempt_at = Some(now);
        entry.last_error = None;
        entry.sent_at = None;
        Ok(true)
    }

    async fn purge_dead_letters(&self, id: Option<&str>) -> Result<usize, RepositoryError> {
        let mut data = self.lock();
        let before = data.outbox.len();
        data.outbox.retain(|entry| {
            entry.status != OutboxStatus::DeadLetter || id.is_some_and(|target| entry.id != target)
        });
        Ok(before - data.outbox.len())
    }
}

#[async_trait]
impl AgentSessionRepository for TestDurableStore {
    async fn upsert(&self, session: &AgentSession) -> Result<(), RepositoryError> {
        self.lock()
            .agent_sessions
            .insert(session.id.clone(), session.clone());
        Ok(())
    }
    async fn get(
        &self,
        id: &AgentSessionRecordId,
    ) -> Result<Option<AgentSession>, RepositoryError> {
        Ok(self.lock().agent_sessions.get(id).cloned())
    }
    async fn list_by_session(
        &self,
        session_id: &SessionId,
    ) -> Result<Vec<AgentSession>, RepositoryError> {
        Ok(self
            .lock()
            .agent_sessions
            .values()
            .filter(|session| &session.session_id == session_id)
            .cloned()
            .collect())
    }
    async fn find_resumable(
        &self,
        session_id: &SessionId,
        provider_id: &ProviderId,
    ) -> Result<Option<AgentSession>, RepositoryError> {
        Ok(self
            .lock()
            .agent_sessions
            .values()
            .filter(|session| {
                &session.session_id == session_id
                    && &session.provider_id == provider_id
                    && session.native_session_id.is_some()
            })
            .max_by_key(|session| session.id.0.clone())
            .cloned())
    }
}

#[async_trait]
impl DurableTransactionPort for TestDurableStore {
    async fn append_event_with_turn_transition(
        &self,
        event: &AgentEventEnvelope,
        persisted_at: chrono::DateTime<chrono::Utc>,
        transition: Option<&TurnTransition>,
    ) -> Result<EventWriteResult, RepositoryError> {
        let mut data = self.lock();
        if data.events.iter().any(|stored| {
            stored.envelope.event_id == event.event_id
                || (stored.envelope.agent_session_id == event.agent_session_id
                    && stored.envelope.sequence == event.sequence)
        }) {
            return Ok(EventWriteResult::default());
        }
        data.events.push(StoredEvent {
            envelope: event.clone(),
            persisted_at,
        });
        let mut turn_updated = false;
        if let Some(transition) = transition
            && transition.expected.can_transition_to(transition.next)
            && let Some(turn) = data
                .turns
                .iter_mut()
                .find(|turn| turn.id == transition.turn_id && turn.status == transition.expected)
        {
            turn.status = transition.next;
            turn.error = transition.error.clone();
            if transition.next.is_terminal() {
                turn.completed_at = Some(chrono::Utc::now());
            }
            turn_updated = true;
        }
        Ok(EventWriteResult {
            appended: true,
            turn_updated,
        })
    }

    async fn insert_interaction_with_turn_transition(
        &self,
        interaction: &PendingInteraction,
        transition: Option<&TurnTransition>,
    ) -> Result<InteractionWriteResult, RepositoryError> {
        let mut data = self.lock();
        if data.interactions.contains_key(&interaction.id) {
            return Err(RepositoryError::new("duplicate interaction"));
        }
        data.interactions
            .insert(interaction.id.clone(), interaction.clone());
        let mut turn_updated = false;
        if let Some(transition) = transition
            && transition.expected.can_transition_to(transition.next)
            && let Some(turn) = data
                .turns
                .iter_mut()
                .find(|turn| turn.id == transition.turn_id && turn.status == transition.expected)
        {
            turn.status = transition.next;
            turn.error = transition.error.clone();
            turn_updated = true;
        }
        Ok(InteractionWriteResult {
            changed: true,
            turn_updated,
        })
    }

    async fn resolve_interaction_with_turn_transition(
        &self,
        id: &InteractionId,
        status: InteractionStatus,
        responder_user_id: Option<&str>,
        response: Option<&InteractionResponse>,
        responded_at: chrono::DateTime<chrono::Utc>,
        transition: Option<&TurnTransition>,
    ) -> Result<InteractionWriteResult, RepositoryError> {
        let mut data = self.lock();
        let Some(interaction) = data.interactions.get_mut(id) else {
            return Ok(InteractionWriteResult::default());
        };
        if interaction.status.is_terminal() {
            return Ok(InteractionWriteResult::default());
        }
        interaction.status = status;
        interaction.responder_user_id = responder_user_id.map(str::to_string);
        interaction.response = response.cloned();
        interaction.responded_at = Some(responded_at);
        let mut turn_updated = false;
        if let Some(transition) = transition
            && transition.expected.can_transition_to(transition.next)
            && let Some(turn) = data
                .turns
                .iter_mut()
                .find(|turn| turn.id == transition.turn_id && turn.status == transition.expected)
        {
            turn.status = transition.next;
            turn.error = transition.error.clone();
            turn_updated = true;
        }
        Ok(InteractionWriteResult {
            changed: true,
            turn_updated,
        })
    }

    async fn finalize_turn_with_outbox(
        &self,
        transition: &TurnTransition,
        outbox: &OutboxEntry,
    ) -> Result<TurnFinalizeResult, RepositoryError> {
        let mut data = self.lock();
        let Some(turn) = data
            .turns
            .iter_mut()
            .find(|turn| turn.id == transition.turn_id)
        else {
            return Ok(TurnFinalizeResult::default());
        };
        let allowed = transition.expected.can_transition_to(transition.next)
            || (transition.next == TurnStatus::Cancelled
                && transition
                    .expected
                    .can_transition_to(TurnStatus::Cancelling));
        if turn.status != transition.expected || !allowed {
            return Ok(TurnFinalizeResult::default());
        }
        turn.status = transition.next;
        turn.error = transition.error.clone();
        if transition.next.is_terminal() {
            turn.completed_at = Some(chrono::Utc::now());
        }
        let duplicate = data.outbox.iter().any(|existing| {
            existing.destination == outbox.destination
                && existing.aggregate_id == outbox.aggregate_id
                && existing.aggregate_version == outbox.aggregate_version
        });
        let outbox_enqueued = if duplicate {
            false
        } else {
            data.outbox.push(outbox.clone());
            true
        };
        Ok(TurnFinalizeResult {
            turn_updated: true,
            outbox_enqueued,
        })
    }
}

#[async_trait]
impl InboundMessageRepository for TestDurableStore {
    async fn mark_seen(
        &self,
        message_id: &str,
        _scope: &str,
        _received_at: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, RepositoryError> {
        Ok(self.lock().inbound.insert(message_id.to_string()))
    }
}

#[derive(Default)]
pub struct TestOutboxTransport {
    deliveries: StdMutex<Vec<OutboxEntry>>,
    failures: std::sync::atomic::AtomicUsize,
}

impl TestOutboxTransport {
    pub fn fail_next(&self, count: usize) {
        self.failures
            .store(count, std::sync::atomic::Ordering::SeqCst);
    }
}

#[async_trait]
impl OutboxTransport for TestOutboxTransport {
    async fn deliver(&self, entry: &OutboxEntry, _key: &str) -> Result<(), OutboxTransportError> {
        let failures = self
            .failures
            .fetch_update(
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
                |remaining| remaining.checked_sub(1),
            )
            .is_ok();
        if failures {
            return Err(OutboxTransportError::retryable(
                "injected outbox transport failure",
            ));
        }
        self.deliveries
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(entry.clone());
        Ok(())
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
            profile,
            owner_source,
            agent_binary,
            Arc::new(tokens),
            None,
            Arc::new(TestMedia),
            Arc::new(TestPlatform::new()),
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
            profile,
            owner_source,
            root.join("nonexistent-agent"),
            Arc::new(TestTokens),
            Some(callback_auth),
            Arc::new(TestMedia),
            Arc::new(TestPlatform::new()),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn build(
        root: &Path,
        profile: ProfileConfig,
        owner_source: Arc<dyn OwnerDirectory>,
        agent_binary: PathBuf,
        tokens: Arc<dyn CallbackTokenPort>,
        callback_auth: Option<Arc<dyn CallbackAuthPort>>,
        media: Arc<dyn MediaResolverPort>,
        platform: Arc<TestPlatform>,
    ) -> Arc<Self> {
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

#[async_trait]
impl DurableMaintenancePort for TestDurableStore {
    async fn cleanup_before(
        &self,
        _session_cutoff: Option<chrono::DateTime<chrono::Utc>>,
        outbox_cutoff: Option<chrono::DateTime<chrono::Utc>>,
        _inbound_cutoff: Option<chrono::DateTime<chrono::Utc>>,
        _operations_cutoff: Option<chrono::DateTime<chrono::Utc>>,
        delete_audit: bool,
        dry_run: bool,
    ) -> Result<CleanupReport, RepositoryError> {
        let mut data = self.lock();
        let is_old_settled = |entry: &OutboxEntry| {
            matches!(
                entry.status,
                crate::domain::durable::OutboxStatus::Sent
                    | crate::domain::durable::OutboxStatus::DeadLetter
            ) && outbox_cutoff.is_some_and(|cutoff| entry.created_at < cutoff)
        };
        let outbox_candidates = data
            .outbox
            .iter()
            .filter(|entry| is_old_settled(entry))
            .count();
        if !dry_run && outbox_candidates > 0 {
            data.outbox.retain(|entry| !is_old_settled(entry));
        }
        Ok(CleanupReport {
            dry_run,
            audit_deleted: delete_audit,
            outbox: outbox_candidates,
            ..CleanupReport::default()
        })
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

impl crate::ports::task::ChatTaskRepository for TestDurableStore {
    fn save_group(
        &self,
        group: &crate::application::chat_task::ChatTaskGroup,
    ) -> Result<(), RepositoryError> {
        self.lock()
            .chat_task_groups
            .insert(group.id.clone(), group.clone());
        Ok(())
    }

    fn load_groups(
        &self,
    ) -> Result<Vec<crate::application::chat_task::ChatTaskGroup>, RepositoryError> {
        Ok(self.lock().chat_task_groups.values().cloned().collect())
    }

    fn save_states(
        &self,
        group_id: &str,
        states: &[crate::ports::task::AgentTaskState],
    ) -> Result<(), RepositoryError> {
        self.lock()
            .chat_task_states
            .insert(group_id.to_string(), states.to_vec());
        Ok(())
    }

    fn load_states(
        &self,
        group_id: &str,
    ) -> Result<Vec<crate::ports::task::AgentTaskState>, RepositoryError> {
        Ok(self
            .lock()
            .chat_task_states
            .get(group_id)
            .cloned()
            .unwrap_or_default())
    }
}
