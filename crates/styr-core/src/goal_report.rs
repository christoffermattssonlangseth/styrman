//! The one-screen report a Lead files when a goal ends (`styr goal report`): the
//! agent writes the prose and the one decision, styrd fills in checks and cost.

use crate::checks::ChecksBrief;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const MAX_BULLETS: usize = 3;
pub const MAX_CHOICES: usize = 3;
pub const MAX_LINE_CHARS: usize = 200;
pub const MAX_CHOICE_CHARS: usize = 60;

/// What `styr goal report` sends to styrd.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalReportDraft {
    pub outcome: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bullets: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<PathBuf>,
}

/// A picture of the report, kept like a shown file
/// (`GET /v1/file/{session}/{file}`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportImage {
    pub file: String,
    pub name: String,
    pub mime: String,
    pub bytes: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalReport {
    /// Names this report, for its answer and later updates.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub report_id: String,
    pub outcome: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bullets: Vec<String>,
    /// The goal brief revision it reports on.
    #[serde(default)]
    pub goal_rev: u32,
    /// The worst of the latest checks runs of the goal's sessions since the goal
    /// was set; `None` when none ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checks: Option<ChecksBrief>,
    /// How many removals or hides `scripts/check removals` lists since the goal
    /// was set; `None` where it couldn't be run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removals: Option<u32>,
    /// Estimated spend of the goal's sessions; `None` when nothing was measured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spent_cents: Option<i64>,
    /// Some of the spend has no known price.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub spend_partial: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_cents: Option<i64>,
    /// The one question for the owner, answered by sending one of `choices`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<ReportImage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<ReportImage>,
}

impl GoalReport {
    /// "$3.10 of $10.00", for the push and the CLI.
    pub fn cost_line(&self) -> Option<String> {
        let money = |cents: i64| format!("${}.{:02}", cents / 100, cents % 100);
        let spent = self.spent_cents.map(money);
        let mut line = match (spent, self.limit_cents.map(money)) {
            (Some(spent), Some(limit)) => format!("{spent} of {limit}"),
            (Some(spent), None) => spent,
            (None, Some(limit)) => format!("spend unknown, limit {limit}"),
            (None, None) => return None,
        };
        if self.spend_partial && self.spent_cents.is_some() {
            line.push_str(" (partly unknown)");
        }
        Some(line)
    }
}
