use std::io::{Read, Seek};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use styr_core::budget::{BudgetOut, limit_hit};
use styr_core::ids::AgentKind;

pub(crate) const INTERVAL_MS: i64 = 30 * 60_000;
pub(crate) const RETRY_MS: i64 = 5 * 60_000;

fn temporary(path: &std::path::Path) -> bool {
    let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    [
        std::env::temp_dir(),
        "/tmp".into(),
        "/private/tmp".into(),
        "/private/var/folders".into(),
    ]
    .iter()
    .any(|root| path.starts_with(root.canonicalize().unwrap_or_else(|_| root.clone())))
}

#[cfg(not(test))]
pub(crate) fn isolated(data_dir: Option<&std::path::Path>) -> bool {
    std::env::var_os("STYR_HOME").is_some_and(|path| temporary(std::path::Path::new(&path)))
        || data_dir.is_none_or(temporary)
}

#[cfg(not(test))]
pub(crate) fn disabled(data_dir: Option<&std::path::Path>) -> bool {
    std::env::var("STYR_NO_PROBE").as_deref() == Ok("1") || isolated(data_dir)
}

#[derive(Debug)]
pub(crate) enum Result {
    Available,
    Limited(BudgetOut),
    Unknown,
}

pub(crate) type Probe = dyn Fn(AgentKind, i64) -> Result + Send + Sync;

#[cfg(not(test))]
pub(crate) fn run(agent: AgentKind, now: i64) -> Result {
    let args: &[&str] = match agent {
        AgentKind::Claude => &[
            "-p",
            "--no-session-persistence",
            "--tools",
            "",
            "--model",
            "haiku",
        ],
        AgentKind::Codex => &[
            "exec",
            "--ephemeral",
            "--skip-git-repo-check",
            "--sandbox",
            "read-only",
        ],
        AgentKind::Antigravity => &["-p"],
        _ => return Result::Unknown,
    };
    let Some(program) = crate::gatekeeper::real_bin(crate::budget::agent_name(agent)) else {
        return Result::Unknown;
    };
    run_command(&program, args, now).unwrap_or(Result::Unknown)
}

fn run_command(program: &std::path::Path, args: &[&str], now: i64) -> std::io::Result<Result> {
    let scratch = tempfile::tempdir()?;
    let mut output = tempfile::tempfile_in(scratch.path())?;
    let mut child = Command::new(program)
        .args(args)
        .arg("Reply OK.")
        .current_dir(scratch.path())
        .env("STYR_PROBE", "1")
        .env_remove("STYR_LAUNCH_ID")
        .env_remove("CLAUDECODE")
        .stdin(Stdio::null())
        .stdout(output.try_clone()?)
        .stderr(output.try_clone()?)
        .process_group(0)
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            _ => {
                // A provider CLI can spawn helpers. Reap the whole process group.
                unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
                let _ = child.wait();
                return Ok(Result::Unknown);
            }
        }
    };
    let len = output.metadata()?.len();
    output.seek(std::io::SeekFrom::Start(len.saturating_sub(32_768)))?;
    let mut bytes = Vec::new();
    output.take(32_768).read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes);
    // Look at individual diagnostics so a stack trace cannot hide a limit error.
    if let Some((line, until_ms)) = text
        .lines()
        .rev()
        .filter_map(|line| {
            limit_hit(line, now, crate::budget::local_offset(now)).map(|hit| (line, hit.until_ms))
        })
        .max_by_key(|(_, until)| until.is_some())
    {
        return Ok(Result::Limited(BudgetOut {
            until_ms,
            seen_at_ms: now,
            message: crate::budget::one_line(line),
            source: "probe".into(),
        }));
    }
    Ok(
        if status.success()
            && text.lines().any(|line| {
                let line = line.trim().to_ascii_lowercase();
                !line.is_empty() && !line.starts_with("error:") && !line.starts_with("fatal:")
            })
        {
            Result::Available
        } else {
            Result::Unknown
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn temp_data_directories_disable_real_probes() {
        let temp = tempfile::tempdir().unwrap();
        assert!(temporary(temp.path()));
        assert!(temporary(Path::new("/private/tmp")));
    }

    #[test]
    fn probe_classifies_fake_process_output() {
        let fake = Path::new("/bin/sh");
        let at = 100_000;
        assert!(matches!(
            run_command(fake, &["-c", "echo OK"], at).unwrap(),
            Result::Available
        ));
        for reply in ["OK.", "OK!", "Ok", "Yes, ready."] {
            let script = format!("echo '{reply}'");
            assert!(matches!(
                run_command(fake, &["-c", &script], at).unwrap(),
                Result::Available
            ));
        }
        assert!(matches!(
            run_command(fake, &["-c", "echo 'Error: failed'"], at).unwrap(),
            Result::Unknown
        ));
        assert!(matches!(
            run_command(fake, &["-c", "test \"$STYR_PROBE\" = 1 && echo OK"], at).unwrap(),
            Result::Available
        ));
        assert!(matches!(
            run_command(fake, &["-c", "exit 1"], at).unwrap(),
            Result::Unknown
        ));
        let result = run_command(
            fake,
            &[
                "-c",
                "echo 'HTTP 429: Individual quota reached. Resets in 64h' >&2; exit 1",
            ],
            at,
        )
        .unwrap();
        let Result::Limited(out) = result else {
            panic!("expected quota error, got {result:?}");
        };
        assert_eq!(out.until_ms, Some(at + 64 * 3_600_000));
        assert_eq!(out.source, "probe");
    }
}
