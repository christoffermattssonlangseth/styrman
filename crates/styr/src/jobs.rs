//! `styr jobs`: recurring jobs (docs/jobs.md). Standing orders for an agent in
//! `.styrman/jobs.toml`, run by styrd on a schedule or when files land in a
//! folder; each run ends as a change to approve or discard.

use super::{ago, client};
use anyhow::{Result, bail};
use clap::Subcommand;
use std::path::PathBuf;
use styr_core::event::now_ms;
use styr_core::ipc::{Request, Response};
use styr_core::jobs::{
    CONFIG_PATH, JobChangeKind, JobInfo, JobOutcome, JobRun, JobsFilePending, JobsRequest,
    JobsResponse, RunTrigger, TEMPLATE, TriggerKind,
};

#[derive(Subcommand, Debug, PartialEq, Eq)]
pub(crate) enum JobsCmd {
    /// Check .styrman/jobs.toml and show when each job fires next.
    Check,
    /// Write a commented example .styrman/jobs.toml (if there's none).
    New,
    /// Run a job now.
    Run { name: String },
    /// Stop a job's schedule or watch until resumed.
    Pause { name: String },
    /// Start a paused job's schedule or watch again.
    Resume { name: String },
    /// The runs, newest first (of one job, or all of this repo's).
    History { name: Option<String> },
    /// A run: outcome, summary, diff stat and checks.
    Show { run: String },
    /// Fast-forward the base branch to a run (if checked out and clean), else keep its branch.
    Approve { run: String },
    /// Remove a run's worktree and branch.
    Discard { run: String },
    /// Accept this repo's new or changed .styrman/jobs.toml (shows what changed first).
    Accept {
        #[arg(long)]
        yes: bool,
    },
    /// Measure a run's branch again and rerun the checks (after it moved).
    Recheck { run: String },
}

fn call(req: JobsRequest) -> Result<JobsResponse> {
    let c = client().with_timeout(Some(std::time::Duration::from_secs(600)));
    match c.call(&Request::Jobs { jobs: req }) {
        Ok(Response::Jobs { jobs }) => Ok(jobs),
        Ok(Response::Error { message, .. }) => bail!("{message}"),
        Ok(other) => bail!("unexpected response: {other:?}"),
        Err(e) if e.is_not_running() => {
            bail!("{e}\nstart it with `styrd` (or load the launchd agent, see README)")
        }
        Err(e) => Err(e.into()),
    }
}

/// The repo's top folder, else the current folder.
fn repo() -> Result<PathBuf> {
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

/// "Wed 10 Dec 03:00", local.
fn local(ms: i64) -> String {
    let secs = ms.div_euclid(1000) as libc::time_t;
    let mut out = [0u8; 40];
    // SAFETY: localtime_r fills tm; strftime writes at most out.len() bytes.
    let len = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&secs, &mut tm).is_null() {
            return "-".into();
        }
        libc::strftime(
            out.as_mut_ptr().cast(),
            out.len(),
            c"%a %d %b %H:%M".as_ptr(),
            &tm,
        )
    };
    String::from_utf8_lossy(&out[..len]).into_owned()
}

fn outcome_word(r: &JobRun) -> String {
    let base = r.outcome.as_str().replace('_', " ");
    match (r.review, r.needs_review) {
        (Some(review), _) => format!("{base}, {}", review.as_str()),
        (None, true) => format!("{base}, waiting for review"),
        _ => base,
    }
}

pub(crate) fn job_line(j: &JobInfo, now: i64) -> String {
    let trigger = match j.trigger {
        TriggerKind::Schedule => j.schedule.clone().unwrap_or_default(),
        TriggerKind::Watch => format!(
            "watch {} (every {} min at most)",
            j.watch.as_deref().unwrap_or(""),
            j.min_gap_minutes.unwrap_or(30)
        ),
    };
    let state = if j.waiting_acceptance {
        "waiting for you to accept the file".to_owned()
    } else if !j.enabled {
        "disabled".to_owned()
    } else if j.paused {
        "paused".to_owned()
    } else {
        match j.next_run_ms {
            Some(t) => format!("next {}", local(t)),
            None => "watching".to_owned(),
        }
    };
    let last = match (j.last_outcome, j.last_run_ms) {
        (Some(o), Some(t)) => format!(", last {} {} ago", o.as_str().replace('_', " "), ago(now - t)),
        _ => String::new(),
    };
    format!(
        "{:<16} {:<7} {trigger} · {state}{last}",
        j.name,
        j.agent.as_str()
    )
}

pub(crate) fn run_line(r: &JobRun, now: i64) -> String {
    let id: String = r.id.chars().take(10).collect();
    let mut s = format!(
        "{id}  {:<16} {} ago  {}",
        r.job,
        ago(now - r.started_ms),
        outcome_word(r)
    );
    if r.commits > 0 {
        s.push_str(&format!(
            "  ({} commit{}, +{} -{})",
            r.commits,
            if r.commits == 1 { "" } else { "s" },
            r.insertions,
            r.deletions
        ));
    }
    if let Some(reason) = &r.reason {
        s.push_str(&format!("\n            {reason}"));
    }
    s
}

pub(crate) fn run(cmd: Option<JobsCmd>) -> Result<()> {
    let here = || repo().map(|r| r.to_string_lossy().into_owned());
    let now = now_ms();
    match cmd {
        None => {
            let JobsResponse::List {
                jobs,
                runs,
                errors,
                pending,
            } = call(JobsRequest::List { repo: here()? })?
            else {
                bail!("unexpected response");
            };
            for e in &errors {
                println!("✗ {}", e.message);
            }
            for p in &pending {
                print!("{}", pending_text(p));
                println!("Nothing in it runs until it's accepted: `styr jobs accept`.\n");
            }
            if jobs.is_empty() && errors.is_empty() {
                println!("No jobs here. `styr jobs new` writes an example {CONFIG_PATH}.");
                return Ok(());
            }
            for j in &jobs {
                println!("{}", job_line(j, now));
                if let Some(reason) = runs
                    .iter()
                    .find(|r| {
                        r.repo == j.repo && r.job == j.name && r.trigger != RunTrigger::Manual
                    })
                    .and_then(|r| r.reason.as_deref())
                    .filter(|reason| reason.starts_with("skipped: daily limit reached"))
                {
                    println!("  {reason}");
                }
            }
            let waiting: Vec<&JobRun> = runs.iter().filter(|r| r.needs_review).collect();
            if !waiting.is_empty() {
                println!("\nWaiting for review (`styr jobs show <run>`, then approve or discard):");
                for r in waiting {
                    println!("  {}", run_line(r, now));
                }
            }
        }
        Some(JobsCmd::New) => {
            let path = repo()?.join(CONFIG_PATH);
            if path.exists() {
                bail!("{} already exists", path.display());
            }
            std::fs::create_dir_all(path.parent().expect("has a folder"))?;
            std::fs::write(&path, TEMPLATE)?;
            println!("Wrote {}", path.display());
            // Written here, by you: accepted as it is.
            if let Err(e) = call(JobsRequest::Accept {
                repo: here()?,
                sha256: None,
            }) {
                println!("(Couldn't mark it accepted: {e:#}. Run `styr jobs accept` once styrd is up.)");
            }
            println!("Edit it (the example job is disabled), then `styr jobs check`.");
        }
        Some(JobsCmd::Check) => {
            let JobsResponse::Check { jobs } = call(JobsRequest::Check { repo: here()? })? else {
                bail!("unexpected response");
            };
            println!("✓ {CONFIG_PATH}: {} job{}", jobs.len(), if jobs.len() == 1 { "" } else { "s" });
            for j in jobs {
                let off = if j.enabled { "" } else { " (disabled)" };
                println!("  {} ({}): {}{off}", j.name, j.agent.as_str(), j.trigger);
                for t in j.next {
                    println!("      {}", local(t));
                }
            }
        }
        Some(JobsCmd::Run { name }) => {
            let JobsResponse::Run { run } = call(JobsRequest::Run { repo: here()?, name })? else {
                bail!("unexpected response");
            };
            match run.outcome {
                JobOutcome::Running => println!(
                    "Started {} ({}) on branch {}; it shows in the app as \"job · {}\".",
                    run.id,
                    run.agent.as_str(),
                    run.branch.as_deref().unwrap_or("?"),
                    run.job
                ),
                _ => println!("{}", run_line(&run, now)),
            }
        }
        Some(JobsCmd::Pause { name }) => pause(here()?, name, true)?,
        Some(JobsCmd::Resume { name }) => pause(here()?, name, false)?,
        Some(JobsCmd::History { name }) => {
            let JobsResponse::List { runs, .. } = call(JobsRequest::History { repo: here()?, name })?
            else {
                bail!("unexpected response");
            };
            if runs.is_empty() {
                println!("No runs yet.");
            }
            for r in runs {
                println!("{}", run_line(&r, now));
            }
        }
        Some(JobsCmd::Show { run }) => {
            let JobsResponse::Show { run, stat } = call(JobsRequest::Show { run })? else {
                bail!("unexpected response");
            };
            print!("{}", show_text(&run, stat.as_deref(), now));
        }
        Some(JobsCmd::Approve { run }) => review(JobsRequest::Approve { run })?,
        Some(JobsCmd::Discard { run }) => review(JobsRequest::Discard { run })?,
        Some(JobsCmd::Recheck { run }) => review(JobsRequest::Recheck { run })?,
        Some(JobsCmd::Accept { yes }) => {
            super::forms::require_accept_terminal("jobs")?;
            let repo = here()?;
            let JobsResponse::List { pending, errors, .. } =
                call(JobsRequest::List { repo: repo.clone() })?
            else {
                bail!("unexpected response");
            };
            if let Some(e) = errors.first() {
                bail!("{}", e.message);
            }
            let Some(p) = pending.into_iter().next() else {
                println!("Nothing to accept: {CONFIG_PATH} is accepted as it is (or there's none).");
                return Ok(());
            };
            print!("{}", super::forms::terminal_safe(&pending_text(&p)));
            if !super::forms::confirm_accept(yes)? {
                println!("Not accepted.");
                return Ok(());
            }
            // Exactly the version just shown.
            let JobsResponse::Accepted { message } = call(JobsRequest::Accept {
                repo,
                sha256: Some(p.sha256),
            })?
            else {
                bail!("unexpected response");
            };
            println!("{message}");
        }
    }
    Ok(())
}

fn pause(repo: String, name: String, paused: bool) -> Result<()> {
    call(JobsRequest::Pause {
        repo,
        name: name.clone(),
        paused,
    })?;
    println!("{name} {}", if paused { "paused" } else { "resumed" });
    Ok(())
}

fn review(req: JobsRequest) -> Result<()> {
    let JobsResponse::Reviewed { message, .. } = call(req)? else {
        bail!("unexpected response");
    };
    println!("{message}");
    Ok(())
}

/// A jobs file waiting to be accepted: what's in it or what changed.
pub(crate) fn pending_text(p: &JobsFilePending) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "! {CONFIG_PATH} in {} is {}:",
        p.repo_name,
        if p.first { "new" } else { "changed since it was accepted" }
    );
    for c in &p.changes {
        let kind = match c.kind {
            JobChangeKind::Added => "new job",
            JobChangeKind::Removed => "removed",
            JobChangeKind::Changed => "changed",
        };
        let _ = writeln!(out, "  {} ({kind})", c.job);
        for d in &c.details {
            let _ = writeln!(out, "      {d}");
        }
        if let Some(diff) = &c.prompt_diff {
            let _ = writeln!(out, "      prompt:");
            for l in diff.lines() {
                let _ = writeln!(out, "        {l}");
            }
        }
    }
    if p.changes.is_empty() {
        let _ = writeln!(out, "  (no job changed; only comments or layout)");
    }
    out
}

pub(crate) fn show_text(r: &JobRun, stat: Option<&str>, now: i64) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let _ = writeln!(out, "{} · job {} in {} ({})", r.id, r.job, r.repo_name, r.agent.as_str());
    let _ = writeln!(
        out,
        "{} · started {} ago ({}){}",
        outcome_word(r),
        ago(now - r.started_ms),
        r.trigger.as_str(),
        r.finished_ms
            .map(|f| format!(", took {}", ago(f - r.started_ms)))
            .unwrap_or_default()
    );
    if let Some(reason) = &r.reason {
        let _ = writeln!(out, "why: {reason}");
    }
    if let (Some(b), Some(base)) = (&r.branch, &r.base) {
        let _ = writeln!(out, "branch {b} (from {base}), {} commit(s)", r.commits);
    }
    if let Some(c) = &r.checks {
        let mark = if c.state == styr_core::checks::ChecksState::Passed { "✓" } else { "✗" };
        let _ = writeln!(out, "checks: {mark} {}", c.summary);
    }
    if !r.new_files.is_empty() {
        let _ = writeln!(out, "new files: {}", r.new_files.join(", "));
    }
    if let Some(s) = &r.summary {
        let _ = writeln!(out, "\n{}", s.trim());
    }
    if let Some(stat) = stat.filter(|s| !s.is_empty()) {
        let _ = writeln!(out, "\n{stat}");
    }
    if r.needs_review {
        let id: String = r.id.chars().take(10).collect();
        let _ = writeln!(out, "\n`styr jobs approve {id}` or `styr jobs discard {id}`");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use styr_core::ids::AgentKind;
    use styr_core::jobs::{JobChecks, RunTrigger};

    fn run() -> JobRun {
        JobRun {
            id: "01JABCDEFGHJKMNPQRSTVWXYZ0".into(),
            repo: "/r/harbor".into(),
            repo_name: "harbor".into(),
            job: "deps".into(),
            agent: AgentKind::Claude,
            trigger: RunTrigger::Schedule,
            outcome: JobOutcome::Ready,
            review: None,
            needs_review: true,
            reason: None,
            started_ms: 0,
            finished_ms: Some(600_000),
            session: None,
            branch: Some("styrman/job-deps-20261209-0300".into()),
            base: Some("main".into()),
            base_commit: None,
            commits: 2,
            files_changed: 2,
            insertions: 10,
            deletions: 3,
            summary: Some("Updated two crates.".into()),
            checks: Some(JobChecks {
                state: styr_core::checks::ChecksState::Passed,
                summary: "12 tests pass · 4 s".into(),
            }),
            new_files: vec![],
            waiting: None,
        }
    }

    #[test]
    fn a_run_reads_well() {
        let r = run();
        let line = run_line(&r, 3_600_000);
        assert_eq!(line, "01JABCDEFG  deps             1h ago  ready, waiting for review  (2 commits, +10 -3)");
        let text = show_text(&r, Some(" a | 2 +-"), 3_600_000);
        assert!(text.contains("ready, waiting for review · started 1h ago (schedule), took 10m"), "{text}");
        assert!(text.contains("checks: ✓ 12 tests pass · 4 s"));
        assert!(text.contains("branch styrman/job-deps-20261209-0300 (from main), 2 commit(s)"));
        assert!(text.contains("`styr jobs approve 01JABCDEFG`"));
    }
}
