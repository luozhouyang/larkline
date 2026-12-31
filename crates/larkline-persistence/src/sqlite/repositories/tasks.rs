use super::*;

use larkline_contract::model::ChatTaskGroup;
use larkline_contract::ports::task::{AgentTaskState, ChatTaskRepository};

impl ChatTaskRepository for SqliteStore {
    fn save_group(&self, group: &ChatTaskGroup) -> Result<(), RepositoryError> {
        let conn = self.lock_conn();
        let json = serde_json::to_string(group)
            .map_err(|error| RepositoryError::new(format!("encode chat task group: {error}")))?;
        conn.execute(
            "INSERT INTO chat_task_groups (id, scope, group_json, updated_at) \
             VALUES (?1, ?2, ?3, ?4) \
             ON CONFLICT(id) DO UPDATE SET \
               scope = excluded.scope, group_json = excluded.group_json, updated_at = excluded.updated_at",
            params![group.id, group.scope, json, codec::fmt_ts(Utc::now())],
        )
        .map_err(repo_err)?;
        Ok(())
    }

    fn load_groups(&self) -> Result<Vec<ChatTaskGroup>, RepositoryError> {
        let conn = self.lock_conn();
        let mut stmt = conn
            .prepare("SELECT group_json FROM chat_task_groups")
            .map_err(repo_err)?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(repo_err)?;
        let mut groups = Vec::new();
        for row in rows {
            let json = row.map_err(repo_err)?;
            let group: ChatTaskGroup = serde_json::from_str(&json).map_err(|error| {
                RepositoryError::new(format!("decode chat task group: {error}"))
            })?;
            groups.push(group);
        }
        groups.sort_by(|left, right| right.created_at.cmp(&left.created_at));
        Ok(groups)
    }

    fn save_states(
        &self,
        group_id: &str,
        states: &[AgentTaskState],
    ) -> Result<(), RepositoryError> {
        let mut conn = self.lock_conn();
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(repo_err)?;
        tx.execute(
            "DELETE FROM chat_task_states WHERE group_id = ?1",
            params![group_id],
        )
        .map_err(repo_err)?;
        let now = codec::fmt_ts(Utc::now());
        for state in states {
            let json = serde_json::to_string(state).map_err(|error| {
                RepositoryError::new(format!("encode chat task state: {error}"))
            })?;
            tx.execute(
                "INSERT INTO chat_task_states (task_id, group_id, state_json, updated_at) \
                 VALUES (?1, ?2, ?3, ?4)",
                params![state.id.0, group_id, json, now],
            )
            .map_err(repo_err)?;
        }
        tx.commit().map_err(repo_err)?;
        Ok(())
    }

    fn load_states(&self, group_id: &str) -> Result<Vec<AgentTaskState>, RepositoryError> {
        let conn = self.lock_conn();
        let mut stmt = conn
            .prepare("SELECT state_json FROM chat_task_states WHERE group_id = ?1 ORDER BY task_id")
            .map_err(repo_err)?;
        let rows = stmt
            .query_map(params![group_id], |row| row.get::<_, String>(0))
            .map_err(repo_err)?;
        let mut states = Vec::new();
        for row in rows {
            let json = row.map_err(repo_err)?;
            let state: AgentTaskState = serde_json::from_str(&json).map_err(|error| {
                RepositoryError::new(format!("decode chat task state: {error}"))
            })?;
            states.push(state);
        }
        Ok(states)
    }
}
