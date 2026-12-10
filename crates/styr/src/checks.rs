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

/// Explicit, quiet check runner. Unlike the automatic daemon checks this
/// inherits the invoking agent's environment (notably CARGO_TARGET_DIR).
pub fn quiet() -> Result<()> {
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
    let config = styr_core::checks::parse_config(&std::fs::read_to_string(&path)?)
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
    let logs = styr_core::paths::Paths::resolve()
        .data_dir
        .join("check-logs");
    std::fs::create_dir_all(&logs)?;
    let log_dir = tempfile::Builder::new()
        .prefix("run-")
        .tempdir_in(logs)?
        .keep();
    let mut out = std::io::stdout().lock();
    if !quiet_run(&root, &config, &log_dir, &mut out)? {
        std::process::exit(1);
    }
    Ok(())
}

fn quiet_run(
    root: &std::path::Path,
    config: &styr_core::checks::Config,
    log_dir: &std::path::Path,
    out: &mut impl std::io::Write,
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
                .process_group(0)
                .spawn();
            match child {
                Ok(mut child) => {
                    loop {
                        if let Some(result) = child.try_wait()? {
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
                                libc::kill(-(child.id() as i32), libc::SIGKILL);
                            }
                            child.wait()?;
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
        if !ok {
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
    for bytes in BufReader::new(std::fs::File::open(log)?).split(b'\n') {
        let bytes = bytes?;
        let line = String::from_utf8_lossy(&bytes);
        let line = line.trim_end();
        let trimmed = line.trim_start();
        let lower = trimmed.to_ascii_lowercase();
        if line.starts_with("---- ") || line.contains("panicked at ") {
            panic_block = true;
        }
        if trimmed == "failures:" || line.is_empty() {
            panic_block = false;
        }
        if panic_block
            || line.contains("... FAILED")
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
            || trimmed.starts_with("AssertionError")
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
        assert!(!quiet_run(dir.path(), &cfg, dir.path(), &mut out).unwrap());
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("[pass] ok") && out.contains("[fail] FAILED"));
        assert!(
            out.contains("test example ... FAILED")
                && out.contains("src/lib.rs:42")
                && out.contains("assertion failed")
        );
        assert!(!out.contains("successful chatter") && !out.contains("test a ... ok"));
        assert!(
            std::fs::read_to_string(dir.path().join("1.log"))
                .unwrap()
                .contains("successful chatter")
        );
    }
}
