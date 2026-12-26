//! Work items: the features a session is working on, shown as the "Work" strip
//! above its conversation in the app. styrd creates them when a session starts a
//! helper; the agent renames them and moves them along with `styr work`.

use crate::event::TimestampMs;
use crate::ids::SessionId;
use serde::{Deserialize, Serialize};

/// Where a piece of work is. Only `writing`, `review` and `fixing` are set by
/// styrd itself (from helpers starting); the rest are the agent's or the owner's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkStage {
    Writing,
    Review,
    Fixing,
    Checks,
    Ready,
    Installed,
    NeedsYou,
    Dropped,
}

impl WorkStage {
    pub const ALL: [WorkStage; 8] = [
        Self::Writing,
        Self::Review,
        Self::Fixing,
        Self::Checks,
        Self::Ready,
        Self::Installed,
        Self::NeedsYou,
        Self::Dropped,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Writing => "writing",
            Self::Review => "review",
            Self::Fixing => "fixing",
            Self::Checks => "checks",
            Self::Ready => "ready",
            Self::Installed => "installed",
            Self::NeedsYou => "needs_you",
            Self::Dropped => "dropped",
        }
    }

    /// `needs-you`, `needs_you` and `Needs You` all mean the same stage.
    pub fn parse(text: &str) -> Option<Self> {
        let key = text.trim().to_ascii_lowercase().replace(['-', ' '], "_");
        Self::ALL.into_iter().find(|s| s.as_str() == key)
    }

    /// Finished one way or the other: a new helper starts a new item, not this one.
    pub fn is_closed(self) -> bool {
        matches!(self, Self::Installed | Self::Dropped)
    }
}

impl std::fmt::Display for WorkStage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkItem {
    pub id: String,
    /// The session the work belongs to (the one that started its helpers).
    pub session: SessionId,
    pub title: String,
    pub stage: WorkStage,
    /// One line on where it stands.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Short steps from the initial helper brief or an explicit edit.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outline: Vec<String>,
    /// Helper sessions that worked on it, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub helpers: Vec<SessionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    pub updated_ms: TimestampMs,
    /// What styrd reads from the helpers and checks each time it sends the item.
    #[serde(flatten)]
    pub derived: WorkDerived,
}

/// The live part of a work item: never stored, derived from its helpers' state and
/// the checks runs of their sessions and worktrees each time the item is read.
/// None of it moves the stage: Ready and Installed are only ever set explicitly.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkDerived {
    /// Every helper has stopped (its turn ended or the session ended). The app
    /// shows "helper finished" until the agent marks the item.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub helpers_finished: bool,
    /// A helper waiting on an open permission or question: the item needs you,
    /// whatever its stage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asking: Option<SessionId>,
    /// The latest checks run of a helper's session or own worktree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checks: Option<crate::checks::ChecksBrief>,
    /// Every stage the item entered, oldest first (kept apart from the item's row).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<WorkStep>,
    /// The newest thing to say about it: a helper's status, the note, or a checks
    /// run, whichever is most recent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest: Option<WorkLatest>,
    /// The first sentence of the latest thing a helper said, for the row's second
    /// line when there's no note. Never a command or tool call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// What has to hold before it's ready (`styr work need`), with the evidence
    /// for each.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conditions: Vec<WorkCondition>,
    /// When the current stage usually ends. `None` with too little history, or
    /// while it waits for someone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time: Option<WorkTime>,
    /// Nothing changed for over a day and no helper is working: "Idle 3 days ·
    /// helper waiting". Shown in place of "Updated 3 days ago".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle: Option<String>,
}

/// What can prove a condition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConditionKind {
    /// A passing checks run of the checkout as it is now.
    Checks,
    /// Only the owner saying so.
    Owner,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConditionState {
    Verified,
    /// An agent says so; nothing confirms it.
    Reported,
    /// There is evidence, but the work or checkout changed after it.
    Stale,
    Failed,
    Missing,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkCondition {
    pub text: String,
    pub kind: ConditionKind,
    /// The check a `checks` condition needs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<String>,
    pub state: ConditionState,
    /// The checks run or the owner's confirmation behind the state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<String>,
    /// What an agent reported, never counted as verified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim: Option<String>,
    /// When the evidence is from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at_ms: Option<TimestampMs>,
}

/// The current stage, against how long it took before (same repo and size).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkTime {
    /// When it usually ends.
    pub due_ms: TimestampMs,
    /// After this it is slower than usual.
    pub slow_ms: TimestampMs,
}

impl WorkTime {
    /// "about 20 min left", "due about now" or "slower than usual".
    pub fn label(&self, now_ms: TimestampMs) -> String {
        if now_ms > self.slow_ms {
            return "slower than usual".into();
        }
        let minutes = (self.due_ms - now_ms) / 60_000;
        match minutes {
            ..1 => "due about now".into(),
            1..5 => "a few min left".into(),
            // Rounded: the history isn't more exact than this.
            5..90 => format!("about {} min left", (minutes + 2) / 5 * 5),
            _ => format!("about {} h left", (minutes + 30) / 60),
        }
    }
}

/// "2 of 3 verified · device tap test missing"; `None` without conditions.
pub fn verified_line(conditions: &[WorkCondition]) -> Option<String> {
    if conditions.is_empty() {
        return None;
    }
    let verified = conditions
        .iter()
        .filter(|c| c.state == ConditionState::Verified)
        .count();
    let mut line = format!("{verified} of {} verified", conditions.len());
    if let Some(open) = conditions
        .iter()
        .find(|c| c.state != ConditionState::Verified)
    {
        let word = match open.state {
            ConditionState::Reported => "only reported",
            ConditionState::Stale => "out of date",
            ConditionState::Failed => "failed",
            ConditionState::Missing | ConditionState::Verified => "missing",
        };
        line.push_str(&format!(" · {} {word}", open.text));
    }
    Some(line)
}

/// The item entered `stage` at `at_ms`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkStep {
    pub stage: WorkStage,
    pub at_ms: TimestampMs,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkLatest {
    /// "Codex: Running cargo test", "Checks: 214 tests pass", or the note.
    pub text: String,
    pub at_ms: TimestampMs,
}

impl WorkItem {
    /// The stage as people see it: a helper waiting for an answer means needs you.
    pub fn shown_stage(&self) -> WorkStage {
        if self.derived.asking.is_some() && !self.stage.is_closed() {
            WorkStage::NeedsYou
        } else {
            self.stage
        }
    }
}

/// Where a row of the Work list goes: needs you first, then what's running, then
/// ready and recently finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkGroup {
    NeedsYou,
    Active,
    Recent,
}

/// One row of the Work list across sessions (`ServerMsg::WorkOverview`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WorkEntry {
    /// A session's work item (as in its Work strip).
    Feature {
        group: WorkGroup,
        item: WorkItem,
        /// The repository folder's name, for the row.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        repo: Option<String>,
    },
    /// A recurring job's run (opens in Jobs).
    Job {
        group: WorkGroup,
        run: String,
        repo: String,
        repo_name: String,
        job: String,
        /// `JobOutcome` as text: running, queued, ready, failed, no_change, skipped.
        outcome: String,
        /// Waiting for you to review it (or, while running, for an answer in its terminal).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        waiting: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
        at_ms: TimestampMs,
    },
    /// A night run (opens in Night Runs).
    Night {
        group: WorkGroup,
        id: String,
        title: String,
        /// `NightState` as text.
        state: String,
        folder: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        at_ms: TimestampMs,
    },
}

impl WorkEntry {
    pub fn group(&self) -> WorkGroup {
        match self {
            Self::Feature { group, .. } | Self::Job { group, .. } | Self::Night { group, .. } => {
                *group
            }
        }
    }

    /// When it last changed, newest first within a group.
    pub fn at_ms(&self) -> TimestampMs {
        match self {
            Self::Feature { item, .. } => item
                .derived
                .latest
                .as_ref()
                .map_or(item.updated_ms, |l| l.at_ms.max(item.updated_ms)),
            Self::Job { at_ms, .. } | Self::Night { at_ms, .. } => *at_ms,
        }
    }
}

/// Counts for the session list's one Work line ("1 needs you · 3 active · 1 ready").
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkCounts {
    #[serde(default)]
    pub needs_you: u32,
    #[serde(default)]
    pub active: u32,
    /// Features marked ready to install, and night runs with a fresh report.
    #[serde(default)]
    pub ready: u32,
}

/// The Work list across this machine's sessions, jobs and nights, as one device
/// may see it: bounded, ordered by group then newest, and complete each time
/// (it replaces the previous one).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkOverview {
    #[serde(default)]
    pub counts: WorkCounts,
    #[serde(default)]
    pub entries: Vec<WorkEntry>,
    /// Rows left out past the bound.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub more: u32,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// `styr work …` (`Request::Work`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum WorkAction {
    List,
    Add {
        title: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stage: Option<WorkStage>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    /// `item` is an id, a number from `styr work list`, or a title.
    Set {
        item: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stage: Option<WorkStage>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        /// Semicolon-separated bullets. An empty string clears the outline.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outline: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        commit: Option<String>,
    },
    /// Replace the completion conditions: semicolon-separated, `checks:` in
    /// front for one a checks run proves. An empty string clears them.
    Need {
        item: String,
        conditions: String,
    },
    /// An agent's claim about a condition (its text or number).
    Report {
        item: String,
        condition: String,
        text: String,
    },
    /// The owner confirms a condition, or takes the confirmation back.
    Confirm {
        item: String,
        condition: String,
        #[serde(default)]
        undo: bool,
    },
}

pub const OUTLINE_LINES: usize = 4;
pub const OUTLINE_CHARS: usize = 80;

/// Preserve the caller's words, punctuation and spacing. Prefer a word boundary,
/// but keep a prefix if the first word alone is longer than the limit.
pub fn outline_prefix(text: &str) -> &str {
    let Some((end, next)) = text.char_indices().nth(OUTLINE_CHARS) else {
        return text;
    };
    let prefix = &text[..end];
    if !next.is_whitespace()
        && let Some(boundary) = prefix.rfind(char::is_whitespace)
    {
        return prefix[..boundary].trim_end();
    }
    prefix.trim_end()
}

/// Explicit edits are literal. Only an intentionally empty argument clears them.
/// Both the CLI and the daemon use this to agree on what was saved.
pub fn parse_outline(text: &str) -> Result<(Vec<String>, bool), &'static str> {
    let mut bullets = Vec::new();
    let mut cut = false;
    for part in text.split(';').map(str::trim).filter(|s| !s.is_empty()) {
        if bullets.len() == OUTLINE_LINES {
            cut = true;
            break;
        }
        let bullet = outline_prefix(part);
        cut |= bullet.len() < part.len();
        bullets.push(bullet.to_owned());
    }
    if bullets.is_empty() && !text.is_empty() {
        return Err("outline has no steps. Use --outline \"\" to clear it");
    }
    Ok((bullets, cut))
}

/// The longest title styrd derives from a brief.
pub const TITLE_CHARS: usize = 48;
/// The longest status line taken from what a helper said.
pub const STATUS_CHARS: usize = 70;

/// A short title for a helper's brief, naming the feature: its `GOAL:` line, else
/// a `Task:`, `Fix:` or `Feature:` line, else its first imperative sentence,
/// else its first sentence. Lead-ins ("Context:", "You are…", greetings) and the
/// rules, files and don't lists are skipped. Markdown is stripped and it is cut
/// at a word to about 48 characters.
pub fn title_from_brief(brief: &str) -> Option<String> {
    let paragraphs = paragraphs(brief);
    let title = paragraphs
        .iter()
        .find(|p| p.kind == Part::Goal)
        .or_else(|| paragraphs.iter().find(|p| p.kind == Part::Named))
        .and_then(|p| sentences(&p.text).into_iter().next())
        .or_else(|| {
            paragraphs
                .iter()
                .filter(|p| p.kind != Part::Aside)
                .flat_map(|p| sentences(&p.text))
                .find(|s| is_imperative(s))
        })
        .or_else(|| {
            // Nothing to go on: the first thing said that isn't a lead-in, and
            // failing that the lead-in itself.
            [Part::Body, Part::LeadIn, Part::Aside]
                .into_iter()
                .find_map(|kind| {
                    paragraphs
                        .iter()
                        .filter(|p| p.kind == kind)
                        .flat_map(|p| sentences(&p.text))
                        .find(|s| !is_greeting(s))
                })
        })?;
    let title = title.strip_prefix("Please ").unwrap_or(&title);
    let title = title.trim_end_matches(['.', ':', '!', ';', ',']);
    Some(shorten(&capitalized(title), TITLE_CHARS))
}

/// The first sentence of what a helper said, as one short status line. `None` for
/// nothing to show (only code, inline or fenced, or only markdown).
pub fn status_from_message(text: &str) -> Option<String> {
    let mut fenced = false;
    let line = text.lines().find_map(|line| {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
            return None;
        }
        if fenced {
            return None;
        }
        let line = plain_start(line);
        says_something(line).then_some(line)
    })?;
    let sentence = sentences(line).into_iter().find(|s| says_something(s))?;
    Some(shorten(
        plain(&sentence).trim_end_matches(['.', ':']),
        STATUS_CHARS,
    ))
}

/// Words outside inline code: a command on its own is not a status.
fn says_something(text: &str) -> bool {
    let mut text = text.to_owned();
    while text.contains("``") {
        text = text.replace("``", "`");
    }
    text.split('`')
        .step_by(2)
        .any(|outside| outside.chars().any(char::is_alphanumeric))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Part {
    /// A `GOAL:` or `Objective:` line, which wins over the other named ones.
    Goal,
    /// A `Task:`, `Fix:` or `Feature:` line.
    Named,
    Body,
    /// Background or who the reader is: only its imperative sentences count.
    LeadIn,
    /// Rules, files and don'ts: never the feature.
    Aside,
}

struct Paragraph {
    kind: Part,
    text: String,
}

/// The brief as paragraphs: hard-wrapped lines joined, list items and labelled
/// lines on their own. A label alone on its line ("RULES:", "## Task") covers
/// what follows it.
fn paragraphs(brief: &str) -> Vec<Paragraph> {
    let mut out: Vec<Paragraph> = Vec::new();
    // The kind the lines under the last label have.
    let mut section = Part::Body;
    let mut open = false;
    let mut fenced = false;
    // The last line was blank; the last line was a label with nothing after it.
    let (mut blank, mut bare) = (false, false);
    for raw in brief.lines() {
        let trimmed = raw.trim();
        if trimmed.starts_with("```") {
            fenced = !fenced;
            open = false;
            continue;
        }
        if fenced {
            continue;
        }
        let line = plain(trimmed);
        if line.is_empty() {
            open = false;
            blank = true;
            continue;
        }
        let heading = trimmed.starts_with('#');
        let item = plain_start(trimmed) != trimmed;
        // A blank line ends a label's section: except right after a bare label,
        // and a list goes on after it.
        if std::mem::take(&mut blank) && !bare && !item {
            section = Part::Body;
        }
        bare = false;
        if let Some((kind, rest)) = label(&line, heading) {
            section = kind;
            bare = rest.is_empty();
            open = !rest.is_empty() && !heading;
            if !rest.is_empty() {
                out.push(Paragraph { kind, text: rest });
                // The label's own line was the whole of the named thing.
                if matches!(section, Part::Goal | Part::Named) {
                    section = Part::Body;
                }
            }
            continue;
        }
        if heading {
            section = Part::Body;
        }
        let kind = match section {
            // The line after a bare "Task:" is the task.
            named @ (Part::Goal | Part::Named) => {
                section = Part::Body;
                named
            }
            Part::Body if is_lead_in(&line) => Part::LeadIn,
            other => other,
        };
        match out.last_mut() {
            Some(last) if open && !item && !heading => {
                last.text.push(' ');
                last.text.push_str(&line);
            }
            _ => out.push(Paragraph { kind, text: line }),
        }
        open = !heading;
    }
    out
}

/// `line` without its leading markdown: headings, bullets, quotes and numbers.
fn plain_start(line: &str) -> &str {
    let mut rest = line.trim();
    loop {
        let before = rest;
        rest = rest.trim_start_matches(['#', '>']).trim_start();
        for bullet in ["- ", "* ", "+ ", "• "] {
            rest = rest.strip_prefix(bullet).unwrap_or(rest).trim_start();
        }
        let after_digits = rest.trim_start_matches(|c: char| c.is_ascii_digit());
        if after_digits.len() < rest.len()
            && let Some(after) = after_digits
                .strip_prefix(". ")
                .or_else(|| after_digits.strip_prefix(") "))
        {
            rest = after.trim_start();
        }
        if rest == before {
            return rest;
        }
    }
}

/// `line` as plain text: no leading markers, emphasis, backticks or link targets.
fn plain(line: &str) -> String {
    let mut text = plain_start(line)
        .replace("**", "")
        .replace("__", "")
        .replace('`', "");
    while let Some(middle) = text.find("](") {
        let Some(start) = text[..middle].rfind('[') else {
            break;
        };
        let Some(end) = text[middle..].find(')') else {
            break;
        };
        let label = text[start + 1..middle].to_owned();
        text.replace_range(start..=middle + end, &label);
    }
    text.trim_matches(['*', ' ', '\t']).to_owned()
}

/// What a label at the start of `line` says it is, and the text after it. A
/// heading ("## Rules") needs no colon.
fn label(line: &str, heading: bool) -> Option<(Part, String)> {
    let (name, rest) = match line.split_once(':') {
        Some((name, rest)) => (name, rest),
        None if heading => (line, ""),
        // "RULES" or "DONT" shouting on a line of its own.
        None if line.chars().all(|c| !c.is_lowercase()) => (line, ""),
        None => return None,
    };
    // "RULES (read these)" is still RULES.
    let name = name.split(" (").next()?.trim().to_ascii_lowercase();
    let kind = match name.as_str() {
        "goal" | "objective" => Part::Goal,
        "task" | "fix" | "feature" | "your task" | "the task" => Part::Named,
        "context" | "background" => Part::LeadIn,
        "rules" | "files" | "dont" | "don't" | "do not" | "done" | "seen" => Part::Aside,
        "do" => Part::Body,
        _ => return None,
    };
    Some((kind, rest.trim().to_owned()))
}

/// Who the reader is, who is writing, or a hello.
fn is_lead_in(line: &str) -> bool {
    let lower = line.to_lowercase();
    [
        "you are ",
        "you're ",
        "you’re ",
        "from the lead",
        "this is the lead",
    ]
    .iter()
    .any(|start| lower.starts_with(start))
        || is_greeting(line)
}

fn is_greeting(sentence: &str) -> bool {
    let words: Vec<_> = sentence.split_whitespace().collect();
    words.len() <= 4
        && words.first().is_some_and(|w| {
            ["hi", "hello", "hey", "thanks"].contains(
                &w.trim_end_matches([',', '!', '.', ':'])
                    .to_lowercase()
                    .as_str(),
            )
        })
}

/// Verbs a request starts with. "Read AGENTS.md" and "Work in your worktree"
/// are how to work, not what on.
const VERBS: &[&str] = &[
    "add",
    "allow",
    "analyse",
    "analyze",
    "audit",
    "build",
    "change",
    "check",
    "clean",
    "continue",
    "create",
    "cut",
    "debug",
    "design",
    "document",
    "draft",
    "draw",
    "enable",
    "ensure",
    "explore",
    "export",
    "extend",
    "extract",
    "find",
    "finish",
    "fix",
    "give",
    "handle",
    "hide",
    "implement",
    "improve",
    "import",
    "investigate",
    "keep",
    "let",
    "make",
    "merge",
    "migrate",
    "move",
    "perform",
    "polish",
    "port",
    "prepare",
    "record",
    "redesign",
    "reduce",
    "refactor",
    "remove",
    "rename",
    "replace",
    "research",
    "restore",
    "review",
    "rework",
    "rewrite",
    "run",
    "set",
    "share",
    "ship",
    "show",
    "simplify",
    "speed",
    "split",
    "stop",
    "support",
    "test",
    "tidy",
    "turn",
    "update",
    "upgrade",
    "verify",
    "wire",
    "write",
];

fn is_imperative(sentence: &str) -> bool {
    let sentence = sentence.strip_prefix("Please ").unwrap_or(sentence);
    sentence.split_whitespace().next().is_some_and(|word| {
        VERBS.contains(&word.trim_end_matches([',', ':']).to_lowercase().as_str())
    })
}

/// `text` split after ".", "!" or "?" where a new sentence starts.
fn sentences(text: &str) -> Vec<String> {
    let words: Vec<_> = text.split_whitespace().collect();
    let mut out = Vec::new();
    let mut sentence: Vec<&str> = Vec::new();
    for (i, word) in words.iter().enumerate() {
        sentence.push(word);
        let lower = word.to_lowercase();
        let ends = word.ends_with(['.', '!', '?'])
            && !["e.g.", "i.e.", "vs.", "etc."]
                .iter()
                .any(|short| lower.ends_with(short))
            && words
                .get(i + 1)
                .is_none_or(|next| !next.starts_with(char::is_lowercase));
        if ends {
            out.push(sentence.join(" "));
            sentence.clear();
        }
    }
    if !sentence.is_empty() {
        out.push(sentence.join(" "));
    }
    out
}

/// With a capital first letter, leaving names like "iOS" or "styr-core" as written.
fn capitalized(text: &str) -> String {
    let plain_word = text
        .split_whitespace()
        .next()
        .is_some_and(|w| w.chars().all(|c| c.is_ascii_lowercase()));
    let mut chars = text.chars();
    match chars.next() {
        Some(first) if plain_word => first.to_uppercase().chain(chars).collect(),
        _ => text.to_owned(),
    }
}

/// At most `max` characters, cut at a word with an ellipsis.
pub fn shorten(text: &str, max: usize) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() <= max {
        return text;
    }
    let cut: String = text.chars().take(max.saturating_sub(1)).collect();
    let cut = match cut.rfind(' ') {
        Some(i) if i >= max / 2 => &cut[..i],
        _ => cut.as_str(),
    };
    format!("{}…", cut.trim_end_matches([' ', ',', ';', ':', '.', '-']))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles_come_from_the_goal_line_or_the_first_line() {
        assert_eq!(
            title_from_brief("GOAL: A \"Work\" strip in the conversation view\n\nFILES: x")
                .as_deref(),
            Some("A \"Work\" strip in the conversation view")
        );
        assert_eq!(
            title_from_brief("\n## Fix the login bug\nmore").as_deref(),
            Some("Fix the login bug")
        );
        assert_eq!(
            title_from_brief("Context first\n**Goal:** ship it").as_deref(),
            Some("Ship it")
        );
        assert_eq!(title_from_brief("  \n "), None);
        let long = title_from_brief(&"word ".repeat(40)).unwrap();
        assert!(
            long.chars().count() <= TITLE_CHARS && long.ends_with('…'),
            "{long}"
        );
    }

    #[test]
    fn a_brief_that_opens_with_context_is_titled_by_what_it_asks() {
        let lunta = "Context: Lunta is a reference manager for scientific papers, a Mac and\n\
            iPhone app. Your worktree is already set up.\n\n\
            RULES:\n- Run `git diff --check` before you finish.\n\n\
            Fix the duplicate check when importing a PDF twice. Then add a test.\n\
            FILES: app/import.js";
        assert_eq!(
            title_from_brief(lunta).as_deref(),
            Some("Fix the duplicate check when importing a PDF…")
        );
        // An imperative inside the context paragraph counts; the rest doesn't.
        assert_eq!(
            title_from_brief("Context: Lunta is a reference manager. Add dark mode.").as_deref(),
            Some("Add dark mode")
        );
        assert_eq!(
            title_from_brief("Hi!\nYou are a helper in Lunta.\nPlease **fix** the `cite` button.")
                .as_deref(),
            Some("Fix the cite button")
        );
    }

    #[test]
    fn work_outline_edits_are_literal_and_report_limits() {
        let (bullets, cut) = parse_outline(
            " Show git branch in the row; styr send retries; iOS/Mac  and/or; `cargo test` ",
        )
        .unwrap();
        assert_eq!(
            bullets,
            [
                "Show git branch in the row",
                "styr send retries",
                "iOS/Mac  and/or",
                "`cargo test`"
            ]
        );
        assert!(!cut);
        assert!(parse_outline(" ; ").is_err());
        assert_eq!(parse_outline("").unwrap(), (vec![], false));
        let word = "å".repeat(80);
        let (bullets, cut) = parse_outline(&format!("{word}ä; b; c; d; e")).unwrap();
        assert_eq!(bullets, [word.as_str(), "b", "c", "d"]);
        assert!(cut);
        assert!(parse_outline("a;b;c;d;e").unwrap().1);
        assert_eq!(
            parse_outline(&format!("First {word}")).unwrap(),
            (vec!["First".into()], true)
        );
    }

    #[test]
    fn a_named_line_wins_over_what_comes_before_it() {
        let brief = "From the lead: Tidy things later.\n\
            GOAL: A compact Work strip. It says which feature is on.\nFILES: x";
        assert_eq!(
            title_from_brief(brief).as_deref(),
            Some("A compact Work strip")
        );
        assert_eq!(
            title_from_brief("## Task\n\nShare a [deck](https://x.y/z) link").as_deref(),
            Some("Share a deck link")
        );
        assert_eq!(
            title_from_brief("Feature: offline reading").as_deref(),
            Some("Offline reading")
        );
    }

    #[test]
    fn a_goal_line_wins_over_an_earlier_task_line() {
        assert_eq!(
            title_from_brief("Task: Check setup\nGOAL: Fix duplicate replies").as_deref(),
            Some("Fix duplicate replies")
        );
        assert_eq!(
            title_from_brief("Fix: the tests\n\nObjective: Offline reading").as_deref(),
            Some("Offline reading")
        );
    }

    #[test]
    fn inline_code_alone_is_no_status() {
        assert_eq!(status_from_message("`git diff --check`"), None);
        assert_eq!(status_from_message("- **`cargo test`**.\n``ls``"), None);
        assert_eq!(
            status_from_message("1. `git status`\nThe tree is clean.").as_deref(),
            Some("The tree is clean")
        );
        assert_eq!(
            status_from_message("`git diff --check`. Nothing to report.").as_deref(),
            Some("Nothing to report")
        );
    }

    #[test]
    fn a_plain_prompt_is_its_own_title() {
        assert_eq!(
            title_from_brief("speed up the night chart").as_deref(),
            Some("Speed up the night chart")
        );
        assert_eq!(
            title_from_brief("Why is the build slow?").as_deref(),
            Some("Why is the build slow?")
        );
    }

    #[test]
    fn a_status_is_the_first_sentence_said() {
        assert_eq!(
            status_from_message("\n## Done. All 41 tests pass\nmore").as_deref(),
            Some("Done")
        );
        assert_eq!(
            status_from_message("```sh\ncargo test\n```\n- Now testing the **import** sheet.")
                .as_deref(),
            Some("Now testing the import sheet")
        );
        assert_eq!(status_from_message("```\ncode\n```"), None);
        let long = status_from_message(&"word ".repeat(40)).unwrap();
        assert!(long.chars().count() <= STATUS_CHARS, "{long}");
    }

    #[test]
    fn stages_parse_loosely() {
        assert_eq!(WorkStage::parse("needs-you"), Some(WorkStage::NeedsYou));
        assert_eq!(WorkStage::parse(" Ready "), Some(WorkStage::Ready));
        assert_eq!(WorkStage::parse("done"), None);
    }
}
