use super::*;

// ---------------------------------------------------------------------------
// Turns
// ---------------------------------------------------------------------------

type TurnRow = (
    String,
    String,
    String,
    i64,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
);

const TURN_COLUMNS: &str = "id, session_id, agent_session_id, sequence, status, idempotency_key, started_at, completed_at, error_json";

fn parse_turn(row: TurnRow) -> Result<Turn, RepositoryError> {
    let (
        id,
        session_id,
        agent_session_id,
        sequence,
        status,
        idempotency_key,
        started_at,
        completed_at,
        error_json,
    ) = row;
    let error = error_json
        .map(|raw| {
            serde_json::from_str::<AgentError>(&raw)
                .map_err(|err| RepositoryError::new(format!("decode turn error: {err}")))
        })
        .transpose()?;
    Ok(Turn {
        id: TurnId::new(id),
        session_id: SessionId::new(session_id),
        agent_session_id: AgentSessionRecordId::new(agent_session_id),
        sequence: sequence.max(0) as u64,
        status: codec::parse_turn_status(&status)?,
        idempotency_key,
        started_at: codec::parse_opt_ts(started_at.as_deref())?,
        completed_at: codec::parse_opt_ts(completed_at.as_deref())?,
        error,
    })
}

pub(crate) fn get_turn(conn: &Connection, id: &TurnId) -> Result<Option<Turn>, RepositoryError> {
    let row: Option<TurnRow> = conn
        .query_row(
            &format!("SELECT {TURN_COLUMNS} FROM turns WHERE id = ?1"),
            params![id.as_str()],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                    row.get(8)?,
                ))
            },
        )
        .optional()
        .map_err(repo_err)?;
    row.map(parse_turn).transpose()
}

pub(crate) fn find_turn_by_idempotency_key(
    conn: &Connection,
    key: &str,
) -> Result<Option<Turn>, RepositoryError> {
    let row: Option<TurnRow> = conn
        .query_row(
            &format!("SELECT {TURN_COLUMNS} FROM turns WHERE idempotency_key = ?1"),
            params![key],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                    row.get(8)?,
                ))
            },
        )
        .optional()
        .map_err(repo_err)?;
    row.map(parse_turn).transpose()
}

pub(crate) fn insert_turn(conn: &Connection, turn: &Turn) -> Result<(), RepositoryError> {
    // Idempotent by idempotency key: an already-recorded inbound message must
    // not create a second turn.
    if find_turn_by_idempotency_key(conn, &turn.idempotency_key)?.is_some() {
        return Ok(());
    }
    let error_json = codec::error_json(turn.error.as_ref())?;
    let result = conn.execute(
        "INSERT INTO turns \
         (id, session_id, agent_session_id, sequence, status, idempotency_key, input_json, error_json, started_at, completed_at, created_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            turn.id.as_str(),
            turn.session_id.as_str(),
            turn.agent_session_id.as_str(),
            turn.sequence as i64,
            codec::turn_status_str(turn.status),
            turn.idempotency_key,
            "{}",
            error_json,
            codec::opt_ts(turn.started_at),
            codec::opt_ts(turn.completed_at),
            codec::fmt_ts(Utc::now()),
        ],
    );
    match result {
        Ok(_) => Ok(()),
        Err(error) if is_constraint_violation(&error) => {
            // Concurrent writer inserted the same idempotency key first.
            if find_turn_by_idempotency_key(conn, &turn.idempotency_key)?.is_some() {
                Ok(())
            } else {
                Err(repo_err(error))
            }
        }
        Err(error) => Err(repo_err(error)),
    }
}

pub(crate) fn update_turn_status(
    conn: &Connection,
    id: &TurnId,
    expected: TurnStatus,
    next: TurnStatus,
    error: Option<&AgentError>,
) -> Result<bool, RepositoryError> {
    let allowed = expected.can_transition_to(next)
        || (next == TurnStatus::Cancelled && expected.can_transition_to(TurnStatus::Cancelling));
    if !allowed {
        return Ok(false);
    }
    let error_json = codec::error_json(error)?;
    let now = codec::fmt_ts(Utc::now());
    let mark_started = i64::from(matches!(next, TurnStatus::Starting | TurnStatus::Running));
    let mark_completed = i64::from(next.is_terminal());
    let changed = conn
        .execute(
            "UPDATE turns SET \
                status = ?1, \
                error_json = ?2, \
                started_at = CASE WHEN ?3 = 1 THEN COALESCE(started_at, ?4) ELSE started_at END, \
                completed_at = CASE WHEN ?5 = 1 THEN COALESCE(completed_at, ?4) ELSE completed_at END \
             WHERE id = ?6 AND status = ?7",
            params![
                codec::turn_status_str(next),
                error_json,
                mark_started,
                now,
                mark_completed,
                id.as_str(),
                codec::turn_status_str(expected),
            ],
        )
        .map_err(repo_err)?;
    Ok(changed == 1)
}

pub(crate) fn list_turns_by_session(
    conn: &Connection,
    session_id: &SessionId,
) -> Result<Vec<Turn>, RepositoryError> {
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {TURN_COLUMNS} FROM turns WHERE session_id = ?1 ORDER BY sequence ASC, created_at ASC"
        ))
        .map_err(repo_err)?;
    let rows = stmt
        .query_map(params![session_id.as_str()], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
                row.get(7)?,
                row.get(8)?,
            ))
        })
        .map_err(repo_err)?
        .collect::<Result<Vec<TurnRow>, _>>()
        .map_err(repo_err)?;
    rows.into_iter().map(parse_turn).collect()
}

pub(crate) fn next_turn_sequence(
    conn: &Connection,
    session_id: &SessionId,
) -> Result<u64, RepositoryError> {
    let next: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(sequence), 0) + 1 FROM turns WHERE session_id = ?1",
            params![session_id.as_str()],
            |row| row.get(0),
        )
        .map_err(repo_err)?;
    Ok(next.max(0) as u64)
}

pub(crate) fn list_recoverable_turns(
    conn: &Connection,
) -> Result<Vec<RecoverableTurn>, RepositoryError> {
    let mut stmt = conn
        .prepare(
            "SELECT t.id, t.session_id, t.agent_session_id, t.sequence, t.status, \
                    t.idempotency_key, t.started_at, t.completed_at, t.error_json, \
                    COALESCE(a.provider_id, 'unknown'), a.native_session_id, a.runtime_id, \
                    o.profile_id, o.scope, o.chat_id, o.source_message_id, o.reply_mode, \
                    f.payload_json, b.binding_json \
             FROM turns t \
             LEFT JOIN agent_sessions a ON a.id = t.agent_session_id \
             LEFT JOIN turn_origins o ON o.turn_id = t.id \
             LEFT JOIN turn_final_replies f ON f.turn_id = t.id \
             LEFT JOIN turn_card_bindings b ON b.turn_id = t.id \
             WHERE t.status IN ('created','queued','starting','running', \
                                'waiting_for_permission','waiting_for_user_input','cancelling') \
             ORDER BY t.created_at ASC, t.sequence ASC, t.id ASC",
        )
        .map_err(repo_err)?;
    type Row = (
        String,
        String,
        String,
        i64,
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
                row.get(7)?,
                row.get(8)?,
                row.get(9)?,
                row.get(10)?,
                row.get(11)?,
                row.get(12)?,
                row.get(13)?,
                row.get(14)?,
                row.get(15)?,
                row.get(16)?,
                row.get(17)?,
                row.get(18)?,
            ))
        })
        .map_err(repo_err)?
        .collect::<Result<Vec<Row>, _>>()
        .map_err(repo_err)?;

    let mut result = Vec::with_capacity(rows.len());
    for row in rows {
        let (
            id,
            session_id,
            agent_session_id,
            sequence,
            status,
            idempotency_key,
            started_at,
            completed_at,
            error_json,
            provider_id,
            native_session_id,
            runtime_id,
            origin_profile_id,
            origin_scope,
            origin_chat_id,
            origin_source_message_id,
            origin_reply_mode,
            final_reply_json,
            card_binding_json,
        ) = row;
        let turn = parse_turn((
            id,
            session_id,
            agent_session_id,
            sequence,
            status,
            idempotency_key,
            started_at,
            completed_at,
            error_json,
        ))?;
        let origin = match (
            origin_profile_id,
            origin_scope,
            origin_chat_id,
            origin_source_message_id,
            origin_reply_mode,
        ) {
            (
                Some(profile_id),
                Some(scope),
                Some(chat_id),
                Some(source_message_id),
                Some(reply_mode),
            ) => Some(larkline_contract::model::durable::TurnOrigin {
                profile_id: ProfileId::new(profile_id),
                scope,
                chat_id,
                source_message_id,
                reply_mode,
            }),
            _ => None,
        };
        let final_reply = final_reply_json
            .as_deref()
            .and_then(|raw| serde_json::from_str(raw).ok());
        let card_binding = card_binding_json
            .as_deref()
            .and_then(|raw| serde_json::from_str(raw).ok());
        result.push(RecoverableTurn {
            turn,
            provider_id: ProviderId::new(provider_id),
            native_session_id,
            runtime_id: runtime_id.map(RuntimeId::new),
            origin,
            final_reply,
            card_binding,
        });
    }
    Ok(result)
}

#[async_trait]
impl TurnRepository for SqliteStore {
    async fn insert(&self, turn: &Turn) -> Result<(), RepositoryError> {
        let turn = turn.clone();
        self.run_blocking(move |conn| insert_turn(conn, &turn))
            .await
    }

    async fn get(&self, id: &TurnId) -> Result<Option<Turn>, RepositoryError> {
        let id = id.clone();
        self.run_blocking(move |conn| get_turn(conn, &id)).await
    }

    async fn find_by_idempotency_key(&self, key: &str) -> Result<Option<Turn>, RepositoryError> {
        let key = key.to_string();
        self.run_blocking(move |conn| find_turn_by_idempotency_key(conn, &key))
            .await
    }

    async fn update_status(
        &self,
        id: &TurnId,
        expected: TurnStatus,
        next: TurnStatus,
        error: Option<&AgentError>,
    ) -> Result<bool, RepositoryError> {
        let id = id.clone();
        let error = error.cloned();
        self.run_blocking(move |conn| update_turn_status(conn, &id, expected, next, error.as_ref()))
            .await
    }

    async fn list_by_session(&self, session_id: &SessionId) -> Result<Vec<Turn>, RepositoryError> {
        let session_id = session_id.clone();
        self.run_blocking(move |conn| list_turns_by_session(conn, &session_id))
            .await
    }

    async fn next_sequence(&self, session_id: &SessionId) -> Result<u64, RepositoryError> {
        let session_id = session_id.clone();
        self.run_blocking(move |conn| next_turn_sequence(conn, &session_id))
            .await
    }

    async fn list_recoverable(&self) -> Result<Vec<RecoverableTurn>, RepositoryError> {
        self.run_blocking(|conn| list_recoverable_turns(conn)).await
    }

    async fn count_unknown(&self) -> Result<usize, RepositoryError> {
        self.run_blocking(|conn| {
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM turns WHERE status = 'unknown'",
                    [],
                    |row| row.get(0),
                )
                .map_err(repo_err)?;
            Ok(count.max(0) as usize)
        })
        .await
    }

    async fn unknown_ids(&self, limit: usize) -> Result<Vec<TurnId>, RepositoryError> {
        self.run_blocking(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id FROM turns WHERE status = 'unknown' ORDER BY created_at ASC LIMIT ?1",
                )
                .map_err(repo_err)?;
            let rows = stmt
                .query_map(params![limit as i64], |row| row.get::<_, String>(0))
                .map_err(repo_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(repo_err)?;
            Ok(rows.into_iter().map(TurnId::new).collect())
        })
        .await
    }

    async fn unknown_reasons(
        &self,
        limit: usize,
    ) -> Result<Vec<(TurnId, String)>, RepositoryError> {
        self.run_blocking(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, unknown_reason FROM turns \
                     WHERE status = 'unknown' AND unknown_reason IS NOT NULL \
                     ORDER BY created_at ASC LIMIT ?1",
                )
                .map_err(repo_err)?;
            let rows = stmt
                .query_map(params![limit as i64], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(repo_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(repo_err)?;
            Ok(rows
                .into_iter()
                .map(|(id, reason)| (TurnId::new(id), reason))
                .collect())
        })
        .await
    }

    async fn update_status_with_reason(
        &self,
        id: &TurnId,
        expected: TurnStatus,
        next: TurnStatus,
        error: Option<&AgentError>,
        unknown_reason: Option<&str>,
    ) -> Result<bool, RepositoryError> {
        let id = id.clone();
        let error = error.cloned();
        let unknown_reason = unknown_reason.map(str::to_string);
        self.run_blocking(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(repo_err)?;
            let changed = update_turn_status(&tx, &id, expected, next, error.as_ref())?;
            if changed {
                tx.execute(
                    "UPDATE turns SET unknown_reason = ?1 WHERE id = ?2",
                    params![
                        if next == TurnStatus::Unknown {
                            unknown_reason.as_deref()
                        } else {
                            None
                        },
                        id.as_str()
                    ],
                )
                .map_err(repo_err)?;
            }
            tx.commit().map_err(repo_err)?;
            Ok(changed)
        })
        .await
    }

    async fn save_final_reply(
        &self,
        id: &TurnId,
        payload: &serde_json::Value,
    ) -> Result<(), RepositoryError> {
        let id = id.clone();
        let raw = serde_json::to_string(payload)
            .map_err(|err| RepositoryError::new(format!("encode final reply: {err}")))?;
        self.run_blocking(move |conn| {
            conn.execute(
                "INSERT INTO turn_final_replies (turn_id, payload_json, created_at) \
                 VALUES (?1, ?2, ?3) \
                 ON CONFLICT(turn_id) DO UPDATE SET payload_json = excluded.payload_json, \
                     created_at = excluded.created_at",
                params![id.as_str(), raw, codec::fmt_ts(Utc::now())],
            )
            .map_err(repo_err)?;
            Ok(())
        })
        .await
    }

    async fn final_reply(&self, id: &TurnId) -> Result<Option<serde_json::Value>, RepositoryError> {
        let id = id.clone();
        self.run_blocking(move |conn| {
            let raw: Option<String> = conn
                .query_row(
                    "SELECT payload_json FROM turn_final_replies WHERE turn_id = ?1",
                    params![id.as_str()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(repo_err)?;
            raw.as_deref()
                .map(|value| {
                    serde_json::from_str(value)
                        .map_err(|err| RepositoryError::new(format!("decode final reply: {err}")))
                })
                .transpose()
        })
        .await
    }

    async fn save_card_binding(
        &self,
        id: &TurnId,
        binding: &larkline_contract::model::durable::CardDeckBinding,
    ) -> Result<(), RepositoryError> {
        let id = id.clone();
        let raw = serde_json::to_string(binding)
            .map_err(|err| RepositoryError::new(format!("encode card binding: {err}")))?;
        self.run_blocking(move |conn| {
            conn.execute(
                "INSERT INTO turn_card_bindings (turn_id, binding_json, updated_at) \
                 VALUES (?1, ?2, ?3) \
                 ON CONFLICT(turn_id) DO UPDATE SET binding_json = excluded.binding_json, \
                     updated_at = excluded.updated_at",
                params![id.as_str(), raw, codec::fmt_ts(Utc::now())],
            )
            .map_err(repo_err)?;
            Ok(())
        })
        .await
    }

    async fn card_binding(
        &self,
        id: &TurnId,
    ) -> Result<Option<larkline_contract::model::durable::CardDeckBinding>, RepositoryError> {
        let id = id.clone();
        self.run_blocking(move |conn| {
            let raw: Option<String> = conn
                .query_row(
                    "SELECT binding_json FROM turn_card_bindings WHERE turn_id = ?1",
                    params![id.as_str()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(repo_err)?;
            raw.as_deref()
                .map(|value| {
                    serde_json::from_str(value)
                        .map_err(|err| RepositoryError::new(format!("decode card binding: {err}")))
                })
                .transpose()
        })
        .await
    }

    async fn list_by_status(
        &self,
        status: TurnStatus,
        limit: usize,
    ) -> Result<Vec<Turn>, RepositoryError> {
        self.run_blocking(move |conn| {
            let mut stmt = conn
                .prepare(&format!(
                    "SELECT {TURN_COLUMNS} FROM turns WHERE status = ?1 ORDER BY created_at ASC LIMIT ?2"
                ))
                .map_err(repo_err)?;
            let rows = stmt
                .query_map(
                    params![codec::turn_status_str(status), limit as i64],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                            row.get(5)?,
                            row.get(6)?,
                            row.get(7)?,
                            row.get(8)?,
                        ))
                    },
                )
                .map_err(repo_err)?
                .collect::<Result<Vec<TurnRow>, _>>()
                .map_err(repo_err)?;
            rows.into_iter().map(parse_turn).collect()
        })
        .await
    }

    async fn resolve_unknown(
        &self,
        id: &TurnId,
        next: TurnStatus,
        error: Option<&AgentError>,
        operator: &str,
        reason: &str,
    ) -> Result<bool, RepositoryError> {
        if !matches!(
            next,
            TurnStatus::Failed | TurnStatus::Cancelled | TurnStatus::Completed
        ) {
            return Ok(false);
        }
        if operator.trim().is_empty() || reason.trim().is_empty() {
            return Err(RepositoryError::new(
                "turn reconciliation requires non-empty operator and reason",
            ));
        }
        let id = id.clone();
        let error = error.cloned();
        let operator = operator.trim().to_string();
        let reason = reason.trim().to_string();
        self.run_blocking(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(repo_err)?;
            let row: Option<(String, String)> = tx
                .query_row(
                    "SELECT agent_session_id, status FROM turns WHERE id = ?1",
                    params![id.as_str()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(repo_err)?;
            let Some((agent_session_id, current_status)) = row else {
                return Ok(false);
            };
            if current_status != "unknown" {
                return Ok(false);
            }
            if next == TurnStatus::Completed {
                let final_id = format!("outbox-final-{}", id.as_str());
                let aggregate_id = format!("{}:final", id.as_str());
                let has_final_reply: i64 = tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM outbox WHERE id = ?1 OR aggregate_id = ?2)",
                        params![final_id, aggregate_id],
                        |row| row.get(0),
                    )
                    .map_err(repo_err)?;
                if has_final_reply == 0 {
                    return Err(RepositoryError::new(
                        "cannot reconcile Unknown turn as Completed without a final reply outbox entry",
                    ));
                }
            }
            let error_json = codec::error_json(error.as_ref())?;
            let now = codec::fmt_ts(Utc::now());
            let changed = tx
                .execute(
                    "UPDATE turns SET status = ?1, error_json = ?2, completed_at = COALESCE(completed_at, ?3), unknown_reason = NULL WHERE id = ?4 AND status = 'unknown'",
                    params![codec::turn_status_str(next), error_json, now, id.as_str()],
                )
                .map_err(repo_err)?;
            if changed != 1 {
                return Ok(false);
            }
            let session_status = match next {
                TurnStatus::Failed => AgentSessionStatus::Failed,
                TurnStatus::Cancelled | TurnStatus::Completed => AgentSessionStatus::Closed,
                _ => unreachable!("validated terminal target"),
            };
            tx.execute(
                "UPDATE agent_sessions SET status = ?1, updated_at = ?2 WHERE id = ?3",
                params![
                    codec::agent_session_status_str(session_status),
                    now,
                    agent_session_id
                ],
            )
            .map_err(repo_err)?;
            tx.execute(
                "INSERT INTO turn_reconciliations (turn_id, old_status, new_status, operator, reason, created_at) \
                 VALUES (?1, 'unknown', ?2, ?3, ?4, ?5)",
                params![
                    id.as_str(),
                    codec::turn_status_str(next),
                    operator,
                    reason,
                    now
                ],
            )
            .map_err(repo_err)?;
            tx.commit().map_err(repo_err)?;
            Ok(true)
        })
        .await
    }

    async fn reconciliations(
        &self,
        id: &TurnId,
    ) -> Result<Vec<TurnReconciliation>, RepositoryError> {
        let id = id.clone();
        self.run_blocking(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT turn_id, old_status, new_status, operator, reason, created_at \
                     FROM turn_reconciliations WHERE turn_id = ?1 ORDER BY id ASC",
                )
                .map_err(repo_err)?;
            let rows = stmt
                .query_map(params![id.as_str()], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                    ))
                })
                .map_err(repo_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(repo_err)?;
            rows.into_iter()
                .map(
                    |(turn_id, old_status, new_status, operator, reason, created_at)| {
                        Ok(TurnReconciliation {
                            turn_id: TurnId::new(turn_id),
                            old_status: codec::parse_turn_status(&old_status)?,
                            new_status: codec::parse_turn_status(&new_status)?,
                            operator,
                            reason,
                            created_at: codec::parse_ts(&created_at)?,
                        })
                    },
                )
                .collect()
        })
        .await
    }

    async fn save_origin(
        &self,
        id: &TurnId,
        origin: &larkline_contract::model::durable::TurnOrigin,
    ) -> Result<(), RepositoryError> {
        let id = id.clone();
        let origin = origin.clone();
        self.run_blocking(move |conn| {
            conn.execute(
                "INSERT INTO turn_origins (turn_id, profile_id, scope, chat_id, source_message_id, reply_mode, created_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
                 ON CONFLICT(turn_id) DO UPDATE SET profile_id = excluded.profile_id, \
                     scope = excluded.scope, chat_id = excluded.chat_id, \
                     source_message_id = excluded.source_message_id, reply_mode = excluded.reply_mode",
                params![
                    id.as_str(),
                    origin.profile_id.as_str(),
                    origin.scope,
                    origin.chat_id,
                    origin.source_message_id,
                    origin.reply_mode,
                    codec::fmt_ts(Utc::now())
                ],
            )
            .map_err(repo_err)?;
            Ok(())
        })
        .await
    }

    async fn origin(
        &self,
        id: &TurnId,
    ) -> Result<Option<larkline_contract::model::durable::TurnOrigin>, RepositoryError> {
        let id = id.clone();
        self.run_blocking(move |conn| {
            let row: Option<(String, String, String, String, String)> = conn
                .query_row(
                    "SELECT profile_id, scope, chat_id, source_message_id, reply_mode \
                     FROM turn_origins WHERE turn_id = ?1",
                    params![id.as_str()],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                        ))
                    },
                )
                .optional()
                .map_err(repo_err)?;
            Ok(row.map(
                |(profile_id, scope, chat_id, source_message_id, reply_mode)| {
                    larkline_contract::model::durable::TurnOrigin {
                        profile_id: ProfileId::new(profile_id),
                        scope,
                        chat_id,
                        source_message_id,
                        reply_mode,
                    }
                },
            ))
        })
        .await
    }
}
