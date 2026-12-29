//! File-backed implementations of core repository ports.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use serde::{Serialize, de::DeserializeOwned};
use tokio::sync::Mutex;

use larkline_contract::model::pending::LoadedPending;
use larkline_contract::model::project::ProjectEntry;
use larkline_contract::model::scope_session::SessionEntry;
use larkline_contract::model::scope_settings::ScopeSettings;
use larkline_contract::ports::repositories::{
    KeystoreStatus, PendingRepository, ProfileRepository, ProjectRepository, RepositoryError,
    ScopeSettingsRepository, SessionRepository, WorkspaceRepository,
};
use larkline_kernel::config::{ProfileConfig, ProviderId, RootConfig};

use crate::error::CoreError;
use crate::keystore::Keystore;
use crate::pending_store::PendingStore;
use crate::project::ProjectStore;
use crate::scope_settings::ScopeSettingsStore;
use crate::session::SessionStore;
use crate::store;
use crate::workspace::WorkspaceStore;

fn repo_error(error: CoreError) -> RepositoryError {
    RepositoryError(error.to_string())
}

pub struct FileSessionRepository {
    path: PathBuf,
    store: Mutex<SessionStore>,
}

impl FileSessionRepository {
    pub fn load(path: impl Into<PathBuf>) -> Result<Self, CoreError> {
        let path = path.into();
        let store = SessionStore::load(path.clone())?;
        Ok(Self {
            path,
            store: Mutex::new(store),
        })
    }

    pub fn from_store(store: SessionStore) -> Self {
        let path = store.path().to_path_buf();
        Self {
            path,
            store: Mutex::new(store),
        }
    }
}

#[async_trait]
impl SessionRepository for FileSessionRepository {
    async fn raw(&self, scope: &str) -> Result<Option<SessionEntry>, RepositoryError> {
        Ok(self.store.lock().await.raw(scope).cloned())
    }

    async fn resume_for_agent(
        &self,
        scope: &str,
        agent: ProviderId,
        cwd: &str,
    ) -> Result<Option<String>, RepositoryError> {
        Ok(self
            .store
            .lock()
            .await
            .resume_for_agent(scope, agent, cwd)
            .map(str::to_string))
    }

    async fn entries(&self) -> Result<BTreeMap<String, SessionEntry>, RepositoryError> {
        Ok(self.store.lock().await.entries().clone())
    }

    async fn set(&self, scope: &str, session_id: &str, cwd: &str) -> Result<(), RepositoryError> {
        self.store
            .lock()
            .await
            .set(scope, session_id, cwd)
            .map_err(repo_error)
    }

    async fn set_agent(
        &self,
        scope: &str,
        agent: ProviderId,
        session_id: &str,
        cwd: &str,
    ) -> Result<(), RepositoryError> {
        self.store
            .lock()
            .await
            .set_agent(scope, agent, session_id, cwd)
            .map_err(repo_error)
    }

    async fn clear(&self, scope: &str) -> Result<(), RepositoryError> {
        self.store.lock().await.clear(scope).map_err(repo_error)
    }

    async fn clear_agent(&self, scope: &str, agent: ProviderId) -> Result<(), RepositoryError> {
        self.store
            .lock()
            .await
            .clear_agent(scope, agent)
            .map_err(repo_error)
    }

    async fn set_title(&self, scope: &str, title: Option<&str>) -> Result<(), RepositoryError> {
        self.store
            .lock()
            .await
            .set_title(scope, title)
            .map_err(repo_error)
    }

    async fn clear_all_sessions(&self, scope: &str) -> Result<(), RepositoryError> {
        self.store
            .lock()
            .await
            .clear_all_sessions(scope)
            .map_err(repo_error)
    }

    async fn idle_timeout_minutes(&self, scope: &str) -> Result<Option<u64>, RepositoryError> {
        Ok(self.store.lock().await.idle_timeout_minutes(scope))
    }

    async fn set_idle_timeout_minutes(
        &self,
        scope: &str,
        minutes: u64,
    ) -> Result<(), RepositoryError> {
        self.store
            .lock()
            .await
            .set_idle_timeout_minutes(scope, minutes)
            .map_err(repo_error)
    }

    async fn clear_idle_timeout_override(&self, scope: &str) -> Result<bool, RepositoryError> {
        self.store
            .lock()
            .await
            .clear_idle_timeout_override(scope)
            .map_err(repo_error)
    }

    async fn fill_legacy_agent(&self, fallback: ProviderId) -> Result<usize, RepositoryError> {
        let mut store = self.store.lock().await;
        let filled = store.fill_legacy_agent(fallback);
        if filled > 0 {
            store.save().map_err(repo_error)?;
        }
        Ok(filled)
    }

    async fn migrate_legacy_agent(&self, fallback: ProviderId) -> Result<usize, RepositoryError> {
        self.store
            .lock()
            .await
            .migrate_legacy_agent(fallback)
            .map_err(repo_error)
    }

    async fn save(&self) -> Result<(), RepositoryError> {
        self.store.lock().await.save().map_err(repo_error)
    }

    fn path(&self) -> Option<&Path> {
        Some(&self.path)
    }
}

pub struct FileWorkspaceRepository {
    store: Mutex<WorkspaceStore>,
}

impl FileWorkspaceRepository {
    pub fn load(
        path: impl Into<PathBuf>,
        default_dir: impl AsRef<Path>,
    ) -> Result<Self, CoreError> {
        Ok(Self {
            store: Mutex::new(WorkspaceStore::load_with_default(path, default_dir)?),
        })
    }

    pub fn from_store(store: WorkspaceStore) -> Self {
        Self {
            store: Mutex::new(store),
        }
    }
}

#[async_trait]
impl WorkspaceRepository for FileWorkspaceRepository {
    async fn default_dir(&self) -> Option<String> {
        self.store.lock().await.default_dir().map(str::to_string)
    }

    async fn set_default_dir(&self, dir: &str) -> Result<(), RepositoryError> {
        self.store
            .lock()
            .await
            .set_default_dir(dir)
            .map_err(repo_error)
    }

    async fn cwd_for(&self, scope: &str) -> Option<String> {
        self.store.lock().await.cwd_for(scope).map(str::to_string)
    }

    async fn set(&self, scope: &str, path: &str) -> Result<(), RepositoryError> {
        self.store.lock().await.set(scope, path).map_err(repo_error)
    }

    async fn clear(&self, scope: &str) -> Result<bool, RepositoryError> {
        self.store.lock().await.clear(scope).map_err(repo_error)
    }

    async fn list_cwds(
        &self,
        prefix: Option<&str>,
    ) -> Result<BTreeMap<String, String>, RepositoryError> {
        Ok(self.store.lock().await.list_cwds(prefix))
    }

    async fn list_named(&self) -> Result<BTreeMap<String, String>, RepositoryError> {
        Ok(self.store.lock().await.list_named())
    }

    async fn get_named(&self, name: &str) -> Option<String> {
        self.store.lock().await.get_named(name).map(str::to_string)
    }

    async fn save_named(&self, name: &str, path: &str) -> Result<(), RepositoryError> {
        self.store
            .lock()
            .await
            .save_named(name, path)
            .map_err(repo_error)
    }

    async fn remove_named(&self, name: &str) -> Result<bool, RepositoryError> {
        self.store
            .lock()
            .await
            .remove_named(name)
            .map_err(repo_error)
    }

    async fn flush(&self) -> Result<(), RepositoryError> {
        self.store.lock().await.flush().map_err(repo_error)
    }
}

pub struct FileProjectRepository {
    store: Mutex<ProjectStore>,
}

impl FileProjectRepository {
    pub fn load(path: impl Into<PathBuf>) -> Result<Self, CoreError> {
        Ok(Self {
            store: Mutex::new(ProjectStore::load(path)?),
        })
    }

    pub fn from_store(store: ProjectStore) -> Self {
        Self {
            store: Mutex::new(store),
        }
    }
}

#[async_trait]
impl ProjectRepository for FileProjectRepository {
    async fn get(&self, name: &str) -> Result<Option<ProjectEntry>, RepositoryError> {
        Ok(self.store.lock().await.get(name).cloned())
    }

    async fn list(&self) -> Result<Vec<ProjectEntry>, RepositoryError> {
        Ok(self
            .store
            .lock()
            .await
            .list()
            .into_iter()
            .cloned()
            .collect())
    }

    async fn upsert(
        &self,
        name: &str,
        path: &str,
        realpath: &str,
        now_ms: u64,
    ) -> Result<ProjectEntry, RepositoryError> {
        let mut store = self.store.lock().await;
        store
            .upsert(name, path, realpath, now_ms)
            .map_err(repo_error)?;
        Ok(store
            .get(name)
            .cloned()
            .expect("upserted project entry exists"))
    }

    async fn remove(&self, name: &str) -> Result<bool, RepositoryError> {
        self.store.lock().await.remove(name).map_err(repo_error)
    }

    async fn save(&self) -> Result<(), RepositoryError> {
        self.store.lock().await.save().map_err(repo_error)
    }
}

pub struct FileScopeSettingsRepository {
    store: Mutex<ScopeSettingsStore>,
}

impl FileScopeSettingsRepository {
    pub fn load(path: impl Into<PathBuf>) -> Result<Self, CoreError> {
        Ok(Self {
            store: Mutex::new(ScopeSettingsStore::load(path)?),
        })
    }

    pub fn from_store(store: ScopeSettingsStore) -> Self {
        Self {
            store: Mutex::new(store),
        }
    }
}

#[async_trait]
impl ScopeSettingsRepository for FileScopeSettingsRepository {
    async fn get(&self, scope: &str) -> Result<Option<ScopeSettings>, RepositoryError> {
        Ok(self.store.lock().await.get(scope).cloned())
    }

    async fn entries(&self) -> Result<BTreeMap<String, ScopeSettings>, RepositoryError> {
        Ok(self.store.lock().await.entries().clone())
    }

    async fn set(&self, scope: &str, settings: ScopeSettings) -> Result<(), RepositoryError> {
        self.store
            .lock()
            .await
            .set(scope, settings)
            .map_err(repo_error)
    }

    async fn remove(&self, scope: &str) -> Result<bool, RepositoryError> {
        self.store.lock().await.remove(scope).map_err(repo_error)
    }

    async fn save(&self) -> Result<(), RepositoryError> {
        self.store.lock().await.save().map_err(repo_error)
    }
}

/// File-backed pending repository. Cloning keeps sharing the same path and
/// queued-at map (the underlying [`PendingStore`] is cheaply cloneable).
#[derive(Debug)]
pub struct FilePendingRepository<T> {
    store: PendingStore<T>,
}

impl<T> Clone for FilePendingRepository<T> {
    fn clone(&self) -> Self {
        Self {
            store: self.store.clone(),
        }
    }
}

impl<T> FilePendingRepository<T>
where
    T: Serialize + DeserializeOwned,
{
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            store: PendingStore::new(path),
        }
    }

    pub fn with_ttl(mut self, ttl: Duration) -> Self {
        self.store = self.store.with_ttl(ttl);
        self
    }
}

impl<T> PendingRepository<T> for FilePendingRepository<T>
where
    T: Serialize + DeserializeOwned + Send + Sync,
{
    fn load(&self, now_ms: i64) -> LoadedPending<T> {
        self.store.load(now_ms)
    }

    fn save(&self, scopes: &[(String, Vec<T>)], now_ms: i64) -> Result<(), String> {
        self.store.save(scopes, now_ms)
    }

    fn ttl(&self) -> Duration {
        self.store.ttl()
    }
}

/// Config/profile repository over the compatibility `config.json` file.
pub struct FileProfileRepository {
    config_file: PathBuf,
    profile: String,
    default_workspace_dir: PathBuf,
    secrets_file: PathBuf,
    keystore_salt_file: PathBuf,
}

impl FileProfileRepository {
    pub fn new(
        config_file: PathBuf,
        profile: impl Into<String>,
        default_workspace_dir: PathBuf,
        secrets_file: PathBuf,
        keystore_salt_file: PathBuf,
    ) -> Self {
        Self {
            config_file,
            profile: profile.into(),
            default_workspace_dir,
            secrets_file,
            keystore_salt_file,
        }
    }
}

impl ProfileRepository for FileProfileRepository {
    fn load_root(&self) -> Result<Option<RootConfig>, RepositoryError> {
        store::load_root(&self.config_file).map_err(repo_error)
    }

    fn load_profile(&self, profile: &str) -> Result<Option<ProfileConfig>, RepositoryError> {
        let root = store::load_root(&self.config_file).map_err(repo_error)?;
        Ok(root
            .as_ref()
            .and_then(|root| root.profile(profile))
            .cloned())
    }

    fn with_config_lock(
        &self,
        mutation: &mut dyn FnMut(&mut RootConfig) -> Result<(), RepositoryError>,
    ) -> Result<(), RepositoryError> {
        store::with_config_lock(&self.config_file, |root| {
            mutation(root).map_err(|error| CoreError::Message(error.to_string()))
        })
        .map_err(repo_error)
    }

    fn profile_name(&self) -> String {
        self.profile.clone()
    }

    fn config_path(&self) -> Option<&Path> {
        Some(&self.config_file)
    }

    fn default_workspace_dir(&self) -> PathBuf {
        self.default_workspace_dir.clone()
    }

    fn keystore_status(&self) -> KeystoreStatus {
        let keystore = Keystore::new(self.secrets_file.clone(), self.keystore_salt_file.clone());
        KeystoreStatus {
            exists: keystore.exists(),
            secrets_file: self.secrets_file.clone(),
        }
    }
}
