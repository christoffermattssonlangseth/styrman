//! `styr night`: overnight experiments (docs/night-runs.md). Confirm nights compare
//! given variants and give a verdict; explore nights send agents to try things and
//! leave a notebook of leads (exploratory, never a win). Write a plan, check it,
//! lock and start it, then read the morning's report or notebook and act on it.

use super::{ago, client};
use anyhow::{Context, Result, bail};
use clap::Subcommand;
use std::path::{Path, PathBuf};
use styr_core::event::now_ms;
use styr_core::ipc::{Request, Response};
use styr_core::night::{
    LeadAction, NightDetail, NightKind, NightRequest, NightResponse, NightSummary, plan_template,
};
use styr_core::nightshift::ShiftRequest;
use styr_core::size::TaskSize;

#[derive(Subcommand, Debug, PartialEq, Eq)]
pub(crate) enum NightCmd {
    /// Write a plan to fill in: .styrman/nights/<name>.yaml.
    New {
        name: String,
        /// An explore plan: agents try a direction (or ideas) overnight.
        #[arg(long, conflicts_with = "confirm")]
        explore: bool,
        /// A confirm plan (the default).
        #[arg(long)]
        confirm: bool,
    },
    /// Check a plan and try its evaluation on 3 tasks.
    Check { name: String },
    /// Lock a plan: its text, tasks and commits are fixed for the run.
    Lock { name: String },
    /// Lock (if needed) and start a night, now or at a time.
    Start {
        name: String,
        /// Start at this time today (or tomorrow if it has passed), e.g. 18:00.
        #[arg(long)]
        at: Option<String>,
    },
    /// This folder's nights, or one night in detail.
    Status { id: Option<String> },
    /// Stop a night; it ends with a partial report.
    Stop { id: String },
    /// Print a night's report (Markdown).
    Report { id: String },
    /// Confirm night: make a branch with a variant's change (never merges).
    /// Explore night: apply a lead by its number, as an own branch is applied
    /// (fast-forward only onto a clean checked-out base; failing checks stop the
    /// first try).
    Apply { id: String, variant: String },
    /// Explore night: write a draft confirm plan for a lead ("Confirm tonight").
    /// It isn't locked or started.
    Confirm { id: String, lead: u32 },
    /// Explore night: discard a lead's branch and worktree (`--dead-end` for a
    /// dead end's number).
    Discard {
        id: String,
        lead: u32,
        #[arg(long)]
        dead_end: bool,
    },
    /// Night shift: goals the Lead finishes at night when the week has room.
    Shift {
        #[command(subcommand)]
        action: Option<ShiftCmd>,
    },
}

#[derive(Subcommand, Debug, PartialEq, Eq)]
pub(crate) enum ShiftCmd {
    /// Add a goal to the end of the list.
    Add {
        text: String,
        #[arg(long, default_value = "medium")]
        size: TaskSize,
        /// Dollar cap for this goal (default: the goal size's).
        #[arg(long, value_parser = super::dollar_cents)]
        limit: Option<i64>,
    },
    /// Show the list, and why nothing is starting.
    List,
    /// Put a queued goal at this place (1 is next).
    Move { id: String, position: usize },
    Remove { id: String },
    /// Turn the night shift on (off until you do).
    On {
        /// Goals start from this local time (23:00 at first).
        #[arg(long)]
        from: Option<String>,
        /// Everything stops at this time (07:00 at first).
        #[arg(long)]
        until: Option<String>,
    },
    /// Start no more goals.
    Off,
    /// You've looked at the finished goals.
    Seen,
    /// The Lead: this goal is finished.
    Done {
        id: String,
        report: String,
        /// The reviewer's session id (the other agent family).
        #[arg(long)]
        review: Option<String>,
        /// The finished checkout, checked with `styr checks run` (default: here).
        #[arg(long)]
        checkout: Option<PathBuf>,
    },
    /// The Lead: this goal couldn't be finished.
    Failed { id: String, report: String },
}

fn shift(action: Option<ShiftCmd>) -> Result<()> {
    let shift = match action.unwrap_or(ShiftCmd::List) {
        ShiftCmd::Add { text, size, limit } => ShiftRequest::Add {
            text,
            size,
            limit_cents: limit,
        },
        ShiftCmd::List => ShiftRequest::List,
        ShiftCmd::Move { id, position } => ShiftRequest::Move { id, position },
        ShiftCmd::Remove { id } => ShiftRequest::Remove { id },
        ShiftCmd::On { from, until } => ShiftRequest::On { from, until },
        ShiftCmd::Off => ShiftRequest::Off,
        ShiftCmd::Seen => ShiftRequest::Seen,
        ShiftCmd::Done {
            id,
            report,
            review,
            checkout,
        } => ShiftRequest::Done {
            id,
            report,
            checkout: match checkout {
                Some(path) => std::path::absolute(path)?,
                None => std::env::current_dir()?,
            }
            .to_str()
            .map(str::to_owned),
            review,
        },
        ShiftCmd::Failed { id, report } => ShiftRequest::Failed { id, report },
    };
    let request = Request::NightShift {
        shift,
        launch_id: super::launch_id(),
    };
    let status = match client()
        .with_timeout(Some(std::time::Duration::from_secs(30)))
        .call(&request)?
    {
        Response::NightShift { shift } => shift,
        Response::Error { message, .. } => bail!("{message}"),
        other => bail!("unexpected response: {other:?}"),
    };
    let s = &status.settings;
    println!(
        "Night shift {} · {} to {}",
        if s.enabled { "on" } else { "off" },
        s.from,
        s.until
    );
    for g in &status.goals {
        let first = g.text.lines().next().unwrap_or_default();
        println!("  {}  {:<8} {first}", g.id, g.state.word());
        if let Some(report) = &g.report {
            println!("      {report}");
        }
    }
    if let Some(why) = &status.waiting {
        println!("Nothing starts now: {why}.");
    }
    Ok(())
}

fn call(req: NightRequest, wait: bool) -> Result<NightResponse> {
    let c = if wait {
        client().with_timeout(None)
    } else {
        client().with_timeout(Some(std::time::Duration::from_secs(30)))
    };
    match c.call(&Request::Night {
        night: req,
        folder: std::env::current_dir().ok(),
    }) {
        Ok(Response::Night { night }) => Ok(night),
        Ok(Response::Error { message, .. }) => bail!("{message}"),
        Ok(other) => bail!("unexpected response: {other:?}"),
        Err(e) if e.is_not_running() => {
            bail!("{e}\nstart it with `styrd` (or load the launchd agent, see README)")
        }
        Err(e) => Err(e.into()),
    }
}

/// The repo's top folder (plans live there), else the current folder.
fn folder() -> Result<PathBuf> {
    let cwd = std::env::current_dir()?;
    let top = std::process::Command::new("git")
        .arg("-C")
        .arg(&cwd)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| PathBuf::from(String::from_utf8_lossy(&o.stdout).trim()));
    Ok(top.unwrap_or(cwd))
}

/// The first local `hh:mm` after now, in ms.
fn next_local(at: &str) -> Result<i64> {
    let (h, m) = at
        .trim()
        .split_once(':')
        .with_context(|| format!("expected a time like 18:00, got {at:?}"))?;
    let (h, m): (i32, i32) = (h.parse()?, m.parse()?);
    if !(0..24).contains(&h) || !(0..60).contains(&m) {
        bail!("no such time {at:?}");
    }
    let now = now_ms();
    let secs = (now / 1000) as libc::time_t;
    // SAFETY: localtime_r/mktime only touch the structs passed in.
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&secs, &mut tm);
        tm.tm_hour = h;
        tm.tm_min = m;
        tm.tm_sec = 0;
        tm.tm_isdst = -1;
        let mut t = libc::mktime(&mut tm) as i64 * 1000;
        if t <= now {
            tm.tm_mday += 1;
            tm.tm_isdst = -1;
            t = libc::mktime(&mut tm) as i64 * 1000;
        }
        Ok(t)
    }
}

fn clock(ms: i64) -> String {
    let secs = (ms / 1000) as libc::time_t;
    // SAFETY: as above.
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&secs, &mut tm);
        format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
    }
}

fn line(s: &NightSummary) -> String {
    let when = match (s.finished_ms, s.started_ms, s.start_at_ms) {
        (Some(f), _, _) => format!("finished {} ago", ago(now_ms() - f)),
        (None, Some(st), _) => format!("started {} ago", ago(now_ms() - st)),
        (None, None, Some(at)) if at > now_ms() => format!("starts at {}", clock(at)),
        _ => String::new(),
    };
    format!(
        "{}  {}  {}  {}  {when}",
        s.id,
        s.name,
        s.state.as_str(),
        s.title
    )
}

fn print_detail(d: &NightDetail) {
    let s = &d.summary;
    println!("{}  ({})", s.title, s.name);
    println!("{}  {}  {}", s.id, s.state.as_str(), s.folder);
    if let Some(sha) = &s.plan_sha256 {
        println!("plan sha256 {}", &sha[..sha.len().min(16)]);
    }
    if let Some(at) = s.start_at_ms {
        let stop = s
            .stop_at_ms
            .map(|t| format!(", stops at {}", clock(t)))
            .unwrap_or_default();
        println!("start {}{stop}", clock(at));
    }
    println!(
        "{} task(s) judged, {} flaky",
        s.holdout_tasks, s.flaky_tasks
    );
    for v in &s.variants {
        let commit = v.commit.as_deref().map_or("", |c| &c[..c.len().min(8)]);
        let verdict = v
            .verdict
            .map(|v| format!("  {}", v.as_str().replace('_', " ")))
            .unwrap_or_default();
        let primary = v
            .primary
            .as_ref()
            .map(|p| {
                let rel = p
                    .relative
                    .map(|r| format!(" ({:+.1}%)", r * 100.0))
                    .unwrap_or_default();
                format!(
                    "  Δ{} {:+.4}{rel} [{:+.4}, {:+.4}]",
                    p.metric, p.delta, p.ci_low, p.ci_high
                )
            })
            .unwrap_or_default();
        let why = v
            .disqualified
            .as_ref()
            .map(|w| format!("  ({w})"))
            .unwrap_or_default();
        println!(
            "  {:<12} {commit:<8} {:<13} {}/{}{verdict}{primary}{why}",
            v.name, v.state, v.tasks_done, v.tasks_total
        );
        for g in &v.guardrails {
            println!(
                "  {:<12} guardrail {} {:+.4} [{:+.4}, {:+.4}] margin {}: {}",
                "",
                g.metric,
                g.delta,
                g.ci_low,
                g.ci_high,
                g.margin,
                if g.ok { "not worse" } else { "NOT ok" }
            );
        }
    }
    if let Some(e) = &s.error {
        println!("{e}");
    }
    print_explore(s);
    if let Some(r) = &s.report_result_id {
        let what = if s.kind == NightKind::Explore {
            "notebook"
        } else {
            "report"
        };
        println!("{what}: `styr night report {}` (result {r})", s.id);
    }
}

/// An explore night's attempts and notebook.
fn print_explore(s: &NightSummary) {
    for a in &s.attempts {
        let idea = a
            .idea_number
            .map(|n| format!(" (idea {n})"))
            .unwrap_or_default();
        let outcome = a
            .outcome
            .as_deref()
            .map(|o| format!("  {}", o.replace('_', " ")))
            .unwrap_or_default();
        let note = a
            .note
            .as_deref()
            .map(|n| format!("  ({n})"))
            .unwrap_or_default();
        println!(
            "  {:>2}. {:<7} {:<8} {:>3.0}%  {}{idea}{outcome}{note}",
            a.index + 1,
            a.agent.as_str(),
            a.state,
            a.progress * 100.0,
            a.title
        );
    }
    let Some(nb) = &s.notebook else { return };
    println!("{} (exploratory)", nb.headline);
    for (k, l) in nb.leads.iter().enumerate() {
        let review = l
            .review
            .as_deref()
            .map(|r| format!("  [{r}]"))
            .unwrap_or_default();
        println!("  lead {}: {}{review}", k + 1, l.title);
        println!("      {}", l.evidence);
        if let Some(b) = &l.branch {
            println!("      branch {b}");
        }
    }
    for (k, d) in nb.dead_ends.iter().enumerate() {
        println!("  dead end {}: {}: {}", k + 1, d.title, d.why);
    }
    for r in &nb.refused {
        println!("  refused: {} ({})", r.action, r.why);
    }
    if !nb.leads.is_empty() {
        println!(
            "Act on a lead: `styr night confirm {id} <lead>`, `styr night apply {id} <lead>`, `styr night discard {id} <lead>`",
            id = s.id
        );
    }
}

fn detail_of(r: NightResponse) -> Result<NightDetail> {
    match r {
        NightResponse::Detail { detail } => Ok(*detail),
        other => bail!("unexpected response: {other:?}"),
    }
}

pub(crate) fn write_plan(folder: &Path, name: &str, kind: NightKind) -> Result<PathBuf> {
    let dir = folder.join(".styrman").join("nights");
    let path = dir.join(format!("{name}.yaml"));
    if name.is_empty()
        || name.starts_with('.')
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        bail!("{name:?} isn't a plan name (letters, digits, - and _)");
    }
    if path.exists() {
        bail!("{} already exists", path.display());
    }
    std::fs::create_dir_all(&dir)?;
    std::fs::write(&path, plan_template(kind, name))?;
    Ok(path)
}

pub(crate) fn run(cmd: NightCmd) -> Result<()> {
    let here = || folder().map(|f| f.to_string_lossy().into_owned());
    match cmd {
        NightCmd::Shift { action } => shift(action)?,
        NightCmd::New { name, explore, .. } => {
            let kind = if explore {
                NightKind::Explore
            } else {
                NightKind::Confirm
            };
            let path = write_plan(&folder()?, &name, kind)?;
            println!("Wrote {}", path.display());
            println!("Fill it in, then `styr night check {name}`.");
        }
        NightCmd::Check { name } => {
            println!("Checking {name}…");
            let NightResponse::Check { check } = call(
                NightRequest::Check {
                    folder: here()?,
                    name,
                },
                true,
            )?
            else {
                bail!("unexpected response");
            };
            if check.kind == NightKind::Explore {
                println!(
                    "explore night from {}; plan sha256 {}",
                    check.baseline,
                    &check.plan_sha256[..16]
                );
            } else {
                println!(
                    "{} night, baseline {}, variants {}",
                    check.kind.as_str(),
                    check.baseline,
                    check.variants.join(", ")
                );
                println!(
                    "{} task(s), {} judged; plan sha256 {}",
                    check.tasks,
                    check.holdout_tasks,
                    &check.plan_sha256[..16]
                );
            }
            for t in &check.dry_run {
                let m: Vec<String> = t.metrics.iter().map(|(k, v)| format!("{k}={v}")).collect();
                println!(
                    "  dry run {}: {} in {:.1}s  {}",
                    t.task,
                    t.outcome,
                    t.seconds,
                    m.join(" ")
                );
                if let Some(o) = &t.output {
                    for l in o
                        .lines()
                        .rev()
                        .take(8)
                        .collect::<Vec<_>>()
                        .into_iter()
                        .rev()
                    {
                        println!("    | {l}");
                    }
                }
            }
            for n in &check.notes {
                println!("note: {n}");
            }
            if check.problems.is_empty() {
                println!(
                    "Looks good. Start it with `styr night start {}`.",
                    check.name
                );
            } else {
                for p in &check.problems {
                    println!("problem: {p}");
                }
                bail!("{} problem(s) to fix first", check.problems.len());
            }
        }
        NightCmd::Lock { name } => {
            let d = detail_of(call(
                NightRequest::Lock {
                    folder: Some(here()?),
                    name_or_id: name,
                },
                false,
            )?)?;
            println!("Locked.");
            print_detail(&d);
        }
        NightCmd::Start { name, at } => {
            let at_ms = at.as_deref().map(next_local).transpose()?;
            let d = detail_of(call(
                NightRequest::Start {
                    folder: Some(here()?),
                    name_or_id: name,
                    at_ms,
                    launch_id: super::launch_id(),
                },
                false,
            )?)?;
            println!(
                "Started. Follow it with `styr night status {}`.",
                d.summary.id
            );
            print_detail(&d);
        }
        NightCmd::Status { id: None } => {
            let NightResponse::List { nights } = call(
                NightRequest::List {
                    folder: Some(here()?),
                },
                false,
            )?
            else {
                bail!("unexpected response");
            };
            if nights.is_empty() {
                println!("No nights in this folder yet. Make a plan with `styr night new <name>`.");
            }
            for n in &nights {
                println!("{}", line(n));
            }
        }
        NightCmd::Status { id: Some(id) } => {
            print_detail(&detail_of(call(NightRequest::Get { id }, false)?)?);
        }
        NightCmd::Stop { id } => {
            let d = detail_of(call(NightRequest::Stop { id }, false)?)?;
            print_detail(&d);
        }
        NightCmd::Report { id } => {
            let NightResponse::Report { markdown, .. } = call(NightRequest::Report { id }, false)?
            else {
                bail!("unexpected response");
            };
            print!("{markdown}");
        }
        NightCmd::Apply { id, variant } => match call(NightRequest::Apply { id, variant }, true)? {
            NightResponse::Applied { branch } => {
                println!("Made branch {branch}. Run styr review {branch}, then merge it yourself if you want it.");
            }
            NightResponse::Lead { result } => println!("{}", result.message),
            other => bail!("unexpected response: {other:?}"),
        },
        NightCmd::Confirm { id, lead } => {
            let lead = lead.checked_sub(1).context("leads are numbered from 1")?;
            let NightResponse::Confirmed { draft } =
                call(NightRequest::Confirm { id, lead }, false)?
            else {
                bail!("unexpected response");
            };
            println!("Wrote a draft confirm plan: {}", draft.path);
            println!(
                "It isn't locked or started. Fill in its evaluation, then `styr night check {}`.",
                draft.name
            );
        }
        NightCmd::Discard { id, lead, dead_end } => {
            let lead = lead.checked_sub(1).context("numbers start at 1")?;
            let NightResponse::Lead { result } = call(
                NightRequest::Lead {
                    id,
                    lead,
                    action: LeadAction::Discard,
                    dead_end,
                },
                true,
            )?
            else {
                bail!("unexpected response");
            };
            println!("{}", result.message);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_writes_a_plan_once() {
        let tmp = tempfile::tempdir().unwrap();
        let p = write_plan(tmp.path(), "faster", NightKind::Confirm).unwrap();
        assert!(p.ends_with(".styrman/nights/faster.yaml"));
        assert!(
            std::fs::read_to_string(&p)
                .unwrap()
                .contains("kind: confirm")
        );
        assert!(write_plan(tmp.path(), "faster", NightKind::Confirm).is_err());
        assert!(write_plan(tmp.path(), "../x", NightKind::Confirm).is_err());
    }

    #[test]
    fn times() {
        let t = next_local("07:30").unwrap();
        assert!(t > now_ms() && t < now_ms() + 25 * 3600 * 1000);
        assert_eq!(clock(t), "07:30");
        assert!(next_local("24:00").is_err());
    }
}
