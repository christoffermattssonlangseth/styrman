//! "Done, checked": when an agent ends a turn that changed its repository, run the
//! project's own checks (its tests, its build) and put the result under the reply,
//! so nobody has to ask "did you actually run the tests?".
//!
//! - What runs: `.styrman/checks.toml` in the repository's root, else a
//!   conservative guess from its files ([`infer`]). `styr checks off` turns them
//!   off for a repository.
//! - When: a shared session's turn ends normally and the working tree differs
//!   from how it was when the turn began ([`fingerprint`]). One run per
//!   repository at a time; turns ending meanwhile make it run once more after.
//! - How: in the repository's root, in the user's login shell (their PATH, as in
//!   a terminal) under `nice`, in a process group of its own that is killed at
//!   the time limit. Only the last [`MAX_LINES`] lines of output are kept.
//! - Result: a `checks` event in the session (running, then the result), a row
//!   in the store with the output, the session summary's `checks`, and the
//!   morning brief. Optionally (`styr checks send-back on`) a failure goes back
//!   to the agent as a message.

use super::Daemon;
use crate::store::SessionRecord;
use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};
use styr_core::checks::{
    CONFIG_PATH, CheckCommand, ChecksAction, ChecksBrief, ChecksReport, ChecksRun, ChecksState,
    PlanSource,
};
use styr_core::event::{EventKind, EventSource, now_ms};
use styr_core::ids::{NativeSessionRef, SessionId};
use styr_core::ipc::SessionUpdate;

/// Time limit for all of a run's commands together, unless the checks file says.
pub const DEFAULT_TIMEOUT_SECS: u64 = 600;
/// Lines of output kept per run (the end of it, where the failures are).
pub const MAX_LINES: usize = 200;
/// A longer line is cut (minified bundles, base64 blobs).
const MAX_LINE_CHARS: usize = 1000;
/// Store meta key prefix: checks turned off for the repository after it.
const OFF_PREFIX: &str = "checks.off:";
/// Store meta key: send a failure back to the agent ("on"); off when absent.
pub const SEND_BACK_KEY: &str = "checks.send_back";
/// Failures sent back to the same session in a row before it stops (no loops).
const MAX_SEND_BACKS: u32 = 2;
/// How long a turn's end waits for its start's snapshot (taken in the background).
const START_WAIT: Duration = Duration::from_secs(30);
const GIT_TIMEOUT: Duration = Duration::from_secs(30);
const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

// ---------------------------------------------------------------- config file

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

fn parse_duration(s: &str) -> Option<u64> {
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
        .map(|n| n * mult)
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

// ------------------------------------------------------------------ inference

/// What to run when there's no checks file, guessed from the project's files.
/// Conservative: only a project's standard test entry point, and only when it
/// looks ready to run (a Node project needs its `node_modules`). A Makefile with
/// a `test:` target wins over the rest (it's the project's own entry point).
pub fn infer(root: &Path) -> Vec<CheckCommand> {
    let read = |name: &str| std::fs::read_to_string(root.join(name)).ok();
    let tests = |run: &str| CheckCommand {
        name: "tests".into(),
        run: run.into(),
    };
    for makefile in ["GNUmakefile", "makefile", "Makefile"] {
        if let Some(text) = read(makefile)
            && text.lines().any(|l| l.starts_with("test:"))
        {
            return vec![tests("make test")];
        }
    }
    let mut out = vec![];
    if let Some(text) = read("Cargo.toml") {
        out.push(tests(if text.contains("[workspace]") {
            "cargo test -q --workspace"
        } else {
            "cargo test -q"
        }));
    }
    if let Some(text) = read("package.json")
        && let Ok(json) = serde_json::from_str::<serde_json::Value>(&text)
        && let Some(script) = json["scripts"]["test"].as_str()
        // `npm init`'s placeholder fails on purpose.
        && !script.contains("no test specified")
        && root.join("node_modules").is_dir()
    {
        let run = if root.join("pnpm-lock.yaml").is_file() {
            "pnpm test --silent"
        } else if root.join("yarn.lock").is_file() {
            "yarn test --silent"
        } else {
            "npm test --silent"
        };
        out.push(tests(run));
    }
    let pytest = read("pyproject.toml").is_some_and(|t| t.contains("pytest"))
        || root.join("pytest.ini").is_file()
        || root.join("conftest.py").is_file()
        || read("setup.cfg").is_some_and(|t| t.contains("[tool:pytest]"))
        || read("tox.ini").is_some_and(|t| t.contains("[pytest]"));
    if pytest {
        out.push(tests("pytest -q"));
    }
    if root.join("go.mod").is_file() {
        out.push(tests("go test ./..."));
    }
    // Several kinds in one repository: tell them apart.
    if out.len() > 1 {
        for c in &mut out {
            let tool = c.run.split_whitespace().next().unwrap_or("").to_owned();
            c.name = format!("tests ({tool})");
        }
    }
    out
}

/// What runs in a repository and why (not).
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub commands: Vec<CheckCommand>,
    pub source: Option<PlanSource>,
    pub timeout_secs: u64,
    /// The checks file says `enabled = false`.
    pub config_off: bool,
    /// A problem with the checks file, or nothing to run.
    pub note: Option<String>,
}

pub fn plan_for(root: &Path) -> Plan {
    let path = root.join(CONFIG_PATH);
    match std::fs::read_to_string(&path) {
        Ok(text) => match parse_config(&text) {
            Ok(cfg) => Plan {
                note: (cfg.checks.is_empty() && cfg.enabled != Some(false))
                    .then(|| format!("{CONFIG_PATH} has no [[check]] to run")),
                config_off: cfg.enabled == Some(false),
                timeout_secs: cfg.timeout_secs.unwrap_or(DEFAULT_TIMEOUT_SECS),
                source: Some(PlanSource::Config),
                commands: cfg.checks,
            },
            Err(e) => Plan {
                commands: vec![],
                source: Some(PlanSource::Config),
                timeout_secs: DEFAULT_TIMEOUT_SECS,
                config_off: false,
                note: Some(format!("{CONFIG_PATH}: {e}")),
            },
        },
        Err(_) => {
            let commands = infer(root);
            Plan {
                note: commands.is_empty().then(|| {
                    format!(
                        "no tests found to run; add {CONFIG_PATH} to say what to run after a turn"
                    )
                }),
                source: (!commands.is_empty()).then_some(PlanSource::Inferred),
                commands,
                timeout_secs: DEFAULT_TIMEOUT_SECS,
                config_off: false,
            }
        }
    }
}

// --------------------------------------------------------- output and summary

/// The last [`MAX_LINES`] lines of output.
#[derive(Debug, Default)]
pub struct Tail {
    lines: VecDeque<String>,
    dropped: usize,
    cap: usize,
}

impl Tail {
    pub fn new(cap: usize) -> Self {
        Self {
            lines: VecDeque::new(),
            dropped: 0,
            cap,
        }
    }

    pub fn push(&mut self, line: &str) {
        let mut line = strip_ansi(line.trim_end_matches(['\r', '\n']));
        if line.chars().count() > MAX_LINE_CHARS {
            line = format!("{}…", line.chars().take(MAX_LINE_CHARS).collect::<String>());
        }
        if self.lines.len() == self.cap {
            self.lines.pop_front();
            self.dropped += 1;
        }
        self.lines.push_back(line);
    }

    pub fn truncated(&self) -> bool {
        self.dropped > 0
    }

    pub fn text(&self) -> String {
        self.lines
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn last(&self, n: usize) -> String {
        let skip = self.lines.len().saturating_sub(n);
        self.lines
            .iter()
            .skip(skip)
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Without terminal colour and cursor codes (`ESC [ … letter`, `ESC ] … BEL`).
fn strip_ansi(s: &str) -> String {
    if !s.contains('\u{1b}') {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('[') => {
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            Some(']') => {
                while let Some(c) = chars.next() {
                    if c == '\u{7}' {
                        break;
                    }
                    if c == '\u{1b}' {
                        chars.next();
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// Test counts read from the output as it goes by (all of it, not just the
/// tail): cargo's `test result:` lines (added up over crates), pytest's and
/// jest's summary lines, go's `--- FAIL:`.
#[derive(Debug, Default, PartialEq)]
pub struct Tally {
    cargo: Option<(u32, u32)>,
    pytest: Option<(u32, u32)>,
    jest: Option<(u32, u32)>,
    go_failed: u32,
}

impl Tally {
    pub fn feed(&mut self, line: &str) {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("test result: ") {
            let (p, f) = self.cargo.get_or_insert((0, 0));
            *p += number_before(rest, "passed").unwrap_or(0);
            *f += number_before(rest, "failed").unwrap_or(0);
        } else if let Some(rest) = line.strip_prefix("Tests:") {
            // jest / vitest: `Tests:  3 failed, 211 passed, 214 total`
            if rest.contains("total") || rest.contains("passed") || rest.contains("failed") {
                self.jest = Some((
                    number_before(rest, "passed").unwrap_or(0),
                    number_before(rest, "failed").unwrap_or(0),
                ));
            }
        } else if line.starts_with("--- FAIL:") {
            self.go_failed += 1;
        } else if (line.contains(" passed") || line.contains(" failed"))
            && line.contains(" in ")
            && line.trim_matches('=').trim().ends_with('s')
        {
            // pytest: `==== 3 failed, 211 passed, 2 skipped in 3.21s ====`
            // (or, with -q, `211 passed in 0.52s`).
            let body = line.trim_matches('=').trim();
            let p = number_before(body, "passed");
            let f = number_before(body, "failed")
                .unwrap_or(0)
                .saturating_add(number_before(body, "error").unwrap_or(0));
            if p.is_some() || f > 0 {
                self.pytest = Some((p.unwrap_or(0), f));
            }
        }
    }

    /// (passed, failed), when the output said.
    pub fn counts(&self) -> (Option<u32>, Option<u32>) {
        let mut found = false;
        let (mut p, mut f) = (0u32, 0u32);
        for (a, b) in [self.cargo, self.pytest, self.jest].into_iter().flatten() {
            found = true;
            p += a;
            f += b;
        }
        if self.go_failed > 0 {
            found = true;
            f += self.go_failed;
        }
        if found {
            (Some(p), Some(f))
        } else {
            (None, None)
        }
    }
}

/// The number written just before `word` ("3 failed" → 3).
fn number_before(text: &str, word: &str) -> Option<u32> {
    let mut from = 0;
    while let Some(i) = text[from..].find(word) {
        let at = from + i;
        let before = text[..at].trim_end();
        let digits: String = before
            .chars()
            .rev()
            .take_while(|c| c.is_ascii_digit())
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        if !digits.is_empty() {
            return digits.parse().ok();
        }
        from = at + word.len();
    }
    None
}

/// The row's one line: "214 tests pass", "3 failing", "tests failed (exit 101)".
pub fn summarize(
    state: ChecksState,
    passed: Option<u32>,
    failed: Option<u32>,
    failing: Option<&(String, Option<i32>)>,
    timeout_secs: u64,
) -> String {
    match state {
        ChecksState::Running => "Checking…".into(),
        ChecksState::Passed => match passed {
            Some(1) => "1 test passes".into(),
            Some(n) if n > 0 => format!("{n} tests pass"),
            _ => "checks pass".into(),
        },
        ChecksState::Failed => match (failed, failing) {
            (Some(n), _) if n > 0 => format!("{n} failing"),
            (_, Some((name, Some(code)))) => format!("{name} failed (exit {code})"),
            (_, Some((name, None))) => format!("{name} failed"),
            _ => "checks failed".into(),
        },
        ChecksState::TimedOut => {
            let name = failing.map(|f| f.0.as_str()).unwrap_or("checks");
            format!("{name} ran past {}", human_secs(timeout_secs))
        }
        ChecksState::Error => "couldn't run the checks".into(),
    }
}

fn human_secs(s: u64) -> String {
    if s >= 60 && s % 60 == 0 {
        format!("{} min", s / 60)
    } else {
        format!("{s} s")
    }
}

// ------------------------------------------------------------------- running

/// How to start a command: the user's login shell (their PATH) under `nice`.
#[derive(Debug, Clone, Default)]
pub struct Shell {
    pub program: String,
    /// `-l`: a login shell, which reads the user's profile.
    pub login: bool,
    pub nice: bool,
    /// Run inside this (a night's jail): the program goes after `prefix`, with
    /// `env` set, and `preamble` before each script.
    pub prefix: Vec<String>,
    pub env: Vec<(String, String)>,
    pub preamble: String,
}

impl Shell {
    pub fn user() -> Self {
        Self {
            program: crate::launcher::login_shell(),
            login: true,
            nice: true,
            ..Default::default()
        }
    }

    fn command(&self, script: &str) -> Command {
        let nice = Path::new("/usr/bin/nice");
        let mut argv: Vec<std::ffi::OsString> = vec![];
        if self.nice && nice.is_file() {
            argv.extend([nice.as_os_str().to_owned(), "-n".into(), "10".into()]);
        }
        argv.extend(self.prefix.iter().map(Into::into));
        argv.push(self.program.clone().into());
        if self.login {
            argv.push("-l".into());
        }
        argv.push("-c".into());
        argv.push(format!("{}{script}", self.preamble).into());
        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..]);
        if !self.prefix.is_empty() || !self.env.is_empty() {
            crate::daemon::night::sandbox::strip_styr_env(&mut cmd);
        }
        for (k, v) in &self.env {
            cmd.env(k, v);
        }
        cmd
    }
}

#[derive(Debug)]
pub struct Outcome {
    pub state: ChecksState,
    pub tail: Tail,
    pub tally: Tally,
    /// The command that failed or ran out of time, and its exit code.
    pub failing: Option<(String, Option<i32>)>,
    pub duration: Duration,
}

/// Run `commands` one after another in `root` (stopping at the first that
/// fails), all within `timeout`.
pub fn execute(
    root: &Path,
    commands: &[CheckCommand],
    timeout: Duration,
    shell: &Shell,
) -> Outcome {
    let started = Instant::now();
    let deadline = started + timeout;
    let mut tail = Tail::new(MAX_LINES);
    let mut tally = Tally::default();
    for c in commands {
        tail.push(&format!("$ {}", c.run));
        let step = run_one(root, &c.run, deadline, shell, &mut tail, &mut tally);
        let failing = Some((c.name.clone(), None));
        let state = match step {
            Step::Ok => continue,
            Step::Exit(code) => {
                tail.push(&format!(
                    "[{} exited with {}]",
                    c.name,
                    code.map_or("a signal".into(), |c| c.to_string())
                ));
                return Outcome {
                    state: ChecksState::Failed,
                    tail,
                    tally,
                    failing: Some((c.name.clone(), code)),
                    duration: started.elapsed(),
                };
            }
            Step::TimedOut => {
                tail.push(&format!(
                    "[stopped: ran past {}]",
                    human_secs(timeout.as_secs())
                ));
                ChecksState::TimedOut
            }
            Step::Couldnt(e) => {
                tail.push(&format!("[couldn't start: {e}]"));
                ChecksState::Error
            }
        };
        return Outcome {
            state,
            tail,
            tally,
            failing,
            duration: started.elapsed(),
        };
    }
    Outcome {
        state: ChecksState::Passed,
        tail,
        tally,
        failing: None,
        duration: started.elapsed(),
    }
}

enum Step {
    Ok,
    Exit(Option<i32>),
    TimedOut,
    Couldnt(String),
}

fn run_one(
    root: &Path,
    script: &str,
    deadline: Instant,
    shell: &Shell,
    tail: &mut Tail,
    tally: &mut Tally,
) -> Step {
    use std::os::unix::process::CommandExt;
    let mut cmd = shell.command(script);
    cmd.current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Its own process group: the time limit stops everything it started.
        .process_group(0)
        .env("CI", "true")
        .env("NO_COLOR", "1")
        .env("CARGO_TERM_COLOR", "never")
        .env("TERM", "dumb");
    // Styrman's own variables (its terminal's launch id, …) aren't the project's.
    for (k, _) in std::env::vars_os() {
        if k.to_string_lossy().starts_with("STYR") {
            cmd.env_remove(&k);
        }
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return Step::Couldnt(e.to_string()),
    };
    let pid = child.id() as i32;
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    let read = |pipe: Option<Box<dyn Read + Send>>, tx: std::sync::mpsc::Sender<String>| {
        std::thread::spawn(move || {
            let Some(pipe) = pipe else { return };
            for line in BufReader::new(pipe).split(b'\n') {
                let Ok(line) = line else { break };
                if tx
                    .send(String::from_utf8_lossy(&line).into_owned())
                    .is_err()
                {
                    break;
                }
            }
        });
    };
    read(
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
        tx.clone(),
    );
    read(
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
        tx,
    );
    let mut feed = |line: String| {
        tally.feed(&line);
        tail.push(&line);
    };
    let mut timed_out = false;
    let status = loop {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(line) => feed(line),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                std::thread::sleep(Duration::from_millis(50))
            }
        }
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {}
            Err(_) => break None,
        }
        if Instant::now() >= deadline {
            timed_out = true;
            stop_group(pid);
            break child.wait().ok();
        }
    };
    // What's left in the pipes; a stray grandchild holding them can't hold us up.
    let until = Instant::now() + Duration::from_secs(2);
    while let Some(left) = until.checked_duration_since(Instant::now()) {
        match rx.recv_timeout(left) {
            Ok(line) => feed(line),
            Err(_) => break,
        }
    }
    if timed_out {
        return Step::TimedOut;
    }
    match status {
        Some(s) if s.success() => Step::Ok,
        Some(s) => Step::Exit(s.code()),
        None => Step::Exit(None),
    }
}

/// SIGTERM to the whole group, then SIGKILL to whatever is left.
fn stop_group(pgid: i32) {
    // SAFETY: plain signal sends to a process group we created.
    unsafe {
        libc::kill(-pgid, libc::SIGTERM);
    }
    std::thread::sleep(Duration::from_secs(2));
    unsafe {
        libc::kill(-pgid, libc::SIGKILL);
    }
}

// ------------------------------------------------------------ change tracking

/// The repository holding `dir`.
pub fn repo_root(dir: &Path) -> Option<PathBuf> {
    let out = crate::changes::git_for(dir, &["rev-parse", "--show-toplevel"], GIT_TIMEOUT).ok()?;
    let p = PathBuf::from(out.trim());
    (!out.trim().is_empty()).then(|| std::fs::canonicalize(&p).unwrap_or(p))
}

/// A hash of the working tree's state: HEAD, the diff against it, and the
/// untracked files (name, size, modification time). Read-only (no index writes).
pub fn fingerprint(root: &Path) -> Option<String> {
    let git = |args: &[&str]| crate::changes::git_for(root, args, GIT_TIMEOUT);
    let head = git(&["rev-parse", "--verify", "-q", "HEAD"]).unwrap_or_default();
    let base = if head.trim().is_empty() {
        EMPTY_TREE
    } else {
        "HEAD"
    };
    let diff = git(&["diff", "--no-color", "--no-ext-diff", "--binary", base]).ok()?;
    let untracked = git(&["ls-files", "--others", "--exclude-standard", "-z"]).ok()?;
    let mut h = Sha256::new();
    h.update(head.trim().as_bytes());
    h.update([0]);
    h.update(diff.as_bytes());
    h.update([0]);
    for name in untracked.split('\0').filter(|n| !n.is_empty()).take(5000) {
        h.update(name.as_bytes());
        if let Ok(m) = std::fs::symlink_metadata(root.join(name)) {
            h.update(m.len().to_le_bytes());
            if let Ok(t) = m.modified()
                && let Ok(d) = t.duration_since(std::time::UNIX_EPOCH)
            {
                h.update(d.as_nanos().to_le_bytes());
            }
        }
        h.update([0]);
    }
    Some(hex::encode(h.finalize()))
}

// ------------------------------------------------------------------ debounce

/// A run to do: for a session's turn, or by hand.
#[derive(Debug, Clone, PartialEq)]
pub struct Job {
    pub session: Option<SessionId>,
    pub native: Option<NativeSessionRef>,
    pub turn_seq: Option<u64>,
}

/// One run per repository at a time. A turn ending while its repository's
/// checks run doesn't start another run beside it: the running one is told to
/// go once more when done (for the latest such turn).
#[derive(Debug, Default)]
pub struct Repos(HashMap<PathBuf, Option<Job>>);

#[derive(Debug, PartialEq)]
pub enum Admit {
    Run,
    Queued,
}

impl Repos {
    pub fn admit(&mut self, root: &Path, job: Job) -> Admit {
        match self.0.get_mut(root) {
            Some(again) => {
                *again = Some(job);
                Admit::Queued
            }
            None => {
                self.0.insert(root.to_owned(), None);
                Admit::Run
            }
        }
    }

    /// After a run: the next one to do, or `None` (and the repository is free).
    pub fn finished(&mut self, root: &Path) -> Option<Job> {
        let next = self.0.get_mut(root)?.take();
        if next.is_none() {
            self.0.remove(root);
        }
        next
    }

    pub fn running(&self, root: &Path) -> bool {
        self.0.contains_key(root)
    }
}

// -------------------------------------------------------------- daemon state

#[derive(Debug, Clone, PartialEq)]
enum Start {
    /// Being taken.
    Pending,
    /// The working tree's fingerprint when the turn began (`None`: not a repository).
    Ready(Option<String>),
}

#[derive(Default)]
struct State {
    starts: HashMap<SessionId, Start>,
    repos: Repos,
    send_backs: HashMap<SessionId, u32>,
}

/// The daemon's part (a field of [`Daemon`]).
#[derive(Default)]
pub struct Checks {
    me: OnceLock<Weak<Daemon>>,
    state: Mutex<State>,
    /// Tests: run commands with this shell instead of the user's login shell.
    shell: OnceLock<Shell>,
}

impl Checks {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn daemon(&self) -> Option<Arc<Daemon>> {
        self.me.get()?.upgrade()
    }

    pub(crate) fn shell(&self) -> Shell {
        self.shell.get().cloned().unwrap_or_else(Shell::user)
    }

    /// Unit tests of the daemon run sessions in this very repository: checks
    /// there would start its own test suite. Only tests that ask get them.
    fn live(&self) -> bool {
        !cfg!(test) || self.shell.get().is_some()
    }

    #[cfg(test)]
    pub(crate) fn use_shell(&self, shell: Shell) {
        let _ = self.shell.set(shell);
    }
}

fn off_key(root: &Path) -> String {
    format!("{OFF_PREFIX}{}", root.display())
}

impl Daemon {
    /// Called once the daemon is in its `Arc`: background runs need it. Runs left
    /// `running` by a previous styrd are closed as interrupted.
    pub(crate) fn checks_attach(self: &Arc<Self>) {
        let _ = self.checks.me.set(Arc::downgrade(self));
        let stale = self.lock().store.running_checks().unwrap_or_default();
        for mut run in stale {
            run.brief.state = ChecksState::Error;
            run.brief.summary = "stopped: Styrman restarted".into();
            if let Err(e) = self.lock().store.save_checks_run(&run, None) {
                tracing::warn!("couldn't close an interrupted checks run: {e:#}");
                continue;
            }
            if let Some(s) = &run.session
                && let Ok(Some(rec)) = self.lock().store.session(s)
            {
                let _ = self.ingest(
                    &SessionUpdate::for_native(rec.native),
                    EventSource::Daemon,
                    vec![EventKind::Checks { brief: run.brief }],
                );
            }
        }
    }

    /// A shared session's turn began: note how its repository looks, to tell
    /// at its end whether the turn changed anything. A turn that's already
    /// noted (a second prompt mid-turn, an interrupted turn going on) keeps
    /// its first snapshot.
    pub(crate) fn checks_turn_started(&self, rec: &SessionRecord) {
        if !self.checks.live() {
            return;
        }
        let Some(cwd) = rec.cwd.clone() else { return };
        {
            let mut st = self.checks.state();
            if st.starts.contains_key(&rec.id) {
                return;
            }
            st.starts.insert(rec.id.clone(), Start::Pending);
        }
        let Some(me) = self.checks.daemon() else {
            self.checks.state().starts.remove(&rec.id);
            return;
        };
        let id = rec.id.clone();
        std::thread::spawn(move || {
            let fp = repo_root(&cwd).and_then(|root| fingerprint(&root));
            let mut st = me.checks.state();
            if st.starts.get(&id) == Some(&Start::Pending) {
                st.starts.insert(id, Start::Ready(fp));
            }
        });
    }

    /// A shared session's turn ended normally (event `seq`): if it changed its
    /// repository, run the checks there.
    pub(crate) fn checks_turn_ended(&self, rec: &SessionRecord, seq: u64) {
        if !self.checks.live() {
            return;
        }
        let Some(cwd) = rec.cwd.clone() else { return };
        let Some(me) = self.checks.daemon() else {
            return;
        };
        // A recurring job's run checks its worktree itself when it ends.
        if self
            .lock()
            .store
            .job_run_for_session(rec.id.as_str())
            .ok()
            .flatten()
            .is_some()
        {
            self.checks.state().starts.remove(&rec.id);
            return;
        }
        if !self.checks.state().starts.contains_key(&rec.id) {
            return; // a turn we didn't see begin (styrd started mid-turn)
        }
        let job = Job {
            session: Some(rec.id.clone()),
            native: Some(rec.native.clone()),
            turn_seq: Some(seq),
        };
        std::thread::spawn(move || {
            let session = job.session.clone().expect("a turn's job has a session");
            // Its start's snapshot may still be in the making.
            let waited = Instant::now();
            let before = loop {
                let mut st = me.checks.state();
                match st.starts.remove(&session) {
                    Some(Start::Ready(fp)) => break fp,
                    Some(Start::Pending) if waited.elapsed() < START_WAIT => {
                        st.starts.insert(session.clone(), Start::Pending);
                    }
                    _ => return,
                }
                drop(st);
                std::thread::sleep(Duration::from_millis(100));
            };
            let Some(before) = before else { return }; // not a repository
            let Some(root) = repo_root(&cwd) else { return };
            if let Err(why) = me.checks_allowed(&root) {
                tracing::debug!(root = %root.display(), "no checks: {why}");
                return;
            }
            if fingerprint(&root).is_none_or(|after| after == before) {
                return; // the turn changed nothing
            }
            let plan = plan_for(&root);
            if plan.config_off || plan.commands.is_empty() {
                return;
            }
            if me.checks.state().repos.admit(&root, job.clone()) == Admit::Queued {
                return;
            }
            me.checks_loop(&root, job);
        });
    }

    /// Whether checks may run in `root` (personal mode, not turned off).
    fn checks_allowed(&self, root: &Path) -> std::result::Result<(), String> {
        let g = self.lock();
        // Team mode: other people's sessions run on this Mac; keep it personal for now.
        if g.store.team_mode().ok() != Some(crate::policy::Mode::Personal) {
            return Err("team mode".into());
        }
        if g.store.meta(&off_key(root)).ok().flatten().is_some() {
            return Err("turned off here (styr checks on)".into());
        }
        Ok(())
    }

    /// Run `job` and then whatever turns ended meanwhile asked for.
    fn checks_loop(self: &Arc<Self>, root: &Path, mut job: Job) -> ChecksRun {
        loop {
            // Read again each time: the checks file may have just changed.
            let plan = plan_for(root);
            let run = self.checks_run_once(root, &plan, &job);
            match self.checks.state().repos.finished(root) {
                Some(next) => job = next,
                None => return run,
            }
        }
    }

    fn checks_run_once(self: &Arc<Self>, root: &Path, plan: &Plan, job: &Job) -> ChecksRun {
        let mut run = ChecksRun {
            brief: ChecksBrief {
                run: ulid::Ulid::generate().to_string().to_lowercase(),
                state: ChecksState::Running,
                summary: summarize(ChecksState::Running, None, None, None, 0),
                passed: None,
                failed: None,
                started_ms: now_ms(),
                duration_ms: None,
                inferred: plan.source == Some(PlanSource::Inferred),
            },
            session: job.session.clone(),
            root: root.to_owned(),
            commands: plan.commands.clone(),
            output: String::new(),
            truncated: false,
        };
        self.checks_publish(&run, job);
        let out = if plan.commands.is_empty() {
            let mut tail = Tail::new(MAX_LINES);
            tail.push(plan.note.as_deref().unwrap_or("nothing to run"));
            Outcome {
                state: ChecksState::Error,
                tail,
                tally: Tally::default(),
                failing: None,
                duration: Duration::ZERO,
            }
        } else {
            execute(
                root,
                &plan.commands,
                Duration::from_secs(plan.timeout_secs),
                &self.checks.shell(),
            )
        };
        let (passed, failed) = out.tally.counts();
        let b = &mut run.brief;
        b.state = out.state;
        b.passed = passed;
        b.failed = failed;
        b.duration_ms = Some(out.duration.as_millis() as u64);
        b.summary = summarize(
            out.state,
            passed,
            failed,
            out.failing.as_ref(),
            plan.timeout_secs,
        );
        run.output = out.tail.text();
        run.truncated = out.tail.truncated();
        self.checks_publish(&run, job);
        self.checks_send_back(&run, &out.tail);
        run
    }

    /// Keep the run and show it in its session.
    fn checks_publish(&self, run: &ChecksRun, job: &Job) {
        if let Err(e) = self.lock().store.save_checks_run(run, job.turn_seq) {
            tracing::warn!("couldn't save a checks run: {e:#}");
        }
        if let Some(native) = &job.native
            && let Err(e) = self.ingest(
                &SessionUpdate::for_native(native.clone()),
                EventSource::Daemon,
                vec![EventKind::Checks {
                    brief: run.brief.clone(),
                }],
            )
        {
            tracing::warn!("couldn't show a checks run: {e:#}");
        }
    }

    /// With `styr checks send-back on`: tell the agent its checks fail (at most
    /// [`MAX_SEND_BACKS`] times in a row per session, so it can't loop forever).
    fn checks_send_back(&self, run: &ChecksRun, tail: &Tail) {
        let Some(session) = &run.session else { return };
        if !run.brief.state.is_bad() {
            self.checks.state().send_backs.remove(session);
            return;
        }
        let on = self
            .lock()
            .store
            .meta(SEND_BACK_KEY)
            .ok()
            .flatten()
            .as_deref()
            == Some("on");
        if !on {
            return;
        }
        {
            let mut st = self.checks.state();
            let n = st.send_backs.entry(session.clone()).or_default();
            if *n >= MAX_SEND_BACKS {
                return;
            }
            *n += 1;
        }
        let text = format!(
            "Styrman ran this project's checks after your last turn and they fail: {}.\n\
             The end of the output:\n```\n{}\n```\nPlease fix this.",
            run.brief.summary,
            tail.last(40)
        );
        if let Err(e) = self.send_prompt(session, &text, "checks".into(), None) {
            tracing::warn!(%session, "couldn't send the failing checks back: {e:#}");
        }
    }

    /// The session's latest run, for its summary.
    pub(crate) fn checks_brief(&self, session: &SessionId) -> Option<ChecksBrief> {
        self.lock()
            .store
            .latest_checks_of_session(session)
            .ok()
            .flatten()
    }

    /// A run's output, for the phone (only a shared session's own runs).
    pub fn checks_output(&self, session: &SessionId, run: &str) -> Result<ChecksRun> {
        anyhow::ensure!(
            self.summary(session)?.is_some_and(|s| s.shared),
            "no such run"
        );
        self.lock()
            .store
            .checks_run(run)?
            .filter(|r| r.session.as_ref() == Some(session))
            .context("no such run")
    }

    /// Run a session's checks now (the phone's "Run again"), whatever changed.
    pub fn checks_rerun(&self, session: &SessionId) -> Result<()> {
        let rec = self
            .lock()
            .store
            .session(session)?
            .context("no such session")?;
        anyhow::ensure!(rec.shared, "no such session");
        let cwd = rec.cwd.clone().context("this session has no folder")?;
        let root = repo_root(&cwd).context("this session's folder isn't a git repository")?;
        self.checks_allowed(&root).map_err(|e| anyhow::anyhow!(e))?;
        let me = self.checks.daemon().context("styrd is starting")?;
        let job = Job {
            session: Some(rec.id.clone()),
            native: Some(rec.native.clone()),
            turn_seq: None,
        };
        if me.checks.state().repos.admit(&root, job.clone()) == Admit::Run {
            std::thread::spawn(move || {
                me.checks_loop(&root, job);
            });
        }
        Ok(())
    }

    /// `styr checks [run|on|off|send-back]` for the repository holding `folder`.
    /// `Run` waits for the result.
    pub fn checks_command(
        &self,
        folder: &Path,
        action: ChecksAction,
        launch_id: Option<&str>,
    ) -> Result<ChecksReport> {
        let root = repo_root(folder);
        match (&root, action) {
            (_, ChecksAction::SendBackOn | ChecksAction::SendBackOff) => {
                let on = action == ChecksAction::SendBackOn;
                self.lock()
                    .store
                    .set_meta(SEND_BACK_KEY, if on { "on" } else { "" })?;
            }
            (None, ChecksAction::Show) => {}
            (None, _) => anyhow::bail!("{} isn't in a git repository", folder.display()),
            (Some(r), ChecksAction::Off) => self.lock().store.set_meta(&off_key(r), "1")?,
            (Some(r), ChecksAction::On) => self.lock().store.delete_meta(&off_key(r))?,
            (Some(r), ChecksAction::Run) => {
                let plan = plan_for(r);
                anyhow::ensure!(
                    !plan.commands.is_empty(),
                    "{}",
                    plan.note.unwrap_or_else(|| "nothing to run here".into())
                );
                let me = self.checks.daemon().context("styrd is starting")?;
                let rec = launch_id
                    .and_then(|l| self.session_of_launch(l))
                    .and_then(|s| self.lock().store.session(&s.id).ok().flatten())
                    .filter(|rec| rec.shared);
                let job = Job {
                    session: rec.as_ref().map(|r| r.id.clone()),
                    native: rec.map(|r| r.native),
                    turn_seq: None,
                };
                let queued = me.checks.state().repos.admit(r, job.clone()) == Admit::Queued;
                if queued {
                    let mut report = self.checks_report(folder, Some(r))?;
                    report.note = Some(
                        "checks are running here already; they'll run once more when done".into(),
                    );
                    return Ok(report);
                }
                me.checks_loop(r, job);
            }
            (Some(_), ChecksAction::Show) => {}
        }
        self.checks_report(folder, root.as_deref())
    }

    fn checks_report(&self, folder: &Path, root: Option<&Path>) -> Result<ChecksReport> {
        let send_back = self.lock().store.meta(SEND_BACK_KEY)?.as_deref() == Some("on");
        let Some(root) = root else {
            return Ok(ChecksReport {
                root: None,
                commands: vec![],
                source: None,
                timeout_secs: DEFAULT_TIMEOUT_SECS,
                enabled: false,
                note: Some(format!("{} isn't in a git repository", folder.display())),
                send_back,
                running: false,
                last: None,
            });
        };
        let plan = plan_for(root);
        let allowed = self.checks_allowed(root);
        let enabled = allowed.is_ok() && !plan.config_off && !plan.commands.is_empty();
        let note = match (&allowed, plan.config_off) {
            (Err(why), _) => Some(format!("off: {why}")),
            (_, true) => Some(format!("off: {CONFIG_PATH} says enabled = false")),
            _ => plan.note.clone(),
        };
        Ok(ChecksReport {
            root: Some(root.to_owned()),
            commands: plan.commands,
            source: plan.source,
            timeout_secs: plan.timeout_secs,
            enabled,
            note,
            send_back,
            running: self.checks.state().repos.running(root),
            last: self.lock().store.latest_checks_of_root(root)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_with_checks_timeout_and_comments() {
        let cfg = parse_config(
            r#"
# what Styrman runs after a turn
enabled = true
timeout = "15m"   # generous

[[check]]
name = "build"
run = "cargo build --workspace"

[[check]]
run = 'cargo test -q --workspace --exclude styr # not a comment'
"#,
        )
        .unwrap();
        assert_eq!(cfg.enabled, Some(true));
        assert_eq!(cfg.timeout_secs, Some(900));
        assert_eq!(
            cfg.checks,
            vec![
                CheckCommand {
                    name: "build".into(),
                    run: "cargo build --workspace".into()
                },
                CheckCommand {
                    name: "tests".into(),
                    run: "cargo test -q --workspace --exclude styr # not a comment".into()
                },
            ]
        );
        assert_eq!(
            parse_config("timeout = 90\n[[check]]\nrun = \"make \\\"x\\\"\"")
                .unwrap()
                .checks[0]
                .run,
            "make \"x\""
        );
        assert_eq!(
            parse_config("enabled = false").unwrap().enabled,
            Some(false)
        );
    }

    #[test]
    fn config_errors_say_where() {
        assert!(parse_config("[checks]\n").unwrap_err().contains("line 1"));
        assert!(
            parse_config("timeout = soon")
                .unwrap_err()
                .contains("line 1")
        );
        assert!(
            parse_config("\n\nnmae = \"x\"")
                .unwrap_err()
                .contains("line 3")
        );
        assert!(
            parse_config("[[check]]\nname = \"x\"")
                .unwrap_err()
                .contains("no run")
        );
        assert!(
            parse_config("[[check]]\nrun = \"open")
                .unwrap_err()
                .contains("unterminated")
        );
        assert!(parse_config("timeout = \"0m\"").is_err());
    }

    fn files(list: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (name, text) in list {
            let p = dir.path().join(name);
            if let Some(parent) = p.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            if name.ends_with('/') {
                std::fs::create_dir_all(&p).unwrap();
            } else {
                std::fs::write(p, text).unwrap();
            }
        }
        dir
    }

    fn runs(dir: &tempfile::TempDir) -> Vec<String> {
        infer(dir.path()).into_iter().map(|c| c.run).collect()
    }

    #[test]
    fn infers_each_projects_test_command() {
        assert_eq!(
            runs(&files(&[("Cargo.toml", "[package]\nname = \"x\"")])),
            ["cargo test -q"]
        );
        assert_eq!(
            runs(&files(&[("Cargo.toml", "[workspace]\nmembers = []")])),
            ["cargo test -q --workspace"]
        );
        let pkg = r#"{"scripts": {"test": "jest"}}"#;
        assert_eq!(
            runs(&files(&[("package.json", pkg), ("node_modules/", "")])),
            ["npm test --silent"]
        );
        assert_eq!(
            runs(&files(&[
                ("package.json", pkg),
                ("node_modules/", ""),
                ("pnpm-lock.yaml", "")
            ])),
            ["pnpm test --silent"]
        );
        assert_eq!(
            runs(&files(&[("pyproject.toml", "[tool.pytest.ini_options]")])),
            ["pytest -q"]
        );
        assert_eq!(runs(&files(&[("go.mod", "module x")])), ["go test ./..."]);
        assert_eq!(
            runs(&files(&[
                ("Makefile", "build:\n\tcc x.c\ntest: build\n\t./t"),
                ("Cargo.toml", "")
            ])),
            ["make test"]
        );
    }

    #[test]
    fn inference_is_conservative() {
        // npm's placeholder, no installed modules, no test script, no pytest.
        let placeholder = r#"{"scripts": {"test": "echo \"Error: no test specified\" && exit 1"}}"#;
        assert!(
            runs(&files(&[
                ("package.json", placeholder),
                ("node_modules/", "")
            ]))
            .is_empty()
        );
        assert!(
            runs(&files(&[(
                "package.json",
                r#"{"scripts":{"test":"jest"}}"#
            )]))
            .is_empty()
        );
        assert!(
            runs(&files(&[
                ("package.json", r#"{"scripts":{}}"#),
                ("node_modules/", "")
            ]))
            .is_empty()
        );
        assert!(runs(&files(&[("pyproject.toml", "[project]\nname='x'")])).is_empty());
        assert!(runs(&files(&[("Makefile", "all:\n\tcc x.c")])).is_empty());
        assert!(runs(&files(&[("README.md", "hi")])).is_empty());
    }

    #[test]
    fn several_kinds_get_told_apart() {
        let dir = files(&[("Cargo.toml", ""), ("go.mod", "module x")]);
        let names: Vec<String> = infer(dir.path()).into_iter().map(|c| c.name).collect();
        assert_eq!(names, ["tests (cargo)", "tests (go)"]);
    }

    #[test]
    fn the_checks_file_wins_over_inference() {
        let dir = files(&[
            ("Cargo.toml", ""),
            (
                CONFIG_PATH,
                "timeout = 60\n[[check]]\nname = \"unit\"\nrun = \"cargo test --lib\"",
            ),
        ]);
        let plan = plan_for(dir.path());
        assert_eq!(plan.source, Some(PlanSource::Config));
        assert_eq!(plan.timeout_secs, 60);
        assert_eq!(plan.commands[0].name, "unit");
        let dir = files(&[("Cargo.toml", ""), (CONFIG_PATH, "enabled = false")]);
        assert!(plan_for(dir.path()).config_off);
        let dir = files(&[("Cargo.toml", ""), (CONFIG_PATH, "oops")]);
        let plan = plan_for(dir.path());
        assert!(plan.commands.is_empty());
        assert!(plan.note.unwrap().contains("line 1"));
        let plan = plan_for(files(&[("Cargo.toml", "")]).path());
        assert_eq!(plan.source, Some(PlanSource::Inferred));
        assert!(plan_for(files(&[]).path()).note.is_some());
    }

    #[test]
    fn tail_keeps_the_last_lines_without_colour() {
        let mut t = Tail::new(3);
        for i in 0..5 {
            t.push(&format!("\u{1b}[32mline {i}\u{1b}[0m\r\n"));
        }
        assert_eq!(t.text(), "line 2\nline 3\nline 4");
        assert!(t.truncated());
        assert_eq!(t.last(2), "line 3\nline 4");
        let mut t = Tail::new(3);
        t.push(&"x".repeat(5000));
        assert_eq!(t.text().chars().count(), MAX_LINE_CHARS + 1);
        assert!(!t.truncated());
        assert_eq!(strip_ansi("\u{1b}]0;title\u{7}ok"), "ok");
    }

    fn tally(lines: &str) -> (Option<u32>, Option<u32>) {
        let mut t = Tally::default();
        lines.lines().for_each(|l| t.feed(l));
        t.counts()
    }

    #[test]
    fn counts_cargo_tests_over_crates() {
        let out = "running 12 tests\n\
            test result: ok. 12 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n\
            running 5 tests\n\
            test result: FAILED. 3 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out\n";
        assert_eq!(tally(out), (Some(15), Some(2)));
    }

    #[test]
    fn counts_pytest_jest_and_go() {
        assert_eq!(
            tally("..F.\n==== 3 failed, 211 passed, 2 skipped in 3.21s ===="),
            (Some(211), Some(3))
        );
        assert_eq!(tally("214 passed in 0.52s"), (Some(214), Some(0)));
        assert_eq!(
            tally("== 1 passed, 2 errors in 0.40s =="),
            (Some(1), Some(2))
        );
        assert_eq!(
            tally("Tests:       3 failed, 211 passed, 214 total"),
            (Some(211), Some(3))
        );
        assert_eq!(
            tally("--- FAIL: TestA (0.00s)\n--- FAIL: TestB (0.00s)\nFAIL\tx\t0.1s"),
            (Some(0), Some(2))
        );
        assert_eq!(tally("Compiling x\nFinished"), (None, None));
        // A sentence about tests isn't a summary.
        assert_eq!(tally("all tests passed in the end"), (None, None));
    }

    #[test]
    fn summaries_read_like_the_row() {
        use ChecksState::*;
        assert_eq!(
            summarize(Passed, Some(214), Some(0), None, 600),
            "214 tests pass"
        );
        assert_eq!(summarize(Passed, Some(1), None, None, 600), "1 test passes");
        assert_eq!(summarize(Passed, None, None, None, 600), "checks pass");
        assert_eq!(
            summarize(Failed, Some(211), Some(3), None, 600),
            "3 failing"
        );
        let build = ("build".to_owned(), Some(101));
        assert_eq!(
            summarize(Failed, None, None, Some(&build), 600),
            "build failed (exit 101)"
        );
        assert_eq!(
            summarize(TimedOut, None, None, Some(&build), 600),
            "build ran past 10 min"
        );
        assert_eq!(
            summarize(TimedOut, None, None, None, 90),
            "checks ran past 90 s"
        );
    }

    #[test]
    fn debounce_runs_once_more_for_turns_ending_meanwhile() {
        let mut r = Repos::default();
        let root = Path::new("/repo");
        let job = |seq| Job {
            session: Some(SessionId::from("s")),
            native: None,
            turn_seq: Some(seq),
        };
        assert_eq!(r.admit(root, job(1)), Admit::Run);
        assert!(r.running(root));
        // Two more turns end while it runs: one more run, for the latest.
        assert_eq!(r.admit(root, job(2)), Admit::Queued);
        assert_eq!(r.admit(root, job(3)), Admit::Queued);
        // Another repository isn't held up.
        assert_eq!(r.admit(Path::new("/other"), job(9)), Admit::Run);
        assert_eq!(r.finished(root), Some(job(3)));
        assert!(r.running(root));
        assert_eq!(r.finished(root), None);
        assert!(!r.running(root));
        assert_eq!(r.admit(root, job(4)), Admit::Run);
    }

    fn sh() -> Shell {
        Shell {
            program: "/bin/sh".into(),
            login: false,
            nice: true,
            ..Default::default()
        }
    }

    fn cmd(name: &str, run: &str) -> CheckCommand {
        CheckCommand {
            name: name.into(),
            run: run.into(),
        }
    }

    #[test]
    fn execute_passes_fails_and_stops_at_the_first_failure() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("marker"), "here").unwrap();
        let out = execute(
            dir.path(),
            &[
                cmd("build", "cat marker; echo oops >&2"),
                cmd("tests", "echo 'test result: ok. 4 passed; 0 failed;'"),
            ],
            Duration::from_secs(20),
            &sh(),
        );
        assert_eq!(out.state, ChecksState::Passed);
        assert_eq!(out.tally.counts(), (Some(4), Some(0)));
        let text = out.tail.text();
        assert!(text.contains("$ cat marker") && text.contains("here") && text.contains("oops"));

        let out = execute(
            dir.path(),
            &[cmd("build", "exit 3"), cmd("tests", "echo never")],
            Duration::from_secs(20),
            &sh(),
        );
        assert_eq!(out.state, ChecksState::Failed);
        assert_eq!(out.failing, Some(("build".into(), Some(3))));
        assert!(!out.tail.text().contains("never"));
    }

    #[test]
    fn execute_stops_everything_at_the_time_limit() {
        let dir = tempfile::tempdir().unwrap();
        let started = Instant::now();
        // A child of the shell holding the pipe open must not keep us waiting.
        let out = execute(
            dir.path(),
            &[cmd("tests", "echo started; sleep 30 & sleep 30")],
            Duration::from_secs(1),
            &sh(),
        );
        assert_eq!(out.state, ChecksState::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(out.tail.text().contains("started"));
    }

    #[test]
    fn execute_keeps_styrmans_variables_out() {
        let dir = tempfile::tempdir().unwrap();
        // SAFETY: test-only; no other test reads this variable.
        unsafe { std::env::set_var("STYR_CHECKS_TEST_SECRET", "x") };
        let out = execute(
            dir.path(),
            &[cmd(
                "env",
                "echo \"[${STYR_CHECKS_TEST_SECRET:-gone}] $CI\"",
            )],
            Duration::from_secs(20),
            &sh(),
        );
        assert!(
            out.tail.text().contains("[gone] true"),
            "{}",
            out.tail.text()
        );
    }

    fn wait_for_checks(
        d: &Daemon,
        id: &SessionId,
        done: impl Fn(&[ChecksBrief]) -> bool,
    ) -> Vec<ChecksBrief> {
        let started = Instant::now();
        loop {
            let briefs: Vec<ChecksBrief> = d
                .lock()
                .store
                .events_since(id, 0, 1000)
                .unwrap()
                .into_iter()
                .filter_map(|e| match e.kind {
                    EventKind::Checks { brief } => Some(brief),
                    _ => None,
                })
                .collect();
            if done(&briefs) || started.elapsed() > Duration::from_secs(20) {
                return briefs;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn a_turn_that_changes_the_repo_gets_checked() {
        use crate::store::Store;
        use styr_core::event::{Origin, TurnEndReason};
        use styr_core::ids::AgentKind;

        let repo = tempfile::tempdir().unwrap();
        let root = repo.path();
        git(root, &["init", "-q"]);
        std::fs::create_dir(root.join(".styrman")).unwrap();
        std::fs::write(
            root.join(CONFIG_PATH),
            "[[check]]\nname = \"tests\"\nrun = \"echo 'test result: FAILED. 5 passed; 2 failed;'; test ! -f broken\"\n",
        )
        .unwrap();
        std::fs::write(root.join("broken"), "").unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-qm", "init"]);

        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        d.checks.use_shell(sh());
        let native = NativeSessionRef::new(AgentKind::Claude, "checked");
        let update = SessionUpdate {
            cwd: Some(root.to_owned()),
            ..SessionUpdate::for_native(native.clone())
        };
        d.ingest(&update, EventSource::Daemon, vec![]).unwrap();
        let id = d.set_sharing(&native, true).unwrap();
        let turn = |d: &Daemon| {
            d.ingest(
                &update,
                EventSource::Hook,
                vec![EventKind::UserMessage {
                    text: "fix it".into(),
                    origin: Origin::Terminal,
                    prompt_id: None,
                }],
            )
            .unwrap();
            // Its start snapshot is taken in the background.
            let t = Instant::now();
            while d.checks.state().starts.get(&id) == Some(&Start::Pending)
                && t.elapsed() < Duration::from_secs(10)
            {
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        let end = |d: &Daemon| {
            d.ingest(
                &update,
                EventSource::Hook,
                vec![EventKind::TurnEnded {
                    turn: None,
                    reason: TurnEndReason::EndTurn,
                    last_message: Some("Done.".into()),
                }],
            )
            .unwrap();
        };

        // A turn that changes nothing: no checks.
        turn(&d);
        end(&d);
        std::thread::sleep(Duration::from_millis(500));
        assert!(wait_for_checks(&d, &id, |_| true).is_empty());

        // A turn that edits a file: running, then the failure.
        turn(&d);
        std::fs::write(root.join("lib.txt"), "changed").unwrap();
        end(&d);
        let briefs = wait_for_checks(&d, &id, |b| b.len() >= 2);
        assert_eq!(briefs.len(), 2, "{briefs:?}");
        assert_eq!(briefs[0].state, ChecksState::Running);
        assert_eq!(briefs[1].state, ChecksState::Failed);
        assert_eq!(briefs[1].run, briefs[0].run);
        assert_eq!(briefs[1].summary, "2 failing");
        assert_eq!((briefs[1].passed, briefs[1].failed), (Some(5), Some(2)));
        assert!(!briefs[1].inferred);
        let summary = d.summary(&id).unwrap().unwrap();
        assert_eq!(
            summary.checks.as_ref().map(|c| c.state),
            Some(ChecksState::Failed)
        );
        let run = d.checks_output(&id, &briefs[1].run).unwrap();
        assert!(run.output.contains("$ echo"), "{}", run.output);
        assert!(
            d.checks_output(&SessionId::from("other"), &briefs[1].run)
                .is_err()
        );

        // Fixed: passes.
        turn(&d);
        std::fs::remove_file(root.join("broken")).unwrap();
        end(&d);
        let briefs = wait_for_checks(&d, &id, |b| b.len() >= 4);
        assert_eq!(briefs[3].state, ChecksState::Passed, "{briefs:?}");

        // Turned off for the repository: a changing turn runs nothing.
        let report = d.checks_command(root, ChecksAction::Off, None).unwrap();
        assert!(!report.enabled);
        assert_eq!(
            report.last.map(|l| l.brief.state),
            Some(ChecksState::Passed)
        );
        turn(&d);
        std::fs::write(root.join("lib.txt"), "again").unwrap();
        end(&d);
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(wait_for_checks(&d, &id, |_| true).len(), 4);
        let report = d.checks_command(root, ChecksAction::On, None).unwrap();
        assert!(report.enabled);
        assert_eq!(report.commands[0].name, "tests");

        // By hand (`styr checks run`), outside any session.
        let report = d.checks_command(root, ChecksAction::Run, None).unwrap();
        let last = report.last.unwrap();
        assert_eq!(last.brief.state, ChecksState::Passed);
        assert_eq!(last.session, None);
    }

    fn git(dir: &Path, args: &[&str]) {
        let ok = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "git {args:?}");
    }

    #[test]
    fn fingerprint_sees_edits_new_files_and_commits() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "-q"]);
        std::fs::write(root.join("a.txt"), "one").unwrap();
        let empty = fingerprint(root).unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-qm", "a"]);
        let clean = fingerprint(root).unwrap();
        assert_ne!(empty, clean);
        assert_eq!(fingerprint(root).unwrap(), clean, "reading changes nothing");
        std::fs::write(root.join("a.txt"), "two").unwrap();
        let edited = fingerprint(root).unwrap();
        assert_ne!(edited, clean);
        std::fs::write(root.join("b.txt"), "new").unwrap();
        assert_ne!(fingerprint(root).unwrap(), edited);
        // Ignored files (build output) don't count.
        std::fs::write(root.join(".gitignore"), "target/\n").unwrap();
        let with_ignore = fingerprint(root).unwrap();
        std::fs::create_dir(root.join("target")).unwrap();
        std::fs::write(root.join("target/out"), "bin").unwrap();
        assert_eq!(fingerprint(root).unwrap(), with_ignore);
        let canonical = std::fs::canonicalize(root).unwrap();
        assert_eq!(repo_root(&root.join("target")).unwrap(), canonical);
        assert!(repo_root(Path::new("/")).is_none());
    }
}
