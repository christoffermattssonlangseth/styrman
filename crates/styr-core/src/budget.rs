//! Budget: how much room each agent (Claude Code, Codex, agy) has left in its
//! usage windows, from whatever Styrman can read without new secrets, and the
//! "usage limit reached … resets at" messages agents show when they run out.
//! Pure: the readers live in styrd; this is the shape, the parsing and the choice.

use serde::{Deserialize, Serialize};

/// The agents budgets are kept for, as `styr` names them.
pub const AGENTS: [&str; 3] = ["claude", "codex", "agy"];

/// How helpers are steered by the weekly pace. `Normal` changes nothing (the default);
/// `Eco` gives helpers one size smaller and prefers the agent with more room; `Auto`
/// is `Eco` while an agent is forecast to run out well before its weekly reset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GearMode {
    #[default]
    Normal,
    Eco,
    Auto,
}

impl GearMode {
    pub fn is_normal(&self) -> bool {
        *self == Self::Normal
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Eco => "eco",
            Self::Auto => "auto",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "normal" => Some(Self::Normal),
            "eco" => Some(Self::Eco),
            "auto" => Some(Self::Auto),
            _ => None,
        }
    }

    /// The gear in force: `Auto` follows the forecasts.
    pub fn effective(self, forecasts: &[PaceForecast]) -> Gear {
        match self {
            Self::Normal => Gear::Normal,
            Self::Eco => Gear::Eco,
            Self::Auto if forecasts.iter().any(PaceForecast::early) => Gear::Eco,
            Self::Auto => Gear::Normal,
        }
    }
}

/// The gear helper routing uses right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Gear {
    #[default]
    Normal,
    Eco,
}

/// A temporary rule: keep this share of each agent's window free, until `until_ms`.
/// 0 for an agent means no floor for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct FreeRule {
    pub claude_percent: u8,
    pub codex_percent: u8,
    pub until_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UsageSettings {
    pub reserve_percent: u8,
    pub wait_minutes: u32,
    pub timeout_minutes: u32,
    #[serde(skip_serializing_if = "GearMode::is_normal")]
    pub gear: GearMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub free: Option<FreeRule>,
}

impl Default for UsageSettings {
    fn default() -> Self {
        Self {
            reserve_percent: 70,
            wait_minutes: 180,
            timeout_minutes: 10,
            gear: GearMode::Normal,
            free: None,
        }
    }
}

impl UsageSettings {
    /// Why an unattended start should hold: the Claude weekly threshold, or the
    /// keep-free rule while it runs.
    pub fn reserve_reason_at(&self, budget: &AgentBudget, now: i64) -> Option<String> {
        self.reserve_reason(budget)
            .or_else(|| self.free_reason(budget, now))
    }

    /// The keep-free rule holds `budget`'s agent: its 5h window (else its tightest) has
    /// less than the floor free, or no fresh reading exists to say.
    pub fn free_reason(&self, budget: &AgentBudget, now: i64) -> Option<String> {
        let rule = self.free.filter(|r| r.until_ms > now)?;
        let floor = match budget.agent.as_str() {
            "claude" => rule.claude_percent,
            "codex" => rule.codex_percent,
            _ => return None,
        };
        if floor == 0 {
            return None;
        }
        let name = match budget.agent.as_str() {
            "claude" => "Claude",
            _ => "Codex",
        };
        let fresh = |w: &&BudgetWindow| budget.counts(w, now) && !w.uncertain(now);
        // The 5h window is what the rule protects. Without a fresh one, fall back to the
        // tightest fresh window only for a plan that has no 5h window at all (a fresh
        // weekly-only snapshot); otherwise the 5h headroom is unknown, so hold.
        let five = budget.windows.iter().find(|w| w.kind == "5h");
        let window = match five {
            Some(w) if fresh(&w) => Some(w),
            Some(_) => None,
            None if weekly_only(&budget.windows, now) => budget
                .windows
                .iter()
                .filter(fresh)
                .max_by(|a, b| {
                    AgentBudget::used(a, now).total_cmp(&AgentBudget::used(b, now))
                }),
            None => budget
                .windows
                .iter()
                .filter(fresh)
                .max_by(|a, b| {
                    AgentBudget::used(a, now).total_cmp(&AgentBudget::used(b, now))
                })
                .filter(|_| budget.windows.iter().all(|w| fresh(&w))),
        };
        let Some(w) = window else {
            return Some(format!(
                "{name} has no fresh 5h reading and the keep-{floor}%-free rule is on"
            ));
        };
        let free = (1.0 - AgentBudget::used(w, now)).clamp(0.0, 1.0) * 100.0;
        (free < f64::from(floor)).then(|| {
            format!(
                "{name} has {free:.0}% of its {} window free; the rule keeps {floor}% free",
                w.kind
            )
        })
    }

    pub fn reserve_reason(&self, budget: &AgentBudget) -> Option<String> {
        if budget.agent != "claude" {
            return None;
        }
        let weekly = budget.windows.iter().find(|w| w.kind == "weekly")?;
        let used = weekly.used_fraction * 100.0;
        (used > f64::from(self.reserve_percent)).then(|| {
            format!(
                "Claude weekly usage is {used:.0}% (reserve threshold {}%)",
                self.reserve_percent
            )
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Budget {
    pub at_ms: i64,
    pub agents: Vec<AgentBudget>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentBudget {
    /// "claude", "codex" or "agy".
    pub agent: String,
    /// One per window ("5h", "weekly", or the title a source gave), freshest source each.
    #[serde(default)]
    pub windows: Vec<BudgetWindow>,
    /// The agent said it hit its limit; this is when it said it resets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub out: Option<BudgetOut>,
    /// Most recent successful check. A print-mode success establishes availability,
    /// but does not measure a percentage in any usage window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe_ok_ms: Option<i64>,
    /// Installed and checked by Styrman (`styr agents`).
    #[serde(default)]
    pub installed: bool,
    #[serde(default)]
    pub verified: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BudgetWindow {
    /// "5h", "weekly", or a source's own title.
    pub kind: String,
    pub used_fraction: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at_ms: Option<i64>,
    /// "karv", "agent log", "agent error", "probe" or "assumed".
    pub source: String,
    pub observed_at_ms: i64,
    #[serde(default)]
    pub confidence: Confidence,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Confidence {
    #[default]
    Low,
    Medium,
    High,
}

impl BudgetWindow {
    /// Effective reading after a known reset, until a fresh measurement arrives.
    pub fn at(&self, now: i64) -> Self {
        match self.resets_at_ms {
            Some(reset) if reset <= now && self.observed_at_ms < reset => Self {
                used_fraction: 0.0,
                source: "assumed".into(),
                observed_at_ms: reset,
                confidence: Confidence::Low,
                ..self.clone()
            },
            _ => self.clone(),
        }
    }

    pub fn uncertain(&self, now: i64) -> bool {
        self.source == "assumed" || now.saturating_sub(self.observed_at_ms) > 7_200_000
    }
}

/// An agent out of budget: from its own message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BudgetOut {
    /// None: the message didn't say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until_ms: Option<i64>,
    pub seen_at_ms: i64,
    /// The message, one line, short.
    pub message: String,
    /// "session" (Styrman saw it), "claude-log".
    pub source: String,
}

impl BudgetOut {
    /// Still out at `now`: until a known reset, or for 5 hours when it didn't say.
    pub fn active(&self, now: i64) -> bool {
        match self.until_ms {
            Some(t) => t > now,
            None => now - self.seen_at_ms < 5 * 3_600_000,
        }
    }
}

/// A fresh agent snapshot containing only the weekly window is evidence that
/// the plan has no five-hour window (rather than a missing Karv reading).
pub fn weekly_only(windows: &[BudgetWindow], now: i64) -> bool {
    !windows.is_empty()
        && windows
            .iter()
            .all(|w| w.kind == "weekly" && !w.uncertain(now))
}

/// Reject a mislabeled five-hour meter even if time has passed since Karv
/// observed it.
pub fn valid_karv_window(kind: &str, reset: i64, observed: i64, now: i64) -> bool {
    kind != "5h" || reset <= observed.min(now).saturating_add(5 * 3_600_000)
}

/// A window's kind from its length.
pub fn window_kind(seconds: Option<f64>, title: &str) -> String {
    match seconds.map(|s| s.round() as i64) {
        Some(18_000) => "5h".into(),
        Some(604_800) => "weekly".into(),
        _ => {
            let t = title.to_ascii_lowercase();
            if t.contains("5h")
                || t.contains("5-hour")
                || t.contains("5 hour")
                || t.contains("session")
            {
                "5h".into()
            } else if t.contains("week") {
                "weekly".into()
            } else {
                title.to_owned()
            }
        }
    }
}

impl AgentBudget {
    pub fn new(agent: &str) -> Self {
        Self {
            agent: agent.into(),
            windows: Vec::new(),
            out: None,
            probe_ok_ms: None,
            installed: false,
            verified: false,
        }
    }

    /// Add a window, keeping the freshest figure per kind.
    pub fn add(&mut self, w: BudgetWindow) {
        match self.windows.iter_mut().find(|x| x.kind == w.kind) {
            Some(x) if x.observed_at_ms >= w.observed_at_ms => {}
            Some(x) => *x = w,
            None => self.windows.push(w),
        }
        self.windows.sort_by_key(|w| match w.kind.as_str() {
            "5h" => 0,
            "weekly" => 1,
            _ => 2,
        });
    }

    /// Keep the latest limit message.
    pub fn saw_out(&mut self, out: BudgetOut) {
        if self
            .out
            .as_ref()
            .is_none_or(|o| o.seen_at_ms < out.seen_at_ms)
        {
            self.out = Some(out);
        }
    }

    /// Share used in a window at `now`: none once it has reset.
    fn used(w: &BudgetWindow, now: i64) -> f64 {
        if w.resets_at_ms
            .is_some_and(|r| r <= now && w.observed_at_ms < r)
        {
            0.0
        } else {
            w.used_fraction
        }
    }

    pub fn probe_confirms_availability(&self, window: &BudgetWindow, now: i64) -> bool {
        self.probe_ok_ms.is_some_and(|at| {
            window.uncertain(now)
                && at >= window.observed_at_ms
                && now.saturating_sub(at) < 30 * 60_000
        })
    }

    /// Whether a window's reading counts at `now`: the rule `room` uses (a spent reading
    /// that a recent successful probe contradicts is discarded).
    fn counts(&self, w: &BudgetWindow, now: i64) -> bool {
        w.used_fraction < 1.0 || !self.probe_confirms_availability(w, now)
    }

    /// Room left (0..=1) at `now`: the tightest window; None when nothing is known.
    pub fn room(&self, now: i64) -> Option<f64> {
        if self.out.as_ref().is_some_and(|o| o.active(now)) {
            return Some(0.0);
        }
        self.windows
            .iter()
            .filter(|w| self.counts(w, now))
            .map(|w| 1.0 - Self::used(w, now))
            .reduce(f64::min)
            .map(|r| r.clamp(0.0, 1.0))
    }

    /// One line: "5h 12% (resets 14:00) · weekly 94% · codex log, 3m ago".
    pub fn line(&self, now: i64, clock: impl Fn(i64) -> String) -> String {
        let mut parts = Vec::new();
        if let Some(o) = self.out.as_ref().filter(|o| o.active(now)) {
            let out = match o.until_ms {
                Some(t) => format!("OUT until {}", clock(t)),
                None => "OUT (reset time not given)".into(),
            };
            parts.push(format!("{out} [{}, {}]", o.source, age(now - o.seen_at_ms)));
        }
        if let Some(at) = self.probe_ok_ms {
            parts.push(format!("probe succeeded {}", age(now - at)));
        }
        for w in &self.windows {
            let w = w.at(now);
            let reset = w.resets_at_ms.filter(|r| *r > now);
            let pct = (w.used_fraction * 100.0).round();
            let mut s = format!("{} {pct}%", w.kind);
            if let Some(r) = reset {
                s.push_str(&format!(" (resets {})", clock(r)));
            } else if w.resets_at_ms.is_some() {
                s.push_str(" (reset since)");
            }
            s.push_str(&format!(" [{}, {}]", w.source, age(now - w.observed_at_ms)));
            parts.push(s);
        }
        if parts.is_empty() {
            return "unknown: no figures from Karv, its own logs or its sessions".into();
        }
        parts.join(" · ")
    }
}

/// "3m ago", "2h ago", "4d ago".
pub fn age(ms: i64) -> String {
    let s = (ms / 1000).max(0);
    if s < 60 {
        "just now".into()
    } else if s < 3600 {
        format!("{}m ago", s / 60)
    } else if s < 86_400 {
        format!("{}h ago", s / 3600)
    } else {
        format!("{}d ago", s / 86_400)
    }
}

const FORECAST_MIN_ELAPSED_MS: f64 = 12.0 * 3_600_000.0;
const FORECAST_MIN_USED: f64 = 0.03;
/// `Auto` gear turns to Eco when an agent runs out this long before its reset.
const EARLY_MS: i64 = 12 * 3_600_000;

/// "At this pace, empty <exhausts_at_ms>, resets <resets_at_ms>": the week's forecast.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaceForecast {
    pub agent: String,
    /// When the weekly window runs out at the pace so far; none when it lasts to the reset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exhausts_at_ms: Option<i64>,
    pub resets_at_ms: i64,
}

impl PaceForecast {
    /// "Claude: at this pace, empty Thu 14:00, resets Sat 09:00." `clock` formats a time.
    pub fn sentence(&self, name: &str, clock: impl Fn(i64) -> String) -> String {
        match self.exhausts_at_ms {
            Some(at) => format!(
                "{name}: at this pace, empty {}, resets {}.",
                clock(at),
                clock(self.resets_at_ms)
            ),
            None => format!(
                "{name}: at this pace, lasts until it resets {}.",
                clock(self.resets_at_ms)
            ),
        }
    }

    /// Runs out well before the reset.
    pub fn early(&self) -> bool {
        self.exhausts_at_ms
            .is_some_and(|at| self.resets_at_ms - at >= EARLY_MS)
    }
}

/// What the phone shows on Usage: the gear, one forecast per agent that has enough data,
/// and the keep-free rule if it is running.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaceView {
    pub gear: GearMode,
    pub effective: Gear,
    #[serde(default)]
    pub forecasts: Vec<PaceForecast>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free: Option<FreeRule>,
}

impl Budget {
    pub fn forecasts(&self) -> Vec<PaceForecast> {
        self.agents
            .iter()
            .filter_map(|a| a.weekly_forecast(self.at_ms))
            .collect()
    }
}

impl UsageSettings {
    /// The gear in force for `budget`.
    pub fn gear_now(&self, budget: &Budget) -> Gear {
        match self.gear {
            GearMode::Normal => Gear::Normal,
            mode => mode.effective(&budget.forecasts()),
        }
    }

    pub fn pace_view(&self, budget: &Budget) -> PaceView {
        let forecasts = budget.forecasts();
        PaceView {
            gear: self.gear,
            effective: self.gear.effective(&forecasts),
            forecasts,
            free: self.free.filter(|r| r.until_ms > budget.at_ms),
        }
    }
}

const DAY_MS: f64 = 86_400_000.0;

/// What an agent has to spend per day of its week: weekly share left over the days until
/// the weekly reset (at least half a day; 7 when the reset is unknown).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WeeklyPace {
    /// Share of the week left, 0..=1.
    pub left: f64,
    /// Days until the weekly reset, as scored (at least half a day).
    pub days: f64,
    /// Days until the weekly reset as it is, for display.
    pub days_real: f64,
    /// Whether the reset time was known.
    pub reset_known: bool,
    /// `left / days`, as a share per day.
    pub per_day: f64,
}

impl AgentBudget {
    /// The weekly figures at `now`; None when there is no weekly window.
    pub fn weekly_pace(&self, now: i64) -> Option<WeeklyPace> {
        let w = self
            .windows
            .iter()
            .find(|w| w.kind == "weekly" && self.counts(w, now))?;
        let left = (1.0 - Self::used(w, now)).clamp(0.0, 1.0);
        let reset = w.resets_at_ms.filter(|r| *r > now);
        let real = reset.map(|r| (r - now) as f64 / DAY_MS);
        let days = real.map_or(7.0, |d| d.max(0.5));
        Some(WeeklyPace {
            left,
            days,
            days_real: real.unwrap_or(7.0),
            reset_known: reset.is_some(),
            per_day: left / days,
        })
    }

    /// Where the week is heading at the pace so far. None until there is enough to say:
    /// no fresh weekly reading, a reset not known, under 12 hours into the week or under
    /// 3% used.
    pub fn weekly_forecast(&self, now: i64) -> Option<PaceForecast> {
        let w = self
            .windows
            .iter()
            .find(|w| w.kind == "weekly" && self.counts(w, now) && !w.uncertain(now))?;
        let reset = w.resets_at_ms.filter(|r| *r > now)?;
        let elapsed = (now - (reset - 7 * DAY_MS as i64)) as f64;
        let used = Self::used(w, now);
        if elapsed < FORECAST_MIN_ELAPSED_MS || used < FORECAST_MIN_USED {
            return None;
        }
        let empty = now + ((1.0 - used) / used * elapsed) as i64;
        Some(PaceForecast {
            agent: self.agent.clone(),
            exhausts_at_ms: (empty < reset).then_some(empty),
            resets_at_ms: reset,
        })
    }

    /// The 5-hour window is at least 90% used at `now`.
    pub fn five_hour_nearly_used(&self, now: i64) -> bool {
        self.windows
            .iter()
            .any(|w| w.kind == "5h" && self.counts(w, now) && Self::used(w, now) >= 0.9)
    }

    /// Share per day this agent can spend: weekly left over days to reset. Without a weekly
    /// reading the tightest known room (half when nothing is known) over 7 days.
    pub fn per_day(&self, now: i64) -> f64 {
        match self.weekly_pace(now) {
            Some(p) => p.per_day,
            None => self.room(now).unwrap_or(0.5) / 7.0,
        }
    }
}

/// The agent with the most weekly reserve per day among `candidates` (installed and
/// verified, say), and one line on why. Score: weekly share left / days until the weekly
/// reset (7 when unknown). Unknown readings count as half a week over 7 days; an agent
/// that is out scores nothing and is skipped. An agent with its 5-hour window 90% used
/// is skipped unless nothing else is left. None when every candidate is out.
pub fn pick(budget: &Budget, candidates: &[&str], now: i64) -> Option<(String, String)> {
    let find = |c: &str| budget.agents.iter().find(|a| a.agent == c);
    // Rank: measured with room and a free 5h window, then measured but 5h nearly used,
    // then unknown (no usable reading), which stays usable when nothing else is left.
    let tier = |a: Option<&AgentBudget>| match a {
        Some(a) if a.room(now).is_some() => u8::from(a.five_hour_nearly_used(now)),
        _ => 2,
    };
    let mut best: Option<(&str, u8, f64)> = None;
    for &c in candidates {
        let a = find(c);
        if a.and_then(|a| a.room(now)).is_some_and(|r| r <= 0.0) {
            continue;
        }
        let score = a.map_or(0.5 / 7.0, |a| a.per_day(now));
        let t = tier(a);
        let better = match best {
            None => true,
            Some((_, bt, b_score)) => t < bt || (t == bt && score > b_score),
        };
        if better {
            best = Some((c, t, score));
        }
    }
    let (agent, tier, score) = best?;
    let busy = tier == 1;
    let pct = |x: f64| (x * 100.0).round();
    let others: Vec<String> = candidates
        .iter()
        .filter(|&&c| c != agent)
        .map(|&c| {
            let a = find(c);
            match a.and_then(|a| a.room(now)) {
                Some(r) if r <= 0.0 => format!("{c} out"),
                None => format!("{c} unknown"),
                Some(_) => {
                    let busy = if a.is_some_and(|a| a.five_hour_nearly_used(now)) {
                        ", 5h nearly used"
                    } else {
                        ""
                    };
                    format!("{c} {}%/day{busy}", pct(a.map_or(0.0, |a| a.per_day(now))))
                }
            }
        })
        .collect();
    let mine = match find(agent).and_then(|a| a.weekly_pace(now)) {
        Some(p) => {
            let reset = if p.reset_known {
                if p.days_real < 1.0 {
                    format!("resets in {:.0} hours", (p.days_real * 24.0).max(0.0).round())
                } else {
                    format!("resets in {:.1} days", p.days_real)
                }
            } else {
                "reset unknown, counted as 7 days".into()
            };
            format!(
                "{}% of the week left, {reset} ({}%/day)",
                pct(p.left),
                pct(p.per_day)
            )
        }
        None => match find(agent).and_then(|a| a.room(now)) {
            Some(r) => format!("{}% left, no weekly figure ({}%/day over 7 days)", pct(r), pct(score)),
            None => "room unknown, counted as half a week".into(),
        },
    };
    let busy = if busy { ", 5h nearly used but nothing else is left" } else { "" };
    let why = if others.is_empty() {
        format!("{agent}: {mine}{busy}, the only one installed and verified")
    } else {
        format!("{agent}: {mine}{busy} vs {}", others.join(", "))
    };
    Some((agent.to_owned(), why))
}

// ---- Limit messages ----

/// An agent's "you've hit your limit" message, with the reset time if it gave one.
#[derive(Debug, Clone, PartialEq)]
pub struct LimitHit {
    pub until_ms: Option<i64>,
}

const LIMIT_PHRASES: [&str; 10] = [
    "quota reached",
    "usage limit reached",
    "hit your usage limit",
    "hit your limit",
    "limit reached",
    "quota exceeded",
    "exhausted your capacity",
    "exhausted your quota",
    "quota will reset",
    "resource_exhausted",
];

/// The text in an event that could be an agent saying it ran out: errors, notices,
/// its final replies, a failed turn's last message.
pub fn limit_text(kind: &crate::event::EventKind) -> Option<&str> {
    use crate::event::{EventKind, TextMode, TurnEndReason};
    match kind {
        EventKind::Error { message, .. } => Some(message),
        EventKind::Notice { text, .. } => Some(text),
        // Replies only when short: an agent's own limit notice is one line ("You've hit
        // your limit · resets 3pm"); a longer reply is the agent talking *about* limits.
        EventKind::AssistantMessage {
            text,
            mode: TextMode::Final,
            ..
        } if text.len() <= 200 && leads_with_limit(text) => Some(text),
        EventKind::TurnEnded {
            reason: TurnEndReason::Failed,
            last_message: Some(m),
            ..
        } => Some(m),
        _ => None,
    }
}

fn quota_429(low: &str) -> bool {
    low.contains("http 429")
        && low
            .split(|c: char| !c.is_alphanumeric())
            .any(|word| matches!(word, "quota" | "limit" | "limits"))
}

/// A reply that opens with a limit phrase, as agents' own notices do ("You've hit
/// your limit · resets 3pm", "Claude AI usage limit reached|…").
fn leads_with_limit(text: &str) -> bool {
    let low = text.to_lowercase();
    (low.trim_start().starts_with("http 429") && quota_429(&low))
        || LIMIT_PHRASES
            .iter()
            .filter_map(|p| low.find(p))
            // In the opening words, with no sentence before it ("I stopped there: …").
            .any(|at| at < 40 && !low[..at].contains([':', '.', '!', '?', '\n']))
}

/// Whether `text` is an agent saying it ran out, and until when. `now_ms` and
/// `offset_secs` (local time minus UTC) place clock times like "resets 3pm".
/// Long texts are an agent talking *about* limits, not hitting one.
pub fn limit_hit(text: &str, now_ms: i64, offset_secs: i64) -> Option<LimitHit> {
    if text.len() > 600 {
        return None;
    }
    let low = text.to_lowercase();
    if !quota_429(&low) && !LIMIT_PHRASES.iter().any(|p| low.contains(p)) {
        return None;
    }
    // Claude Code's old form: "Claude AI usage limit reached|1796772044".
    if let Some((_, tail)) = low.split_once("limit reached|")
        && let Ok(secs) = tail.trim().parse::<i64>()
    {
        return Some(LimitHit {
            until_ms: Some(secs * 1000),
        });
    }
    Some(LimitHit {
        until_ms: reset_time(&low, now_ms, offset_secs),
    })
}

/// The reset time after "resets", "try again at/in", "reset after", "until".
fn reset_time(low: &str, now_ms: i64, offset: i64) -> Option<i64> {
    const KEYS: [&str; 9] = [
        "resets at ",
        "resets ",
        "reset at ",
        "reset after ",
        "reset in ",
        "try again at ",
        "try again in ",
        "available again at ",
        "until ",
    ];
    let (key, rest) = KEYS
        .iter()
        .filter_map(|k| low.find(k).map(|i| (*k, &low[i + k.len()..])))
        .min_by_key(|(_, r)| std::cmp::Reverse(r.len()))?;
    let rest: String = rest
        .chars()
        .take_while(|c| !matches!(c, '(' | '\n' | '|' | '·' | '∙'))
        .collect();
    let rest = rest
        .split(". ")
        .next()
        .unwrap_or("")
        .trim()
        .trim_end_matches('.');
    if key.ends_with("in ") || key == "reset after " || rest.starts_with("in ") {
        return duration(rest.trim_start_matches("in "))
            .and_then(|d| now_ms.checked_add(d.checked_mul(1000)?));
    }
    clock_time(rest, now_ms, offset)
}

/// "2 days 3 hours 5 minutes", "18h47m12s", "4h 5m".
fn duration(s: &str) -> Option<i64> {
    let mut total = 0i64;
    let mut num = String::new();
    let mut any = false;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_ascii_digit() {
            num.push(c);
            continue;
        }
        if c == ' ' || c == ',' {
            if num.is_empty() {
                continue;
            }
            if chars.peek().is_some_and(|n| n.is_ascii_digit()) {
                return None;
            }
            continue;
        }
        if num.is_empty() {
            if c.is_alphabetic() && any {
                // "and", trailing words
                let word: String = std::iter::once(c)
                    .chain(std::iter::from_fn(|| chars.next_if(|c| c.is_alphabetic())))
                    .collect();
                if word == "and" {
                    continue;
                }
                break;
            }
            continue;
        }
        let word: String = std::iter::once(c)
            .chain(std::iter::from_fn(|| chars.next_if(|c| c.is_alphabetic())))
            .collect();
        let n: i64 = num.parse().ok()?;
        num.clear();
        let unit = match word.as_str() {
            "d" | "day" | "days" => 86_400,
            "h" | "hr" | "hrs" | "hour" | "hours" => 3600,
            "m" | "min" | "mins" | "minute" | "minutes" => 60,
            "s" | "sec" | "secs" | "second" | "seconds" => 1,
            _ => return None,
        };
        total = total.checked_add(n.checked_mul(unit)?)?;
        any = true;
    }
    any.then_some(total)
}

const MONTHS: [&str; 12] = [
    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
];
const WEEKDAYS: [&str; 7] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];

/// "3pm", "3:05 pm", "14:00", "dec 12, 9am", "dec 12th, 2026 3:05 pm", "saturday",
/// "sat 9am": the next such local time after `now_ms`.
fn clock_time(s: &str, now_ms: i64, offset: i64) -> Option<i64> {
    let words: Vec<String> = s
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|w| !w.is_empty() && *w != "at" && *w != "on")
        .map(str::to_owned)
        .collect();
    let local_now = now_ms / 1000 + offset;
    let today = local_now.div_euclid(86_400);
    let (mut month, mut day, mut year, mut weekday) = (None, None, None, None);
    let (mut hour, mut minute) = (None, 0i64);
    let mut i = 0;
    while i < words.len() {
        let w = words[i].as_str();
        if let Some(m) = MONTHS.iter().position(|m| w.starts_with(m)) {
            month = Some(m as i64 + 1);
        } else if let Some(d) = WEEKDAYS.iter().position(|d| w.starts_with(d)) {
            weekday = Some(d as i64);
        } else if w == "tomorrow" {
            day = Some(-1);
        } else if let Some((h, m)) = parse_clock(w, words.get(i + 1).map(String::as_str)) {
            if words
                .get(i + 1)
                .is_some_and(|n| matches!(n.as_str(), "am" | "pm" | "a.m." | "p.m."))
            {
                i += 1;
            }
            hour = Some(h);
            minute = m;
        } else {
            let digits: String = w.chars().take_while(char::is_ascii_digit).collect();
            if let Ok(n) = digits.parse::<i64>() {
                if n > 31 && digits.len() == 4 {
                    year = Some(n);
                } else if (1..=31).contains(&n) && month.is_some() && day.is_none() {
                    day = Some(n);
                } else {
                    break;
                }
            } else if hour.is_some() || month.is_some() || weekday.is_some() {
                break;
            } else {
                return None;
            }
        }
        i += 1;
    }
    let secs = hour.unwrap_or(0) * 3600 + minute * 60;
    let local = if let (Some(m), Some(d)) = (month, day.filter(|d| *d > 0)) {
        let (cy, _, _) = civil_from_days(today);
        let mut y = year.unwrap_or(cy);
        let mut t = days_from_civil(y, m, d) * 86_400 + secs;
        if year.is_none() && t <= local_now {
            y += 1;
            t = days_from_civil(y, m, d) * 86_400 + secs;
        }
        t
    } else if day == Some(-1) {
        (today + 1) * 86_400 + secs
    } else if let Some(wd) = weekday {
        // 1970-01-01 was a Thursday (3, counting Monday as 0).
        let now_wd = (today + 3).rem_euclid(7);
        let mut ahead = (wd - now_wd).rem_euclid(7);
        let t = (today + ahead) * 86_400 + secs;
        if t <= local_now {
            ahead += 7;
        }
        (today + ahead) * 86_400 + secs
    } else {
        hour?;
        let t = today * 86_400 + secs;
        if t <= local_now { t + 86_400 } else { t }
    };
    Some((local - offset) * 1000)
}

/// "3pm", "3:05pm", "3:05" + "pm", "14:00", "9am".
fn parse_clock(w: &str, next: Option<&str>) -> Option<(i64, i64)> {
    let (body, suffix) = if let Some(b) = w.strip_suffix("am").or_else(|| w.strip_suffix("a.m.")) {
        (b, Some(false))
    } else if let Some(b) = w.strip_suffix("pm").or_else(|| w.strip_suffix("p.m.")) {
        (b, Some(true))
    } else {
        let s = match next {
            Some("am" | "a.m.") => Some(false),
            Some("pm" | "p.m.") => Some(true),
            _ => None,
        };
        (w, s)
    };
    let (h, m) = match body.split_once(':') {
        Some((h, m)) => (h.parse::<i64>().ok()?, m.parse::<i64>().ok()?),
        None if suffix.is_some() => (body.parse::<i64>().ok()?, 0),
        None => return None,
    };
    if !(0..60).contains(&m) {
        return None;
    }
    let h = match suffix {
        Some(pm) if (1..=12).contains(&h) => h % 12 + if pm { 12 } else { 0 },
        Some(_) => return None,
        None if (0..24).contains(&h) => h,
        None => return None,
    };
    Some((h, m))
}

/// Days since 1970-01-01 for a proleptic Gregorian date (Howard Hinnant's).
pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

pub fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (
        if m <= 2 {
            yoe + era * 400 + 1
        } else {
            yoe + era * 400
        },
        m,
        d,
    )
}

/// "2026-12-08T22:11:07.865Z" (UTC, as Codex and Claude Code write) → ms.
pub fn parse_rfc3339_utc(s: &str) -> Option<i64> {
    let s = s.trim().trim_end_matches('Z');
    let (date, time) = s.split_once('T')?;
    let mut d = date.split('-').map(|p| p.parse::<i64>());
    let (y, m, day) = (d.next()?.ok()?, d.next()?.ok()?, d.next()?.ok()?);
    let mut t = time.split(':');
    let (h, mi) = (
        t.next()?.parse::<i64>().ok()?,
        t.next()?.parse::<i64>().ok()?,
    );
    let sec: f64 = t.next().unwrap_or("0").parse().ok()?;
    Some(
        (days_from_civil(y, m, day) * 86_400 + h * 3600 + mi * 60) * 1000
            + (sec * 1000.0).round() as i64,
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_reply_about_limits_is_not_a_limit_hit() {
        use crate::event::{EventKind, TextMode};
        let reply = |text: &str| EventKind::AssistantMessage {
            message: crate::ids::MessageId::from("m1"),
            text: text.to_owned(),
            mode: TextMode::Final,
        };
        let talk = reply(
            "I stopped there: Gemini's limit reached for this week, so agy can't continue. The tests pass and the branch is committed; resume after Saturday evening when the quota resets, and I'll pick it up.",
        );
        assert_eq!(limit_text(&talk), None);
        let notice = reply("You've hit your limit · resets 3pm");
        assert_eq!(
            limit_text(&notice),
            Some("You've hit your limit · resets 3pm")
        );
    }

    use super::*;

    /// 2026-12-09 10:00 local in UTC+1 (09:00 UTC), a Wednesday.
    const OFF: i64 = 3600;
    fn now() -> i64 {
        (days_from_civil(2026, 12, 9) * 86_400 + 9 * 3600) * 1000
    }
    fn local(y: i64, m: i64, d: i64, h: i64, mi: i64) -> i64 {
        (days_from_civil(y, m, d) * 86_400 + h * 3600 + mi * 60 - OFF) * 1000
    }

    #[test]
    fn reads_reset_times_from_limit_messages() {
        let hit = |t: &str| limit_hit(t, now(), OFF).map(|h| h.until_ms);
        assert_eq!(
            hit("You've hit your limit · resets 3pm (Europe/Stockholm)"),
            Some(Some(local(2026, 12, 9, 15, 0)))
        );
        assert_eq!(
            hit("5-hour limit reached ∙ resets 9am"),
            Some(Some(local(2026, 12, 10, 9, 0))),
            "9am has passed today: tomorrow"
        );
        assert_eq!(
            hit("Weekly limit reached ∙ resets Dec 12, 9am"),
            Some(Some(local(2026, 12, 12, 9, 0)))
        );
        assert_eq!(
            hit(
                "You've hit your usage limit. Upgrade to Pro (https://openai.com/chatgpt/pricing), or try again at 3:05 PM."
            ),
            Some(Some(local(2026, 12, 9, 15, 5)))
        );
        assert_eq!(
            hit("You've hit your usage limit. Try again in 4 days 3 hours 5 minutes."),
            Some(Some(now() + (4 * 86_400 + 3 * 3600 + 5 * 60) * 1000))
        );
        assert_eq!(
            hit(
                "You have exhausted your capacity on this model. Your quota will reset after 18h47m12s."
            ),
            Some(Some(now() + (18 * 3600 + 47 * 60 + 12) * 1000))
        );
        assert_eq!(
            hit("Usage limit reached until Saturday"),
            Some(Some(local(2026, 12, 12, 0, 0)))
        );
        assert_eq!(
            hit("Claude AI usage limit reached|1796772044"),
            Some(Some(1_796_772_044_000))
        );
        assert_eq!(hit("Usage limit reached"), Some(None));
        assert_eq!(hit("HTTP 429: quota exceeded"), Some(None));
        assert_eq!(hit("All tests pass."), None);
        let essay = format!(
            "When the usage limit reached message shows up, {}",
            "x".repeat(700)
        );
        assert_eq!(hit(&essay), None, "a long reply about limits isn't one");
    }

    #[test]
    fn parses_utc_timestamps() {
        assert_eq!(parse_rfc3339_utc("1970-01-01T00:00:01.5Z"), Some(1500));
        assert_eq!(
            parse_rfc3339_utc("2026-12-08T22:11:07.865Z"),
            Some((days_from_civil(2026, 12, 8) * 86_400 + 22 * 3600 + 11 * 60 + 7) * 1000 + 865)
        );
    }

    #[test]
    fn http_429_requires_quota_evidence() {
        assert!(limit_hit("WebFetch failed: HTTP 429 from example.com", 1, 0).is_none());
        assert!(limit_hit("HTTP 429 Too Many Requests", 1, 0).is_none());
        assert!(limit_hit("HTTP 429: Individual quota reached", 1, 0).is_some());
        assert!(limit_hit("HTTP 429: usage limit", 1, 0).is_some());
    }

    #[test]
    fn post_reset_observation_keeps_actual_usage() {
        let mut w = win("weekly", 0.45);
        let reset = w.resets_at_ms.unwrap();
        assert_eq!(w.at(reset).used_fraction, 0.0);
        w.observed_at_ms = reset;
        assert_eq!(w.at(reset).used_fraction, 0.45);
        w.observed_at_ms += 1;
        let mut a = AgentBudget::new("codex");
        a.add(w.clone());
        assert_eq!(w.at(reset + 1), w);
        assert_eq!(a.room(reset + 1), Some(0.55));
    }

    fn win(kind: &str, used: f64) -> BudgetWindow {
        BudgetWindow {
            kind: kind.into(),
            used_fraction: used,
            resets_at_ms: Some(now() + 3_600_000),
            source: "karv".into(),
            observed_at_ms: now() - 60_000,
            confidence: Confidence::Medium,
        }
    }

    fn wk(used: f64, reset_days: Option<f64>) -> BudgetWindow {
        let mut w = win("weekly", used);
        w.resets_at_ms = reset_days.map(|d| now() + (d * 86_400_000.0) as i64);
        w
    }

    fn agent(name: &str, ws: Vec<BudgetWindow>) -> AgentBudget {
        let mut a = AgentBudget::new(name);
        for w in ws {
            a.add(w);
        }
        a
    }

    fn budget_of(agents: Vec<AgentBudget>) -> Budget {
        Budget {
            at_ms: now(),
            agents,
        }
    }

    #[test]
    fn picks_the_agent_with_room() {
        let codex = agent("codex", vec![win("5h", 0.12), win("weekly", 0.94)]);
        let claude = agent("claude", vec![win("5h", 0.3)]);
        let mut agy = AgentBudget::new("agy");
        agy.saw_out(BudgetOut {
            until_ms: Some(now() + 86_400_000),
            seen_at_ms: now(),
            message: "quota".into(),
            source: "session".into(),
        });
        let b = budget_of(vec![claude, codex, agy]);
        // claude has only a 5h reading: 70% over 7 days = 10%/day; codex 6% over ~0.04 d
        // clamps to 0.5 d = 12%/day.
        let (a, _) = pick(&b, &["claude", "codex", "agy"], now()).unwrap();
        assert_eq!(a, "codex");
        // Unknown (half a week over 7 days) beats a nearly spent week; nothing beats out.
        let (a, _) = pick(&b, &["agy", "gemini-unknown"], now()).unwrap();
        assert_eq!(a, "gemini-unknown");
        assert!(pick(&b, &["agy"], now()).is_none());
        let why = pick(&b, &["codex"], now()).unwrap().1;
        assert!(why.ends_with("the only one installed and verified"), "{why}");
    }

    #[test]
    fn weekly_reserve_per_day_beats_percent_left() {
        // The owner's case: claude 42% used, resets in 2.4 days (24%/day);
        // codex 13% used, resets in 6 days (14%/day).
        let b = budget_of(vec![
            agent("codex", vec![win("5h", 0.1), wk(0.13, Some(6.0))]),
            agent("claude", vec![win("5h", 0.1), wk(0.42, Some(2.4))]),
        ]);
        let (a, why) = pick(&b, &["codex", "claude"], now()).unwrap();
        assert_eq!(a, "claude");
        assert_eq!(
            why,
            "claude: 58% of the week left, resets in 2.4 days (24%/day) vs codex 14%/day"
        );
    }

    #[test]
    fn skips_a_nearly_used_five_hour_window_unless_nothing_else_is_left() {
        let b = budget_of(vec![
            agent("claude", vec![win("5h", 0.92), wk(0.1, Some(2.0))]),
            agent("codex", vec![win("5h", 0.1), wk(0.9, Some(6.0))]),
        ]);
        assert_eq!(pick(&b, &["claude", "codex"], now()).unwrap().0, "codex");
        let (a, why) = pick(&b, &["claude"], now()).unwrap();
        assert_eq!(a, "claude");
        assert!(why.contains("5h nearly used"), "{why}");
        // The other is out: the busy one is used anyway.
        let mut b = b;
        b.agents[1].saw_out(BudgetOut {
            until_ms: Some(now() + 86_400_000),
            seen_at_ms: now(),
            message: "quota".into(),
            source: "session".into(),
        });
        assert_eq!(pick(&b, &["claude", "codex"], now()).unwrap().0, "claude");
    }

    #[test]
    fn unknown_ranks_below_any_measured_agent_with_room() {
        // A measured agent with a nearly spent week still beats one nobody has a reading for.
        let b = budget_of(vec![
            AgentBudget::new("agy"),
            agent("codex", vec![win("5h", 0.1), wk(0.94, Some(6.0))]),
        ]);
        assert_eq!(pick(&b, &["agy", "codex"], now()).unwrap().0, "codex");
        assert_eq!(pick(&b, &["agy", "gemini-unknown"], now()).unwrap().0, "agy");
        // Even a measured agent whose 5h window is nearly used beats unknown.
        let b = budget_of(vec![
            AgentBudget::new("agy"),
            agent("codex", vec![win("5h", 0.95), wk(0.5, Some(3.0))]),
        ]);
        assert_eq!(pick(&b, &["agy", "codex"], now()).unwrap().0, "codex");
        // Unknown is still usable when nothing else is.
        assert_eq!(pick(&b, &["agy"], now()).unwrap().0, "agy");
    }

    #[test]
    fn a_stale_spent_reading_a_probe_contradicts_is_discarded_here_too() {
        // Weekly says 100% used, but a probe succeeded after that reading: room() drops it.
        let mut stale = wk(1.0, Some(3.0));
        stale.source = "assumed".into();
        stale.observed_at_ms = now() - 3 * 3_600_000;
        let mut codex = agent("codex", vec![win("5h", 0.1), stale]);
        codex.probe_ok_ms = Some(now() - 60_000);
        assert!(codex.room(now()).is_some_and(|r| r > 0.0));
        assert!(codex.weekly_pace(now()).is_none());
        let claude = agent("claude", vec![win("5h", 0.1), wk(0.9, Some(6.0))]);
        let b = budget_of(vec![claude, codex]);
        // codex isn't ranked at zero: the 5h room over 7 days (12.9%/day) beats 1.7%/day.
        assert_eq!(pick(&b, &["claude", "codex"], now()).unwrap().0, "codex");
    }

    #[test]
    fn why_shows_the_real_time_to_reset_not_the_floor() {
        let b = budget_of(vec![agent("claude", vec![win("5h", 0.1), wk(0.2, Some(0.125))])]);
        let why = pick(&b, &["claude"], now()).unwrap().1;
        assert!(why.contains("resets in 3 hours"), "{why}");
        assert!(why.contains("(160%/day)"), "{why}");
        let p = b.agents[0].weekly_pace(now()).unwrap();
        assert_eq!((p.days, p.days_real), (0.5, 0.125));
    }

    #[test]
    fn unknown_weekly_reset_counts_as_seven_days_and_ties_are_stable() {
        let p = agent("codex", vec![wk(0.3, None)]).weekly_pace(now()).unwrap();
        assert_eq!((p.days, p.reset_known), (7.0, false));
        assert!((p.per_day - 0.1).abs() < 1e-9);
        // A reset in an hour is clamped to half a day.
        let p = agent("codex", vec![wk(0.3, Some(0.04))]).weekly_pace(now()).unwrap();
        assert_eq!(p.days, 0.5);
        let b = budget_of(vec![
            agent("codex", vec![wk(0.3, None)]),
            agent("claude", vec![wk(0.3, None)]),
        ]);
        assert_eq!(pick(&b, &["codex", "claude"], now()).unwrap().0, "codex");
        assert_eq!(pick(&b, &["claude", "codex"], now()).unwrap().0, "claude");
    }

    #[test]
    fn keeps_the_freshest_figure_per_window_and_forgets_reset_ones() {
        let mut a = AgentBudget::new("codex");
        a.add(win("weekly", 0.5));
        let mut newer = win("weekly", 0.9);
        newer.observed_at_ms = now();
        a.add(newer);
        let mut older = win("weekly", 0.1);
        older.observed_at_ms = 0;
        a.add(older);
        assert_eq!(a.windows.len(), 1);
        assert_eq!(a.room(now()).map(|r| (r * 10.0).round()), Some(1.0));
        assert_eq!(a.room(now() + 7_200_000), Some(1.0), "reset since");
        assert!(AgentBudget::new("agy").room(now()).is_none());
        assert!(
            AgentBudget::new("agy")
                .line(now(), |_| String::new())
                .starts_with("unknown")
        );
        assert_eq!(window_kind(Some(18_000.0), "x"), "5h");
        assert_eq!(window_kind(None, "Weekly Cap"), "weekly");
    }

    #[test]
    fn forecast_waits_for_data_then_projects_the_pace() {
        // 3.5 days into the week (reset in 3.5 days), 70% used: empty in 1.5 days.
        let a = agent("claude", vec![wk(0.7, Some(3.5))]);
        let f = a.weekly_forecast(now()).unwrap();
        let in_days = (f.exhausts_at_ms.unwrap() - now()) as f64 / DAY_MS;
        assert!((in_days - 1.5).abs() < 0.01, "{in_days}");
        assert!(f.early());
        assert_eq!(
            f.sentence("Claude", |t| format!("t{}", (t - now()) / 3_600_000)),
            "Claude: at this pace, empty t36, resets t84."
        );
        // On track: 30% used half way lasts to the reset.
        let f = agent("claude", vec![wk(0.3, Some(3.5))]).weekly_forecast(now()).unwrap();
        assert_eq!(f.exhausts_at_ms, None);
        assert!(!f.early());
        assert!(f.sentence("Codex", |_| "Sat".into()).contains("lasts until it resets Sat"));
        // Too early in the week, too little used, unknown reset, stale reading: nothing.
        assert!(agent("claude", vec![wk(0.9, Some(6.8))]).weekly_forecast(now()).is_none());
        assert!(agent("claude", vec![wk(0.01, Some(3.5))]).weekly_forecast(now()).is_none());
        assert!(agent("claude", vec![wk(0.5, None)]).weekly_forecast(now()).is_none());
        let mut stale = wk(0.5, Some(3.5));
        stale.observed_at_ms = now() - 3 * 3_600_000;
        assert!(agent("claude", vec![stale]).weekly_forecast(now()).is_none());
    }

    #[test]
    fn gears_default_to_normal_and_auto_follows_the_forecast() {
        assert_eq!(UsageSettings::default().gear, GearMode::Normal);
        let json = serde_json::to_value(UsageSettings::default()).unwrap();
        assert!(json.get("gear").is_none() && json.get("free").is_none());
        let fast = budget_of(vec![agent("claude", vec![wk(0.7, Some(3.5))])]);
        let slow = budget_of(vec![agent("claude", vec![wk(0.3, Some(3.5))])]);
        let with = |gear| UsageSettings { gear, ..UsageSettings::default() };
        assert_eq!(with(GearMode::Normal).gear_now(&fast), Gear::Normal);
        assert_eq!(with(GearMode::Eco).gear_now(&slow), Gear::Eco);
        assert_eq!(with(GearMode::Auto).gear_now(&fast), Gear::Eco);
        assert_eq!(with(GearMode::Auto).gear_now(&slow), Gear::Normal);
    }

    #[test]
    fn free_rule_holds_below_the_floor_until_it_ends() {
        let rule = FreeRule { claude_percent: 25, codex_percent: 0, until_ms: now() + 3_600_000 };
        let s = UsageSettings { free: Some(rule), ..UsageSettings::default() };
        let mut five = win("5h", 0.8);
        five.observed_at_ms = now();
        let claude = agent("claude", vec![five.clone()]);
        let why = s.free_reason(&claude, now()).unwrap();
        assert!(why.contains("20% of its 5h window free"), "{why}");
        assert!(s.reserve_reason_at(&claude, now()).is_some());
        // Room above the floor, no floor for Codex, a rule that has ended: not held.
        five.used_fraction = 0.5;
        assert!(s.free_reason(&agent("claude", vec![five]), now()).is_none());
        assert!(s.free_reason(&agent("codex", vec![win("5h", 0.99)]), now()).is_none());
        assert!(s.free_reason(&claude, now() + 3_600_001).is_none());
        // No fresh reading while the rule is on: held.
        let unknown = AgentBudget::new("claude");
        assert!(s.free_reason(&unknown, now()).unwrap().contains("no fresh 5h reading"));
        // A stale 5h reading at 95% used is not skipped for a fresh weekly one at 20%.
        let mut stale = win("5h", 0.95);
        stale.observed_at_ms = now() - 3 * 3_600_000;
        let mut weekly = win("weekly", 0.2);
        weekly.observed_at_ms = now();
        let mixed = agent("claude", vec![stale, weekly.clone()]);
        assert!(s.free_reason(&mixed, now()).unwrap().contains("no fresh 5h reading"));
        // A weekly-only plan uses its weekly window; the tightest fresh window wins.
        let only = agent("claude", vec![weekly]);
        assert!(s.free_reason(&only, now()).is_none());
        let mut tight = win("weekly", 0.9);
        tight.observed_at_ms = now();
        assert!(s.free_reason(&agent("claude", vec![tight]), now()).is_some());
    }
}
