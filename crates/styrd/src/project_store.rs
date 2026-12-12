use super::Store;
use anyhow::{Result, ensure};
use rusqlite::{Connection, params};
use styr_core::project::Project;

pub(crate) fn init(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS projects (
            id TEXT PRIMARY KEY NOT NULL,
            name TEXT NOT NULL,
            root TEXT NOT NULL UNIQUE,
            created_ms INTEGER NOT NULL,
            sort INTEGER NOT NULL
        );",
    )?;
    Ok(())
}

impl Store {
    pub(crate) fn projects(&self) -> Result<Vec<Project>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, name, root FROM projects ORDER BY sort, created_ms, id")?;
        let rows = stmt.query_map([], |row| {
            Ok(Project {
                id: row.get(0)?,
                name: row.get(1)?,
                root: row.get(2)?,
                sessions_open: 0,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn insert_project(&self, project: &Project, created_ms: i64) -> Result<()> {
        self.conn.execute(
            "INSERT INTO projects (id, name, root, created_ms, sort)
             VALUES (?1, ?2, ?3, ?4, (SELECT COALESCE(MAX(sort) + 1, 0) FROM projects))",
            params![project.id, project.name, project.root, created_ms],
        )?;
        Ok(())
    }

    pub(crate) fn rename_project(&self, id: &str, name: &str) -> Result<()> {
        let changed = self.conn.execute(
            "UPDATE projects SET name = ?2 WHERE id = ?1",
            params![id, name],
        )?;
        ensure!(changed != 0, "Project not found");
        Ok(())
    }

    pub(crate) fn remove_project(&self, id: &str) -> Result<()> {
        let changed = self
            .conn
            .execute("DELETE FROM projects WHERE id = ?1", [id])?;
        ensure!(changed != 0, "Project not found");
        Ok(())
    }

    pub(crate) fn order_projects(&mut self, ids: &[&str]) -> Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut update = tx.prepare("UPDATE projects SET sort = ?2 WHERE id = ?1")?;
            for (sort, id) in ids.iter().enumerate() {
                update.execute(params![id, i64::try_from(sort)?])?;
            }
        }
        tx.commit()?;
        Ok(())
    }
}
