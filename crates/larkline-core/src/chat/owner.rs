//! Runtime app-owner cache and admin-command gate.

use std::sync::Arc;
use std::time::{Duration, Instant};

use larkline_kernel::config::ProfileConfig;
use tokio::sync::Mutex;

use larkline_contract::ports::owner::OwnerDirectory;

pub const OWNER_REFRESH_INTERVAL: Duration = Duration::from_secs(30 * 60);
const OWNER_FETCH_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OwnerRefreshState {
    #[default]
    Unknown,
    Ok,
    Failed,
}

impl OwnerRefreshState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Ok => "ok",
            Self::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerSnapshot {
    pub owner_id: Option<String>,
    pub state: OwnerRefreshState,
    pub refreshed_at: Option<Instant>,
    pub error: Option<String>,
}

pub struct OwnerGate {
    source: Arc<dyn OwnerDirectory>,
    refresh_interval: Duration,
    cache: Mutex<OwnerCache>,
}

#[derive(Debug, Default)]
struct OwnerCache {
    owner_id: Option<String>,
    state: OwnerRefreshState,
    refreshed_at: Option<Instant>,
    error: Option<String>,
}

impl OwnerGate {
    pub fn new(source: Arc<dyn OwnerDirectory>) -> Self {
        Self::with_interval(source, OWNER_REFRESH_INTERVAL)
    }

    pub fn with_interval(source: Arc<dyn OwnerDirectory>, refresh_interval: Duration) -> Self {
        Self {
            source,
            refresh_interval,
            cache: Mutex::new(OwnerCache::default()),
        }
    }

    pub async fn owner_id(&self, app_id: &str) -> Option<String> {
        self.resolve_at(app_id, Instant::now()).await.owner_id
    }

    pub async fn snapshot(&self) -> OwnerSnapshot {
        let cache = self.cache.lock().await;
        snapshot(&cache)
    }

    async fn resolve_at(&self, app_id: &str, now: Instant) -> OwnerSnapshot {
        let mut cache = self.cache.lock().await;
        if let Some(refreshed_at) = cache.refreshed_at
            && now.saturating_duration_since(refreshed_at) < self.refresh_interval
        {
            return snapshot(&cache);
        }

        match tokio::time::timeout(OWNER_FETCH_TIMEOUT, self.source.fetch_owner(app_id)).await {
            Ok(Ok(Some(owner))) if !owner.open_id.is_empty() => {
                let owner_id = owner.open_id;
                tracing::info!(app_id, owner_id, "runtime app owner resolved");
                cache.owner_id = Some(owner_id);
                cache.state = OwnerRefreshState::Ok;
                cache.error = None;
            }
            Ok(Ok(_)) => {
                let message = "application owner missing from API response".to_string();
                tracing::warn!(
                    app_id,
                    error = %message,
                    cached_owner = cache.owner_id.as_deref().unwrap_or("-"),
                    "cannot resolve runtime app owner; admin commands fail closed for non-admins"
                );
                cache.state = OwnerRefreshState::Failed;
                cache.error = Some(message);
            }
            Ok(Err(error)) => {
                tracing::warn!(
                    app_id,
                    error = %error,
                    cached_owner = cache.owner_id.as_deref().unwrap_or("-"),
                    "cannot resolve runtime app owner; admin commands fail closed for non-admins"
                );
                cache.state = OwnerRefreshState::Failed;
                cache.error = Some(error);
            }
            Err(_elapsed) => {
                let error = format!(
                    "application owner lookup timed out after {}s",
                    OWNER_FETCH_TIMEOUT.as_secs()
                );
                tracing::warn!(
                    app_id,
                    error = %error,
                    cached_owner = cache.owner_id.as_deref().unwrap_or("-"),
                    "cannot resolve runtime app owner; admin commands fail closed for non-admins"
                );
                cache.state = OwnerRefreshState::Failed;
                cache.error = Some(error);
            }
        }
        cache.refreshed_at = Some(now);
        snapshot(&cache)
    }
}

/// Shared admin-command gate: `access.admins`, legacy `allowed_users`
/// fallback, or the runtime owner.
pub fn can_run_admin_command(
    profile: &ProfileConfig,
    owner_id: Option<&str>,
    sender_id: &str,
) -> bool {
    let Some(access) = profile.access.as_ref() else {
        return is_runtime_owner(owner_id, sender_id);
    };
    if access.admins.iter().any(|id| id == sender_id) {
        return true;
    }
    if access.admins.is_empty() && access.allowed_users.iter().any(|id| id == sender_id) {
        return true;
    }
    is_runtime_owner(owner_id, sender_id)
}

pub fn is_runtime_owner(owner_id: Option<&str>, sender_id: &str) -> bool {
    owner_id.is_some_and(|owner| !owner.is_empty() && owner == sender_id)
}

fn snapshot(cache: &OwnerCache) -> OwnerSnapshot {
    OwnerSnapshot {
        owner_id: cache.owner_id.clone(),
        state: cache.state,
        refreshed_at: cache.refreshed_at,
        error: cache.error.clone(),
    }
}

