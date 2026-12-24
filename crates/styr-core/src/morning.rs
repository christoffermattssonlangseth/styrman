//! The morning brief: one card on what the agents did since you last looked, what
//! waits for you and what broke (`styr brief`, the app's Morning brief screen, the
//! daily push at `styr config brief-time`).

use crate::ids::{AgentKind, SessionId};
use serde::{Deserialize, Serialize};

/// When nothing says otherwise, a brief covers this much time.
pub const DEFAULT_SPAN_MS: i64 = 16 * 3600 * 1000;

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct MorningBrief {
    pub since_ms: i64,
    pub until_ms: i64,
    /// Sessions that did work in the span, most recent first.
    #[serde(default)]
    pub worked: Vec<BriefWork>,
    /// What waits for an answer from you, oldest first.
    #[serde(default)]
    pub waiting: Vec<BriefWaiting>,
    /// What went wrong in the span (failed turns, sessions that died, agent
    /// checks that failed, daemon warnings), most recent first.
    #[serde(default)]
    pub broke: Vec<BriefBroke>,
    /// Recurring jobs' runs that finished in the span (not skipped ones), newest
    /// first. The `ready` and `failed` ones not reviewed yet wait for you.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub jobs: Vec<crate::jobs::JobRun>,
    /// Night runs that finished in the span, newest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nights: Vec<BriefNight>,
    /// Open human tasks other than legacy decks, in due order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tasks: Vec<crate::task::TaskSummary>,
    /// Direct, unread inbox mail. Only the owner receives these headers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mail: Vec<MailNeed>,
    /// Night shift goals that ran or are running, in list order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shift: Vec<BriefShift>,
}

pub use crate::mail::MailNeed;

/// A night shift goal: its first line, how it went and the Lead's report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BriefShift {
    pub id: String,
    pub goal: String,
    pub state: crate::nightshift::ShiftState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_ms: Option<i64>,
}

/// A night run that finished: its notebook or report in one line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BriefNight {
    pub id: String,
    pub name: String,
    pub title: String,
    pub kind: crate::night::NightKind,
    pub state: crate::night::NightState,
    /// "Night wide: 3 leads, 5 dead ends" (exploratory), or the verdict's line.
    pub headline: String,
    /// The notebook's (or report's) result package.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_id: Option<String>,
    pub finished_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BriefWork {
    pub session: SessionId,
    pub agent: AgentKind,
    /// The project folder's last component (`styrman`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub turns: u32,
    /// The last thing the agent said, one line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    /// Files it edited, relative to its folder where they're inside it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<String>,
    /// Still running (not ended).
    pub running: bool,
    pub last_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitingKind {
    Approval,
    Question,
    Deck,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BriefWaiting {
    pub kind: WaitingKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<SessionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deck: Option<String>,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub since_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrokeKind {
    FailedTurn,
    SessionDied,
    AgentCheck,
    Warning,
    /// The agent said it was done, but the project's checks fail (its latest run).
    ChecksFail,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BriefBroke {
    pub kind: BrokeKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<SessionId>,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// When it happened; 0 for a standing warning.
    pub at_ms: i64,
}

impl MorningBrief {
    pub fn is_empty(&self) -> bool {
        self.worked.is_empty()
            && self.waiting.is_empty()
            && self.broke.is_empty()
            && self.jobs.is_empty()
            && self.nights.is_empty()
            && self.tasks.is_empty()
            && self.mail.is_empty()
            && self.shift.is_empty()
    }

    /// "Night shift: 1 done, 1 failed", or None without goals.
    pub fn shift_line(&self) -> Option<String> {
        use crate::nightshift::ShiftState as S;
        let parts: Vec<String> = [S::Done, S::Failed, S::Stopped, S::Running]
            .into_iter()
            .filter_map(|state| {
                let n = self.shift.iter().filter(|g| g.state == state).count();
                (n > 0).then(|| format!("{n} {}", state.word()))
            })
            .collect();
        (!parts.is_empty()).then(|| format!("Night shift: {}", parts.join(", ")))
    }

    /// "3 jobs ran: 2 changes to review, 1 failed", or None without runs.
    pub fn jobs_line(&self) -> Option<String> {
        use crate::jobs::JobOutcome;
        if self.jobs.is_empty() {
            return None;
        }
        let n = self.jobs.len();
        let mut line = if n == 1 {
            "1 job ran".to_owned()
        } else {
            format!("{n} jobs ran")
        };
        let review = self
            .jobs
            .iter()
            .filter(|r| r.outcome == JobOutcome::Ready && r.waiting())
            .count();
        let failed = self
            .jobs
            .iter()
            .filter(|r| r.outcome == JobOutcome::Failed)
            .count();
        let running = self
            .jobs
            .iter()
            .filter(|r| r.outcome == JobOutcome::Running)
            .count();
        let mut parts = vec![];
        match review {
            0 => {}
            1 => parts.push("1 change to review".to_owned()),
            k => parts.push(format!("{k} changes to review")),
        }
        if failed > 0 {
            parts.push(format!("{failed} failed"));
        }
        if running > 0 {
            parts.push(format!("{running} running"));
        }
        if !parts.is_empty() {
            line.push_str(": ");
            line.push_str(&parts.join(", "));
        }
        Some(line)
    }

    /// "4 sessions worked, 2 waiting for you, 1 broke" (only the parts that aren't zero).
    pub fn headline(&self) -> String {
        let mut parts = vec![];
        match self.worked.len() {
            0 => {}
            1 => parts.push("1 session worked".to_owned()),
            n => parts.push(format!("{n} sessions worked")),
        }
        if !self.waiting.is_empty() || !self.tasks.is_empty() {
            parts.push(format!("{} waiting for you", self.waiting.len() + self.tasks.len()));
        }
        if !self.broke.is_empty() {
            parts.push(format!("{} broke", self.broke.len()));
        }
        if let Some(jobs) = self.jobs_line() {
            parts.push(jobs);
        }
        for n in &self.nights {
            parts.push(n.headline.clone());
        }
        parts.extend(self.shift_line());
        match self.mail.len() {
            0 => {}
            1 => parts.push("1 email needs you".to_owned()),
            n => parts.push(format!("{n} emails need you")),
        }
        if parts.is_empty() {
            "All quiet".to_owned()
        } else {
            parts.join(", ")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn work() -> BriefWork {
        BriefWork {
            session: SessionId::from("s"),
            agent: AgentKind::Claude,
            folder: None,
            title: None,
            turns: 1,
            outcome: None,
            files: vec![],
            running: false,
            last_ms: 0,
        }
    }

    #[test]
    fn headline_counts_only_what_is_there() {
        let mut b = MorningBrief::default();
        assert_eq!(b.headline(), "All quiet");
        assert!(b.is_empty());
        b.worked = vec![work(), work(), work(), work()];
        assert_eq!(b.headline(), "4 sessions worked");
        b.broke.push(BriefBroke {
            kind: BrokeKind::Warning,
            session: None,
            title: "x".into(),
            detail: None,
            at_ms: 0,
        });
        assert_eq!(b.headline(), "4 sessions worked, 1 broke");
        b.worked.truncate(1);
        b.waiting.push(BriefWaiting {
            kind: WaitingKind::Deck,
            session: None,
            deck: Some("d".into()),
            title: "x".into(),
            detail: None,
            since_ms: 0,
        });
        assert_eq!(b.headline(), "1 session worked, 1 waiting for you, 1 broke");
    }

    #[test]
    fn jobs_add_a_line_to_the_headline() {
        use crate::jobs::{JobOutcome, JobReview, JobRun, RunTrigger};
        let run = |outcome, review| JobRun {
            id: "r".into(),
            repo: "/r".into(),
            repo_name: "r".into(),
            job: "deps".into(),
            agent: AgentKind::Claude,
            trigger: RunTrigger::Schedule,
            outcome,
            review,
            needs_review: false,
            reason: None,
            started_ms: 0,
            finished_ms: Some(1),
            session: None,
            branch: Some("b".into()),
            base: None,
            base_commit: None,
            commits: 1,
            files_changed: 1,
            insertions: 1,
            deletions: 0,
            summary: None,
            checks: None,
            new_files: vec![],
            waiting: None,
        };
        let mut b = MorningBrief::default();
        assert_eq!(b.jobs_line(), None);
        b.jobs = vec![
            run(JobOutcome::Ready, None),
            run(JobOutcome::Ready, None),
            run(JobOutcome::Failed, None),
            run(JobOutcome::Ready, Some(JobReview::Merged)),
        ];
        assert_eq!(b.headline(), "4 jobs ran: 2 changes to review, 1 failed");
        assert!(!b.is_empty());
        b.jobs = vec![run(JobOutcome::NoChange, None)];
        assert_eq!(b.headline(), "1 job ran");
        let s = serde_json::to_string(&MorningBrief::default()).unwrap();
        assert!(!s.contains("jobs"), "{s}");
    }

    #[test]
    fn round_trips_as_json() {
        let mut b = MorningBrief {
            since_ms: 1,
            until_ms: 2,
            ..Default::default()
        };
        b.worked.push(work());
        let s = serde_json::to_string(&b).unwrap();
        assert!(s.contains("\"agent\":\"claude\""), "{s}");
        assert_eq!(serde_json::from_str::<MorningBrief>(&s).unwrap(), b);
    }
}
