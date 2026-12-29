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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use larkline_contract::ports::owner::OwnerInfo;
    use larkline_kernel::config::Access;

    struct FakeOwnerDirectory {
        responses: StdMutex<Vec<Result<Option<OwnerInfo>, String>>>,
        calls: AtomicUsize,
    }

    impl FakeOwnerDirectory {
        fn new(responses: Vec<Result<Option<OwnerInfo>, String>>) -> Self {
            Self {
                responses: StdMutex::new(responses),
                calls: AtomicUsize::new(0),
            }
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl OwnerDirectory for FakeOwnerDirectory {
        async fn fetch_owner(&self, _app_id: &str) -> Result<Option<OwnerInfo>, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.responses.lock().unwrap().remove(0)
        }
    }

    fn profile_with_access(access: Access) -> ProfileConfig {
        let mut profile = ProfileConfig::new(
            larkline_kernel::config::ProviderId::new("claude"),
            "app_id",
            larkline_kernel::config::SecretInput::Plain("secret".into()),
            larkline_kernel::config::TenantBrand::Feishu,
        );
        profile.access = Some(access);
        profile
    }

    #[test]
    fn admin_gate_checks_admins_then_legacy_allowed_users_then_runtime_owner() {
        let with_admins = profile_with_access(Access {
            admins: vec!["ou_admin".into()],
            allowed_users: vec!["ou_legacy".into()],
            ..Access::default()
        });
        assert!(can_run_admin_command(&with_admins, None, "ou_admin"));
        assert!(!can_run_admin_command(&with_admins, None, "ou_legacy"));
        assert!(can_run_admin_command(
            &with_admins,
            Some("ou_runtime_owner"),
            "ou_runtime_owner"
        ));

        let legacy_only = profile_with_access(Access {
            admins: vec![],
            allowed_users: vec!["ou_legacy".into()],
            ..Access::default()
        });
        assert!(can_run_admin_command(&legacy_only, None, "ou_legacy"));
        assert!(!can_run_admin_command(&legacy_only, Some(""), ""));
        assert!(!is_runtime_owner(None, "ou_runtime_owner"));
    }

    #[tokio::test]
    async fn owner_gate_caches_success_and_records_refresh_failure() {
        let source = Arc::new(FakeOwnerDirectory::new(vec![
            Ok(Some(OwnerInfo {
                open_id: "ou_owner".into(),
            })),
            Err("temporary outage".into()),
        ]));
        let gate = OwnerGate::with_interval(source.clone(), Duration::from_secs(60));
        let start = Instant::now();

        let first = gate.resolve_at("app", start).await;
        assert_eq!(source.calls(), 1);
        assert_eq!(first.state, OwnerRefreshState::Ok);
        assert_eq!(first.owner_id.as_deref(), Some("ou_owner"));
        assert!(first.error.is_none());

        let cached = gate
            .resolve_at("app", start + Duration::from_secs(30))
            .await;
        assert_eq!(source.calls(), 1, "fresh cache must not call the API");
        assert_eq!(cached.owner_id.as_deref(), Some("ou_owner"));

        let failed = gate
            .resolve_at("app", start + Duration::from_secs(61))
            .await;
        assert_eq!(source.calls(), 2);
        assert_eq!(failed.state, OwnerRefreshState::Failed);
        assert_eq!(failed.error.as_deref(), Some("temporary outage"));
        assert!(failed.refreshed_at.is_some());
    }
}
