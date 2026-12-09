use super::{OptionalExtension, Store, params};
use crate::daemon::session_branches::BranchRecord;
use anyhow::Result;
use styr_core::ids::SessionId;

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS session_branches (
    session TEXT PRIMARY KEY,
    data TEXT NOT NULL,
    reviewed INTEGER NOT NULL
);";

impl Store {
    pub(crate) fn save_session_branch(&mut self, row: &BranchRecord) -> Result<()> {
        self.conn.execute(
            "INSERT INTO session_branches VALUES (?1, ?2, ?3)
             ON CONFLICT(session) DO UPDATE SET data=excluded.data, reviewed=excluded.reviewed",
            params![
                row.info.session.as_str(),
                serde_json::to_string(row)?,
                row.info.review.is_some()
            ],
        )?;
        Ok(())
    }

    pub(crate) fn session_branch(&self, session: &SessionId) -> Result<Option<BranchRecord>> {
        let data = self
            .conn
            .query_row(
                "SELECT data FROM session_branches WHERE session=?1",
                [session.as_str()],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        data.map(|data| Ok(serde_json::from_str(&data)?))
            .transpose()
    }

    pub(crate) fn pending_session_branches(&self) -> Result<Vec<BranchRecord>> {
        let mut stmt = self
            .conn
            .prepare("SELECT data FROM session_branches WHERE reviewed=0 ORDER BY session DESC")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
    }

    pub(crate) fn delete_session_branch(&mut self, session: &SessionId) -> Result<()> {
        self.conn.execute(
            "DELETE FROM session_branches WHERE session=?1",
            [session.as_str()],
        )?;
        Ok(())
    }
}
