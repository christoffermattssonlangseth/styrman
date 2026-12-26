//! SQLite persistence for work items (a session's Work strip, see work_items.rs).
//! A new table only, created if missing on every open (no schema version of its
//! own); an older styrd leaves it alone.

use super::Store;
use anyhow::Result;
use rusqlite::{OptionalExtension, params};
use styr_core::ids::SessionId;
use styr_core::work::{WorkItem, WorkStage, WorkStep};

pub(crate) const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS work_items (
    id          TEXT PRIMARY KEY,
    session     TEXT NOT NULL,
    title       TEXT NOT NULL,
    stage       TEXT NOT NULL,
    note        TEXT,
    helpers     TEXT NOT NULL DEFAULT '[]',
    commit_sha  TEXT,
    created_ms  INTEGER NOT NULL,
    updated_ms  INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS work_items_session ON work_items(session, created_ms);
-- Keep the source even after the helper ages out of the item's bounded history.
-- An explicit edit belongs to the lead and has no helper.
CREATE TABLE IF NOT EXISTS work_item_outlines (
    item    TEXT PRIMARY KEY,
    bullets TEXT NOT NULL,
    helper  TEXT
);
CREATE TABLE IF NOT EXISTS work_item_steps (
    item   TEXT NOT NULL,
    stage  TEXT NOT NULL,
    at_ms  INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS work_item_steps_item ON work_item_steps(item, at_ms);
-- An item titled by a helper's folder name: that helper, so the title is shown only
-- to those who can see it (a display name, never matched on).
CREATE TABLE IF NOT EXISTS work_item_title_from (
    item    TEXT PRIMARY KEY,
    helper  TEXT NOT NULL
);
-- An item whose title styrd took from a helper's brief (the lead never set it),
-- with the feature name found when the helper started ('' when none).
CREATE TABLE IF NOT EXISTS work_item_title_auto (
    item  TEXT PRIMARY KEY,
    name  TEXT NOT NULL DEFAULT '',
    -- The brief has a GOAL line: only a branch renames it.
    goal  INTEGER NOT NULL DEFAULT 0
);
-- What the lead set on a card, and the furthest stage evidence reached.
CREATE TABLE IF NOT EXISTS work_item_marks (
    item          TEXT PRIMARY KEY,
    title_set     INTEGER NOT NULL DEFAULT 0,
    stage_set_ms  INTEGER NOT NULL DEFAULT 0,
    reached       TEXT
);
CREATE TABLE IF NOT EXISTS work_item_conditions (
    item  TEXT PRIMARY KEY,
    data  TEXT NOT NULL
);
-- How long stages took. Kept when sessions are deleted: no session or item ids.
CREATE TABLE IF NOT EXISTS work_stage_times (
    repo         TEXT NOT NULL,
    size         TEXT NOT NULL,
    stage        TEXT NOT NULL,
    duration_ms  INTEGER NOT NULL,
    at_ms        INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS work_stage_times_key ON work_stage_times(repo, size, stage, at_ms);
"#;

/// Stage times kept per repo, size and stage.
const TIMES_KEPT: i64 = 30;

pub(crate) struct WorkOutline {
    pub bullets: Vec<String>,
    pub helper: Option<SessionId>,
}

const COLUMNS: &str = "id, session, title, stage, note, helpers, commit_sha, updated_ms";

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<WorkItem> {
    let stage: String = r.get(3)?;
    let helpers: String = r.get(5)?;
    let session: String = r.get(1)?;
    Ok(WorkItem {
        id: r.get(0)?,
        session: SessionId::from(session.as_str()),
        title: r.get(2)?,
        // A stage this styrd doesn't know (written by a newer one) reads as writing.
        stage: WorkStage::parse(&stage).unwrap_or(WorkStage::Writing),
        note: r.get(4)?,
        outline: vec![], // Loaded with its visibility check, like the stage history.
        helpers: serde_json::from_str(&helpers).unwrap_or_default(),
        commit: r.get(6)?,
        updated_ms: r.get(7)?,
        derived: Default::default(),
    })
}

impl Store {
    /// A session's items, oldest first (`styr work`; numbers count from here).
    pub(crate) fn work_items(&self, session: &SessionId) -> Result<Vec<WorkItem>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {COLUMNS} FROM work_items WHERE session = ?1 ORDER BY created_ms, id"
        ))?;
        let rows = stmt.query_map([session.as_str()], row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// What a session's strip shows: its newest `limit` items, oldest first,
    /// without the ones closed before `closed_since_ms`.
    pub(crate) fn strip_work_items(
        &self,
        session: &SessionId,
        closed_since_ms: i64,
        limit: usize,
    ) -> Result<Vec<WorkItem>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {COLUMNS} FROM (
                 SELECT * FROM work_items
                 WHERE session = ?1 AND (stage NOT IN ('dropped', 'installed') OR updated_ms >= ?2)
                 ORDER BY created_ms DESC, id DESC LIMIT ?3
             ) ORDER BY created_ms, id"
        ))?;
        let rows = stmt.query_map(
            params![session.as_str(), closed_since_ms, limit as i64],
            row,
        )?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Candidates for the Work list: items touched since `since_ms`, not dropped,
    /// newest first, at most `limit`.
    pub(crate) fn recent_work_items(&self, since_ms: i64, limit: usize) -> Result<Vec<WorkItem>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {COLUMNS} FROM work_items
             WHERE stage != 'dropped' AND updated_ms >= ?1
             ORDER BY updated_ms DESC, id DESC LIMIT ?2"
        ))?;
        let rows = stmt.query_map(params![since_ms, limit as i64], row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Items marked ready, oldest first (the newest `limit`), for the ship card.
    pub(crate) fn ready_work_items(&self, limit: usize) -> Result<Vec<WorkItem>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {COLUMNS} FROM (
                 SELECT * FROM work_items WHERE stage = 'ready'
                 ORDER BY created_ms DESC, id DESC LIMIT ?1
             ) ORDER BY created_ms, id"
        ))?;
        let rows = stmt.query_map([limit as i64], row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Every session's items, oldest first, at most `limit` (the owner's
    /// `styr work list` outside a session).
    pub(crate) fn all_work_items(&self, limit: usize) -> Result<Vec<WorkItem>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {COLUMNS} FROM (
                 SELECT * FROM work_items ORDER BY updated_ms DESC, id DESC LIMIT ?1
             ) ORDER BY session, created_ms, id"
        ))?;
        let rows = stmt.query_map([limit as i64], row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn work_item(&self, id: &str) -> Result<Option<WorkItem>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {COLUMNS} FROM work_items WHERE id = ?1"),
                [id],
                row,
            )
            .optional()?)
    }

    /// The helper whose folder name titles `item`, if one does.
    pub(crate) fn work_title_source(&self, item: &str) -> Result<Option<SessionId>> {
        Ok(self
            .conn
            .query_row(
                "SELECT helper FROM work_item_title_from WHERE item = ?1",
                [item],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .map(|h| SessionId::from(h.as_str())))
    }

    /// Record (or, with `None`, forget) the helper whose folder name titles `item`.
    pub(crate) fn set_work_title_source(
        &self,
        item: &str,
        helper: Option<&SessionId>,
    ) -> Result<()> {
        match helper {
            Some(h) => self.conn.execute(
                "INSERT INTO work_item_title_from (item, helper) VALUES (?1, ?2)
                 ON CONFLICT(item) DO UPDATE SET helper = excluded.helper",
                params![item, h.as_str()],
            )?,
            None => self
                .conn
                .execute("DELETE FROM work_item_title_from WHERE item = ?1", [item])?,
        };
        Ok(())
    }

    /// `Some((name, goal))` when styrd took `item`'s title from a helper's brief
    /// (`name` is the feature name noted then, empty if none; `goal`: the brief
    /// had a GOAL line); `None` for a title the lead set.
    pub(crate) fn work_title_auto(&self, item: &str) -> Result<Option<(String, bool)>> {
        Ok(self
            .conn
            .query_row(
                "SELECT name, goal FROM work_item_title_auto WHERE item = ?1",
                [item],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? != 0)),
            )
            .optional()?)
    }

    /// Record (`Some`) or forget (`None`) that `item`'s title is styrd's.
    pub(crate) fn set_work_title_auto(&self, item: &str, auto: Option<(&str, bool)>) -> Result<()> {
        match auto {
            Some((name, goal)) => self.conn.execute(
                "INSERT INTO work_item_title_auto (item, name, goal) VALUES (?1, ?2, ?3)
                 ON CONFLICT(item) DO UPDATE SET name = excluded.name, goal = excluded.goal",
                params![item, name, goal as i64],
            )?,
            None => self
                .conn
                .execute("DELETE FROM work_item_title_auto WHERE item = ?1", [item])?,
        };
        Ok(())
    }

    /// (title set by the lead, when the lead last set the stage (0: never), the
    /// furthest stage evidence reached).
    pub(crate) fn work_marks(&self, item: &str) -> Result<(bool, i64, Option<WorkStage>)> {
        let row = self
            .conn
            .query_row(
                "SELECT title_set, stage_set_ms, reached FROM work_item_marks WHERE item = ?1",
                [item],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)? != 0,
                        r.get::<_, i64>(1)?,
                        r.get::<_, Option<String>>(2)?,
                    ))
                },
            )
            .optional()?;
        Ok(row.map_or((false, 0, None), |(title, stage, reached)| {
            (title, stage, reached.as_deref().and_then(WorkStage::parse))
        }))
    }

    pub(crate) fn mark_work_title_set(&self, item: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO work_item_marks (item, title_set) VALUES (?1, 1)
             ON CONFLICT(item) DO UPDATE SET title_set = 1",
            [item],
        )?;
        Ok(())
    }

    pub(crate) fn mark_work_stage_set(&self, item: &str, at_ms: i64) -> Result<()> {
        self.conn.execute(
            "INSERT INTO work_item_marks (item, stage_set_ms) VALUES (?1, ?2)
             ON CONFLICT(item) DO UPDATE SET stage_set_ms = excluded.stage_set_ms",
            params![item, at_ms.max(1)],
        )?;
        Ok(())
    }

    pub(crate) fn set_work_reached(&self, item: &str, stage: WorkStage) -> Result<()> {
        self.conn.execute(
            "INSERT INTO work_item_marks (item, reached) VALUES (?1, ?2)
             ON CONFLICT(item) DO UPDATE SET reached = excluded.reached",
            params![item, stage.as_str()],
        )?;
        Ok(())
    }

    pub(crate) fn work_outline(&self, item: &str) -> Result<Option<WorkOutline>> {
        let row = self
            .conn
            .query_row(
                "SELECT bullets, helper FROM work_item_outlines WHERE item = ?1",
                [item],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
            )
            .optional()?;
        row.map(|(bullets, helper)| {
            Ok(WorkOutline {
                bullets: serde_json::from_str(&bullets)?,
                helper: helper.as_deref().map(SessionId::from),
            })
        })
        .transpose()
    }

    /// The last `limit` stages `item` entered, oldest first.
    pub(crate) fn work_steps(&self, item: &str, limit: usize) -> Result<Vec<WorkStep>> {
        let mut stmt = self.conn.prepare(
            "SELECT stage, at_ms FROM (
                 SELECT stage, at_ms, rowid AS r FROM work_item_steps WHERE item = ?1
                 ORDER BY at_ms DESC, rowid DESC LIMIT ?2
             ) ORDER BY at_ms, r",
        )?;
        let rows = stmt.query_map(params![item, limit as i64], |r| {
            let stage: String = r.get(0)?;
            Ok(WorkStep {
                stage: WorkStage::parse(&stage).unwrap_or(WorkStage::Writing),
                at_ms: r.get(1)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Insert or replace `item`; `created_ms` is kept for an existing one. A
    /// stage other than the last one recorded goes into its history, at
    /// `updated_ms`: both in one transaction.
    pub(crate) fn save_work_item(&self, item: &WorkItem) -> Result<()> {
        self.save_work_item_and_outline(item, None)
    }

    /// Only creation and an explicit outline edit replace the saved bullets.
    pub(crate) fn save_work_item_and_outline(
        &self,
        item: &WorkItem,
        outline: Option<WorkOutline>,
    ) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        if let Some(outline) = outline {
            tx.execute(
                "INSERT INTO work_item_outlines (item, bullets, helper) VALUES (?1, ?2, ?3)
                 ON CONFLICT(item) DO UPDATE SET bullets = excluded.bullets, helper = excluded.helper",
                params![
                    item.id,
                    serde_json::to_string(&outline.bullets)?,
                    outline.helper.as_ref().map(SessionId::as_str),
                ],
            )?;
        }
        let last: Option<String> = tx
            .query_row(
                "SELECT stage FROM work_item_steps WHERE item = ?1 ORDER BY at_ms DESC, rowid DESC LIMIT 1",
                [&item.id],
                |r| r.get(0),
            )
            .optional()?;
        if last.as_deref() != Some(item.stage.as_str()) {
            tx.execute(
                "INSERT INTO work_item_steps (item, stage, at_ms) VALUES (?1, ?2, ?3)",
                params![item.id, item.stage.as_str(), item.updated_ms],
            )?;
        }
        tx.execute(
            "INSERT INTO work_items (id, session, title, stage, note, helpers, commit_sha, created_ms, updated_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8)
             ON CONFLICT(id) DO UPDATE SET session = excluded.session, title = excluded.title,
                 stage = excluded.stage, note = excluded.note, helpers = excluded.helpers,
                 commit_sha = excluded.commit_sha, updated_ms = excluded.updated_ms",
            params![
                item.id,
                item.session.as_str(),
                item.title,
                item.stage.as_str(),
                item.note,
                serde_json::to_string(&item.helpers)?,
                item.commit,
                item.updated_ms,
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn work_conditions(&self, item: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT data FROM work_item_conditions WHERE item = ?1",
                [item],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub(crate) fn set_work_conditions(&self, item: &str, data: Option<&str>) -> Result<()> {
        match data {
            Some(data) => self.conn.execute(
                "INSERT INTO work_item_conditions (item, data) VALUES (?1, ?2)
                 ON CONFLICT(item) DO UPDATE SET data = excluded.data",
                params![item, data],
            )?,
            None => self
                .conn
                .execute("DELETE FROM work_item_conditions WHERE item = ?1", [item])?,
        };
        Ok(())
    }

    pub(crate) fn add_stage_time(
        &self,
        repo: &str,
        size: &str,
        stage: WorkStage,
        duration_ms: i64,
        at_ms: i64,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO work_stage_times VALUES (?1, ?2, ?3, ?4, ?5)",
            params![repo, size, stage.as_str(), duration_ms, at_ms],
        )?;
        self.conn.execute(
            "DELETE FROM work_stage_times WHERE rowid IN (
                 SELECT rowid FROM work_stage_times WHERE repo = ?1 AND size = ?2 AND stage = ?3
                 ORDER BY at_ms DESC, rowid DESC LIMIT -1 OFFSET ?4)",
            params![repo, size, stage.as_str(), TIMES_KEPT],
        )?;
        Ok(())
    }

    /// Shortest first.
    pub(crate) fn stage_times(&self, repo: &str, size: &str, stage: WorkStage) -> Result<Vec<i64>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT duration_ms FROM work_stage_times
             WHERE repo = ?1 AND size = ?2 AND stage = ?3 ORDER BY duration_ms",
        )?;
        let rows = stmt.query_map(params![repo, size, stage.as_str()], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The first and last thing `session` did between `from_ms` and `to_ms`.
    pub(crate) fn event_span(
        &self,
        session: &SessionId,
        from_ms: i64,
        to_ms: i64,
    ) -> Result<Option<(i64, i64)>> {
        let (first, last): (Option<i64>, Option<i64>) = self.conn.query_row(
            "SELECT min(at_ms), max(at_ms) FROM events
             WHERE session_id = ?1 AND at_ms BETWEEN ?2 AND ?3",
            params![session.as_str(), from_ms, to_ms],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok(first.zip(last))
    }

    /// When `session` waited for an answer to a permission or question, between
    /// `from_ms` and `to_ms` (an unanswered one lasts until `to_ms`).
    pub(crate) fn permission_waits(
        &self,
        session: &SessionId,
        from_ms: i64,
        to_ms: i64,
    ) -> Result<Vec<(i64, i64)>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT at_ms, kind, body FROM events
             WHERE session_id = ?1 AND kind IN ('permission_requested', 'permission_resolved')
               AND at_ms <= ?2
             ORDER BY seq DESC LIMIT 500",
        )?;
        let mut rows = stmt
            .query_map(params![session.as_str(), to_ms], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.reverse();
        let mut open = std::collections::HashMap::new();
        let mut waits = vec![];
        for (at, kind, body) in rows {
            let body: serde_json::Value = serde_json::from_str(&body)?;
            let Some(request) = body["request"].as_str().map(str::to_owned) else {
                continue;
            };
            if kind == "permission_requested" {
                // Decided by a rule on arrival: nobody waited.
                if body["decided_by"].is_null() {
                    open.insert(request, at);
                }
            } else if let Some(since) = open.remove(&request) {
                waits.push((since, at));
            }
        }
        waits.extend(open.into_values().map(|since| (since, to_ms)));
        waits.retain(|(_, end)| *end > from_ms);
        Ok(waits)
    }

    /// A deleted session's items and their history (in its delete transaction).
    pub(crate) fn delete_work_of(tx: &rusqlite::Connection, session: &SessionId) -> Result<()> {
        tx.execute(
            "DELETE FROM work_item_conditions WHERE item IN (SELECT id FROM work_items WHERE session = ?1)",
            [session.as_str()],
        )?;
        tx.execute(
            "DELETE FROM work_item_marks WHERE item IN (SELECT id FROM work_items WHERE session = ?1)",
            [session.as_str()],
        )?;
        tx.execute(
            "DELETE FROM work_item_title_auto WHERE item IN (SELECT id FROM work_items WHERE session = ?1)",
            [session.as_str()],
        )?;
        tx.execute(
            "DELETE FROM work_item_outlines WHERE item IN (SELECT id FROM work_items WHERE session = ?1)",
            [session.as_str()],
        )?;
        tx.execute(
            "DELETE FROM work_item_steps WHERE item IN (SELECT id FROM work_items WHERE session = ?1)",
            [session.as_str()],
        )?;
        tx.execute(
            "DELETE FROM work_items WHERE session = ?1",
            [session.as_str()],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn items_round_trip_and_keep_their_order() {
        let store = Store::open_in_memory().unwrap();
        let mut a = WorkItem {
            id: "a".into(),
            session: "S".into(),
            title: "First".into(),
            stage: WorkStage::Writing,
            note: None,
            outline: vec![],
            helpers: vec!["H1".into()],
            commit: None,
            updated_ms: 10,
            derived: Default::default(),
        };
        store.save_work_item(&a).unwrap();
        store
            .save_work_item(&WorkItem {
                id: "b".into(),
                title: "Second".into(),
                updated_ms: 20,
                ..a.clone()
            })
            .unwrap();
        a.stage = WorkStage::Ready;
        a.note = Some("checks green".into());
        a.commit = Some("abc123".into());
        a.updated_ms = 30;
        store.save_work_item(&a).unwrap();
        let items = store.work_items(&"S".into()).unwrap();
        assert_eq!(
            items.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(),
            ["a", "b"],
            "updating keeps the creation order"
        );
        assert_eq!(items[0], a);
        assert!(store.work_items(&"T".into()).unwrap().is_empty());
        assert_eq!(store.all_work_items(100).unwrap().len(), 2);
        assert_eq!(store.work_item("b").unwrap().unwrap().title, "Second");
        // A changed stage is recorded with its time; a save without one isn't.
        a.note = Some("still ready".into());
        a.updated_ms = 40;
        store.save_work_item(&a).unwrap();
        assert_eq!(
            store.work_steps("a", 20).unwrap(),
            [
                WorkStep {
                    stage: WorkStage::Writing,
                    at_ms: 10
                },
                WorkStep {
                    stage: WorkStage::Ready,
                    at_ms: 30
                },
            ]
        );
    }

    #[test]
    fn strips_and_the_work_list_read_bounded_rows_and_deleting_a_session_takes_its_work() {
        let mut store = Store::open_in_memory().unwrap();
        let item = |id: &str, session: &str, stage, at: i64| WorkItem {
            id: id.into(),
            session: session.into(),
            title: id.into(),
            stage,
            note: None,
            outline: vec![],
            helpers: vec![],
            commit: None,
            updated_ms: at,
            derived: Default::default(),
        };
        for n in 0..5 {
            store
                .save_work_item(&item(&format!("w{n}"), "S", WorkStage::Writing, 100 + n))
                .unwrap();
        }
        store
            .save_work_item(&item("old-drop", "S", WorkStage::Dropped, 1))
            .unwrap();
        store
            .save_work_item(&item("t", "T", WorkStage::Review, 50))
            .unwrap();
        let strip = store.strip_work_items(&"S".into(), 10, 3).unwrap();
        assert_eq!(
            strip.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(),
            ["w2", "w3", "w4"],
            "the newest three, oldest first, without the long-dropped one"
        );
        let list = store.recent_work_items(60, 4).unwrap();
        assert_eq!(
            list.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(),
            ["w4", "w3", "w2", "w1"]
        );
        // History is bounded too: the last steps only.
        let mut w0 = item("w0", "S", WorkStage::Writing, 100);
        for (n, stage) in [WorkStage::Review, WorkStage::Fixing, WorkStage::Checks]
            .into_iter()
            .enumerate()
        {
            w0.stage = stage;
            w0.updated_ms = 200 + n as i64;
            store.save_work_item(&w0).unwrap();
        }
        let steps = store.work_steps("w0", 2).unwrap();
        assert_eq!(
            steps.iter().map(|s| s.stage).collect::<Vec<_>>(),
            [WorkStage::Fixing, WorkStage::Checks]
        );

        store
            .save_work_item_and_outline(
                &w0,
                Some(WorkOutline {
                    bullets: vec!["Ship it".into()],
                    helper: Some("H".into()),
                }),
            )
            .unwrap();
        let outline = store.work_outline("w0").unwrap().unwrap();
        assert_eq!(outline.bullets, ["Ship it"]);
        assert_eq!(outline.helper.unwrap().as_str(), "H");
        store.delete_session(&"S".into()).unwrap();
        assert!(store.work_outline("w0").unwrap().is_none());
        assert!(store.work_items(&"S".into()).unwrap().is_empty());
        assert!(
            store.work_steps("w0", 20).unwrap().is_empty(),
            "history goes too"
        );
        assert_eq!(
            store.work_items(&"T".into()).unwrap().len(),
            1,
            "others stay"
        );
    }
}
