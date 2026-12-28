//! Checks runs ("Done, checked"): one row per run of a repository's checks, with
//! the tail of its output. See `daemon/checks.rs`.

use super::*;
use styr_core::checks::{CheckCommand, ChecksBrief, ChecksRun, ChecksState};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS checks_runs (
    id          TEXT PRIMARY KEY NOT NULL,
    session_id  TEXT,
    root        TEXT NOT NULL,
    turn_seq    INTEGER,
    state       TEXT NOT NULL,
    summary     TEXT NOT NULL,
    passed      INTEGER,
    failed      INTEGER,
    started_ms  INTEGER NOT NULL,
    duration_ms INTEGER,
    inferred    INTEGER NOT NULL DEFAULT 0,
    commands    TEXT NOT NULL DEFAULT '[]',
    output      TEXT NOT NULL DEFAULT '',
    truncated   INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS checks_runs_session ON checks_runs(session_id, started_ms);
CREATE INDEX IF NOT EXISTS checks_runs_root ON checks_runs(root, started_ms);
";

pub(super) fn init(conn: &Connection) -> Result<()> {
    conn.execute_batch(SCHEMA)?;
    let has_baseline = conn
        .prepare("SELECT 1 FROM pragma_table_info('checks_runs') WHERE name = 'baseline'")?
        .exists([])?;
    if !has_baseline {
        conn.execute_batch("ALTER TABLE checks_runs ADD COLUMN baseline TEXT")?;
    }
    let has_failure = conn
        .prepare("SELECT 1 FROM pragma_table_info('checks_runs') WHERE name = 'failure'")?
        .exists([])?;
    if !has_failure {
        conn.execute_batch("ALTER TABLE checks_runs ADD COLUMN failure TEXT")?;
    }
    let has_rehearsal = conn
        .prepare("SELECT 1 FROM pragma_table_info('checks_runs') WHERE name = 'rehearsal'")?
        .exists([])?;
    if !has_rehearsal {
        conn.execute_batch("ALTER TABLE checks_runs ADD COLUMN rehearsal TEXT")?;
    }
    Ok(())
}

/// Runs kept per repository; older ones (and their output) are dropped.
const KEEP_PER_ROOT: i64 = 50;

const COLS: &str = "id, session_id, root, state, summary, passed, failed, started_ms, \
     duration_ms, inferred, commands, output, truncated, failure, rehearsal";

fn run_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ChecksRun> {
    let session: Option<String> = r.get(1)?;
    let root: String = r.get(2)?;
    let state: String = r.get(3)?;
    let commands: String = r.get(10)?;
    let failure: Option<String> = r.get("failure")?;
    // Read leniently: a query may leave it out.
    let rehearsal: Option<styr_core::checks::Rehearsal> = r
        .get::<_, Option<String>>("rehearsal")
        .unwrap_or(None)
        .and_then(|json| serde_json::from_str(&json).ok());
    Ok(ChecksRun {
        brief: ChecksBrief {
            run: r.get(0)?,
            state: ChecksState::parse(&state),
            summary: r.get(4)?,
            passed: r.get::<_, Option<i64>>(5)?.map(|n| n as u32),
            failed: r.get::<_, Option<i64>>(6)?.map(|n| n as u32),
            started_ms: r.get(7)?,
            duration_ms: r.get::<_, Option<i64>>(8)?.map(|n| n as u64),
            inferred: r.get(9)?,
            failure: failure.and_then(|json| serde_json::from_str(&json).ok()),
            rehearsed: rehearsal.is_some(),
            by_command: None,
        },
        session: session.map(|s| SessionId::from(s.as_str())),
        root: PathBuf::from(root),
        commands: serde_json::from_str::<Vec<CheckCommand>>(&commands).unwrap_or_default(),
        output: r.get(11)?,
        truncated: r.get(12)?,
        freshness: None,
        rehearsal,
    })
}

pub(crate) struct StoredChecksRun {
    pub run: ChecksRun,
    pub baseline: Option<String>,
}

fn stored_run_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<StoredChecksRun> {
    Ok(StoredChecksRun {
        run: run_row(r)?,
        baseline: r.get("baseline")?,
    })
}

impl Store {
    /// Insert or replace a run (a running one first, then its result).
    pub fn save_checks_run(
        &mut self,
        run: &ChecksRun,
        turn_seq: Option<u64>,
        baseline: Option<&str>,
    ) -> Result<()> {
        let b = &run.brief;
        self.conn.execute(
            "INSERT INTO checks_runs (id, session_id, root, turn_seq, state, summary, passed,
                 failed, started_ms, duration_ms, inferred, commands, output, truncated, baseline,
                 failure, rehearsal)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)
             ON CONFLICT(id) DO UPDATE SET state = ?5, summary = ?6, passed = ?7, failed = ?8,
                 duration_ms = ?10, output = ?13, truncated = ?14, baseline = ?15, failure = ?16,
                 rehearsal = ?17",
            params![
                b.run,
                run.session.as_ref().map(|s| s.as_str()),
                run.root.to_string_lossy(),
                turn_seq.map(|s| s as i64),
                b.state.as_str(),
                b.summary,
                b.passed.map(i64::from),
                b.failed.map(i64::from),
                b.started_ms,
                b.duration_ms.map(|d| d as i64),
                b.inferred,
                serde_json::to_string(&run.commands)?,
                run.output,
                run.truncated,
                baseline,
                b.failure.as_ref().map(serde_json::to_string).transpose()?,
                run.rehearsal
                    .as_ref()
                    .map(serde_json::to_string)
                    .transpose()?,
            ],
        )?;
        self.conn.execute(
            "DELETE FROM checks_runs WHERE root = ?1 AND id NOT IN
                 (SELECT id FROM checks_runs WHERE root = ?1 ORDER BY started_ms DESC LIMIT ?2)",
            params![run.root.to_string_lossy(), KEEP_PER_ROOT],
        )?;
        Ok(())
    }

    pub(crate) fn checks_run(&self, id: &str) -> Result<Option<StoredChecksRun>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {COLS}, baseline FROM checks_runs WHERE id = ?1"),
                [id],
                stored_run_row,
            )
            .optional()?)
    }

    /// A session's latest run.
    pub fn latest_checks_of_session(&self, session: &SessionId) -> Result<Option<ChecksBrief>> {
        Ok(self
            .conn
            .query_row(
                &format!(
                    "SELECT {COLS} FROM checks_runs WHERE session_id = ?1
                     ORDER BY started_ms DESC, rowid DESC LIMIT 1"
                ),
                [session.as_str()],
                run_row,
            )
            .optional()?
            .map(|r| r.brief))
    }

    pub(crate) fn latest_finished_checks_of_session(
        &self,
        session: &SessionId,
    ) -> Result<Option<ChecksBrief>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id, session_id, root, state, summary, passed, failed, started_ms,
                    duration_ms, inferred, '[]', '', 0, failure
                 FROM checks_runs WHERE session_id = ?1 AND state != 'running'
                 ORDER BY started_ms DESC, rowid DESC LIMIT 1",
                [session.as_str()],
                run_row,
            )
            .optional()?
            .map(|run| run.brief))
    }

    pub(crate) fn checks_for_turn(
        &self,
        session: &SessionId,
        seq: u64,
    ) -> Result<Option<(ChecksState, Option<u32>)>> {
        Ok(self
            .conn
            .query_row(
                "SELECT state, failed FROM checks_runs WHERE session_id = ?1 AND turn_seq = ?2
             ORDER BY started_ms DESC, rowid DESC LIMIT 1",
                params![session.as_str(), seq as i64],
                |row| Ok((ChecksState::parse(&row.get::<_, String>(0)?), row.get(1)?)),
            )
            .optional()?)
    }

    /// One indexed lookup per session in a single statement. Do not load the
    /// potentially large output/commands just to render a badge.
    pub(crate) fn latest_checks_of_sessions(
        &self,
    ) -> Result<std::collections::HashMap<SessionId, ChecksBrief>> {
        let mut stmt = self.conn.prepare(
            "SELECT c.id, c.session_id, c.root, c.state, c.summary, c.passed,
                    c.failed, c.started_ms, c.duration_ms, c.inferred, '[]', '', 0, c.failure,
                    c.rehearsal
             FROM sessions s JOIN checks_runs c ON c.rowid = (
                SELECT rowid FROM checks_runs WHERE session_id = s.id
                ORDER BY started_ms DESC, rowid DESC LIMIT 1)",
        )?;
        let rows = stmt.query_map([], run_row)?;
        Ok(rows
            .filter_map(|r| r.ok())
            .filter_map(|r| r.session.map(|s| (s, r.brief)))
            .collect())
    }

    /// A repository's latest run.
    pub(crate) fn latest_checks_of_root(&self, root: &Path) -> Result<Option<StoredChecksRun>> {
        Ok(self
            .conn
            .query_row(
                &format!(
                    "SELECT {COLS}, baseline FROM checks_runs WHERE root = ?1
                     ORDER BY started_ms DESC, rowid DESC LIMIT 1"
                ),
                [root.to_string_lossy()],
                stored_run_row,
            )
            .optional()?)
    }

    pub(crate) fn latest_review_checks_baseline(
        &self,
        session: &SessionId,
        root: &Path,
    ) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT baseline FROM checks_runs
                 WHERE session_id = ?1 AND root = ?2 AND state IN ('passed', 'failed')
             ORDER BY started_ms DESC, rowid DESC LIMIT 1",
                params![session.as_str(), root.to_string_lossy()],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten())
    }

    /// Capture IDs before accepting requests; load check output only during
    /// background recovery.
    pub(crate) fn running_check_ids(&self) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id FROM checks_runs WHERE state = 'running'")?;
        Ok(stmt
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Runs left `running` (styrd stopped during them).
    pub fn running_checks(&self) -> Result<Vec<ChecksRun>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {COLS} FROM checks_runs WHERE state = 'running'"
        ))?;
        Ok(stmt
            .query_map([], run_row)?
            .collect::<rusqlite::Result<_>>()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(id: &str, root: &str, at: i64, state: ChecksState) -> ChecksRun {
        ChecksRun {
            brief: ChecksBrief {
                run: id.into(),
                state,
                summary: "s".into(),
                passed: Some(3),
                failed: None,
                started_ms: at,
                duration_ms: None,
                inferred: true,
                failure: None,
                rehearsed: false,
                by_command: None,
            },
            session: Some(SessionId::from("s1")),
            root: root.into(),
            commands: vec![CheckCommand {
                name: "tests".into(),
                run: "cargo test".into(),
            }],
            output: "ok".into(),
            truncated: false,
            freshness: None,
            rehearsal: None,
        }
    }

    #[test]
    fn existing_check_rows_have_no_baseline_or_failure_group_after_upgrade() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(SCHEMA).unwrap();
        conn.execute(
            "INSERT INTO checks_runs (id, root, state, summary, started_ms)
             VALUES ('legacy', '/r', 'passed', 'checks pass', 1)",
            [],
        )
        .unwrap();
        let store = Store::init(conn).unwrap();
        init(&store.conn).unwrap(); // Reopening is safe.
        let legacy = store.checks_run("legacy").unwrap().unwrap();
        assert_eq!(legacy.run.brief.state, ChecksState::Passed);
        assert_eq!(legacy.baseline, None);
        assert_eq!(legacy.run.brief.failure, None);
    }

    #[test]
    fn a_rehearsal_is_kept_with_its_run_and_badges_still_read() {
        use styr_core::checks::{Rehearsal, RehearsalConflict, RehearsedRef};
        let mut store = Store::open_in_memory().unwrap();
        let mut r = run("rh", "/repo/.git/styrman-rehearsals", 7, ChecksState::Failed);
        r.rehearsal = Some(Rehearsal {
            repo: "/repo".into(),
            base: RehearsedRef {
                name: "main".into(),
                commit: "abc".into(),
            },
            items: vec![RehearsedRef {
                name: "one".into(),
                commit: "def".into(),
            }],
            merged: 0,
            conflict: Some(RehearsalConflict {
                item: "one".into(),
                files: vec!["a.rs".into()],
                message: None,
            }),
            not_run: vec!["tests".into()],
            confined: None,
            expired: None,
            log: None,
        });
        r.brief.rehearsed = true;
        store.save_checks_run(&r, None, None).unwrap();
        assert_eq!(store.checks_run("rh").unwrap().unwrap().run, r);
        // The session's badge says it's a rehearsal too.
        let brief = store
            .latest_checks_of_session(&SessionId::from("s1"))
            .unwrap()
            .unwrap();
        assert_eq!(brief, r.brief);
        assert_eq!(
            store.latest_checks_of_sessions().unwrap().len(),
            0,
            "no such session row"
        );
        // Closing it after a restart keeps it.
        let mut closed = r.clone();
        closed.brief.state = ChecksState::Error;
        store.save_checks_run(&closed, None, None).unwrap();
        assert_eq!(
            store.checks_run("rh").unwrap().unwrap().run.rehearsal,
            r.rehearsal
        );
    }

    #[test]
    fn saves_updates_and_finds_latest() {
        let mut s = Store::open_in_memory().unwrap();
        s.save_checks_run(&run("a", "/r", 1, ChecksState::Running), Some(4), None)
            .unwrap();
        let mut done = run("a", "/r", 1, ChecksState::Failed);
        done.brief.failed = Some(2);
        done.brief.failure = Some(styr_core::checks::ChecksFailure {
            key: "key".into(),
            diagnostic: "error: boom".into(),
            command: Some("cargo test".into()),
            finished_ms: Some(3),
            branch: Some("main".into()),
        });
        done.output = "boom".into();
        s.save_checks_run(&done, Some(4), Some("tree")).unwrap();
        let got = s.checks_run("a").unwrap().unwrap();
        assert_eq!(got.run, done);
        assert_eq!(
            s.latest_checks_of_session(&SessionId::from("s1")).unwrap(),
            Some(done.brief)
        );
        assert_eq!(got.baseline.as_deref(), Some("tree"));
        s.save_checks_run(&run("b", "/r", 2, ChecksState::Running), None, None)
            .unwrap();
        assert_eq!(
            s.latest_checks_of_session(&SessionId::from("s1"))
                .unwrap()
                .unwrap()
                .run,
            "b"
        );
        assert_eq!(
            s.latest_checks_of_root(Path::new("/r"))
                .unwrap()
                .unwrap()
                .run
                .brief
                .run,
            "b"
        );
        assert_eq!(s.running_checks().unwrap().len(), 1);
        assert!(
            s.latest_checks_of_root(Path::new("/other"))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn keeps_the_newest_runs_per_root() {
        let mut s = Store::open_in_memory().unwrap();
        for i in 0..(KEEP_PER_ROOT + 5) {
            s.save_checks_run(
                &run(&format!("r{i}"), "/r", i, ChecksState::Passed),
                None,
                None,
            )
            .unwrap();
        }
        assert!(s.checks_run("r0").unwrap().is_none());
        assert!(
            s.checks_run(&format!("r{}", KEEP_PER_ROOT + 4))
                .unwrap()
                .is_some()
        );
    }
}
