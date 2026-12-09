//! SQLite persistence for the sailing game's leaderboard: finished runs per
//! team-mode workspace and person. A new table only, created if missing on every
//! open (no schema version of its own); an older styrd leaves it alone.

use super::Store;
use anyhow::Result;
use rusqlite::params;

pub(crate) const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS sail_runs (
    id        INTEGER PRIMARY KEY AUTOINCREMENT,
    workspace TEXT NOT NULL,
    person    TEXT NOT NULL,
    miles     REAL NOT NULL,
    coins     INTEGER NOT NULL,
    at_ms     INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS sail_runs_board ON sail_runs(workspace, person, miles);
"#;

/// A person's best run, with their name (people still on the team only).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SailBest {
    pub person: String,
    pub name: String,
    pub miles: f64,
    pub coins: u32,
    pub at_ms: i64,
}

impl Store {
    pub(crate) fn add_sail_run(
        &self,
        workspace: &str,
        person: &str,
        miles: f64,
        coins: u32,
        at_ms: i64,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO sail_runs (workspace, person, miles, coins, at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![workspace, person, miles, coins, at_ms],
        )?;
        Ok(())
    }

    /// Each person's best run in `workspace` (furthest, then most coins, then the
    /// earliest), best first. People removed from the team are left out.
    pub(crate) fn sail_board(&self, workspace: &str) -> Result<Vec<SailBest>> {
        let mut stmt = self.conn.prepare(
            "SELECT r.person, p.name, r.miles, r.coins, r.at_ms
             FROM sail_runs r JOIN people p ON p.id = r.person AND p.removed = 0
             WHERE r.workspace = ?1 AND r.id = (
                 SELECT b.id FROM sail_runs b
                 WHERE b.workspace = r.workspace AND b.person = r.person
                 ORDER BY b.miles DESC, b.coins DESC, b.at_ms ASC, b.id ASC LIMIT 1)
             ORDER BY r.miles DESC, r.coins DESC, r.at_ms ASC, r.id ASC",
        )?;
        let rows = stmt.query_map([workspace], |r| {
            Ok(SailBest {
                person: r.get(0)?,
                name: r.get(1)?,
                miles: r.get(2)?,
                coins: r.get(3)?,
                at_ms: r.get(4)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::Role;

    #[test]
    fn the_board_keeps_each_persons_best_run_per_workspace() {
        let mut store = Store::open_in_memory().unwrap();
        store.add_person("ana", "Ana", Role::Owner, 1).unwrap();
        store.add_person("mia", "Mia", Role::Member, 1).unwrap();
        store.add_person("gone", "Gone", Role::Member, 1).unwrap();
        store.add_sail_run("w", "ana", 1.5, 3, 10).unwrap();
        store.add_sail_run("w", "ana", 2.5, 0, 20).unwrap();
        store.add_sail_run("w", "ana", 2.5, 1, 30).unwrap();
        store.add_sail_run("w", "mia", 4.0, 0, 15).unwrap();
        store.add_sail_run("w", "mia", 0.5, 9, 25).unwrap();
        store.add_sail_run("other", "ana", 9.0, 0, 5).unwrap();
        store.add_sail_run("w", "gone", 99.0, 0, 5).unwrap();
        assert!(store.remove_person("gone").unwrap());

        let board = store.sail_board("w").unwrap();
        let summary: Vec<_> = board
            .iter()
            .map(|b| (b.name.as_str(), b.miles, b.coins, b.at_ms))
            .collect();
        assert_eq!(
            summary,
            vec![("Mia", 4.0, 0, 15), ("Ana", 2.5, 1, 30)],
            "best per person, removed people left out, other workspaces apart"
        );
        assert!(store.sail_board("none").unwrap().is_empty());
    }
}
