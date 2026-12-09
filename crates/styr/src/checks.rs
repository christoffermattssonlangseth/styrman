//! `styr checks`: what Styrman runs after an agent's turn changes this repository
//! ("Done, checked"), run it now, or turn it on and off.

use anyhow::{Result, bail};
use clap::Subcommand;
use styr_core::checks::{ChecksAction, ChecksReport, ChecksRun, ChecksState, PlanSource};
use styr_core::ipc::{Request, Response};

#[derive(Subcommand)]
pub enum ChecksCmd {
    /// Run them now and print the result (exit status 1 when they fail).
    Run,
    /// Run them after turns in this repository again.
    On,
    /// Don't run them after turns in this repository.
    Off,
    /// Send failing checks back to the agent as a message (all repositories; off by default).
    SendBack {
        #[arg(value_parser = ["on", "off"])]
        state: String,
    },
}

pub fn run(action: Option<ChecksCmd>, dir: Option<std::path::PathBuf>) -> Result<()> {
    let folder = match dir {
        Some(d) => {
            std::fs::canonicalize(&d).map_err(|e| anyhow::anyhow!("{}: {e}", d.display()))?
        }
        None => std::env::current_dir()?,
    };
    let action = match &action {
        None => ChecksAction::Show,
        Some(ChecksCmd::Run) => ChecksAction::Run,
        Some(ChecksCmd::On) => ChecksAction::On,
        Some(ChecksCmd::Off) => ChecksAction::Off,
        Some(ChecksCmd::SendBack { state }) if state == "on" => ChecksAction::SendBackOn,
        Some(ChecksCmd::SendBack { .. }) => ChecksAction::SendBackOff,
    };
    if action == ChecksAction::Run {
        println!("Running the checks… (Ctrl-C stops waiting, not the run)");
    }
    let launch_id = std::env::var("STYR_LAUNCH_ID")
        .ok()
        .filter(|s| !s.is_empty());
    let report = match crate::call(Request::Checks {
        folder,
        action,
        launch_id,
    })? {
        Response::Checks { report } => report,
        other => bail!("unexpected response: {other:?}"),
    };
    if action == ChecksAction::Run
        && report.note.is_none()
        && let Some(last) = &report.last
    {
        println!("{}", last.output);
        println!();
        println!("{}", line(last));
        if last.brief.state.is_bad() {
            std::process::exit(1);
        }
        return Ok(());
    }
    print(&report);
    Ok(())
}

fn print(r: &ChecksReport) {
    let Some(root) = &r.root else {
        println!(
            "{}",
            r.note.as_deref().unwrap_or("Not in a git repository.")
        );
        return;
    };
    let from = match r.source {
        Some(PlanSource::Config) => format!("from {}", styr_core::checks::CONFIG_PATH),
        Some(PlanSource::Inferred) => "guessed from the project's files".to_owned(),
        None => "nothing to run".to_owned(),
    };
    println!("Checks for {} ({from})", root.display());
    let width = r.commands.iter().map(|c| c.name.len()).max().unwrap_or(0);
    for c in &r.commands {
        println!("  {:width$}  {}", c.name, c.run);
    }
    let limit = if r.timeout_secs % 60 == 0 {
        format!("{} min", r.timeout_secs / 60)
    } else {
        format!("{} s", r.timeout_secs)
    };
    println!(
        "After a turn that changes files: {} · time limit {limit}",
        if r.enabled { "on" } else { "off" }
    );
    if let Some(note) = &r.note {
        println!("  {note}");
    }
    println!(
        "Failing checks go back to the agent: {}",
        if r.send_back { "on" } else { "off" }
    );
    if r.running {
        println!("Running now.");
    }
    if let Some(last) = &r.last {
        println!(
            "Last run: {} · {}",
            line(last),
            crate::ago_at(last.brief.started_ms)
        );
    }
    if r.source == Some(PlanSource::Inferred) {
        println!(
            "Write {} to choose what runs (see docs/guide.md).",
            styr_core::checks::CONFIG_PATH
        );
    }
}

fn line(run: &ChecksRun) -> String {
    let b = &run.brief;
    let mark = match b.state {
        ChecksState::Passed => "✓ Checked:",
        ChecksState::Running => "…",
        _ => "✗ Claims done, checks fail:",
    };
    let took = b
        .duration_ms
        .map(|ms| format!(" · {}s", (ms + 500) / 1000))
        .unwrap_or_default();
    format!("{mark} {}{took}", b.summary)
}
