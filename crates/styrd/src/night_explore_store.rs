//! Explore nights in SQLite: per night, its attempts (JSON, each with what the
//! morning notebook needs) and the notebook once written; and a log of every
//! permission request the night answered unattended. New tables, created if
//! missing (no schema number to compete for).

use super::*;
use std::collections::BTreeMap;
use styr_core::ids::AgentKind;
use styr_core::morning::BriefNight;
use styr_core::night::{NightAttempt, NightKind, NightNotebook};

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS night_explore (
    night_id  TEXT PRIMARY KEY NOT NULL REFERENCES nights(id) ON DELETE CASCADE,
    attempts  TEXT NOT NULL DEFAULT '[]',
    notebook  TEXT,
    base_eval TEXT NOT NULL DEFAULT '{}'
);
CREATE TABLE IF NOT EXISTS night_unattended (
    night_id TEXT NOT NULL REFERENCES nights(id) ON DELETE CASCADE,
    at_ms    INTEGER NOT NULL,
    attempt  INTEGER,
    agent    TEXT,
    action   TEXT NOT NULL,
    allowed  INTEGER NOT NULL,
    why      TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS night_unattended_night ON night_unattended(night_id, at_ms);
";

/// An attempt as the daemon keeps it: the wire shape plus what it worked from
/// and what the notebook is built from.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct AttemptRecord {
    #[serde(flatten)]
    pub a: NightAttempt,
    /// The full text the agent was given (the direction, or the idea).
    pub direction: String,
    /// This agent's attempt `nth` of `of` at the same direction.
    #[serde(default)]
    pub nth: u32,
    #[serde(default)]
    pub of: u32,
    #[serde(default)]
    pub worktree: Option<String>,
    pub base: String,
    pub base_commit: String,
    /// The agent's attempt log (`.styrman/attempt.md`), read when it ended.
    #[serde(default)]
    pub log: Option<String>,
    #[serde(default)]
    pub commits: u32,
    #[serde(default)]
    pub checks_state: Option<String>,
    #[serde(default)]
    pub checks: Option<String>,
    /// The plan's `eval` numbers in its worktree.
    #[serde(default)]
    pub eval: BTreeMap<String, f64>,
    #[serde(default)]
    pub eval_error: Option<String>,
    #[serde(default)]
    pub result_ids: Vec<String>,
    /// Its last answer, one paragraph.
    #[serde(default)]
    pub summary: Option<String>,
    /// `applied`, `kept`, `discarded` once someone acted on its branch.
    #[serde(default)]
    pub review: Option<String>,
    /// Agent-milliseconds it used.
    #[serde(default)]
    pub used_ms: i64,
    /// The evaluation files it changed (its eval ran with the base's copies).
    #[serde(default)]
    pub eval_changed: Option<String>,
    /// The agent switched its worktree off its branch: kept for a look, never
    /// cleaned up on its own.
    #[serde(default)]
    pub left_branch: bool,
    #[serde(default)]
    pub(crate) ladder_retry: Option<crate::daemon::ladder::Retry>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ExploreRow {
    pub night_id: String,
    pub attempts: Vec<AttemptRecord>,
    pub notebook: Option<NightNotebook>,
    /// The plan's `eval` numbers on the base.
    pub base_eval: BTreeMap<String, f64>,
}

/// One permission request a night answered.
#[derive(Debug, Clone, PartialEq)]
pub struct UnattendedRow {
    pub at_ms: i64,
    pub attempt: Option<u32>,
    pub agent: Option<AgentKind>,
    pub action: String,
    pub allowed: bool,
    pub why: String,
}

fn json<T: serde::de::DeserializeOwned + Default>(s: Option<String>) -> T {
    s.and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// The `**headline.**` line a report or notebook starts with.
pub(crate) fn report_headline(md: &str) -> Option<String> {
    md.lines()
        .map(str::trim)
        .find(|l| l.starts_with("**") && l.ends_with("**") && l.len() > 4)
        .map(|l| l.trim_matches('*').trim_end_matches('.').to_owned())
}

impl Store {
    pub(crate) fn explore(&self, night: &str) -> Result<Option<ExploreRow>> {
        Ok(self
            .conn
            .query_row(
                "SELECT attempts, notebook, base_eval FROM night_explore WHERE night_id = ?1",
                [night],
                |r| {
                    Ok(ExploreRow {
                        night_id: night.to_owned(),
                        attempts: json(r.get(0)?),
                        notebook: r
                            .get::<_, Option<String>>(1)?
                            .and_then(|s| serde_json::from_str(&s).ok()),
                        base_eval: json(r.get(2)?),
                    })
                },
            )
            .optional()?)
    }

    pub(crate) fn save_explore(&self, e: &ExploreRow) -> Result<()> {
        self.conn.execute(
            "INSERT INTO night_explore (night_id, attempts, notebook, base_eval)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(night_id) DO UPDATE SET attempts = excluded.attempts,
                notebook = excluded.notebook, base_eval = excluded.base_eval",
            params![
                e.night_id,
                serde_json::to_string(&e.attempts)?,
                e.notebook.as_ref().map(serde_json::to_string).transpose()?,
                serde_json::to_string(&e.base_eval)?,
            ],
        )?;
        Ok(())
    }

    /// Every explore night's attempts (for the ideas they tried).
    pub(crate) fn all_explore_attempts(&self) -> Result<Vec<(String, AttemptRecord)>> {
        let mut st = self
            .conn
            .prepare("SELECT night_id, attempts FROM night_explore")?;
        let rows = st
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows
            .into_iter()
            .flat_map(|(id, a)| {
                serde_json::from_str::<Vec<AttemptRecord>>(&a)
                    .unwrap_or_default()
                    .into_iter()
                    .map(move |a| (id.clone(), a))
            })
            .collect())
    }

    pub(crate) fn add_unattended(&self, night: &str, u: &UnattendedRow) -> Result<()> {
        self.conn.execute(
            "INSERT INTO night_unattended (night_id, at_ms, attempt, agent, action, allowed, why)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                night,
                u.at_ms,
                u.attempt,
                u.agent.map(|a| a.as_str()),
                u.action,
                u.allowed,
                u.why
            ],
        )?;
        Ok(())
    }

    pub(crate) fn unattended(&self, night: &str) -> Result<Vec<UnattendedRow>> {
        let mut st = self.conn.prepare(
            "SELECT at_ms, attempt, agent, action, allowed, why FROM night_unattended
             WHERE night_id = ?1 ORDER BY at_ms, rowid",
        )?;
        let rows = st
            .query_map([night], |r| {
                Ok(UnattendedRow {
                    at_ms: r.get(0)?,
                    attempt: r.get(1)?,
                    agent: r.get::<_, Option<String>>(2)?.and_then(|a| a.parse().ok()),
                    action: r.get(3)?,
                    allowed: r.get(4)?,
                    why: r.get(5)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Nights that finished since `since_ms`, newest first, for the morning brief.
    pub(crate) fn brief_nights(&self, since_ms: i64) -> Result<Vec<BriefNight>> {
        Ok(self
            .nights(None)?
            .into_iter()
            .filter(|n| n.state.is_done() && n.finished_ms.is_some_and(|f| f >= since_ms))
            .map(|n| {
                let headline = n
                    .report_md
                    .as_deref()
                    .and_then(report_headline)
                    .unwrap_or_else(|| match &n.error {
                        Some(e) => format!("Night {} {}: {e}", n.name, n.state.as_str()),
                        None => format!("Night {} {}", n.name, n.state.as_str()),
                    });
                let headline = if n.kind == NightKind::Explore || headline.starts_with("Night ") {
                    headline
                } else {
                    format!("Night {}: {headline}", n.name)
                };
                BriefNight {
                    id: n.id.clone(),
                    name: n.name.clone(),
                    title: n.title.clone(),
                    kind: n.kind,
                    state: n.state,
                    headline,
                    result_id: n.report_result_id.clone(),
                    finished_ms: n.finished_ms.unwrap_or_default(),
                }
            })
            .collect::<Vec<_>>())
        .map(|mut v| {
            v.sort_by_key(|b| std::cmp::Reverse(b.finished_ms));
            v
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::night_store::NightRow;
    use styr_core::night::NightState;

    fn attempt(i: u32) -> AttemptRecord {
        AttemptRecord {
            a: NightAttempt {
                index: i,
                agent: AgentKind::Codex,
                title: "Cache tool schemas".into(),
                idea_id: Some("idea-1".into()),
                idea_number: Some(3),
                session: None,
                branch: None,
                state: "waiting".into(),
                started_ms: None,
                finished_ms: None,
                minutes: 60,
                progress: 0.0,
                note: None,
                outcome: None,
            },
            direction: "Cache the tool schemas.".into(),
            nth: 1,
            of: 1,
            worktree: None,
            base: "main".into(),
            base_commit: "abc".into(),
            log: None,
            commits: 0,
            checks_state: None,
            checks: None,
            eval: BTreeMap::from([("score".into(), 0.5)]),
            eval_error: None,
            result_ids: vec![],
            summary: None,
            review: None,
            used_ms: 0,
            eval_changed: None,
            left_branch: false,
            ladder_retry: None,
        }
    }

    fn night(id: &str, finished: Option<i64>, report: Option<&str>) -> NightRow {
        NightRow {
            id: id.into(),
            name: "wide".into(),
            folder: "/w".into(),
            kind: NightKind::Explore,
            title: "Wide".into(),
            state: if finished.is_some() {
                NightState::Reported
            } else {
                NightState::Building
            },
            machine: "m".into(),
            plan_yaml: "kind: explore".into(),
            plan_sha256: "9f".into(),
            tasks_text: None,
            tasks_sha256: None,
            created_ms: 1,
            locked_ms: Some(1),
            start_at_ms: Some(1),
            stop_at_ms: None,
            started_ms: Some(1),
            finished_ms: finished,
            variants: vec![],
            stages: vec![],
            holdout: vec![],
            flaky_tasks: 0,
            report_md: report.map(Into::into),
            report_result_id: report.map(|_| "r1".into()),
            chart_result_id: None,
            error: None,
        }
    }

    #[test]
    fn attempts_unattended_answers_and_brief_lines_persist() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("s.db");
        {
            let s = Store::open(&db).unwrap();
            s.save_night(&night("n1", None, None)).unwrap();
            assert!(s.explore("n1").unwrap().is_none());
            let mut e = ExploreRow {
                night_id: "n1".into(),
                attempts: vec![attempt(0), attempt(1)],
                notebook: None,
                base_eval: BTreeMap::from([("score".into(), 0.4)]),
            };
            s.save_explore(&e).unwrap();
            e.attempts[1].a.state = "running".into();
            e.notebook = Some(NightNotebook {
                headline: "Night wide: 1 lead, 1 dead end".into(),
                ..Default::default()
            });
            s.save_explore(&e).unwrap();
            s.add_unattended(
                "n1",
                &UnattendedRow {
                    at_ms: 5,
                    attempt: Some(1),
                    agent: Some(AgentKind::Codex),
                    action: "git push".into(),
                    allowed: false,
                    why: "not in the night's allow list".into(),
                },
            )
            .unwrap();
            s.save_night(&night(
                "n2",
                Some(50),
                Some("# Wide\n\n**Night wide: 2 leads, 1 dead end.**\n"),
            ))
            .unwrap();
        }
        let s = Store::open(&db).unwrap();
        let e = s.explore("n1").unwrap().unwrap();
        assert_eq!(e.attempts.len(), 2);
        assert_eq!(e.attempts[1].a.state, "running");
        assert_eq!(e.base_eval["score"], 0.4);
        assert_eq!(
            e.notebook.unwrap().headline,
            "Night wide: 1 lead, 1 dead end"
        );
        let u = s.unattended("n1").unwrap();
        assert_eq!(u.len(), 1);
        assert_eq!(u[0].agent, Some(AgentKind::Codex));
        assert!(!u[0].allowed);
        assert_eq!(s.all_explore_attempts().unwrap().len(), 2);
        let b = s.brief_nights(10).unwrap();
        assert_eq!(b.len(), 1);
        assert_eq!(b[0].headline, "Night wide: 2 leads, 1 dead end");
        assert_eq!(b[0].result_id.as_deref(), Some("r1"));
        assert!(s.brief_nights(60).unwrap().is_empty());
    }
}
