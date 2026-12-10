//! Recurring jobs (docs/jobs.md): standing orders for an agent, run by styrd on a
//! schedule or when files land in a folder, each in a worktree of its own and
//! ending as a change to approve or discard. These are the wire shapes shared by
//! styrd, `styr jobs` and the apps.

use crate::checks::ChecksState;
use crate::ids::{AgentKind, SessionId};
use serde::{Deserialize, Serialize};

/// Where the jobs file lives, relative to the repository's top folder.
pub const CONFIG_PATH: &str = ".styrman/jobs.toml";
/// Runs kept per job.
pub const HISTORY: usize = 30;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriggerKind {
    Schedule,
    Watch,
}

/// A job as its file says, plus styrd's state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobInfo {
    pub repo: String,
    pub repo_name: String,
    pub name: String,
    pub agent: AgentKind,
    pub prompt: String,
    pub trigger: TriggerKind,
    #[serde(default)]
    pub schedule: Option<String>,
    #[serde(default)]
    pub watch: Option<String>,
    #[serde(default)]
    pub min_gap_minutes: Option<u32>,
    #[serde(default)]
    pub base: Option<String>,
    pub budget_minutes: u32,
    pub enabled: bool,
    #[serde(default)]
    pub paused: bool,
    #[serde(default)]
    pub next_run_ms: Option<i64>,
    #[serde(default)]
    pub last_outcome: Option<JobOutcome>,
    #[serde(default)]
    pub last_run_ms: Option<i64>,
    /// Its repository's jobs file is new or changed and nothing in it runs
    /// until someone accepts it (see `JobsFilePending`).
    #[serde(default)]
    pub waiting_acceptance: bool,
    /// The task size the file gives (`size = "small"`): picks the agent's model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<crate::size::SizeAsk>,
}

/// A jobs file nobody has accepted yet (new, or changed since it was accepted,
/// e.g. by a `git pull`): nothing in it runs until it's accepted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobsFilePending {
    pub repo: String,
    pub repo_name: String,
    /// The file's SHA-256: accepting names it, so a file that changed again
    /// since it was shown isn't accepted by mistake.
    pub sha256: String,
    /// No version of the file was ever accepted.
    pub first: bool,
    /// What changed since the accepted version (every job, when `first`).
    #[serde(default)]
    pub changes: Vec<JobFileChange>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobChangeKind {
    Added,
    Removed,
    Changed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobFileChange {
    pub job: String,
    pub kind: JobChangeKind,
    /// One line per setting that differs, in words: "agent: claude → codex",
    /// "schedule: daily 03:00", "budget: 60 → 120 min".
    #[serde(default)]
    pub details: Vec<String>,
    /// The prompt's lines, each starting with "  " (same), "- " (gone) or "+ " (new);
    /// None when the prompt didn't change.
    #[serde(default)]
    pub prompt_diff: Option<String>,
}

/// Why a run started.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunTrigger {
    Schedule,
    /// A scheduled time missed while the Mac slept, run on wake.
    Wake,
    Watch,
    Manual,
}

impl RunTrigger {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Schedule => "schedule",
            Self::Wake => "wake",
            Self::Watch => "watch",
            Self::Manual => "manual",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "schedule" => Self::Schedule,
            "wake" => Self::Wake,
            "watch" => Self::Watch,
            "manual" => Self::Manual,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobOutcome {
    Running,
    Queued,
    /// Commits ahead of base, checks pass: waiting for you.
    Ready,
    /// The agent failed, ran past its budget, or the checks failed. Reviewable
    /// when it left commits.
    Failed,
    /// Nothing to review: cleaned up.
    NoChange,
    /// Didn't start (see `reason`).
    Skipped,
}

impl JobOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Queued => "queued",
            Self::Ready => "ready",
            Self::Failed => "failed",
            Self::NoChange => "no_change",
            Self::Skipped => "skipped",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "running" => Self::Running,
            "queued" => Self::Queued,
            "ready" => Self::Ready,
            "failed" => Self::Failed,
            "no_change" => Self::NoChange,
            "skipped" => Self::Skipped,
            _ => return None,
        })
    }
}

/// What the user decided about a `ready` or `failed` run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobReview {
    /// The base branch was fast-forwarded to it.
    Merged,
    /// Kept as a branch, ready to merge.
    Approved,
    Discarded,
}

impl JobReview {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Merged => "merged",
            Self::Approved => "approved",
            Self::Discarded => "discarded",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "merged" => Self::Merged,
            "approved" => Self::Approved,
            "discarded" => Self::Discarded,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobChecks {
    pub state: ChecksState,
    pub summary: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobRun {
    pub id: String,
    pub repo: String,
    pub repo_name: String,
    pub job: String,
    pub agent: AgentKind,
    pub trigger: RunTrigger,
    pub outcome: JobOutcome,
    #[serde(default)]
    pub review: Option<JobReview>,
    /// `outcome` is ready or failed, it has a branch, and nobody reviewed it yet.
    #[serde(default)]
    pub needs_review: bool,
    #[serde(default)]
    pub reason: Option<String>,
    pub started_ms: i64,
    #[serde(default)]
    pub finished_ms: Option<i64>,
    #[serde(default)]
    pub session: Option<SessionId>,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub base: Option<String>,
    #[serde(default)]
    pub base_commit: Option<String>,
    #[serde(default)]
    pub commits: u32,
    #[serde(default)]
    pub files_changed: u32,
    #[serde(default)]
    pub insertions: u32,
    #[serde(default)]
    pub deletions: u32,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub checks: Option<JobChecks>,
    #[serde(default)]
    pub new_files: Vec<String>,
    /// While it runs: what its agent waits for in its terminal, in words
    /// ("Claude asks to trust the folder"). Absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting: Option<String>,
}

impl JobRun {
    /// Whether it waits for the user (an Inbox item).
    pub fn waiting(&self) -> bool {
        matches!(self.outcome, JobOutcome::Ready | JobOutcome::Failed)
            && self.review.is_none()
            && self.branch.is_some()
    }
}

/// A jobs file that doesn't parse: its jobs don't run until it's fixed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobsFileError {
    pub repo: String,
    pub message: String,
}

/// One job of `styr jobs check`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobCheck {
    pub name: String,
    /// "daily 03:00", "watch data/incoming (at most every 30 min)".
    pub trigger: String,
    pub agent: AgentKind,
    pub enabled: bool,
    /// The next times it fires (schedules only).
    #[serde(default)]
    pub next: Vec<i64>,
}

/// Requests under `ipc::Request::Jobs` (`styr jobs …`). `repo` is a folder inside
/// the repository.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "jobs_op", rename_all = "snake_case")]
pub enum JobsRequest {
    List {
        repo: String,
    },
    Check {
        repo: String,
    },
    Run {
        repo: String,
        name: String,
    },
    Pause {
        repo: String,
        name: String,
        paused: bool,
    },
    History {
        repo: String,
        #[serde(default)]
        name: Option<String>,
    },
    Show {
        run: String,
    },
    Approve {
        run: String,
    },
    Discard {
        run: String,
    },
    /// Accept the repository's jobs file as it is now (`sha256`: only if it's
    /// still the file that was shown).
    Accept {
        repo: String,
        #[serde(default)]
        sha256: Option<String>,
    },
    /// Measure a run's branch again and rerun the checks (after it moved).
    Recheck {
        run: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "jobs_result", rename_all = "snake_case")]
pub enum JobsResponse {
    List {
        jobs: Vec<JobInfo>,
        runs: Vec<JobRun>,
        #[serde(default)]
        errors: Vec<JobsFileError>,
        #[serde(default)]
        pending: Vec<JobsFilePending>,
    },
    Check {
        jobs: Vec<JobCheck>,
    },
    Run {
        run: Box<JobRun>,
    },
    Show {
        run: Box<JobRun>,
        /// `git diff --stat` of the branch against its base, if it still exists.
        #[serde(default)]
        stat: Option<String>,
    },
    /// A jobs file accepted, in words.
    Accepted {
        message: String,
    },
    Reviewed {
        run: Box<JobRun>,
        message: String,
    },
}

/// The example `styr jobs new` writes.
pub const TEMPLATE: &str = r#"# Recurring jobs for this repository (docs/jobs.md in Styrman).
# Each run works in a git worktree of its own and ends as a change you approve
# onto a branch or discard. Nothing is ever pushed or merged by itself.
#
# Keys of a [[job]]:
#   name      letters, digits, - and _ (unique)
#   agent     claude | codex | agy
#   prompt    the instructions ("""…""" for several lines)
#   schedule  "daily 03:00", "weekdays 07:30", "weekends 10:00", "mon,thu 09:00",
#             "hourly", "every 6h" (local time)
#   watch     a folder in the repo: runs when new files there settle
#   min_gap   watch jobs: at most one run per this long (default "30m")
#   base      the branch to start from and approve onto (default: the current one)
#   budget    most minutes the agent may work (default 60)
#   enabled   false keeps it here without running it

[[job]]
name = "deps"
agent = "claude"
schedule = "daily 03:00"
budget = 45
prompt = """
Update the dependencies to their latest compatible versions, run the tests,
and fix what broke. Keep each upgrade a separate commit.
"""
enabled = false

# [[job]]
# name = "qc"
# agent = "codex"
# watch = "data/incoming"
# min_gap = "30m"
# prompt = "Run QC on the new files and write a short report to reports/."
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_round_trips_and_says_when_it_waits() {
        let mut run = JobRun {
            id: "r".into(),
            repo: "/r".into(),
            repo_name: "r".into(),
            job: "deps".into(),
            agent: AgentKind::Claude,
            trigger: RunTrigger::Wake,
            outcome: JobOutcome::Ready,
            review: None,
            needs_review: true,
            reason: None,
            started_ms: 1,
            finished_ms: Some(2),
            session: None,
            branch: Some("styrman/job-deps-20261209-0300".into()),
            base: Some("main".into()),
            base_commit: None,
            commits: 1,
            files_changed: 1,
            insertions: 1,
            deletions: 0,
            summary: None,
            checks: Some(JobChecks {
                state: ChecksState::TimedOut,
                summary: "x".into(),
            }),
            new_files: vec![],
            waiting: None,
        };
        let s = serde_json::to_string(&run).unwrap();
        assert!(s.contains("\"outcome\":\"ready\""), "{s}");
        assert!(s.contains("\"trigger\":\"wake\""), "{s}");
        assert!(s.contains("\"state\":\"timed_out\""), "{s}");
        assert_eq!(serde_json::from_str::<JobRun>(&s).unwrap(), run);
        assert!(run.waiting());
        run.review = Some(JobReview::Approved);
        assert!(!run.waiting());
        for o in ["running", "ready", "failed", "no_change", "skipped"] {
            assert_eq!(JobOutcome::parse(o).unwrap().as_str(), o);
        }
    }
}
