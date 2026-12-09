//! Recurring jobs in SQLite (docs/jobs.md): the repositories styrd looks in, each
//! job's state (paused, its next scheduled time, a watch folder's last look) and
//! the runs. New tables only, created if missing on every open (no schema
//! version of their own); an older styrd leaves them alone. A run is kept as its
//! wire shape in JSON, with the columns it's looked up by beside it.

use super::Store;
use anyhow::Result;
use rusqlite::{OptionalExtension, params};
use styr_core::jobs::{JobOutcome, JobRun};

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
    PRIMARY KEY (repo, job)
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
    data        TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS job_runs_job ON job_runs(repo, job, started_ms);
CREATE INDEX IF NOT EXISTS job_runs_session ON job_runs(session);
"#;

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
}

/// A run as styrd keeps it: the wire shape, its worktree and budget.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RunRow {
    pub run: JobRun,
    pub worktree: Option<String>,
    pub budget_min: u32,
}

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<(String, Option<String>, u32)> {
    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
}

fn decode(rows: Vec<(String, Option<String>, u32)>) -> Vec<RunRow> {
    rows.into_iter()
        .filter_map(|(data, worktree, budget_min)| {
            let mut run: JobRun = serde_json::from_str(&data).ok()?;
            run.needs_review = run.waiting();
            Some(RunRow {
                run,
                worktree,
                budget_min,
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
        let mut stmt = self.conn.prepare("SELECT repo FROM job_repos ORDER BY repo")?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn job_state(&self, repo: &str, job: &str) -> Result<JobState> {
        let found = self
            .conn
            .query_row(
                "SELECT paused, schedule, next_due_ms, last_fire_ms, watch_seen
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
            "INSERT INTO job_state (repo, job, paused, schedule, next_due_ms, last_fire_ms, watch_seen)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(repo, job) DO UPDATE SET paused = excluded.paused,
                 schedule = excluded.schedule, next_due_ms = excluded.next_due_ms,
                 last_fire_ms = excluded.last_fire_ms, watch_seen = excluded.watch_seen",
            params![
                s.repo,
                s.job,
                s.paused as i64,
                s.schedule,
                s.next_due_ms,
                s.last_fire_ms,
                s.watch_seen
            ],
        )?;
        Ok(())
    }

    pub(crate) fn save_job_run(&self, r: &RunRow) -> Result<()> {
        let mut run = r.run.clone();
        run.needs_review = run.waiting();
        self.conn.execute(
            "INSERT INTO job_runs (id, repo, job, outcome, started_ms, finished_ms, session, worktree, budget_min, data)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(id) DO UPDATE SET outcome = excluded.outcome,
                 finished_ms = excluded.finished_ms, session = excluded.session,
                 worktree = excluded.worktree, budget_min = excluded.budget_min,
                 data = excluded.data",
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
                serde_json::to_string(&run)?
            ],
        )?;
        Ok(())
    }

    pub(crate) fn job_run(&self, id: &str) -> Result<Option<RunRow>> {
        let mut stmt = self
            .conn
            .prepare("SELECT data, worktree, budget_min FROM job_runs WHERE id = ?1")?;
        let rows = stmt.query_map([id], row)?.collect::<rusqlite::Result<_>>()?;
        Ok(decode(rows).pop())
    }

    /// Runs whose id starts with `prefix` (at most a few).
    pub(crate) fn job_runs_by_prefix(&self, prefix: &str) -> Result<Vec<RunRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT data, worktree, budget_min FROM job_runs
             WHERE substr(id, 1, length(?1)) = ?1 ORDER BY started_ms DESC LIMIT 5",
        )?;
        let rows = stmt.query_map([prefix], row)?.collect::<rusqlite::Result<_>>()?;
        Ok(decode(rows))
    }

    /// Newest first; `repo` and `job` narrow it.
    pub(crate) fn job_runs(&self, repo: Option<&str>, job: Option<&str>) -> Result<Vec<RunRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT data, worktree, budget_min FROM job_runs
             WHERE (?1 IS NULL OR repo = ?1) AND (?2 IS NULL OR job = ?2)
             ORDER BY started_ms DESC, id DESC",
        )?;
        let rows = stmt
            .query_map(params![repo, job], row)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(decode(rows))
    }

    pub(crate) fn running_job_runs(&self) -> Result<Vec<RunRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT data, worktree, budget_min FROM job_runs WHERE outcome = 'running'",
        )?;
        let rows = stmt.query_map([], row)?.collect::<rusqlite::Result<_>>()?;
        Ok(decode(rows))
    }

    pub(crate) fn job_run_for_session(&self, session: &str) -> Result<Option<RunRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT data, worktree, budget_min FROM job_runs WHERE session = ?1
             ORDER BY started_ms DESC LIMIT 1",
        )?;
        let rows = stmt.query_map([session], row)?.collect::<rusqlite::Result<_>>()?;
        Ok(decode(rows).pop())
    }

    /// Runs that finished at or after `since_ms` (not skipped ones), and runs
    /// still going, newest first.
    pub(crate) fn job_runs_since(&self, since_ms: i64) -> Result<Vec<JobRun>> {
        let mut stmt = self.conn.prepare(
            "SELECT data, worktree, budget_min FROM job_runs
             WHERE outcome != 'skipped' AND (finished_ms >= ?1 OR outcome = 'running')
             ORDER BY started_ms DESC, id DESC",
        )?;
        let rows = stmt.query_map([since_ms], row)?.collect::<rusqlite::Result<_>>()?;
        Ok(decode(rows).into_iter().map(|r| r.run).collect())
    }

    /// Keep a job's newest `keep` runs, and every one that is running or waiting
    /// for review.
    pub(crate) fn prune_job_runs(&self, repo: &str, job: &str, keep: usize) -> Result<usize> {
        let old: Vec<RunRow> = self
            .job_runs(Some(repo), Some(job))?
            .into_iter()
            .skip(keep)
            .filter(|r| r.run.outcome != JobOutcome::Running && !r.run.waiting())
            .collect();
        for r in &old {
            self.conn
                .execute("DELETE FROM job_runs WHERE id = ?1", [&r.run.id])?;
        }
        Ok(old.len())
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
            },
            worktree: Some("/w".into()),
            budget_min: 60,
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
                .save_job_run(&run(&format!("n{i:02}"), "deps", 100 + i, JobOutcome::NoChange))
                .unwrap();
        }
        store.save_job_run(&run("waiting", "deps", 1, JobOutcome::Ready)).unwrap();
        let mut reviewed = run("reviewed", "deps", 2, JobOutcome::Ready);
        reviewed.run.review = Some(JobReview::Discarded);
        store.save_job_run(&reviewed).unwrap();
        store.save_job_run(&run("going", "deps", 3, JobOutcome::Running)).unwrap();
        store.save_job_run(&run("other", "qc", 4, JobOutcome::Failed)).unwrap();

        let w = store.job_run("waiting").unwrap().unwrap();
        assert!(w.run.needs_review);
        assert_eq!(w.worktree.as_deref(), Some("/w"));
        assert_eq!(store.running_job_runs().unwrap().len(), 1);
        assert_eq!(store.job_runs_by_prefix("n0").unwrap().len(), 5);

        let dropped = store.prune_job_runs("/r", "deps", 30).unwrap();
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

        // Since: finished at or after, plus running; never skipped ones.
        store.save_job_run(&run("skip", "qc", 500, JobOutcome::Skipped)).unwrap();
        let since: Vec<String> = store
            .job_runs_since(140)
            .unwrap()
            .into_iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(since, ["n34", "n33", "n32", "n31", "n30", "going"]);
    }
}
