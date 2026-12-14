use super::Store;
use anyhow::{Result, ensure};
use rusqlite::{OptionalExtension, params};

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS task_posting_tokens (
    id          TEXT NOT NULL PRIMARY KEY,
    name        TEXT NOT NULL UNIQUE,
    secret_hash BLOB NOT NULL
);";

impl Store {
    pub(crate) fn add_task_token(&self, id: &str, name: &str, hash: &[u8]) -> Result<()> {
        let added = self.conn.execute(
            "INSERT INTO task_posting_tokens (id, name, secret_hash) VALUES (?, ?, ?)
             ON CONFLICT(name) DO NOTHING",
            params![id, name, hash],
        )?;
        ensure!(added == 1, "task token already exists: {name}");
        Ok(())
    }

    pub(crate) fn task_token_hash(&self, id: &str) -> Result<Option<Vec<u8>>> {
        Ok(self
            .conn
            .query_row(
                "SELECT secret_hash FROM task_posting_tokens WHERE id = ?",
                [id],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub(crate) fn task_token_names(&self) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT name FROM task_posting_tokens ORDER BY name")?;
        Ok(stmt
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn revoke_task_token(&self, name: &str) -> Result<()> {
        let removed = self
            .conn
            .execute("DELETE FROM task_posting_tokens WHERE name = ?", [name])?;
        ensure!(removed == 1, "unknown task token: {name}");
        Ok(())
    }
}
