//! SQLite persistence for Done marks: the finished answers the owner cleared from
//! the Inbox, each against the exact turn (the session's `spoke_ms`). The table is
//! created if missing on every open, with no schema version of its own.

use super::Store;
use anyhow::Result;
use rusqlite::params;
use styr_core::ids::SessionId;
use styr_core::phone::DoneMark;

pub(crate) const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS done_marks (
    session   TEXT PRIMARY KEY NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    turn_ms   INTEGER NOT NULL,
    marked_ms INTEGER NOT NULL
);
"#;

impl Store {
    pub(crate) fn done_marks(&self) -> Result<Vec<DoneMark>> {
        let mut stmt = self
            .conn
            .prepare("SELECT session, turn_ms, marked_ms FROM done_marks ORDER BY session")?;
        let rows = stmt.query_map([], |r| {
            Ok(DoneMark {
                session: SessionId::from(r.get::<_, String>(0)?.as_str()),
                turn_ms: r.get(1)?,
                marked_ms: r.get(2)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Save a mark. An older turn never replaces a newer mark (a phone that was
    /// offline may send late). Returns whether anything changed.
    pub(crate) fn set_done_mark(&self, session: &SessionId, turn_ms: i64, now: i64) -> Result<bool> {
        let n = self.conn.execute(
            "INSERT INTO done_marks (session, turn_ms, marked_ms) VALUES (?1, ?2, ?3)
             ON CONFLICT(session) DO UPDATE SET turn_ms = excluded.turn_ms, marked_ms = excluded.marked_ms
             WHERE excluded.turn_ms > done_marks.turn_ms",
            params![session.as_str(), turn_ms, now],
        )?;
        Ok(n > 0)
    }

    pub(crate) fn clear_done_mark(&self, session: &SessionId) -> Result<bool> {
        let n = self
            .conn
            .execute("DELETE FROM done_marks WHERE session = ?1", [session.as_str()])?;
        Ok(n > 0)
    }
}
