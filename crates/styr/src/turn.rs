//! `styr turn -- <command>`: wait for a place in the Mac's workload queue, run one
//! heavy command (a build or test run), free the place. `styr check` uses it too.

use anyhow::{Result, bail};
use styr_core::{
    checks::Verdict,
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
    use super::checked_repo;
    use std::path::{Path, PathBuf};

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
