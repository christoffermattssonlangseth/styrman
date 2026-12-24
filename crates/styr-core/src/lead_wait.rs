//! A Lead's wait for results (`styr lead wait`): helpers' turns and check runs.
//! styrd keeps it across restarts and wakes the Lead with one prompt when it is
//! over; the app shows what is still open in the Lead's Work strip.

use crate::event::TimestampMs;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeadWaitKind {
    /// A shared session; its result is the end of its turn.
    Helper,
    /// A run of a repository's checks (`styr checks`).
    Check,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeadWaitOutcome {
    Pending,
    Done,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeadWaitState {
    Waiting,
    /// The results are on their way (queued, or held for the owner's choice); the
    /// Lead hasn't taken them up. Can still be called off.
    Sending,
    /// The Lead got the results.
    Woken,
    /// The Lead got what there was at the deadline.
    Expired,
    /// Called off (`note` says why); the Lead is not woken.
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeadWaitItem {
    pub kind: LeadWaitKind,
    /// The helper's session id or the check run's id.
    pub id: String,
    pub label: String,
    pub outcome: LeadWaitOutcome,
    /// How it ended, in a few words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeadWait {
    pub id: String,
    pub state: LeadWaitState,
    #[serde(default)]
    pub items: Vec<LeadWaitItem>,
    pub created_ms: TimestampMs,
    /// The Lead is woken by then, with whatever there is.
    pub deadline_ms: TimestampMs,
    /// Wake at the first failed or cancelled result.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fail_fast: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// `styr lead wait …` (`Request::LeadWait`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum LeadWaitAction {
    Show,
    Start {
        /// Session ids (or unique parts of them), or an agent's name.
        #[serde(default)]
        helpers: Vec<String>,
        /// Check run ids (or unique parts), or the folder of a repository whose
        /// checks are running or queued.
        #[serde(default)]
        checks: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_secs: Option<u64>,
        #[serde(default)]
        fail_fast: bool,
    },
    Cancel,
}
