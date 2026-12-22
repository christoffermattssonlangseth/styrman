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
pub const TITLE_CHARS: usize = 60;

/// A short title for a helper's brief: its `GOAL:` line if it has one, else its
/// first line, without markdown markers, cut to about 60 characters at a word.
pub fn title_from_brief(brief: &str) -> Option<String> {
    let clean = |line: &str| {
        line.trim()
            .trim_start_matches(['#', '*', '-', '>', '`', ' '])
            .trim()
            .trim_end_matches(['*', '`'])
            .trim()
            .to_owned()
    };
    let lines: Vec<String> = brief.lines().map(clean).filter(|l| !l.is_empty()).collect();
    let goal = lines.iter().find_map(|l| {
        if !l.get(..5)?.eq_ignore_ascii_case("goal:") {
            return None;
        }
        let rest = l[5..].trim_start_matches(['*', '`', ' ']).trim();
        (!rest.is_empty()).then(|| rest.to_owned())
    });
    let line = goal.or_else(|| lines.into_iter().next())?;
    Some(shorten(&line, TITLE_CHARS))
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
            Some("ship it")
        );
        assert_eq!(title_from_brief("  \n "), None);
        let long = title_from_brief(&"word ".repeat(40)).unwrap();
        assert!(
            long.chars().count() <= TITLE_CHARS && long.ends_with('…'),
            "{long}"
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
    fn stages_parse_loosely() {
        assert_eq!(WorkStage::parse("needs-you"), Some(WorkStage::NeedsYou));
        assert_eq!(WorkStage::parse(" Ready "), Some(WorkStage::Ready));
        assert_eq!(WorkStage::parse("done"), None);
    }
}
