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

/// What a Mac needs to send its heartbeats to another: handed over by the owner's
/// phone, which is paired with both.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MacWatchGrant {
    /// The Mac that watches.
    pub watcher: String,
    /// The Mac that is watched.
    pub watched: String,
    /// Lets `watched` report to `watcher`, and nothing else.
    pub token: String,
    /// Where `watcher` answers (`http://…`), best first.
    pub urls: Vec<String>,
}

/// `POST /v1/mac-watch`, from the watched Mac.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MacBeat {
    pub host: String,
    /// Agents at work; 0 stands the watcher down.
    pub working: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MacBeatReply {
    /// The watcher alerted the owner since the last beat it got, at this time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alerted_since_ms: Option<TimestampMs>,
}
