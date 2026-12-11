//! A night's plan: `.styrman/nights/<name>.yaml` in the folder (docs/night-runs.md).
//! Parsed strictly (an unknown key is a mistake worth hearing about), then checked.

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::time::Duration;
use styr_core::ids::AgentKind;
use styr_core::night::NightKind;

use super::stats::MetricDef;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    #[serde(default)]
    pub kind: NightKind,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub goal: Option<String>,
    #[serde(default)]
    pub baseline: Option<String>,
    #[serde(default)]
    pub variants: Vec<VariantSpec>,
    #[serde(default)]
    pub evaluation: Option<Evaluation>,
    #[serde(default)]
    pub metrics: Option<Metrics>,
    #[serde(default)]
    pub alpha: Option<f64>,
    #[serde(default)]
    pub budget: Option<Budget>,
    #[serde(default)]
    pub start_at: Option<String>,
    #[serde(default)]
    pub checks: Vec<Check>,
    /// Explore: a size explicitly requested for each attempt.
    #[serde(default)]
    pub size: Option<styr_core::size::SizeAsk>,
    /// Explore: opt in to routing otherwise unsized attempts.
    #[serde(default)]
    pub routing: bool,
    #[serde(default)]
    pub ladder: bool,
    #[serde(default = "default_ladder_minutes")]
    pub ladder_stuck_minutes: u32,
    // Explore.
    #[serde(default)]
    pub direction: Option<String>,
    /// `{claude: 2, codex: 1}`: how many attempts each agent makes at the direction.
    #[serde(default)]
    pub agents: Option<serde_yaml::Value>,
    /// Numbers in the folder's ideas list; each becomes an attempt of its own.
    #[serde(default)]
    pub ideas: Vec<u32>,
    /// A command styrd runs in each attempt's worktree (and the base) at the end;
    /// the numbers it prints are reported, always as exploratory.
    #[serde(default)]
    pub eval: Option<String>,
    /// Same as `budget.stop_at` (one or the other).
    #[serde(default)]
    pub stop_at: Option<String>,
    #[serde(default)]
    pub unattended: Option<Unattended>,
}

/// What a night's agents may do while nobody is there to answer.
#[derive(Debug, Clone, PartialEq, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Unattended {
    /// `inside_worktree`, command prefixes (`cargo test`, `python eval/`) or
    /// tool names (`WebSearch`).
    #[serde(default)]
    pub allow: Vec<String>,
    /// `workspace_rules`: the workspace's (or your own) Always allow rules too.
    #[serde(default)]
    pub also: Option<serde_yaml::Value>,
    /// `deny_and_log`, the only choice: a night never waits for an answer.
    #[serde(default)]
    pub otherwise: Option<String>,
}

/// The allow-list word for edits, reads and searches inside the attempt's worktree.
pub const INSIDE_WORKTREE: &str = "inside_worktree";
pub const WORKSPACE_RULES: &str = "workspace_rules";
pub const DENY_AND_LOG: &str = "deny_and_log";
/// Minutes an explore attempt gets when the plan doesn't say.
pub const DEFAULT_ATTEMPT_MINUTES: u32 = 60;
/// The most attempts one explore night makes.
pub const MAX_ATTEMPTS: usize = 12;

impl Unattended {
    /// The `also` entries, as written.
    pub fn also_list(&self) -> Vec<String> {
        match &self.also {
            None => vec![],
            Some(serde_yaml::Value::String(s)) => vec![s.clone()],
            Some(serde_yaml::Value::Sequence(v)) => v
                .iter()
                .map(|x| {
                    x.as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("{x:?}"))
                })
                .collect(),
            Some(other) => vec![format!("{other:?}")],
        }
    }

    pub fn workspace_rules(&self) -> bool {
        self.also_list().iter().any(|a| a == WORKSPACE_RULES)
    }

    /// Without an `unattended` section: edits inside the worktree, nothing else.
    pub fn default_rules() -> Unattended {
        Unattended {
            allow: vec![INSIDE_WORKTREE.into()],
            also: None,
            otherwise: Some(DENY_AND_LOG.into()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VariantSpec {
    pub name: String,
    #[serde(default, rename = "ref")]
    pub reference: Option<String>,
    #[serde(default)]
    pub brief: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Evaluation {
    pub command: String,
    pub tasks: String,
    #[serde(default)]
    pub holdout: Option<Holdout>,
    #[serde(default)]
    pub repeats: Option<u32>,
    #[serde(default)]
    pub seeds: Vec<i64>,
    #[serde(default)]
    pub protected: Vec<String>,
    #[serde(default)]
    pub timeout_per_task: Option<serde_yaml::Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Holdout {
    pub fraction: f64,
    #[serde(default)]
    pub seed: u64,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Metrics {
    pub primary: MetricSpec,
    #[serde(default)]
    pub guardrails: Vec<MetricSpec>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Better {
    Lower,
    Higher,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetricSpec {
    pub name: String,
    pub better: Better,
    #[serde(default)]
    pub margin: Option<f64>,
    /// What a failed task counts as (default: the worst value seen in the night).
    #[serde(default)]
    pub on_failure: Option<f64>,
}

impl MetricSpec {
    pub fn def(&self) -> MetricDef {
        MetricDef {
            name: self.name.clone(),
            lower_better: self.better == Better::Lower,
            margin: self.margin.unwrap_or(0.0),
            on_failure: self.on_failure,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Budget {
    #[serde(default)]
    pub stop_at: Option<String>,
    #[serde(default)]
    pub max_agent_usage: Option<serde_yaml::Value>,
    /// Explore: minutes each attempt may work.
    #[serde(default)]
    pub per_agent_minutes: Option<u32>,
    /// Explore: agent-minutes across all attempts (3 agents for an hour = 180).
    #[serde(default)]
    pub total_minutes: Option<u32>,
}

/// `60%` or `0.6` → 0.6.
pub fn fraction(v: &serde_yaml::Value) -> Result<f64> {
    let f = match v {
        serde_yaml::Value::Number(n) => n.as_f64().context("not a number")?,
        serde_yaml::Value::String(s) => {
            let s = s.trim();
            match s.strip_suffix('%') {
                Some(p) => p.trim().parse::<f64>().map(|p| p / 100.0)?,
                None => s.parse::<f64>()?,
            }
        }
        _ => bail!("expected a share like 60%"),
    };
    if !(f > 0.0 && f <= 1.0) {
        bail!("expected a share above 0% and at most 100%");
    }
    Ok(f)
}

/// Data-analysis checks (step 4 runs them; parsed and shown now).
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Check {
    pub name: String,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub seeds: Vec<i64>,
    #[serde(default)]
    pub values: Vec<serde_yaml::Value>,
    #[serde(default)]
    pub agree_within: Option<f64>,
    #[serde(default)]
    pub reproduce: bool,
}

/// Default per-task timeout.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(600);

/// `300s`, `5m`, `1h`, `90` (seconds).
pub fn duration(v: &serde_yaml::Value) -> Result<Duration> {
    if let Some(n) = v.as_u64() {
        return Ok(Duration::from_secs(n));
    }
    if let Some(f) = v.as_f64() {
        return Ok(Duration::from_secs_f64(f.max(0.0)));
    }
    let s = v.as_str().context("expected a duration like 300s")?.trim();
    let (num, unit) = s.split_at(s.find(|c: char| c.is_ascii_alphabetic()).unwrap_or(s.len()));
    let n: f64 = num
        .trim()
        .parse()
        .with_context(|| format!("bad duration {s:?}"))?;
    let secs = match unit.trim() {
        "" | "s" | "sec" | "secs" => n,
        "ms" => n / 1000.0,
        "m" | "min" | "mins" => n * 60.0,
        "h" | "hr" | "hours" => n * 3600.0,
        u => bail!("bad duration unit {u:?} in {s:?}"),
    };
    if !secs.is_finite() || secs <= 0.0 {
        bail!("duration must be positive: {s:?}");
    }
    Ok(Duration::from_secs_f64(secs))
}

/// `"07:30"` → (7, 30).
pub fn clock(s: &str) -> Result<(u32, u32)> {
    let (h, m) = s
        .trim()
        .split_once(':')
        .with_context(|| format!("expected a time like 07:30, got {s:?}"))?;
    let (h, m): (u32, u32) = (h.parse()?, m.parse()?);
    if h > 23 || m > 59 {
        bail!("no such time {s:?}");
    }
    Ok((h, m))
}

/// The first moment at local `hh:mm` strictly after `after_ms`.
pub fn next_local(hh: u32, mm: u32, after_ms: i64) -> i64 {
    let secs = (after_ms / 1000) as libc::time_t;
    // SAFETY: localtime_r/mktime only read and write the structs we pass.
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&secs, &mut tm);
        tm.tm_hour = hh as i32;
        tm.tm_min = mm as i32;
        tm.tm_sec = 0;
        tm.tm_isdst = -1;
        let mut t = libc::mktime(&mut tm) as i64 * 1000;
        if t <= after_ms {
            tm.tm_mday += 1;
            tm.tm_isdst = -1;
            t = libc::mktime(&mut tm) as i64 * 1000;
        }
        t
    }
}

/// A plan's name: letters, digits, `-`, `_`, `.` (it's a file name).
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 80
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn default_ladder_minutes() -> u32 {
    super::super::ladder::DEFAULT_STUCK_MINUTES
}

impl Plan {
    pub fn parse(text: &str) -> Result<Plan> {
        let plan: Plan =
            serde_yaml::from_str(text).map_err(|e| anyhow::anyhow!("the plan isn't valid: {e}"))?;
        anyhow::ensure!(
            plan.ladder_stuck_minutes > 0,
            "ladder_stuck_minutes must be positive"
        );
        Ok(plan)
    }

    pub fn alpha(&self) -> f64 {
        self.alpha.unwrap_or(0.05)
    }

    pub fn repeats(&self) -> u32 {
        let e = self.evaluation.as_ref();
        e.and_then(|e| e.repeats)
            .unwrap_or_else(|| e.map_or(1, |e| e.seeds.len().max(1) as u32))
            .max(1)
    }

    /// The seed for repeat `r` (1-based): the plan's seeds in turn, else the repeat number.
    pub fn seed(&self, r: u32) -> i64 {
        match self.evaluation.as_ref().map(|e| e.seeds.as_slice()) {
            Some(s) if !s.is_empty() => s[(r as usize - 1) % s.len()],
            _ => r as i64,
        }
    }

    pub fn timeout(&self) -> Duration {
        self.evaluation
            .as_ref()
            .and_then(|e| e.timeout_per_task.as_ref())
            .and_then(|v| duration(v).ok())
            .unwrap_or(DEFAULT_TIMEOUT)
    }

    pub fn holdout(&self) -> Holdout {
        self.evaluation
            .as_ref()
            .and_then(|e| e.holdout)
            .unwrap_or(Holdout {
                fraction: 1.0,
                seed: 0,
            })
    }

    /// `agents: {claude: 2, codex: 1}` as (agent, attempts), in the plan's order.
    pub fn agent_counts(&self) -> std::result::Result<Vec<(AgentKind, u32)>, String> {
        let Some(v) = &self.agents else {
            return Ok(vec![]);
        };
        let serde_yaml::Value::Mapping(m) = v else {
            return Err("`agents` should say how many of each, like {claude: 2, codex: 1}".into());
        };
        let mut out: Vec<(AgentKind, u32)> = vec![];
        for (k, count) in m {
            let name = k.as_str().unwrap_or_default();
            let agent: AgentKind = match name.parse() {
                Ok(AgentKind::Pty) | Err(_) => {
                    return Err(format!(
                        "`agents`: {name:?} isn't an agent (claude, codex or agy)"
                    ));
                }
                Ok(a) => a,
            };
            let Some(count) = count.as_u64().filter(|c| (1..=6).contains(c)) else {
                return Err(format!("`agents.{name}`: say how many, 1 to 6"));
            };
            if out.iter().any(|(a, _)| *a == agent) {
                return Err(format!("`agents`: {name} is listed twice"));
            }
            out.push((agent, count as u32));
        }
        Ok(out)
    }

    /// The stop time, wherever the plan put it.
    pub fn stop_at_clock(&self) -> Option<&str> {
        self.stop_at
            .as_deref()
            .or_else(|| self.budget.as_ref().and_then(|b| b.stop_at.as_deref()))
    }

    /// Minutes each explore attempt may work.
    pub fn attempt_minutes(&self) -> u32 {
        self.budget
            .as_ref()
            .and_then(|b| b.per_agent_minutes)
            .unwrap_or(DEFAULT_ATTEMPT_MINUTES)
    }

    /// Agent-minutes for the whole night, if capped.
    pub fn total_minutes(&self) -> Option<u32> {
        self.budget.as_ref().and_then(|b| b.total_minutes)
    }

    /// How much of an agent's usage window it may have used before the night
    /// leaves it out (or stops it): `max_agent_usage`, else 90%.
    pub fn usage_share(&self) -> f64 {
        self.budget
            .as_ref()
            .and_then(|b| b.max_agent_usage.as_ref())
            .and_then(|v| fraction(v).ok())
            .unwrap_or(0.9)
    }

    /// What its agents may do unattended.
    pub fn unattended_rules(&self) -> Unattended {
        self.unattended
            .clone()
            .unwrap_or_else(Unattended::default_rules)
    }

    fn validate_explore(&self, p: &mut Vec<String>, n: &mut Vec<String>) {
        let direction = self
            .direction
            .as_deref()
            .is_some_and(|d| !d.trim().is_empty());
        let agents = match self.agent_counts() {
            Ok(a) => a,
            Err(e) => {
                p.push(e);
                vec![]
            }
        };
        if !direction && self.ideas.is_empty() {
            p.push(
                "an explore plan needs a `direction` (or `ideas: [n, …]` from the folder's ideas)"
                    .into(),
            );
        }
        if direction && self.agents.is_none() {
            p.push("say which `agents` try the direction, like {claude: 2, codex: 1}".into());
        }
        if !direction && self.agents.is_some() {
            p.push("`agents` work on the `direction`; give one".into());
        }
        let mut seen = std::collections::BTreeSet::new();
        for i in &self.ideas {
            if *i == 0 {
                p.push("`ideas` are numbered from 1, as `styr ideas` lists them".into());
            } else if !seen.insert(*i) {
                p.push(format!("idea {i} is listed twice"));
            }
        }
        let attempts = self.ideas.len() + agents.iter().map(|(_, c)| *c as usize).sum::<usize>();
        if attempts > MAX_ATTEMPTS {
            p.push(format!(
                "{attempts} attempts is too many for one night (at most {MAX_ATTEMPTS})"
            ));
        }
        for (key, value) in [
            ("variants", !self.variants.is_empty()),
            ("evaluation", self.evaluation.is_some()),
            ("metrics", self.metrics.is_some()),
            ("checks", !self.checks.is_empty()),
            ("alpha", self.alpha.is_some()),
        ] {
            if value {
                p.push(format!(
                    "`{key}` is for confirm plans; an explore night has no verdict (use `eval` for exploratory numbers)"
                ));
            }
        }
        if let Some(b) = &self.budget {
            if b.per_agent_minutes.is_some_and(|m| m == 0 || m > 720) {
                p.push("`budget.per_agent_minutes` should be 1 to 720".into());
            }
            if b.total_minutes == Some(0) {
                p.push("`budget.total_minutes` must be at least 1".into());
            }
            if let Some(v) = &b.max_agent_usage
                && let Err(e) = fraction(v)
            {
                p.push(format!("`budget.max_agent_usage`: {e}"));
            }
        }
        if self
            .budget
            .as_ref()
            .is_none_or(|b| b.per_agent_minutes.is_none())
        {
            n.push(format!(
                "no `budget.per_agent_minutes`: each attempt gets {DEFAULT_ATTEMPT_MINUTES} minutes"
            ));
        }
        if self.stop_at.is_some() && self.budget.as_ref().is_some_and(|b| b.stop_at.is_some()) {
            p.push("give `stop_at` once (top level or under `budget`)".into());
        }
        for (key, t) in [
            ("stop_at", self.stop_at.as_ref()),
            (
                "budget.stop_at",
                self.budget.as_ref().and_then(|b| b.stop_at.as_ref()),
            ),
            ("start_at", self.start_at.as_ref()),
        ] {
            if let Some(t) = t
                && let Err(e) = clock(t)
            {
                p.push(format!("`{key}`: {e}"));
            }
        }
        match &self.eval {
            Some(e) if e.trim().is_empty() => p.push("`eval` is empty".into()),
            Some(_) => n.push(
                "`eval` runs in each attempt's worktree and on the base; its numbers are exploratory, never a verdict"
                    .into(),
            ),
            None => {}
        }
        match &self.unattended {
            None => n.push(
                "no `unattended`: agents may edit inside their worktree; everything else is refused and logged"
                    .into(),
            ),
            Some(u) => {
                for a in &u.allow {
                    let a = a.trim();
                    if a.is_empty() {
                        p.push("`unattended.allow` has an empty entry".into());
                    } else if a != INSIDE_WORKTREE && crate::daemon::learn::risky_command(a)
                    {
                        p.push(format!(
                            "`unattended.allow`: {a:?} can't be allowed unattended (it can push, delete or run anything)"
                        ));
                    } else if a != INSIDE_WORKTREE
                        && let Some(why) = super::guard::allow_entry_problem(a)
                    {
                        p.push(format!("`unattended.allow`: {why}"));
                    }
                }
                for a in u.also_list() {
                    if a != WORKSPACE_RULES {
                        p.push(format!(
                            "`unattended.also`: {a:?}; the only choice is {WORKSPACE_RULES}"
                        ));
                    }
                }
                if let Some(o) = &u.otherwise
                    && o != DENY_AND_LOG
                {
                    p.push(format!(
                        "`unattended.otherwise`: {o:?}; a night never waits for an answer, so it's {DENY_AND_LOG}"
                    ));
                }
            }
        }
    }

    /// Problems that stop this plan from running now, and notes that don't.
    pub fn validate(&self) -> (Vec<String>, Vec<String>) {
        let mut p = vec![];
        let mut n = vec![];
        if self.kind == NightKind::Explore {
            self.validate_explore(&mut p, &mut n);
            return (p, n);
        }
        if self.direction.is_some() || self.agents.is_some() {
            n.push(
                "`direction` and `agents` are for explore plans; a confirm night ignores them"
                    .into(),
            );
        }
        if !self.ideas.is_empty() || self.eval.is_some() || self.unattended.is_some() {
            n.push(
                "`ideas`, `eval` and `unattended` are for explore plans; a confirm night ignores them"
                    .into(),
            );
        }
        if self.ladder {
            n.push("`ladder` is for explore plans; a confirm night runs fixed evaluation commands, not agents".into());
        }
        if self.routing || self.size.is_some() {
            n.push(
                "`routing` and `size` are for explore plans; a confirm night ignores them".into(),
            );
        }
        if self.stop_at.is_some() {
            p.push("put `stop_at` under `budget` in a confirm plan".into());
        }
        if self.baseline.as_deref().is_none_or(|b| b.trim().is_empty()) {
            p.push("`baseline` is missing (a branch or commit)".into());
        }
        if self.variants.is_empty() {
            p.push("there are no `variants`".into());
        }
        let mut names = std::collections::BTreeSet::new();
        for v in &self.variants {
            if !valid_name(&v.name) {
                p.push(format!(
                    "variant name {:?}: use letters, digits, - and _",
                    v.name
                ));
            }
            if v.name == "baseline" {
                p.push("a variant can't be called `baseline`".into());
            }
            if !names.insert(v.name.clone()) {
                p.push(format!("two variants are called {}", v.name));
            }
            match (&v.reference, &v.brief) {
                (Some(_), Some(_)) => p.push(format!("variant {}: give `ref` or `brief`, not both", v.name)),
                (None, None) => p.push(format!("variant {}: needs a `ref` (branch or commit)", v.name)),
                (None, Some(_)) => p.push(format!(
                    "variant {}: variants built from a brief aren't supported yet; give a `ref` (branch or commit)",
                    v.name
                )),
                (Some(_), None) => {}
            }
        }
        match &self.evaluation {
            None => p.push("`evaluation` is missing".into()),
            Some(e) => {
                if e.command.trim().is_empty() {
                    p.push("`evaluation.command` is empty".into());
                } else if !e.command.contains("{out}") {
                    p.push("`evaluation.command` must write its results to {out}".into());
                }
                if e.tasks.trim().is_empty() {
                    p.push("`evaluation.tasks` is empty".into());
                }
                if let Some(h) = e.holdout
                    && !(h.fraction > 0.0 && h.fraction <= 1.0)
                {
                    p.push("`evaluation.holdout.fraction` must be above 0 and at most 1".into());
                }
                if e.holdout.is_none() {
                    n.push("no holdout: every task is judged".into());
                }
                if e.repeats == Some(0) {
                    p.push("`evaluation.repeats` must be at least 1".into());
                }
                if let Some(t) = &e.timeout_per_task
                    && let Err(err) = duration(t)
                {
                    p.push(format!("`evaluation.timeout_per_task`: {err}"));
                }
                if e.protected.is_empty() {
                    n.push(
                        "nothing is `protected`: a variant could change the evaluation itself"
                            .into(),
                    );
                }
                for path in &e.protected {
                    if path.starts_with('/') || path.split('/').any(|c| c == "..") {
                        p.push(format!("protected path {path:?} must be inside the repo"));
                    }
                }
            }
        }
        match &self.metrics {
            None if self.checks.is_empty() => p.push("`metrics.primary` is missing".into()),
            None => p.push("checks without metrics aren't run yet; add `metrics`".into()),
            Some(m) => {
                let mut seen = std::collections::BTreeSet::new();
                for s in std::iter::once(&m.primary).chain(&m.guardrails) {
                    if s.name.trim().is_empty() {
                        p.push("a metric has no name".into());
                    }
                    if !seen.insert(&s.name) {
                        p.push(format!("metric {} is listed twice", s.name));
                    }
                    if s.margin.is_some_and(|m| m < 0.0 || !m.is_finite()) {
                        p.push(format!("metric {}: the margin can't be negative", s.name));
                    }
                }
                if m.primary.margin.is_some() {
                    n.push("the primary metric's margin is not used".into());
                }
            }
        }
        if !self.checks.is_empty() {
            n.push(format!(
                "{} check(s) parsed; checks run in a later step, not tonight",
                self.checks.len()
            ));
        }
        if let Some(a) = self.alpha
            && !(a > 0.0 && a < 1.0)
        {
            p.push("`alpha` must be between 0 and 1".into());
        }
        for (key, t) in [
            ("start_at", self.start_at.as_ref()),
            (
                "budget.stop_at",
                self.budget.as_ref().and_then(|b| b.stop_at.as_ref()),
            ),
        ] {
            if let Some(t) = t
                && let Err(e) = clock(t)
            {
                p.push(format!("`{key}`: {e}"));
            }
        }
        if self
            .budget
            .as_ref()
            .is_some_and(|b| b.max_agent_usage.is_some())
        {
            n.push("`max_agent_usage` only matters when agents build variants; given variants use none".into());
        }
        (p, n)
    }
}

/// The task ids in a tasks file (JSON Lines): each line's `id`, `task` or `name`,
/// or the line itself if it's a plain string.
pub fn task_ids(text: &str) -> Result<Vec<(String, String)>> {
    let mut out = vec![];
    let mut seen = std::collections::BTreeSet::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let v: serde_json::Value = serde_json::from_str(line)
            .with_context(|| format!("tasks line {}: not JSON", i + 1))?;
        let id = match &v {
            serde_json::Value::String(s) => s.clone(),
            serde_json::Value::Object(o) => ["id", "task", "name"]
                .iter()
                .find_map(|k| match o.get(*k) {
                    Some(serde_json::Value::String(s)) => Some(s.clone()),
                    Some(serde_json::Value::Number(n)) => Some(n.to_string()),
                    _ => None,
                })
                .with_context(|| format!("tasks line {}: no `id`", i + 1))?,
            _ => bail!("tasks line {}: expected an object with an `id`", i + 1),
        };
        if !seen.insert(id.clone()) {
            bail!("task {id} is listed twice");
        }
        out.push((id, line.to_owned()));
    }
    if out.is_empty() {
        bail!("the tasks file has no tasks");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOC_PLAN: &str = r#"
kind: confirm            # or explore
title: Faster agent, not worse
goal: Make the agent faster without it getting worse, on real tasks.
baseline: main
variants:
  - name: A
    ref: exp/cache-prompts
  - name: B
    ref: exp/smaller-model-for-tools
evaluation:
  command: python eval/run.py --tasks {tasks} --out {out}
  tasks: eval/tasks.jsonl
  holdout: { fraction: 0.3, seed: 7 }
  repeats: 3
  seeds: [1, 2, 3]
  protected: [eval/]
  timeout_per_task: 300s
metrics:
  primary: { name: seconds, better: lower }
  guardrails:
    - { name: score, better: higher, margin: 0.01 }
alpha: 0.05
budget:
  stop_at: "07:30"
  max_agent_usage: 60%
start_at: "18:00"
checks:
  - { name: seeds, command: "python analyse.py --seed {seed}", seeds: [1,2,3,4,5], agree_within: 0.02 }
  - { name: perturb, command: "python analyse.py --threshold {x}", values: [0.45, 0.5, 0.55] }
  - { name: fresh, reproduce: true }
"#;

    #[test]
    fn the_doc_plan_parses_and_is_runnable() {
        let p = Plan::parse(DOC_PLAN).unwrap();
        assert_eq!(p.kind, NightKind::Confirm);
        assert_eq!(
            p.variants[1].reference.as_deref(),
            Some("exp/smaller-model-for-tools")
        );
        assert_eq!(p.repeats(), 3);
        assert_eq!(p.seed(1), 1);
        assert_eq!(p.seed(3), 3);
        assert_eq!(p.timeout(), Duration::from_secs(300));
        assert_eq!(p.holdout().seed, 7);
        let m = p.metrics.as_ref().unwrap();
        assert!(m.primary.def().lower_better);
        assert_eq!(m.guardrails[0].def().margin, 0.01);
        assert_eq!(p.checks.len(), 3);
        assert!(p.checks[2].reproduce);
        let (problems, notes) = p.validate();
        assert!(problems.is_empty(), "{problems:?}");
        assert!(notes.iter().any(|n| n.contains("check")), "{notes:?}");
    }

    #[test]
    fn mistakes_are_named() {
        assert!(
            Plan::parse("kind: confirm\nbaselin: main\n")
                .unwrap_err()
                .to_string()
                .contains("baselin")
        );
        let p = Plan::parse(
            r#"
baseline: ""
variants:
  - { name: baseline, ref: x }
  - { name: C, brief: Batch the file reads. }
  - { name: D }
  - { name: D, ref: y }
evaluation: { command: "run --tasks {tasks}", tasks: t.jsonl, holdout: { fraction: 0 }, timeout_per_task: 5 parsecs, protected: [../x] }
alpha: 2
budget: { stop_at: "25:00" }
"#,
        )
        .unwrap();
        let (problems, _) = p.validate();
        let all = problems.join("\n");
        for want in [
            "`baseline` is missing",
            "can't be called `baseline`",
            "variant C: variants built from a brief aren't supported yet",
            "variant D: needs a `ref`",
            "two variants are called D",
            "must write its results to {out}",
            "holdout.fraction",
            "timeout_per_task",
            "inside the repo",
            "`metrics.primary` is missing",
            "`alpha`",
            "budget.stop_at",
        ] {
            assert!(all.contains(want), "missing {want:?} in:\n{all}");
        }
    }

    #[test]
    fn the_explore_template_parses_and_is_runnable() {
        let p = Plan::parse(&styr_core::night::plan_template(NightKind::Explore, "wide")).unwrap();
        assert_eq!(p.kind, NightKind::Explore);
        let (problems, notes) = p.validate();
        assert!(problems.is_empty(), "{problems:?}");
        assert!(notes.is_empty(), "{notes:?}");
        assert_eq!(
            p.agent_counts().unwrap(),
            [(AgentKind::Claude, 2), (AgentKind::Codex, 1)]
        );
        assert_eq!(p.attempt_minutes(), 60);
        assert_eq!(p.total_minutes(), Some(240));
        assert_eq!(p.stop_at_clock(), Some("07:30"));
        assert!((p.usage_share() - 0.8).abs() < 1e-9);
        let u = p.unattended_rules();
        assert!(u.workspace_rules());
        assert_eq!(u.allow, ["inside_worktree", "cargo test", "cargo build"]);
    }

    #[test]
    fn an_explore_plan_from_ideas_needs_no_direction() {
        let p = Plan::parse(
            "kind: explore\nideas: [3, 7]\neval: python eval/quick.py\nstop_at: \"06:00\"\n",
        )
        .unwrap();
        let (problems, notes) = p.validate();
        assert!(problems.is_empty(), "{problems:?}");
        assert!(notes.iter().any(|n| n.contains("exploratory")), "{notes:?}");
        assert!(
            notes.iter().any(|n| n.contains("no `unattended`")),
            "{notes:?}"
        );
        assert_eq!(p.ideas, [3, 7]);
        assert_eq!(p.stop_at_clock(), Some("06:00"));
        assert_eq!(p.unattended_rules().allow, [INSIDE_WORKTREE]);
        assert!(!p.unattended_rules().workspace_rules());
    }

    #[test]
    fn explore_mistakes_are_named() {
        assert!(
            Plan::parse("kind: explore\nunattended: { allow: [x], otherwse: deny_and_log }\n")
                .unwrap_err()
                .to_string()
                .contains("otherwse")
        );
        assert!(
            Plan::parse("kind: explore\nbudget: { per_agent_minute: 5 }\n")
                .unwrap_err()
                .to_string()
                .contains("per_agent_minute")
        );
        let p = Plan::parse(
            r#"
kind: explore
agents: { claude: 2, gpt: 1 }
ideas: [0, 2, 2]
variants: [{ name: A, ref: x }]
metrics: { primary: { name: s, better: lower } }
eval: " "
stop_at: "07:00"
budget: { stop_at: "08:00", per_agent_minutes: 0, total_minutes: 0, max_agent_usage: 150% }
unattended:
  allow: [inside_worktree, "git push", "rm -rf", "", git, "python -c x", "cargo test --target-dir /x"]
  also: [workspace_rules, everything]
  otherwise: wait
"#,
        )
        .unwrap();
        let all = p.validate().0.join("\n");
        for want in [
            "\"gpt\" isn't an agent",
            "work on the `direction`",
            "numbered from 1",
            "idea 2 is listed twice",
            "`variants` is for confirm plans",
            "`metrics` is for confirm plans",
            "`eval` is empty",
            "give `stop_at` once",
            "per_agent_minutes",
            "total_minutes",
            "max_agent_usage",
            "\"git push\" can't be allowed unattended",
            "\"rm -rf\" can't be allowed",
            "empty entry",
            "\"git\" alone allows every `git` command",
            "\"python -c x\" runs code given inline",
            "outside the attempt's worktree",
            "\"everything\"; the only choice",
            "never waits for an answer",
        ] {
            assert!(all.contains(want), "missing {want:?} in:\n{all}");
        }
        let p = Plan::parse("kind: explore\ndirection: go\n").unwrap();
        assert!(p.validate().0.iter().any(|e| e.contains("which `agents`")));
        let p = Plan::parse("kind: explore\ndirection: go\nagents: { codex: 9 }\n").unwrap();
        assert!(p.validate().0.iter().any(|e| e.contains("1 to 6")));
        let p =
            Plan::parse("kind: explore\ndirection: go\nagents: { claude: 6, codex: 6, agy: 1 }\n")
                .unwrap();
        assert!(p.validate().0.iter().any(|e| e.contains("too many")));
        let p = Plan::parse("kind: explore\ndirection: go\nagents: [claude]\n").unwrap();
        assert!(
            p.validate()
                .0
                .iter()
                .any(|e| e.contains("how many of each"))
        );
    }

    #[test]
    fn confirm_plans_say_explore_keys_are_ignored() {
        let mut text = DOC_PLAN.replace("kind: confirm            # or explore", "kind: confirm");
        text.push_str("ideas: [1]\nstop_at: \"07:00\"\nrouting: true\nsize: small\n");
        let plan = Plan::parse(&text).unwrap();
        assert!(plan.routing);
        assert_eq!(plan.size, Some(styr_core::size::SizeAsk::Small));
        let (problems, notes) = plan.validate();
        assert!(notes.iter().any(|n| n.contains("`routing` and `size`")));
        assert!(
            notes.iter().any(|n| n.contains("`ideas`, `eval`")),
            "{notes:?}"
        );
        assert!(
            problems.iter().any(|p| p.contains("under `budget`")),
            "{problems:?}"
        );
        assert_eq!(
            fraction(&serde_yaml::from_str("60%").unwrap()).unwrap(),
            0.6
        );
        assert_eq!(
            fraction(&serde_yaml::from_str("0.5").unwrap()).unwrap(),
            0.5
        );
        assert!(fraction(&serde_yaml::from_str("0").unwrap()).is_err());
    }

    #[test]
    fn the_confirm_template_parses() {
        let p = Plan::parse(&styr_core::night::plan_template(
            NightKind::Confirm,
            "faster",
        ))
        .unwrap();
        assert_eq!(p.baseline.as_deref(), Some("main"));
        assert!(p.validate().0.is_empty(), "{:?}", p.validate().0);
    }

    #[test]
    fn durations_clock_and_tasks() {
        let d = |s: &str| duration(&serde_yaml::from_str(s).unwrap());
        assert_eq!(d("300s").unwrap(), Duration::from_secs(300));
        assert_eq!(d("5m").unwrap(), Duration::from_secs(300));
        assert_eq!(d("90").unwrap(), Duration::from_secs(90));
        assert_eq!(d("1.5h").unwrap(), Duration::from_secs(5400));
        assert!(d("0s").is_err());
        assert_eq!(clock("07:30").unwrap(), (7, 30));
        assert!(clock("7").is_err());
        let ids = task_ids("{\"id\":\"a\"}\n\n\"b\"\n{\"task\":3}\n").unwrap();
        assert_eq!(
            ids.iter().map(|(i, _)| i.as_str()).collect::<Vec<_>>(),
            ["a", "b", "3"]
        );
        assert!(task_ids("{\"id\":\"a\"}\n{\"id\":\"a\"}").is_err());
        assert!(task_ids("").is_err());
        assert!(valid_name("faster-agent_2"));
        assert!(!valid_name("../x"));
    }

    #[test]
    fn next_local_is_after_and_within_a_day() {
        let now = styr_core::event::now_ms();
        let t = next_local(7, 30, now);
        assert!(t > now && t <= now + 25 * 3600 * 1000);
        assert_eq!(next_local(7, 30, t - 1), t);
        assert!(next_local(7, 30, t) > t);
    }
}
