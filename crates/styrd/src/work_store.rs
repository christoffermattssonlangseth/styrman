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
CREATE TABLE IF NOT EXISTS work_item_steps (
    item   TEXT NOT NULL,
    stage  TEXT NOT NULL,
    at_ms  INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS work_item_steps_item ON work_item_steps(item, at_ms);
"#;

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
        helpers: serde_json::from_str(&helpers).unwrap_or_default(),
        commit: r.get(6)?,
        updated_ms: r.get(7)?,
        derived: Default::default(),
    })
}

impl Store {
    /// A session's items, oldest first.
    pub(crate) fn work_items(&self, session: &SessionId) -> Result<Vec<WorkItem>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {COLUMNS} FROM work_items WHERE session = ?1 ORDER BY created_ms, id"
        ))?;
        let rows = stmt.query_map([session.as_str()], row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Every session's items, oldest first.
    pub(crate) fn all_work_items(&self) -> Result<Vec<WorkItem>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {COLUMNS} FROM work_items ORDER BY session, created_ms, id"
        ))?;
        let rows = stmt.query_map([], row)?;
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

    /// Every stage `item` entered, oldest first.
    pub(crate) fn work_steps(&self, item: &str) -> Result<Vec<WorkStep>> {
        let mut stmt = self.conn.prepare(
            "SELECT stage, at_ms FROM work_item_steps WHERE item = ?1 ORDER BY at_ms, rowid",
        )?;
        let rows = stmt.query_map([item], |r| {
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
    /// `updated_ms`.
    pub(crate) fn save_work_item(&self, item: &WorkItem) -> Result<()> {
        let last: Option<String> = self
            .conn
            .query_row(
                "SELECT stage FROM work_item_steps WHERE item = ?1 ORDER BY at_ms DESC, rowid DESC LIMIT 1",
                [&item.id],
                |r| r.get(0),
            )
            .optional()?;
        if last.as_deref() != Some(item.stage.as_str()) {
            self.conn.execute(
                "INSERT INTO work_item_steps (item, stage, at_ms) VALUES (?1, ?2, ?3)",
                params![item.id, item.stage.as_str(), item.updated_ms],
            )?;
        }
        self.conn.execute(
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
        assert_eq!(store.all_work_items().unwrap().len(), 2);
        assert_eq!(store.work_item("b").unwrap().unwrap().title, "Second");
        // A changed stage is recorded with its time; a save without one isn't.
        a.note = Some("still ready".into());
        a.updated_ms = 40;
        store.save_work_item(&a).unwrap();
        assert_eq!(
            store.work_steps("a").unwrap(),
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
}
