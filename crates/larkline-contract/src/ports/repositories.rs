//! Repository ports implemented by persistence adapters.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use larkline_kernel::config::{ProfileConfig, ProviderId, RootConfig};

use crate::model::pending::LoadedPending;
use crate::model::project::ProjectEntry;
use crate::model::scope_session::SessionEntry;
use crate::model::scope_settings::ScopeSettings;

/// Error returned by repository ports. Persistence adapters stringify their
/// concrete I/O error type so the domain stays independent of persistence.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct RepositoryError(pub String);

impl RepositoryError {
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl From<String> for RepositoryError {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for RepositoryError {
    fn from(value: &str) -> Self {
        Self(value.to_string())
    }
}

#[async_trait]
pub trait SessionRepository: Send + Sync {
    async fn raw(&self, scope: &str) -> Result<Option<SessionEntry>, RepositoryError>;
    async fn resume_for_agent(
        &self,
        scope: &str,
        agent: ProviderId,
        cwd: &str,
    ) -> Result<Option<String>, RepositoryError>;
    async fn entries(&self) -> Result<BTreeMap<String, SessionEntry>, RepositoryError>;
    async fn set(&self, scope: &str, session_id: &str, cwd: &str) -> Result<(), RepositoryError>;
    async fn set_agent(
        &self,
        scope: &str,
        agent: ProviderId,
        session_id: &str,
        cwd: &str,
    ) -> Result<(), RepositoryError>;
    async fn clear(&self, scope: &str) -> Result<(), RepositoryError>;
    async fn clear_agent(&self, scope: &str, agent: ProviderId) -> Result<(), RepositoryError>;
    async fn set_title(&self, scope: &str, title: Option<&str>) -> Result<(), RepositoryError>;
    async fn clear_all_sessions(&self, scope: &str) -> Result<(), RepositoryError>;
    async fn idle_timeout_minutes(&self, scope: &str) -> Result<Option<u64>, RepositoryError>;
    async fn set_idle_timeout_minutes(
        &self,
        scope: &str,
        minutes: u64,
    ) -> Result<(), RepositoryError>;
    async fn clear_idle_timeout_override(&self, scope: &str) -> Result<bool, RepositoryError>;
    async fn fill_legacy_agent(&self, fallback: ProviderId) -> Result<usize, RepositoryError>;
    async fn migrate_legacy_agent(&self, fallback: ProviderId) -> Result<usize, RepositoryError>;
    async fn save(&self) -> Result<(), RepositoryError>;
    fn path(&self) -> Option<&Path> {
        None
    }
}

#[async_trait]
pub trait WorkspaceRepository: Send + Sync {
    async fn default_dir(&self) -> Option<String>;
    async fn set_default_dir(&self, dir: &str) -> Result<(), RepositoryError>;
    async fn cwd_for(&self, scope: &str) -> Option<String>;
    async fn set(&self, scope: &str, path: &str) -> Result<(), RepositoryError>;
    async fn clear(&self, scope: &str) -> Result<bool, RepositoryError>;
    async fn list_cwds(
        &self,
        prefix: Option<&str>,
    ) -> Result<BTreeMap<String, String>, RepositoryError>;
    async fn list_named(&self) -> Result<BTreeMap<String, String>, RepositoryError>;
    async fn get_named(&self, name: &str) -> Option<String>;
    async fn save_named(&self, name: &str, path: &str) -> Result<(), RepositoryError>;
    async fn remove_named(&self, name: &str) -> Result<bool, RepositoryError>;
    async fn flush(&self) -> Result<(), RepositoryError>;
}

#[async_trait]
pub trait ProjectRepository: Send + Sync {
    async fn get(&self, name: &str) -> Result<Option<ProjectEntry>, RepositoryError>;
    async fn list(&self) -> Result<Vec<ProjectEntry>, RepositoryError>;
    async fn upsert(
        &self,
        name: &str,
        path: &str,
        realpath: &str,
        now_ms: u64,
    ) -> Result<ProjectEntry, RepositoryError>;
    async fn remove(&self, name: &str) -> Result<bool, RepositoryError>;
    async fn save(&self) -> Result<(), RepositoryError>;
}

#[async_trait]
pub trait ScopeSettingsRepository: Send + Sync {
    async fn get(&self, scope: &str) -> Result<Option<ScopeSettings>, RepositoryError>;
    async fn entries(&self) -> Result<BTreeMap<String, ScopeSettings>, RepositoryError>;
    async fn set(&self, scope: &str, settings: ScopeSettings) -> Result<(), RepositoryError>;
    async fn remove(&self, scope: &str) -> Result<bool, RepositoryError>;
    async fn save(&self) -> Result<(), RepositoryError>;
}

/// Pending queue persistence port (specific message type injected by core).
pub trait PendingRepository<T: Send + Sync>: Send + Sync {
    fn load(&self, now_ms: i64) -> LoadedPending<T>;
    fn save(&self, scopes: &[(String, Vec<T>)], now_ms: i64) -> Result<(), String>;
    fn ttl(&self) -> Duration;
}

/// Profile/config persistence port. Synchronous because existing config
/// operations are small locked file operations performed inside handlers.
pub trait ProfileRepository: Send + Sync {
    fn load_root(&self) -> Result<Option<RootConfig>, RepositoryError>;
    fn load_profile(&self, profile: &str) -> Result<Option<ProfileConfig>, RepositoryError>;
    fn with_config_lock(
        &self,
        mutation: &mut dyn FnMut(&mut RootConfig) -> Result<(), RepositoryError>,
    ) -> Result<(), RepositoryError>;
    fn profile_name(&self) -> String;
    fn config_path(&self) -> Option<&Path> {
        None
    }
    fn default_workspace_dir(&self) -> PathBuf;
    fn keystore_status(&self) -> KeystoreStatus;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeystoreStatus {
    pub exists: bool,
    pub secrets_file: PathBuf,
}
