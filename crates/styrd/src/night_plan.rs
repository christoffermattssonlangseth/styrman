//! A night's plan: `.styrman/nights/<name>.yaml` in the folder (docs/night-runs.md).
//! Parsed strictly (an unknown key is a mistake worth hearing about), then checked.

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::time::Duration;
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
    // Explore.
    #[serde(default)]
    pub direction: Option<String>,
    #[serde(default)]
    pub agents: Option<serde_yaml::Value>,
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

impl Plan {
    pub fn parse(text: &str) -> Result<Plan> {
        serde_yaml::from_str(text).map_err(|e| anyhow::anyhow!("the plan isn't valid: {e}"))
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

    /// Problems that stop this plan from running now, and notes that don't.
    pub fn validate(&self) -> (Vec<String>, Vec<String>) {
        let mut p = vec![];
        let mut n = vec![];
        if self.kind == NightKind::Explore {
            if self
                .direction
                .as_deref()
                .is_none_or(|d| d.trim().is_empty())
            {
                p.push("an explore plan needs a `direction`".into());
            }
            p.push("explore nights aren't built yet; only confirm nights run for now".into());
            return (p, n);
        }
        if self.direction.is_some() || self.agents.is_some() {
            n.push(
                "`direction` and `agents` are for explore plans; a confirm night ignores them"
                    .into(),
            );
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
    fn explore_plans_parse_but_dont_run_yet() {
        let p = Plan::parse(&styr_core::night::plan_template(NightKind::Explore, "wide")).unwrap();
        assert_eq!(p.kind, NightKind::Explore);
        let (problems, _) = p.validate();
        assert!(problems.iter().any(|p| p.contains("aren't built yet")));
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
