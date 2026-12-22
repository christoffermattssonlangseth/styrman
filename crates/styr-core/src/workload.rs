//! The Mac's daemon-run work, in admission order.

use crate::ids::SessionId;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkloadKind {
    Checks,
    Job,
    Night,
}

impl WorkloadKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Checks => "checks",
            Self::Job => "job",
            Self::Night => "night",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkloadState {
    Waiting,
    Running,
    Held,
}

impl WorkloadState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::Running => "running",
            Self::Held => "held",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkloadItem {
    pub id: String,
    pub kind: WorkloadKind,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<SessionId>,
    pub queued_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<i64>,
    pub state: WorkloadState,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Workload {
    pub items: Vec<WorkloadItem>,
    pub paused: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_hold: Option<String>,
    pub other_heavy: u32,
    /// Bytes in the build folders Styrman made for worktree sessions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_bytes: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum WorkloadAction {
    Show,
    MoveFirst { id: String },
    Cancel { id: String },
    Pause { paused: bool },
}

impl WorkloadAction {
    pub fn audit_detail(&self) -> Option<String> {
        match self {
            Self::Show => None,
            Self::MoveFirst { id } => Some(format!("run next {id}")),
            Self::Cancel { id } => Some(format!("cancel {id}")),
            Self::Pause { paused } => Some(if *paused { "pause" } else { "resume" }.into()),
        }
    }
}
