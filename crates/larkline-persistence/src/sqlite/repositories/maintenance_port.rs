use super::*;

#[async_trait]
impl larkline_contract::ports::durable::DurableMaintenancePort for SqliteStore {
    async fn cleanup_before(
        &self,
        session_cutoff: Option<DateTime<Utc>>,
        outbox_cutoff: Option<DateTime<Utc>>,
        inbound_cutoff: Option<DateTime<Utc>>,
        operations_cutoff: Option<DateTime<Utc>>,
        delete_audit: bool,
        dry_run: bool,
    ) -> Result<larkline_contract::ports::durable::CleanupReport, RepositoryError> {
        let conn = self.lock_conn();
        super::super::maintenance::cleanup_before(
            &conn,
            session_cutoff,
            outbox_cutoff,
            inbound_cutoff,
            operations_cutoff,
            delete_audit,
            dry_run,
        )
    }

    async fn verify_integrity(
        &self,
    ) -> Result<larkline_contract::ports::durable::IntegrityReport, RepositoryError> {
        self.verify_integrity_sync()
    }

    async fn diagnostics(
        &self,
    ) -> Result<larkline_contract::ports::durable::MaintenanceDiagnostics, RepositoryError> {
        let conn = self.lock_conn();
        maintenance_diagnostics(&conn)
    }

    async fn checkpoint_wal_passive(&self) -> Result<(), RepositoryError> {
        self.wal_checkpoint_passive_sync()
    }

    async fn acquire_maintenance_lease(
        &self,
        owner: &str,
        ttl_secs: u64,
    ) -> Result<bool, RepositoryError> {
        let conn = self.lock_conn();
        let now = Utc::now();
        let until = now + chrono::Duration::seconds(ttl_secs.min(i64::MAX as u64) as i64);
        conn.execute(
            "INSERT OR IGNORE INTO maintenance_state (id, updated_at) VALUES ('cleanup', ?1)",
            params![codec::fmt_ts(now)],
        )
        .map_err(repo_err)?;
        let changed = conn
            .execute(
                "UPDATE maintenance_state SET lease_owner = ?1, lease_until = ?2, updated_at = ?3 \
                 WHERE id = 'cleanup' \
                   AND (lease_owner IS NULL OR lease_owner = ?1 OR lease_until IS NULL OR lease_until < ?3)",
                params![owner, codec::fmt_ts(until), codec::fmt_ts(now)],
            )
            .map_err(repo_err)?;
        Ok(changed == 1)
    }

    async fn renew_maintenance_lease(
        &self,
        owner: &str,
        ttl_secs: u64,
    ) -> Result<bool, RepositoryError> {
        let conn = self.lock_conn();
        let now = Utc::now();
        let until = now + chrono::Duration::seconds(ttl_secs.min(i64::MAX as u64) as i64);
        let changed = conn
            .execute(
                "UPDATE maintenance_state SET lease_until = ?1, updated_at = ?2 \
                 WHERE id = 'cleanup' AND lease_owner = ?3 \
                   AND (lease_until IS NULL OR lease_until >= ?2)",
                params![codec::fmt_ts(until), codec::fmt_ts(now), owner],
            )
            .map_err(repo_err)?;
        Ok(changed == 1)
    }

    async fn release_maintenance_lease(&self, owner: &str) -> Result<(), RepositoryError> {
        let conn = self.lock_conn();
        conn.execute(
            "UPDATE maintenance_state SET lease_owner = NULL, lease_until = NULL, updated_at = ?1 \
             WHERE id = 'cleanup' AND lease_owner = ?2",
            params![codec::fmt_ts(Utc::now()), owner],
        )
        .map_err(repo_err)?;
        Ok(())
    }

    async fn record_maintenance_task(
        &self,
        task: &str,
        success: bool,
        summary: &str,
        duration_ms: Option<u64>,
    ) -> Result<(), RepositoryError> {
        if task.trim().is_empty() {
            return Err(RepositoryError::new("maintenance task name is required"));
        }
        let conn = self.lock_conn();
        let now = codec::fmt_ts(Utc::now());
        conn.execute(
            "INSERT INTO maintenance_state \
             (id, last_run_at, last_success, last_summary, last_duration_ms, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?2) \
             ON CONFLICT(id) DO UPDATE SET last_run_at = excluded.last_run_at, \
                 last_success = excluded.last_success, last_summary = excluded.last_summary, \
                 last_duration_ms = excluded.last_duration_ms, updated_at = excluded.updated_at",
            params![
                task.trim(),
                now,
                i64::from(success),
                summary,
                duration_ms.map(|value| value.min(i64::MAX as u64) as i64)
            ],
        )
        .map_err(repo_err)?;
        Ok(())
    }
}
