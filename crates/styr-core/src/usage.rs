use crate::ids::{AgentKind, SessionId};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StartChoice {
    Wait,
    Substitute,
    Cancel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StartState {
    Asking,
    Waiting,
    Ready,
    Launching,
    Started,
    Canceled,
    Failed,
}

impl StartState {
    pub fn pending(self) -> bool {
        matches!(self, Self::Asking | Self::Waiting | Self::Ready)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedStart {
    pub id: String,
    pub title: String,
    pub agent: AgentKind,
    pub substitute: Option<AgentKind>,
    pub reset_ms: Option<i64>,
    pub deadline_ms: Option<i64>,
    pub state: StartState,
    pub suggested: StartChoice,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing_reason: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub awaiting_goal_approval: bool,
    pub note: Option<String>,
    pub session: Option<SessionId>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageAverage {
    pub agent: String,
    pub size: Option<crate::size::TaskSize>,
    pub sessions: usize,
    pub approximate: bool,
    pub windows: Vec<UsageWindowAverage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_average: Option<TokenUsage>,
    #[serde(default)]
    pub token_samples: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageWindowAverage {
    pub window: String,
    pub samples: usize,
    pub percentage_points: f64,
}

/// Actual transcript counters (input excludes cached tokens).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tokens {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
}
impl Tokens {
    pub fn accumulate(&mut self, other: Self) {
        self.input += other.input;
        self.output += other.output;
        self.cache_read += other.cache_read;
        self.cache_write += other.cache_write;
    }
    pub fn delta(self, previous: Self) -> Self {
        Self {
            input: self.input.saturating_sub(previous.input),
            output: self.output.saturating_sub(previous.output),
            cache_read: self.cache_read.saturating_sub(previous.cache_read),
            cache_write: self.cache_write.saturating_sub(previous.cache_write),
        }
    }
}
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TokenUsage {
    pub tokens: Tokens,
    /// Estimated equivalent USD at configured API rates, not a subscription bill.
    /// Priced portion only; None when no nonzero usage has a price.
    pub estimated_usd: Option<f64>,
    /// Some nonzero transcript counters have no configured price.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub has_unpriced_models: bool,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionUsage {
    pub session: SessionId,
    pub agent: AgentKind,
    pub model: Option<String>,
    pub size: Option<crate::size::TaskSize>,
    pub title: Option<String>,
    pub usage: TokenUsage,
    #[serde(default)]
    pub models: Vec<ModelUsage>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelUsage {
    pub model: Option<String>,
    pub usage: TokenUsage,
}

/// One local calendar day of estimated spend.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DayUsage {
    /// `YYYY-MM-DD` in the viewer's time zone.
    pub date: String,
    pub usage: TokenUsage,
}

/// One session in the Usage screen's top lists.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionCost {
    pub session: SessionId,
    pub agent: AgentKind,
    pub model: Option<String>,
    pub title: Option<String>,
    pub usage: TokenUsage,
    /// Why routing picked this model, when it did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing_reason: Option<String>,
}

/// Estimated usage for the app's Usage screen (`GetUsageReport`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageReport {
    /// The last 14 days, oldest first, today last; days without usage are zero.
    pub days: Vec<DayUsage>,
    /// The same 14 days per model, dearest first.
    pub models: Vec<ModelUsage>,
    /// Dearest sessions since local midnight.
    pub today: Vec<SessionCost>,
    /// Dearest sessions in the last 7 local days (today included).
    pub week: Vec<SessionCost>,
    /// This Mac fills in the per-repo rows (an empty list then means no usage, not an old Mac).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub repos_reported: bool,
    /// Spend per repo since local midnight (worktrees grouped under their repo), dearest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repos_today: Vec<RepoSpend>,
    /// Spend per repo over the last 7 local days, dearest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repos_week: Vec<RepoSpend>,
}

/// One repo's estimated spend on this Mac (the "All Macs" view merges these).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RepoSpend {
    /// Folder name of the main checkout.
    pub name: String,
    /// The main checkout on this Mac.
    pub path: String,
    /// A normalised `origin` URL: two Macs' repos are the same only when this matches.
    /// None (no remote) means this repo is never combined across Macs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<String>,
    /// Checkouts (the main one and linked worktrees) with usage in the period.
    #[serde(default)]
    pub checkouts: u32,
    #[serde(default)]
    pub claude: TokenUsage,
    #[serde(default)]
    pub codex: TokenUsage,
    /// Any other agent (antigravity).
    #[serde(default)]
    pub other: TokenUsage,
    /// The costliest sessions in this repo (at most 5).
    #[serde(default)]
    pub sessions: Vec<SessionCost>,
}

#[cfg(test)]
mod token_usage_tests {
    use super::*;

    #[test]
    fn partial_price_flag_is_additive_on_wire() {
        let old = serde_json::json!({
            "tokens": {"input": 1, "output": 2, "cache_read": 0, "cache_write": 0},
            "estimated_usd": 0.01
        });
        let mut usage: TokenUsage = serde_json::from_value(old.clone()).unwrap();
        assert!(!usage.has_unpriced_models);
        assert_eq!(serde_json::to_value(&usage).unwrap(), old);
        usage.has_unpriced_models = true;
        let new = serde_json::to_value(&usage).unwrap();
        assert_eq!(new["has_unpriced_models"], true);
        assert_eq!(new["estimated_usd"], old["estimated_usd"]);
    }
}

/// Kept in session summaries so reconnecting phones receive outstanding decisions.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct LongSession {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache: Option<CacheOffer>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub preparing: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replacement: Option<SessionId>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub replacement_ready: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub moved_prompt_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CacheOffer {
    pub id: String,
    pub context_tokens: u64,
    pub deadline_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_usd: Option<f64>,
}
