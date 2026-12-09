//! Review state for ordinary sessions started in isolated Git worktrees.

use crate::ids::{AgentKind, SessionId};
use crate::jobs::{JobChecks, JobReview};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BranchAction {
    Show,
    Recheck,
    Apply,
    Discard,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionBranch {
    pub session: SessionId,
    pub agent: AgentKind,
    pub repo: String,
    pub branch: String,
    pub base: String,
    pub commits: u32,
    pub ready: bool,
    #[serde(default)]
    pub checked: bool,
    pub checks: Option<JobChecks>,
    pub review: Option<JobReview>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchResult {
    pub branch: SessionBranch,
    pub message: String,
}
