//! The editable work-kind policy. No model calls are needed to classify a brief.
use crate::{
    ids::AgentKind,
    size::{SizeEntry, SizeTable, TaskSize, infer},
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fmt, str::FromStr};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SizeBias {
    #[default]
    Light,
    Balanced,
    Strong,
}
impl fmt::Display for SizeBias {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Light => "light",
            Self::Balanced => "balanced",
            Self::Strong => "strong",
        })
    }
}
impl FromStr for SizeBias {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "light" => Ok(Self::Light),
            "balanced" => Ok(Self::Balanced),
            "strong" => Ok(Self::Strong),
            _ => Err("bias must be light, balanced or strong".into()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkKind {
    Drive,
    PlanDesign,
    SecurityReview,
    FirstPassReview,
    ReReview,
    HandsOnCode,
    DocsTestsSmallFix,
    ClassifyRoute,
    ContextPack,
}
impl WorkKind {
    pub const ALL: [Self; 9] = [
        Self::Drive,
        Self::PlanDesign,
        Self::SecurityReview,
        Self::FirstPassReview,
        Self::ReReview,
        Self::HandsOnCode,
        Self::DocsTestsSmallFix,
        Self::ClassifyRoute,
        Self::ContextPack,
    ];
    pub fn name(self) -> &'static str {
        match self {
            Self::Drive => "drive",
            Self::PlanDesign => "plan-design",
            Self::SecurityReview => "security-review",
            Self::FirstPassReview => "first-pass-review",
            Self::ReReview => "re-review",
            Self::HandsOnCode => "hands-on-code",
            Self::DocsTestsSmallFix => "docs-tests-small-fix",
            Self::ClassifyRoute => "classify-route",
            Self::ContextPack => "context-pack",
        }
    }
    pub fn size(self) -> TaskSize {
        match self {
            Self::PlanDesign | Self::SecurityReview => TaskSize::Large,
            Self::DocsTestsSmallFix | Self::ClassifyRoute => TaskSize::Small,
            _ => TaskSize::Medium,
        }
    }
    pub fn judgment(self) -> bool {
        matches!(self, Self::Drive | Self::ReReview | Self::ContextPack)
    }
    pub fn for_size(size: TaskSize) -> Self {
        match size {
            TaskSize::Small => Self::DocsTestsSmallFix,
            TaskSize::Medium => Self::HandsOnCode,
            TaskSize::Large => Self::PlanDesign,
        }
    }
}
impl FromStr for WorkKind {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        let s = s.replace('_', "-");
        Self::ALL
            .into_iter()
            .find(|k| k.name() == s)
            .ok_or_else(|| format!("unknown work kind '{s}'"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutingRule {
    pub agent: AgentKind,
    pub choice: SizeEntry,
}

/// Identify the provider of a model name without consulting live agent state.
pub fn model_agent(model: &str) -> Option<AgentKind> {
    use AgentKind::*;
    // Require a version in full IDs, not merely an arbitrary provider prefix.
    // IDs may have a dated or named suffix; Claude also supports [1m].
    let id_chars = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-.".contains(&b))
    };
    let versioned = |model: &str, prefix: &str| {
        model
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()) && id_chars(rest))
    };
    let claude = model.strip_suffix("[1m]").unwrap_or(model);
    if ["opus", "sonnet", "haiku", "fable"].contains(&claude)
        || versioned(claude, "claude-")
        || [
            "claude-opus-",
            "claude-sonnet-",
            "claude-haiku-",
            "claude-fable-",
        ]
        .iter()
        .any(|prefix| versioned(claude, prefix))
    {
        Some(Claude)
    } else if versioned(model, "gpt-")
        || matches!(model, "codex-mini" | "codex-mini-latest")
        || ["o1", "o3", "o4"].iter().any(|id| {
            model == *id
                || model
                    .strip_prefix(id)
                    .and_then(|s| s.strip_prefix('-'))
                    .is_some_and(id_chars)
        })
    {
        Some(Codex)
    } else {
        let gemini = model.strip_prefix("models/").unwrap_or(model);
        (versioned(gemini, "gemini-")
            || matches!(gemini, "gemini-pro" | "gemini-flash" | "gemini-flash-lite"))
        .then_some(Antigravity)
    }
}

/// Only overrides are stored; new kinds automatically get defaults.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutingTable {
    #[serde(default)]
    pub overrides: BTreeMap<WorkKind, RoutingRule>,
    #[serde(default)]
    pub bias: SizeBias,
}
impl RoutingTable {
    pub fn rule(&self, kind: WorkKind, sizes: &SizeTable) -> RoutingRule {
        self.overrides
            .get(&kind)
            .cloned()
            .unwrap_or_else(|| RoutingRule {
                agent: AgentKind::Claude,
                choice: self.entry(kind, AgentKind::Claude, sizes),
            })
    }
    pub fn entry(&self, kind: WorkKind, agent: AgentKind, sizes: &SizeTable) -> SizeEntry {
        if kind.judgment() {
            sizes.judgment(agent)
        } else {
            sizes.entry(agent, kind.size())
        }
    }
    pub fn set(
        &mut self,
        kind: WorkKind,
        agent: AgentKind,
        model: &str,
        effort: &str,
    ) -> Result<(), String> {
        if !crate::size::SIZED_AGENTS.contains(&agent) {
            return Err(format!("{agent} has no routing rules (claude, codex, agy)"));
        }
        let model = model.trim();
        if !matches!(model, "default" | "-")
            && (!crate::size::safe_name(model) || model_agent(model) != Some(agent))
        {
            return Err(format!("unknown model '{model}' for {agent}"));
        }
        let normalized = effort.trim().to_ascii_lowercase();
        let levels: &[&str] = match agent {
            AgentKind::Claude => &crate::size::CLAUDE_EFFORTS,
            AgentKind::Codex => &["minimal", "low", "medium", "high", "xhigh"],
            AgentKind::Antigravity => &["low", "medium", "high"],
            _ => unreachable!(),
        };
        if !matches!(normalized.as_str(), "default" | "-") && !levels.contains(&normalized.as_str())
        {
            return Err(format!(
                "invalid effort '{effort}' for {agent}; use {}",
                levels.join(", ")
            ));
        }
        let mut validator = SizeTable::default();
        validator.set(agent, kind.size(), model, Some(&normalized))?;
        self.overrides.insert(
            kind,
            RoutingRule {
                agent,
                choice: validator.entry(agent, kind.size()),
            },
        );
        Ok(())
    }
    pub fn text(&self, sizes: &SizeTable) -> String {
        WorkKind::ALL
            .iter()
            .map(|&k| {
                let rule = self.rule(k, sizes);
                format!(
                    "{:<23} {} {}{}\n",
                    k.name(),
                    crate::size::short_agent(rule.agent),
                    rule.choice.describe(),
                    if self.overrides.contains_key(&k) {
                        " (override)"
                    } else {
                        " (example; auto picks by usage)"
                    }
                )
            })
            .collect()
    }
}

/// One work kind's effective rule, as the app's Routing screen shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutingRow {
    pub kind: WorkKind,
    pub agent: AgentKind,
    /// None: the agent's own default model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// An edited rule; otherwise the default example (auto picks by usage).
    #[serde(default)]
    pub overridden: bool,
}

/// Every rule plus the bias (`Routing` on the phone protocol).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutingView {
    pub rules: Vec<RoutingRow>,
    pub bias: SizeBias,
}
impl RoutingTable {
    pub fn view(&self, sizes: &SizeTable) -> RoutingView {
        RoutingView {
            rules: WorkKind::ALL
                .iter()
                .map(|&kind| {
                    let rule = self.rule(kind, sizes);
                    RoutingRow {
                        kind,
                        agent: rule.agent,
                        model: rule.choice.model,
                        effort: rule.choice.effort,
                        overridden: self.overrides.contains_key(&kind),
                    }
                })
                .collect(),
            bias: self.bias,
        }
    }
}

/// Conservative keyword classification; distinguish actual review/design work
/// from routine code changes that merely mention an existing design.
pub fn classify(prompt: Option<&str>, bias: SizeBias) -> (WorkKind, String) {
    let Some(p) = prompt.map(str::trim).filter(|p| !p.is_empty()) else {
        return (WorkKind::Drive, "no brief".into());
    };
    let lower = p.to_lowercase();
    let words: Vec<_> = lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let has = |w| words.contains(&w);
    let phrase = |s| lower.contains(s);
    let (old, signals) = infer(p);
    // Classify the requested work, not every incidental noun in a brief.
    // A clear implementation request can mention an existing plan or design.
    let implementation = words.first().is_some_and(|w| {
        [
            "implement",
            "add",
            "fix",
            "update",
            "change",
            "follow",
            "apply",
            "rename",
            "write",
            "remove",
            "refactor",
            "bump",
            "delete",
            "move",
        ]
        .contains(w)
    });
    let design = !implementation
        && (has("architecture")
            || has("architectural")
            || has("architect")
            || has("designs")
            || has("rfc")
            || has("redesign")
            || has("design")
            || has("plan"));
    let threat_model = words.windows(2).any(|w| w == ["threat", "model"]);
    let security_intent = (!implementation && (threat_model || has("audit") || has("pentest")))
        || has("vulnerability")
        || has("vulnerabilities")
        || has("cve");
    let security_topic = [
        "security",
        "auth",
        "authentication",
        "authorization",
        "secure",
        "permission",
        "permissions",
    ]
    .iter()
    .any(|word| has(word));
    let kind = if security_intent
        || (!implementation && security_topic && (has("review") || has("assess")))
    {
        WorkKind::SecurityReview
    } else if phrase("context pack") && !implementation {
        WorkKind::ContextPack
    } else if !implementation
        && (words.windows(2).any(|w| w == ["re", "review"])
            || phrase("review findings")
            || phrase("verify fixes"))
    {
        WorkKind::ReReview
    } else if design || words.len() > 180 || p.len() > 8_000 {
        WorkKind::PlanDesign
    } else if (has("review") || has("assess")) && !implementation {
        WorkKind::FirstPassReview
    } else if !implementation && (has("classify") || phrase("route this")) {
        WorkKind::ClassifyRoute
    } else if !implementation && (phrase("lead session") || phrase("coordinate agents")) {
        WorkKind::Drive
    } else {
        let small = (old == TaskSize::Small && !has("implement") && !has("feature"))
            || (words
                .first()
                .is_some_and(|w| ["docs", "test", "tests", "document"].contains(w))
                && !has("feature"));
        match bias {
            SizeBias::Light => {
                if small {
                    WorkKind::DocsTestsSmallFix
                } else {
                    WorkKind::HandsOnCode
                }
            }
            SizeBias::Balanced => WorkKind::for_size(old),
            SizeBias::Strong => {
                if old == TaskSize::Small {
                    WorkKind::HandsOnCode
                } else {
                    WorkKind::PlanDesign
                }
            }
        }
    };
    (kind, format!("{bias} bias; {signals}"))
}

/// Named-agent starts are deliberately more conservative than auto picks.
/// Shortness alone is never evidence that a named agent should be downgraded.
pub fn confident_named_route(prompt: &str, kind: WorkKind) -> bool {
    let lower = prompt.to_lowercase();
    let words: Vec<_> = lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let has = |w| words.contains(&w);
    let action = words.strip_prefix(&["please"]).unwrap_or(&words);
    let action = action.strip_prefix(&["can", "you"]).unwrap_or(action);

    // More than one requested activity is not a confident single-kind route.
    let is_action = |word: &str| {
        matches!(
            word,
            "fix"
                | "rename"
                | "bump"
                | "format"
                | "run"
                | "update"
                | "add"
                | "implement"
                | "write"
                | "remove"
                | "change"
                | "refactor"
                | "design"
                | "plan"
                | "review"
                | "audit"
                | "assess"
                | "classify"
                | "investigate"
                | "debug"
        )
    };
    let other_action = words
        .windows(2)
        .any(|w| matches!(w[0], "and" | "then" | "also") && is_action(w[1]))
        || lower.split([';', ',', '\n']).skip(1).any(|clause| {
            clause
                .split(|c: char| !c.is_alphanumeric())
                .find(|w| !w.is_empty())
                .is_some_and(is_action)
        });
    if other_action {
        return false;
    }

    // Allow clear planning and review work to retain the existing upward routes.
    match kind {
        WorkKind::SecurityReview => return true,
        WorkKind::PlanDesign => {
            if action.first().is_some_and(|w| {
                matches!(
                    *w,
                    "design" | "redesign" | "plan" | "architect" | "review" | "assess"
                )
            }) {
                return true;
            }
        }
        WorkKind::FirstPassReview | WorkKind::ReReview => {
            if action
                .first()
                .is_some_and(|w| matches!(*w, "review" | "assess" | "re" | "verify"))
            {
                return true;
            }
        }
        _ => {}
    }

    let risk_or_breadth = [
        "refactor",
        "refactoring",
        "design",
        "redesign",
        "plan",
        "architecture",
        "architectural",
        "security",
        "auth",
        "authentication",
        "authorization",
        "secure",
        "permission",
        "permissions",
        "migrate",
        "migration",
        "data",
        "performance",
        "all",
        "every",
        "across",
        "whole",
        "entire",
        "everywhere",
        "why",
        "investigate",
        "debug",
        "flaky",
        "review",
        "audit",
        "assess",
        "threat",
        "vulnerability",
        "cve",
        "pentest",
        "implement",
        "feature",
        "rewrite",
        "overhaul",
        "classify",
        "coordinate",
        "context",
    ]
    .iter()
    .any(|word| has(word));
    if words.len() >= 25 || risk_or_breadth {
        return false;
    }
    // Ignore articles in the small-task phrase, not arbitrary intervening words.
    let action: Vec<_> = action
        .iter()
        .copied()
        .filter(|w| !matches!(*w, "a" | "an" | "the"))
        .collect();
    matches!(
        action.as_slice(),
        ["fix" | "correct", "typo" | "typos", ..]
            | ["rename" | "bump" | "format", _, ..]
            | ["run", "test" | "tests", ..]
            | ["run", "unit" | "smoke", "tests", ..]
            | ["update", "docs" | "documentation" | "readme", ..]
            | ["add", "log", "line", ..]
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn model_ids_identify_their_own_provider() {
        for (agent, ids) in [
            (
                AgentKind::Claude,
                &[
                    "opus",
                    "sonnet[1m]",
                    "fable",
                    "claude-3-opus-20240229",
                    "claude-sonnet-4-6",
                ][..],
            ),
            (
                AgentKind::Codex,
                &[
                    "gpt-6.2-sol",
                    "gpt-5.4-2026-03-05",
                    "codex-mini-latest",
                    "o3-mini",
                ][..],
            ),
            (
                AgentKind::Antigravity,
                &[
                    "gemini-4-neon-high",
                    "models/gemini-3-pro-preview",
                    "gemini-pro",
                ][..],
            ),
        ] {
            for id in ids {
                assert_eq!(model_agent(id), Some(agent), "{id}");
            }
        }
        for invalid in [
            "claude-test",
            "gpt-bogus",
            "gemini-unknown",
            "models/opus",
            "gpt-5:bad[]",
        ] {
            assert_eq!(model_agent(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn security_keywords_need_review_intent() {
        for brief in [
            "Fix the auth redirect typo",
            "Add a permission checkbox",
            "Implement secure storage",
            "Update security settings",
            "Add an audit log",
            "Add a review findings column",
        ] {
            assert!(
                matches!(
                    classify(Some(brief), SizeBias::Light).0,
                    WorkKind::HandsOnCode | WorkKind::DocsTestsSmallFix
                ),
                "{brief}"
            );
        }
        for brief in [
            "Review the auth redirect",
            "Audit permissions",
            "Assess secure storage",
            "Threat model the login flow",
            "Pentest the login flow",
            "Investigate a CVE",
            "Assess this vulnerability",
        ] {
            assert_eq!(
                classify(Some(brief), SizeBias::Light).0,
                WorkKind::SecurityReview,
                "{brief}"
            );
        }
    }

    #[test]
    fn named_routes_require_clear_small_or_upward_intent() {
        let confident =
            |brief: &str| confident_named_route(brief, classify(Some(brief), SizeBias::Light).0);
        for brief in [
            "fix typo in README",
            "Please rename the local variable",
            "bump version to 2",
            "format src/main.rs",
            "run the tests",
            "update docs for this option",
            "add a log line after startup",
            "Design a new architecture",
            "Review the changes",
            "Audit permissions",
        ] {
            assert!(confident(brief), "{brief}");
        }
        for brief in [
            "look into the login flow",
            "fix the auth redirect typo",
            "add a permission checkbox",
            "rename every field",
            "format files across the repo",
            "run tests for flaky failures",
            "update docs for the migration",
            "add a log line to debug performance",
            "fix typo and implement a feature",
            "fix typo; implement another option",
            "rename files across the repo",
            "Review and implement the parser changes",
            "Review the parser; add an option",
            "Implement a new parser option",
            "fix typo in this sentence with enough additional words that the instruction becomes progressively longer and is no longer a short brief for the named agent",
        ] {
            assert!(!confident(brief), "{brief}");
        }
        assert!(confident(&format!("fix typo {}", "word ".repeat(22))));
        assert!(!confident(&format!("fix typo {}", "word ".repeat(23))));
    }

    #[test]
    fn defaults_and_bias() {
        let table = RoutingTable::default();
        let sizes = SizeTable::default();
        for (kind, model, effort) in [
            (WorkKind::Drive, "opus", "medium"),
            (WorkKind::PlanDesign, "opus", "high"),
            (WorkKind::SecurityReview, "opus", "high"),
            (WorkKind::FirstPassReview, "sonnet", "medium"),
            (WorkKind::ReReview, "opus", "medium"),
            (WorkKind::HandsOnCode, "sonnet", "medium"),
            (WorkKind::DocsTestsSmallFix, "haiku", "low"),
            (WorkKind::ClassifyRoute, "haiku", "low"),
            (WorkKind::ContextPack, "opus", "medium"),
        ] {
            let rule = table.rule(kind, &sizes);
            assert_eq!(rule.agent, AgentKind::Claude);
            assert_eq!(rule.choice.model.as_deref(), Some(model));
            assert_eq!(rule.choice.effort.as_deref(), Some(effort));
        }
        let kind = |text: &str, bias| classify(Some(text), bias).0;
        assert_eq!(
            kind("security-review the auth module", SizeBias::Light),
            WorkKind::SecurityReview
        );
        for brief in ["Write docs about the plan", "Rename the plan column"] {
            assert_ne!(
                kind(brief, SizeBias::Light),
                WorkKind::PlanDesign,
                "{brief}"
            );
        }
        assert_eq!(
            kind("fix typo in README.md", SizeBias::Light),
            WorkKind::DocsTestsSmallFix
        );
        for (brief, expected) in [
            (
                "Implement the existing design from the plan",
                WorkKind::HandsOnCode,
            ),
            ("Implement a parser option", WorkKind::HandsOnCode),
            ("Review the changes", WorkKind::FirstPassReview),
            ("Re-review the fixes", WorkKind::ReReview),
            (
                "Prepare a context pack for architecture work",
                WorkKind::ContextPack,
            ),
            ("Classify this task", WorkKind::ClassifyRoute),
        ] {
            assert_eq!(kind(brief, SizeBias::Light), expected, "{brief}");
        }
        assert_eq!(classify(None, SizeBias::Light).0, WorkKind::Drive);
        assert_eq!(
            kind(&"x".repeat(8_001), SizeBias::Light),
            WorkKind::PlanDesign
        );
        let refactor = "Refactor the session store across daemon.rs, store.rs, api.rs and peers.rs";
        assert_eq!(kind(refactor, SizeBias::Light), WorkKind::HandsOnCode);
        assert_eq!(kind(refactor, SizeBias::Balanced), WorkKind::PlanDesign);
        assert_eq!(
            kind("fix typo in README.md", SizeBias::Strong),
            WorkKind::HandsOnCode
        );
        assert_eq!(
            kind("security review", SizeBias::Light),
            WorkKind::SecurityReview
        );
        assert_eq!(
            kind("design a new architecture", SizeBias::Light),
            WorkKind::PlanDesign
        );
        assert_eq!(
            kind(&"implement this change ".repeat(100), SizeBias::Light),
            WorkKind::PlanDesign
        );
    }
}
