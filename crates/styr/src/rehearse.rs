//! `styr rehearse`: combine a batch of branches on a temporary checkout of the
//! base and run the base's checks there once, before anyone merges for real.

use anyhow::{Result, bail};
use styr_core::checks::{ChecksRun, ChecksState};
use styr_core::ipc::{Request, Response};

pub fn run(
    items: Vec<String>,
    base: Option<String>,
    dir: Option<std::path::PathBuf>,
    status: Option<String>,
) -> Result<()> {
    let request = if let Some(run) = status {
        Request::RehearsalStatus {
            run,
            launch_id: std::env::var("STYR_LAUNCH_ID").ok(),
        }
    } else {
        let folder = match dir {
            Some(d) => {
                std::fs::canonicalize(&d).map_err(|e| anyhow::anyhow!("{}: {e}", d.display()))?
            }
            None => std::env::current_dir()?,
        };
        println!("Rehearsing… (Ctrl-C stops waiting, not the rehearsal)");
        Request::Rehearse {
            folder,
            base,
            items,
            launch_id: std::env::var("STYR_LAUNCH_ID")
                .ok()
                .filter(|s| !s.is_empty()),
        }
    };
    let run = match crate::call_with_timeout(request, None)? {
        Response::Rehearsal { run } => run,
        other => bail!("unexpected response: {other:?}"),
    };
    println!("{}", run.output);
    println!();
    for line in card(&run) {
        println!("{line}");
    }
    if !holds(&run) {
        std::process::exit(1);
    }
    Ok(())
}

/// The verdict passed and nothing has moved since.
fn holds(run: &ChecksRun) -> bool {
    run.brief.state == ChecksState::Passed
        && run.rehearsal.as_ref().is_some_and(|r| r.expired.is_none())
}

/// The result card: verdict, exact combination, what didn't run, where the output is.
fn card(run: &ChecksRun) -> Vec<String> {
    let b = &run.brief;
    let mark = match b.state {
        ChecksState::Passed => "✓",
        ChecksState::Running => "…",
        _ => "✗",
    };
    let took = b
        .duration_ms
        .map(|ms| format!(" · {}s", (ms + 500) / 1000))
        .unwrap_or_default();
    let mut out = vec![format!("{mark} {}{took}", b.summary)];
    let Some(r) = &run.rehearsal else {
        return out;
    };
    let names: Vec<String> = r
        .items
        .iter()
        .map(|i| format!("{}@{}", i.name, &i.commit[..i.commit.len().min(9)]))
        .collect();
    out.push(format!(
        "  Combination: {}@{} + {}",
        r.base.name,
        &r.base.commit[..r.base.commit.len().min(9)],
        names.join(" + ")
    ));
    if let Some(c) = &r.conflict {
        let what = match (&c.files[..], &c.message) {
            ([], Some(m)) => m.clone(),
            (files, _) => files.join(", "),
        };
        out.push(format!("  First conflict: {} ({what})", c.item));
    }
    if !r.not_run.is_empty() {
        out.push(format!("  Couldn't run: {}", r.not_run.join(", ")));
    }
    match &r.expired {
        Some(why) => out.push(format!("  Expired: {why}; rehearse again before merging")),
        None if b.state == ChecksState::Passed => {
            out.push("  Still current: no branch has moved".into())
        }
        None => {}
    }
    if let Some(log) = &r.log {
        out.push(format!("  Output: {}", log.display()));
    }
    out.push(format!(
        "  Run: {} (styr rehearse --status {})",
        b.run, b.run
    ));
    out
}
