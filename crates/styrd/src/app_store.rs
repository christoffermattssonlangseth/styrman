//! Tokens of other apps (docs/apps.md): one row per paired app, bound to one
//! folder and its agents. Kept apart from `devices` so no phone route, push or
//! presence code ever sees an app token; `styr devices` lists both.

use super::Store;
use crate::policy::Person;
use anyhow::Result;
use rusqlite::{OptionalExtension, params};
use styr_core::ids::AgentKind;

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS app_tokens (
    id           TEXT NOT NULL PRIMARY KEY,
    app          TEXT NOT NULL,
    dir          TEXT NOT NULL,
    agents       TEXT NOT NULL,
    person_id    TEXT,
    secret_hash  BLOB NOT NULL,
    created_ms   INTEGER NOT NULL,
    last_seen_ms INTEGER,
    revoked      INTEGER NOT NULL DEFAULT 0
);";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AppTokenRecord {
    pub id: String,
    pub app: String,
    pub dir: String,
    pub agents: Vec<AgentKind>,
    pub person_id: Option<String>,
    pub secret_hash: Vec<u8>,
    pub created_ms: i64,
    pub last_seen_ms: Option<i64>,
    pub revoked: bool,
}

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<AppTokenRecord> {
    let agents: String = r.get("agents")?;
    Ok(AppTokenRecord {
        id: r.get("id")?,
        app: r.get("app")?,
        dir: r.get("dir")?,
        agents: agents
            .split(',')
            .filter_map(|a| a.parse::<AgentKind>().ok())
            .collect(),
        person_id: r.get("person_id")?,
        secret_hash: r.get("secret_hash")?,
        created_ms: r.get("created_ms")?,
        last_seen_ms: r.get("last_seen_ms")?,
        revoked: r.get::<_, i64>("revoked")? != 0,
    })
}

impl Store {
    pub(crate) fn insert_app_token(&self, t: &AppTokenRecord) -> Result<()> {
        let agents: Vec<&str> = t.agents.iter().map(|a| a.as_str()).collect();
        self.conn.execute(
            "INSERT INTO app_tokens (id, app, dir, agents, person_id, secret_hash, created_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                t.id,
                t.app,
                t.dir,
                agents.join(","),
                t.person_id,
                t.secret_hash,
                t.created_ms
            ],
        )?;
        Ok(())
    }

    pub(crate) fn app_token(&self, id: &str) -> Result<Option<AppTokenRecord>> {
        Ok(self
            .conn
            .query_row("SELECT * FROM app_tokens WHERE id = ?1", [id], row)
            .optional()?)
    }

    pub(crate) fn app_tokens(&self) -> Result<Vec<AppTokenRecord>> {
        let mut st = self
            .conn
            .prepare("SELECT * FROM app_tokens ORDER BY created_ms")?;
        let rows = st.query_map([], row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn touch_app_token(&self, id: &str, now: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE app_tokens SET last_seen_ms = ?2 WHERE id = ?1",
            params![id, now],
        )?;
        Ok(())
    }

    /// Outer: whether app token `id` is active. Inner: the person who allowed it, while
    /// they're on the team.
    pub(super) fn active_app_person(&self, id: &str) -> Result<Option<Option<Person>>> {
        Ok(self
            .conn
            .query_row(
                "SELECT p.id, p.name, p.role
                 FROM app_tokens t
                 LEFT JOIN people p ON p.id = t.person_id AND p.removed = 0
                 WHERE t.id = ?1 AND t.revoked = 0",
                [id],
                |row| {
                    if row.get::<_, Option<String>>(0)?.is_some() {
                        Store::row_to_person(row).map(Some)
                    } else {
                        Ok(None)
                    }
                },
            )
            .optional()?)
    }

    /// Returns whether an active app token was revoked.
    pub(crate) fn revoke_app_token(&self, id: &str) -> Result<bool> {
        Ok(self.conn.execute(
            "UPDATE app_tokens SET revoked = 1 WHERE id = ?1 AND revoked = 0",
            [id],
        )? > 0)
    }
}
