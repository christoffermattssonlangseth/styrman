//! Night runs, step 1: confirm nights with given variants (docs/night-runs.md).
//!
//! A plan (`.styrman/nights/<name>.yaml`) is locked: its bytes, its task set and
//! the commits its refs point at are stored. Started, styrd itself:
//!
//! 1. checks out the baseline and each variant as git worktrees under
//!    `<data>/nights/<id>/checkouts/` (the user's checkout is never touched);
//! 2. freezes: a variant whose protected paths differ from the baseline's (by
//!    tree hash) is disqualified, naming the file;
//! 3. runs the evaluation command once per holdout task, repeat and variant, with
//!    a per-task timeout; missing, crashed and timed-out tasks are failures. Raw
//!    output goes to `<data>/nights/<id>/raw/<variant>.jsonl`;
//! 4. analyses (`night_stats.rs`) and writes the report (Markdown and a PNG chart)
//!    as result packages, then notifies the phone.
//!
//! Every step is saved, so a restarted daemon picks the night up where it was. At
//! the plan's `stop_at` (or `styr night stop`) it stops with a partial report.

use super::Daemon;
use crate::push::Notification;
use crate::store::night_store::{NightRow, RunRow, StoredVariant};
use crate::workload::{Permit, WaitError};
use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use styr_core::event::now_ms;
use styr_core::ids::SessionId;
use styr_core::night::{
    DryRunTask, NightCheck, NightDetail, NightKind, NightRequest, NightResponse, NightStage,
    NightState, NightSummary, NightVariant, Verdict,
};
use styr_core::results::{CodeVersion, ResultInput, ResultVersion};
use styr_core::workload::WorkloadKind;

#[path = "night_chart.rs"]
mod chart;
#[path = "night_explore.rs"]
pub(crate) mod explore;
#[path = "night_guard.rs"]
pub(crate) mod guard;
#[path = "night_plan.rs"]
pub(crate) mod plan;
#[path = "night_sandbox.rs"]
pub(crate) mod sandbox;
#[path = "night_stats.rs"]
pub(crate) mod stats;

use plan::Plan;

/// Tasks the dry run (`styr night check`) tries.
const DRY_RUN_TASKS: usize = 3;
/// How much of a failed task's output the dry run shows.
const OUTPUT_TAIL: usize = 1500;
pub(crate) const BASELINE: &str = "baseline";

/// Stop flags of the nights running in this process.
static RUNNING: Mutex<Option<HashMap<String, Arc<AtomicBool>>>> = Mutex::new(None);

fn running() -> std::sync::MutexGuard<'static, Option<HashMap<String, Arc<AtomicBool>>>> {
    RUNNING.lock().unwrap_or_else(|p| p.into_inner())
}

fn stop_flag(id: &str) -> Option<Arc<AtomicBool>> {
    running().as_ref().and_then(|m| m.get(id).cloned())
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// `git -C dir args…`, its trimmed stdout, or an error with git's own words.
fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "core.hooksPath=/dev/null"])
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(std::process::Stdio::null())
        .output()
        .with_context(|| format!("running git {}", args.join(" ")))?;
    if !out.status.success() {
        bail!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// The repo top folder of `dir`, or `dir` itself.
fn plan_folder(dir: &Path) -> PathBuf {
    let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    git(&dir, &["rev-parse", "--show-toplevel"])
        .ok()
        .map(PathBuf::from)
        .map(|r| r.canonicalize().unwrap_or(r))
        .unwrap_or(dir)
}

fn plan_path(folder: &Path, name: &str) -> Result<PathBuf> {
    if !plan::valid_name(name) {
        bail!("{name:?} isn't a plan name (letters, digits, - and _)");
    }
    let dir = folder.join(".styrman").join("nights");
    let yml = dir.join(format!("{name}.yml"));
    if yml.exists() {
        return Ok(yml);
    }
    Ok(dir.join(format!("{name}.yaml")))
}

fn read_plan(folder: &Path, name: &str) -> Result<(String, PathBuf)> {
    let path = plan_path(folder, name)?;
    let text = std::fs::read_to_string(&path).with_context(|| {
        format!(
            "no plan at {} (make one with `styr night new {name}`)",
            path.display()
        )
    })?;
    Ok((text, path))
}

fn resolve_commit(folder: &Path, reference: &str) -> Result<String> {
    git(
        folder,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{reference}^{{commit}}"),
        ],
    )
    .map_err(|_| {
        anyhow::anyhow!(
            "{reference:?} is not a branch or commit in {}",
            folder.display()
        )
    })
}

/// The tasks file's text: the folder's copy, else the one in the baseline commit.
fn read_tasks(folder: &Path, rel: &str, baseline: Option<&str>) -> Result<String> {
    if let Ok(t) = std::fs::read_to_string(folder.join(rel)) {
        return Ok(t);
    }
    if let Some(b) = baseline
        && let Ok(t) = git(folder, &["show", &format!("{b}:{rel}")])
    {
        return Ok(t);
    }
    bail!("the tasks file {rel} isn't in {}", folder.display())
}

/// Single-quote for `sh`.
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// A task id as a file name.
fn file_safe(task: &str) -> String {
    let clean: String = task
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .take(60)
        .collect();
    if clean == task {
        clean
    } else {
        format!("{clean}-{}", &sha256_hex(task.as_bytes())[..8])
    }
}

/// Whether `v` (a line's `task`) names `task`.
fn same_task(v: Option<&serde_json::Value>, task: &str) -> bool {
    match v {
        Some(serde_json::Value::String(s)) => s == task,
        Some(serde_json::Value::Number(n)) => n.to_string() == task,
        _ => false,
    }
}

fn metrics_of(v: &serde_json::Value) -> BTreeMap<String, f64> {
    let mut m = BTreeMap::new();
    if let Some(o) = v.get("metrics").and_then(|m| m.as_object()) {
        for (k, v) in o {
            let x = match v {
                serde_json::Value::Number(n) => n.as_f64(),
                serde_json::Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
                _ => None,
            };
            if let Some(x) = x.filter(|x| x.is_finite()) {
                m.insert(k.clone(), x);
            }
        }
    }
    m
}

/// What one run of the evaluation command on one task gave.
struct Ran {
    outcome: &'static str,
    metrics: BTreeMap<String, f64>,
    /// The output line, or one standing in for it.
    raw: String,
    seconds: f64,
    log_tail: String,
}

struct Job<'a> {
    command: &'a str,
    checkout: &'a Path,
    work: &'a Path,
    task: &'a str,
    task_line: &'a str,
    repeat: u32,
    seed: i64,
    timeout: Duration,
    night: &'a str,
    variant: &'a str,
}

/// Run the evaluation on one task. `None` if stopped while it ran (not a failure).
async fn run_task(job: Job<'_>, stop: &(dyn Fn() -> bool + Sync)) -> Result<Option<Ran>> {
    std::fs::create_dir_all(job.work)?;
    let stem = format!("{}-r{}", file_safe(job.task), job.repeat);
    let tasks = job.work.join(format!("{stem}.tasks.jsonl"));
    let out = job.work.join(format!("{stem}.out.jsonl"));
    let log = job.work.join(format!("{stem}.log"));
    std::fs::write(&tasks, format!("{}\n", job.task_line))?;
    let _ = std::fs::remove_file(&out);
    let cmd = job
        .command
        .replace("{tasks}", &shell_quote(&tasks.to_string_lossy()))
        .replace("{out}", &shell_quote(&out.to_string_lossy()))
        .replace("{task}", &shell_quote(job.task))
        .replace("{seed}", &job.seed.to_string())
        .replace("{repeat}", &job.repeat.to_string());
    let logf = std::fs::File::create(&log)?;
    let started = Instant::now();
    let mut child = tokio::process::Command::new("sh")
        .arg("-c")
        .arg(&cmd)
        .current_dir(job.checkout)
        .env(styr_core::workload::TURN_SLOT_ENV, "1")
        .env("STYR_NIGHT_ID", job.night)
        .env("STYR_NIGHT_VARIANT", job.variant)
        .env("STYR_NIGHT_TASK", job.task)
        .env("STYR_NIGHT_SEED", job.seed.to_string())
        .env("STYR_NIGHT_REPEAT", job.repeat.to_string())
        .stdin(std::process::Stdio::null())
        .stdout(logf.try_clone()?)
        .stderr(logf)
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("starting {cmd}"))?;
    let pid = child.id();
    let kill = |pid: Option<u32>| {
        if let Some(p) = pid {
            // SAFETY: signalling the process group we started.
            unsafe { libc::killpg(p as libc::pid_t, libc::SIGKILL) };
        }
    };
    let status = loop {
        tokio::select! {
            s = child.wait() => break Some(s?),
            _ = tokio::time::sleep(Duration::from_millis(200)) => {
                if stop() {
                    kill(pid);
                    let _ = child.wait().await;
                    return Ok(None);
                }
                if started.elapsed() > job.timeout {
                    kill(pid);
                    let _ = child.wait().await;
                    break None;
                }
            }
        }
    };
    let seconds = started.elapsed().as_secs_f64();
    let log_text = std::fs::read(&log).unwrap_or_default();
    let tail_from = log_text.len().saturating_sub(OUTPUT_TAIL);
    let log_tail = String::from_utf8_lossy(&log_text[tail_from..]).into_owned();
    let line = std::fs::read_to_string(&out).ok().and_then(|text| {
        text.lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l.trim()).ok())
            .find(|v| same_task(v.get("task"), job.task))
    });
    let (outcome, metrics) = match (status, &line) {
        (None, _) => ("timeout", BTreeMap::new()),
        (Some(s), _) if !s.success() => ("crashed", BTreeMap::new()),
        (Some(_), None) => ("missing", BTreeMap::new()),
        (Some(_), Some(v)) => {
            let ok = v.get("ok").and_then(|o| o.as_bool()).unwrap_or(true);
            (if ok { "ok" } else { "failed" }, metrics_of(v))
        }
    };
    let raw = match line {
        Some(v) if outcome == "ok" || outcome == "failed" => v.to_string(),
        _ => serde_json::json!({
            "task": job.task, "repeat": job.repeat, "seed": job.seed,
            "ok": false, "outcome": outcome,
        })
        .to_string(),
    };
    Ok(Some(Ran {
        outcome,
        metrics,
        raw,
        seconds,
        log_tail,
    }))
}

fn stages() -> Vec<NightStage> {
    ["build", "evaluate", "analyse"]
        .iter()
        .map(|n| NightStage {
            name: (*n).into(),
            started_ms: None,
            finished_ms: None,
        })
        .collect()
}

fn stage(n: &mut NightRow, name: &str, start: bool) {
    let now = now_ms();
    if let Some(s) = n.stages.iter_mut().find(|s| s.name == name) {
        if start {
            s.started_ms.get_or_insert(now);
        } else {
            s.started_ms.get_or_insert(now);
            s.finished_ms = Some(now);
        }
    }
}

fn new_variant(name: &str, reference: &str, commit: Option<String>, total: u32) -> StoredVariant {
    StoredVariant {
        v: NightVariant {
            name: name.into(),
            commit,
            state: "waiting".into(),
            progress: 0.0,
            tasks_done: 0,
            tasks_total: total,
            verdict: None,
            primary: None,
            guardrails: vec![],
            disqualified: None,
        },
        reference: reference.into(),
    }
}

fn summary(n: &NightRow) -> NightSummary {
    NightSummary {
        id: n.id.clone(),
        name: n.name.clone(),
        title: n.title.clone(),
        kind: n.kind,
        folder: n.folder.clone(),
        machine: n.machine.clone(),
        state: n.state,
        plan_sha256: (n.state != NightState::Planned).then(|| n.plan_sha256.clone()),
        locked_ms: n.locked_ms,
        start_at_ms: n.start_at_ms,
        stop_at_ms: n.stop_at_ms,
        started_ms: n.started_ms,
        finished_ms: n.finished_ms,
        variants: n.variants.iter().map(|v| v.v.clone()).collect(),
        stages: n.stages.clone(),
        flaky_tasks: n.flaky_tasks,
        holdout_tasks: n.holdout.len() as u32,
        report_result_id: n.report_result_id.clone(),
        notebook: None,
        error: n.error.clone(),
        attempts: vec![],
    }
}

fn detail(n: &NightRow) -> NightDetail {
    NightDetail {
        summary: summary(n),
        plan_yaml: Some(n.plan_yaml.clone()),
    }
}

/// "23% faster", "score 4% higher", "+0.12 score".
fn change_words(metric: &str, lower_better: bool, delta: f64, relative: Option<f64>) -> String {
    let timey = ["second", "time", "latency", "duration", "ms", "minutes"]
        .iter()
        .any(|w| metric.to_lowercase().contains(w));
    match relative {
        Some(r) => {
            let pct = (r.abs() * 100.0).round();
            if timey && lower_better {
                format!("{pct}% {}", if r < 0.0 { "faster" } else { "slower" })
            } else {
                format!(
                    "{metric} {pct}% {}",
                    if r < 0.0 { "lower" } else { "higher" }
                )
            }
        }
        None => format!("{metric} {delta:+.3}"),
    }
}

enum NightAdmission {
    Run(Permit),
    Finished,
    Shutdown,
}

impl Daemon {
    fn nights_dir(&self) -> Result<PathBuf> {
        Ok(self
            .data_dir_path()
            .context("no data folder")?
            .join("nights"))
    }

    fn night_row(&self, id: &str) -> Result<NightRow> {
        self.lock()
            .store
            .night(id)?
            .with_context(|| format!("no night run {id}"))
    }

    fn save_night(&self, n: &NightRow) -> Result<()> {
        self.lock().store.save_night(n)
    }

    /// Load, change and save a night.
    fn update_night(&self, id: &str, f: impl FnOnce(&mut NightRow)) -> Result<NightRow> {
        let g = self.lock();
        let mut n = g
            .store
            .night(id)?
            .with_context(|| format!("no night run {id}"))?;
        f(&mut n);
        g.store.save_night(&n)?;
        Ok(n)
    }

    /// A night by id, else the newest one called `name` in `folder`, else a unique
    /// start of an id (4+ characters). The name in the caller's repo wins over an id
    /// prefix so `stop`/`apply` never reach another repo's night by accident.
    fn find_night(&self, folder: Option<&Path>, name_or_id: &str) -> Result<Option<NightRow>> {
        let g = self.lock();
        if let Some(n) = g.store.night(name_or_id)? {
            return Ok(Some(n));
        }
        let all = g.store.nights(None)?;
        drop(g);
        if let Some(folder) = folder {
            let f = plan_folder(folder);
            let f = f.to_string_lossy();
            if let Some(n) = all.iter().find(|n| n.folder == f && n.name == name_or_id) {
                return Ok(Some(n.clone()));
            }
        }
        if name_or_id.len() >= 4 {
            let m: Vec<&NightRow> = all
                .iter()
                .filter(|n| n.id.starts_with(name_or_id))
                .collect();
            if m.len() == 1 {
                return Ok(Some(m[0].clone()));
            }
        }
        Ok(None)
    }

    pub async fn night_ipc(
        self: &Arc<Self>,
        mut req: NightRequest,
        cwd: Option<&Path>,
    ) -> Result<NightResponse> {
        match (&mut req, cwd) {
            (
                NightRequest::Get { id }
                | NightRequest::Stop { id }
                | NightRequest::Report { id }
                | NightRequest::Apply { id, .. }
                | NightRequest::Confirm { id, .. }
                | NightRequest::Lead { id, .. },
                Some(cwd),
            ) => {
                *id = self
                    .find_night(Some(cwd), id)?
                    .with_context(|| format!("no night run {id}"))?
                    .id;
            }
            _ => {}
        }
        let folder = |f: Option<String>| f.map(|f| plan_folder(Path::new(&f)));
        Ok(match req {
            NightRequest::Check { folder: f, name } => NightResponse::Check {
                check: self.night_check(&plan_folder(Path::new(&f)), &name).await?,
            },
            NightRequest::Lock {
                folder: f,
                name_or_id,
            } => NightResponse::Detail {
                detail: Box::new(self.night_lock(folder(f).as_deref(), &name_or_id)?),
            },
            NightRequest::Start {
                folder: f,
                name_or_id,
                at_ms,
                launch_id,
            } => {
                let starter = launch_id
                    .as_deref()
                    .and_then(|launch| self.session_of_launch(launch))
                    .map(|session| session.id);
                NightResponse::Detail {
                    detail: Box::new(self.night_start_from_session(
                        folder(f).as_deref(),
                        &name_or_id,
                        at_ms,
                        starter.as_ref(),
                    )?),
                }
            }
            NightRequest::List { folder: f } => NightResponse::List {
                nights: self.night_list(folder(f).as_deref())?,
            },
            NightRequest::Get { id } => NightResponse::Detail {
                detail: Box::new(self.night_detail(&id)?),
            },
            NightRequest::Stop { id } => NightResponse::Detail {
                detail: Box::new(self.night_stop(&id).await?),
            },
            NightRequest::Report { id } => {
                let n = self.night_by_id(&id)?;
                NightResponse::Report {
                    markdown: n.report_md.clone().with_context(|| {
                        format!("night {} has no report yet ({})", n.name, n.state.as_str())
                    })?,
                    result_id: n.report_result_id,
                }
            }
            NightRequest::Apply { id, variant } => {
                let n = self.night_by_id(&id)?;
                if n.kind == NightKind::Explore {
                    let lead = variant
                        .trim()
                        .parse::<u32>()
                        .ok()
                        .filter(|k| *k >= 1)
                        .with_context(|| {
                            format!(
                                "night {} is an explore night: give a lead's number (1, 2, …)",
                                n.name
                            )
                        })?;
                    NightResponse::Lead {
                        result: Box::new(
                            self.night_lead_tiered(
                                &id,
                                lead - 1,
                                styr_core::night::LeadAction::Apply,
                                false,
                                None,
                            )
                            .await?,
                        ),
                    }
                } else {
                    NightResponse::Applied {
                        branch: self.night_apply(&id, &variant)?,
                    }
                }
            }
            NightRequest::Confirm { id, lead } => NightResponse::Confirmed {
                draft: self.night_confirm(&id, lead)?,
            },
            NightRequest::Lead {
                id,
                lead,
                action,
                dead_end,
            } => NightResponse::Lead {
                result: Box::new(
                    self.night_lead_tiered(&id, lead, action, dead_end, None)
                        .await?,
                ),
            },
        })
    }

    fn night_by_id(&self, id: &str) -> Result<NightRow> {
        self.find_night(None, id)?
            .with_context(|| format!("no night run {id}"))
    }

    pub fn night_list(&self, folder: Option<&Path>) -> Result<Vec<NightSummary>> {
        let f = folder.map(|f| f.to_string_lossy().into_owned());
        let rows = self.lock().store.nights(f.as_deref())?;
        Ok(rows
            .iter()
            .map(|n| match n.kind {
                NightKind::Explore => self.full_detail(n).summary,
                NightKind::Confirm => summary(n),
            })
            .collect())
    }

    pub fn night_detail(&self, id: &str) -> Result<NightDetail> {
        Ok(self.full_detail(&self.night_by_id(id)?))
    }

    /// Validate a plan and dry-run its evaluation on a few tasks in a scratch
    /// checkout of the baseline. Records the night as planned.
    pub async fn night_check(&self, folder: &Path, name: &str) -> Result<NightCheck> {
        let (text, _) = read_plan(folder, name)?;
        let plan = Plan::parse(&text)?;
        let (mut problems, mut notes) = plan.validate();
        let sha = sha256_hex(text.as_bytes());

        // Record it as planned (the app can then lock it).
        let existing = self
            .find_night(Some(folder), name)?
            .filter(|n| n.state == NightState::Planned);
        let id = existing
            .as_ref()
            .map(|n| n.id.clone())
            .unwrap_or_else(|| styr_core::ids::SessionId::generate().to_string());
        let row =
            NightRow {
                id: id.clone(),
                name: name.into(),
                folder: folder.to_string_lossy().into_owned(),
                kind: plan.kind,
                title: plan.title.clone().unwrap_or_else(|| name.into()),
                state: NightState::Planned,
                machine: Self::host_name(),
                plan_yaml: text.clone(),
                plan_sha256: sha.clone(),
                tasks_text: None,
                tasks_sha256: None,
                created_ms: existing.as_ref().map_or_else(now_ms, |n| n.created_ms),
                locked_ms: None,
                start_at_ms: None,
                stop_at_ms: None,
                started_ms: None,
                finished_ms: None,
                variants: if plan.kind == NightKind::Explore {
                    vec![]
                } else {
                    std::iter::once(new_variant(
                        BASELINE,
                        plan.baseline.as_deref().unwrap_or(""),
                        None,
                        0,
                    ))
                    .chain(plan.variants.iter().map(|v| {
                        new_variant(&v.name, v.reference.as_deref().unwrap_or(""), None, 0)
                    }))
                    .collect()
                },
                stages: if plan.kind == NightKind::Explore {
                    explore::stages()
                } else {
                    stages()
                },
                holdout: vec![],
                flaky_tasks: 0,
                report_md: None,
                report_result_id: None,
                chart_result_id: None,
                error: None,
            };
        self.save_night(&row)?;

        let mut check = NightCheck {
            id,
            name: name.into(),
            kind: plan.kind,
            plan_sha256: sha,
            baseline: plan.baseline.clone().unwrap_or_default(),
            variants: plan.variants.iter().map(|v| v.name.clone()).collect(),
            tasks: 0,
            holdout_tasks: 0,
            problems: vec![],
            notes: vec![],
            dry_run: vec![],
        };
        if plan.kind == NightKind::Explore {
            check.problems = problems;
            check.notes = notes;
            if check.problems.is_empty() {
                self.explore_check(folder, &plan, &mut check);
            }
            return Ok(check);
        }
        if git(folder, &["rev-parse", "--git-dir"]).is_err() {
            problems.push(format!("{} isn't a git repository", folder.display()));
        }
        let base = plan
            .baseline
            .as_deref()
            .filter(|b| !b.is_empty())
            .and_then(|b| match resolve_commit(folder, b) {
                Ok(c) => Some(c),
                Err(e) => {
                    problems.push(format!("baseline: {e}"));
                    None
                }
            });
        for v in &plan.variants {
            if let Some(r) = &v.reference
                && let Err(e) = resolve_commit(folder, r)
            {
                problems.push(format!("variant {}: {e}", v.name));
            }
        }
        let Some(eval) = plan.evaluation.clone() else {
            check.problems = problems;
            check.notes = notes;
            return Ok(check);
        };
        let tasks = match read_tasks(folder, &eval.tasks, base.as_deref())
            .and_then(|t| plan::task_ids(&t))
        {
            Ok(t) => t,
            Err(e) => {
                problems.push(format!("tasks: {e:#}"));
                vec![]
            }
        };
        let ids: Vec<String> = tasks.iter().map(|(i, _)| i.clone()).collect();
        let h = plan.holdout();
        let holdout = if ids.is_empty() {
            vec![]
        } else {
            stats::holdout(&ids, h.fraction, h.seed)
        };
        check.tasks = ids.len() as u32;
        check.holdout_tasks = holdout.len() as u32;
        let runs = holdout.len() as u64 * plan.repeats() as u64 * (plan.variants.len() as u64 + 1);
        notes.push(format!(
            "{} of {} tasks judged, {} repeat(s), {} runs in all",
            holdout.len(),
            ids.len(),
            plan.repeats(),
            runs
        ));

        // The dry run, in a scratch checkout of the baseline.
        if let Some(base) = base.filter(|_| !holdout.is_empty()) {
            let scratch = self
                .nights_dir()?
                .join(format!("check-{}", check.id))
                .join(format!("{}", now_ms()));
            let checkout = scratch.join("checkout");
            std::fs::create_dir_all(&scratch)?;
            match git(
                folder,
                &[
                    "worktree",
                    "add",
                    "--detach",
                    "--force",
                    &checkout.to_string_lossy(),
                    &base,
                ],
            ) {
                Err(e) => problems.push(format!("couldn't check out the baseline: {e:#}")),
                Ok(_) => {
                    let lines: HashMap<&str, &str> = tasks
                        .iter()
                        .map(|(i, l)| (i.as_str(), l.as_str()))
                        .collect();
                    let primary = plan.metrics.as_ref().map(|m| m.primary.name.clone());
                    for t in holdout.iter().take(DRY_RUN_TASKS) {
                        let ran = run_task(
                            Job {
                                command: &eval.command,
                                checkout: &checkout,
                                work: &scratch.join("work"),
                                task: t,
                                task_line: lines.get(t.as_str()).copied().unwrap_or(""),
                                repeat: 1,
                                seed: plan.seed(1),
                                timeout: plan.timeout(),
                                night: &check.id,
                                variant: BASELINE,
                            },
                            &|| false,
                        )
                        .await?
                        .context("dry run stopped")?;
                        if ran.outcome != "ok" {
                            problems.push(format!(
                                "dry run: task {t} {}",
                                match ran.outcome {
                                    "timeout" => "timed out".to_string(),
                                    "crashed" =>
                                        "crashed (the command exited with an error)".into(),
                                    "missing" => "wrote no line to {out}".into(),
                                    _ => "reported ok: false".into(),
                                }
                            ));
                        } else if let Some(p) = &primary
                            && !ran.metrics.contains_key(p)
                        {
                            problems.push(format!("dry run: task {t} has no `{p}` metric"));
                        }
                        check.dry_run.push(DryRunTask {
                            task: t.clone(),
                            outcome: ran.outcome.into(),
                            metrics: ran
                                .metrics
                                .iter()
                                .map(|(k, v)| (k.clone(), serde_json::json!(v)))
                                .collect(),
                            seconds: ran.seconds,
                            output: (ran.outcome != "ok").then_some(ran.log_tail),
                        });
                    }
                    let _ = git(
                        folder,
                        &["worktree", "remove", "--force", &checkout.to_string_lossy()],
                    );
                }
            }
            let _ = std::fs::remove_dir_all(scratch.parent().unwrap_or(&scratch));
        }
        check.problems = problems;
        check.notes = notes;
        Ok(check)
    }

    /// Lock a plan: store its bytes, its task set and its resolved commits.
    pub fn night_lock(&self, folder: Option<&Path>, name_or_id: &str) -> Result<NightDetail> {
        let found = self.find_night(folder, name_or_id)?;
        if let Some(n) = &found {
            let current = read_plan(Path::new(&n.folder), &n.name)
                .ok()
                .map(|(t, _)| sha256_hex(t.as_bytes()));
            match n.state {
                // Already locked, not started, same plan: nothing to do.
                NightState::Locked
                    if n.start_at_ms.is_none() && current.as_deref() == Some(&n.plan_sha256) =>
                {
                    return Ok(self.full_detail(n));
                }
                NightState::Planned => {
                    let row = self.lock_plan(Path::new(&n.folder), &n.name, Some(n))?;
                    return Ok(self.full_detail(&row));
                }
                _ if n.id == name_or_id || folder.is_none() => {
                    // By id: a night that's past locking gets a fresh lock of its plan.
                    let row = self.lock_plan(Path::new(&n.folder), &n.name, None)?;
                    return Ok(self.full_detail(&row));
                }
                _ => {}
            }
        }
        let folder = folder.context("which folder's plan? (run it in the repo)")?;
        Ok(self.full_detail(&self.lock_plan(folder, name_or_id, None)?))
    }

    fn lock_plan(&self, folder: &Path, name: &str, planned: Option<&NightRow>) -> Result<NightRow> {
        let (text, _) = read_plan(folder, name)?;
        let plan = Plan::parse(&text)?;
        let (problems, _) = plan.validate();
        if !problems.is_empty() {
            bail!("the plan can't be locked:\n- {}", problems.join("\n- "));
        }
        if plan.kind == NightKind::Explore {
            return self.explore_lock(folder, name, text, &plan, planned);
        }
        git(folder, &["rev-parse", "--git-dir"])
            .with_context(|| format!("{} isn't a git repository", folder.display()))?;
        let baseline_ref = plan.baseline.clone().unwrap_or_default();
        let base = resolve_commit(folder, &baseline_ref).context("baseline")?;
        let eval = plan.evaluation.clone().context("no evaluation")?;
        let tasks_text = read_tasks(folder, &eval.tasks, Some(&base))?;
        let ids: Vec<String> = plan::task_ids(&tasks_text)?
            .into_iter()
            .map(|(i, _)| i)
            .collect();
        let h = plan.holdout();
        let holdout = stats::holdout(&ids, h.fraction, h.seed);
        let total = holdout.len() as u32 * plan.repeats();
        let mut variants = vec![new_variant(BASELINE, &baseline_ref, Some(base), total)];
        for v in &plan.variants {
            let r = v.reference.clone().unwrap_or_default();
            let c = resolve_commit(folder, &r).with_context(|| format!("variant {}", v.name))?;
            variants.push(new_variant(&v.name, &r, Some(c), total));
        }
        let now = now_ms();
        let row = NightRow {
            id: planned
                .map(|n| n.id.clone())
                .unwrap_or_else(|| styr_core::ids::SessionId::generate().to_string()),
            name: name.into(),
            folder: folder.to_string_lossy().into_owned(),
            kind: plan.kind,
            title: plan.title.clone().unwrap_or_else(|| name.into()),
            state: NightState::Locked,
            machine: Self::host_name(),
            plan_sha256: sha256_hex(text.as_bytes()),
            plan_yaml: text,
            tasks_sha256: Some(sha256_hex(tasks_text.as_bytes())),
            tasks_text: Some(tasks_text),
            created_ms: planned.map_or(now, |n| n.created_ms),
            locked_ms: Some(now),
            start_at_ms: None,
            stop_at_ms: None,
            started_ms: None,
            finished_ms: None,
            variants,
            stages: stages(),
            holdout,
            flaky_tasks: 0,
            report_md: None,
            report_result_id: None,
            chart_result_id: None,
            error: None,
        };
        self.save_night(&row)?;
        tracing::info!(night = %row.id, name, "night plan locked");
        Ok(row)
    }

    /// Lock (if needed) and start now or at `at_ms`.
    pub fn night_start(
        self: &Arc<Self>,
        folder: Option<&Path>,
        name_or_id: &str,
        at_ms: Option<i64>,
    ) -> Result<NightDetail> {
        self.night_start_from_session(folder, name_or_id, at_ms, None)
    }

    fn night_start_from_session(
        self: &Arc<Self>,
        folder: Option<&Path>,
        name_or_id: &str,
        at_ms: Option<i64>,
        starter: Option<&SessionId>,
    ) -> Result<NightDetail> {
        let locked = self.night_lock(folder, name_or_id)?;
        let s = &locked.summary;
        if s.state != NightState::Locked || s.start_at_ms.is_some() {
            bail!(
                "night {} has already started ({})",
                s.name,
                s.state.as_str()
            );
        }
        let plan = Plan::parse(locked.plan_yaml.as_deref().unwrap_or(""))?;
        let start = at_ms.unwrap_or_else(now_ms);
        if let Some(until) = self.workload.quiet_until_at(start) {
            bail!(
                "quiet hours on this Mac until {until}: night runs won't start here, use the work Mac"
            );
        }
        let stop = plan
            .stop_at_clock()
            .map(plan::clock)
            .transpose()?
            .map(|(h, m)| plan::next_local(h, m, start));
        let row = {
            let g = self.lock();
            let mut row = g.store.night(&s.id)?.context("locked night is missing")?;
            if row.state != NightState::Locked || row.start_at_ms.is_some() {
                bail!(
                    "night {} has already started ({})",
                    row.name,
                    row.state.as_str()
                );
            }
            row.start_at_ms = Some(start);
            row.stop_at_ms = stop;
            let starter = starter.map(|id| Self::fresh_successor_in(&g.store, id));
            g.store.save_night_start(&row, starter.as_ref())?;
            row
        };
        self.spawn_night(&row.id);
        Ok(self.full_detail(&row))
    }

    /// Stop a night: a running one stops with a partial report, a locked one just ends.
    pub async fn night_stop(&self, id: &str) -> Result<NightDetail> {
        let n = self.night_by_id(id)?;
        if n.state.is_done() {
            // A night that ended (or failed) leaves nothing running behind.
            if n.kind == NightKind::Explore {
                self.release_night(&n.id, "stopped with the night");
            }
            return Ok(self.full_detail(&n));
        }
        let id = n.id.clone();
        if let Some(flag) = stop_flag(&id) {
            // Saved too, so a restart doesn't carry on.
            self.update_night(&id, |n| {
                n.stop_at_ms = Some(now_ms());
                n.error = Some("Stopped on request.".into());
            })?;
            flag.store(true, Ordering::SeqCst);
            // The runner kills the task in hand and writes the partial report.
            for _ in 0..150 {
                if self.night_row(&id)?.state.is_done() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            return Ok(self.full_detail(&self.night_row(&id)?));
        }
        let row = self.update_night(&id, |n| {
            n.state = NightState::Stopped;
            n.finished_ms = Some(now_ms());
            n.error = Some("Stopped before it ran.".into());
        })?;
        Ok(self.full_detail(&row))
    }

    /// Pick up started nights after a restart.
    pub fn resume_nights(self: &Arc<Self>) {
        let mut nights = match self.lock().store.unfinished_nights() {
            Ok(n) => n,
            Err(e) => {
                tracing::warn!("listing night runs: {e:#}");
                return;
            }
        };
        // Register inherited running work before spawning nights that still need admission.
        nights.sort_by_key(|night| night.started_ms.is_none());
        for n in nights {
            tracing::info!(night = %n.id, state = n.state.as_str(), "resuming night run");
            self.spawn_night(&n.id);
        }
    }

    fn spawn_night(self: &Arc<Self>, id: &str) {
        let flag = Arc::new(AtomicBool::new(false));
        {
            let mut g = running();
            let m = g.get_or_insert_with(HashMap::new);
            if m.contains_key(id) {
                return;
            }
            m.insert(id.to_owned(), flag.clone());
        }
        let restored = self.night_row(id).ok().and_then(|n| {
            let started = n.started_ms?;
            Some(self.workload.restore(
                format!("night-{id}"),
                WorkloadKind::Night,
                n.name,
                self.night_starter(id),
                started,
            ))
        });
        let d = self.clone();
        let id = id.to_owned();
        tokio::spawn(async move {
            // Keep the permit through agent and checkout cleanup, even if the runner panics.
            let admission = match restored {
                Some(permit) => Ok(NightAdmission::Run(permit)),
                None => d.admit_night(&id, &flag).await,
            };
            let run = match &admission {
                Ok(NightAdmission::Run(_permit)) => {
                    let (d, id, flag) = (d.clone(), id.clone(), flag.clone());
                    tokio::spawn(async move { d.run_night(&id, &flag).await })
                        .await
                        .unwrap_or_else(|e| Err(anyhow::anyhow!("the night's runner stopped: {e}")))
                }
                Ok(NightAdmission::Finished | NightAdmission::Shutdown) => Ok(()),
                Err(error) => Err(anyhow::anyhow!("{error:#}")),
            };
            let explore = d.night_row(&id).is_ok_and(|n| n.kind == NightKind::Explore);
            if let Err(e) = run {
                tracing::warn!(night = %id, "night run failed: {e:#}");
                // First: no session of it keeps automatic answers, its agents stop.
                if explore {
                    d.release_night(&id, "stopped: the night failed");
                }
                let _ = d.cleanup_checkouts(&id);
                if let Ok(n) = d.update_night(&id, |n| {
                    n.state = NightState::Failed;
                    n.finished_ms = Some(now_ms());
                    n.error = Some(format!("{e:#}"));
                }) {
                    d.notify_night(&n, format!("Night run {} failed: {e:#}", n.name));
                }
            }
            if explore && !matches!(admission, Ok(NightAdmission::Shutdown)) {
                d.release_night(&id, "stopped with the night");
            }
            if let Some(m) = running().as_mut() {
                m.remove(&id);
            }
        });
    }

    fn night_starter(&self, id: &str) -> Option<SessionId> {
        self.lock()
            .store
            .meta(&format!(
                "{}{id}",
                crate::store::night_store::NIGHT_STARTER_KEY
            ))
            .ok()
            .flatten()
            .map(SessionId::from)
    }

    async fn admit_night(self: &Arc<Self>, id: &str, flag: &AtomicBool) -> Result<NightAdmission> {
        let n = self.night_row(id)?;
        let stopped =
            || flag.load(Ordering::SeqCst) || n.stop_at_ms.is_some_and(|at| now_ms() >= at);
        let pause = Duration::from_millis(250);
        while n.start_at_ms.is_some_and(|at| now_ms() < at) && !stopped() {
            if self.workload.is_stopped() {
                return Ok(NightAdmission::Shutdown);
            }
            tokio::time::sleep(pause).await;
        }
        if !stopped()
            && let Some(until) = self.workload.quiet_until()
        {
            // Planned before the hours were set: it still must not start here.
            bail!(
                "quiet hours on this Mac until {until}: night runs won't start here, use the work Mac"
            );
        }
        if !stopped() {
            let wait = self
                .workload
                .enqueue(
                    format!("night-{id}"),
                    WorkloadKind::Night,
                    n.name,
                    self.night_starter(id),
                )
                .wait();
            tokio::pin!(wait);
            loop {
                tokio::select! {
                    result = &mut wait => {
                        match result {
                            Ok(permit) => return Ok(NightAdmission::Run(permit)),
                            Err(error) if error.downcast_ref() == Some(&WaitError::Shutdown) => {
                                return Ok(NightAdmission::Shutdown);
                            }
                            Err(error) if error.downcast_ref() == Some(&WaitError::Canceled) => {
                                self.update_night(id, |n| {
                                    n.state = NightState::Stopped;
                                    n.finished_ms = Some(now_ms());
                                    n.error = Some("Canceled from the workload queue.".into());
                                })?;
                                return Ok(NightAdmission::Finished);
                            }
                            Err(error) => return Err(error),
                        }
                    }
                    _ = tokio::time::sleep(pause) => {
                        if stopped() {
                            break;
                        }
                    }
                }
            }
        }
        // A stop time or the night-specific Stop command still writes its report.
        // With no work started, it has no agents or tasks to run.
        if n.kind == NightKind::Explore {
            self.write_notebook(id, true).await?;
        } else {
            self.finish_night(id, true).await?;
        }
        Ok(NightAdmission::Finished)
    }

    fn checkout_dir(&self, id: &str, variant: &str) -> Result<PathBuf> {
        Ok(self
            .nights_dir()?
            .join(id)
            .join("checkouts")
            .join(file_safe(variant)))
    }

    /// Each variant's worktree at its commit (made again if missing or moved).
    fn ensure_checkouts(&self, n: &NightRow) -> Result<()> {
        let folder = Path::new(&n.folder);
        for v in &n.variants {
            let Some(commit) = &v.v.commit else { continue };
            let dir = self.checkout_dir(&n.id, &v.v.name)?;
            if dir.exists() {
                if git(&dir, &["rev-parse", "HEAD"]).ok().as_deref() == Some(commit.as_str()) {
                    continue;
                }
                let _ = git(
                    folder,
                    &["worktree", "remove", "--force", &dir.to_string_lossy()],
                );
                let _ = std::fs::remove_dir_all(&dir);
            }
            std::fs::create_dir_all(dir.parent().context("no folder")?)?;
            git(
                folder,
                &[
                    "worktree",
                    "add",
                    "--detach",
                    "--force",
                    &dir.to_string_lossy(),
                    commit,
                ],
            )
            .with_context(|| format!("checking out {}", v.v.name))?;
        }
        Ok(())
    }

    fn cleanup_checkouts(&self, id: &str) -> Result<()> {
        let n = self.night_row(id)?;
        let folder = Path::new(&n.folder);
        for v in &n.variants {
            let dir = self.checkout_dir(id, &v.v.name)?;
            if dir.exists() {
                let _ = git(
                    folder,
                    &["worktree", "remove", "--force", &dir.to_string_lossy()],
                );
                let _ = std::fs::remove_dir_all(&dir);
            }
        }
        Ok(())
    }

    /// Why each variant is disqualified: a protected path whose tree differs from
    /// the baseline's, named by its first changed file.
    fn freeze(&self, n: &mut NightRow, protected: &[String]) -> Result<()> {
        let folder = Path::new(&n.folder);
        let base = n.variants[0]
            .v
            .commit
            .clone()
            .context("no baseline commit")?;
        for v in n.variants.iter_mut().skip(1) {
            let Some(commit) = v.v.commit.clone() else {
                continue;
            };
            v.v.disqualified = freeze_reason(folder, &base, &commit, protected)?;
            v.v.state = if v.v.disqualified.is_some() {
                v.v.verdict = Some(Verdict::Disqualified);
                v.v.tasks_total = 0;
                "disqualified".into()
            } else {
                "frozen".into()
            };
        }
        n.variants[0].v.state = "frozen".into();
        Ok(())
    }

    async fn run_night(self: &Arc<Self>, id: &str, flag: &AtomicBool) -> Result<()> {
        let n = self.night_row(id)?;
        if n.kind == NightKind::Explore {
            return self.run_explore(id, flag).await;
        }
        let plan = Plan::parse(&n.plan_yaml)?;
        let eval = plan.evaluation.clone().context("no evaluation")?;
        let stop_at = || self.night_row(id).ok().and_then(|n| n.stop_at_ms);
        let should_stop =
            || flag.load(Ordering::SeqCst) || stop_at().is_some_and(|s| now_ms() >= s);

        let mut n = self.night_row(id)?;
        if should_stop() && matches!(n.state, NightState::Locked) {
            return self.finish_night(id, true).await;
        }

        // Build: the checkouts, then freeze.
        if matches!(n.state, NightState::Locked | NightState::Building) {
            n = self.update_night(id, |n| {
                n.state = NightState::Building;
                n.started_ms.get_or_insert(now_ms());
                stage(n, "build", true);
                for v in &mut n.variants {
                    v.v.state = "checking_out".into();
                }
            })?;
            let d = self.clone();
            let row = n.clone();
            tokio::task::spawn_blocking(move || d.ensure_checkouts(&row)).await??;
            let mut row = self.night_row(id)?;
            self.freeze(&mut row, &eval.protected)?;
            row.state = NightState::Frozen;
            stage(&mut row, "build", false);
            self.save_night(&row)?;
            n = row;
        } else if matches!(n.state, NightState::Frozen | NightState::Evaluating) {
            let d = self.clone();
            let row = n.clone();
            tokio::task::spawn_blocking(move || d.ensure_checkouts(&row)).await??;
        }

        // Evaluate.
        if matches!(n.state, NightState::Frozen | NightState::Evaluating) {
            self.update_night(id, |n| {
                n.state = NightState::Evaluating;
                stage(n, "evaluate", true);
            })?;
            let stopped = self
                .evaluate(id, &plan, &eval.command, &should_stop)
                .await?;
            if stopped {
                return self.finish_night(id, true).await;
            }
            self.update_night(id, |n| stage(n, "evaluate", false))?;
        }
        self.finish_night(id, false).await
    }

    /// Run every holdout task, repeat and variant not run yet, task by task across
    /// the variants (so a stop leaves paired results). Returns whether it stopped.
    async fn evaluate(
        &self,
        id: &str,
        plan: &Plan,
        command: &str,
        should_stop: &(dyn Fn() -> bool + Sync),
    ) -> Result<bool> {
        let n = self.night_row(id)?;
        let lines: HashMap<String, String> = plan::task_ids(n.tasks_text.as_deref().unwrap_or(""))?
            .into_iter()
            .collect();
        let mut done: HashSet<(String, String, u32)> = self
            .lock()
            .store
            .night_runs(id)?
            .into_iter()
            .map(|r| (r.variant, r.task, r.repeat))
            .collect();
        let active: Vec<String> = n
            .variants
            .iter()
            .filter(|v| v.v.disqualified.is_none())
            .map(|v| v.v.name.clone())
            .collect();
        let root = self.nights_dir()?.join(id);
        std::fs::create_dir_all(root.join("raw"))?;
        for repeat in 1..=plan.repeats() {
            let seed = plan.seed(repeat);
            for task in &n.holdout {
                for variant in &active {
                    if done.contains(&(variant.clone(), task.clone(), repeat)) {
                        continue;
                    }
                    if should_stop() {
                        return Ok(true);
                    }
                    self.update_night(id, |n| {
                        if let Some(v) = n.variants.iter_mut().find(|v| &v.v.name == variant) {
                            v.v.state = "evaluating".into();
                        }
                    })?;
                    let checkout = self.checkout_dir(id, variant)?;
                    let work = root.join("work").join(file_safe(variant));
                    let Some(ran) = run_task(
                        Job {
                            command,
                            checkout: &checkout,
                            work: &work,
                            task,
                            task_line: lines.get(task).map(String::as_str).unwrap_or(""),
                            repeat,
                            seed,
                            timeout: plan.timeout(),
                            night: id,
                            variant,
                        },
                        should_stop,
                    )
                    .await?
                    else {
                        return Ok(true);
                    };
                    {
                        use std::io::Write;
                        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(
                            root.join("raw")
                                .join(format!("{}.jsonl", file_safe(variant))),
                        )?;
                        writeln!(f, "{}", ran.raw)?;
                    }
                    self.lock().store.add_night_run(
                        id,
                        &RunRow {
                            variant: variant.clone(),
                            task: task.clone(),
                            repeat,
                            seed,
                            outcome: ran.outcome.into(),
                            metrics: ran.metrics,
                            seconds: ran.seconds,
                            at_ms: now_ms(),
                        },
                    )?;
                    done.insert((variant.clone(), task.clone(), repeat));
                    self.update_night(id, |n| {
                        if let Some(v) = n.variants.iter_mut().find(|v| &v.v.name == variant) {
                            v.v.tasks_done += 1;
                            v.v.progress = if v.v.tasks_total > 0 {
                                (v.v.tasks_done as f64 / v.v.tasks_total as f64).min(1.0)
                            } else {
                                1.0
                            };
                            if v.v.tasks_done >= v.v.tasks_total {
                                v.v.state = "done".into();
                            }
                        }
                    })?;
                }
            }
        }
        Ok(false)
    }

    /// Analyse what ran, write the report and chart as result packages, notify, and
    /// end the night as reported (or stopped, with a partial report).
    async fn finish_night(self: &Arc<Self>, id: &str, stopped: bool) -> Result<()> {
        let mut n = self.update_night(id, |n| {
            n.state = NightState::Analysing;
            stage(n, "analyse", true);
        })?;
        let plan = Plan::parse(&n.plan_yaml)?;
        let runs = self.lock().store.night_runs(id)?;
        let mut by: BTreeMap<String, Vec<stats::Run>> = BTreeMap::new();
        for r in &runs {
            by.entry(r.variant.clone()).or_default().push(stats::Run {
                task: r.task.clone(),
                repeat: r.repeat,
                ok: r.outcome == "ok",
                metrics: r.metrics.clone(),
            });
        }
        let empty = vec![];
        let base_runs = by.get(BASELINE).unwrap_or(&empty);
        let expected = n.holdout.len() * plan.repeats() as usize;
        let base_complete = base_runs.len() >= expected;
        let metrics = plan.metrics.clone().context("no metrics")?;
        let primary = metrics.primary.def();
        let guardrails: Vec<_> = metrics.guardrails.iter().map(|g| g.def()).collect();
        let inputs: Vec<stats::VariantInput<'_>> = n
            .variants
            .iter()
            .skip(1)
            .map(|v| {
                let r = by.get(&v.v.name).unwrap_or(&empty);
                stats::VariantInput {
                    name: v.v.name.clone(),
                    runs: r,
                    complete: base_complete && r.len() >= expected,
                    disqualified: v.v.disqualified.clone(),
                }
            })
            .collect();
        let a = stats::analyse(
            base_runs,
            &inputs,
            &n.holdout,
            &primary,
            &guardrails,
            plan.alpha(),
        );
        n.flaky_tasks = a.flaky.len() as u32;
        for o in &a.variants {
            if let Some(v) = n.variants.iter_mut().find(|v| v.v.name == o.name) {
                v.v.verdict = Some(o.verdict);
                v.v.primary = o.primary.clone();
                v.v.guardrails = o.guardrails.clone();
                if v.v.disqualified.is_none() && v.v.state != "done" {
                    v.v.state = "stopped".into();
                }
            }
        }
        if n.variants[0].v.state != "done" {
            n.variants[0].v.state = if base_complete { "done" } else { "stopped" }.into();
        }
        if stopped && n.error.is_none() {
            n.error = Some(match n.stop_at_ms {
                Some(_) => "Stopped at the budget's stop time.".into(),
                None => "Stopped.".into(),
            });
        }
        self.save_night(&n)?;

        let headline = headline(&n, &primary, &a, stopped);
        let report = report_markdown(&n, &plan, &a, &runs, &headline, self.nights_dir()?.join(id));
        let chart_png = chart::render(
            &n.title,
            &format!("change in {} vs baseline", primary.name),
            n.variants
                .iter()
                .skip(1)
                .all(|v| v.v.primary.as_ref().is_none_or(|p| p.relative.is_some())),
            &chart_rows(&n, &primary),
        )?;
        let (report_id, chart_id) = self.save_report(&n, &plan, &report, &chart_png, &headline)?;
        // Checkouts go before the run says it's finished, so "reported" means tidied up.
        let _ = self.cleanup_checkouts(id);

        let n = self.update_night(id, |n| {
            n.report_md = Some(report.clone());
            n.report_result_id = Some(report_id);
            n.chart_result_id = Some(chart_id);
            stage(n, "analyse", false);
            n.state = if stopped {
                NightState::Stopped
            } else {
                NightState::Reported
            };
            n.finished_ms = Some(now_ms());
        })?;
        tracing::info!(night = %id, "{headline}");
        self.notify_night(&n, headline);
        Ok(())
    }

    fn save_report(
        &self,
        n: &NightRow,
        plan: &Plan,
        report: &str,
        chart_png: &[u8],
        headline: &str,
    ) -> Result<(String, String)> {
        let folder = Path::new(&n.folder);
        let eval = plan.evaluation.as_ref();
        let mut inputs = vec![ResultInput {
            path: format!(".styrman/nights/{}.yaml (locked)", n.name),
            sha256: Some(n.plan_sha256.clone()),
            bytes: Some(n.plan_yaml.len() as u64),
        }];
        if let (Some(e), Some(sha)) = (eval, &n.tasks_sha256) {
            inputs.push(ResultInput {
                path: e.tasks.clone(),
                sha256: Some(sha.clone()),
                bytes: n.tasks_text.as_ref().map(|t| t.len() as u64),
            });
        }
        let raw = self.nights_dir()?.join(&n.id).join("raw");
        for v in &n.variants {
            let p = raw.join(format!("{}.jsonl", file_safe(&v.v.name)));
            if let Ok((sha, bytes)) = super::results::hash_file(&p) {
                inputs.push(ResultInput {
                    path: p.to_string_lossy().into_owned(),
                    sha256: Some(sha),
                    bytes: Some(bytes),
                });
            }
        }
        let version = |mime: &str| ResultVersion {
            version: 0,
            sha256: String::new(),
            bytes: 0,
            mime: mime.into(),
            session: format!("night:{}", n.id),
            agent: "styrd".into(),
            session_title: Some(format!("Night run: {}", n.title)),
            machine: Self::host_name(),
            created_ms: now_ms(),
            caption: Some(headline.into()),
            command: eval.map(|e| e.command.clone()),
            guessed: false,
            inputs: inputs.clone(),
            code: n.variants[0].v.commit.as_ref().map(|c| CodeVersion {
                commit: c.clone(),
                branch: Some(n.variants[0].reference.clone()),
                dirty: false,
                diff_sha256: None,
            }),
        };
        let md = self.record_made_result(
            folder,
            &format!(".styrman/nights/{}.report.md", n.name),
            report.as_bytes(),
            version("text/markdown"),
        )?;
        let png = self.record_made_result(
            folder,
            &format!(".styrman/nights/{}.chart.png", n.name),
            chart_png,
            version("image/png"),
        )?;
        // Also next to the raw outputs, so the folder holds the whole package.
        let dir = self.nights_dir()?.join(&n.id);
        std::fs::write(dir.join("report.md"), report)?;
        std::fs::write(dir.join("chart.png"), chart_png)?;
        Ok((md.id, png.id))
    }

    fn notify_night(self: &Arc<Self>, n: &NightRow, body: String) {
        let note = Notification {
            title: match n.state {
                NightState::Failed => "Night run failed".into(),
                NightState::Stopped => "Night run stopped".into(),
                _ => "Night run done".into(),
            },
            body,
            session: None,
            category: Some("NIGHT"),
            collapse_id: Some(format!("night-{}", n.id)),
            request: Some(format!("night-{}", n.id)),
        };
        let d = self.clone();
        tokio::spawn(async move {
            d.push_to_devices(&note, false).await;
        });
    }

    /// Make a branch at the variant's commit in the night's repo. Never merges.
    pub fn night_apply(&self, id: &str, variant: &str) -> Result<String> {
        let n = self.night_by_id(id)?;
        if n.kind == NightKind::Explore {
            bail!(
                "night {} is an explore night: it has leads, not variants (apply one with POST /v1/nights/{}/leads/<n>/apply)",
                n.name,
                n.id
            );
        }
        if variant == BASELINE {
            bail!("the baseline has nothing to apply");
        }
        let v = n
            .variants
            .iter()
            .find(|v| v.v.name == variant)
            .with_context(|| format!("night {} has no variant {variant}", n.name))?;
        if let Some(why) = &v.v.disqualified {
            bail!("{variant} was disqualified ({why}); not applying it");
        }
        let commit = v.v.commit.clone().context("the night isn't locked")?;
        let folder = Path::new(&n.folder);
        let stem = format!("night/{}/{}", n.name, file_safe(variant));
        let mut branch = stem.clone();
        let mut k = 2;
        while git(
            folder,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/heads/{branch}"),
            ],
        )
        .is_ok()
        {
            branch = format!("{stem}-{k}");
            k += 1;
        }
        git(folder, &["branch", &branch, &commit])?;
        tracing::info!(night = %n.id, %branch, "night variant applied as a branch");
        Ok(branch)
    }
}

/// Why a variant is disqualified (the first protected file it changed), if it is.
fn freeze_reason(
    folder: &Path,
    base: &str,
    commit: &str,
    protected: &[String],
) -> Result<Option<String>> {
    for p in protected {
        let p = p.trim_end_matches('/');
        let tree = |c: &str| {
            git(
                folder,
                &["rev-parse", "--verify", "--quiet", &format!("{c}:{p}")],
            )
            .ok()
        };
        if tree(base) == tree(commit) {
            continue;
        }
        let changed = git(folder, &["diff", "--name-only", base, commit, "--", p])?;
        let file = changed.lines().next().unwrap_or(p).to_owned();
        return Ok(Some(format!("changed {file}")));
    }
    Ok(None)
}

fn chart_rows(n: &NightRow, primary: &stats::MetricDef) -> Vec<chart::Row> {
    n.variants
        .iter()
        .skip(1)
        .map(|v| {
            let rel = v.v.primary.as_ref().and_then(|p| p.relative);
            let scale = |x: f64| {
                v.v.primary.as_ref().map_or(x, |p| match p.relative {
                    Some(r) if p.delta != 0.0 => x * r / p.delta,
                    Some(_) => 0.0,
                    None => x,
                })
            };
            let note = match (&v.v.disqualified, &v.v.primary) {
                (Some(why), _) => format!("disqualified: {why}"),
                (None, Some(p)) => {
                    let failed: Vec<&str> =
                        v.v.guardrails
                            .iter()
                            .filter(|g| !g.ok)
                            .map(|g| g.metric.as_str())
                            .collect();
                    let guard = if failed.is_empty() {
                        String::new()
                    } else {
                        format!(", {} not within margin", failed.join(", "))
                    };
                    format!(
                        "{}: {}{guard}",
                        v.v.verdict.map_or("", |v| v.as_str()).replace('_', " "),
                        change_words(&primary.name, primary.lower_better, p.delta, rel)
                    )
                }
                (None, None) => "no results".into(),
            };
            chart::Row {
                label: v.v.name.clone(),
                value: v.v.primary.as_ref().map(|p| scale(p.delta)),
                low: v.v.primary.as_ref().map(|p| scale(p.ci_low)),
                high: v.v.primary.as_ref().map(|p| scale(p.ci_high)),
                verdict: v.v.verdict,
                note,
            }
        })
        .collect()
}

/// One line for the notification and the report's top.
fn headline(
    n: &NightRow,
    primary: &stats::MetricDef,
    a: &stats::Analysis,
    stopped: bool,
) -> String {
    let guard_names: Vec<&str> = n
        .variants
        .iter()
        .flat_map(|v| v.v.guardrails.iter().map(|g| g.metric.as_str()))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let best = n
        .variants
        .iter()
        .filter(|v| v.v.verdict == Some(Verdict::Better))
        .filter_map(|v| v.v.primary.as_ref().map(|p| (v, p)))
        .min_by(|a, b| {
            let k = |p: &styr_core::night::PrimaryStat| {
                let x = p.relative.unwrap_or(p.delta);
                if primary.lower_better { x } else { -x }
            };
            k(a.1).total_cmp(&k(b.1))
        });
    let prefix = if stopped {
        "Stopped early (partial): "
    } else {
        ""
    };
    if let Some((v, p)) = best {
        let mut s = format!(
            "{prefix}{} is {}",
            v.v.name,
            change_words(&primary.name, primary.lower_better, p.delta, p.relative)
        );
        if !guard_names.is_empty() {
            s.push_str(&format!(", {} within margin", guard_names.join(" and ")));
        }
        return s;
    }
    let dq = a
        .variants
        .iter()
        .filter(|v| v.verdict == Verdict::Disqualified)
        .count();
    let mut s = if stopped {
        format!("{prefix}no variant could be judged a win yet")
    } else {
        "No variant beat the baseline".to_string()
    };
    if dq > 0 {
        s.push_str(&format!(" ({dq} disqualified)"));
    }
    s
}

fn fmt_num(x: f64) -> String {
    if x == 0.0 {
        "0".into()
    } else if x.abs() >= 100.0 {
        format!("{x:+.1}")
    } else if x.abs() >= 1.0 {
        format!("{x:+.2}")
    } else {
        format!("{x:+.4}")
    }
}

fn report_markdown(
    n: &NightRow,
    plan: &Plan,
    a: &stats::Analysis,
    runs: &[RunRow],
    headline: &str,
    dir: PathBuf,
) -> String {
    use std::fmt::Write;
    let mut s = String::new();
    let metrics = plan.metrics.as_ref();
    let primary = metrics.map(|m| m.primary.name.as_str()).unwrap_or("?");
    let eval = plan.evaluation.as_ref();
    let _ = writeln!(s, "# {}\n", n.title);
    let _ = writeln!(s, "**{headline}.**\n");
    if let Some(g) = &plan.goal {
        let _ = writeln!(s, "Goal: {g}\n");
    }
    let state = match n.state {
        NightState::Analysing if n.error.is_some() => "stopped early, partial results",
        _ => "complete",
    };
    let _ = writeln!(
        s,
        "Night run `{}` ({}) on {}, in `{}`; {state}.",
        n.name, n.id, n.machine, n.folder
    );
    if let Some(e) = &n.error {
        let _ = writeln!(s, "{e}");
    }
    let _ = writeln!(s, "\n![Chart]({}.chart.png)\n", n.name);

    let _ = writeln!(s, "## Verdicts\n");
    let _ = writeln!(
        s,
        "| Variant | Commit | Verdict | Δ {primary} (95% CI) | Relative | p | Guardrails | Failed tasks | Paired tasks |"
    );
    let _ = writeln!(s, "|---|---|---|---|---|---|---|---|---|");
    for v in n.variants.iter().skip(1) {
        let o = a.variants.iter().find(|o| o.name == v.v.name);
        let commit = v.v.commit.as_deref().map_or("?", |c| &c[..c.len().min(10)]);
        let verdict = v.v.verdict.map_or("", |v| v.as_str()).replace('_', " ");
        let (d, rel) = match &v.v.primary {
            Some(p) => (
                format!(
                    "{} ({} to {})",
                    fmt_num(p.delta),
                    fmt_num(p.ci_low),
                    fmt_num(p.ci_high)
                ),
                p.relative
                    .map_or("–".into(), |r| format!("{:+.1}%", r * 100.0)),
            ),
            None => ("–".into(), "–".into()),
        };
        let p = o.and_then(|o| o.p).map_or("–".into(), |p| {
            format!(
                "{p:.4}{}",
                if o.is_some_and(|o| o.significant) {
                    " (Holm: yes)"
                } else {
                    ""
                }
            )
        });
        let g = if v.v.guardrails.is_empty() {
            "–".to_string()
        } else {
            v.v.guardrails
                .iter()
                .map(|g| format!("{} {}", g.metric, if g.ok { "ok" } else { "NOT ok" }))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let verdict = match &v.v.disqualified {
            Some(why) => format!("disqualified: {why}"),
            None => verdict,
        };
        let _ = writeln!(
            s,
            "| {} | `{commit}` | {verdict} | {d} | {rel} | {p} | {g} | {} | {} |",
            v.v.name,
            o.map_or(0, |o| o.failures),
            o.map_or(0, |o| o.paired_tasks),
        );
    }
    let _ = writeln!(
        s,
        "\nBaseline `{}` failed {} task(s).",
        n.variants[0].reference, a.baseline_failures
    );

    let any_guard = n.variants.iter().any(|v| !v.v.guardrails.is_empty());
    if any_guard {
        let _ = writeln!(s, "\n## Guardrails\n");
        let _ = writeln!(s, "| Variant | Metric | Δ (95% CI) | Margin | Not worse |");
        let _ = writeln!(s, "|---|---|---|---|---|");
        for v in n.variants.iter().skip(1) {
            for g in &v.v.guardrails {
                let _ = writeln!(
                    s,
                    "| {} | {} | {} ({} to {}) | {} | {} |",
                    v.v.name,
                    g.metric,
                    fmt_num(g.delta),
                    fmt_num(g.ci_low),
                    fmt_num(g.ci_high),
                    g.margin,
                    if g.ok { "yes" } else { "no" }
                );
            }
        }
    }

    if !a.flaky.is_empty() {
        let _ = writeln!(
            s,
            "\n## Flaky tasks (left out of the verdict)\n\n{} task(s) passed on some repeats and failed on others: {}.",
            a.flaky.len(),
            a.flaky
                .iter()
                .map(|t| format!("`{t}`"))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }

    let _ = writeln!(s, "\n## Outcomes\n");
    let _ = writeln!(s, "| Variant | ok | failed | crashed | timeout | missing |");
    let _ = writeln!(s, "|---|---|---|---|---|---|");
    for v in &n.variants {
        let c = |o: &str| {
            runs.iter()
                .filter(|r| r.variant == v.v.name && r.outcome == o)
                .count()
        };
        let _ = writeln!(
            s,
            "| {} | {} | {} | {} | {} | {} |",
            v.v.name,
            c("ok"),
            c("failed"),
            c("crashed"),
            c("timeout"),
            c("missing")
        );
    }

    let h = plan.holdout();
    let _ = writeln!(s, "\n## How it was judged\n");
    let _ = writeln!(
        s,
        "- Holdout: {} task(s) (fraction {}, seed {}); only these were run and judged.",
        n.holdout.len(),
        h.fraction,
        h.seed
    );
    let _ = writeln!(
        s,
        "- Repeats: {}, seeds {:?}; per-task timeout {}s. Missing, crashed and timed-out tasks are failures.",
        plan.repeats(),
        (1..=plan.repeats())
            .map(|r| plan.seed(r))
            .collect::<Vec<_>>(),
        plan.timeout().as_secs_f64()
    );
    let _ = writeln!(
        s,
        "- A failed task counts as the metric's `on_failure` value, else the worst value seen in this night."
    );
    let _ = writeln!(
        s,
        "- Paired by task (mean over repeats), Δ = variant − baseline; 95% percentile bootstrap CI, {} resamples, fixed seed {:#x}.",
        stats::RESAMPLES,
        stats::BOOT_SEED
    );
    let _ = writeln!(
        s,
        "- Better: the primary metric differs at α = {} after Holm's correction across {} variant(s), in the good direction, with every guardrail not worse (its CI's bad-side bound within the margin). Worse: significantly worse, or a guardrail's whole CI past the margin.",
        plan.alpha(),
        n.variants.len() - 1
    );

    let _ = writeln!(s, "\n## Provenance\n");
    let _ = writeln!(
        s,
        "- Plan: `.styrman/nights/{}.yaml`, sha256 `{}`",
        n.name, n.plan_sha256
    );
    if let (Some(e), Some(t)) = (eval, &n.tasks_sha256) {
        let _ = writeln!(s, "- Task set: `{}`, sha256 `{t}`", e.tasks);
    }
    let _ = writeln!(
        s,
        "- Holdout fingerprint: sha256 `{}`",
        sha256_hex(n.holdout.join("\n").as_bytes())
    );
    for v in &n.variants {
        let _ = writeln!(
            s,
            "- {}: `{}` at `{}`",
            v.v.name,
            v.reference,
            v.v.commit.as_deref().unwrap_or("?")
        );
    }
    if let Some(e) = eval {
        let _ = writeln!(s, "- Evaluation: `{}`", e.command);
        if !e.protected.is_empty() {
            let _ = writeln!(
                s,
                "- Protected: {}",
                e.protected
                    .iter()
                    .map(|p| format!("`{p}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
    }
    let raw = dir.join("raw");
    for v in &n.variants {
        let p = raw.join(format!("{}.jsonl", file_safe(&v.v.name)));
        if let Ok((sha, _)) = super::results::hash_file(&p) {
            let _ = writeln!(
                s,
                "- Raw output {}: `{}`, sha256 `{sha}`",
                v.v.name,
                p.display()
            );
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn sh(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn freeze_names_the_changed_protected_file() {
        let tmp = tempfile::tempdir().unwrap();
        let r = tmp.path();
        sh(r, &["init", "-q", "-b", "main"]);
        std::fs::create_dir_all(r.join("eval")).unwrap();
        std::fs::write(r.join("eval/score.py"), "x = 1\n").unwrap();
        std::fs::write(r.join("eval/run.py"), "y = 1\n").unwrap();
        std::fs::write(r.join("app.py"), "a = 1\n").unwrap();
        sh(r, &["add", "."]);
        sh(r, &["commit", "-qm", "base"]);
        let base = git(r, &["rev-parse", "HEAD"]).unwrap();
        // Changes only the app: fine.
        std::fs::write(r.join("app.py"), "a = 2\n").unwrap();
        sh(r, &["commit", "-qam", "app"]);
        let good = git(r, &["rev-parse", "HEAD"]).unwrap();
        // Changes the scorer: disqualified.
        std::fs::write(r.join("eval/score.py"), "x = 100\n").unwrap();
        sh(r, &["commit", "-qam", "cheat"]);
        let bad = git(r, &["rev-parse", "HEAD"]).unwrap();
        let protected = vec!["eval/".to_string()];
        assert_eq!(freeze_reason(r, &base, &good, &protected).unwrap(), None);
        assert_eq!(
            freeze_reason(r, &base, &bad, &protected)
                .unwrap()
                .as_deref(),
            Some("changed eval/score.py")
        );
        // A protected path that doesn't exist on either side is equal.
        assert_eq!(
            freeze_reason(r, &base, &bad, &["nope/".into()]).unwrap(),
            None
        );
        // Adding a protected path the baseline lacks counts as a change.
        std::fs::create_dir_all(r.join("data")).unwrap();
        std::fs::write(r.join("data/gold.csv"), "1\n").unwrap();
        sh(r, &["add", "."]);
        sh(r, &["commit", "-qm", "data"]);
        let added = git(r, &["rev-parse", "HEAD"]).unwrap();
        assert_eq!(
            freeze_reason(r, &base, &added, &["data".into()])
                .unwrap()
                .as_deref(),
            Some("changed data/gold.csv")
        );
    }

    #[test]
    fn words_for_changes() {
        assert_eq!(
            change_words("seconds", true, -9.4, Some(-0.23)),
            "23% faster"
        );
        assert_eq!(change_words("seconds", true, 1.0, Some(0.1)), "10% slower");
        assert_eq!(
            change_words("score", false, 0.1, Some(0.04)),
            "score 4% higher"
        );
        assert_eq!(change_words("score", false, 0.1, None), "score +0.100");
        assert_eq!(file_safe("t-1"), "t-1");
        assert!(file_safe("a/b c").starts_with("a_b_c-"));
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
    }

    #[tokio::test]
    async fn a_task_run_reports_ok_failures_crashes_and_timeouts() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let job = |command: &'static str, timeout: u64| Job {
            command,
            checkout: dir,
            work: dir,
            task: "t1",
            task_line: r#"{"id":"t1"}"#,
            repeat: 2,
            seed: 7,
            timeout: Duration::from_millis(timeout),
            night: "n",
            variant: "A",
        };
        let ok = run_task(
            job(r#"grep -q t1 {tasks} && echo '{"task":"t1","metrics":{"seconds":{seed}},"ok":true}' > {out}"#, 5000),
            &|| false,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(ok.outcome, "ok");
        assert_eq!(ok.metrics["seconds"], 7.0);
        let failed = run_task(
            job(r#"echo '{"task":"t1","ok":false}' > {out}"#, 5000),
            &|| false,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(failed.outcome, "failed");
        let crashed = run_task(job("echo boom; exit 3", 5000), &|| false)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(crashed.outcome, "crashed");
        assert!(crashed.log_tail.contains("boom"));
        assert!(crashed.raw.contains(r#""outcome":"crashed""#));
        let missing = run_task(job("true", 5000), &|| false)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(missing.outcome, "missing");
        let slow = run_task(job("sleep 5", 300), &|| false)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(slow.outcome, "timeout");
        assert!(slow.seconds < 3.0);
        let stopped = run_task(job("sleep 5", 5000), &|| true).await.unwrap();
        assert!(stopped.is_none());
    }
}
