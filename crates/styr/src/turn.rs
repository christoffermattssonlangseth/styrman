//! `styr turn -- <command>`: wait for a place in the Mac's workload queue, run one
//! heavy command (a build or test run), free the place. `styr check` uses it too.

use anyhow::{Result, bail};
use styr_core::{
    ipc::{Request, Response},
    workload::{TURN_SLOT_ENV, TurnAction, TurnState, TurnStatus},
};

/// A held place in the queue; freed on drop. Holds nothing when the work runs
/// inside a slot already (a job, a night, a check), or when no daemon answers.
pub(crate) struct Slot(Option<String>);

impl Slot {
    /// Wait for a place. Never fails the caller's work: if the daemon is missing or
    /// too old to know the queue, say so and let the command run.
    pub(crate) fn acquire(label: &str, command: &str) -> Slot {
        match wait_for_place(label, command) {
            Ok(id) => Slot(id),
            Err(error) => {
                eprintln!("styr turn: running without the queue ({error:#})");
                Slot(None)
            }
        }
    }

    /// Value for `STYR_TURN_SLOT` in the command's environment.
    fn env(&self) -> &str {
        self.0.as_deref().unwrap_or("1")
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        if let Some(id) = self.0.take() {
            let _ = crate::call(Request::Turn {
                action: TurnAction::Leave { id },
            });
        }
    }
}

/// Already inside work that owns a slot.
fn inside_slot() -> bool {
    [TURN_SLOT_ENV, "STYR_NIGHT_ID"]
        .iter()
        .any(|name| std::env::var_os(name).is_some_and(|v| !v.is_empty()))
}

fn turn(action: TurnAction, long: bool) -> Result<TurnStatus> {
    let request = Request::Turn { action };
    let reply = if long {
        crate::call_with_timeout(request, Some(std::time::Duration::from_secs(30)))?
    } else {
        crate::call(request)?
    };
    match reply {
        Response::Turn { turn } => Ok(turn),
        other => bail!("this daemon does not support `styr turn` ({other:?})"),
    }
}

fn wait_for_place(label: &str, command: &str) -> Result<Option<String>> {
    if inside_slot() {
        return Ok(None);
    }
    let cwd = std::env::current_dir()
        .ok()
        .and_then(|p| p.to_str().map(str::to_owned));
    let mut attempts = 0;
    'enter: loop {
        let mut status = turn(
            TurnAction::Enter {
                label: label.to_owned(),
                command: command.to_owned(),
                cwd: cwd.clone(),
            },
            false,
        )?;
        let mut told = None;
        loop {
            match status.state {
                TurnState::Passthrough => return Ok(None),
                TurnState::Running => {
                    if told.is_some() {
                        eprintln!("styr turn: your turn, running now");
                    }
                    return Ok(Some(status.id));
                }
                TurnState::Queued => {
                    // Say it at once and again when it changes, so an agent's own
                    // command time limit never sees a silent wait.
                    let line = queued_line(&status);
                    if told.as_ref() != Some(&line) {
                        eprintln!("{line}");
                        told = Some(line);
                    }
                }
            }
            match turn(TurnAction::Poll { id: status.id.clone() }, true) {
                Ok(next) => status = next,
                Err(error) if attempts < 3 => {
                    attempts += 1;
                    eprintln!("styr turn: lost my place ({error:#}); queueing again");
                    continue 'enter;
                }
                Err(error) => return Err(error),
            }
        }
    }
}

fn queued_line(status: &TurnStatus) -> String {
    let mut line = format!(
        "styr turn: queued, {} ahead, waited {}s",
        status.ahead,
        status.queued_ms / 1000
    );
    if let Some(running) = &status.waiting_on {
        line.push_str(&format!(" (now running: {running})"));
    }
    if let Some(held) = &status.held {
        line.push_str(&format!(" [{held}]"));
    }
    line
}

pub(crate) fn run(label: Option<String>, command: Vec<String>) -> Result<()> {
    let Some(program) = command.first() else {
        bail!("usage: styr turn -- <command>");
    };
    let text = command.join(" ");
    let slot = Slot::acquire(label.as_deref().unwrap_or(&text), &text);
    let status = std::process::Command::new(program)
        .args(&command[1..])
        .env(TURN_SLOT_ENV, slot.env())
        .status();
    drop(slot);
    let status = match status {
        Ok(status) => status,
        Err(error) => bail!("{program}: {error}"),
    };
    use std::os::unix::process::ExitStatusExt;
    std::process::exit(status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(0)));
}
