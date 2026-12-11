//! Picking the model by task size: whoever hands out work says how big it is
//! (`small`, `medium`, `large`, or `auto` to have it guessed), and Styrman maps
//! that size to a model and effort per agent, then starts the agent with them
//! through the agent's own launch flags (never `/model`, which would change the
//! user's saved default).
//!
//! The defaults:
//! - Claude: small → haiku (low effort), medium → sonnet (medium), large → opus (high).
//! - Codex: its own default model at low / medium / high reasoning effort. Its
//!   model list (from its model cache) changes with every release, and its default
//!   is already the one meant for coding; the effort is what scales.
//! - agy: its default model at low / medium / high `--effort`. Its models are only
//!   known by asking the network (`agy models`), so the table names none.

use crate::ids::AgentKind;
use serde::{Deserialize, Serialize};
use std::fmt;

/// How big a piece of work is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskSize {
    Small,
    Medium,
    Large,
}

impl TaskSize {
    pub const ALL: [TaskSize; 3] = [Self::Small, Self::Medium, Self::Large];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Small => "small",
            Self::Medium => "medium",
            Self::Large => "large",
        }
    }
}

impl fmt::Display for TaskSize {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for TaskSize {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "small" | "s" => Ok(Self::Small),
            "medium" | "m" => Ok(Self::Medium),
            "large" | "l" => Ok(Self::Large),
            other => Err(format!(
                "unknown size '{other}' (small, medium, large or auto)"
            )),
        }
    }
}

/// A size as asked for: one of the three, or `auto` (guess it from the prompt).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SizeAsk {
    Small,
    Medium,
    Large,
    Auto,
}

impl SizeAsk {
    pub fn size(self) -> Option<TaskSize> {
        match self {
            Self::Small => Some(TaskSize::Small),
            Self::Medium => Some(TaskSize::Medium),
            Self::Large => Some(TaskSize::Large),
            Self::Auto => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            other => other.size().map(TaskSize::as_str).unwrap_or("auto"),
        }
    }
}

impl From<TaskSize> for SizeAsk {
    fn from(s: TaskSize) -> Self {
        match s {
            TaskSize::Small => Self::Small,
            TaskSize::Medium => Self::Medium,
            TaskSize::Large => Self::Large,
        }
    }
}

impl std::str::FromStr for SizeAsk {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.trim().eq_ignore_ascii_case("auto") {
            return Ok(Self::Auto);
        }
        s.parse::<TaskSize>().map(Into::into)
    }
}

/// What one size means for one agent. `None`: the agent's own default.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SizeEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

impl SizeEntry {
    fn new(model: Option<&str>, effort: &str) -> Self {
        Self {
            model: model.map(Into::into),
            effort: Some(effort.into()),
        }
    }

    /// "haiku, low effort", "default model, medium effort".
    pub fn describe(&self) -> String {
        let model = self.model.as_deref().unwrap_or("default model");
        match &self.effort {
            Some(e) => format!("{model}, {e} effort"),
            None => model.to_owned(),
        }
    }
}

/// One agent's three sizes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSizes {
    pub agent: AgentKind,
    pub small: SizeEntry,
    pub medium: SizeEntry,
    pub large: SizeEntry,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judgment: Option<SizeEntry>,
}

impl AgentSizes {
    pub fn get(&self, size: TaskSize) -> &SizeEntry {
        match size {
            TaskSize::Small => &self.small,
            TaskSize::Medium => &self.medium,
            TaskSize::Large => &self.large,
        }
    }

    fn get_mut(&mut self, size: TaskSize) -> &mut SizeEntry {
        match size {
            TaskSize::Small => &mut self.small,
            TaskSize::Medium => &mut self.medium,
            TaskSize::Large => &mut self.large,
        }
    }
}

/// The agents that have a size table, in the order they're shown.
pub const SIZED_AGENTS: [AgentKind; 3] =
    [AgentKind::Claude, AgentKind::Codex, AgentKind::Antigravity];

/// Claude Code's `--effort` levels.
pub const CLAUDE_EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

/// The size → model table, per agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SizeTable {
    pub agents: Vec<AgentSizes>,
}

fn defaults_for(agent: AgentKind) -> AgentSizes {
    let (s, m, l) = match agent {
        AgentKind::Claude => (
            SizeEntry::new(Some("haiku"), "low"),
            SizeEntry::new(Some("sonnet"), "medium"),
            SizeEntry::new(Some("opus"), "high"),
        ),
        _ => (
            SizeEntry::new(None, "low"),
            SizeEntry::new(None, "medium"),
            SizeEntry::new(None, "high"),
        ),
    };
    AgentSizes {
        agent,
        small: s,
        medium: m,
        large: l,
        judgment: Some(if agent == AgentKind::Claude {
            SizeEntry::new(Some("opus"), "medium")
        } else {
            SizeEntry::new(None, "medium")
        }),
    }
}

impl Default for SizeTable {
    fn default() -> Self {
        Self {
            agents: SIZED_AGENTS.iter().map(|a| defaults_for(*a)).collect(),
        }
    }
}

/// A model or effort name that is safe on a command line (and in a shell
/// command, unquoted): letters, digits and `-._:[]/`, up to 80 characters.
pub fn safe_name(v: &str) -> bool {
    !v.is_empty()
        && v.len() <= 80
        && !v.starts_with('-')
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._:[]/".contains(&b))
}

impl SizeTable {
    /// A stored table, with any agent it lacks (or that doesn't read) at its defaults.
    pub fn from_stored(json: Option<&str>) -> Self {
        let stored: Option<SizeTable> = json.and_then(|j| serde_json::from_str(j).ok());
        let mut t = Self::default();
        if let Some(stored) = stored {
            for mut a in stored.agents {
                if let Some(slot) = t.agents.iter_mut().find(|x| x.agent == a.agent) {
                    if a.judgment.is_none() {
                        a.judgment = slot.judgment.clone();
                    }
                    *slot = a;
                }
            }
        }
        t
    }

    pub fn agent(&self, agent: AgentKind) -> Option<&AgentSizes> {
        self.agents.iter().find(|a| a.agent == agent)
    }

    pub fn entry(&self, agent: AgentKind, size: TaskSize) -> SizeEntry {
        self.agent(agent)
            .map(|a| a.get(size).clone())
            .unwrap_or_default()
    }

    /// Intermediate light-judgment rung; old saved tables omit it.
    pub fn judgment(&self, agent: AgentKind) -> SizeEntry {
        self.agent(agent)
            .and_then(|a| a.judgment.clone())
            .or_else(|| defaults_for(agent).judgment)
            .unwrap_or_default()
    }

    /// Change one cell. `model` "default" (or "-") means the agent's own default;
    /// `effort` None leaves the effort as it was, "default" clears it.
    pub fn set(
        &mut self,
        agent: AgentKind,
        size: TaskSize,
        model: &str,
        effort: Option<&str>,
    ) -> Result<(), String> {
        let slot = self
            .agents
            .iter_mut()
            .find(|a| a.agent == agent)
            .ok_or_else(|| format!("{agent} has no size table (claude, codex, agy)"))?;
        let unset = |v: &str| matches!(v.trim(), "default" | "-" | "");
        let model = (!unset(model)).then(|| model.trim().to_owned());
        if let Some(m) = &model
            && !safe_name(m)
        {
            return Err(format!("'{m}' isn't a model name"));
        }
        let effort = match effort {
            None => slot.get(size).effort.clone(),
            Some(e) if unset(e) => None,
            Some(e) => {
                let e = e.trim().to_ascii_lowercase();
                if !safe_name(&e) {
                    return Err(format!("'{e}' isn't an effort level"));
                }
                if agent == AgentKind::Claude && !CLAUDE_EFFORTS.contains(&e.as_str()) {
                    return Err(format!(
                        "Claude's effort is one of {}",
                        CLAUDE_EFFORTS.join(", ")
                    ));
                }
                Some(e)
            }
        };
        *slot.get_mut(size) = SizeEntry { model, effort };
        Ok(())
    }

    /// Everything back to the defaults, for one agent or (None) all.
    pub fn reset(&mut self, agent: Option<AgentKind>) {
        for a in &mut self.agents {
            if agent.is_none_or(|x| x == a.agent) {
                *a = defaults_for(a.agent);
            }
        }
    }

    /// The table as `styr config sizes` prints it.
    pub fn text(&self) -> String {
        let mut out = String::new();
        for a in &self.agents {
            out.push_str(&format!("{}:\n", short_agent(a.agent)));
            for s in TaskSize::ALL {
                if s == TaskSize::Large {
                    out.push_str(&format!(
                        "  judgment {}\n",
                        self.judgment(a.agent).describe()
                    ));
                }
                out.push_str(&format!("  {:<7}{}\n", s.as_str(), a.get(s).describe()));
            }
        }
        out
    }
}

/// "agy", not "antigravity".
pub fn short_agent(a: AgentKind) -> &'static str {
    match a {
        AgentKind::Antigravity => "agy",
        other => other.as_str(),
    }
}

/// What a session was started with, and why: kept with the session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SizeChoice {
    /// None: no size was given, only a model or effort.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<TaskSize>,
    /// Guessed from the prompt (`auto`), not said by whoever handed out the work.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub inferred: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Whether the current model was named explicitly rather than selected by a rule.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub model_explicit: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// One line: "small task → haiku (low effort)".
    pub why: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub substitution: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing_reason: Option<String>,
    /// Structured rule identity, also useful for selecting an equivalent rung
    /// when usage balancing substitutes another provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing_kind: Option<crate::routing::WorkKind>,
}

impl SizeChoice {
    pub fn record_substitution(&mut self, asked: AgentKind, started: AgentKind, reason: &str) {
        let model = self.model.as_deref().unwrap_or("default model");
        self.substitution = Some(format!(
            "Requested {}. Started {} ({model}) because {reason}.",
            short_agent(asked),
            short_agent(started),
        ));
    }
}

impl SizeChoice {
    /// Only a model and/or effort, asked for by name.
    pub fn explicit(agent: AgentKind, model: Option<&str>, effort: Option<&str>) -> Self {
        let mut why = match model {
            Some(m) => format!("{m} asked for"),
            None => format!("{} default model", short_agent(agent)),
        };
        if let Some(e) = effort {
            why.push_str(&format!(" ({e} effort)"));
        }
        Self {
            size: None,
            inferred: false,
            model: model.map(Into::into),
            model_explicit: model.is_some(),
            effort: effort.map(Into::into),
            why,
            substitution: None,
            routing_reason: None,
            routing_kind: None,
        }
    }
}

/// The model and effort for `size` on `agent`. An explicit model (or effort) wins
/// over the table. `guessed`: the size was inferred from the prompt, from these
/// signals. `routed`: why the agent isn't the one asked for (a budget fallback).
pub fn resolve(
    table: &SizeTable,
    agent: AgentKind,
    size: TaskSize,
    guessed: Option<&str>,
    explicit_model: Option<&str>,
    explicit_effort: Option<&str>,
    routed: Option<&str>,
) -> SizeChoice {
    let entry = table.entry(agent, size);
    let model = explicit_model
        .map(str::to_owned)
        .or_else(|| entry.model.clone());
    let effort = explicit_effort
        .map(str::to_owned)
        .or_else(|| entry.effort.clone());
    let model_part = match &model {
        Some(m) => m.clone(),
        None => format!("{} default", short_agent(agent)),
    };
    let mut why = match guessed {
        Some(signals) => format!("guessed {size} task ({signals}) → {model_part}"),
        None => format!("{size} task → {model_part}"),
    };
    if let Some(e) = &effort {
        why.push_str(&format!(" ({e} effort)"));
    }
    if explicit_model.is_some() && entry.model.as_deref() != explicit_model {
        why.push_str(", model asked for");
    }
    if let Some(r) = routed {
        why.push_str(&format!("; {r}"));
    }
    SizeChoice {
        size: Some(size),
        inferred: guessed.is_some(),
        model,
        model_explicit: explicit_model.is_some(),
        effort,
        why,
        substitution: None,
        routing_reason: None,
        routing_kind: None,
    }
}

/// The agent's own launch flags for a model and effort (never `/model`: that
/// would save the choice as the user's default everywhere). Same forms as a
/// restart from the phone uses.
pub fn launch_args(agent: AgentKind, model: Option<&str>, effort: Option<&str>) -> Vec<String> {
    let model = model.filter(|m| safe_name(m));
    let effort = effort.filter(|e| safe_name(e));
    let mut out = vec![];
    match agent {
        AgentKind::Claude => {
            if let Some(m) = model {
                out.extend(["--model".into(), m.into()]);
            }
            if let Some(e) = effort {
                out.extend(["--effort".into(), e.into()]);
            }
        }
        AgentKind::Codex => {
            if let Some(m) = model {
                out.extend(["-m".into(), m.into()]);
            }
            if let Some(e) = effort {
                out.extend(["-c".into(), format!("model_reasoning_effort={e}")]);
            }
        }
        AgentKind::Antigravity => {
            if let Some(m) = model {
                out.push(format!("--model={m}"));
            }
            if let Some(e) = effort {
                out.push(format!("--effort={e}"));
            }
        }
        AgentKind::Pty => {}
    }
    out
}

/// Words that point at bigger work: design, a hunt, a wide change.
const LARGE_WORDS: &[&str] = &[
    "refactor",
    "refactoring",
    "redesign",
    "design",
    "architecture",
    "architect",
    "investigate",
    "investigation",
    "why",
    "debug",
    "migrate",
    "migration",
    "rewrite",
    "overhaul",
    "race",
    "deadlock",
    "flaky",
    "intermittent",
    "performance",
    "across",
    "everywhere",
    "plan",
];

/// Words that point at small work: a rename, a fix of a typo, a lookup.
const SMALL_WORDS: &[&str] = &[
    "rename",
    "typo",
    "typos",
    "format",
    "formatting",
    "lint",
    "bump",
    "spelling",
    "comment",
    "docstring",
    "lookup",
    "where",
    "one-line",
    "oneliner",
    "quick",
    "tiny",
];

/// Something that reads like a file: `src/a.rs`, `README.md`.
fn looks_like_file(w: &str) -> bool {
    let w = w.trim_matches(|c: char| "`'\"(),:;".contains(c));
    let w = w.trim_end_matches('.');
    if w.len() < 3 || w.starts_with("http") {
        return false;
    }
    let Some((stem, ext)) = w.rsplit_once('.') else {
        return false;
    };
    !stem.is_empty()
        && (2..=5).contains(&ext.len())
        && ext.chars().all(|c| c.is_ascii_alphanumeric())
        && ext.chars().any(|c| c.is_ascii_alphabetic())
        && stem
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "/_-.".contains(c))
}

/// A rough, cheap guess of a task's size from its prompt: its length, words like
/// refactor/design/investigate/why (bigger) or rename/typo/format (smaller), and
/// how many files it names. Only for `auto` from a person: an agent handing out
/// work should judge the size itself. Returns the size and the signals it saw.
pub fn infer(prompt: &str) -> (TaskSize, String) {
    let words: Vec<String> = prompt
        .split_whitespace()
        .map(|w| {
            w.trim_matches(|c: char| !c.is_alphanumeric() && c != '-')
                .to_lowercase()
        })
        .filter(|w| !w.is_empty())
        .collect();
    let n = words.len();
    let mut score: i32 = 0;
    let mut seen: Vec<String> = vec![];
    let large: Vec<&str> = LARGE_WORDS
        .iter()
        .copied()
        .filter(|k| words.iter().any(|w| w == k))
        .collect();
    let small: Vec<&str> = SMALL_WORDS
        .iter()
        .copied()
        .filter(|k| words.iter().any(|w| w == k))
        .collect();
    score += 2 * large.len().min(2) as i32;
    score -= 2 * small.len().min(2) as i32;
    if !large.is_empty() {
        seen.push(format!("“{}”", large.join("”, “")));
    }
    if !small.is_empty() {
        seen.push(format!("“{}”", small.join("”, “")));
    }
    let mut files: Vec<&str> = prompt
        .split_whitespace()
        .filter(|w| looks_like_file(w))
        .collect();
    files.sort_unstable();
    files.dedup();
    match files.len() {
        0 => {}
        1 => score -= 1,
        2..=3 => score += 1,
        _ => score += 2,
    }
    if !files.is_empty() {
        seen.push(format!(
            "{} file{}",
            files.len(),
            if files.len() == 1 { "" } else { "s" }
        ));
    }
    if n > 150 {
        score += 3;
    } else if n > 60 {
        score += 1;
    } else if n < 12 {
        score -= 1;
    }
    seen.insert(0, format!("{n} words"));
    let size = if score <= -1 {
        TaskSize::Small
    } else if score >= 3 {
        TaskSize::Large
    } else {
        TaskSize::Medium
    };
    (size, seen.join(", "))
}

/// How a size's runs went in one repository (`styr config sizes --stats`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SizeStat {
    pub repo: String,
    pub agent: AgentKind,
    pub size: TaskSize,
    /// The model most of these runs got ("default" for the agent's own).
    pub model: String,
    pub runs: u32,
    /// Runs whose checks were run, and how many of those failed.
    pub checked: u32,
    pub checks_failed: u32,
    pub errors: u32,
    /// Asked again with a bigger size afterwards.
    pub resized_up: u32,
    /// Average turns per run.
    pub avg_turns: f32,
    #[serde(default)]
    pub inferred: u32,
}

/// A line suggesting a bigger model for a size whose small-model runs fail checks
/// much more often than the next size's in the same repo.
pub fn suggestion(stats: &[SizeStat]) -> Vec<String> {
    let rate = |s: &SizeStat| (s.checked >= 3).then(|| s.checks_failed as f32 / s.checked as f32);
    let mut out = vec![];
    for s in stats.iter().filter(|s| s.size == TaskSize::Small) {
        let Some(r) = rate(s) else { continue };
        let next = stats
            .iter()
            .find(|o| o.repo == s.repo && o.agent == s.agent && o.size == TaskSize::Medium)
            .and_then(rate);
        let worse = match next {
            Some(n) => r >= 0.5 && r - n >= 0.3,
            None => r >= 0.6,
        };
        if worse {
            out.push(format!(
                "suggestion: in {}, small {} runs ({}) failed checks {}/{} times; consider `styr config size {} small <bigger model>`",
                s.repo,
                short_agent(s.agent),
                s.model,
                s.checks_failed,
                s.checked,
                short_agent(s.agent),
            ));
        }
    }
    out
}

/// The stats as text, grouped by repo.
pub fn stats_text(stats: &[SizeStat]) -> String {
    if stats.is_empty() {
        return "No sized runs yet (start one with `styr new <agent> --size small|medium|large`).\n"
            .into();
    }
    let mut out = String::new();
    let mut repo = "";
    for s in stats {
        if s.repo != repo {
            repo = &s.repo;
            out.push_str(&format!("{repo}\n"));
        }
        let checks = if s.checked == 0 {
            "no checks".to_owned()
        } else {
            format!("checks failed {}/{}", s.checks_failed, s.checked)
        };
        out.push_str(&format!(
            "  {:<6} {:<7} {:<16} {} run{}, {checks}, {} error{}, {} resized up, {:.1} turns avg{}\n",
            short_agent(s.agent),
            s.size.as_str(),
            s.model,
            s.runs,
            if s.runs == 1 { "" } else { "s" },
            s.errors,
            if s.errors == 1 { "" } else { "s" },
            s.resized_up,
            s.avg_turns,
            if s.inferred > 0 {
                format!(" ({} guessed)", s.inferred)
            } else {
                String::new()
            }
        ));
    }
    for line in suggestion(stats) {
        out.push_str(&line);
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_per_agent() {
        let t = SizeTable::default();
        let c = |s| t.entry(AgentKind::Claude, s);
        assert_eq!(c(TaskSize::Small), SizeEntry::new(Some("haiku"), "low"));
        assert_eq!(
            c(TaskSize::Medium),
            SizeEntry::new(Some("sonnet"), "medium")
        );
        assert_eq!(c(TaskSize::Large), SizeEntry::new(Some("opus"), "high"));
        for a in [AgentKind::Codex, AgentKind::Antigravity] {
            assert_eq!(t.entry(a, TaskSize::Small), SizeEntry::new(None, "low"));
            assert_eq!(t.entry(a, TaskSize::Large), SizeEntry::new(None, "high"));
        }
        assert_eq!(
            t.entry(AgentKind::Pty, TaskSize::Large),
            SizeEntry::default()
        );
        assert!(t.text().contains("claude:\n  small  haiku, low effort\n"));
        assert!(
            t.text()
                .contains("agy:\n  small  default model, low effort\n")
        );
    }

    #[test]
    fn edits_check_names_and_survive_a_round_trip() {
        let mut t = SizeTable::default();
        t.set(AgentKind::Claude, TaskSize::Small, "sonnet", None)
            .unwrap();
        assert_eq!(
            t.entry(AgentKind::Claude, TaskSize::Small),
            SizeEntry::new(Some("sonnet"), "low"),
            "no effort given: the old one stays"
        );
        t.set(
            AgentKind::Codex,
            TaskSize::Large,
            "gpt-6.2-sol",
            Some("xhigh"),
        )
        .unwrap();
        t.set(
            AgentKind::Antigravity,
            TaskSize::Medium,
            "default",
            Some("default"),
        )
        .unwrap();
        assert_eq!(
            t.entry(AgentKind::Antigravity, TaskSize::Medium),
            SizeEntry::default()
        );
        assert!(
            t.set(AgentKind::Claude, TaskSize::Small, "x; rm", None)
                .is_err()
        );
        assert!(
            t.set(AgentKind::Claude, TaskSize::Small, "--evil", None)
                .is_err()
        );
        assert!(
            t.set(AgentKind::Claude, TaskSize::Small, "opus", Some("huge"))
                .is_err()
        );
        assert!(t.set(AgentKind::Pty, TaskSize::Small, "x", None).is_err());

        let json = serde_json::to_string(&t).unwrap();
        assert_eq!(SizeTable::from_stored(Some(&json)), t);
        // Unreadable or partial: the defaults fill in.
        assert_eq!(SizeTable::from_stored(Some("nope")), SizeTable::default());
        let partial =
            r#"{"agents":[{"agent":"codex","small":{"model":"m1"},"medium":{},"large":{}}]}"#;
        let p = SizeTable::from_stored(Some(partial));
        assert_eq!(
            p.entry(AgentKind::Codex, TaskSize::Small).model.as_deref(),
            Some("m1")
        );
        assert_eq!(
            p.entry(AgentKind::Claude, TaskSize::Small),
            SizeEntry::new(Some("haiku"), "low")
        );
        t.reset(Some(AgentKind::Codex));
        assert_eq!(
            t.agent(AgentKind::Codex),
            SizeTable::default().agent(AgentKind::Codex)
        );
    }

    #[test]
    fn resolution_explicit_model_wins_and_routing_says_why() {
        let t = SizeTable::default();
        let c = resolve(
            &t,
            AgentKind::Claude,
            TaskSize::Small,
            None,
            None,
            None,
            None,
        );
        assert_eq!(c.model.as_deref(), Some("haiku"));
        assert_eq!(c.effort.as_deref(), Some("low"));
        assert_eq!(c.why, "small task → haiku (low effort)");
        assert_eq!(c.size, Some(TaskSize::Small));
        let e = SizeChoice::explicit(AgentKind::Claude, Some("opus"), None);
        assert_eq!((e.size, e.why.as_str()), (None, "opus asked for"));

        let c = resolve(
            &t,
            AgentKind::Claude,
            TaskSize::Small,
            None,
            Some("opus"),
            None,
            None,
        );
        assert_eq!(c.model.as_deref(), Some("opus"));
        assert_eq!(c.effort.as_deref(), Some("low"));
        assert!(c.why.ends_with("model asked for"), "{}", c.why);

        // Claude near its limit: the work went to Codex, and the size maps
        // through Codex's table.
        let c = resolve(
            &t,
            AgentKind::Codex,
            TaskSize::Large,
            Some("80 words"),
            None,
            None,
            Some("claude near its limit, so codex"),
        );
        assert_eq!(c.model, None);
        assert_eq!(c.effort.as_deref(), Some("high"));
        assert_eq!(
            c.why,
            "guessed large task (80 words) → codex default (high effort); claude near its limit, so codex"
        );
    }

    #[test]
    fn launch_args_use_each_agents_own_flags() {
        let a = |agent| launch_args(agent, Some("m-1.5"), Some("low"));
        assert_eq!(
            a(AgentKind::Claude),
            ["--model", "m-1.5", "--effort", "low"]
        );
        assert_eq!(
            a(AgentKind::Codex),
            ["-m", "m-1.5", "-c", "model_reasoning_effort=low"]
        );
        assert_eq!(a(AgentKind::Antigravity), ["--model=m-1.5", "--effort=low"]);
        assert!(a(AgentKind::Pty).is_empty());
        assert_eq!(
            launch_args(AgentKind::Codex, None, Some("high")),
            ["-c", "model_reasoning_effort=high"]
        );
        // Nothing unsafe reaches a command line, and never a typed `/model`.
        assert!(launch_args(AgentKind::Claude, Some("a b"), Some("$(x)")).is_empty());
        for agent in SIZED_AGENTS {
            assert!(
                launch_args(agent, Some("opus"), Some("high"))
                    .iter()
                    .all(|x| !x.contains("/model"))
            );
        }
    }

    #[test]
    fn sizes_parse() {
        assert_eq!("Small".parse::<SizeAsk>(), Ok(SizeAsk::Small));
        assert_eq!("auto".parse::<SizeAsk>(), Ok(SizeAsk::Auto));
        assert_eq!("l".parse::<TaskSize>(), Ok(TaskSize::Large));
        assert!("huge".parse::<SizeAsk>().is_err());
        assert_eq!(serde_json::to_string(&SizeAsk::Auto).unwrap(), "\"auto\"");
    }

    #[test]
    fn the_heuristic_is_rough_but_sensible() {
        let s = |p: &str| infer(p).0;
        assert_eq!(s("Rename foo to bar in src/lib.rs"), TaskSize::Small);
        assert_eq!(s("fix the typo in README.md"), TaskSize::Small);
        assert_eq!(s("where is the config loaded?"), TaskSize::Small);
        assert_eq!(
            s(
                "Add a --json flag to the status command that prints the session list as JSON, and document it in the guide"
            ),
            TaskSize::Medium
        );
        assert_eq!(
            s(
                "Refactor the session store across daemon.rs, store.rs, api.rs and peers.rs so the locking is simpler"
            ),
            TaskSize::Large
        );
        assert_eq!(
            s(
                "Investigate why the push relay drops notifications after a restart and design a fix"
            ),
            TaskSize::Large
        );
        let long = "please make the change described here ".repeat(30);
        assert_eq!(s(&long), TaskSize::Large);
        let (_, why) = infer("Rename foo in src/lib.rs");
        assert_eq!(why, "4 words, “rename”, 1 file");
    }

    #[test]
    fn stats_print_and_suggest() {
        let stat = |size, checked, failed| SizeStat {
            repo: "~/work/app".into(),
            agent: AgentKind::Claude,
            size,
            model: "haiku".into(),
            runs: checked,
            checked,
            checks_failed: failed,
            errors: 0,
            resized_up: 1,
            avg_turns: 2.0,
            inferred: 0,
        };
        let stats = vec![stat(TaskSize::Small, 5, 4), stat(TaskSize::Medium, 4, 0)];
        let text = stats_text(&stats);
        assert!(
            text.starts_with("~/work/app\n  claude small   haiku"),
            "{text}"
        );
        assert!(text.contains("checks failed 4/5"));
        assert!(
            text.contains("suggestion: in ~/work/app, small claude runs (haiku) failed checks 4/5")
        );
        assert!(suggestion(&[stat(TaskSize::Small, 5, 1)]).is_empty());
        assert!(
            suggestion(&[stat(TaskSize::Small, 2, 2)]).is_empty(),
            "too few runs"
        );
        assert!(stats_text(&[]).starts_with("No sized runs yet"));
    }
}
