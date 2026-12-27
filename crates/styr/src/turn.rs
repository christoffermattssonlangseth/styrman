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
    /// Wait for a place. If the daemon is missing or too old to know the queue, say
    /// so and let the command run. A canceled or lost place is an error: the command
    /// must not run outside the queue then.
    pub(crate) fn acquire(label: &str, command: &str) -> Result<Slot> {
        match wait_for_place(label, command) {
            Ok(id) => Ok(Slot(id)),
            Err(Refusal::Unavailable(error)) => {
                eprintln!("styr turn: running without the queue ({error:#})");
                Ok(Slot(None))
            }
            Err(Refusal::Denied(error)) => Err(error),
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

enum Refusal {
    /// No daemon, or one that does not know the queue: run without it.
    Unavailable(anyhow::Error),
    /// The place was canceled or lost: do not run.
    Denied(anyhow::Error),
}

fn wait_for_place(label: &str, command: &str) -> std::result::Result<Option<String>, Refusal> {
    if inside_slot() {
        return Ok(None);
    }
    let cwd = std::env::current_dir()
        .ok()
        .and_then(|p| p.to_str().map(str::to_owned));
    // The same token on every join of this run, so a lost reply never queues twice.
    let token = format!(
        "{}-{}",
        std::process::id(),
        styr_core::event::now_ms()
    );
    let mut attempts = 0;
    let mut first = true;
    'enter: loop {
        let enter = turn(
            TurnAction::Enter {
                label: label.to_owned(),
                command: command.to_owned(),
                cwd: cwd.clone(),
                token: Some(token.clone()),
            },
            false,
        );
        let mut status = match enter {
            Ok(status) => status,
            Err(error) if first => return Err(Refusal::Unavailable(error)),
            Err(error) if attempts < 3 => {
                attempts += 1;
                eprintln!("styr turn: daemon not answering ({error:#}); retrying");
                std::thread::sleep(std::time::Duration::from_secs(2));
                continue 'enter;
            }
            Err(error) => return Err(Refusal::Denied(error)),
        };
        first = false;
        let mut told = None;
        loop {
            match status.state {
                TurnState::Passthrough => return Ok(None),
                TurnState::Canceled if status.quiet_until.is_some() => {
                    // Nothing is queued: exit now rather than wait out the night.
                    let until = status.quiet_until.as_deref().unwrap_or_default();
                    return Err(Refusal::Denied(anyhow::anyhow!(
                        "held until {until} (quiet hours), run it again then; the command did not run"
                    )));
                }
                TurnState::Canceled => {
                    return Err(Refusal::Denied(anyhow::anyhow!(
                        "canceled while queued; the command did not run"
                    )));
                }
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
                    eprintln!("styr turn: lost my place ({error:#}); joining again");
                    continue 'enter;
                }
                Err(error) => return Err(Refusal::Denied(error)),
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
    // The queue shows the program and subcommand only: arguments can hold credentials.
    let shown = styr_core::workload::safe_command_label(&command.join(" "));
    let label = label.unwrap_or_else(|| shown.clone());
    let slot = Slot::acquire(&label, &shown)?;
    let child = std::process::Command::new(program)
        .args(&command[1..])
        .env(TURN_SLOT_ENV, slot.env())
        .spawn();
    let mut child = match child {
        Ok(child) => child,
        Err(error) => bail!("{program}: {error}"),
    };
    // Tell the daemon which process holds the place (and again every few seconds), so
    // the place outlives a killed wrapper and returns after a daemon restart.
    let (stop, stopped) = std::sync::mpsc::channel::<()>();
    let beat = slot.0.clone().map(|id| {
        let (pid, label, shown) = (child.id(), label.clone(), shown.clone());
        std::thread::spawn(move || {
            loop {
                let _ = crate::call(Request::Turn {
                    action: TurnAction::Started {
                        id: id.clone(),
                        child_pid: pid,
                        label: label.clone(),
                        command: shown.clone(),
                    },
                });
                use std::sync::mpsc::RecvTimeoutError::Timeout;
                if !matches!(stopped.recv_timeout(std::time::Duration::from_secs(10)), Err(Timeout)) {
                    return;
                }
            }
        })
    });
    let status = child.wait();
    drop(stop);
    if let Some(beat) = beat {
        let _ = beat.join();
    }
    drop(slot);
    let status = match status {
        Ok(status) => status,
        Err(error) => bail!("{program}: {error}"),
    };
    use std::os::unix::process::ExitStatusExt;
    std::process::exit(status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(0)));
}
