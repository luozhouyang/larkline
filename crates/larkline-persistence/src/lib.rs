//! File-backed persistence adapters for larkline.
//!
//! All legacy JSON file formats, paths, locking, atomic writes and keystore
//! encryption live here. The crate implements core repository/view ports.

pub mod atomic;
pub mod env;
pub mod error;
pub mod keystore;
pub mod lock;
pub mod migration;
pub mod paths;
pub mod pending_store;
pub mod project;
pub mod repositories;
pub mod scope_settings;
pub mod session;
pub mod sqlite;
pub mod store;
pub mod workspace;

pub use error::{CoreError, Result};
pub use keystore::Keystore;
pub use larkline_contract::model::project::validate_project_name;
pub use lock::FileLock;
pub use migration::{MigrateReport, ProjectConflict, migrate_legacy_state};
pub use paths::AppPaths;
pub use pending_store::{DEFAULT_PENDING_TTL, LoadedPending, PendingLoadStats, PendingStore};
pub use project::{MAX_PROJECT_NAME_CHARS, ProjectStore, is_valid_project_name};
pub use repositories::{
    FilePendingRepository, FileProfileRepository, FileProjectRepository,
    FileScopeSettingsRepository, FileSessionRepository, FileWorkspaceRepository,
};
pub use scope_settings::{ScopeSettings, ScopeSettingsStore};
pub use session::{SessionEntry, SessionStore};
pub use store::{
    active_profile_name, create_profile, list_profile_names, load_or_default, load_root,
    require_active_profile, save_root, with_config_lock,
};
pub use workspace::{ChatWorkspace, WorkspaceStore};

impl larkline_contract::model::settings::WorkspaceView for WorkspaceStore {
    fn cwd_for(&self, scope: &str) -> Option<&str> {
        WorkspaceStore::cwd_for(self, scope)
    }

    fn default_dir(&self) -> Option<&str> {
        WorkspaceStore::default_dir(self)
    }
}

impl larkline_contract::model::settings::ProjectView for ProjectStore {
    fn get(&self, name: &str) -> Option<&larkline_contract::model::project::ProjectEntry> {
        ProjectStore::get(self, name)
    }
}

impl larkline_contract::model::settings::ScopeSettingsView for ScopeSettingsStore {
    fn get(&self, scope: &str) -> Option<&larkline_contract::model::scope_settings::ScopeSettings> {
        ScopeSettingsStore::get(self, scope)
    }
}
