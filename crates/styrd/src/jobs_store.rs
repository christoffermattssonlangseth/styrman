//! Recurring jobs in SQLite (docs/jobs.md): the repositories styrd looks in, each
//! job's state (paused, its next scheduled time, a watch folder's last look) and
//! the runs. New tables only, created if missing on every open (no schema
//! version of their own); an older styrd leaves them alone. A run is kept as its
//! wire shape in JSON, with the columns it's looked up by beside it.

use super::Store;
use anyhow::Result;
use rusqlite::{OptionalExtension, params};
use styr_core::jobs::{HISTORY, JobOutcome, JobRun, RunTrigger};

pub(crate) const RUN_LIMIT_WINDOW_MS: i64 = 24 * 60 * 60 * 1_000;

// Older rows have no admission flag. Recognize historical automatic starts
// without counting skipped slots or usage-queue entries that never launched.
const AUTOMATIC_START: &str = "COALESCE(automatic_start,
    CASE WHEN json_valid(data) THEN
        json_extract(data, '$.trigger') IN ('watch', 'schedule', 'wake')
        AND (outcome IN ('running', 'ready', 'no_change')
             OR (outcome = 'failed' AND session IS NOT NULL))
    ELSE 0 END, 0)";

pub(crate) const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS job_repos (
    repo     TEXT PRIMARY KEY NOT NULL,
    added_ms INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS job_state (
    repo         TEXT NOT NULL,
    job          TEXT NOT NULL,
    paused       INTEGER NOT NULL DEFAULT 0,
    schedule     TEXT,
    next_due_ms  INTEGER,
    last_fire_ms INTEGER,
    watch_seen   TEXT,
    last_seen_ms INTEGER,
    PRIMARY KEY (repo, job)
);
CREATE TABLE IF NOT EXISTS job_files (
    repo        TEXT PRIMARY KEY NOT NULL,
    sha256      TEXT NOT NULL,
    text        TEXT NOT NULL,
    accepted_ms INTEGER NOT NULL,
    accepted_by TEXT
);
CREATE TABLE IF NOT EXISTS job_runs (
    id          TEXT PRIMARY KEY NOT NULL,
    repo        TEXT NOT NULL,
    job         TEXT NOT NULL,
    outcome     TEXT NOT NULL,
    started_ms  INTEGER NOT NULL,
    finished_ms INTEGER,
    session     TEXT,
    worktree    TEXT,
    budget_min  INTEGER NOT NULL DEFAULT 60,
    tip         TEXT,
    data        TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS job_runs_job ON job_runs(repo, job, started_ms);
CREATE INDEX IF NOT EXISTS job_runs_session ON job_runs(session);
CREATE INDEX IF NOT EXISTS job_runs_started ON job_runs(started_ms);
"#;

/// Columns added after the tables first appeared: added when missing.
const ADDED: [(&str, &str); 4] = [
    ("job_state", "last_seen_ms INTEGER"),
    ("job_state", "limit_notice TEXT"),
    ("job_runs", "tip TEXT"),
    ("job_runs", "automatic_start INTEGER"),
];

/// Bring tables made by an earlier build up to date.
pub(crate) fn upgrade(conn: &rusqlite::Connection) -> Result<()> {
    for (table, column) in ADDED {
        let name = column.split_whitespace().next().unwrap_or(column);
        let has: bool = conn
            .prepare(&format!(
                "SELECT 1 FROM pragma_table_info('{table}') WHERE name = ?1"
            ))?
            .exists([name])?;
        if !has {
            conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column}"))?;
        }
    }
    Ok(())
}

/// A job's state in styrd (not in its file).
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct JobState {
    pub repo: String,
    pub job: String,
    pub paused: bool,
    /// The schedule text `next_due_ms` was computed for.
    pub schedule: Option<String>,
    pub next_due_ms: Option<i64>,
    /// When the job last started a run (or a run was skipped) from its trigger.
    pub last_fire_ms: Option<i64>,
    /// A watch job's folder as of its last run (JSON, see jobs_watch.rs).
    pub watch_seen: Option<String>,
    /// The last tick that saw the job in its (accepted, readable) file.
    pub last_seen_ms: Option<i64>,
}

/// The accepted version of a repository's jobs file.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct AcceptedFile {
    pub sha256: String,
    pub text: String,
}

/// A run as styrd keeps it: the wire shape, its worktree and budget.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RunRow {
    pub run: JobRun,
    pub worktree: Option<String>,
    pub budget_min: u32,
    /// The branch's commit when the run ended (and was checked): approving
    /// refuses a branch that moved since.
    pub tip: Option<String>,
}

type Raw = (String, Option<String>, u32, Option<String>, String);

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Raw> {
    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
}

/// Rows whose data doesn't read (a newer or broken build wrote them) are left
/// out and logged; `job_run_blockers` still counts them.
fn decode(rows: Vec<Raw>) -> Vec<RunRow> {
    rows.into_iter()
        .filter_map(|(data, worktree, budget_min, tip, id)| {
            let mut run: JobRun = match serde_json::from_str(&data) {
                Ok(r) => r,
                Err(e) => {
                    tracing::warn!(run = %id, "a job run's record doesn't read: {e}");
                    return None;
                }
            };
            run.needs_review = run.waiting();
            Some(RunRow {
                run,
                worktree,
                budget_min,
                tip,
            })
        })
        .collect()
}

impl Store {
    pub(crate) fn add_job_repo(&self, repo: &str, now_ms: i64) -> Result<bool> {
        Ok(self.conn.execute(
            "INSERT OR IGNORE INTO job_repos (repo, added_ms) VALUES (?1, ?2)",
            params![repo, now_ms],
        )? > 0)
    }

    pub(crate) fn job_repos(&self) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT repo FROM job_repos ORDER BY repo")?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn job_state(&self, repo: &str, job: &str) -> Result<JobState> {
        let found = self
            .conn
            .query_row(
                "SELECT paused, schedule, next_due_ms, last_fire_ms, watch_seen, last_seen_ms
                 FROM job_state WHERE repo = ?1 AND job = ?2",
                params![repo, job],
                |r| {
                    Ok(JobState {
                        repo: repo.to_owned(),
                        job: job.to_owned(),
                        paused: r.get::<_, i64>(0)? != 0,
                        schedule: r.get(1)?,
                        next_due_ms: r.get(2)?,
                        last_fire_ms: r.get(3)?,
                        watch_seen: r.get(4)?,
                        last_seen_ms: r.get(5)?,
                    })
                },
            )
            .optional()?;
        Ok(found.unwrap_or_else(|| JobState {
            repo: repo.to_owned(),
            job: job.to_owned(),
            ..Default::default()
        }))
    }

    pub(crate) fn save_job_state(&self, s: &JobState) -> Result<()> {
        self.conn.execute(
            "INSERT INTO job_state (repo, job, paused, schedule, next_due_ms, last_fire_ms, watch_seen, last_seen_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(repo, job) DO UPDATE SET paused = excluded.paused,
                 schedule = excluded.schedule, next_due_ms = excluded.next_due_ms,
                 last_fire_ms = excluded.last_fire_ms, watch_seen = excluded.watch_seen,
                 last_seen_ms = excluded.last_seen_ms",
            params![
                s.repo,
                s.job,
                s.paused as i64,
                s.schedule,
                s.next_due_ms,
                s.last_fire_ms,
                s.watch_seen,
                s.last_seen_ms
            ],
        )?;
        Ok(())
    }

    pub(crate) fn save_job_run(&self, r: &RunRow) -> Result<()> {
        let mut run = r.run.clone();
        run.needs_review = run.waiting();
        self.conn.execute(
            "INSERT INTO job_runs (id, repo, job, outcome, started_ms, finished_ms, session, worktree, budget_min, data, tip)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
             ON CONFLICT(id) DO UPDATE SET outcome = excluded.outcome,
                 started_ms = excluded.started_ms,
                 finished_ms = excluded.finished_ms, session = excluded.session,
                 worktree = excluded.worktree, budget_min = excluded.budget_min,
                 data = excluded.data, tip = excluded.tip",
            params![
                run.id,
                run.repo,
                run.job,
                run.outcome.as_str(),
                run.started_ms,
                run.finished_ms,
                run.session.as_ref().map(|s| s.as_str().to_owned()),
                r.worktree,
                r.budget_min,
                serde_json::to_string(&run)?,
                r.tip
            ],
        )?;
        Ok(())
    }

    /// Record the admission before launching the agent and re-arm its notice.
    pub(crate) fn admit_automatic_job_run(&self, row: &RunRow) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        self.save_job_run(row)?;
        tx.execute(
            "UPDATE job_runs SET automatic_start = 1 WHERE id = ?1",
            [&row.run.id],
        )?;
        tx.execute(
            "UPDATE job_state SET limit_notice = NULL WHERE repo = ?1 AND job = ?2",
            params![row.run.repo, row.run.job],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// The job held a slot but its launcher was never invoked.
    pub(crate) fn save_job_launch_skip(&self, row: &RunRow) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        self.save_job_run(row)?;
        tx.execute(
            "UPDATE job_runs SET automatic_start = 0 WHERE id = ?1",
            [&row.run.id],
        )?;
        tx.execute(
            "DELETE FROM meta WHERE key = ?1",
            [format!("ladder.job.{}", row.run.id)],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Record a blocked slot and return whether this is the first of the trip.
    pub(crate) fn save_job_limit_skip(&self, row: &mut RunRow) -> Result<bool> {
        let tx = self.conn.unchecked_transaction()?;
        let previous: Option<String> = tx
            .query_row(
                "SELECT limit_notice FROM job_state WHERE repo = ?1 AND job = ?2",
                params![row.run.repo, row.run.job],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        if row.run.trigger == RunTrigger::Watch
            && let Some(id) = &previous
            && self
                .job_run(id)?
                .is_some_and(|r| r.run.trigger == RunTrigger::Watch)
        {
            row.run.id.clone_from(id);
        }
        self.save_job_run(row)?;
        tx.execute(
            "INSERT INTO job_state (repo, job, limit_notice) VALUES (?1, ?2, ?3)
             ON CONFLICT(repo, job) DO UPDATE SET limit_notice = excluded.limit_notice",
            params![row.run.repo, row.run.job, row.run.id],
        )?;
        tx.commit()?;
        Ok(previous.is_none())
    }

    /// When the run at the limit drops out of the rolling window. Use the
    /// Nth newest so lowering a limit waits for enough older runs to expire.
    pub(crate) fn job_limit_until(
        &self,
        now: i64,
        limit: u32,
        job: Option<(&str, &str)>,
    ) -> Result<Option<i64>> {
        let cutoff = now - RUN_LIMIT_WINDOW_MS;
        let mut sql =
            format!("SELECT started_ms FROM job_runs WHERE started_ms > ?1 AND {AUTOMATIC_START}");
        if job.is_some() {
            sql.push_str(" AND repo = ?3 AND job = ?4");
        }
        sql.push_str(" ORDER BY started_ms DESC LIMIT 1 OFFSET ?2");
        let mut stmt = self.conn.prepare_cached(&sql)?;
        let boundary: Option<i64> = match job {
            Some((repo, name)) => {
                stmt.query_row(params![cutoff, limit - 1, repo, name], |r| r.get(0))
            }
            None => stmt.query_row(params![cutoff, limit - 1], |r| r.get(0)),
        }
        .optional()?;
        Ok(boundary.map(|ms| ms + RUN_LIMIT_WINDOW_MS))
    }

    pub(crate) fn job_run(&self, id: &str) -> Result<Option<RunRow>> {
        let mut stmt = self
            .conn
            .prepare("SELECT data, worktree, budget_min, tip, id FROM job_runs WHERE id = ?1")?;
        let rows = stmt
            .query_map([id], row)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(decode(rows).pop())
    }

    /// Runs whose id starts with `prefix` (at most a few).
    pub(crate) fn job_runs_by_prefix(&self, prefix: &str) -> Result<Vec<RunRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT data, worktree, budget_min, tip, id FROM job_runs
             WHERE substr(id, 1, length(?1)) = ?1 ORDER BY started_ms DESC LIMIT 5",
        )?;
        let rows = stmt
            .query_map([prefix], row)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(decode(rows))
    }

    /// Newest first; `repo` and `job` narrow it.
    pub(crate) fn job_runs(&self, repo: Option<&str>, job: Option<&str>) -> Result<Vec<RunRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT data, worktree, budget_min, tip, id FROM job_runs
             WHERE (?1 IS NULL OR repo = ?1) AND (?2 IS NULL OR job = ?2)
             ORDER BY started_ms DESC, id DESC",
        )?;
        let rows = stmt
            .query_map(params![repo, job], row)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(decode(rows))
    }

    /// Public history keeps its usual size even when older starts still count
    /// towards a cap. Keep live runs, review items and the current limit notice.
    pub(crate) fn job_history(&self, repo: &str, job: Option<&str>) -> Result<Vec<RunRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT data, worktree, budget_min, tip, id,
                    rank <= ?3 OR COALESCE(id = limit_notice, 0) FROM (
                 SELECT r.*, s.limit_notice,
                     ROW_NUMBER() OVER (PARTITION BY r.job ORDER BY started_ms DESC, id DESC) AS rank
                 FROM job_runs r LEFT JOIN job_state s ON s.repo = r.repo AND s.job = r.job
                 WHERE r.repo = ?1 AND (?2 IS NULL OR r.job = ?2)
             )
             WHERE rank <= ?3 OR outcome IN ('running', 'queued', 'ready', 'failed')
                 OR id = limit_notice
             ORDER BY started_ms DESC, id DESC",
        )?;
        let rows = stmt
            .query_map(params![repo, job, HISTORY as i64], |r| {
                Ok((row(r)?, r.get::<_, bool>(5)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows
            .into_iter()
            .flat_map(|(raw, visible)| {
                decode(vec![raw]).into_iter().filter(move |r| {
                    visible
                        || r.run.waiting()
                        || matches!(r.run.outcome, JobOutcome::Running | JobOutcome::Queued)
                })
            })
            .collect())
    }

    pub(crate) fn queued_job_runs(&self) -> Result<Vec<RunRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT data, worktree, budget_min, tip, id FROM job_runs WHERE outcome = 'queued'",
        )?;
        let rows = stmt.query_map([], row)?.collect::<rusqlite::Result<_>>()?;
        Ok(decode(rows))
    }

    pub(crate) fn running_job_runs(&self) -> Result<Vec<RunRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT data, worktree, budget_min, tip, id FROM job_runs WHERE outcome = 'running'",
        )?;
        let rows = stmt.query_map([], row)?.collect::<rusqlite::Result<_>>()?;
        Ok(decode(rows))
    }

    pub(crate) fn job_run_for_session(&self, session: &str) -> Result<Option<RunRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT data, worktree, budget_min, tip, id FROM job_runs WHERE session = ?1
             ORDER BY started_ms DESC LIMIT 1",
        )?;
        let rows = stmt
            .query_map([session], row)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(decode(rows).pop())
    }

    /// For the Work list: live runs, ones that may wait for review, and ones
    /// finished since `since_ms`; newest first, at most `limit`.
    pub(crate) fn work_job_runs(&self, since_ms: i64, limit: usize) -> Result<Vec<JobRun>> {
        let mut stmt = self.conn.prepare(
            "SELECT data, worktree, budget_min, tip, id FROM job_runs
             WHERE outcome IN ('running', 'queued', 'ready', 'failed') OR finished_ms >= ?1
             ORDER BY started_ms DESC, id DESC LIMIT ?2",
        )?;
        let rows = stmt
            .query_map(params![since_ms, limit as i64], row)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(decode(rows).into_iter().map(|r| r.run).collect())
    }

    /// Runs that finished at or after `since_ms` (not skipped or still
    /// running ones), newest first.
    pub(crate) fn job_runs_since(&self, since_ms: i64) -> Result<Vec<JobRun>> {
        let mut stmt = self.conn.prepare(
            "SELECT data, worktree, budget_min, tip, id FROM job_runs
             WHERE outcome NOT IN ('skipped', 'running') AND finished_ms >= ?1
             ORDER BY started_ms DESC, id DESC",
        )?;
        let rows = stmt
            .query_map([since_ms], row)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(decode(rows).into_iter().map(|r| r.run).collect())
    }

    /// Runs of a job whose record doesn't read but whose outcome column says
    /// running, ready or failed: they hold the job back like any such run (a
    /// broken record never lets a second run overlap a live one).
    pub(crate) fn unreadable_job_runs(&self, repo: &str, job: &str) -> Result<usize> {
        let mut stmt = self.conn.prepare(
            "SELECT data, worktree, budget_min, tip, id FROM job_runs
             WHERE repo = ?1 AND job = ?2 AND outcome IN ('running', 'ready', 'failed')",
        )?;
        let rows: Vec<Raw> = stmt
            .query_map(params![repo, job], row)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows
            .iter()
            .filter(|r| serde_json::from_str::<JobRun>(&r.0).is_err())
            .count())
    }

    /// When the last tick saw any job.
    pub(crate) fn last_job_tick_ms(&self) -> Result<Option<i64>> {
        Ok(self
            .conn
            .query_row("SELECT MAX(last_seen_ms) FROM job_state", [], |r| r.get(0))?)
    }

    /// The accepted version of `repo`'s jobs file, if any.
    pub(crate) fn accepted_jobs_file(&self, repo: &str) -> Result<Option<AcceptedFile>> {
        Ok(self
            .conn
            .query_row(
                "SELECT sha256, text FROM job_files WHERE repo = ?1",
                [repo],
                |r| {
                    Ok(AcceptedFile {
                        sha256: r.get(0)?,
                        text: r.get(1)?,
                    })
                },
            )
            .optional()?)
    }

    pub(crate) fn accept_jobs_file(
        &self,
        repo: &str,
        sha256: &str,
        text: &str,
        by: Option<&str>,
        now_ms: i64,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO job_files (repo, sha256, text, accepted_ms, accepted_by)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(repo) DO UPDATE SET sha256 = excluded.sha256, text = excluded.text,
                 accepted_ms = excluded.accepted_ms, accepted_by = excluded.accepted_by",
            params![repo, sha256, text, now_ms, by],
        )?;
        Ok(())
    }

    /// Keep a job's newest `keep` runs, and every one that is running or waiting
    /// for review.
    pub(crate) fn prune_job_runs(
        &self,
        repo: &str,
        job: &str,
        keep: usize,
        now: i64,
    ) -> Result<usize> {
        let old: Vec<RunRow> = self
            .job_runs(Some(repo), Some(job))?
            .into_iter()
            .skip(keep)
            .filter(|r| {
                !matches!(r.run.outcome, JobOutcome::Running | JobOutcome::Queued)
                    && !r.run.waiting()
            })
            .collect();
        let mut delete = self.conn.prepare_cached(&format!(
            "DELETE FROM job_runs WHERE id = ?1
                AND NOT (started_ms > ?2 AND {AUTOMATIC_START})
                AND NOT EXISTS (SELECT 1 FROM job_state WHERE repo = ?3 AND job = ?4
                                AND limit_notice = ?1)"
        ))?;
        let mut dropped = 0;
        for r in old {
            dropped += delete.execute(params![r.run.id, now - RUN_LIMIT_WINDOW_MS, repo, job])?;
        }
        Ok(dropped)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use styr_core::ids::AgentKind;
    use styr_core::jobs::{JobReview, RunTrigger};

    fn run(id: &str, job: &str, started: i64, outcome: JobOutcome) -> RunRow {
        RunRow {
            run: JobRun {
                id: id.into(),
                repo: "/r".into(),
                repo_name: "r".into(),
                job: job.into(),
                agent: AgentKind::Claude,
                trigger: RunTrigger::Schedule,
                outcome,
                review: None,
                needs_review: false,
                reason: None,
                started_ms: started,
                finished_ms: (outcome != JobOutcome::Running).then_some(started + 10),
                session: None,
                branch: Some(format!("styrman/job-{job}-{id}")),
                base: Some("main".into()),
                base_commit: None,
                commits: 1,
                files_changed: 1,
                insertions: 1,
                deletions: 0,
                summary: None,
                checks: None,
                new_files: vec![],
                waiting: None,
            },
            worktree: Some("/w".into()),
            budget_min: 60,
            tip: None,
        }
    }

    #[test]
    fn runs_state_and_repos_round_trip_and_prune() {
        let store = Store::open_in_memory().unwrap();
        assert!(store.add_job_repo("/r", 1).unwrap());
        assert!(!store.add_job_repo("/r", 2).unwrap());
        assert_eq!(store.job_repos().unwrap(), ["/r"]);

        let mut st = store.job_state("/r", "deps").unwrap();
        assert!(!st.paused && st.next_due_ms.is_none());
        st.paused = true;
        st.next_due_ms = Some(5);
        st.schedule = Some("daily 03:00".into());
        store.save_job_state(&st).unwrap();
        assert_eq!(store.job_state("/r", "deps").unwrap(), st);

        // 35 finished runs, one waiting for review (old), one running.
        for i in 0..35 {
            store
                .save_job_run(&run(
                    &format!("n{i:02}"),
                    "deps",
                    100 + i,
                    JobOutcome::NoChange,
                ))
                .unwrap();
        }
        store
            .save_job_run(&run("waiting", "deps", 1, JobOutcome::Ready))
            .unwrap();
        let mut reviewed = run("reviewed", "deps", 2, JobOutcome::Ready);
        reviewed.run.review = Some(JobReview::Discarded);
        store.save_job_run(&reviewed).unwrap();
        store
            .save_job_run(&run("going", "deps", 3, JobOutcome::Running))
            .unwrap();
        store
            .save_job_run(&run("other", "qc", 4, JobOutcome::Failed))
            .unwrap();

        let w = store.job_run("waiting").unwrap().unwrap();
        assert!(w.run.needs_review);
        assert_eq!(w.worktree.as_deref(), Some("/w"));
        assert_eq!(store.running_job_runs().unwrap().len(), 1);
        assert_eq!(store.job_runs_by_prefix("n0").unwrap().len(), 5);

        let dropped = store
            .prune_job_runs("/r", "deps", 30, RUN_LIMIT_WINDOW_MS + 1_000)
            .unwrap();
        // 38 runs of deps: the newest 30 stay, and of the rest the waiting and
        // running ones; reviewed and 5 old no_change runs go.
        assert_eq!(dropped, 6);
        let left = store.job_runs(Some("/r"), Some("deps")).unwrap();
        assert_eq!(left.len(), 32);
        assert!(left.iter().any(|r| r.run.id == "waiting"));
        assert!(left.iter().any(|r| r.run.id == "going"));
        assert!(!left.iter().any(|r| r.run.id == "reviewed"));
        assert_eq!(left[0].run.id, "n34");
        assert_eq!(store.job_runs(None, None).unwrap().len(), 33);

        // Since: finished at or after; never running or skipped ones.
        store
            .save_job_run(&run("skip", "qc", 500, JobOutcome::Skipped))
            .unwrap();
        let since: Vec<String> = store
            .job_runs_since(140)
            .unwrap()
            .into_iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(since, ["n34", "n33", "n32", "n31", "n30"]);
    }
}
