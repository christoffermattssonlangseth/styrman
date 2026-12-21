//! Night runs in SQLite (schema v14): one row per night (its state machine, the
//! locked plan and task set, per-variant progress as JSON) and one row per task run
//! (so a run picks up where it was after a restart).

use super::*;
use styr_core::night::{NightKind, NightStage, NightState, NightVariant};

pub(crate) const NIGHT_STARTER_KEY: &str = "night_starter.";

pub(super) const SCHEMA_V14: &str = "
CREATE TABLE IF NOT EXISTS nights (
    id               TEXT PRIMARY KEY NOT NULL,
    name             TEXT NOT NULL,
    folder           TEXT NOT NULL,
    kind             TEXT NOT NULL,
    title            TEXT NOT NULL,
    state            TEXT NOT NULL,
    machine          TEXT NOT NULL,
    plan_yaml        TEXT NOT NULL,
    plan_sha256      TEXT NOT NULL,
    tasks_text       TEXT,
    tasks_sha256     TEXT,
    created_ms       INTEGER NOT NULL,
    locked_ms        INTEGER,
    start_at_ms      INTEGER,
    stop_at_ms       INTEGER,
    started_ms       INTEGER,
    finished_ms      INTEGER,
    variants         TEXT NOT NULL DEFAULT '[]',
    stages           TEXT NOT NULL DEFAULT '[]',
    holdout          TEXT NOT NULL DEFAULT '[]',
    flaky_tasks      INTEGER NOT NULL DEFAULT 0,
    report_md        TEXT,
    report_result_id TEXT,
    chart_result_id  TEXT,
    error            TEXT
);
CREATE INDEX IF NOT EXISTS nights_folder ON nights(folder, name);
CREATE TABLE IF NOT EXISTS night_runs (
    night_id TEXT NOT NULL REFERENCES nights(id) ON DELETE CASCADE,
    variant  TEXT NOT NULL,
    task     TEXT NOT NULL,
    repeat   INTEGER NOT NULL,
    seed     INTEGER NOT NULL,
    outcome  TEXT NOT NULL,
    metrics  TEXT NOT NULL DEFAULT '{}',
    seconds  REAL NOT NULL,
    at_ms    INTEGER NOT NULL,
    PRIMARY KEY (night_id, variant, task, repeat)
);
";

/// A variant as the daemon keeps it: the wire shape plus the ref it came from.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct StoredVariant {
    #[serde(flatten)]
    pub v: NightVariant,
    pub reference: String,
}

/// A night's Work list row (`work_nights`).
#[derive(Debug, Clone)]
pub(crate) struct NightBrief {
    pub id: String,
    pub title: String,
    pub state: NightState,
    pub folder: String,
    pub error: Option<String>,
    pub at_ms: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NightRow {
    pub id: String,
    pub name: String,
    pub folder: String,
    pub kind: NightKind,
    pub title: String,
    pub state: NightState,
    pub machine: String,
    pub plan_yaml: String,
    pub plan_sha256: String,
    pub tasks_text: Option<String>,
    pub tasks_sha256: Option<String>,
    pub created_ms: i64,
    pub locked_ms: Option<i64>,
    pub start_at_ms: Option<i64>,
    pub stop_at_ms: Option<i64>,
    pub started_ms: Option<i64>,
    pub finished_ms: Option<i64>,
    /// Baseline first.
    pub variants: Vec<StoredVariant>,
    pub stages: Vec<NightStage>,
    pub holdout: Vec<String>,
    pub flaky_tasks: u32,
    pub report_md: Option<String>,
    pub report_result_id: Option<String>,
    pub chart_result_id: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RunRow {
    pub variant: String,
    pub task: String,
    pub repeat: u32,
    pub seed: i64,
    /// `ok`, `failed`, `crashed`, `timeout`, `missing`.
    pub outcome: String,
    pub metrics: std::collections::BTreeMap<String, f64>,
    pub seconds: f64,
    pub at_ms: i64,
}

const COLS: &str = "id, name, folder, kind, title, state, machine, plan_yaml, plan_sha256, \
    tasks_text, tasks_sha256, created_ms, locked_ms, start_at_ms, stop_at_ms, started_ms, \
    finished_ms, variants, stages, holdout, flaky_tasks, report_md, report_result_id, \
    chart_result_id, error";

fn json<T: serde::de::DeserializeOwned + Default>(s: String) -> T {
    serde_json::from_str(&s).unwrap_or_default()
}

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<NightRow> {
    let kind: String = r.get(3)?;
    let state: String = r.get(5)?;
    Ok(NightRow {
        id: r.get(0)?,
        name: r.get(1)?,
        folder: r.get(2)?,
        kind: if kind == "explore" {
            NightKind::Explore
        } else {
            NightKind::Confirm
        },
        title: r.get(4)?,
        state: NightState::parse(&state).unwrap_or(NightState::Failed),
        machine: r.get(6)?,
        plan_yaml: r.get(7)?,
        plan_sha256: r.get(8)?,
        tasks_text: r.get(9)?,
        tasks_sha256: r.get(10)?,
        created_ms: r.get(11)?,
        locked_ms: r.get(12)?,
        start_at_ms: r.get(13)?,
        stop_at_ms: r.get(14)?,
        started_ms: r.get(15)?,
        finished_ms: r.get(16)?,
        variants: json(r.get(17)?),
        stages: json(r.get(18)?),
        holdout: json(r.get(19)?),
        flaky_tasks: r.get(20)?,
        report_md: r.get(21)?,
        report_result_id: r.get(22)?,
        chart_result_id: r.get(23)?,
        error: r.get(24)?,
    })
}

impl Store {
    pub(crate) fn save_night_start(&self, n: &NightRow, starter: Option<&SessionId>) -> Result<()> {
        let Some(starter) = starter else {
            return self.save_night(n);
        };
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2)",
            params![format!("{NIGHT_STARTER_KEY}{}", n.id), starter.as_str()],
        )?;
        self.save_night(n)?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn link_night_attempt(&mut self, night: &str, session: &SessionId) -> Result<bool> {
        let Some(starter) = self.meta(&format!("{NIGHT_STARTER_KEY}{night}"))? else {
            return Ok(false);
        };
        self.set_meta(
            &format!("{}{session}", crate::peers::HELPER_OF_KEY),
            &starter,
        )?;
        Ok(true)
    }

    /// Insert or update a night (the runner writes the whole row at each step). An
    /// upsert, not `INSERT OR REPLACE`: replacing deletes the row first, and the
    /// delete would cascade to its runs.
    pub(crate) fn save_night(&self, n: &NightRow) -> Result<()> {
        let updates = COLS
            .split(',')
            .map(str::trim)
            .filter(|c| *c != "id")
            .map(|c| format!("{c} = excluded.{c}"))
            .collect::<Vec<_>>()
            .join(", ");
        self.conn.execute(
            &format!(
                "INSERT INTO nights ({COLS}) VALUES \
                 (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, \
                  ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25) \
                 ON CONFLICT(id) DO UPDATE SET {updates}"
            ),
            rusqlite::params![
                n.id,
                n.name,
                n.folder,
                n.kind.as_str(),
                n.title,
                n.state.as_str(),
                n.machine,
                n.plan_yaml,
                n.plan_sha256,
                n.tasks_text,
                n.tasks_sha256,
                n.created_ms,
                n.locked_ms,
                n.start_at_ms,
                n.stop_at_ms,
                n.started_ms,
                n.finished_ms,
                serde_json::to_string(&n.variants)?,
                serde_json::to_string(&n.stages)?,
                serde_json::to_string(&n.holdout)?,
                n.flaky_tasks,
                n.report_md,
                n.report_result_id,
                n.chart_result_id,
                n.error,
            ],
        )?;
        Ok(())
    }

    pub(crate) fn night(&self, id: &str) -> Result<Option<NightRow>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {COLS} FROM nights WHERE id = ?1"),
                [id],
                row,
            )
            .optional()?)
    }

    /// Nights, newest first, in a folder (or below it) or everywhere.
    pub(crate) fn nights(&self, folder: Option<&str>) -> Result<Vec<NightRow>> {
        let mut st = self.conn.prepare(&format!(
            "SELECT {COLS} FROM nights \
             WHERE ?1 IS NULL OR folder = ?1 OR folder LIKE ?1 || '/%' \
             ORDER BY created_ms DESC, id DESC"
        ))?;
        let rows = st
            .query_map([folder], row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// For the Work list: nights under way, or finished since `since_ms`, newest
    /// first, at most `limit`; only the columns the row shows.
    pub(crate) fn work_nights(&self, since_ms: i64, limit: usize) -> Result<Vec<NightBrief>> {
        let mut st = self.conn.prepare(
            "SELECT id, title, state, folder, error, COALESCE(finished_ms, started_ms, locked_ms, 0)
             FROM nights
             WHERE state != 'planned'
               AND (state NOT IN ('reported', 'stopped', 'failed')
                    OR COALESCE(finished_ms, started_ms, locked_ms, 0) >= ?1)
             ORDER BY created_ms DESC, id DESC LIMIT ?2",
        )?;
        let rows = st
            .query_map(params![since_ms, limit as i64], |r| {
                let state: String = r.get(2)?;
                Ok(NightBrief {
                    id: r.get(0)?,
                    title: r.get(1)?,
                    state: NightState::parse(&state).unwrap_or(NightState::Failed),
                    folder: r.get(3)?,
                    error: r.get(4)?,
                    at_ms: r.get(5)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Nights a restarted daemon should pick up again: started (or scheduled) and
    /// not finished.
    pub(crate) fn unfinished_nights(&self) -> Result<Vec<NightRow>> {
        Ok(self
            .nights(None)?
            .into_iter()
            .filter(|n| !n.state.is_done() && n.start_at_ms.is_some())
            .collect())
    }

    pub(crate) fn add_night_run(&self, night: &str, r: &RunRow) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO night_runs \
             (night_id, variant, task, repeat, seed, outcome, metrics, seconds, at_ms) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            rusqlite::params![
                night,
                r.variant,
                r.task,
                r.repeat,
                r.seed,
                r.outcome,
                serde_json::to_string(&r.metrics)?,
                r.seconds,
                r.at_ms,
            ],
        )?;
        Ok(())
    }

    pub(crate) fn night_runs(&self, night: &str) -> Result<Vec<RunRow>> {
        let mut st = self.conn.prepare(
            "SELECT variant, task, repeat, seed, outcome, metrics, seconds, at_ms \
             FROM night_runs WHERE night_id = ?1 ORDER BY at_ms, rowid",
        )?;
        let rows = st
            .query_map([night], |r| {
                Ok(RunRow {
                    variant: r.get(0)?,
                    task: r.get(1)?,
                    repeat: r.get(2)?,
                    seed: r.get(3)?,
                    outcome: r.get(4)?,
                    metrics: json(r.get(5)?),
                    seconds: r.get(6)?,
                    at_ms: r.get(7)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn night(id: &str, folder: &str, state: NightState, start: Option<i64>) -> NightRow {
        NightRow {
            id: id.into(),
            name: "faster".into(),
            folder: folder.into(),
            kind: NightKind::Confirm,
            title: "Faster".into(),
            state,
            machine: "m".into(),
            plan_yaml: "kind: confirm".into(),
            plan_sha256: "9f".into(),
            tasks_text: Some("{\"id\":\"a\"}".into()),
            tasks_sha256: Some("aa".into()),
            created_ms: id.len() as i64,
            locked_ms: Some(1),
            start_at_ms: start,
            stop_at_ms: None,
            started_ms: None,
            finished_ms: None,
            variants: vec![StoredVariant {
                v: NightVariant {
                    name: "baseline".into(),
                    commit: Some("abc".into()),
                    state: "waiting".into(),
                    progress: 0.0,
                    tasks_done: 0,
                    tasks_total: 3,
                    verdict: None,
                    primary: None,
                    guardrails: vec![],
                    disqualified: None,
                },
                reference: "main".into(),
            }],
            stages: vec![],
            holdout: vec!["a".into()],
            flaky_tasks: 0,
            report_md: None,
            report_result_id: None,
            chart_result_id: None,
            error: None,
        }
    }

    #[test]
    fn nights_and_runs_persist() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("s.db");
        {
            let s = Store::open(&db).unwrap();
            let v: i64 = s
                .conn
                .query_row("PRAGMA user_version", [], |r| r.get(0))
                .unwrap();
            assert!(v >= 14);
            s.save_night(&night("n1", "/w/lab", NightState::Evaluating, Some(5)))
                .unwrap();
            s.save_night(&night("n22", "/w/other", NightState::Locked, None))
                .unwrap();
            s.save_night(&night("n333", "/w/lab/sub", NightState::Reported, Some(5)))
                .unwrap();
            s.add_night_run(
                "n1",
                &RunRow {
                    variant: "baseline".into(),
                    task: "a".into(),
                    repeat: 1,
                    seed: 1,
                    outcome: "ok".into(),
                    metrics: [("seconds".to_string(), 4.0)].into(),
                    seconds: 0.1,
                    at_ms: 9,
                },
            )
            .unwrap();
        }
        let s = Store::open(&db).unwrap();
        // Saving the night again keeps its runs.
        let n = s.night("n1").unwrap().unwrap();
        s.save_night(&n).unwrap();
        assert_eq!(s.night_runs("n1").unwrap().len(), 1);
        assert_eq!(n, night("n1", "/w/lab", NightState::Evaluating, Some(5)));
        let lab: Vec<String> = s
            .nights(Some("/w/lab"))
            .unwrap()
            .into_iter()
            .map(|n| n.id)
            .collect();
        assert_eq!(lab, ["n333", "n1"]);
        assert_eq!(s.nights(None).unwrap().len(), 3);
        let open: Vec<String> = s
            .unfinished_nights()
            .unwrap()
            .into_iter()
            .map(|n| n.id)
            .collect();
        assert_eq!(
            open,
            ["n1"],
            "locked-but-not-started and finished ones stay put"
        );
        let runs = s.night_runs("n1").unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].metrics["seconds"], 4.0);
        assert!(s.night("nope").unwrap().is_none());
    }
}
