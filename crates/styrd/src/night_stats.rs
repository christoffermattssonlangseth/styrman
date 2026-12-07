//! The numbers behind a confirm night's verdict: the holdout split, flaky tasks,
//! paired bootstrap confidence intervals, Holm's correction across variants, and
//! the verdict per variant. Pure functions, no I/O.

use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use styr_core::night::{GuardrailStat, PrimaryStat, Verdict};

/// Bootstrap resamples per interval.
pub const RESAMPLES: usize = 10_000;
/// The bootstrap's fixed seed: the same runs always give the same report.
pub const BOOT_SEED: u64 = 0x5EED_2025_0001;

/// SplitMix64: small, fast and the same on every machine and Rust version.
pub struct SplitMix64(u64);

impl SplitMix64 {
    pub fn new(seed: u64) -> Self {
        SplitMix64(seed)
    }
    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    /// Uniform in `0..n` (n > 0), without modulo bias worth caring about for n ≪ 2^64.
    pub fn below(&mut self, n: usize) -> usize {
        ((self.next_u64() as u128 * n as u128) >> 64) as usize
    }
}

/// The holdout tasks: each task's place is fixed by a hash of the seed and its id,
/// so the split doesn't depend on the file's order and adding a task doesn't move
/// the others. `round(fraction × n)` tasks, at least one.
pub fn holdout(tasks: &[String], fraction: f64, seed: u64) -> Vec<String> {
    let mut keyed: Vec<(u64, &String)> = tasks
        .iter()
        .map(|t| {
            let h = Sha256::digest(format!("{seed}:{t}").as_bytes());
            let mut b = [0u8; 8];
            b.copy_from_slice(&h[..8]);
            (u64::from_be_bytes(b), t)
        })
        .collect();
    keyed.sort();
    let n = ((fraction.clamp(0.0, 1.0) * tasks.len() as f64).round() as usize)
        .max(1)
        .min(tasks.len());
    let chosen: BTreeSet<&String> = keyed.iter().take(n).map(|(_, t)| *t).collect();
    // Keep the file's order.
    tasks
        .iter()
        .filter(|t| chosen.contains(t))
        .cloned()
        .collect()
}

#[derive(Debug, Clone, PartialEq)]
pub struct Boot {
    pub mean: f64,
    pub low: f64,
    pub high: f64,
    /// Two-sided bootstrap p-value for "the mean is 0".
    pub p: f64,
}

/// Mean of `diffs` with a percentile bootstrap CI at level `1 - alpha`.
pub fn bootstrap(diffs: &[f64], resamples: usize, seed: u64, alpha: f64) -> Option<Boot> {
    let n = diffs.len();
    if n == 0 {
        return None;
    }
    let mean = diffs.iter().sum::<f64>() / n as f64;
    let mut rng = SplitMix64::new(seed);
    let mut means = Vec::with_capacity(resamples);
    for _ in 0..resamples {
        let mut s = 0.0;
        for _ in 0..n {
            s += diffs[rng.below(n)];
        }
        means.push(s / n as f64);
    }
    means.sort_by(f64::total_cmp);
    let q = |p: f64| -> f64 {
        let i = ((p * (resamples - 1) as f64).round() as usize).min(resamples - 1);
        means[i]
    };
    let low = q(alpha / 2.0);
    let high = q(1.0 - alpha / 2.0);
    let le = means.iter().filter(|m| **m <= 0.0).count();
    let ge = means.iter().filter(|m| **m >= 0.0).count();
    let p = (2.0 * (le.min(ge) as f64 + 1.0) / (resamples as f64 + 1.0)).min(1.0);
    Some(Boot { mean, low, high, p })
}

/// Holm's step-down correction: which hypotheses are rejected at family-wise `alpha`.
pub fn holm(p: &[f64], alpha: f64) -> Vec<bool> {
    let m = p.len();
    let mut order: Vec<usize> = (0..m).collect();
    order.sort_by(|a, b| p[*a].total_cmp(&p[*b]));
    let mut rejected = vec![false; m];
    for (k, &i) in order.iter().enumerate() {
        if p[i] <= alpha / (m - k) as f64 {
            rejected[i] = true;
        } else {
            break;
        }
    }
    rejected
}

/// One run of one task: a line of the evaluation's output, or the failure in its place.
#[derive(Debug, Clone, PartialEq)]
pub struct Run {
    pub task: String,
    pub repeat: u32,
    pub ok: bool,
    pub metrics: BTreeMap<String, f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MetricDef {
    pub name: String,
    pub lower_better: bool,
    /// Guardrails only.
    pub margin: f64,
    /// The value a failed task counts as; the worst value seen in the run if unset.
    pub on_failure: Option<f64>,
}

/// Tasks whose outcome (ok or not) differs across repeats of the same commit.
pub fn flaky<'a>(runs: impl IntoIterator<Item = &'a [Run]>) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for variant in runs {
        let mut seen: BTreeMap<&str, bool> = BTreeMap::new();
        for r in variant {
            match seen.get(r.task.as_str()) {
                Some(&ok) if ok != r.ok => {
                    out.insert(r.task.clone());
                }
                Some(_) => {}
                None => {
                    seen.insert(&r.task, r.ok);
                }
            }
        }
    }
    out
}

/// The worst value of `metric` among successful runs, everywhere in the night.
pub fn worst<'a>(runs: impl IntoIterator<Item = &'a Run>, m: &MetricDef) -> Option<f64> {
    let vals = runs
        .into_iter()
        .filter(|r| r.ok)
        .filter_map(|r| r.metrics.get(&m.name).copied())
        .filter(|v| v.is_finite());
    if m.lower_better {
        vals.reduce(f64::max)
    } else {
        vals.reduce(f64::min)
    }
}

/// Per task: the mean over successful repeats, or the failure value if none succeeded.
fn per_task(runs: &[Run], m: &MetricDef, fail: f64) -> BTreeMap<String, f64> {
    let mut acc: BTreeMap<String, (f64, u32, bool)> = BTreeMap::new();
    for r in runs {
        let e = acc.entry(r.task.clone()).or_insert((0.0, 0, false));
        if let (true, Some(v)) = (r.ok, r.metrics.get(&m.name)) {
            e.0 += v;
            e.1 += 1;
        }
        e.2 = true;
    }
    acc.into_iter()
        .map(|(t, (s, n, _))| (t, if n > 0 { s / n as f64 } else { fail }))
        .collect()
}

/// Paired differences (variant − baseline) of `m` on `tasks`, skipping tasks either
/// side hasn't run yet. Also the baseline's mean on those tasks.
pub fn paired(
    base: &[Run],
    var: &[Run],
    tasks: &[String],
    m: &MetricDef,
    worst: f64,
) -> (Vec<f64>, f64) {
    let fail = m.on_failure.unwrap_or(worst);
    let b = per_task(base, m, fail);
    let v = per_task(var, m, fail);
    let mut diffs = vec![];
    let mut base_sum = 0.0;
    for t in tasks {
        if let (Some(bv), Some(vv)) = (b.get(t), v.get(t)) {
            diffs.push(vv - bv);
            base_sum += bv;
        }
    }
    let base_mean = if diffs.is_empty() {
        0.0
    } else {
        base_sum / diffs.len() as f64
    };
    (diffs, base_mean)
}

/// What the analysis needs to know about one variant.
pub struct VariantInput<'a> {
    pub name: String,
    pub runs: &'a [Run],
    /// Every holdout task and repeat ran (for it and the baseline).
    pub complete: bool,
    pub disqualified: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VariantOutcome {
    pub name: String,
    pub verdict: Verdict,
    pub primary: Option<PrimaryStat>,
    pub guardrails: Vec<GuardrailStat>,
    pub paired_tasks: usize,
    pub p: Option<f64>,
    /// Rejected by Holm (the primary metric differs, family-wise).
    pub significant: bool,
    pub failures: usize,
}

pub struct Analysis {
    pub variants: Vec<VariantOutcome>,
    pub flaky: BTreeSet<String>,
    pub baseline_failures: usize,
}

/// Fewer paired tasks than this and a variant can't be judged.
pub const MIN_PAIRED: usize = 2;

/// Judge each variant against the baseline on the holdout `tasks`, paired by task.
///
/// - flaky tasks (in any variant, baseline included) are left out and counted;
/// - primary: mean Δ with a bootstrap CI and p-value; Holm across the judged variants;
/// - guardrail ok = the CI's bad-side bound within the margin;
/// - verdict: *disqualified* (froze wrong), *incomplete* (didn't finish or too few
///   tasks), *worse* (primary significantly worse, or a guardrail's whole CI past
///   the margin on the bad side), *better* (primary significantly better and every
///   guardrail ok), else *not better*.
pub fn analyse(
    base: &[Run],
    variants: &[VariantInput<'_>],
    tasks: &[String],
    primary: &MetricDef,
    guardrails: &[MetricDef],
    alpha: f64,
) -> Analysis {
    let flaky = flaky(std::iter::once(base).chain(variants.iter().map(|v| v.runs)));
    let judged: Vec<String> = tasks
        .iter()
        .filter(|t| !flaky.contains(*t))
        .cloned()
        .collect();
    let all = || {
        base.iter()
            .chain(variants.iter().flat_map(|v| v.runs.iter()))
    };
    let failures = |runs: &[Run]| -> usize {
        let failed: BTreeSet<&str> = runs
            .iter()
            .filter(|r| !r.ok && tasks.contains(&r.task))
            .map(|r| r.task.as_str())
            .collect();
        failed.len()
    };

    let mut out: Vec<VariantOutcome> = vec![];
    for v in variants {
        let mut o = VariantOutcome {
            name: v.name.clone(),
            verdict: Verdict::Incomplete,
            primary: None,
            guardrails: vec![],
            paired_tasks: 0,
            p: None,
            significant: false,
            failures: failures(v.runs),
        };
        if v.disqualified.is_some() {
            o.verdict = Verdict::Disqualified;
            out.push(o);
            continue;
        }
        if let Some(w) = worst(all(), primary).or(primary.on_failure) {
            let (diffs, base_mean) = paired(base, v.runs, &judged, primary, w);
            o.paired_tasks = diffs.len();
            if let Some(b) = bootstrap(&diffs, RESAMPLES, BOOT_SEED, alpha) {
                o.p = Some(b.p);
                o.primary = Some(PrimaryStat {
                    metric: primary.name.clone(),
                    delta: b.mean,
                    ci_low: b.low,
                    ci_high: b.high,
                    relative: (base_mean.abs() > f64::EPSILON).then(|| b.mean / base_mean),
                });
            }
        }
        for g in guardrails {
            let Some(w) = worst(all(), g).or(g.on_failure) else {
                continue;
            };
            let (diffs, _) = paired(base, v.runs, &judged, g, w);
            if let Some(b) = bootstrap(&diffs, RESAMPLES, BOOT_SEED, alpha) {
                let ok = if g.lower_better {
                    b.high <= g.margin
                } else {
                    b.low >= -g.margin
                };
                o.guardrails.push(GuardrailStat {
                    metric: g.name.clone(),
                    delta: b.mean,
                    ci_low: b.low,
                    ci_high: b.high,
                    margin: g.margin,
                    ok,
                });
            }
        }
        out.push(o);
    }

    // Holm over the variants that can be judged.
    let family: Vec<usize> = (0..out.len())
        .filter(|&i| {
            variants[i].complete
                && out[i].verdict != Verdict::Disqualified
                && out[i].paired_tasks >= MIN_PAIRED
                && out[i].p.is_some()
        })
        .collect();
    let ps: Vec<f64> = family.iter().map(|&i| out[i].p.unwrap_or(1.0)).collect();
    let rejected = holm(&ps, alpha);
    for (k, &i) in family.iter().enumerate() {
        let o = &mut out[i];
        o.significant = rejected[k];
        let improved = o.primary.as_ref().is_some_and(|p| {
            if primary.lower_better {
                p.delta < 0.0
            } else {
                p.delta > 0.0
            }
        });
        let guard_ok = o.guardrails.iter().all(|g| g.ok);
        let guard_worse = o.guardrails.iter().any(|g| {
            let lower = guardrails
                .iter()
                .find(|d| d.name == g.metric)
                .is_some_and(|d| d.lower_better);
            if lower {
                g.ci_low > g.margin
            } else {
                g.ci_high < -g.margin
            }
        });
        o.verdict = if o.significant && !improved || guard_worse {
            Verdict::Worse
        } else if o.significant && improved && guard_ok {
            Verdict::Better
        } else {
            Verdict::NotBetter
        };
    }
    Analysis {
        variants: out,
        flaky,
        baseline_failures: failures(base),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(task: &str, repeat: u32, ok: bool, m: &[(&str, f64)]) -> Run {
        Run {
            task: task.into(),
            repeat,
            ok,
            metrics: m.iter().map(|(k, v)| (k.to_string(), *v)).collect(),
        }
    }

    fn seconds() -> MetricDef {
        MetricDef {
            name: "seconds".into(),
            lower_better: true,
            margin: 0.0,
            on_failure: None,
        }
    }
    fn score() -> MetricDef {
        MetricDef {
            name: "score".into(),
            lower_better: false,
            margin: 0.01,
            on_failure: None,
        }
    }

    #[test]
    fn holdout_is_fixed_by_seed_and_ignores_order() {
        let tasks: Vec<String> = (0..100).map(|i| format!("t{i}")).collect();
        let a = holdout(&tasks, 0.3, 7);
        assert_eq!(a.len(), 30);
        assert_eq!(a, holdout(&tasks, 0.3, 7));
        let mut rev = tasks.clone();
        rev.reverse();
        let mut b = holdout(&rev, 0.3, 7);
        b.reverse();
        assert_eq!(a, b, "same tasks whatever the order");
        assert_ne!(a, holdout(&tasks, 0.3, 8), "another seed, another split");
        // Adding a task keeps the earlier picks (it can only push the last one out).
        let mut more = tasks.clone();
        more.push("t100".into());
        let c = holdout(&more, 0.3, 7);
        let kept = a.iter().filter(|t| c.contains(t)).count();
        assert!(kept >= 29, "{kept}");
        assert_eq!(holdout(&tasks[..2], 0.01, 7).len(), 1, "at least one");
        assert_eq!(holdout(&tasks[..5], 1.0, 7).len(), 5);
    }

    #[test]
    fn bootstrap_is_reproducible_and_brackets_the_mean() {
        let diffs: Vec<f64> = (0..50).map(|i| -1.0 + (i % 5) as f64 * 0.1).collect();
        let a = bootstrap(&diffs, RESAMPLES, BOOT_SEED, 0.05).unwrap();
        let b = bootstrap(&diffs, RESAMPLES, BOOT_SEED, 0.05).unwrap();
        assert_eq!(a, b);
        assert!(a.low < a.mean && a.mean < a.high);
        assert!(a.high < 0.0);
        assert!(a.p < 0.001);
        let zero = bootstrap(&[0.0; 10], RESAMPLES, BOOT_SEED, 0.05).unwrap();
        assert_eq!((zero.low, zero.high, zero.p), (0.0, 0.0, 1.0));
        assert!(bootstrap(&[], 10, 1, 0.05).is_none());
        // Noise around zero isn't significant.
        let noise: Vec<f64> = (0..40)
            .map(|i| if i % 2 == 0 { 1.0 } else { -1.0 })
            .collect();
        let n = bootstrap(&noise, RESAMPLES, BOOT_SEED, 0.05).unwrap();
        assert!(n.low < 0.0 && n.high > 0.0 && n.p > 0.5, "{n:?}");
    }

    #[test]
    fn holm_steps_down() {
        // m = 3: 0.01 ≤ 0.05/3, 0.02 ≤ 0.05/2, 0.04 ≤ 0.05/1.
        assert_eq!(holm(&[0.04, 0.01, 0.02], 0.05), vec![true, true, true]);
        // 0.03 > 0.025 stops the rest even though 0.04 ≤ 0.05.
        assert_eq!(holm(&[0.01, 0.03, 0.04], 0.05), vec![true, false, false]);
        // Without correction 0.02 would pass; with three tests it doesn't.
        assert_eq!(holm(&[0.02, 0.5, 0.6], 0.05), vec![false, false, false]);
        assert!(holm(&[], 0.05).is_empty());
    }

    #[test]
    fn flaky_tasks_are_found_per_commit() {
        let base = vec![
            run("a", 1, true, &[]),
            run("a", 2, false, &[]),
            run("b", 1, true, &[]),
            run("b", 2, true, &[]),
        ];
        let var = vec![run("c", 1, false, &[]), run("c", 2, false, &[])];
        let f = flaky([base.as_slice(), var.as_slice()]);
        assert_eq!(f.into_iter().collect::<Vec<_>>(), vec!["a".to_string()]);
    }

    /// Baseline: 10 s per task, score 1. `fast`: 7–8 s, same score. `same`: noise.
    /// `sloppy`: fast but score drops. `dq`: disqualified. `partial`: half the tasks.
    #[test]
    fn verdicts() {
        let tasks: Vec<String> = (0..20).map(|i| format!("t{i}")).collect();
        let mk = |f: &dyn Fn(usize) -> (f64, f64)| -> Vec<Run> {
            let mut v = vec![];
            for (i, t) in tasks.iter().enumerate() {
                for rep in 1..=2 {
                    let (s, q) = f(i);
                    v.push(run(t, rep, true, &[("seconds", s), ("score", q)]));
                }
            }
            v
        };
        let base = mk(&|_| (10.0, 1.0));
        let fast = mk(&|i| (7.0 + (i % 2) as f64, 1.0));
        let same = mk(&|i| (10.0 + if i % 2 == 0 { 0.5 } else { -0.5 }, 1.0));
        let sloppy = mk(&|i| (5.0, if i % 2 == 0 { 0.0 } else { 1.0 }));
        let slow = mk(&|_| (12.0, 1.0));
        let partial: Vec<Run> = mk(&|_| (5.0, 1.0)).into_iter().take(10).collect();
        let vi = |name: &str, runs: &'static [Run], complete| VariantInput {
            name: name.into(),
            runs,
            complete,
            disqualified: None,
        };
        let leak = |v: Vec<Run>| -> &'static [Run] { Box::leak(v.into_boxed_slice()) };
        let mut variants = vec![
            vi("fast", leak(fast), true),
            vi("same", leak(same), true),
            vi("sloppy", leak(sloppy), true),
            vi("slow", leak(slow), true),
            vi("partial", leak(partial), false),
        ];
        variants.push(VariantInput {
            name: "dq".into(),
            runs: &[],
            complete: false,
            disqualified: Some("changed eval/score.py".into()),
        });
        let a = analyse(&base, &variants, &tasks, &seconds(), &[score()], 0.05);
        let v: BTreeMap<&str, &VariantOutcome> =
            a.variants.iter().map(|o| (o.name.as_str(), o)).collect();
        assert_eq!(v["fast"].verdict, Verdict::Better);
        let p = v["fast"].primary.as_ref().unwrap();
        assert!((p.delta + 2.5).abs() < 1e-9);
        assert!((p.relative.unwrap() + 0.25).abs() < 1e-9);
        assert!(v["fast"].guardrails[0].ok);
        assert_eq!(v["same"].verdict, Verdict::NotBetter);
        assert_eq!(
            v["sloppy"].verdict,
            Verdict::Worse,
            "score fell past the margin"
        );
        assert!(!v["sloppy"].guardrails[0].ok);
        assert_eq!(v["slow"].verdict, Verdict::Worse);
        assert_eq!(v["partial"].verdict, Verdict::Incomplete);
        assert_eq!(v["partial"].paired_tasks, 5, "only tasks both ran");
        assert_eq!(v["dq"].verdict, Verdict::Disqualified);
        assert!(a.flaky.is_empty());
    }

    #[test]
    fn failures_count_as_the_worst_value_and_flaky_tasks_are_left_out() {
        let tasks: Vec<String> = (0..12).map(|i| format!("t{i}")).collect();
        let base: Vec<Run> = tasks
            .iter()
            .map(|t| run(t, 1, true, &[("seconds", 10.0)]))
            .collect();
        // Faster on paper, but fails half the tasks: they count as the slowest seen (20 s).
        let mut var: Vec<Run> = tasks
            .iter()
            .enumerate()
            .map(|(i, t)| {
                if i % 2 == 0 {
                    run(t, 1, false, &[])
                } else {
                    run(t, 1, true, &[("seconds", 5.0)])
                }
            })
            .collect();
        var.push(run("t1", 2, false, &[])); // t1 is flaky in the variant
        let mut base = base;
        base.push(run("t0", 2, true, &[("seconds", 20.0)]));
        let variants = [VariantInput {
            name: "B".into(),
            runs: &var,
            complete: true,
            disqualified: None,
        }];
        let a = analyse(&base, &variants, &tasks, &seconds(), &[], 0.05);
        assert_eq!(a.flaky.iter().collect::<Vec<_>>(), vec!["t1"]);
        let o = &a.variants[0];
        assert_eq!(o.paired_tasks, 11);
        assert_eq!(o.failures, 7);
        let p = o.primary.as_ref().unwrap();
        // t0: base mean 15 vs 20 (+5); other evens: 10 vs 20 (+10); odds (not t1): 10 vs 5 (-5).
        let expected = (5.0 + 5.0 * 10.0 + 5.0 * -5.0) / 11.0;
        assert!((p.delta - expected).abs() < 1e-9, "{}", p.delta);
        assert_ne!(o.verdict, Verdict::Better);
    }
}
