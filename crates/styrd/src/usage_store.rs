use super::{OptionalExtension, Store, params};
use crate::daemon::usage_history::CostRecord;
use anyhow::Result;
use styr_core::ids::SessionId;

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS session_usage (
    session TEXT PRIMARY KEY,
    ended_ms INTEGER,
    data TEXT NOT NULL
);";

impl Store {
    pub(crate) fn save_cost_record(&mut self, record: &CostRecord) -> Result<()> {
        self.conn.execute(
            "INSERT INTO session_usage (session, ended_ms, data) VALUES (?1, ?2, ?3)
             ON CONFLICT(session) DO UPDATE SET ended_ms=excluded.ended_ms, data=excluded.data",
            params![
                record.session.as_str(),
                record.ended_ms,
                serde_json::to_string(record)?
            ],
        )?;
        Ok(())
    }

    pub(crate) fn cost_record(&self, session: &SessionId) -> Result<Option<CostRecord>> {
        let row: Option<String> = self
            .conn
            .query_row(
                "SELECT data FROM session_usage WHERE session=?1",
                [session.as_str()],
                |row| row.get(0),
            )
            .optional()?;
        Ok(row.map(|json| serde_json::from_str(&json)).transpose()?)
    }

    pub(crate) fn completed_cost_records(&self) -> Result<Vec<CostRecord>> {
        let mut statement = self
            .conn
            .prepare("SELECT data FROM session_usage WHERE ended_ms IS NOT NULL")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        Ok(rows
            .filter_map(Result::ok)
            .filter_map(|json| serde_json::from_str(&json).ok())
            .collect())
    }
}
