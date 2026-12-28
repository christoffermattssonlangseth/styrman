//! `styr checks`: what Styrman runs after an agent's turn changes this repository
//! ("Done, checked"), run it now, or turn it on and off.

use anyhow::{Result, bail};
use clap::Subcommand;
use styr_core::checks::{
    ChecksAction, ChecksReport, ChecksRun, ChecksState, PlanSource, Verdict,
};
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
    let request = Request::Checks {
        folder,
        action,
        launch_id,
    };
    let reply = if action == ChecksAction::Run {
        crate::call_with_timeout(request, None)?
    } else {
        crate::call(request)?
    };
    let report = match reply {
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
        if let Some(freshness) = last.freshness {
            println!("{}", freshness.label());
        }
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
        if let Some(freshness) = last.freshness {
            println!("  {}", freshness.label());
        }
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

/// Explicit, quiet check runner. Unlike the automatic daemon checks this
/// inherits the invoking agent's environment (notably CARGO_TARGET_DIR).
pub fn quiet() -> Result<()> {
    match quiet_execute() {
        Ok(true) => Ok(()),
        Ok(false) => std::process::exit(1),
        Err(error) => {
            eprintln!("{error:#}");
            std::process::exit(2);
        }
    }
}

fn quiet_execute() -> Result<bool> {
    let (root, config) = quiet_config()?;
    let logs = styr_core::paths::Paths::resolve()
        .data_dir
        .join("check-logs");
    std::fs::create_dir_all(&logs)?;
    let log_dir = tempfile::Builder::new()
        .prefix("run-")
        .tempdir_in(&logs)?
        .keep();
    prune_logs_best_effort(&logs, &log_dir, 50);
    // Heavy: wait for a place in the Mac's workload queue (a no-op inside a job or night).
    let _slot = crate::turn::Slot::acquire("styr check", "styr check")?;
    let mut out = CheckStdout(std::io::stdout().lock(), false);
    let started_ms = styr_core::event::now_ms();
    let mut verdict = session_launch().map(|_| Verdict::default());
    let passed = quiet_run(&root, &config, &log_dir, &mut out, verdict.as_mut())?;
    if let Some(verdict) = &verdict {
        report_verdict(&root, passed, verdict, started_ms);
    }
    Ok(passed)
}

/// The launch id of the `styr` session this runs in, if any.
pub(crate) fn session_launch() -> Option<String> {
    std::env::var("STYR_LAUNCH_ID").ok().filter(|s| !s.is_empty())
}

/// Tell the daemon how a run ended, for its session's row and the owner's push.
/// Only from a `styr` session; an old or missing daemon is no error.
pub(crate) fn report_verdict(
    folder: &std::path::Path,
    passed: bool,
    verdict: &Verdict,
    started_ms: i64,
) {
    let Some(launch_id) = session_launch() else {
        return;
    };
    let (tests_passed, tests_failed) = verdict.counts();
    let _ = crate::call(Request::CheckVerdict {
        folder: folder.to_owned(),
        passed,
        summary: verdict.text(passed),
        started_ms,
        tests_passed,
        tests_failed,
        launch_id: Some(launch_id),
    });
}

/// Stdout for check summaries. When the reader goes away (`styr check | head`),
/// the checks keep running and the exit code still says whether they passed.
struct CheckStdout(std::io::StdoutLock<'static>, bool);

impl std::io::Write for CheckStdout {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.1 {
            return Ok(buf.len());
        }
        match std::io::Write::write(&mut self.0, buf) {
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => {
                self.1 = true;
                Ok(buf.len())
            }
            result => result,
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if self.1 {
            return Ok(());
        }
        match std::io::Write::flush(&mut self.0) {
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => {
                self.1 = true;
                Ok(())
            }
            result => result,
        }
    }
}

fn prune_logs_best_effort(logs: &std::path::Path, current: &std::path::Path, keep: usize) {
    if let Err(error) = prune_logs(logs, current, keep) {
        eprintln!("warning: could not prune check logs: {error:#}");
    }
}

/// A concurrent runner may remove a directory between reading its entry and
/// inspecting its metadata.
fn if_present<T>(result: std::io::Result<T>) -> std::io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn quiet_config() -> Result<(std::path::PathBuf, styr_core::checks::Config)> {
    use std::process::Command;
    let cwd = std::env::current_dir()?;
    let out = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(&cwd)
        .output()?;
    anyhow::ensure!(
        out.status.success(),
        "styr check must run inside a git repository"
    );
    let root = std::path::PathBuf::from(String::from_utf8(out.stdout)?.trim());
    let path = root.join(styr_core::checks::CONFIG_PATH);
    let text =
        std::fs::read_to_string(&path).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
    let config = styr_core::checks::parse_config(&text)
        .map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
    anyhow::ensure!(
        config.enabled != Some(false),
        "checks disabled in {}",
        path.display()
    );
    anyhow::ensure!(
        !config.checks.is_empty(),
        "no checks configured in {}",
        path.display()
    );
    Ok((root, config))
}

/// Keep the current run and the most recent previous runs. Ignore other files
/// or directories in the log folder, and tolerate concurrent cleanup.
fn prune_logs(logs: &std::path::Path, current: &std::path::Path, keep: usize) -> Result<()> {
    let mut runs = Vec::new();
    for entry in std::fs::read_dir(logs)? {
        let Some(entry) = if_present(entry)? else {
            continue;
        };
        if entry.path() == current
            || !entry.file_name().to_string_lossy().starts_with("run-")
            || !if_present(entry.file_type())?.is_some_and(|ty| ty.is_dir())
        {
            continue;
        }
        let Some(modified) = if_present(entry.metadata().and_then(|m| m.modified()))? else {
            continue;
        };
        runs.push((modified, entry.path()));
    }
    runs.sort_unstable_by(|a, b| b.cmp(a));
    for (_, path) in runs.into_iter().skip(keep.saturating_sub(1)) {
        match std::fs::remove_dir_all(path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

/// Own a child process group until it has been reaped. Early returns (including
/// a failed try_wait) must not leave check subprocesses running.
struct CheckChild(std::process::Child, bool);

impl Drop for CheckChild {
    fn drop(&mut self) {
        if self.1 {
            unsafe {
                libc::kill(-(self.0.id() as i32), libc::SIGKILL);
            }
            let _ = self.0.wait();
        }
    }
}

fn quiet_run(
    root: &std::path::Path,
    config: &styr_core::checks::Config,
    log_dir: &std::path::Path,
    out: &mut impl std::io::Write,
    mut verdict: Option<&mut Verdict>,
) -> Result<bool> {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};
    let deadline = Instant::now() + Duration::from_secs(config.timeout_secs.unwrap_or(600));
    let mut all_pass = true;
    for (i, check) in config.checks.iter().enumerate() {
        let started = Instant::now();
        let log = log_dir.join(format!("{}.log", i + 1));
        let file = std::fs::File::create(&log)?;
        let mut status = "SKIPPED (timeout)".to_owned();
        let mut ok = false;
        if started < deadline {
            let shell = std::env::var_os("SHELL").unwrap_or_else(|| "/bin/sh".into());
            let child = Command::new(shell)
                .arg("-c")
                .arg(&check.run)
                .current_dir(root)
                .stdin(Stdio::null())
                .stdout(file.try_clone()?)
                .stderr(file)
                .env("CI", "true")
                .env("NO_COLOR", "1")
                .env("CARGO_TERM_COLOR", "never")
                .env(styr_core::workload::TURN_SLOT_ENV, "1")
                .process_group(0)
                .spawn();
            match child {
                Ok(child) => {
                    let mut child = CheckChild(child, true);
                    loop {
                        if let Some(result) = child.0.try_wait()? {
                            child.1 = false;
                            ok = result.success();
                            status = if ok {
                                "ok".into()
                            } else {
                                format!("FAILED ({result})")
                            };
                            break;
                        }
                        if Instant::now() >= deadline {
                            // Kill the process group, including descendants.
                            unsafe {
                                libc::kill(-(child.0.id() as i32), libc::SIGKILL);
                            }
                            child.0.wait()?;
                            child.1 = false;
                            status = "FAILED (timeout)".into();
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
                Err(e) => {
                    status = format!("FAILED (could not start: {e})");
                }
            }
        }
        if let Some(verdict) = verdict.as_deref_mut()
            && let Ok(file) = std::fs::File::open(&log)
        {
            // Line by line: a verbose build's log can be very large.
            use std::io::BufRead;
            for line in std::io::BufReader::new(file).split(b'\n') {
                let Ok(line) = line else { break };
                verdict.feed(&String::from_utf8_lossy(&line));
            }
        }
        if !ok {
            if let Some(verdict) = verdict.as_deref_mut() {
                verdict.fail_suite(&check.name);
            }
            all_pass = false;
            print_failures(&log, out)?;
        }
        writeln!(
            out,
            "[{}] {} ({}s) · log: {}",
            check.name,
            status,
            started.elapsed().as_secs(),
            log.display()
        )?;
    }
    Ok(all_pass)
}

/// Retain actual failure lines rather than successful test/build chatter.
/// If the runner uses an unknown format, give a small diagnostic tail.
fn print_failures(log: &std::path::Path, out: &mut impl std::io::Write) -> Result<()> {
    use std::io::{BufRead, BufReader};
    let mut tail = std::collections::VecDeque::new();
    let mut found = false;
    let mut panic_block = false;
    let mut panic_lines = 0;
    for bytes in BufReader::new(std::fs::File::open(log)?).split(b'\n') {
        let bytes = bytes?;
        let line = String::from_utf8_lossy(&bytes);
        let line = line.trim_end();
        let trimmed = line.trim_start();
        let lower = trimmed.to_ascii_lowercase();
        if line.starts_with("---- ") || line.contains("panicked at ") {
            if !panic_block {
                panic_lines = 0;
            }
            panic_block = true;
        }
        if trimmed == "failures:" || line.is_empty() {
            panic_block = false;
        }
        if panic_block {
            panic_lines += 1;
            if panic_lines == 201 {
                writeln!(out, "… panic output truncated; see full log")?;
            }
        }
        if panic_block && panic_lines <= 200
            || !panic_block
                && (line.contains("... FAILED")
                    || trimmed.starts_with("FAILED ")
                    || trimmed.starts_with("--- FAIL:")
                    || trimmed.starts_with("FAIL ")
                    || lower.starts_with("error:")
                    || lower.starts_with("error[")
                    || lower.contains(": error")
                    || trimmed.starts_with("--> ")
                    || lower.contains("assertion")
                    || lower.starts_with("assert ")
                    || trimmed.starts_with("E ")
                    || trimmed.starts_with("AssertionError"))
        {
            writeln!(out, "{}", line.chars().take(500).collect::<String>())?;
            found = true;
        }
        if tail.len() == 8 {
            tail.pop_front();
        }
        tail.push_back(line.chars().take(500).collect::<String>());
    }
    if !found {
        for line in tail {
            if !line.is_empty() {
                writeln!(out, "{line}")?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod quiet_tests {
    use super::*;
    #[test]
    fn panic_output_is_bounded_but_later_failures_are_visible() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("test.log");
        let text = format!(
            "thread panicked at src/lib.rs:42:\n{}\n\nerror: another failure\n",
            (0..500)
                .map(|n| format!("backtrace frame {n}"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        std::fs::write(&log, &text).unwrap();
        let mut out = Vec::new();
        print_failures(&log, &mut out).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(out.lines().count() <= 202);
        assert!(out.contains("truncated"));
        assert!(out.contains("error: another failure"));
        assert_eq!(std::fs::read_to_string(log).unwrap(), text);
    }

    #[test]
    fn prune_keeps_newest_runs_and_current_and_ignores_other_files() {
        let dir = tempfile::tempdir().unwrap();
        let now = std::time::SystemTime::now();
        for i in 0..55 {
            let run = dir.path().join(format!("run-{i:02}"));
            std::fs::create_dir(&run).unwrap();
            std::fs::File::open(&run)
                .unwrap()
                .set_modified(now - std::time::Duration::from_secs(60 - i))
                .unwrap();
        }
        let current = dir.path().join("run-current");
        std::fs::create_dir(&current).unwrap();
        let other = dir.path().join("keep-me");
        std::fs::create_dir(&other).unwrap();
        prune_logs(dir.path(), &current, 50).unwrap();
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 51);
        assert!(!dir.path().join("run-05").exists());
        assert!(dir.path().join("run-06").exists());
        assert!(current.exists() && other.exists());
    }

    #[test]
    fn prune_tolerates_disappearing_entries_and_other_errors_are_nonfatal() {
        let dir = tempfile::tempdir().unwrap();
        let run = dir.path().join("run-vanishing");
        std::fs::create_dir(&run).unwrap();
        let entry = std::fs::read_dir(dir.path())
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        std::fs::remove_dir(&run).unwrap();
        assert!(
            if_present(entry.metadata().and_then(|m| m.modified()))
                .unwrap()
                .is_none()
        );
        assert!(if_present::<()>(Err(std::io::ErrorKind::PermissionDenied.into())).is_err());
        let file = dir.path().join("not-a-directory");
        std::fs::write(&file, "").unwrap();
        assert!(prune_logs(&file, &run, 50).is_err());
        prune_logs_best_effort(&file, &run, 50);
    }

    #[test]
    fn child_guard_reaps_process_on_early_drop() {
        use std::os::unix::process::CommandExt;
        let child = std::process::Command::new("/bin/sh")
            .args(["-c", "sleep 30"])
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        drop(CheckChild(child, true));
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
    }

    #[test]
    fn quiet_output_keeps_failures_and_full_logs() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = styr_core::checks::parse_config(r#"
[[check]]
name = "pass"
run = "echo successful chatter"
[[check]]
name = "fail"
run = "printf 'test a ... ok\ntest example ... FAILED\nthread panicked at src/lib.rs:42:\nassertion failed\n'; exit 3"
"#).unwrap();
        let mut out = Vec::new();
        let mut verdict = Verdict::default();
        assert!(!quiet_run(dir.path(), &cfg, dir.path(), &mut out, Some(&mut verdict)).unwrap());
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("[pass] ok") && out.contains("[fail] FAILED"));
        assert!(
            out.contains("test example ... FAILED")
                && out.contains("src/lib.rs:42")
                && out.contains("assertion failed")
        );
        assert!(!out.contains("successful chatter") && !out.contains("test a ... ok"));
        assert_eq!(verdict.text(false), "failed: 1 test (example)");
        assert!(
            std::fs::read_to_string(dir.path().join("1.log"))
                .unwrap()
                .contains("successful chatter")
        );
    }
}
