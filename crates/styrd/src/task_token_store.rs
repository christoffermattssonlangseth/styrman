use super::Store;
use anyhow::{Result, ensure};
use rusqlite::{OptionalExtension, params};
use styr_core::task::TaskSummary;

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS task_posting_tokens (
    id          TEXT NOT NULL PRIMARY KEY,
    name        TEXT NOT NULL UNIQUE,
    secret_hash BLOB NOT NULL
);
CREATE TABLE IF NOT EXISTS task_post_retries (
    token_id   TEXT NOT NULL REFERENCES task_posting_tokens(id) ON DELETE CASCADE,
    key        TEXT NOT NULL,
    body_hash  BLOB NOT NULL,
    task_id    TEXT NOT NULL UNIQUE,
    created_ms INTEGER NOT NULL,
    response   TEXT,
    PRIMARY KEY (token_id, key)
);
CREATE INDEX IF NOT EXISTS task_post_retries_created ON task_post_retries(created_ms);";

const RETRY_WINDOW_MS: i64 = 24 * 60 * 60 * 1000;

pub(crate) struct TaskPostRetry {
    pub task_id: String,
    pub body_hash: Vec<u8>,
    pub response: Option<String>,
}

impl Store {
    pub(crate) fn reserve_task_post(
        &mut self,
        token: &str,
        key: &str,
        body_hash: &[u8],
        id: &str,
        now: i64,
    ) -> Result<TaskPostRetry> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "DELETE FROM task_post_retries WHERE created_ms <= ?",
            [now - RETRY_WINDOW_MS],
        )?;
        tx.execute(
            "INSERT INTO task_post_retries (token_id, key, body_hash, task_id, created_ms)
             VALUES (?, ?, ?, ?, ?) ON CONFLICT(token_id, key) DO NOTHING",
            params![token, key, body_hash, id, now],
        )?;
        let retry = tx.query_row(
            "SELECT task_id, body_hash, response FROM task_post_retries WHERE token_id = ? AND key = ?",
            params![token, key],
            |r| {
                Ok(TaskPostRetry {
                    task_id: r.get(0)?,
                    body_hash: r.get(1)?,
                    response: r.get(2)?,
                })
            },
        )?;
        tx.commit()?;
        Ok(retry)
    }

    pub(crate) fn save_task_post_response(&self, summary: &TaskSummary) -> Result<()> {
        let written = self.conn.execute(
            "UPDATE task_post_retries SET response = ? WHERE task_id = ?",
            params![serde_json::to_string(summary)?, summary.id],
        )?;
        ensure!(written == 1, "task post reservation no longer exists");
        Ok(())
    }

    pub(crate) fn discard_task_post_reservation(&self, id: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM task_post_retries WHERE task_id = ?", [id])?;
        Ok(())
    }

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
