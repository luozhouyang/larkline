use chrono::Utc;

use larkline_contract::ports::agent_driver::DriverContext;
use larkline_kernel::domain::{
    AgentCapabilities, AgentError, ProviderId, ProviderSnapshot, RuntimeId,
};

use super::AgentRuntimeManager;
use super::runtime_error;

impl AgentRuntimeManager {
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
