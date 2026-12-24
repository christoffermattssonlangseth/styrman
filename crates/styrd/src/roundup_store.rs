//! Alerts held back for a phone's next round-up (`held_pushes`), and each phone's push
//! levels (a `meta` row). Only what's needed to count them later is kept: no text.

use super::{Store, params};
use anyhow::Result;
use styr_core::ids::SessionId;

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS held_pushes (
    device TEXT NOT NULL,
    key TEXT NOT NULL,
    category TEXT NOT NULL,
    session TEXT,
    request TEXT,
    at_ms INTEGER NOT NULL,
    tries INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (device, key)
);";

const PLAN_PREFIX: &str = "push_plan.";

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct HeldPush {
    pub device: String,
    /// One row per thing it's about: a second finish of a session replaces the first.
    pub key: String,
    pub category: String,
    pub session: Option<SessionId>,
    pub request: Option<String>,
    /// When it was held. With the key it says which alert this is: a replacement always has
    /// a later one. A request that's still the same one (its reminder) keeps the first.
    pub at_ms: i64,
    /// Round-ups that couldn't be sent.
    pub tries: u32,
}

impl Store {
    pub(crate) fn push_plan(&self, device: &str) -> Result<Option<String>> {
        self.meta(&format!("{PLAN_PREFIX}{device}"))
    }

    pub(crate) fn set_push_plan(&mut self, device: &str, plan: &str) -> Result<()> {
        self.set_meta(&format!("{PLAN_PREFIX}{device}"), plan)
    }

    /// Hold an alert. One that replaces another starts over: its own time, no failed tries.
    pub(crate) fn hold_push(&mut self, held: &HeldPush) -> Result<()> {
        self.conn.execute(
            "INSERT INTO held_pushes (device, key, category, session, request, at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(device, key) DO UPDATE SET
                category = excluded.category, session = excluded.session, request = excluded.request,
                at_ms = CASE WHEN key LIKE 'request-%' THEN at_ms
                             ELSE MAX(excluded.at_ms, at_ms + 1) END,
                tries = CASE WHEN key LIKE 'request-%' THEN tries ELSE 0 END",
            params![
                held.device,
                held.key,
                held.category,
                held.session.as_ref().map(|s| s.as_str()),
                held.request,
                held.at_ms
            ],
        )?;
        Ok(())
    }

    /// Every held alert, a phone's together, oldest first.
    pub(crate) fn held_pushes(&self) -> Result<Vec<HeldPush>> {
        let mut st = self.conn.prepare(
            "SELECT device, key, category, session, request, at_ms, tries
             FROM held_pushes ORDER BY device, at_ms, key",
        )?;
        let rows = st.query_map([], |r| {
            Ok(HeldPush {
                device: r.get(0)?,
                key: r.get(1)?,
                category: r.get(2)?,
                session: r.get::<_, Option<String>>(3)?.map(SessionId),
                request: r.get(4)?,
                at_ms: r.get(5)?,
                tries: r.get(6)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Forget `held`, unless something newer took its place meanwhile.
    pub(crate) fn drop_held(&mut self, held: &HeldPush) -> Result<()> {
        self.conn.execute(
            "DELETE FROM held_pushes WHERE device = ?1 AND key = ?2 AND at_ms = ?3",
            params![held.device, held.key, held.at_ms],
        )?;
        Ok(())
    }

    /// Count a failed try for `held`, not for what took its place meanwhile.
    pub(crate) fn retry_held(&mut self, held: &HeldPush) -> Result<()> {
        self.conn.execute(
            "UPDATE held_pushes SET tries = tries + 1
             WHERE device = ?1 AND key = ?2 AND at_ms = ?3",
            params![held.device, held.key, held.at_ms],
        )?;
        Ok(())
    }
}
