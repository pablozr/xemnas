//! SQLite implementation of the agent access port.

use application::agent_access::{AgentAccessError, AgentQuery, AgentStore};

use crate::store::SqliteStore;

impl AgentStore for SqliteStore {
    fn project_decision_ids(&self, project_id: &str) -> Result<Vec<String>, AgentAccessError> {
        let connection = self.lock();
        let mut statement = connection
            .prepare("SELECT decision_id FROM engineering_decisions WHERE project_id = ?1")
            .map_err(storage_error)?;
        let ids = statement
            .query_map([project_id], |row| row.get(0))
            .map_err(storage_error)?
            .collect::<Result<Vec<String>, _>>()
            .map_err(storage_error)?;
        Ok(ids)
    }

    fn record_agent_query(&self, query: &AgentQuery) -> Result<(), AgentAccessError> {
        self.lock()
            .execute(
                "INSERT INTO agent_queries \
                 (project_id, tool, outcome, chars, created_at, injected_before) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                rusqlite::params![
                    query.project_id,
                    query.tool.as_str(),
                    query.outcome.as_str(),
                    i64::try_from(query.chars).unwrap_or(i64::MAX),
                    query.created_at,
                    query.injected_before.map(|value| if value { 1 } else { 0 }),
                ],
            )
            .map_err(storage_error)?;
        Ok(())
    }

    fn decision_injected_since(
        &self,
        decision_id: &str,
        since: &str,
    ) -> Result<Option<bool>, AgentAccessError> {
        let connection = self.lock();
        let exists: i64 = connection
            .query_row(
                "SELECT EXISTS( \
                     SELECT 1 FROM context_injection_items i \
                     JOIN context_injections c ON c.injection_id = i.injection_id \
                     WHERE i.item_id = ?1 AND i.item_kind = 'decision' AND c.created_at >= ?2)",
                rusqlite::params![decision_id, since],
                |row| row.get(0),
            )
            .map_err(storage_error)?;
        Ok(Some(exists != 0))
    }
}

fn storage_error(error: rusqlite::Error) -> AgentAccessError {
    AgentAccessError::Storage(error.to_string())
}
