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
    /// The command a `styr turn` runs. Set only for those (their kind is `checks`,
    /// so older apps still decode them).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Workload {
    pub items: Vec<WorkloadItem>,
    pub paused: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_hold: Option<String>,
    pub other_heavy: u32,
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

/// What `styr turn` asks of the daemon: a place in the queue for one heavy command
/// (a build or test run) it then runs itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum TurnAction {
    /// Join the queue. `cwd` lets the daemon pass work started inside a running job through.
    Enter {
        label: String,
        command: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
    },
    /// Wait (a few seconds at most) for the place, then report where it stands.
    Poll { id: String },
    /// Free the place: the command ended, or the caller gave up.
    Leave { id: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnState {
    Queued,
    Running,
    /// The caller already runs inside queued work (a job or night): run at once, no slot.
    Passthrough,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnStatus {
    pub id: String,
    pub state: TurnState,
    /// Items in front of this one.
    pub ahead: u32,
    /// What is running now, when this one has to wait.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_on: Option<String>,
    /// Why nothing starts (paused, Mac busy, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held: Option<String>,
    pub queued_ms: i64,
}

/// Set (to the turn id, or `1`) in the environment of a command that runs inside a
/// slot, so a `styr turn` or `styr check` it starts goes straight through.
pub const TURN_SLOT_ENV: &str = "STYR_TURN_SLOT";

/// A bare heavy build in a shell command line, and the same line run through
/// `styr turn`. Used by the agents' before-tool hook to suggest, never to block.
pub fn heavy_build_hint(command: &str) -> Option<(String, String)> {
    if command.contains("styr turn") || command.contains("styr check") || command.contains("scripts/check") {
        return None;
    }
    for segment in command.split(['\n', ';', '|', '&']) {
        let mut words = segment.split_whitespace().peekable();
        // Leading `VAR=value`, `time`, `nice [-n N]`, `env`.
        while let Some(&word) = words.peek() {
            if word.contains('=') && !word.starts_with('-') || matches!(word, "time" | "env") {
                words.next();
            } else if word == "nice" {
                words.next();
                if words.peek() == Some(&"-n") {
                    words.next();
                    words.next();
                }
            } else {
                break;
            }
        }
        let rest: Vec<&str> = words.collect();
        let Some((&program, args)) = rest.split_first() else {
            continue;
        };
        let program = program.rsplit('/').next().unwrap_or(program);
        let heavy = match program {
            "xcodebuild" => true,
            "cargo" | "swift" => args.iter().find(|a| !a.starts_with('-') && !a.starts_with('+')).is_some_and(|sub| {
                matches!(*sub, "build" | "test" | "check" | "clippy" | "bench" | "nextest" | "install" | "doc")
            }),
            _ => false,
        };
        if heavy {
            let bare = rest.join(" ");
            return Some((bare.clone(), format!("styr turn -- {bare}")));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::heavy_build_hint;

    #[test]
    fn spots_bare_heavy_builds_only() {
        let hint = |c| heavy_build_hint(c).map(|(_, s)| s);
        assert_eq!(hint("cargo test -p styrd").as_deref(), Some("styr turn -- cargo test -p styrd"));
        assert_eq!(
            hint("cd x && CARGO_BUILD_JOBS=2 nice -n 10 cargo build --release | tail").as_deref(),
            Some("styr turn -- cargo build --release")
        );
        assert!(hint("xcodebuild -scheme Styrman test").is_some());
        assert!(hint("cargo +nightly clippy").is_some());
        assert!(hint("cargo fmt").is_none() && hint("cargo --version").is_none());
        assert!(hint("ls -la && git status").is_none());
        assert!(hint("styr turn -- cargo test").is_none());
        assert!(hint("scripts/check").is_none());
    }
}
