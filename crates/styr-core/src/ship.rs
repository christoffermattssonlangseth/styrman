//! "Ship it": landing the work items that are ready, by the steps a repository
//! describes in `.styrman/ship.toml` (docs/guide.md, "Ship it").

use crate::event::TimestampMs;
use serde::{Deserialize, Serialize};

pub const CONFIG_PATH: &str = ".styrman/ship.toml";

/// In the order they run. `Undo` runs only when the install or the health check fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShipStepKind {
    Merge,
    Checks,
    Backup,
    Install,
    Health,
    Undo,
}

impl ShipStepKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Merge => "merge",
            Self::Checks => "checks",
            Self::Backup => "backup",
            Self::Install => "install",
            Self::Health => "health",
            Self::Undo => "undo",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShipStepState {
    #[default]
    Waiting,
    Running,
    Passed,
    Failed,
    /// Nothing to do, or an earlier step ended the run.
    Skipped,
}

/// One step of a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShipStep {
    pub kind: ShipStepKind,
    #[serde(default)]
    pub state: ShipStepState,
    /// One line: "214 tests pass", "exited with 1".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// The end of what it printed, only if it failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_ms: Option<TimestampMs>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_ms: Option<TimestampMs>,
}

impl ShipStep {
    pub fn new(kind: ShipStepKind) -> Self {
        Self {
            kind,
            state: ShipStepState::Waiting,
            summary: None,
            output: None,
            started_ms: None,
            finished_ms: None,
        }
    }
}

/// What a step does, as the recipe says it, to read before accepting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShipRecipeStep {
    pub kind: ShipStepKind,
    /// The commands, or a sentence for the steps Styrman does itself.
    #[serde(default)]
    pub commands: Vec<String>,
}

/// A ready work item on the card, at exactly this commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShipItem {
    pub id: String,
    pub title: String,
    /// The full commit id.
    pub commit: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checks: Option<crate::checks::ChecksBrief>,
    /// "3 files changed, 40 insertions(+)", against the branch it lands on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changes: Option<String>,
}

/// A ready work item that can't be shipped, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShipLeftOut {
    pub title: String,
    pub reason: String,
}

/// An item and the commit the owner saw on the card.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShipPick {
    pub id: String,
    pub commit: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShipOutcome {
    /// Waiting in the workload queue.
    Queued,
    Running,
    Installed,
    /// Ended before anything was installed.
    Failed,
    /// The install or its health check failed, and the undo steps passed.
    Undone,
    /// The undo failed too: someone has to look at the Mac.
    UndoFailed,
    /// Taken out of the queue before it began.
    Canceled,
}

impl ShipOutcome {
    pub fn is_done(self) -> bool {
        !matches!(self, Self::Queued | Self::Running)
    }
}

/// One tap on "Ship".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShipRun {
    pub id: String,
    pub outcome: ShipOutcome,
    pub started_ms: TimestampMs,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_ms: Option<TimestampMs>,
    /// What it ships, by title.
    #[serde(default)]
    pub titles: Vec<String>,
    #[serde(default)]
    pub steps: Vec<ShipStep>,
    /// How it ended, in a sentence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// The worktree of a ship whose undo failed, kept with its branch until the
    /// owner says that things are right again (`ClientMsg::ClearShip`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept: Option<String>,
}

/// One repository's card.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShipRepo {
    pub repo: String,
    pub repo_name: String,
    /// The branch the work lands on, and its commit now.
    #[serde(default)]
    pub base: String,
    #[serde(default)]
    pub base_commit: String,
    /// The recipe file as it is now.
    #[serde(default)]
    pub sha256: String,
    #[serde(default)]
    pub recipe: Vec<ShipRecipeStep>,
    /// The file is new or changed: nothing ships until the owner accepts it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub needs_accept: bool,
    /// Why nothing can ship right now (a mistake in the recipe, a dirty checkout).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<ShipItem>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub left_out: Vec<ShipLeftOut>,
    /// The run under way, or the last one while it's fresh.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<ShipRun>,
}
