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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        commit: Option<String>,
    },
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
    fn stages_parse_loosely() {
        assert_eq!(WorkStage::parse("needs-you"), Some(WorkStage::NeedsYou));
        assert_eq!(WorkStage::parse(" Ready "), Some(WorkStage::Ready));
        assert_eq!(WorkStage::parse("done"), None);
    }
}
