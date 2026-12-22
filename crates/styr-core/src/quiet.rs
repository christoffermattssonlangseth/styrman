//! "Your Mac went quiet": what happened to the agents that were working when this
//! Mac stopped answering (asleep, frozen, offline or restarted).

use crate::event::TimestampMs;
use crate::ids::{AgentKind, SessionId};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuietOutcome {
    /// The agent is still there.
    Resumed,
    /// Its process is gone, its session ended, or it stopped with an error.
    Died,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuietAgent {
    pub session: SessionId,
    pub agent: AgentKind,
    pub repo: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub outcome: QuietOutcome,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuietReport {
    pub id: String,
    pub host: String,
    /// The last time the Mac was known to be answering.
    pub quiet_since_ms: TimestampMs,
    pub back_ms: TimestampMs,
    pub agents: Vec<QuietAgent>,
}
