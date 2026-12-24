//! Accepted ship recipes and the ships made with them (`daemon/ship.rs`).

use super::{OptionalExtension, Store, params};
use crate::daemon::ship::ShipRecord;
use anyhow::Result;

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS ship_files (
    repo        TEXT PRIMARY KEY,
    sha256      TEXT NOT NULL,
    accepted_ms INTEGER NOT NULL,
    accepted_by TEXT
);
CREATE TABLE IF NOT EXISTS ship_runs (
    id         TEXT PRIMARY KEY,
    repo       TEXT NOT NULL,
    started_ms INTEGER NOT NULL,
    done       INTEGER NOT NULL,
    data       TEXT NOT NULL
);";

impl Store {
    pub(crate) fn accepted_ship_file(&self, repo: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT sha256 FROM ship_files WHERE repo = ?1",
                [repo],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub(crate) fn accept_ship_file(
        &self,
        repo: &str,
        sha256: &str,
        by: &str,
        now_ms: i64,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO ship_files (repo, sha256, accepted_ms, accepted_by) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(repo) DO UPDATE SET sha256 = excluded.sha256,
                 accepted_ms = excluded.accepted_ms, accepted_by = excluded.accepted_by",
            params![repo, sha256, now_ms, by],
        )?;
        Ok(())
    }

    pub(crate) fn save_ship_run(&self, row: &ShipRecord) -> Result<()> {
        self.conn.execute(
            "INSERT INTO ship_runs (id, repo, started_ms, done, data) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(id) DO UPDATE SET done = excluded.done, data = excluded.data",
            params![
                row.run.id,
                row.repo,
                row.run.started_ms,
                row.run.outcome.is_done(),
                serde_json::to_string(row)?
            ],
        )?;
        Ok(())
    }

    /// The newest `limit` ships, newest first.
    pub(crate) fn ship_runs(&self, limit: usize) -> Result<Vec<ShipRecord>> {
        self.ship_rows(
            "SELECT data FROM ship_runs ORDER BY started_ms DESC, id DESC LIMIT ?1",
            limit as i64,
        )
    }

    pub(crate) fn unfinished_ship_runs(&self) -> Result<Vec<ShipRecord>> {
        self.ship_rows("SELECT data FROM ship_runs WHERE done = ?1 ORDER BY id", 0)
    }

    fn ship_rows(&self, sql: &str, param: i64) -> Result<Vec<ShipRecord>> {
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map([param], |r| r.get::<_, String>(0))?;
        rows.map(|data| Ok(serde_json::from_str(&data?)?)).collect()
    }

    pub(crate) fn delete_ship_run(&self, id: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM ship_runs WHERE id = ?1", [id])?;
        Ok(())
    }
}
