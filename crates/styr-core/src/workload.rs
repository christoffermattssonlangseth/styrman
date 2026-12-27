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
    /// Set when a running item looks stuck: how long (ms) its processes have used
    /// no CPU time. Only alerts the owner; nothing is stopped for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stuck_ms: Option<i64>,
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
    /// Set while this Mac's quiet hours are on: when they end ("08:00"). Waiting
    /// work is held until then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiet_until: Option<String>,
    /// Waiting items held only because of quiet hours.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub quiet_held: u32,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum WorkloadAction {
    Show,
    MoveFirst { id: String },
    Cancel { id: String },
    Pause { paused: bool },
    /// Start a waiting item now, even in quiet hours.
    RunNow { id: String },
    /// Stop a running item's processes (what **Stop it** on a stuck run does).
    Stop { id: String },
    /// Silence a stuck run's alert: it is not flagged again.
    KeepWaiting { id: String },
}

impl WorkloadAction {
    pub fn audit_detail(&self) -> Option<String> {
        match self {
            Self::Show => None,
            Self::MoveFirst { id } => Some(format!("run next {id}")),
            Self::Cancel { id } => Some(format!("cancel {id}")),
            Self::Pause { paused } => Some(if *paused { "pause" } else { "resume" }.into()),
            Self::RunNow { id } => Some(format!("run now {id}")),
            Self::Stop { id } => Some(format!("stop {id}")),
            Self::KeepWaiting { id } => Some(format!("keep waiting for {id}")),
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
        /// Chosen by the caller once per run: joining again with it (after a lost
        /// reply) returns the same place instead of queueing behind itself.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        token: Option<String>,
    },
    /// The command is running as `child_pid` (repeated as a heartbeat). The place
    /// then lasts as long as that process, and is restored if the daemon restarted.
    Started {
        id: String,
        child_pid: u32,
        label: String,
        command: String,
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
    /// The owner canceled it while it waited: the command must not run.
    Canceled,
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
    /// Quiet hours on this Mac, until this time ("08:00"): the command was not
    /// queued and must not run now; run it again then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiet_until: Option<String>,
}

/// Set (to the turn id, or `1`) in the environment of a command that runs inside a
/// slot, so a `styr turn` or `styr check` it starts goes straight through.
pub const TURN_SLOT_ENV: &str = "STYR_TURN_SLOT";

/// What the workload list may show of a command: the program and its subcommand,
/// never the other arguments (they can carry credentials).
pub fn safe_command_label(command: &str) -> String {
    let mut words = command.split_whitespace();
    let program = words.next().unwrap_or("command");
    let program = program.rsplit('/').next().unwrap_or(program);
    if program.contains('=') {
        return "command".into();
    }
    let mut label = program.to_owned();
    if let Some(sub) = words.next()
        && !sub.starts_with('-')
        && sub.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    {
        label.push(' ');
        label.push_str(sub);
    }
    label.chars().take(60).collect()
}

/// A bare heavy build in a shell command line, and the same line run through
/// `styr turn`. Used by the agents' before-tool hook to suggest, never to block.
pub fn heavy_build_hint(command: &str) -> Option<(String, Option<String>)> {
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
            // Only a command that is nothing but the build can be rewritten safely: a
            // `cd`, variables, `nice`, pipes or quotes around it would be lost.
            let plain = command.trim() == bare
                && !bare.contains(['"', '\'', '$', '`', '(', ')', '<', '>', '\\']);
            let queued = plain.then(|| format!("styr turn -- {bare}"));
            return Some((bare, queued));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{heavy_build_hint, safe_command_label};

    #[test]
    fn labels_never_carry_arguments() {
        assert_eq!(safe_command_label("cargo test -p styrd"), "cargo test");
        assert_eq!(safe_command_label("/usr/bin/xcodebuild -scheme X"), "xcodebuild");
        assert_eq!(safe_command_label("curl https://u:secret@host/x"), "curl");
        assert_eq!(safe_command_label("npm publish --token=abc"), "npm publish");
        assert_eq!(safe_command_label("TOKEN=abc cargo test"), "command");
        assert_eq!(safe_command_label(""), "command");
    }

    #[test]
    fn spots_bare_heavy_builds_only() {
        let hint = |c| heavy_build_hint(c).map(|(_, s)| s);
        assert_eq!(hint("cargo test -p styrd"), Some(Some("styr turn -- cargo test -p styrd".into())));
        // Shell context around the build: no rewrite that would drop it.
        for wrapped in [
            "cd x && CARGO_BUILD_JOBS=2 nice -n 10 cargo build --release | tail",
            "cargo test -- \"a|b\"",
            "CARGO_TARGET_DIR=/t cargo test",
        ] {
            assert_eq!(hint(wrapped), Some(None), "{wrapped}");
        }
        assert!(hint("xcodebuild -scheme Styrman test").is_some());
        assert!(hint("cargo +nightly clippy").is_some());
        assert!(hint("cargo fmt").is_none() && hint("cargo --version").is_none());
        assert!(hint("ls -la && git status").is_none());
        assert!(hint("styr turn -- cargo test").is_none());
        assert!(hint("scripts/check").is_none());
    }
}
