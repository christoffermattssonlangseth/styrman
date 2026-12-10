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
        let mut validator = SizeTable::default();
        validator.set(agent, kind.size(), model, Some(effort))?;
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
                        ""
                    }
                )
            })
            .collect()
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
        .split(|c: char| !c.is_alphanumeric() && c != '-')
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
        ]
        .contains(w)
    });
    let design = !implementation
        && (has("architecture")
            || has("architect")
            || has("redesign")
            || has("design")
            || has("plan"));
    let kind = if has("security") && (has("review") || has("audit")) {
        WorkKind::SecurityReview
    } else if phrase("context pack") && !implementation {
        WorkKind::ContextPack
    } else if has("re-review") || phrase("review findings") || phrase("verify fixes") {
        WorkKind::ReReview
    } else if has("security") || design || words.len() > 180 || p.len() > 8_000 {
        WorkKind::PlanDesign
    } else if has("review") && !implementation {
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

#[cfg(test)]
mod tests {
    use super::*;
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
