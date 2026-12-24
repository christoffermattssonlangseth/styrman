//! "Done, checked": after an agent's turn changes a repository, styrd runs the
//! project's own checks (its tests, its build) and puts the result under the reply.
//! These are the wire types shared by `styrd`, `styr checks` and the phone.

use crate::event::TimestampMs;
use crate::ids::SessionId;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// The per-repository checks file, relative to the repository's root.
pub const CONFIG_PATH: &str = ".styrman/checks.toml";

/// Where a run stands. `Running` first; then one of the others, once.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChecksState {
    Running,
    Passed,
    Failed,
    /// Ran past its time limit; stopped.
    TimedOut,
    /// Couldn't run at all (no shell, the folder vanished).
    Error,
}

impl ChecksState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::TimedOut => "timed_out",
            Self::Error => "error",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "running" => Self::Running,
            "passed" => Self::Passed,
            "failed" => Self::Failed,
            "timed_out" => Self::TimedOut,
            _ => Self::Error,
        }
    }

    /// Not passed and not still running.
    pub fn is_bad(self) -> bool {
        matches!(self, Self::Failed | Self::TimedOut | Self::Error)
    }
}

/// One command to run, named for the phone ("tests", "build").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckCommand {
    pub name: String,
    pub run: String,
}

/// Where the commands came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanSource {
    /// `.styrman/checks.toml`.
    Config,
    /// Guessed from the project's files (Cargo.toml, package.json, …).
    Inferred,
}

/// A run, as the timeline row and the Inbox show it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChecksBrief {
    pub run: String,
    pub state: ChecksState,
    /// "214 tests pass", "3 failing", "tests failed" …
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub passed: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed: Option<u32>,
    pub started_ms: TimestampMs,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// The commands were guessed, not configured.
    #[serde(default)]
    pub inferred: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<ChecksFailure>,
    /// A batch rehearsal's run (`styr rehearse`), not the session's checkout:
    /// running the checks again there wouldn't repeat it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub rehearsed: bool,
}

/// Grouping metadata for a failed command with an identifiable diagnostic.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChecksFailure {
    pub key: String,
    pub diagnostic: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_ms: Option<TimestampMs>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
}

/// How the checkout looked when the run's details were requested.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChecksFreshness {
    Matches,
    Changed,
    Unknown,
}

impl ChecksFreshness {
    pub fn label(self) -> &'static str {
        match self {
            Self::Matches => "Checkout matches",
            Self::Changed => "Checkout has changed since this check",
            Self::Unknown => "State unknown",
        }
    }
}

/// A run with its output (the sheet behind the row).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChecksRun {
    #[serde(flatten)]
    pub brief: ChecksBrief,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<SessionId>,
    pub root: PathBuf,
    pub commands: Vec<CheckCommand>,
    /// The last lines of what the commands printed (stdout and stderr together).
    pub output: String,
    /// Earlier lines were dropped.
    #[serde(default)]
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub freshness: Option<ChecksFreshness>,
    /// Set for a batch rehearsal (`styr rehearse`): what was combined, and how far it got.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rehearsal: Option<Rehearsal>,
}

/// A commit named for a rehearsal: as given (a branch, tag or hash) and what it was then.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RehearsedRef {
    pub name: String,
    pub commit: String,
}

/// The first item that wouldn't merge onto the base and the items before it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RehearsalConflict {
    /// The item's name, as given.
    pub item: String,
    /// The files git left conflicted (empty when the merge failed some other way).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<String>,
    /// What git said, when there were no conflicted files to name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// `styr rehearse`: named commits merged in order onto a temporary checkout of a
/// base, then the base's own checks run once there, confined. Nothing in the
/// repository (its branches, its checkout) changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rehearsal {
    /// The repository's top folder.
    pub repo: PathBuf,
    pub base: RehearsedRef,
    /// In the order they were merged.
    pub items: Vec<RehearsedRef>,
    /// Items merged cleanly before it stopped (all of them unless `conflict`).
    pub merged: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflict: Option<RehearsalConflict>,
    /// Checks of the base's plan that didn't run (or that the sandbox stopped).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_run: Vec<String>,
    /// How the checks were confined: "sandbox-exec", "bwrap" or "none".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confined: Option<String>,
    /// The verdict no longer holds: the base or an item now points elsewhere.
    /// Worked out each time the run is read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expired: Option<String>,
    /// The output, kept as a file on the Mac.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log: Option<PathBuf>,
}

/// What `styr checks` shows for a folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChecksReport {
    /// The repository's root (`None`: the folder isn't in a git repository).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<PathBuf>,
    pub commands: Vec<CheckCommand>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<PlanSource>,
    pub timeout_secs: u64,
    /// Checks run after turns here (not turned off, something to run).
    pub enabled: bool,
    /// Why they don't run, or a problem with the checks file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// A failure goes back to the agent as a message (`styr checks send-back on`).
    #[serde(default)]
    pub send_back: bool,
    /// A run is going on in this repository now.
    #[serde(default)]
    pub running: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last: Option<ChecksRun>,
}

/// `styr checks [run|on|off]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChecksAction {
    Show,
    Run,
    On,
    Off,
    /// Send failures back to the agent as a message (everywhere; off by default).
    SendBackOn,
    SendBackOff,
}

/// `.styrman/checks.toml`:
///
/// ```toml
/// enabled = true        # false: never run checks here
/// timeout = 600         # seconds for all of them ("10m" and "90s" work too)
///
/// [[check]]
/// name = "build"
/// run = "cargo build --workspace"
///
/// [[check]]
/// name = "tests"
/// run = "cargo test -q --workspace"
/// ```
///
/// A small part of TOML: top-level keys, `[[check]]` tables, strings, integers
/// and booleans. Anything else is an error, so a typo doesn't silently run
/// nothing.
#[derive(Debug, Default, PartialEq)]
pub struct Config {
    pub enabled: Option<bool>,
    pub timeout_secs: Option<u64>,
    pub checks: Vec<CheckCommand>,
}

#[derive(Debug, PartialEq)]
enum Value {
    Str(String),
    Int(i64),
    Bool(bool),
}

pub fn parse_config(text: &str) -> std::result::Result<Config, String> {
    let mut cfg = Config::default();
    // (name, run) of each [[check]] so far.
    let mut checks: Vec<(Option<String>, Option<String>)> = vec![];
    for (i, raw) in text.lines().enumerate() {
        let n = i + 1;
        let line = strip_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            if line == "[[check]]" || line == "[[checks]]" {
                checks.push((None, None));
                continue;
            }
            return Err(format!(
                "line {n}: unknown section {line} (only [[check]] is known)"
            ));
        }
        let (key, value) = line
            .split_once('=')
            .ok_or_else(|| format!("line {n}: expected key = value"))?;
        let key = key.trim();
        let value = parse_value(value.trim()).map_err(|e| format!("line {n}: {e}"))?;
        match (checks.last_mut(), key, value) {
            (None, "enabled", Value::Bool(b)) => cfg.enabled = Some(b),
            (None, "timeout", Value::Int(s)) if s > 0 => cfg.timeout_secs = Some(s as u64),
            (None, "timeout", Value::Str(s)) => {
                cfg.timeout_secs = Some(parse_duration(&s).ok_or_else(|| {
                    format!("line {n}: timeout {s:?} isn't like 600, \"90s\" or \"10m\"")
                })?)
            }
            (Some(c), "name", Value::Str(s)) => c.0 = Some(s),
            (Some(c), "run" | "command", Value::Str(s)) => c.1 = Some(s),
            (_, key, value) => {
                return Err(format!("line {n}: unexpected {key} = {value:?}"));
            }
        }
    }
    for (i, (name, run)) in checks.into_iter().enumerate() {
        let run = run
            .map(|r| r.trim().to_owned())
            .filter(|r| !r.is_empty())
            .ok_or_else(|| format!("check {} has no run = \"…\"", i + 1))?;
        let name = name
            .map(|n| n.trim().to_owned())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| default_name(&run));
        cfg.checks.push(CheckCommand { name, run });
    }
    Ok(cfg)
}

/// Text before a `#` that isn't inside a string.
fn strip_comment(line: &str) -> &str {
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (i, c) in line.char_indices() {
        match quote {
            Some('"') if escaped => escaped = false,
            Some('"') if c == '\\' => escaped = true,
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c == '#' => return &line[..i],
            None => {}
        }
    }
    line
}

fn parse_value(v: &str) -> std::result::Result<Value, String> {
    if let Some(rest) = v.strip_prefix('\'') {
        return rest
            .strip_suffix('\'')
            .map(|s| Value::Str(s.to_owned()))
            .ok_or_else(|| "unterminated string".into());
    }
    if let Some(rest) = v.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = rest.chars();
        while let Some(c) = chars.next() {
            match c {
                '"' => {
                    return if chars.as_str().trim().is_empty() {
                        Ok(Value::Str(out))
                    } else {
                        Err("text after the string".into())
                    };
                }
                '\\' => match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    other => return Err(format!("unknown escape \\{}", other.unwrap_or(' '))),
                },
                c => out.push(c),
            }
        }
        return Err("unterminated string".into());
    }
    match v {
        "true" => Ok(Value::Bool(true)),
        "false" => Ok(Value::Bool(false)),
        _ => v
            .replace('_', "")
            .parse::<i64>()
            .map(Value::Int)
            .map_err(|_| format!("can't read the value {v} (quote text: \"…\")")),
    }
}

/// Seconds from "600", "90s", "10m" or "2h"; None for anything else, and for 0.
pub fn parse_duration(s: &str) -> Option<u64> {
    let s = s.trim();
    let (num, mult) = if let Some(m) = s.strip_suffix('m') {
        (m, 60)
    } else if let Some(h) = s.strip_suffix('h') {
        (h, 3600)
    } else {
        (s.strip_suffix('s').unwrap_or(s), 1)
    };
    num.trim()
        .parse::<u64>()
        .ok()
        .filter(|n| *n > 0)
        .and_then(|n| n.checked_mul(mult))
}

/// "tests" for a test command, "build" for a build, else its program's name.
fn default_name(run: &str) -> String {
    let words: Vec<&str> = run.split_whitespace().collect();
    if words.iter().any(|w| w.contains("test")) {
        "tests".into()
    } else if words
        .iter()
        .any(|w| *w == "build" || *w == "check" || *w == "lint" || *w == "clippy")
    {
        words
            .iter()
            .find(|w| ["build", "check", "lint", "clippy"].contains(w))
            .map(|w| w.to_string())
            .unwrap_or_default()
    } else {
        words.first().unwrap_or(&"check").to_string()
    }
}
