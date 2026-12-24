//! Night shift: an ordered list of goals the Lead takes one at a time at night,
//! when the weekly usage pace shows room to spare (docs/guide.md). Off by default.

use crate::event::TimestampMs;
use crate::size::TaskSize;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShiftState {
    Queued,
    Running,
    Done,
    /// The Lead said it couldn't finish, or its session ended.
    Failed,
    /// Ended at the stop time or the dollar cap.
    Stopped,
}

impl ShiftState {
    pub fn finished(self) -> bool {
        matches!(self, Self::Done | Self::Failed | Self::Stopped)
    }

    pub fn word(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShiftGoal {
    pub id: String,
    pub text: String,
    pub size: TaskSize,
    /// The dollar cap; None means the goal size's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_cents: Option<i64>,
    pub state: ShiftState,
    pub added_ms: TimestampMs,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_ms: Option<TimestampMs>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_ms: Option<TimestampMs>,
    /// The Lead's report, or why it ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report: Option<String>,
    /// The owner has looked at the result.
    #[serde(default)]
    pub reviewed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ShiftSettings {
    pub enabled: bool,
    /// Local "HH:MM": goals start from here...
    pub from: String,
    /// ...and everything stops here.
    pub until: String,
}

impl Default for ShiftSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            from: "23:00".into(),
            until: "07:00".into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShiftStatus {
    pub settings: ShiftSettings,
    pub goals: Vec<ShiftGoal>,
    /// Why no goal would start right now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ShiftRequest {
    List,
    Add {
        text: String,
        size: TaskSize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit_cents: Option<i64>,
    },
    Remove {
        id: String,
    },
    /// Position among the queued goals, 1 is next.
    Move {
        id: String,
        position: usize,
    },
    On {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        until: Option<String>,
    },
    Off,
    /// The owner has looked at the finished goals.
    Seen,
    Done {
        id: String,
        report: String,
        /// The finished checkout, whose checks must have passed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        checkout: Option<String>,
        /// The session that reviewed it, of the other agent family.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        review: Option<String>,
    },
    Failed {
        id: String,
        report: String,
    },
}
