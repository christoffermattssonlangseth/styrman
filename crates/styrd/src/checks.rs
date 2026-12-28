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
//!   Runs of different repositories (worktrees too) wait for each other: one
//!   run at a time on the whole Mac, with cargo held to [`CARGO_JOBS`] jobs.
//! - How: in the repository's root, in the user's login shell (their PATH, as in
//!   a terminal) under `nice`, in a process group cleaned up when each command
//!   finishes or hits the time limit. Only the last [`MAX_LINES`] lines are kept.
//! - Result: a `checks` event in the session (running, then the result), a row
//!   in the store with the output, the session summary's `checks`, and the
//!   morning brief. Optionally (`styr checks send-back on`) a failure goes back
//!   to the agent as a message.

use super::Daemon;
use crate::store::SessionRecord;
use crate::store::checks_store::StoredChecksRun;
use crate::workload::Ticket;
use anyhow::{Context, Result};
use regex::Regex;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, LazyLock, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};
use styr_core::checks::{
    CONFIG_PATH, CheckCommand, ChecksAction, ChecksBrief, ChecksFailure, ChecksFreshness,
    ChecksReport, ChecksRun, ChecksState, PlanSource,
};
use styr_core::event::{EventKind, EventSource, now_ms};
use styr_core::ids::{NativeSessionRef, SessionId};
use styr_core::ipc::SessionUpdate;
use styr_core::jobs::JobChecks;
use styr_core::workload::WorkloadKind;

/// Time limit for all of a run's commands together, unless the checks file says.
pub const DEFAULT_TIMEOUT_SECS: u64 = 600;
/// Lines of output kept per run (the end of it, where the failures are).
pub const MAX_LINES: usize = 200;
/// A longer line is cut (minified bundles, base64 blobs).
const MAX_LINE_CHARS: usize = 1000;
const MAX_LINE_BYTES: usize = 4 * MAX_LINE_CHARS;
const MAX_UNTRACKED_FILES: usize = 5000;
const COMPLETE_AT_LIMIT_PREFIX: &str = "complete:";
const OUTPUT_CHUNK: usize = 8192;
const OUTPUT_POLL: Duration = Duration::from_millis(50);
const STOP_GRACE: Duration = Duration::from_secs(2);
/// Store meta key prefix: checks turned off for the repository after it.
const OFF_PREFIX: &str = "checks.off:";
/// Store meta key: send a failure back to the agent ("on"); off when absent.
pub const SEND_BACK_KEY: &str = "checks.send_back";
/// Failures sent back to the same session in a row before it stops (no loops).
const MAX_SEND_BACKS: u32 = 2;
const GIT_TIMEOUT: Duration = Duration::from_secs(30);
// Leave time to return the run even if a large checkout exceeds the app's wait.
const FRESHNESS_WAIT: Duration = Duration::from_secs(10);
const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

// ---------------------------------------------------------------- config file

use styr_core::checks::parse_config;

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
    /// Why an otherwise valid plan has nothing to run.
    pub note: Option<String>,
    config_error: Option<String>,
}

impl Plan {
    fn error(error: String) -> Self {
        Self {
            commands: vec![],
            source: Some(PlanSource::Config),
            timeout_secs: DEFAULT_TIMEOUT_SECS,
            config_off: false,
            note: None,
            config_error: Some(error),
        }
    }

    fn diagnostic(&self) -> Option<&str> {
        self.config_error.as_deref().or(self.note.as_deref())
    }

    pub(super) fn config_verdict(&self) -> Option<JobChecks> {
        self.config_error.as_ref().map(|message| JobChecks {
            state: ChecksState::Error,
            summary: message.clone(),
        })
    }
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
                config_error: None,
            },
            Err(e) => Plan::error(format!("{CONFIG_PATH}: {e}")),
        },
        // A dangling symlink returns NotFound when followed, even though
        // the repository has an explicit checks config entry.
        Err(e)
            if e.kind() == io::ErrorKind::NotFound
                && std::fs::symlink_metadata(&path)
                    .is_err_and(|e| e.kind() == io::ErrorKind::NotFound) =>
        {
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
                config_error: None,
            }
        }
        Err(e) => Plan::error(format!("couldn't read {CONFIG_PATH}: {e}")),
    }
}

// --------------------------------------------------------- output and summary

/// The last [`MAX_LINES`] lines of output.
#[derive(Debug, Default)]
pub struct Tail {
    diagnostic: DiagnosticScan,
    lines: VecDeque<String>,
    dropped: usize,
    cap: usize,
}

impl Tail {
    pub fn new(cap: usize) -> Self {
        Self {
            diagnostic: DiagnosticScan::default(),
            lines: VecDeque::new(),
            dropped: 0,
            cap,
        }
    }

    pub fn push(&mut self, line: &str) {
        self.push_line(line, false, false);
    }

    fn push_line(&mut self, line: &str, mut clipped: bool, from_command: bool) {
        let mut line = strip_ansi(line.trim_end_matches(['\r', '\n']));
        if line.chars().count() > MAX_LINE_CHARS {
            line = line.chars().take(MAX_LINE_CHARS).collect();
            clipped = true;
        }
        if clipped {
            line.push('…');
        }
        if from_command {
            self.diagnostic.feed(&line, clipped);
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

#[derive(Debug)]
enum FailureDiagnostic {
    Error {
        line: String,
        file: Option<String>,
        awaiting_file: bool,
        inline_file: bool,
    },
    RustTest {
        name: String,
        in_section: bool,
        panic_site: Option<String>,
        detail: Option<String>,
    },
    GoTest {
        name: String,
        reading_detail: bool,
        detail: Option<String>,
        package: Option<String>,
    },
    Pytest {
        name: String,
        detail: String,
    },
}

#[derive(Debug, Default)]
struct DiagnosticScan {
    first: Option<FailureDiagnostic>,
    tally: Tally,
    // Verbose Go tests can print the assertion before the FAIL marker.
    go_running: Option<(String, Option<String>)>,
}

static SOURCE_LOCATION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(.+?):\d+(?::\d+)?:?$").unwrap());

fn go_test_detail(line: &str) -> bool {
    static GO_DETAIL: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^.+?\.go:\d+:\s+\S").unwrap());
    GO_DETAIL.is_match(line) || line.starts_with("panic: ")
}

impl DiagnosticScan {
    fn feed(&mut self, line: &str, clipped: bool) {
        let line = line.trim();
        if !clipped {
            self.tally.feed(line);
        }
        if line.is_empty() {
            return;
        }
        match self.first.as_mut() {
            Some(FailureDiagnostic::Error {
                file,
                awaiting_file,
                ..
            }) if *awaiting_file => {
                *awaiting_file = false;
                if !clipped
                    && let Some(location) = line.strip_prefix("-->").map(str::trim)
                    && let Some(parts) = SOURCE_LOCATION.captures(location)
                {
                    *file = Some(parts[1].to_owned());
                }
            }
            Some(FailureDiagnostic::RustTest {
                name,
                in_section,
                panic_site,
                detail,
            }) if detail.is_none() => {
                if let Some(section) = line.strip_prefix("---- ") {
                    *in_section = section
                        .strip_suffix(" stdout ----")
                        .is_some_and(|test| test == name);
                    *panic_site = None;
                } else if !clipped
                    && let Some((thread, panic)) = line.split_once(" panicked at ")
                    && (*in_section
                        || thread
                            .strip_prefix("thread '")
                            .and_then(|s| s.split_once('\''))
                            .is_some_and(|(thread, _)| thread == name))
                {
                    if SOURCE_LOCATION.is_match(panic) {
                        *panic_site = Some(panic.to_owned());
                    } else {
                        *detail = Some(panic.to_owned());
                    }
                } else if let Some(site) = panic_site.take() {
                    if !clipped && !line.starts_with("note: ") {
                        *detail = Some(format!("{site} {line}"));
                    }
                } else if *in_section && !clipped && line.starts_with("assertion ") {
                    *detail = Some(line.to_owned());
                }
            }
            Some(FailureDiagnostic::GoTest {
                reading_detail,
                detail,
                package,
                ..
            }) if package.is_none() => {
                if let Some(name) = line
                    .strip_prefix("FAIL")
                    .filter(|rest| rest.starts_with(char::is_whitespace))
                    .and_then(|rest| rest.split_whitespace().next())
                {
                    *package = (!clipped).then(|| name.to_owned());
                } else if line.starts_with("--- FAIL:") || line.starts_with("=== RUN") {
                    *reading_detail = false;
                } else if *reading_detail && detail.is_none() && !clipped && go_test_detail(line) {
                    *detail = Some(line.to_owned());
                }
            }
            Some(_) => {}
            None if !clipped => self.start(line),
            None => {}
        }
    }

    fn start(&mut self, line: &str) {
        static RUST_TEST: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"^(?:test (.+?) \.\.\. FAILED|[. ]*(\S+) --- FAILED)$").unwrap()
        });
        static ERROR: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?i)^(?:(.+?):\d+(?::\d+)?:\s*)?(?:fatal )?error(?:\[[\w-]+\])?:\s*\S")
                .unwrap()
        });

        self.first = if let Some(test) = RUST_TEST.captures(line) {
            Some(FailureDiagnostic::RustTest {
                name: test
                    .iter()
                    .skip(1)
                    .flatten()
                    .next()
                    .unwrap()
                    .as_str()
                    .to_owned(),
                in_section: false,
                panic_site: None,
                detail: None,
            })
        } else if let Some(name) = line
            .strip_prefix("--- FAIL: ")
            .and_then(|s| s.split_whitespace().next())
        {
            let detail = self
                .go_running
                .take()
                .and_then(|(test, detail)| (test == name).then_some(detail).flatten());
            Some(FailureDiagnostic::GoTest {
                name: name.to_owned(),
                reading_detail: true,
                detail,
                package: None,
            })
        } else if let Some(name) = line.strip_prefix("=== RUN").map(str::trim) {
            self.go_running = Some((name.to_owned(), None));
            None
        } else if let Some((_, detail)) = &mut self.go_running
            && go_test_detail(line)
        {
            detail.get_or_insert_with(|| line.to_owned());
            None
        } else if let Some((name, detail)) = line
            .strip_prefix("FAILED ")
            .and_then(|s| s.split_once(" - "))
            && name.contains("::")
            && !detail.is_empty()
        {
            Some(FailureDiagnostic::Pytest {
                name: name.to_owned(),
                detail: detail.to_owned(),
            })
        } else if let Some(error) = ERROR.captures(line) {
            let file = error.get(1).map(|p| p.as_str().to_owned());
            Some(FailureDiagnostic::Error {
                line: line.to_owned(),
                awaiting_file: file.is_none(),
                inline_file: file.is_some(),
                file,
            })
        } else {
            None
        };
    }
}

impl FailureDiagnostic {
    fn text(self, root: &Path, failed: Option<u32>) -> Option<String> {
        match self {
            Self::Error {
                line,
                file: Some(file),
                inline_file,
                ..
            } => {
                let relative = relative_diagnostic(&file, root);
                // An anonymous temp path cannot distinguish failures in different files.
                if normalize_diagnostic(&relative, root) == "<tmp path>" {
                    return None;
                }
                Some(if inline_file {
                    line
                } else {
                    format!("{line}\n--> {relative}")
                })
            }
            Self::RustTest {
                name,
                detail: Some(detail),
                ..
            }
            | Self::Pytest { name, detail }
                if failed.is_some_and(|n| n > 0) =>
            {
                Some(format!("{name}\n{detail}"))
            }
            Self::GoTest {
                name,
                detail: Some(detail),
                package: Some(package),
                ..
            } if failed.is_some_and(|n| n > 0) => Some(format!("{package}::{name}\n{detail}")),
            _ => None,
        }
    }
}

fn relative_diagnostic(diagnostic: &str, root: &Path) -> String {
    let canonical = root.canonicalize().unwrap_or_else(|_| root.to_owned());
    let mut prefixes = Vec::new();
    for path in [root, &canonical] {
        prefixes.push(format!("{}/", path.display()));
        if let Ok(suffix) = path.strip_prefix("/private/tmp") {
            prefixes.push(format!("{}/", Path::new("/tmp").join(suffix).display()));
        } else if let Ok(suffix) = path.strip_prefix("/tmp") {
            prefixes.push(format!(
                "{}/",
                Path::new("/private/tmp").join(suffix).display()
            ));
        }
    }
    // The short /tmp spelling is also a suffix of the /private/tmp spelling.
    prefixes.sort_unstable_by_key(|prefix| std::cmp::Reverse(prefix.len()));
    prefixes
        .into_iter()
        .fold(diagnostic.to_owned(), |line, prefix| {
            line.replace(&prefix, "")
        })
}

fn normalize_diagnostic(diagnostic: &str, root: &Path) -> String {
    static TEMP_PATH: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(^|[\s"'(<:=\[])/(?:private/)?(?:tmp|var/tmp|var/folders)/[^\s"'<>:,\])]+"#)
            .unwrap()
    });
    static LOCATION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(\.[\w]{1,12}|<tmp path>)(?::\d+){1,2}\b|(?i:\bline) \d+(?:, (?:col|column) \d+)?",
        )
        .unwrap()
    });
    static DURATION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\b\d+(?:\.\d+)?\s*(?:ns|µs|us|ms|s|sec(?:ond)?s?|m|min(?:ute)?s?|h|hours?)\b")
            .unwrap()
    });
    static ADDRESS_OR_HASH: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)\b(?:0x[0-9a-f]+|[0-9a-f]{12,})\b").unwrap());
    let diagnostic = strip_ansi(diagnostic);
    // Keep source paths relative to the checkout so two different files stay distinct.
    let relative = relative_diagnostic(&diagnostic, root);
    let paths = TEMP_PATH.replace_all(&relative, "${1}<tmp path>");
    let locations = LOCATION.replace_all(&paths, "${1}");
    let durations = DURATION.replace_all(&locations, "<duration>");
    let stable = ADDRESS_OR_HASH.replace_all(&durations, |m: &regex::Captures<'_>| {
        let token = &m[0];
        if token.bytes().all(|b| b.is_ascii_digit()) {
            token.to_owned()
        } else {
            "<hex>".to_owned()
        }
    });
    stable.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn failure_key(repo: &Path, command: &str, diagnostic: &str, failed: Option<u32>) -> String {
    let mut hash = Sha256::new();
    for part in [
        repo.as_os_str().as_encoded_bytes(),
        command.as_bytes(),
        diagnostic.as_bytes(),
    ] {
        hash.update((part.len() as u64).to_le_bytes());
        hash.update(part);
    }
    if let Some(failed) = failed {
        hash.update(failed.to_le_bytes());
    }
    hex::encode(hash.finalize())
}

fn checks_failure(
    root: &Path,
    command: String,
    diagnostic: FailureDiagnostic,
    failed: Option<u32>,
) -> Option<ChecksFailure> {
    let diagnostic = diagnostic.text(root, failed)?;
    let normalized = normalize_diagnostic(&diagnostic, root);
    if normalized.is_empty() {
        return None;
    }
    let common = crate::changes::git(
        root,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .ok()?;
    let common = PathBuf::from(common.trim());
    let repo = common.canonicalize().unwrap_or(common);
    let branch = crate::changes::git(root, &["symbolic-ref", "--quiet", "--short", "HEAD"])
        .ok()
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty());
    Some(ChecksFailure {
        key: failure_key(&repo, &command, &normalized, failed),
        diagnostic,
        command: Some(command),
        finished_ms: Some(now_ms()),
        branch,
    })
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
    /// Wait for other runs on this Mac (see [`execute`]). The user's shell does;
    /// tests' own shells don't, so parallel test daemons don't queue.
    pub take_turns: bool,
    /// Run inside this (a night's jail): the program goes after `prefix`, with
    /// `env` set, and `preamble` before each script.
    pub prefix: Vec<String>,
    pub env: Vec<(String, String)>,
    pub preamble: String,
    /// Kept open by everything a command starts, and holding the command's
    /// process id and start time: whoever finds its lock taken after this process
    /// died knows that something is still running, and what (ship/runner.rs).
    pub hold: Option<std::sync::Arc<File>>,
    /// Told each command's process id as it starts (the stuck-run watchdog).
    pub on_start: ProcessSink,
}

/// Where a started command's process id and script go.
#[derive(Clone, Default)]
pub struct ProcessSink(Option<std::sync::Arc<dyn Fn(u32, &str) + Send + Sync>>);

impl ProcessSink {
    pub fn new(sink: impl Fn(u32, &str) + Send + Sync + 'static) -> Self {
        Self(Some(std::sync::Arc::new(sink)))
    }

    fn started(&self, pid: u32, script: &str) {
        if let Some(sink) = &self.0 {
            sink(pid, script);
        }
    }
}

impl std::fmt::Debug for ProcessSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ProcessSink")
    }
}

impl Shell {
    pub fn user() -> Self {
        Self {
            program: crate::launcher::login_shell(),
            login: true,
            nice: true,
            take_turns: true,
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
        // The run owns the workload slot: a `styr turn` inside it goes straight through.
        cmd.env(styr_core::workload::TURN_SLOT_ENV, "1");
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
    /// The failing command's script and first diagnostic, when recognized.
    diagnostic: Option<(String, FailureDiagnostic, Option<u32>)>,
    pub duration: Duration,
}

/// Held for the length of a run (see [`execute`]).
static RUN_GATE: Mutex<()> = Mutex::new(());

/// Cargo's parallel jobs in a check, unless the environment already says.
const CARGO_JOBS: &str = "4";

/// Run `commands` one after another in `root` (stopping at the first that
/// fails), all within `timeout`.
pub fn execute(
    root: &Path,
    commands: &[CheckCommand],
    timeout: Duration,
    shell: &Shell,
) -> Outcome {
    // One run at a time on the whole Mac: every worktree is its own repository,
    // and several full builds at once froze the machine. The others wait here,
    // and their time limit starts when it's their turn.
    let _turn = shell
        .take_turns
        .then(|| RUN_GATE.lock().unwrap_or_else(|p| p.into_inner()));
    let started = Instant::now();
    let deadline = started + timeout;
    let mut tail = Tail::new(MAX_LINES);
    let mut tally = Tally::default();
    for c in commands {
        tail.push(&format!("$ {}", c.run));
        tail.diagnostic = DiagnosticScan::default();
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
                    diagnostic: tail
                        .diagnostic
                        .first
                        .take()
                        .map(|line| (c.run.clone(), line, tail.diagnostic.tally.counts().1)),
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
            Step::Error(e) => {
                tail.push(&format!("[{e}]"));
                ChecksState::Error
            }
        };
        return Outcome {
            state,
            tail,
            tally,
            failing,
            diagnostic: None,
            duration: started.elapsed(),
        };
    }
    Outcome {
        state: ChecksState::Passed,
        tail,
        tally,
        failing: None,
        diagnostic: None,
        duration: started.elapsed(),
    }
}

enum Step {
    Ok,
    Exit(Option<i32>),
    TimedOut,
    Error(String),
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
        // The worker cleans up this group before returning.
        .process_group(0)
        .env("CI", "true")
        .env("NO_COLOR", "1")
        .env("CARGO_TERM_COLOR", "never")
        .env("TERM", "dumb");
    if std::env::var_os("CARGO_BUILD_JOBS").is_none() {
        cmd.env("CARGO_BUILD_JOBS", CARGO_JOBS);
    }
    // Styrman's own variables (its terminal's launch id, …) aren't the project's.
    for (k, _) in std::env::vars_os() {
        if k.to_string_lossy().starts_with("STYR") {
            cmd.env_remove(&k);
        }
    }
    if let Some(hold) = &shell.hold {
        let fd = hold.as_raw_fd();
        // SAFETY: fcntl is async-signal-safe; the descriptor is open until after
        // the spawn, and only the child's copy is changed.
        unsafe {
            cmd.pre_exec(move || {
                if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let mut process = match cmd.spawn() {
        Ok(child) => CheckProcess {
            child,
            reaped: false,
        },
        Err(e) => return Step::Error(format!("couldn't start: {e}")),
    };
    shell.on_start.started(process.child.id(), script);
    if let Some(hold) = &shell.hold {
        use std::os::unix::fs::FileExt;
        let pid = process.child.id();
        let (secs, micros) = crate::daemon::caller::started(pid).unwrap_or_default();
        let who = format!("{pid} {secs} {micros}");
        if let Err(e) = hold
            .set_len(0)
            .and_then(|()| hold.write_all_at(who.as_bytes(), 0))
        {
            return Step::Error(format!("couldn't note what is running: {e}"));
        }
    }
    let result = (|| -> io::Result<Step> {
        let mut pipes = [
            OutputPipe::new(process.child.stdout.take().unwrap().into())?,
            OutputPipe::new(process.child.stderr.take().unwrap().into())?,
        ];
        let timed_out = loop {
            if process.exited()? {
                break false;
            }
            if Instant::now() >= deadline {
                break true;
            }
            read_output(&mut pipes, deadline, tail, tally)?;
        };
        if timed_out {
            process.signal_group(libc::SIGTERM);
            let grace = Instant::now() + STOP_GRACE;
            while Instant::now() < grace {
                read_output(&mut pipes, grace, tail, tally)?;
            }
        }
        let status = process.finish()?;
        // Pipes may still hold output from before the group was killed. A
        // process outside the group holding a pipe cannot hold this worker.
        let drain_until = Instant::now() + STOP_GRACE;
        while pipes.iter().any(|pipe| pipe.open) && Instant::now() < drain_until {
            read_output(&mut pipes, drain_until, tail, tally)?;
        }
        for pipe in &mut pipes {
            if !pipe.line.is_empty() {
                pipe.emit(tail, tally);
            }
        }
        Ok(if timed_out {
            Step::TimedOut
        } else if status.success() {
            Step::Ok
        } else {
            Step::Exit(status.code())
        })
    })();
    result.unwrap_or_else(|error| Step::Error(format!("couldn't monitor the check: {error}")))
}

struct CheckProcess {
    child: Child,
    reaped: bool,
}

impl CheckProcess {
    fn exited(&mut self) -> io::Result<bool> {
        // Leave the leader unreaped until after signaling its group, so its
        // PID cannot be reused between observing exit and cleaning up.
        // SAFETY: waitid writes a siginfo_t and does not take ownership of it.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let result = unsafe {
            libc::waitid(
                libc::P_PID,
                self.child.id() as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if result == 0 {
            // SAFETY: for an exit event this field contains the child PID,
            // and without an event the zero-initialized field stays zero.
            return Ok(unsafe { info.si_pid() } != 0);
        }
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::Interrupted {
            return Ok(false);
        }
        self.reaped = error.raw_os_error() == Some(libc::ECHILD);
        Err(error)
    }

    fn signal_group(&self, signal: libc::c_int) {
        // SAFETY: plain signal send to the process group we created.
        unsafe { libc::kill(-(self.child.id() as libc::pid_t), signal) };
    }

    fn finish(&mut self) -> io::Result<ExitStatus> {
        self.signal_group(libc::SIGKILL);
        let status = self.child.wait();
        self.reaped = true;
        status
    }
}

impl Drop for CheckProcess {
    fn drop(&mut self) {
        if !self.reaped {
            let _ = self.finish();
        }
    }
}

struct OutputPipe {
    file: File,
    line: Vec<u8>,
    clipped: bool,
    open: bool,
}

impl OutputPipe {
    fn new(fd: OwnedFd) -> io::Result<Self> {
        // SAFETY: the owned descriptor stays open for this call and supports
        // fcntl. This read end belongs only to the check worker.
        if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            file: File::from(fd),
            line: Vec::with_capacity(MAX_LINE_BYTES),
            clipped: false,
            open: true,
        })
    }

    fn read_chunk(&mut self, tail: &mut Tail, tally: &mut Tally) -> io::Result<()> {
        let mut chunk = [0; OUTPUT_CHUNK];
        let bytes = match self.file.read(&mut chunk) {
            Ok(0) => {
                self.open = false;
                if !self.line.is_empty() {
                    self.emit(tail, tally);
                }
                return Ok(());
            }
            Ok(n) => &chunk[..n],
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        for part in bytes.split_inclusive(|&byte| byte == b'\n') {
            let ending = part.last() == Some(&b'\n');
            let part = if ending {
                &part[..part.len() - 1]
            } else {
                part
            };
            let kept = part.len().min(MAX_LINE_BYTES - self.line.len());
            self.line.extend_from_slice(&part[..kept]);
            self.clipped |= kept < part.len();
            if ending {
                self.emit(tail, tally);
            }
        }
        Ok(())
    }

    fn emit(&mut self, tail: &mut Tail, tally: &mut Tally) {
        let line = String::from_utf8_lossy(&self.line);
        if !self.clipped {
            tally.feed(&line);
        }
        tail.push_line(&line, self.clipped, true);
        self.line.clear();
        self.clipped = false;
    }
}

fn read_output(
    pipes: &mut [OutputPipe; 2],
    until: Instant,
    tail: &mut Tail,
    tally: &mut Tally,
) -> io::Result<()> {
    let mut fds = pipes.each_ref().map(|pipe| libc::pollfd {
        fd: if pipe.open { pipe.file.as_raw_fd() } else { -1 },
        events: libc::POLLIN,
        revents: 0,
    });
    let timeout = until
        .saturating_duration_since(Instant::now())
        .min(OUTPUT_POLL);
    // SAFETY: poll only borrows the initialized array of live descriptors.
    let ready = unsafe {
        libc::poll(
            fds.as_mut_ptr(),
            fds.len() as libc::nfds_t,
            timeout.as_millis() as libc::c_int,
        )
    };
    if ready < 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    // One chunk per pipe, so a busy pipe cannot starve the other or the deadline.
    for (pipe, fd) in pipes.iter_mut().zip(fds) {
        if fd.revents != 0 {
            pipe.read_chunk(tail, tally)?;
        }
    }
    Ok(())
}

// ------------------------------------------------------------ change tracking

/// The repository holding `dir`.
pub fn repo_root(dir: &Path) -> Option<PathBuf> {
    let out = crate::changes::git_for(dir, &["rev-parse", "--show-toplevel"], GIT_TIMEOUT).ok()?;
    let p = PathBuf::from(out.trim());
    (!out.trim().is_empty()).then(|| std::fs::canonicalize(&p).unwrap_or(p))
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Fingerprint {
    Complete(String),
    Incomplete,
}

impl Fingerprint {
    pub(crate) fn complete(self) -> Option<String> {
        match self {
            Self::Complete(digest) => Some(digest),
            Self::Incomplete => None,
        }
    }
}

/// A hash of HEAD, its diff, and untracked file paths, sizes and times.
/// Read-only, with an explicit incomplete result when the untracked limit is exceeded.
pub(crate) fn fingerprint(root: &Path) -> Option<Fingerprint> {
    fingerprint_for(root, false)
}

fn fingerprint_for(root: &Path, require_readable: bool) -> Option<Fingerprint> {
    let git = |args: &[&str]| crate::changes::git_for(root, args, GIT_TIMEOUT);
    let head = git(&["rev-parse", "--verify", "-q", "HEAD"]).unwrap_or_default();
    let base = if head.trim().is_empty() {
        EMPTY_TREE
    } else {
        "HEAD"
    };
    let read = |args: &[&str]| {
        if !require_readable {
            return git(args).ok();
        }
        let safe_args = [&["-c", "core.fsmonitor=false"], args].concat();
        let (out, warnings) =
            crate::changes::git_for_with_stderr(root, &safe_args, GIT_TIMEOUT).ok()?;
        // Git can exit successfully after skipping unreadable directories or
        // ignore files. Line-ending notices do not affect what Git read.
        let unreadable = String::from_utf8_lossy(&warnings).lines().any(|line| {
            line.starts_with("warning: could not open directory ")
                || line.starts_with("warning: unable to access ")
        });
        (!unreadable).then_some(out)
    };
    let diff = if require_readable {
        read(&[
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--binary",
            base,
            "--",
        ])?
    } else {
        read(&["diff", "--no-color", "--no-ext-diff", "--binary", base])?
    };
    let untracked = read(&["ls-files", "--others", "--exclude-standard", "-z"])?;
    let names = untracked.split('\0').filter(|name| !name.is_empty());
    let count = names.clone().take(MAX_UNTRACKED_FILES + 1).count();
    if count > MAX_UNTRACKED_FILES {
        return Some(Fingerprint::Incomplete);
    }
    let mut h = Sha256::new();
    h.update(head.trim().as_bytes());
    h.update([0]);
    h.update(diff.as_bytes());
    h.update([0]);
    for name in names {
        h.update(name.as_bytes());
        match std::fs::symlink_metadata(root.join(name)) {
            Ok(m) => {
                h.update(m.len().to_le_bytes());
                if let Ok(t) = m.modified()
                    && let Ok(d) = t.duration_since(std::time::UNIX_EPOCH)
                {
                    h.update(d.as_nanos().to_le_bytes());
                }
            }
            Err(_) if require_readable => return None,
            Err(_) => {}
        }
        h.update([0]);
    }
    let digest = hex::encode(h.finalize());
    // Older daemons stored the same digest for a full list of 5,000 names and
    // a longer list truncated to 5,000. Mark new complete baselines at the limit.
    let digest = if count == MAX_UNTRACKED_FILES {
        format!("{COMPLETE_AT_LIMIT_PREFIX}{digest}")
    } else {
        digest
    };
    Some(Fingerprint::Complete(digest))
}

fn checkout_fingerprint(root: &Path) -> Option<String> {
    // Git can otherwise discover a parent repository if this checkout is gone.
    if repo_root(root)? != root.canonicalize().ok()? {
        return None;
    }
    fingerprint_for(root, true)?.complete()
}

pub(crate) fn checkout_freshness(root: &Path, baseline: Option<&str>) -> ChecksFreshness {
    let Some(baseline) = baseline else {
        return ChecksFreshness::Unknown;
    };
    match checkout_fingerprint(root) {
        Some(current) if current == baseline => ChecksFreshness::Matches,
        Some(current) if current.strip_prefix(COMPLETE_AT_LIMIT_PREFIX) == Some(baseline) => {
            ChecksFreshness::Unknown
        }
        Some(_) => ChecksFreshness::Changed,
        None => ChecksFreshness::Unknown,
    }
}

/// Put what `execute` returned into a finished run: state, counts, summary, the
/// failure's diagnostic (read in `root`, where it ran) and the output's tail.
pub(crate) fn record_outcome(run: &mut ChecksRun, plan: &Plan, out: &mut Outcome, root: &Path) {
    let (passed, failed) = out.tally.counts();
    let b = &mut run.brief;
    b.state = out.state;
    b.passed = passed;
    b.failed = failed;
    b.duration_ms = Some(out.duration.as_millis() as u64);
    b.summary = plan.config_error.clone().unwrap_or_else(|| {
        summarize(
            out.state,
            passed,
            failed,
            out.failing.as_ref(),
            plan.timeout_secs,
        )
    });
    b.failure = out
        .diagnostic
        .take()
        .and_then(|(command, diagnostic, failed)| {
            checks_failure(root, command, diagnostic, failed)
        });
    run.output = out.tail.text();
    run.truncated = out.tail.truncated();
}

// ------------------------------------------------------------------ debounce

/// A run to do: for a session's turn, or by hand.
#[derive(Debug, Clone, PartialEq)]
pub struct Job {
    pub session: Option<SessionId>,
    pub native: Option<NativeSessionRef>,
    pub turn_seq: Option<u64>,
    respect_settings: bool,
}

/// Keep one follow-up per repository, reporting to the latest turn.
#[derive(Default)]
struct Repos(HashMap<PathBuf, RepoRuns>);

struct RepoRuns {
    active: String,
    next: Option<(Job, Ticket)>,
}

impl Repos {
    fn admit(
        &mut self,
        root: &Path,
        job: &Job,
        queue: impl FnOnce(Option<String>) -> Ticket,
    ) -> Option<Ticket> {
        match self.0.get_mut(root) {
            Some(runs) => {
                if let Some((latest, ticket)) = &mut runs.next
                    && ticket.update_session(job.session.clone())
                {
                    *latest = job.clone();
                } else {
                    runs.next = Some((job.clone(), queue(Some(runs.active.clone()))));
                }
                None
            }
            None => {
                let ticket = queue(None);
                self.0.insert(
                    root.to_owned(),
                    RepoRuns {
                        active: ticket.id().to_owned(),
                        next: None,
                    },
                );
                Some(ticket)
            }
        }
    }

    fn finished(&mut self, root: &Path) -> Option<(Job, Ticket)> {
        let runs = self.0.get_mut(root)?;
        if let Some((job, ticket)) = runs.next.take() {
            runs.active = ticket.id().to_owned();
            Some((job, ticket))
        } else {
            self.0.remove(root);
            None
        }
    }

    fn running(&self, root: &Path) -> bool {
        self.0.contains_key(root)
    }
}

// -------------------------------------------------------------- daemon state

pub(super) struct Start {
    seq: u64,
    /// Unknown until a pre-edit fingerprint is accepted within the hook deadline.
    before: Option<(PathBuf, String)>,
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

/// Releases a repository's follow-up ticket if its checks worker unwinds.
struct RepoWorker<'a> {
    checks: &'a Checks,
    root: &'a Path,
    active: bool,
}

impl RepoWorker<'_> {
    fn next(&mut self) -> Option<(Job, Ticket)> {
        let next = self.checks.state().repos.finished(self.root);
        self.active = next.is_some();
        next
    }
}

impl Drop for RepoWorker<'_> {
    fn drop(&mut self) {
        if self.active {
            self.checks.state().repos.0.remove(self.root);
        }
    }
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
    pub(super) fn live(&self) -> bool {
        !cfg!(test) || self.shell.get().is_some()
    }

    #[cfg(any(test, feature = "testkit"))]
    pub(crate) fn use_shell(&self, shell: Shell) {
        let _ = self.shell.set(shell);
    }
}

fn off_key(root: &Path) -> String {
    format!("{OFF_PREFIX}{}", root.display())
}

impl Daemon {
    /// Called once the daemon is in its Arc: background runs need it. Capture
    /// only runs from the previous daemon before new work can start.
    pub(crate) fn checks_attach(self: &Arc<Self>) -> Vec<String> {
        let _ = self.checks.me.set(Arc::downgrade(self));
        self.lock().store.running_check_ids().unwrap_or_default()
    }

    /// Close runs interrupted by restart, after the listeners are available.
    pub(crate) fn recover_checks(&self, stale: Vec<String>) {
        for id in stale {
            let run = self.lock().store.checks_run(&id);
            let Ok(Some(stored)) = run else { continue };
            let mut run = stored.run;
            if run.brief.state != ChecksState::Running {
                continue;
            }
            run.brief.state = ChecksState::Error;
            run.brief.summary = "stopped: Styrman restarted".into();
            if let Err(e) = self.lock().store.save_checks_run(&run, None, None) {
                tracing::warn!("couldn't close an interrupted checks run: {e:#}");
                continue;
            }
            // A phone can forget a session during background recovery.
            // Serialize this lookup/ingest with forget_session, rather than
            // accidentally recreating a forgotten session.
            let _gate = self.prompt_gate.lock().unwrap_or_else(|p| p.into_inner());
            // Drop the store guard before ingest, which takes that lock again.
            let rec = run
                .session
                .as_ref()
                .and_then(|s| self.lock().store.session(s).ok().flatten());
            if let Some(rec) = rec {
                let _ = self.ingest(
                    &SessionUpdate::for_native(rec.native),
                    EventSource::Daemon,
                    vec![EventKind::Checks { brief: run.brief }],
                );
            }
            drop(_gate);
            if let Some(session) = &run.session {
                self.goal_report_checks(session);
            }
        }
    }

    /// Register the turn while ingest still holds the session lock.
    pub(super) fn checks_turn_started(&self, session: &SessionId, seq: u64) -> bool {
        if self.checks.live()
            && let std::collections::hash_map::Entry::Vacant(slot) =
                self.checks.state().starts.entry(session.clone())
        {
            slot.insert(Start { seq, before: None });
            return true;
        }
        false
    }

    pub(super) fn checks_accept_baseline(
        &self,
        session: &SessionId,
        seq: u64,
        root: PathBuf,
        fingerprint: String,
    ) {
        if let Some(start) = self.checks.state().starts.get_mut(session)
            && start.seq == seq
        {
            start.before = Some((root, fingerprint));
        }
    }

    /// Move the snapshot out before another turn can claim the session's slot.
    pub(super) fn checks_take_turn(&self, session: &SessionId) -> Option<Start> {
        self.checks.state().starts.remove(session)
    }

    /// A shared session's turn ended normally (event `seq`): if it changed its
    /// repository, or if its baseline is unknown, run the checks there.
    pub(super) fn checks_turn_ended(&self, rec: &SessionRecord, seq: u64, start: Start) {
        let Some(cwd) = rec.cwd.clone() else { return };
        let Some(me) = self.checks.daemon() else {
            return;
        };
        // A ladder runner checks the attempt itself, before deciding whether to retry.
        if self.ladder_history(&rec.id).is_some_and(|h| {
            h.steps
                .iter()
                .any(|s| s.session == rec.id && s.outcome.is_none())
        }) {
            return;
        }
        // A recurring job's run checks its worktree itself when it ends.
        if self
            .lock()
            .store
            .job_run_for_session(rec.id.as_str())
            .ok()
            .flatten()
            .is_some()
        {
            return;
        }
        let job = Job {
            session: Some(rec.id.clone()),
            native: Some(rec.native.clone()),
            turn_seq: Some(seq),
            respect_settings: true,
        };
        std::thread::spawn(move || {
            let Some(root) = repo_root(&cwd) else { return };
            if let Err(why) = me.checks_allowed(&root) {
                tracing::debug!(root = %root.display(), "no checks: {why}");
                return;
            }
            let plan = plan_for(&root);
            if plan.config_off || (plan.commands.is_empty() && plan.config_error.is_none()) {
                if let Some(note) = plan.note {
                    tracing::debug!(root = %root.display(), "no checks: {note}");
                }
                return;
            }
            if plan.config_error.is_none()
                && let Some((before_root, before)) = start.before
                && before_root == root
                && matches!(fingerprint(&root), Some(Fingerprint::Complete(after)) if after == before)
            {
                return; // the turn changed nothing
            }
            if let Some(ticket) = me.admit_checks(&root, &job) {
                me.checks_loop(&root, job, ticket, None);
            }
        });
    }

    /// Whether checks may run in `root` (personal mode, not turned off).
    fn checks_allowed(&self, root: &Path) -> std::result::Result<(), String> {
        let g = self.lock();
        // Team mode: other people's sessions run on this Mac; keep it personal for now.
        if g.store.team_mode().ok() != Some(crate::policy::Mode::Personal) {
            return Err("team mode".into());
        }
        if g.store
            .meta(&off_key(root))
            .map_err(|e| format!("couldn't read checks settings: {e}"))?
            .is_some()
        {
            return Err("turned off here (styr checks on)".into());
        }
        Ok(())
    }

    pub(super) fn queue_checks(&self, root: &Path, session: Option<SessionId>) -> Ticket {
        self.queue_checks_after(root, session, None)
    }

    fn queue_checks_after(
        &self,
        root: &Path,
        session: Option<SessionId>,
        after: Option<String>,
    ) -> Ticket {
        let label = root
            .file_name()
            .unwrap_or(root.as_os_str())
            .to_string_lossy()
            .into_owned();
        self.workload.enqueue_after(
            ulid::Ulid::generate().to_string().to_lowercase(),
            WorkloadKind::Checks,
            label,
            session,
            after,
        )
    }

    /// Start a worker for an admitted run. If the thread can't start, the
    /// repository is freed again so its queue entry can't block the Mac's queue.
    fn spawn_checks_loop(
        self: &Arc<Self>,
        root: PathBuf,
        job: Job,
        ticket: Ticket,
        reply: Option<std::sync::mpsc::SyncSender<Result<ChecksRun>>>,
    ) -> Result<()> {
        let me = Arc::clone(self);
        let worker_root = root.clone();
        let spawned = std::thread::Builder::new()
            .name("styrd-checks".into())
            .spawn(move || me.checks_loop(&worker_root, job, ticket, reply));
        if let Err(error) = spawned {
            self.checks.state().repos.0.remove(&root);
            return Err(error).context("couldn't start the checks worker");
        }
        Ok(())
    }

    fn admit_checks(&self, root: &Path, job: &Job) -> Option<Ticket> {
        self.checks.state().repos.admit(root, job, |after| {
            self.queue_checks_after(root, job.session.clone(), after)
        })
    }

    /// Run `job` and then whatever turns ended meanwhile asked for.
    fn checks_loop(
        self: &Arc<Self>,
        root: &Path,
        mut job: Job,
        mut ticket: Ticket,
        mut reply: Option<std::sync::mpsc::SyncSender<Result<ChecksRun>>>,
    ) {
        let mut worker = RepoWorker {
            checks: &self.checks,
            root,
            active: true,
        };
        loop {
            let result = self.run_queued_checks(root, &job, ticket);
            let next = worker.next();
            if let Some(reply) = reply.take() {
                let _ = reply.send(result);
            } else if let Err(error) = result {
                tracing::debug!(root = %root.display(), "checks skipped: {error:#}");
            }
            let Some((next, queued)) = next else { return };
            job = next;
            ticket = queued;
        }
    }

    fn run_queued_checks(
        self: &Arc<Self>,
        root: &Path,
        job: &Job,
        ticket: Ticket,
    ) -> Result<ChecksRun> {
        let id = ticket.id().to_owned();
        let _permit = ticket.blocking_wait()?;
        if job.respect_settings {
            self.checks_allowed(root).map_err(anyhow::Error::msg)?;
            if let Some(session) = &job.session {
                anyhow::ensure!(
                    self.lock()
                        .store
                        .session(session)?
                        .is_some_and(|rec| rec.shared),
                    "The session is no longer shared."
                );
            }
        }
        let plan = plan_for(root);
        anyhow::ensure!(!plan.config_off, "Checks are disabled in {CONFIG_PATH}.");
        Ok(self.checks_run_once(root, &plan, job, id))
    }

    /// A standalone ladder verifies its first turn with the same check result
    /// and timeline machinery as an ordinary automatic check. The original
    /// repository supplies the explicit check commands, not the attempt.
    pub(super) fn ladder_session_checks(
        self: &Arc<Self>,
        session: &SessionId,
        tree: &Path,
        repo: &Path,
    ) -> Result<Option<styr_core::jobs::JobChecks>> {
        let plan = plan_for(repo);
        if plan.source != Some(PlanSource::Config) || plan.config_off {
            return Ok(None);
        }
        let ticket = self.queue_checks(repo, Some(session.clone()));
        let id = ticket.id().to_owned();
        let _permit = ticket.blocking_wait()?;
        let plan = plan_for(repo);
        if plan.source != Some(PlanSource::Config) || plan.config_off {
            return Ok(None);
        }
        let rec = self
            .lock()
            .store
            .session(session)?
            .filter(|rec| rec.shared)
            .context("The session is no longer shared.")?;
        let job = Job {
            session: Some(session.clone()),
            native: Some(rec.native),
            turn_seq: None,
            respect_settings: false,
        };
        let run = self.checks_run_once(tree, &plan, &job, id);
        Ok(Some(styr_core::jobs::JobChecks {
            state: run.brief.state,
            summary: run.brief.summary,
        }))
    }

    /// `shell`, telling the workload's stuck-run watchdog which process runs for `id`.
    pub(crate) fn watched_shell(&self, shell: Shell, id: &str) -> Shell {
        let gate = self.workload.clone();
        let id = id.to_owned();
        Shell {
            on_start: ProcessSink::new(move |pid, script| {
                gate.track_process(&id, pid, Some(script));
            }),
            ..shell
        }
    }

    fn checks_run_once(
        self: &Arc<Self>,
        root: &Path,
        plan: &Plan,
        job: &Job,
        id: String,
    ) -> ChecksRun {
        let mut run = ChecksRun {
            brief: ChecksBrief {
                run: id,
                state: ChecksState::Running,
                summary: summarize(ChecksState::Running, None, None, None, 0),
                passed: None,
                failed: None,
                started_ms: now_ms(),
                duration_ms: None,
                inferred: plan.source == Some(PlanSource::Inferred),
                failure: None,
                rehearsed: false,
                by_command: None,
            },
            session: job.session.clone(),
            root: root.to_owned(),
            commands: plan.commands.clone(),
            output: String::new(),
            truncated: false,
            freshness: None,
            rehearsal: None,
        };
        self.checks_publish(&run, job, None);
        let mut baseline = None;
        let mut out = if plan.commands.is_empty() {
            let mut tail = Tail::new(MAX_LINES);
            tail.push(plan.diagnostic().unwrap_or("nothing to run"));
            Outcome {
                state: ChecksState::Error,
                tail,
                tally: Tally::default(),
                failing: None,
                diagnostic: None,
                duration: Duration::ZERO,
            }
        } else {
            let shell = self.watched_shell(self.checks.shell(), &run.brief.run);
            let before = checkout_fingerprint(root);
            let out = execute(
                root,
                &plan.commands,
                Duration::from_secs(plan.timeout_secs),
                &shell,
            );
            let finished = match out.state {
                ChecksState::Passed => true,
                ChecksState::Failed => matches!(out.failing, Some((_, Some(_)))),
                _ => false,
            };
            if finished {
                let after = checkout_fingerprint(root);
                baseline = before.filter(|fp| Some(fp) == after.as_ref());
            }
            out
        };
        record_outcome(&mut run, plan, &mut out, root);
        self.checks_publish(&run, job, baseline.as_deref());
        self.checks_send_back(&run, &out.tail);
        run
    }

    /// Keep the run and show it in its session.
    fn checks_publish(&self, run: &ChecksRun, job: &Job, baseline: Option<&str>) {
        if let Err(e) = self
            .lock()
            .store
            .save_checks_run(run, job.turn_seq, baseline)
        {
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
        if let Some(session) = &run.session {
            self.goal_report_checks(session);
        }
    }

    /// With `styr checks send-back on`: tell the agent its checks fail (at most
    /// [`MAX_SEND_BACKS`] times in a row per session, so it can't loop forever).
    fn checks_send_back(&self, run: &ChecksRun, tail: &Tail) {
        let Some(session) = &run.session else { return };
        // The ladder owns the retry. Sending the failure back to the cheap
        // attempt could keep it working while the stronger attempt starts.
        if self.ladder_history(session).is_some_and(|h| {
            h.steps
                .iter()
                .any(|s| s.session == *session && s.outcome.is_none())
        }) {
            return;
        }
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
    pub async fn checks_output(&self, session: &SessionId, run: &str) -> Result<ChecksRun> {
        anyhow::ensure!(
            self.summary(session)?.is_some_and(|s| s.shared),
            "no such run"
        );
        let stored = self.lock().store.checks_run(run)?;
        let StoredChecksRun { mut run, baseline } = stored
            .filter(|r| r.run.session.as_ref() == Some(session))
            .context("no such run")?;
        if run.rehearsal.is_some() {
            // Expired once the base or an item points elsewhere.
            let task = tokio::task::spawn_blocking(move || {
                super::rehearse::refresh(&mut run);
                run
            });
            return tokio::time::timeout(FRESHNESS_WAIT, task)
                .await
                .context("the rehearsal's branches took too long to read")?
                .context("couldn't read the rehearsal's branches");
        }
        let freshness = if let Some(baseline) = baseline {
            let root = run.root.clone();
            let task =
                tokio::task::spawn_blocking(move || checkout_freshness(&root, Some(&baseline)));
            tokio::time::timeout(FRESHNESS_WAIT, task)
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or(ChecksFreshness::Unknown)
        } else {
            ChecksFreshness::Unknown
        };
        run.freshness = Some(freshness);
        Ok(run)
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
            respect_settings: true,
        };
        if let Some(ticket) = me.admit_checks(&root, &job) {
            me.spawn_checks_loop(root, job, ticket, None)?;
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
                if let Some(launch) = launch_id {
                    for session in self.terminals.sessions_of(launch) {
                        let rec = self.lock().store.session(&session)?;
                        let cwd = rec.as_ref().and_then(|rec| rec.cwd.as_deref());
                        anyhow::ensure!(
                            !self.workload.manages_agent(&session, cwd),
                            "This run already holds the workload slot. Styrman runs its checks when the run finishes."
                        );
                    }
                }
                let plan = plan_for(r);
                anyhow::ensure!(
                    !plan.commands.is_empty() || plan.config_error.is_some(),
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
                    respect_settings: false,
                };
                let Some(ticket) = me.admit_checks(r, &job) else {
                    let mut report = self.checks_report(folder, Some(r))?;
                    report.note = Some(
                        "checks are running here already; they'll run once more when done".into(),
                    );
                    return Ok(report);
                };
                let root = r.clone();
                let (send, receive) = std::sync::mpsc::sync_channel(1);
                me.spawn_checks_loop(root, job, ticket, Some(send))?;
                let mut run = receive.recv().context("The checks worker stopped.")??;
                let baseline = self
                    .lock()
                    .store
                    .checks_run(&run.brief.run)?
                    .and_then(|stored| stored.baseline);
                run.freshness = Some(checkout_freshness(r, baseline.as_deref()));
                let mut report = self.checks_report(folder, Some(r))?;
                report.last = Some(run);
                return Ok(report);
            }
            (Some(_), ChecksAction::Show) => {}
        }
        self.checks_report(folder, root.as_deref())
    }

    /// The run a repository's next result comes from: the queued follow-up (it sees
    /// the latest edits), else the one going on.
    pub(super) fn current_checks_run(&self, root: &Path) -> Option<String> {
        let state = self.checks.state();
        let runs = state.repos.0.get(root)?;
        Some(match &runs.next {
            Some((_, ticket)) => ticket.id().to_owned(),
            None => runs.active.clone(),
        })
    }

    /// The repository of a run that is going on or is its follow-up.
    pub(super) fn active_checks_root(&self, run: &str) -> Option<PathBuf> {
        let state = self.checks.state();
        state.repos.0.iter().find_map(|(root, runs)| {
            let next = runs.next.as_ref().map(|(_, ticket)| ticket.id());
            (runs.active == run || next == Some(run)).then(|| root.clone())
        })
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
            _ => plan.diagnostic().map(str::to_owned),
        };
        let last = self.lock().store.latest_checks_of_root(root)?;
        let running = self.checks.state().repos.running(root);
        let last = last.map(|StoredChecksRun { mut run, baseline }| {
            run.freshness = Some(checkout_freshness(&run.root, baseline.as_deref()));
            run
        });
        Ok(ChecksReport {
            root: Some(root.to_owned()),
            commands: plan.commands,
            source: plan.source,
            timeout_secs: plan.timeout_secs,
            enabled,
            note,
            send_back,
            running,
            last,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_failure_normalizes_volatile_diagnostics() {
        let a = normalize_diagnostic(
            "\x1b[31m/private/tmp/first/src/lib.rs:12:34: error[E0432]: bad value at /var/folders/ab/cd/T/one.log:7:2 after 12ms (0x1234, abc1234def567)\x1b[0m",
            Path::new("/tmp/first"),
        );
        let b = normalize_diagnostic(
            "/tmp/second/src/lib.rs:56:78: error[E0432]: bad value at /private/tmp/other.log:8 after 3.4s (0x9876, 123abcd456ef)",
            Path::new("/private/tmp/second"),
        );
        assert_eq!(a, b);
        assert_eq!(
            a,
            "src/lib.rs: error[E0432]: bad value at <tmp path> after <duration> (<hex>, <hex>)"
        );
        assert_eq!(
            normalize_diagnostic(
                "error: expected 2 items on line 30, column 2",
                Path::new("/r")
            ),
            "error: expected 2 items on"
        );
        assert_eq!(
            normalize_diagnostic("error: wanted deadbeef or 123456789012", Path::new("/r")),
            "error: wanted deadbeef or 123456789012"
        );
    }

    #[test]
    fn checks_failure_key_groups_by_repo_command_and_diagnostic() {
        let repo = Path::new("/one/.git");
        let id = failure_key(repo, "cargo test", "receives_reply", Some(1));
        assert_eq!(
            id,
            failure_key(repo, "cargo test", "receives_reply", Some(1))
        );
        assert_ne!(
            id,
            failure_key(repo, "cargo test", "receives_reply", Some(2))
        );
        assert_ne!(
            id,
            failure_key(repo, "cargo build", "receives_reply", Some(1))
        );
        assert_ne!(id, failure_key(repo, "cargo test", "sends_reply", Some(1)));
        assert_ne!(
            id,
            failure_key(
                Path::new("/two/.git"),
                "cargo test",
                "receives_reply",
                Some(1)
            )
        );
    }

    fn scan_failure(output: &str, root: &Path) -> Option<String> {
        let mut scan = DiagnosticScan::default();
        for line in output.lines() {
            scan.feed(line, false);
        }
        scan.first?.text(root, scan.tally.counts().1)
    }

    #[test]
    fn checks_failure_rustc_errors_in_different_files_have_different_keys() {
        let root = Path::new("/tmp/worktree");
        let diag = |path| {
            scan_failure(
                &format!("error[E0308]: mismatched types\n  --> {path}"),
                root,
            )
            .unwrap()
        };
        let a = diag("/private/tmp/worktree/src/a.rs:5:9");
        let b = diag("/tmp/worktree/src/b.rs:5:9");
        assert_eq!(a, "error[E0308]: mismatched types\n--> src/a.rs");
        let key = |text: &str| {
            failure_key(
                Path::new("/repo/.git"),
                "cargo check",
                &normalize_diagnostic(text, root),
                None,
            )
        };
        assert_ne!(key(&a), key(&b));
        assert_ne!(
            key(&diag("src/tmp/a.rs:5:9")),
            key(&diag("src/tmp/b.rs:5:9"))
        );
        assert_eq!(key(&a), key(&diag("src/a.rs:20:2")));
        assert_eq!(scan_failure("error[E0308]: mismatched types", root), None);
    }

    #[test]
    fn checks_failure_same_rust_test_name_with_different_panics_has_different_keys() {
        let root = Path::new("/repo");
        let key = |panic| {
            let output = format!(
                "... foo::bar --- FAILED\n---- foo::bar stdout ----\n\
                 thread 'foo::bar' (42) panicked at src/lib.rs:2:1:\n{panic}\n\
                 test result: FAILED. 0 passed; 1 failed;"
            );
            let diag = scan_failure(&output, root).unwrap();
            assert!(diag.starts_with("foo::bar\n"));
            failure_key(
                &root.join(".git"),
                "cargo test",
                &normalize_diagnostic(&diag, root),
                Some(1),
            )
        };
        assert_ne!(key("missing value"), key("invalid value"));
        assert_eq!(
            scan_failure(
                "test foo::bar ... FAILED\ntest result: FAILED. 0 passed; 1 failed;",
                root
            ),
            None
        );
    }

    #[test]
    fn checks_failure_go_test_includes_package_and_assertion() {
        let root = Path::new("/repo");
        let terse = "--- FAIL: TestFoo (0.01s)\n    foo_test.go:23: want green\nFAIL\nFAIL\texample.com/a\t0.01s";
        let verbose = "=== RUN   TestFoo\n    foo_test.go:23: want green\n--- FAIL: TestFoo (0.01s)\nFAIL\nFAIL\texample.com/a\t0.01s";
        let diag = scan_failure(terse, root).unwrap();
        assert_eq!(diag, "example.com/a::TestFoo\nfoo_test.go:23: want green");
        assert_eq!(scan_failure(verbose, root), Some(diag.clone()));
        assert_ne!(
            scan_failure(&terse.replace("example.com/a", "example.com/b"), root),
            Some(diag.clone())
        );
        assert_ne!(
            scan_failure(&terse.replace("green", "red"), root),
            Some(diag)
        );
        assert_eq!(
            scan_failure(
                "--- FAIL: TestFoo (0.01s)\nFAIL\texample.com/a\t0.01s",
                root
            ),
            None
        );
    }

    #[test]
    fn checks_failure_keeps_diagnostic_of_the_failing_command_past_the_output_tail() {
        let dir = tempfile::tempdir().unwrap();
        let script = "printf '\\033[31msrc/failing.rs:5:9: error: missing value\\033[0m\\n'; \
                      i=0; while [ \"$i\" -lt 250 ]; do echo noise; i=$((i + 1)); done; \
                      echo 'src/later.rs:12:3: error: later'; exit 1";
        let out = execute(
            dir.path(),
            &[
                cmd("first", "echo 'src/recovered.rs:1:2: error: recovered'"),
                cmd("second", script),
            ],
            Duration::from_secs(10),
            &sh(),
        );
        let (failing_command, diagnostic, failed) = out.diagnostic.unwrap();
        assert_eq!(failing_command, script);
        assert_eq!(
            diagnostic.text(dir.path(), failed).as_deref(),
            Some("src/failing.rs:5:9: error: missing value")
        );
        assert!(!out.tail.text().contains("missing value"));
    }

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
        assert!(plan.diagnostic().unwrap().contains("line 1"));
        let plan = plan_for(files(&[("Cargo.toml", "")]).path());
        assert_eq!(plan.source, Some(PlanSource::Inferred));
        assert!(plan_for(files(&[]).path()).note.is_some());
    }

    #[test]
    fn dangling_checks_file_never_infers_commands_even_after_queueing() {
        use styr_core::workload::WorkloadAction;
        let dir = files(&[("Makefile", "test:\n\ttouch inferred-command\n")]);
        let root = dir.path();
        git(root, &["init", "-q"]);
        assert_eq!(plan_for(root).source, Some(PlanSource::Inferred));

        let path = root.join(CONFIG_PATH);
        std::fs::create_dir(path.parent().unwrap()).unwrap();
        let target = root.join("check-target");
        std::os::unix::fs::symlink(&target, &path).unwrap();
        let plan = plan_for(root);
        assert!(plan.commands.is_empty());
        assert_eq!(plan.config_verdict().unwrap().state, ChecksState::Error);

        std::fs::write(&target, "[[check]]\nrun = 'touch explicit-command'\n").unwrap();
        assert_eq!(plan_for(root).commands.len(), 1);
        let d = Daemon::open(crate::store::Store::open_in_memory().unwrap(), vec![]).unwrap();
        d.checks.use_shell(sh());
        d.workload
            .apply(WorkloadAction::Pause { paused: true })
            .unwrap();
        let ticket = d.queue_checks(root, None);
        std::fs::remove_file(target).unwrap();
        d.workload
            .apply(WorkloadAction::Pause { paused: false })
            .unwrap();

        let job = Job {
            session: None,
            native: None,
            turn_seq: None,
            respect_settings: true,
        };
        let run = d.run_queued_checks(root, &job, ticket).unwrap();
        assert_eq!(run.brief.state, ChecksState::Error);
        assert!(
            run.brief
                .summary
                .contains("couldn't read .styrman/checks.toml")
        );
        assert!(!root.join("inferred-command").exists());
        assert!(!root.join("explicit-command").exists());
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
    fn workload_checks_unwind_removes_the_pending_repo_ticket() {
        let d = Daemon::open(crate::store::Store::open_in_memory().unwrap(), vec![]).unwrap();
        let root = Path::new("/repo");
        let job = Job {
            session: None,
            native: None,
            turn_seq: None,
            respect_settings: true,
        };
        let first = d.admit_checks(root, &job).unwrap();
        assert!(d.admit_checks(root, &job).is_none());
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _worker = RepoWorker {
                checks: &d.checks,
                root,
                active: true,
            };
            let _permit = first.blocking_wait().unwrap();
            panic!("simulated checks worker panic");
        }));
        assert!(result.is_err());
        assert!(!d.checks.state().repos.running(root));
        assert!(d.workload.snapshot().items.is_empty());
        assert!(
            d.queue_checks(Path::new("/other"), None)
                .try_start()
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn workload_queued_checks_revalidate_configuration_and_permissions() {
        use styr_core::workload::WorkloadAction;
        for change in [
            "off",
            "team mode",
            "disabled config",
            "unreadable config",
            "new command",
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().canonicalize().unwrap();
            git(&root, &["init", "-q"]);
            std::fs::create_dir(root.join(".styrman")).unwrap();
            std::fs::write(
                root.join(CONFIG_PATH),
                "[[check]]
run = 'touch old-command'
",
            )
            .unwrap();
            let d = Daemon::open(crate::store::Store::open_in_memory().unwrap(), vec![]).unwrap();
            d.checks.use_shell(sh());
            d.workload
                .apply(WorkloadAction::Pause { paused: true })
                .unwrap();
            let ticket = d.queue_checks(&root, None);
            let job = Job {
                session: None,
                native: None,
                turn_seq: Some(1),
                respect_settings: true,
            };
            match change {
                "off" => {
                    d.checks_command(&root, ChecksAction::Off, None).unwrap();
                }
                "team mode" => d
                    .lock()
                    .store
                    .set_team_mode(crate::policy::Mode::Team)
                    .unwrap(),
                "disabled config" => std::fs::write(
                    root.join(CONFIG_PATH),
                    "enabled = false
[[check]]
run = 'touch disabled-command'
",
                )
                .unwrap(),
                "unreadable config" => {
                    std::fs::write(root.join(CONFIG_PATH), [0xff]).unwrap();
                    std::fs::write(root.join("Makefile"), "test:\n\ttouch inferred-command\n")
                        .unwrap();
                }
                _ => std::fs::write(
                    root.join(CONFIG_PATH),
                    "[[check]]
run = 'touch new-command'
",
                )
                .unwrap(),
            }
            d.workload
                .apply(WorkloadAction::Pause { paused: false })
                .unwrap();
            let result = d.run_queued_checks(&root, &job, ticket);
            assert!(!root.join("old-command").exists());
            assert!(!root.join("disabled-command").exists());
            assert!(!root.join("inferred-command").exists());
            if change == "new command" {
                assert_eq!(result.unwrap().brief.state, ChecksState::Passed);
                assert!(root.join("new-command").exists());
            } else if change == "unreadable config" {
                let run = result.unwrap();
                assert_eq!(run.brief.state, ChecksState::Error);
                assert!(run.output.contains("couldn't read .styrman/checks.toml"));
            } else {
                assert!(result.is_err(), "{change}");
            }
            if matches!(change, "off" | "team mode") {
                let report = d.checks_command(&root, ChecksAction::Run, None).unwrap();
                assert_eq!(report.last.unwrap().brief.state, ChecksState::Passed);
                assert!(root.join("old-command").exists());
            } else if change == "disabled config" {
                let error = d
                    .checks_command(&root, ChecksAction::Run, None)
                    .unwrap_err();
                assert!(error.to_string().contains("Checks are disabled"));
                assert!(!root.join("disabled-command").exists());
            } else if change == "unreadable config" {
                let report = d.checks_command(&root, ChecksAction::Run, None).unwrap();
                assert_eq!(report.last.unwrap().brief.state, ChecksState::Error);
            }
        }
    }

    #[test]
    fn debounce_runs_once_more_for_turns_ending_meanwhile() {
        use styr_core::workload::WorkloadAction;
        let d = Daemon::open(crate::store::Store::open_in_memory().unwrap(), vec![]).unwrap();
        let root = Path::new("/repo");
        let job = |seq| Job {
            session: Some(SessionId::from(format!("s{seq}"))),
            native: None,
            turn_seq: Some(seq),
            respect_settings: true,
        };
        let first = d.admit_checks(root, &job(1)).unwrap();
        // Two more turns end while it waits: one follow-up, for the latest.
        assert!(d.admit_checks(root, &job(2)).is_none());
        assert!(d.admit_checks(root, &job(3)).is_none());
        let next_id = {
            let snapshot = d.workload.snapshot();
            assert_eq!(snapshot.items.len(), 2);
            assert_eq!(snapshot.items[1].session, job(3).session);
            snapshot.items[1].id.clone()
        };
        d.workload
            .apply(WorkloadAction::MoveFirst {
                id: next_id.clone(),
            })
            .unwrap();
        let other = d.admit_checks(Path::new("/other"), &job(9)).unwrap();
        let permit = first
            .try_start()
            .unwrap()
            .expect("same-repo predecessor stays eligible");
        assert!(other.try_start().unwrap().is_none());
        drop(permit);
        let (queued, second) = d.checks.state().repos.finished(root).unwrap();
        assert_eq!(queued, job(3));
        assert_eq!(second.id(), next_id);
        let permit = second.try_start().unwrap().expect("prioritized follow-up");
        assert!(other.try_start().unwrap().is_none());
        drop(permit);
        assert!(d.checks.state().repos.finished(root).is_none());
        assert!(!d.checks.state().repos.running(root));
        assert!(d.admit_checks(root, &job(4)).is_some());
        assert!(other.try_start().unwrap().is_some());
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
    fn execute_bounds_long_lines_and_drains_both_streams() {
        let dir = tempfile::tempdir().unwrap();
        let out = execute(
            dir.path(),
            &[cmd(
                "noisy",
                "head -c 1001 /dev/zero | tr '\\000' y; printf '\\n'; head -c 4194304 /dev/zero | tr '\\000' x; printf '\\nstdout end\\n'; printf 'stderr end' >&2",
            )],
            Duration::from_secs(10),
            &sh(),
        );
        assert_eq!(out.state, ChecksState::Passed);
        assert!(!out.tail.truncated());
        let text = out.tail.text();
        for ch in ['x', 'y'] {
            let expected = format!("{}…", ch.to_string().repeat(MAX_LINE_CHARS));
            assert!(text.lines().any(|line| line == expected));
        }
        assert!(text.lines().any(|line| line == "stdout end"));
        assert!(text.lines().any(|line| line == "stderr end"));
        assert!(text.len() < 2300);

        let script = format!(
            "i=0; while [ \"$i\" -lt {} ]; do echo line-$i; i=$((i + 1)); done",
            MAX_LINES + 1
        );
        let out = execute(
            dir.path(),
            &[cmd("many", &script)],
            Duration::from_secs(10),
            &sh(),
        );
        assert_eq!(out.state, ChecksState::Passed);
        assert!(out.tail.truncated());
        let text = out.tail.text();
        assert_eq!(text.lines().count(), MAX_LINES);
        assert_eq!(text.lines().next(), Some("line-1"));
    }

    #[test]
    fn execute_cleans_up_background_processes_after_success_and_failure() {
        let dir = tempfile::tempdir().unwrap();
        for (exit, state) in [(0, ChecksState::Passed), (7, ChecksState::Failed)] {
            let script = format!("(sleep 1; touch leaked-{exit}) & echo started; exit {exit}");
            let out = execute(
                dir.path(),
                &[cmd("watcher", &script)],
                Duration::from_secs(10),
                &sh(),
            );
            assert_eq!(out.state, state);
            assert!(out.tail.text().lines().any(|line| line == "started"));
        }
        std::thread::sleep(Duration::from_millis(1200));
        assert!(!dir.path().join("leaked-0").exists());
        assert!(!dir.path().join("leaked-7").exists());
    }

    #[test]
    fn runs_in_different_repositories_take_turns_and_cap_cargo_jobs() {
        let shared = tempfile::tempdir().unwrap();
        let lock = shared.path().join("busy");
        let script = format!(
            "mkdir '{l}' || exit 9; echo \"jobs=$CARGO_BUILD_JOBS\"; sleep 0.3; rmdir '{l}'",
            l = lock.display()
        );
        let runs: Vec<_> = (0..3)
            .map(|_| {
                let script = script.clone();
                std::thread::spawn(move || {
                    let repo = tempfile::tempdir().unwrap();
                    execute(
                        repo.path(),
                        &[cmd("tests", &script)],
                        Duration::from_secs(1),
                        &Shell {
                            take_turns: true,
                            ..sh()
                        },
                    )
                })
            })
            .collect();
        for run in runs {
            let out = run.join().unwrap();
            // Each run's time limit starts at its turn, so waiting doesn't time it out.
            assert_eq!(out.state, ChecksState::Passed, "{}", out.tail.text());
            if std::env::var_os("CARGO_BUILD_JOBS").is_none() {
                assert!(out.tail.text().contains("jobs=4"), "{}", out.tail.text());
            }
        }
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

    fn turn_baseline_daemon() -> (Arc<Daemon>, SessionId) {
        let d = Daemon::open(
            crate::store::Store::open_in_memory().unwrap(),
            crate::default_adapters(),
        )
        .unwrap();
        d.checks.use_shell(sh());
        let native = NativeSessionRef::new(styr_core::ids::AgentKind::Claude, "checked");
        let id = d.set_sharing(&native, true).unwrap();
        (d, id)
    }

    async fn turn_hook(d: &Arc<Daemon>, root: &Path, event: &str) {
        turn_hook_for(d, root, event, "checked", "fix it", None).await;
    }

    #[tokio::test]
    async fn turn_end_reports_an_unreadable_checks_file() {
        let dir = turn_baseline_repo();
        let root = dir.path();
        std::fs::write(root.join(CONFIG_PATH), [0xff]).unwrap();
        std::fs::write(root.join("Makefile"), "test:\n\ttouch inferred-command\n").unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-qm", "unreadable checks"]);
        let (d, id) = turn_baseline_daemon();
        turn_hook(&d, root, "UserPromptSubmit").await;
        turn_hook(&d, root, "Stop").await;
        let briefs = wait_for_checks(&d, &id, |briefs| briefs.len() >= 2);
        let brief = briefs.last().unwrap();
        assert_eq!(brief.state, ChecksState::Error);
        assert!(brief.summary.contains("couldn't read .styrman/checks.toml"));
        assert!(!root.join("inferred-command").exists());
    }

    async fn turn_hook_for(
        d: &Arc<Daemon>,
        root: &Path,
        event: &str,
        native: &str,
        prompt: &str,
        source: Option<&str>,
    ) {
        let reply = d
            .handle_hook(styr_core::adapter::RawHook {
                agent: styr_core::ids::AgentKind::Claude,
                event: event.into(),
                payload: serde_json::json!({
                    "session_id": native,
                    "cwd": root,
                    "prompt": prompt,
                    "source": source,
                    "last_assistant_message": "Done.",
                }),
                launch_id: None,
                agent_pid: None,
                agent_version: None,
                launched_by_styr: false,
                hook_timeout_secs: None,
            })
            .await;
        assert!(reply.exit.is_none() && reply.stdout.is_none(), "{reply:?}");
    }

    fn turn_seq(d: &Daemon, id: &SessionId) -> u64 {
        d.events(id, 0, 1000)
            .unwrap()
            .into_iter()
            .rfind(|event| matches!(event.kind, EventKind::UserMessage { .. }))
            .unwrap()
            .seq
    }

    #[tokio::test]
    async fn turn_baseline_reverts_and_checks_edits_after_the_hook() {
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
        std::fs::write(root.join("lib.txt"), "before").unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-qm", "init"]);

        let (d, id) = turn_baseline_daemon();

        // A turn that changes nothing: no checks.
        turn_hook(&d, root, "UserPromptSubmit").await;
        turn_hook(&d, root, "Stop").await;
        std::thread::sleep(Duration::from_millis(500));
        assert!(wait_for_checks(&d, &id, |_| true).is_empty());

        // A turn that edits a file: running, then the failure.
        turn_hook(&d, root, "UserPromptSubmit").await;
        std::fs::write(root.join("lib.txt"), "changed").unwrap();
        turn_hook(&d, root, "Stop").await;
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
        let run = d.checks_output(&id, &briefs[1].run).await.unwrap();
        assert!(run.output.contains("$ echo"), "{}", run.output);
        assert!(
            d.checks_output(&SessionId::from("other"), &briefs[1].run)
                .await
                .is_err()
        );
        d.revert_turn(&id, turn_seq(&d, &id)).unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("lib.txt")).unwrap(),
            "before"
        );

        // Fixed: passes.
        turn_hook(&d, root, "UserPromptSubmit").await;
        std::fs::remove_file(root.join("broken")).unwrap();
        turn_hook(&d, root, "Stop").await;
        let briefs = wait_for_checks(&d, &id, |b| b.len() >= 4);
        assert_eq!(briefs[3].state, ChecksState::Passed, "{briefs:?}");

        // Turned off for the repository: a changing turn runs nothing.
        let report = d.checks_command(root, ChecksAction::Off, None).unwrap();
        assert!(!report.enabled);
        assert_eq!(
            report.last.map(|l| l.brief.state),
            Some(ChecksState::Passed)
        );
        turn_hook(&d, root, "UserPromptSubmit").await;
        std::fs::write(root.join("lib.txt"), "again").unwrap();
        turn_hook(&d, root, "Stop").await;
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

    #[tokio::test]
    async fn turn_baseline_timeout_disables_undo_and_cannot_fill_the_next_turn() {
        let repo = tempfile::tempdir().unwrap();
        let root = repo.path();
        git(root, &["init", "-q"]);
        std::fs::create_dir(root.join(".styrman")).unwrap();
        std::fs::write(root.join(CONFIG_PATH), "[[check]]\nrun = 'true'\n").unwrap();
        let file = root.join("lib.txt");
        std::fs::write(&file, "before").unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-qm", "init"]);
        let (d, id) = turn_baseline_daemon();
        let (release, pause) = std::sync::mpsc::channel();
        let (finished, late) = tokio::sync::oneshot::channel();
        *d.turn_capture_gate.lock().unwrap() = Some((pause, finished));

        tokio::time::timeout(
            Duration::from_secs(5),
            turn_hook(&d, root, "UserPromptSubmit"),
        )
        .await
        .expect("the hook must return while capture is still blocked");
        std::fs::write(&file, "first edit").unwrap();
        let first = turn_seq(&d, &id);
        turn_hook(&d, root, "Stop").await;
        let error = d.revert_turn(&id, first).unwrap_err();
        assert!(
            error.to_string().contains("capture did not finish in time"),
            "{error:#}"
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "first edit");
        let briefs = wait_for_checks(&d, &id, |b| b.len() >= 2);
        assert_eq!(briefs[1].state, ChecksState::Passed, "{briefs:?}");

        let (release_second, pause_second) = std::sync::mpsc::channel();
        let (finished_second, _) = tokio::sync::oneshot::channel();
        *d.turn_capture_gate.lock().unwrap() = Some((pause_second, finished_second));
        let second_hook = {
            let d = d.clone();
            let root = root.to_owned();
            tokio::spawn(async move { turn_hook(&d, &root, "UserPromptSubmit").await })
        };
        let second = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let seq = turn_seq(&d, &id);
                if seq > first {
                    break seq;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        release.send(()).unwrap();
        late.await.unwrap();
        {
            let state = d.checks.state();
            let start = &state.starts[&id];
            assert_eq!(start.seq, second);
            assert!(start.before.is_none());
        }
        release_second.send(()).unwrap();
        second_hook.await.unwrap();
        std::fs::write(&file, "second edit").unwrap();
        turn_hook(&d, root, "Stop").await;
        let briefs = wait_for_checks(&d, &id, |b| b.len() >= 4);
        assert_eq!(briefs[3].state, ChecksState::Passed, "{briefs:?}");
        let checkpoints = d.checkpoints(&id).unwrap();
        let unavailable = checkpoints.iter().find(|cp| cp.seq == first).unwrap();
        assert_eq!(
            unavailable.too_big.as_deref(),
            Some("the before-turn capture did not finish in time")
        );
        assert!(
            crate::checkpoints::list(root, &id)
                .unwrap()
                .iter()
                .all(|cp| cp.seq != first)
        );
        d.revert_turn(&id, second).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "first edit");
    }

    fn turn_baseline_repo() -> tempfile::TempDir {
        let repo = tempfile::tempdir().unwrap();
        let root = repo.path();
        git(root, &["init", "-q"]);
        std::fs::create_dir(root.join(".styrman")).unwrap();
        std::fs::write(root.join(CONFIG_PATH), "[[check]]\nrun = 'true'\n").unwrap();
        std::fs::write(root.join("lib.txt"), "before").unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-qm", "init"]);
        repo
    }

    #[tokio::test]
    async fn turn_baseline_continues_through_compaction() {
        turn_baseline_checks_continuation("SessionStart", Some("compact")).await;
    }

    #[tokio::test]
    async fn turn_baseline_continues_through_a_second_prompt() {
        turn_baseline_checks_continuation("UserPromptSubmit", None).await;
    }

    async fn turn_baseline_checks_continuation(event: &str, source: Option<&str>) {
        let repo = turn_baseline_repo();
        let root = repo.path();
        let (d, id) = turn_baseline_daemon();
        turn_hook(&d, root, "UserPromptSubmit").await;
        let first = turn_seq(&d, &id);
        std::fs::write(root.join("lib.txt"), "only edit").unwrap();
        turn_hook_for(&d, root, event, "checked", "continue", source).await;
        {
            let state = d.checks.state();
            let start = &state.starts[&id];
            assert_eq!(start.seq, first);
            assert!(start.before.is_some());
        }
        turn_hook(&d, root, "Stop").await;
        let briefs = wait_for_checks(&d, &id, |b| b.len() >= 2);
        assert_eq!(briefs.len(), 2, "{briefs:?}");
        assert_eq!(briefs[1].state, ChecksState::Passed, "{briefs:?}");
        assert_eq!(briefs[0].run, briefs[1].run);
    }

    async fn turn_baseline_force_timeout(d: &Arc<Daemon>, root: &Path, native: &str, prompt: &str) {
        let (release, pause) = std::sync::mpsc::channel();
        let (finished, late) = tokio::sync::oneshot::channel();
        *d.turn_capture_gate.lock().unwrap() = Some((pause, finished));
        tokio::time::timeout(
            Duration::from_secs(5),
            turn_hook_for(d, root, "UserPromptSubmit", native, prompt, None),
        )
        .await
        .expect("the hook must return while capture is still blocked");
        std::fs::write(root.join("timeout-edit.txt"), prompt).unwrap();
        release.send(()).unwrap();
        late.await.unwrap();
        turn_hook_for(d, root, "Stop", native, prompt, None).await;
    }

    #[tokio::test]
    async fn turn_baseline_timeout_warns_when_reverting_an_earlier_turn_and_backups_round_trip() {
        let repo = turn_baseline_repo();
        let root = repo.path();
        let (d, id) = turn_baseline_daemon();
        turn_hook(&d, root, "UserPromptSubmit").await;
        let first = turn_seq(&d, &id);
        let file = root.join("lib.txt");
        let timeout_edit = root.join("timeout-edit.txt");
        std::fs::write(&file, "first edit").unwrap();
        turn_hook(&d, root, "Stop").await;
        assert_eq!(wait_for_checks(&d, &id, |b| b.len() >= 2).len(), 2);
        turn_baseline_force_timeout(&d, root, "checked", "later timeout").await;
        let missed = turn_seq(&d, &id);
        assert_eq!(wait_for_checks(&d, &id, |b| b.len() >= 4).len(), 4);

        let preview = d.preview_revert(&id, first).unwrap();
        assert_eq!(preview.later_turns, ["later timeout"]);
        assert!(preview.diff.contains("timeout-edit.txt"), "{preview:?}");
        let history = d.checkpoints(&id).unwrap();
        assert!(
            history
                .iter()
                .find(|c| c.seq == first)
                .unwrap()
                .files
                .is_empty()
        );
        assert!(
            history
                .iter()
                .find(|c| c.seq == missed)
                .unwrap()
                .too_big
                .is_some()
        );

        let mut target = first;
        for restoring_original in [true, false, true, false] {
            let result = d.revert_turn(&id, target).unwrap();
            assert_eq!(result.reverted_to_seq, target);
            let backup = result.undo_seq.unwrap();
            assert!(backup > missed && backup > target);
            assert_eq!(d.preview_revert(&id, backup).unwrap().seq, backup);
            if restoring_original {
                assert_eq!(std::fs::read_to_string(&file).unwrap(), "before");
                assert!(!timeout_edit.exists());
            } else {
                assert_eq!(std::fs::read_to_string(&file).unwrap(), "first edit");
                assert_eq!(
                    std::fs::read_to_string(&timeout_edit).unwrap(),
                    "later timeout"
                );
            }
            target = backup;
        }
    }

    #[tokio::test]
    async fn turn_baseline_timeout_warns_about_a_peer_in_its_original_checkout() {
        let repo = turn_baseline_repo();
        let root = repo.path();
        let subdir = root.join("subdir");
        std::fs::create_dir(&subdir).unwrap();
        let (d, id) = turn_baseline_daemon();
        turn_hook(&d, root, "UserPromptSubmit").await;
        let first = turn_seq(&d, &id);
        turn_hook(&d, root, "Stop").await;

        let peer = NativeSessionRef::new(styr_core::ids::AgentKind::Claude, "peer");
        let peer_id = d.set_sharing(&peer, true).unwrap();
        turn_baseline_force_timeout(&d, &subdir, "peer", "peer timeout").await;
        assert_eq!(wait_for_checks(&d, &peer_id, |b| b.len() >= 2).len(), 2);
        let different_checkout = turn_baseline_repo();
        d.ingest(
            &SessionUpdate {
                cwd: Some(different_checkout.path().to_owned()),
                ..SessionUpdate::for_native(peer)
            },
            EventSource::Daemon,
            vec![],
        )
        .unwrap();

        let preview = d.preview_revert(&id, first).unwrap();
        assert_eq!(preview.other_sessions, ["claude (peer timeout)"]);
        assert!(preview.diff.contains("timeout-edit.txt"), "{preview:?}");
        let history = d.checkpoints(&id).unwrap();
        assert!(
            history
                .iter()
                .find(|c| c.seq == first)
                .unwrap()
                .files
                .is_empty()
        );
    }

    #[tokio::test]
    async fn turn_baseline_timeout_warns_about_a_peer_in_a_renamed_subfolder() {
        let repo = turn_baseline_repo();
        let root = std::fs::canonicalize(repo.path()).unwrap();
        let subdir = root.join("subdir");
        std::fs::create_dir(&subdir).unwrap();
        let (d, id) = turn_baseline_daemon();
        turn_hook(&d, &root, "UserPromptSubmit").await;
        let first = turn_seq(&d, &id);
        turn_hook(&d, &root, "Stop").await;

        let peer = NativeSessionRef::new(styr_core::ids::AgentKind::Claude, "missing-root");
        d.set_sharing(&peer, true).unwrap();
        let (release, pause) = std::sync::mpsc::channel();
        let (finished, late) = tokio::sync::oneshot::channel();
        *d.turn_capture_gate.lock().unwrap() = Some((pause, finished));
        turn_hook_for(
            &d,
            &subdir,
            "UserPromptSubmit",
            "missing-root",
            "unresolved peer",
            None,
        )
        .await;
        std::fs::write(subdir.join("edit.txt"), "peer edit").unwrap();
        std::fs::rename(&subdir, root.join("renamed")).unwrap();
        turn_hook_for(&d, &root, "Stop", "missing-root", "", None).await;

        let preview = d.preview_revert(&id, first).unwrap();
        assert_eq!(preview.other_sessions, ["claude (unresolved peer)"]);
        assert!(preview.diff.contains("renamed/edit.txt"));
        assert!(
            d.checkpoints(&id)
                .unwrap()
                .iter()
                .find(|c| c.seq == first)
                .unwrap()
                .files
                .is_empty()
        );
        release.send(()).unwrap();
        late.await.unwrap();
    }

    #[tokio::test]
    async fn turn_baseline_reuses_unchanged_trees_without_evicting_older_undo_states() {
        let repo = turn_baseline_repo();
        let root = repo.path();
        let (d, id) = turn_baseline_daemon();
        d.checks_command(root, ChecksAction::Off, None).unwrap();
        turn_hook(&d, root, "UserPromptSubmit").await;
        let first = turn_seq(&d, &id);
        let file = root.join("lib.txt");
        std::fs::write(&file, "edited").unwrap();
        turn_hook(&d, root, "Stop").await;
        for _ in 0..51 {
            turn_hook(&d, root, "UserPromptSubmit").await;
            turn_hook(&d, root, "Stop").await;
        }
        let last = turn_seq(&d, &id);
        let refs = crate::checkpoints::list(root, &id).unwrap();
        assert_eq!(refs.len(), 2, "{refs:?}");
        let history = d.checkpoints(&id).unwrap();
        assert_eq!(history.len(), 52);
        assert!(history.iter().any(|c| c.seq == last && c.too_big.is_none()));
        assert!(
            history
                .iter()
                .any(|c| c.seq == first && c.files == ["lib.txt"])
        );
        assert_eq!(d.preview_revert(&id, last).unwrap().seq, last);
        d.revert_turn(&id, first).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "before");
        d.revert_turn(&id, last).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "edited");
    }

    #[tokio::test]
    async fn queued_checks_measure_the_checkout_at_execution_and_reopen() {
        use crate::store::Store;
        use styr_core::ids::AgentKind;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        let linked = dir.path().join("linked");
        std::fs::create_dir(&root).unwrap();
        git(&root, &["init", "-q"]);
        std::fs::create_dir(root.join(".styrman")).unwrap();
        std::fs::write(
            root.join(CONFIG_PATH),
            r#"
timeout = 15
[[check]]
run = "cat tracked; if [ ! -f ../released ]; then touch ../started; while [ ! -f ../released ]; do sleep 0.05; done; fi"
"#,
        )
        .unwrap();
        let tracked = root.join("tracked");
        std::fs::write(&tracked, "at enqueue\n").unwrap();
        git(&root, &["add", "-f", CONFIG_PATH, "tracked"]);
        git(&root, &["commit", "-qm", "init"]);
        git(
            &root,
            &[
                "worktree",
                "add",
                "--detach",
                linked.to_str().unwrap(),
                "HEAD",
            ],
        );
        let at_enqueue = checkout_fingerprint(&root).unwrap();

        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        d.checks.use_shell(sh());
        let native = NativeSessionRef::new(AgentKind::Claude, "freshness");
        let update = SessionUpdate {
            cwd: Some(root.clone()),
            ..SessionUpdate::for_native(native.clone())
        };
        d.ingest(&update, EventSource::Daemon, vec![]).unwrap();
        let session = d.set_sharing(&native, true).unwrap();
        d.checks_rerun(&session).unwrap();
        let started = Instant::now();
        while !dir.path().join("started").exists() {
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "checks did not start"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        d.checks_rerun(&session).unwrap();
        std::fs::write(&tracked, "at execution\n").unwrap();
        let at_execution = checkout_fingerprint(&root).unwrap();
        assert_ne!(at_enqueue, at_execution);
        std::fs::write(dir.path().join("released"), "").unwrap();

        let briefs = wait_for_checks(&d, &session, |b| b.len() >= 4);
        assert_eq!(briefs.len(), 4, "{briefs:?}");
        let first = &briefs[1].run;
        let queued = &briefs[3].run;
        assert_eq!(briefs[1].state, ChecksState::Passed);
        assert_eq!(briefs[3].state, ChecksState::Passed);
        assert_eq!(
            d.checks_output(&session, first).await.unwrap().freshness,
            Some(ChecksFreshness::Unknown)
        );
        let checked = d.checks_output(&session, queued).await.unwrap();
        assert_eq!(checked.freshness, Some(ChecksFreshness::Matches));
        assert!(checked.output.lines().any(|line| line == "at execution"));
        assert_eq!(
            d.lock().store.checks_run(queued).unwrap().unwrap().baseline,
            Some(at_execution)
        );

        std::fs::write(linked.join("tracked"), "edit in linked checkout\n").unwrap();
        assert_eq!(
            d.checks_output(&session, queued).await.unwrap().freshness,
            Some(ChecksFreshness::Matches)
        );
        std::fs::write(&tracked, "edit after the check\n").unwrap();
        assert_eq!(
            d.checks_output(&session, queued).await.unwrap().freshness,
            Some(ChecksFreshness::Changed)
        );
        let report = d.checks_command(&root, ChecksAction::Show, None).unwrap();
        assert_eq!(
            report.last.unwrap().freshness,
            Some(ChecksFreshness::Changed)
        );

        let mut legacy = checked;
        legacy.brief.run = "legacy".into();
        d.lock().store.save_checks_run(&legacy, None, None).unwrap();
        assert_eq!(
            d.checks_output(&session, "legacy").await.unwrap().freshness,
            Some(ChecksFreshness::Unknown)
        );

        std::fs::write(root.join(CONFIG_PATH), "[[check]]\nrun = 'kill -TERM $$'\n").unwrap();
        let report = d.checks_command(&root, ChecksAction::Run, None).unwrap();
        let interrupted = report.last.unwrap();
        assert_eq!(interrupted.brief.state, ChecksState::Failed);
        assert_eq!(interrupted.freshness, Some(ChecksFreshness::Unknown));

        std::fs::rename(&root, dir.path().join("moved")).unwrap();
        assert_eq!(
            d.checks_output(&session, queued).await.unwrap().freshness,
            Some(ChecksFreshness::Unknown)
        );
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
    fn line_ending_warnings_still_allow_a_freshness_match() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "-q"]);
        git(root, &["config", "core.autocrlf", "true"]);
        git(root, &["config", "core.safecrlf", "warn"]);
        std::fs::write(root.join("tracked.txt"), "original\r\n").unwrap();
        git(root, &["add", "tracked.txt"]);
        git(root, &["commit", "-qm", "initial"]);
        std::fs::write(root.join("tracked.txt"), "edited\n").unwrap();
        std::fs::create_dir(root.join(".styrman")).unwrap();
        std::fs::write(root.join(CONFIG_PATH), "[[check]]\nrun = 'true'\n").unwrap();
        let (_, warnings) = crate::changes::git_for_with_stderr(
            root,
            &["diff", "--binary", "HEAD", "--"],
            GIT_TIMEOUT,
        )
        .unwrap();
        assert!(String::from_utf8_lossy(&warnings).contains("LF will be replaced by CRLF"));

        let d = Daemon::open(crate::store::Store::open_in_memory().unwrap(), vec![]).unwrap();
        d.checks.use_shell(sh());
        let run = d
            .checks_command(root, ChecksAction::Run, None)
            .unwrap()
            .last
            .unwrap();
        assert_eq!(run.brief.state, ChecksState::Passed);
        assert_eq!(run.freshness, Some(ChecksFreshness::Matches));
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

    #[tokio::test]
    async fn incomplete_fingerprint_shows_unknown_and_does_not_skip_automatic_checks() {
        use styr_testkit::ClaudeScript;

        let dir = turn_baseline_repo();
        let root = dir.path();
        let (d, id) = turn_baseline_daemon();
        std::fs::write(root.join(CONFIG_PATH), "[[check]]\nrun = 'echo checked'\n").unwrap();
        git(root, &["add", CONFIG_PATH]);
        git(root, &["commit", "-qm", "checks command"]);

        for index in 0..MAX_UNTRACKED_FILES {
            std::fs::write(root.join(format!("untracked-{index:04}")), "").unwrap();
        }
        let baseline = checkout_fingerprint(root).expect("exactly at the fingerprint limit");
        let legacy_baseline = baseline.strip_prefix(COMPLETE_AT_LIMIT_PREFIX).unwrap();
        assert_eq!(
            checkout_freshness(root, Some(legacy_baseline)),
            ChecksFreshness::Unknown
        );
        assert_eq!(
            checkout_freshness(root, Some(&baseline)),
            ChecksFreshness::Matches
        );
        let outside_limit = root.join("zz-last");
        std::fs::write(&outside_limit, "").unwrap();
        assert_eq!(fingerprint(root), Some(Fingerprint::Incomplete));
        assert_eq!(
            checkout_freshness(root, Some(&baseline)),
            ChecksFreshness::Unknown
        );

        let mut script = ClaudeScript::new("checked", root.to_string_lossy());
        let (event, payload) = script.prompt("change the last file");
        let reply = d
            .handle_hook(styr_core::adapter::RawHook {
                agent: styr_core::ids::AgentKind::Claude,
                event,
                payload,
                launch_id: None,
                agent_pid: None,
                agent_version: None,
                launched_by_styr: false,
                hook_timeout_secs: None,
            })
            .await;
        assert!(reply.exit.is_none() && reply.stdout.is_none(), "{reply:?}");
        std::fs::write(outside_limit, "changed").unwrap();
        turn_hook(&d, root, "Stop").await;
        let briefs = wait_for_checks(&d, &id, |briefs| briefs.len() >= 2);
        assert_eq!(
            briefs.last().map(|brief| brief.state),
            Some(ChecksState::Passed)
        );
        let run = d
            .checks_output(&id, &briefs.last().unwrap().run)
            .await
            .unwrap();
        assert_eq!(run.freshness, Some(ChecksFreshness::Unknown));
    }
}
