//! Recovery after a crash: what was under way when the daemon (or the whole Mac)
//! stopped without shutting down, so the Lead and the owner can pick it up.
//! The daemon only reports; it never starts, deletes, resets or commits anything.

use crate::SessionStatus;
use crate::event::TimestampMs;
use crate::ids::{AgentKind, SessionId};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// How the last run of the daemon ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopKind {
    /// No clean shutdown, and the Mac booted since: a crash or a power cut.
    MacCrash,
    /// No clean shutdown, same boot: the daemon itself died (agents may live on).
    DaemonCrash,
    /// A clean shutdown, but the Mac restarted under the daemon's work.
    MacRestart,
}

impl StopKind {
    /// The first words of the push and of the Lead's note.
    pub fn headline(self) -> &'static str {
        match self {
            Self::MacCrash => "Mac restarted after a crash",
            Self::DaemonCrash => "Styrman restarted after a crash",
            Self::MacRestart => "Mac restarted",
        }
    }
}

/// What the Lead (or the owner) could do about one interrupted session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoverySuggestion {
    /// Resume the same conversation in a new terminal.
    Resume,
    /// Start fresh with a handoff (`styr handoff`): it can't be resumed.
    Handoff,
    /// Its agent still runs, or there is nothing left to pick up.
    Nothing,
}

impl RecoverySuggestion {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Resume => "resume",
            Self::Handoff => "handoff",
            Self::Nothing => "nothing",
        }
    }
}

/// A session that was working or waiting on an answer when it stopped.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecoveredSession {
    pub session: SessionId,
    pub agent: AgentKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Its status at the stop: `working` or `needs_approval`.
    pub status: SessionStatus,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub lead: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub helper_of: Option<SessionId>,
    /// The main checkout of its repository (or its folder outside git).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// Files `git status` lists (none: not a git folder, or git didn't answer).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uncommitted: Option<u32>,
    /// `<short hash> <subject>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_commit: Option<String>,
    /// The goal brief, or the last message it was sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<String>,
    /// Its last reply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_reply: Option<String>,
    /// Its agent's process is gone (the Mac restarted, or the pid is dead).
    pub agent_gone: bool,
    /// The agent's process id at the stop: after a reboot only this one is stale,
    /// a different live one means the conversation was picked up since.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stale_pid: Option<u32>,
    pub suggestion: RecoverySuggestion,
    /// Why that suggestion, in a few words.
    pub why: String,
}

/// A build-queue item (`styr turn`, checks) that was running or waiting. Marked
/// interrupted: nothing runs it again by itself.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InterruptedWork {
    pub id: String,
    /// `checks`, `job` or `night`.
    pub kind: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<SessionId>,
    /// `running` or `waiting` when it stopped.
    pub was: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecoveryReport {
    pub id: String,
    pub host: String,
    pub stop: StopKind,
    /// The daemon's last heartbeat before the stop.
    pub last_seen_ms: TimestampMs,
    /// When this daemon started and made the report.
    pub at_ms: TimestampMs,
    pub sessions: Vec<RecoveredSession>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub work: Vec<InterruptedWork>,
    /// The Lead session the report was handed to (none yet: the next Lead gets it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lead_told: Option<SessionId>,
    /// The owner put the phone's card away.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dismissed: bool,
}

impl RecoveryReport {
    /// "Mac restarted after a crash: 3 sessions were interrupted".
    pub fn summary(&self) -> String {
        let n = self.sessions.len();
        let w = self.work.len();
        if n == 0 && w > 0 {
            return format!(
                "{}: {w} queued build{} interrupted",
                self.stop.headline(),
                if w == 1 { " was" } else { "s were" },
            );
        }
        let mut text = format!(
            "{}: {n} session{} {} interrupted",
            self.stop.headline(),
            if n == 1 { "" } else { "s" },
            if n == 1 { "was" } else { "were" },
        );
        if w > 0 {
            text.push_str(&format!(
                ", {w} queued build{}",
                if w == 1 { "" } else { "s" }
            ));
        }
        text
    }
}
