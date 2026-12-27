use anyhow::{Result, bail};
use clap::Subcommand;
use styr_core::{
    event::now_ms,
    ipc::{Request, Response},
    workload::WorkloadAction,
};

#[derive(Subcommand)]
pub(crate) enum WorkloadCmd {
    /// Let running work finish and hold new starts.
    Pause,
    /// Allow the next item to start.
    Resume,
    /// Move a waiting item to the front of the queue.
    First { id: String },
    /// Cancel a waiting item.
    Cancel { id: String },
    /// Start a waiting item now, even in quiet hours.
    Run { id: String },
    /// Stop a running item that looks stuck (its processes get SIGTERM, then SIGKILL).
    Stop { id: String },
    /// Keep waiting for a run flagged as stuck: it is not flagged again.
    KeepWaiting { id: String },
}

pub(crate) fn run(action: Option<WorkloadCmd>) -> Result<()> {
    let action = match action {
        None => WorkloadAction::Show,
        Some(WorkloadCmd::Pause) => WorkloadAction::Pause { paused: true },
        Some(WorkloadCmd::Resume) => WorkloadAction::Pause { paused: false },
        Some(WorkloadCmd::First { id }) => WorkloadAction::MoveFirst { id },
        Some(WorkloadCmd::Cancel { id }) => WorkloadAction::Cancel { id },
        Some(WorkloadCmd::Run { id }) => WorkloadAction::RunNow { id },
        Some(WorkloadCmd::Stop { id }) => WorkloadAction::Stop { id },
        Some(WorkloadCmd::KeepWaiting { id }) => WorkloadAction::KeepWaiting { id },
    };
    let Response::Workload { workload } = super::call(Request::Workload { action })? else {
        bail!("This daemon does not support the workload queue.");
    };
    if workload.paused {
        println!("Workload paused");
    }
    if let Some(reason) = workload.auto_hold {
        println!("{reason}");
    }
    if workload.quiet_held > 0 {
        println!("{} held for quiet hours", workload.quiet_held);
    }
    println!("Other heavy processes: {}", workload.other_heavy);
    if let Some(bytes) = workload.build_bytes {
        println!("Build folders: {:.1} GB", bytes as f64 / 1e9);
    }
    if workload.items.is_empty() {
        println!("No running or waiting work");
    }
    let now = now_ms();
    for item in workload.items {
        let age = super::ago(now.saturating_sub(item.started_at.unwrap_or(item.queued_at)));
        print!(
            "{}  {}  {}  {}  {age}",
            item.id,
            item.state.as_str(),
            item.kind.as_str(),
            item.command.as_deref().unwrap_or(&item.label)
        );
        if let Some(session) = item.session {
            print!("  session {session}");
        }
        if let Some(idle) = item.stuck_ms {
            print!("  LOOKS STUCK: no CPU for {}", super::ago(idle));
        }
        println!();
    }
    Ok(())
}
