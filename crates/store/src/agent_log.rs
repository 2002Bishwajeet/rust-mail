use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::params;

use crate::{Result, Store};

/// One MCP tool call, as the app's agent activity log shows it (ADR-0006).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentCall {
    pub at: SystemTime,
    pub tool: String,
    /// The call's arguments as JSON.
    pub arguments: String,
    pub outcome: String,
}

impl Store {
    pub fn log_agent_call(&mut self, tool: &str, arguments: &str, outcome: &str) -> Result<()> {
        let at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        self.conn.execute(
            "INSERT INTO agent_log (at, tool, arguments, outcome) VALUES (?1, ?2, ?3, ?4)",
            params![at, tool, arguments, outcome],
        )?;
        Ok(())
    }

    /// Every logged call, oldest first.
    pub fn agent_log(&self) -> Result<Vec<AgentCall>> {
        let mut stmt = self
            .conn
            .prepare("SELECT at, tool, arguments, outcome FROM agent_log ORDER BY id")?;
        let rows = stmt.query_map([], |row| {
            Ok(AgentCall {
                at: UNIX_EPOCH + Duration::from_secs(row.get(0)?),
                tool: row.get(1)?,
                arguments: row.get(2)?,
                outcome: row.get(3)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}
