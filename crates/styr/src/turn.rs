//! `styr turn -- <command>`: wait for a place in the Mac's workload queue, run one
//! heavy command (a build or test run), free the place. `styr check` uses it too.

use std::io::ErrorKind;
use std::time::Duration;

use anyhow::{Result, bail};
use styr_core::{
    ipc::{Client, IpcError, Request, Response},
    paths::Paths,
    workload::{TURN_SLOT_ENV, TurnAction, TurnState, TurnStatus},
};

/// A held place in the queue; freed on drop. Holds nothing when the work runs
/// inside a slot already (a job, a night, a check), or when the daemon is stopped.
pub(crate) struct Slot(Option<String>);

impl Slot {
    /// Wait for a place. A stopped daemon allows an unqueued run with a notice.
    pub(crate) fn acquire(label: &str, command: &str) -> Result<Slot> {
        if inside_slot() {
            return Ok(Slot(None));
        }
        let paths = Paths::resolve();
        let client = Client::new(&paths.socket);
        wait_for_place(&paths, &client, label, command).map(Slot)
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

/// The daemon holds an exclusive instance lock even before its socket is ready.
fn daemon_stopped(paths: &Paths) -> std::io::Result<bool> {
    let file = match std::fs::File::open(paths.daemon_lock()) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(error),
    };
    match file.try_lock_shared() {
        Ok(()) => Ok(true),
        Err(std::fs::TryLockError::WouldBlock) => Ok(false),
        Err(std::fs::TryLockError::Error(error)) => Err(error),
    }
}

fn wait_for_reply(
    client: &Client,
    request: &Request,
    initial_join: Option<&Paths>,
) -> Result<Option<TurnStatus>> {
    let mut first = true;
    loop {
        match client.call(request) {
            Ok(Response::Turn { turn }) => return Ok(Some(turn)),
            Ok(other) => bail!("unexpected workload queue reply ({other:?})"),
            Err(error) => {
                if first
                    && error.is_not_running()
                    && let Some(paths) = initial_join
                    && daemon_stopped(paths)?
                {
                    eprintln!("styr turn: running without the queue ({error})");
                    return Ok(None);
                }
                match &error {
                    IpcError::NotRunning(_) => {}
                    IpcError::Io(error)
                        if matches!(
                            error.kind(),
                            ErrorKind::WouldBlock
                                | ErrorKind::TimedOut
                                | ErrorKind::Interrupted
                                | ErrorKind::ConnectionReset
                                | ErrorKind::ConnectionAborted
                                | ErrorKind::BrokenPipe
                        ) => {}
                    _ => return Err(error.into()),
                }
                eprintln!("styr turn: waiting for the workload queue ({error})");
                first = false;
                std::thread::sleep(Duration::from_secs(2));
            }
        }
    }
}

fn wait_for_place(
    paths: &Paths,
    client: &Client,
    label: &str,
    command: &str,
) -> Result<Option<String>> {
    let cwd = std::env::current_dir()
        .ok()
        .and_then(|p| p.to_str().map(str::to_owned));
    // The same token on every join of this run, so a lost reply never queues twice.
    let token = format!("{}-{}", std::process::id(), styr_core::event::now_ms());
    let enter = Request::Turn {
        action: TurnAction::Enter {
            label: label.to_owned(),
            command: command.to_owned(),
            cwd,
            token: Some(token),
        },
    };
    let Some(mut status) = wait_for_reply(client, &enter, Some(paths))? else {
        return Ok(None);
    };
    let poller = client.clone().with_timeout(Some(Duration::from_secs(30)));
    let mut told = None;
    loop {
        match status.state {
            TurnState::Passthrough => return Ok(None),
            TurnState::Canceled => bail!("canceled while queued; the command did not run"),
            TurnState::Running => {
                if told.is_some() {
                    eprintln!("styr turn: your turn, running now");
                }
                return Ok(Some(status.id));
            }
            TurnState::Queued => {
                let line = queued_line(&status);
                if told.as_ref() != Some(&line) {
                    eprintln!("{line}");
                    told = Some(line);
                }
            }
        }
        let poll = Request::Turn {
            action: TurnAction::Poll { id: status.id },
        };
        status = wait_for_reply(&poller, &poll, None)?.expect("poll never bypasses the queue");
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;

    #[test]
    fn a_timed_out_join_retries_the_same_request_and_waits_for_a_slot() {
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let paths = Paths::in_dir(home.path());
        let listener = UnixListener::bind(&paths.socket).unwrap();
        let server = std::thread::spawn(move || {
            let (first, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(first);
            let mut original = String::new();
            reader.read_line(&mut original).unwrap();
            assert!(matches!(
                serde_json::from_str::<Request>(&original).unwrap(),
                Request::Turn {
                    action: TurnAction::Enter { token: Some(_), .. }
                }
            ));
            // Let the first reply time out before accepting the retry.
            assert_eq!(reader.read_line(&mut String::new()).unwrap(), 0);
            let (mut second, _) = listener.accept().unwrap();
            let mut retry = String::new();
            BufReader::new(&second).read_line(&mut retry).unwrap();
            assert_eq!(retry, original);
            let response = Response::Turn {
                turn: TurnStatus {
                    id: "my-place".into(),
                    state: TurnState::Running,
                    ahead: 0,
                    waiting_on: None,
                    held: None,
                    queued_ms: 0,
                },
            };
            writeln!(second, "{}", serde_json::to_string(&response).unwrap()).unwrap();
        });
        let client = Client::new(&paths.socket).with_timeout(Some(Duration::from_millis(250)));
        assert_eq!(
            wait_for_place(&paths, &client, "build", "cargo build")
                .unwrap()
                .as_deref(),
            Some("my-place")
        );
        server.join().unwrap();
    }

    #[test]
    fn an_absent_daemon_can_bypass_the_queue_but_a_starting_daemon_holds_the_lock() {
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let paths = Paths::in_dir(home.path());
        let client = Client::new(&paths.socket);
        assert_eq!(
            wait_for_place(&paths, &client, "build", "cargo build").unwrap(),
            None
        );
        let lock = std::fs::File::create(paths.daemon_lock()).unwrap();
        lock.try_lock().unwrap();
        assert!(!daemon_stopped(&paths).unwrap());
        drop(lock);
        assert!(daemon_stopped(&paths).unwrap());
    }
}
