//! `styr turn -- <command>`: wait for a place in the Mac's workload queue, run one
//! heavy command (a build or test run), free the place. `styr check` uses it too.

use std::io::ErrorKind;
use std::time::Duration;

use anyhow::{Result, bail};
use styr_core::{
    checks::Verdict,
    ipc::{Client, IpcError, Request, Response},
    paths::Paths,
    workload::{TURN_SLOT_ENV, TurnAction, TurnState, TurnStatus},
};

/// A held place in the queue; freed on drop. Holds nothing when the work runs
/// inside a slot already (a job, a night, a check), or the queue is unavailable.
pub(crate) struct Slot(Option<String>);

impl Slot {
    /// Wait for a place, or print a notice if this caller cannot use the queue.
    pub(crate) fn acquire(label: &str, command: &str) -> Result<Slot> {
        if inside_slot() {
            return Ok(Slot(None));
        }
        let paths = Paths::resolve();
        let client = Client::new(&paths.socket);
        wait_for_place(&paths, label, command, |request, timeout| {
            client.clone().with_timeout(Some(timeout)).call(request)
        })
        .map(Slot)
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

fn retryable(error: &IpcError) -> bool {
    match error {
        IpcError::NotRunning(_) | IpcError::Closed => true,
        IpcError::Io(error) => matches!(
            error.kind(),
            ErrorKind::WouldBlock
                | ErrorKind::TimedOut
                | ErrorKind::Interrupted
                | ErrorKind::ConnectionReset
                | ErrorKind::ConnectionAborted
                | ErrorKind::BrokenPipe
        ),
        _ => false,
    }
}

fn join_queue(
    call: &mut impl FnMut(&Request, Duration) -> Result<Response, IpcError>,
    request: &Request,
    paths: &Paths,
    initial_join: bool,
) -> Result<Option<TurnStatus>> {
    let mut stopped = 0;
    loop {
        let error = match call(request, Duration::from_secs(5)) {
            Ok(Response::Turn { turn }) => return Ok(Some(turn)),
            Ok(other) if initial_join => {
                eprintln!(
                    "styr turn: running without the queue (daemon does not support it: {other:?})"
                );
                return Ok(None);
            }
            Ok(other) => bail!("unexpected workload queue reply ({other:?})"),
            Err(error) => error,
        };
        let is_stopped = error.is_not_running() && daemon_stopped(paths)?;
        let unavailable = is_stopped
            || matches!(error, IpcError::ConnectDenied(_))
            || matches!(&error, IpcError::Remote(message)
                if message.starts_with("bad request: unknown variant `turn`"));
        if initial_join && unavailable {
            eprintln!("styr turn: running without the queue ({error})");
            return Ok(None);
        }
        // Give a restarting daemon time to reclaim a known queued command.
        // If it stays stopped, report the lost place rather than bypassing it.
        stopped = if is_stopped { stopped + 1 } else { 0 };
        if stopped == 3 {
            return Err(error.into());
        }
        wait_to_retry(error)?;
    }
}

fn wait_to_retry(error: IpcError) -> Result<()> {
    if !retryable(&error) {
        return Err(error.into());
    }
    eprintln!("styr turn: waiting for the workload queue ({error})");
    std::thread::sleep(Duration::from_secs(2));
    Ok(())
}

fn place_lost(error: &IpcError) -> bool {
    error.is_not_running()
        || matches!(error, IpcError::Closed)
        || matches!(error, IpcError::Remote(message)
            if message.starts_with("That place in the queue is gone"))
}

fn wait_for_place(
    paths: &Paths,
    label: &str,
    command: &str,
    mut call: impl FnMut(&Request, Duration) -> Result<Response, IpcError>,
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
    let mut rejoins = 0;
    let mut told = None;
    'join: loop {
        let Some(mut status) = join_queue(&mut call, &enter, paths, rejoins == 0)? else {
            return Ok(None);
        };
        loop {
            match status.state {
                TurnState::Passthrough => return Ok(None),
                TurnState::Canceled if status.quiet_until.is_some() => {
                    // Nothing is queued: exit now rather than wait out the night.
                    let until = status.quiet_until.as_deref().unwrap_or_default();
                    bail!("held until {until} (quiet hours), run it again then; the command did not run");
                }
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
            status = loop {
                match call(&poll, Duration::from_secs(30)) {
                    Ok(Response::Turn { turn }) => break turn,
                    Ok(other) => bail!("unexpected workload queue reply ({other:?})"),
                    Err(error) if place_lost(&error) => {
                        if rejoins == 3 {
                            return Err(error.into());
                        }
                        rejoins += 1;
                        eprintln!("styr turn: lost my place ({error}); joining again");
                        continue 'join;
                    }
                    Err(error) => wait_to_retry(error)?,
                }
            };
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
    // A project check script's output is read on its way past, for the verdict
    // (only in a `styr` session: there's nobody to tell otherwise).
    let checks = std::env::current_dir()
        .ok()
        .and_then(|cwd| checked_repo(&command, &cwd, std::env::var_os("STYR_CHECK_REPO")))
        .filter(|_| crate::checks::session_launch().is_some());
    let started_ms = styr_core::event::now_ms();
    let mut process = std::process::Command::new(program);
    process.args(&command[1..]).env(TURN_SLOT_ENV, slot.env());
    if checks.is_some() {
        process.stdout(std::process::Stdio::piped());
    }
    let child = process.spawn();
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
    let read = child.stdout.take().map(tee);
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
    if let Some((verdict, done)) = read {
        // Something left running may hold the pipe open: don't wait for it.
        let _ = done.recv_timeout(std::time::Duration::from_secs(2));
        let verdict = verdict.lock().unwrap_or_else(|p| p.into_inner()).clone();
        // A killed or canceled run has no verdict.
        if status.code().is_some()
            && let Some(repo) = &checks
        {
            crate::checks::report_verdict(repo, status.success(), &verdict, started_ms);
        }
    }
    use std::os::unix::process::ExitStatusExt;
    std::process::exit(status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(0)));
}

/// For `scripts/check` (also through a shell) running tests or a build: the
/// checkout it checks, which is the script's own unless `STYR_CHECK_REPO` says.
fn checked_repo(
    command: &[String],
    cwd: &std::path::Path,
    check_repo: Option<std::ffi::OsString>,
) -> Option<std::path::PathBuf> {
    let mut words = command.iter().map(String::as_str);
    let mut program = words.next().unwrap_or_default();
    if matches!(program.rsplit('/').next(), Some("bash" | "sh" | "zsh")) {
        program = words.next().unwrap_or_default();
    }
    if !(program == "scripts/check" || program.ends_with("/scripts/check"))
        || words.any(|a| matches!(a, "defaults" | "removals" | "-h" | "--help"))
    {
        return None;
    }
    let repo = match check_repo.filter(|r| !r.is_empty()) {
        Some(repo) => cwd.join(repo),
        None => cwd.join(program).parent()?.parent()?.to_owned(),
    };
    Some(repo.canonicalize().unwrap_or(repo))
}

/// Copy the command's output to ours, reading the verdict from it.
fn tee(
    out: std::process::ChildStdout,
) -> (
    std::sync::Arc<std::sync::Mutex<Verdict>>,
    std::sync::mpsc::Receiver<()>,
) {
    use std::io::{BufRead, Write};
    let verdict = std::sync::Arc::new(std::sync::Mutex::new(Verdict::default()));
    let (send, done) = std::sync::mpsc::channel();
    let shared = verdict.clone();
    std::thread::spawn(move || {
        let mut out = std::io::BufReader::new(out);
        let mut line = Vec::new();
        while out.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
            // A reader that went away (`| head`) doesn't stop the checks.
            let mut ours = std::io::stdout().lock();
            let _ = ours.write_all(&line).and_then(|()| ours.flush());
            shared
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .feed(&String::from_utf8_lossy(&line));
            line.clear();
        }
        let _ = send.send(());
    });
    (verdict, done)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::path::{Path, PathBuf};

    fn place(id: &str, state: TurnState) -> Response {
        Response::Turn {
            turn: TurnStatus {
                id: id.into(),
                state,
                ahead: 0,
                waiting_on: None,
                held: None,
                queued_ms: 0,
                quiet_until: None,
            },
        }
    }

    fn run_queue(
        paths: &Paths,
        replies: impl IntoIterator<Item = Result<Response, IpcError>>,
    ) -> (Result<Option<String>>, Vec<serde_json::Value>) {
        let mut replies: VecDeque<_> = replies.into_iter().collect();
        let mut requests = Vec::new();
        let result = wait_for_place(paths, "build", "cargo build", |request, _| {
            requests.push(serde_json::to_value(request).unwrap());
            replies.pop_front().expect("unexpected queue request")
        });
        assert!(replies.is_empty(), "some replies were never read");
        (result, requests)
    }

    #[test]
    fn a_timed_out_join_retries_the_same_request_and_waits_for_a_slot() {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::in_dir(home.path());
        let (result, requests) = run_queue(
            &paths,
            [
                Err(IpcError::Io(ErrorKind::TimedOut.into())),
                Ok(place("my-place", TurnState::Running)),
            ],
        );
        assert_eq!(result.unwrap().as_deref(), Some("my-place"));
        assert!(requests[0]["action"]["token"].is_string());
        assert_eq!(requests[0], requests[1]);
    }

    #[test]
    fn an_absent_daemon_can_bypass_the_queue_but_a_starting_daemon_holds_the_lock() {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::in_dir(home.path());
        let not_running = || Err(IpcError::NotRunning(paths.socket.clone()));
        let (result, _) = run_queue(&paths, [not_running()]);
        assert_eq!(result.unwrap(), None);

        let lock = std::fs::File::create(paths.daemon_lock()).unwrap();
        lock.try_lock().unwrap();
        let (result, _) = run_queue(
            &paths,
            [not_running(), Ok(place("my-place", TurnState::Running))],
        );
        assert_eq!(result.unwrap().as_deref(), Some("my-place"));
    }

    #[test]
    fn a_queued_turn_rejoins_with_the_same_token_after_eof_and_a_lost_place() {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::in_dir(home.path());
        let (result, requests) = run_queue(
            &paths,
            [
                Ok(place("old", TurnState::Queued)),
                Err(IpcError::Closed),
                Ok(place("new", TurnState::Queued)),
                Err(IpcError::Remote("That place in the queue is gone".into())),
                Ok(place("final", TurnState::Running)),
            ],
        );
        assert_eq!(result.unwrap().as_deref(), Some("final"));
        assert_eq!(requests[1]["action"]["id"], "old");
        assert_eq!(requests[3]["action"]["id"], "new");
        assert_eq!(requests[0], requests[2]);
        assert_eq!(requests[0], requests[4]);
    }

    #[test]
    fn an_old_daemon_or_sandbox_refusal_can_bypass_the_queue() {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::in_dir(home.path());
        for error in [
            IpcError::Remote("bad request: unknown variant `turn`, expected `status`".into()),
            IpcError::ConnectDenied(ErrorKind::PermissionDenied.into()),
        ] {
            let (result, _) = run_queue(&paths, [Err(error)]);
            assert_eq!(result.unwrap(), None);
        }
    }

    #[test]
    fn an_initial_join_can_bypass_the_queue_after_the_daemon_stops() {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::in_dir(home.path());
        let (result, requests) = run_queue(
            &paths,
            [
                Err(IpcError::Closed),
                Err(IpcError::NotRunning(paths.socket.clone())),
            ],
        );
        assert_eq!(result.unwrap(), None);
        assert_eq!(requests[0], requests[1]);
    }

    #[test]
    fn only_check_script_runs_have_a_verdict() {
        let at = |c: &str, env: Option<&str>| {
            let words: Vec<String> = c.split(' ').map(str::to_owned).collect();
            checked_repo(&words, Path::new("/nowhere/a"), env.map(Into::into))
        };
        let is = |c: &str| at(c, None).is_some();
        assert!(is("scripts/check") && is("./scripts/check app") && is("bash /r/scripts/check build"));
        assert!(!is("scripts/check removals") && !is("scripts/check defaults"));
        assert!(!is("cargo test") && !is("myscripts/check"));
        // The checkout is the script's, not where it was started from.
        assert_eq!(at("/nowhere/b/scripts/check", None), Some(PathBuf::from("/nowhere/b")));
        assert_eq!(at("scripts/check", Some("/nowhere/c")), Some(PathBuf::from("/nowhere/c")));
    }
}
