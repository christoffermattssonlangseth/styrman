//! What each sized session was started with (`session_sizes`), for the session's
//! header and `styr config sizes --stats`.

use super::{OptionalExtension, Store, params};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use styr_core::ids::{AgentKind, SessionId};
use styr_core::size::SizeChoice;

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS session_sizes (
    session TEXT PRIMARY KEY,
    started_ms INTEGER NOT NULL,
    data TEXT NOT NULL
);";

/// One sized session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SizeRecord {
    pub session: SessionId,
    pub agent: AgentKind,
    pub choice: SizeChoice,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported_model: Option<String>,
    /// The repository (its main checkout, for a worktree), else the folder.
    pub repo: String,
    pub started_ms: i64,
    /// The agent session that handed out the work, if an agent did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asker: Option<SessionId>,
    /// The same work was handed out again with a bigger size afterwards.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub resized_up: bool,
}

impl Store {
    pub(crate) fn save_size_record(&mut self, r: &SizeRecord) -> Result<()> {
        self.conn.execute(
            "INSERT INTO session_sizes VALUES (?1, ?2, ?3)
             ON CONFLICT(session) DO UPDATE SET data=excluded.data",
            params![r.session.as_str(), r.started_ms, serde_json::to_string(r)?],
        )?;
        Ok(())
    }

    pub(crate) fn size_record(&self, session: &SessionId) -> Result<Option<SizeRecord>> {
        let data = self
            .conn
            .query_row(
                "SELECT data FROM session_sizes WHERE session=?1",
                [session.as_str()],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        Ok(data.and_then(|d| serde_json::from_str(&d).ok()))
    }

    /// Every record since `since_ms`, oldest first (unreadable ones skipped).
    pub(crate) fn size_records(&self, since_ms: i64) -> Result<Vec<SizeRecord>> {
        let mut st = self
            .conn
            .prepare("SELECT data FROM session_sizes WHERE started_ms >= ?1 ORDER BY started_ms")?;
        let rows = st.query_map([since_ms], |row| row.get::<_, String>(0))?;
        Ok(rows
            .filter_map(|r| r.ok())
            .filter_map(|d| serde_json::from_str(&d).ok())
            .collect())
    }
}
