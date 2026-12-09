//! "Done, checked": after an agent's turn changes a repository, styrd runs the
//! project's own checks (its tests, its build) and puts the result under the reply.
//! These are the wire types shared by `styrd`, `styr checks` and the phone.

use crate::event::TimestampMs;
use crate::ids::SessionId;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// The per-repository checks file, relative to the repository's root.
pub const CONFIG_PATH: &str = ".styrman/checks.toml";

/// Where a run stands. `Running` first; then one of the others, once.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChecksState {
    Running,
    Passed,
    Failed,
    /// Ran past its time limit; stopped.
    TimedOut,
    /// Couldn't run at all (no shell, the folder vanished).
    Error,
}

impl ChecksState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::TimedOut => "timed_out",
            Self::Error => "error",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "running" => Self::Running,
            "passed" => Self::Passed,
            "failed" => Self::Failed,
            "timed_out" => Self::TimedOut,
            _ => Self::Error,
        }
    }

    /// Not passed and not still running.
    pub fn is_bad(self) -> bool {
        matches!(self, Self::Failed | Self::TimedOut | Self::Error)
    }
}

/// One command to run, named for the phone ("tests", "build").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckCommand {
    pub name: String,
    pub run: String,
}

/// Where the commands came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanSource {
    /// `.styrman/checks.toml`.
    Config,
    /// Guessed from the project's files (Cargo.toml, package.json, …).
    Inferred,
}

/// A run, as the timeline row and the Inbox show it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChecksBrief {
    pub run: String,
    pub state: ChecksState,
    /// "214 tests pass", "3 failing", "tests failed" …
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub passed: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed: Option<u32>,
    pub started_ms: TimestampMs,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// The commands were guessed, not configured.
    #[serde(default)]
    pub inferred: bool,
}

/// A run with its output (the sheet behind the row).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChecksRun {
    #[serde(flatten)]
    pub brief: ChecksBrief,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<SessionId>,
    pub root: PathBuf,
    pub commands: Vec<CheckCommand>,
    /// The last lines of what the commands printed (stdout and stderr together).
    pub output: String,
    /// Earlier lines were dropped.
    #[serde(default)]
    pub truncated: bool,
}

/// What `styr checks` shows for a folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChecksReport {
    /// The repository's root (`None`: the folder isn't in a git repository).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<PathBuf>,
    pub commands: Vec<CheckCommand>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<PlanSource>,
    pub timeout_secs: u64,
    /// Checks run after turns here (not turned off, something to run).
    pub enabled: bool,
    /// Why they don't run, or a problem with the checks file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// A failure goes back to the agent as a message (`styr checks send-back on`).
    #[serde(default)]
    pub send_back: bool,
    /// A run is going on in this repository now.
    #[serde(default)]
    pub running: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last: Option<ChecksRun>,
}

/// `styr checks [run|on|off]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChecksAction {
    Show,
    Run,
    On,
    Off,
    /// Send failures back to the agent as a message (everywhere; off by default).
    SendBackOn,
    SendBackOff,
}
