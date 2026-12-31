use super::*;

/// Input for an audited interaction resolution transaction.
pub struct AuditedInteractionResolution<'a> {
    pub id: &'a InteractionId,
    pub status: InteractionStatus,
    pub responder_user_id: Option<&'a str>,
    pub response: Option<&'a InteractionResponse>,
    pub responded_at: DateTime<Utc>,
    pub transition: Option<&'a TurnTransition>,
    pub action: &'a str,
    pub operator: &'a str,
    pub reason: &'a str,
}

impl SqliteStore {
    /// Synchronous integrity check used by CLI doctor and `db verify`.
    pub fn verify_integrity_sync(
        &self,
    ) -> Result<larkline_contract::ports::durable::IntegrityReport, RepositoryError> {
        let conn = self.lock_conn();
        super::super::maintenance::verify_integrity(&conn)
    }

    /// Apply repaired cleanup of orphan rows (`dry_run` only counts).
    pub fn repair_integrity_sync(
        &self,
        dry_run: bool,
    ) -> Result<super::super::maintenance::RepairReport, RepositoryError> {
        let mut conn = self.lock_conn();
        super::super::maintenance::repair_integrity(&mut conn, dry_run)
    }

    /// Checkpoint the WAL after a repair/cleanup pass. Best-effort.
    pub fn wal_checkpoint_sync(&self) -> Result<(), RepositoryError> {
        let conn = self.lock_conn();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .map_err(|error| RepositoryError::new(format!("wal checkpoint: {error}")))
    }

    /// Non-blocking periodic WAL checkpoint.
    pub fn wal_checkpoint_passive_sync(&self) -> Result<(), RepositoryError> {
        let conn = self.lock_conn();
        conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);")
            .map_err(|error| RepositoryError::new(format!("wal passive checkpoint: {error}")))
    }

    /// Reclaim free pages when explicitly requested by an operator.
    pub fn vacuum_sync(&self) -> Result<(), RepositoryError> {
        let conn = self.lock_conn();
        conn.execute_batch("VACUUM;")
            .map_err(|error| RepositoryError::new(format!("sqlite vacuum: {error}")))
    }

    /// Recreate missing schema tables/indexes from current DDL. Returns the
    /// number of missing tables found before repair.
    pub fn recreate_missing_tables_sync(&self) -> Result<usize, RepositoryError> {
        let conn = self.lock_conn();
        super::super::schema::recreate_missing_tables(&conn).map_err(RepositoryError::new)
    }

    pub fn record_outbox_operation(
        &self,
        outbox_id: &str,
        action: &str,
        operator: &str,
        reason: &str,
    ) -> Result<(), RepositoryError> {
        if operator.trim().is_empty() || reason.trim().is_empty() {
            return Err(RepositoryError::new(
                "outbox operation requires non-empty operator and reason",
            ));
        }
        let conn = self.lock_conn();
        conn.execute(
            "INSERT INTO outbox_operations (outbox_id, action, operator, reason, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                outbox_id,
                action,
                operator,
                reason,
                codec::fmt_ts(Utc::now())
            ],
        )
        .map_err(repo_err)?;
        Ok(())
    }

    pub fn record_interaction_operation(
        &self,
        interaction_id: &str,
        action: &str,
        operator: &str,
        reason: &str,
        old_status: Option<&str>,
        new_status: Option<&str>,
    ) -> Result<(), RepositoryError> {
        if operator.trim().is_empty() || reason.trim().is_empty() {
            return Err(RepositoryError::new(
                "interaction operation requires non-empty operator and reason",
            ));
        }
        let conn = self.lock_conn();
        conn.execute(
            "INSERT INTO interaction_operations \
             (interaction_id, action, operator, reason, old_status, new_status, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                interaction_id,
                action,
                operator.trim(),
                reason.trim(),
                old_status,
                new_status,
                codec::fmt_ts(Utc::now())
            ],
        )
        .map_err(repo_err)?;
        Ok(())
    }

    /// Resolve an interaction, transition its turn and record the operator
    /// audit row in one SQLite transaction.
    pub async fn resolve_interaction_with_turn_transition_and_audit(
        &self,
        request: AuditedInteractionResolution<'_>,
    ) -> Result<InteractionWriteResult, RepositoryError> {
        let AuditedInteractionResolution {
            id,
            status,
            responder_user_id,
            response,
            responded_at,
            transition,
            action,
            operator,
            reason,
        } = request;
        if operator.trim().is_empty() || reason.trim().is_empty() {
            return Err(RepositoryError::new(
                "interaction operation requires non-empty operator and reason",
            ));
        }
        let id = id.clone();
        let responder_user_id = responder_user_id.map(str::to_string);
        let response = response.cloned();
        let transition = transition.cloned();
        let action = action.to_string();
        let operator = operator.trim().to_string();
        let reason = reason.trim().to_string();
        self.run_blocking(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(repo_err)?;
            let old_status: Option<String> = tx
                .query_row(
                    "SELECT status FROM pending_interactions WHERE id = ?1",
                    params![id.as_str()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(repo_err)?;
            let changed = resolve_interaction(
                &tx,
                &id,
                status,
                responder_user_id.as_deref(),
                response.as_ref(),
                responded_at,
            )?;
            let mut turn_updated = false;
            if changed && let Some(transition) = transition.as_ref() {
                turn_updated = update_turn_status(
                    &tx,
                    &transition.turn_id,
                    transition.expected,
                    transition.next,
                    transition.error.as_ref(),
                )?;
            }
            if changed {
                let old_status = old_status.ok_or_else(|| {
                    RepositoryError::new("interaction disappeared during audited resolution")
                })?;
                tx.execute(
                    "INSERT INTO interaction_operations \
                     (interaction_id, action, operator, reason, old_status, new_status, created_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![
                        id.as_str(),
                        action,
                        operator,
                        reason,
                        old_status,
                        codec::interaction_status_str(status),
                        codec::fmt_ts(responded_at)
                    ],
                )
                .map_err(repo_err)?;
            }
            tx.commit().map_err(repo_err)?;
            Ok(InteractionWriteResult {
                changed,
                turn_updated,
            })
        })
        .await
    }

    pub fn interaction_operations(
        &self,
        interaction_id: &str,
    ) -> Result<Vec<InteractionOperation>, RepositoryError> {
        let conn = self.lock_conn();
        let mut stmt = conn
            .prepare(
                "SELECT action, operator, reason, old_status, new_status, created_at \
                 FROM interaction_operations WHERE interaction_id = ?1 ORDER BY id ASC",
            )
            .map_err(repo_err)?;
        let rows = stmt
            .query_map(params![interaction_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, String>(5)?,
                ))
            })
            .map_err(repo_err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(repo_err)?;
        rows.into_iter()
            .map(
                |(action, operator, reason, old_status, new_status, created_at)| {
                    Ok(InteractionOperation {
                        action,
                        operator,
                        reason,
                        old_status,
                        new_status,
                        created_at: codec::parse_ts(&created_at)?,
                    })
                },
            )
            .collect()
    }

    pub fn outbox_operations(
        &self,
        outbox_id: &str,
    ) -> Result<Vec<OutboxOperation>, RepositoryError> {
        let conn = self.lock_conn();
        let mut stmt = conn
            .prepare(
                "SELECT action, operator, reason, created_at FROM outbox_operations \
                 WHERE outbox_id = ?1 ORDER BY id ASC",
            )
            .map_err(repo_err)?;
        let rows = stmt
            .query_map(params![outbox_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })
            .map_err(repo_err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(repo_err)?;
        rows.into_iter()
            .map(|(action, operator, reason, created_at)| {
                Ok(OutboxOperation {
                    action,
                    operator,
                    reason,
                    created_at: codec::parse_ts(&created_at)?,
                })
            })
            .collect()
    }
}
