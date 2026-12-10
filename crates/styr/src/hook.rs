//! `styr hook <agent> <event>`: the helper every agent hook runs.
//!
//! Contract (do not break): it exits 0 and prints either nothing or one JSON object
//! from the daemon. Exit code 2 means "block" to Claude Code, so bad arguments, a
//! missing daemon, malformed stdin, timeouts and panics all end in a silent exit 0,
//! and the agent behaves exactly as without Styrman.
//!
//! The one exception: when the daemon explicitly answers with exit code 2 (an
//! `asyncRewake` hook delivering a prompt from the phone), it exits 2 with that stderr.

use std::io::{Read, Write};
use std::time::{Duration, Instant};
use styr_core::adapter::RawHook;
use styr_core::ids::AgentKind;
use styr_core::ipc::{Client, HookOutput, IpcError, MAX_FRAME_BYTES, forward_hook};
use styr_core::paths::Paths;

/// Hooks that wait in the background for the phone (`asyncRewake`); they reconnect
/// if the daemon restarts mid-wait instead of giving up.
const WAIT_EVENTS: &[&str] = &["StopWait"];
const RECONNECT_FOR: Duration = Duration::from_secs(3600);

pub fn main(args: &[String]) -> ! {
    if std::env::var("STYR_PROBE").as_deref() == Ok("1") {
        std::process::exit(0);
    }
    let debug = std::env::var_os("STYR_DEBUG").is_some();
    let out = std::panic::catch_unwind(|| run(args));
    let mut code = 0;
    match out {
        Ok(Ok(out)) => {
            if let Some(v) = out.stdout {
                let mut lock = std::io::stdout().lock();
                let _ = lock.write_all(v.to_string().as_bytes());
                let _ = lock.flush();
            }
            // Only exit 2 is ever passed through, and only on the daemon's say-so.
            if let Some(exit) = out.exit.filter(|e| e.code == 2) {
                let _ = std::io::stderr().write_all(exit.stderr.as_bytes());
                code = 2;
            }
        }
        Ok(Err(e)) if debug => eprintln!("styr hook: {e}"),
        _ => {}
    }
    std::process::exit(code)
}

fn run(args: &[String]) -> Result<HookOutput, String> {
    let [agent, event, ..] = args else {
        return Err("usage: styr hook <agent> <event>".into());
    };
    let agent: AgentKind = agent.parse()?;
    let mut buf = Vec::new();
    std::io::stdin()
        .take(MAX_FRAME_BYTES as u64)
        .read_to_end(&mut buf)
        .map_err(|e| e.to_string())?;
    let payload: serde_json::Value =
        serde_json::from_slice(&buf).map_err(|e| format!("stdin: {e}"))?;

    if let Some(path) = std::env::var_os("STYR_HOOK_RECORD") {
        record(&path, agent, event, &payload);
    }

    // Who is the agent process (and which version)? Only looked up where it can change.
    let lookup = matches!(event.as_str(), "SessionStart" | "UserPromptSubmit");
    let agent_pid = if lookup {
        // CLAUDE_PID is inherited by anything started from a Claude session (e.g. agy
        // run from Claude's shell), so only trust it for Claude's own hooks.
        let claude_pid = (agent == AgentKind::Claude)
            .then(|| {
                std::env::var("CLAUDE_PID")
                    .ok()
                    .and_then(|p| p.parse().ok())
            })
            .flatten();
        claude_pid.or_else(find_agent_pid)
    } else {
        None
    };
    let agent_version = (event == "SessionStart")
        .then(|| agent_pid.and_then(version_of_pid))
        .flatten();
    let hook = RawHook {
        agent,
        event: event.clone(),
        payload,
        launched_by_styr: std::env::var_os("STYR_LAUNCHED").is_some(),
        agent_pid,
        launch_id: launch_id(agent),
        agent_version,
        hook_timeout_secs: std::env::var("STYR_HOOK_TIMEOUT")
            .ok()
            .and_then(|s| s.parse().ok()),
    };
    // No client-side timeout: the agent's own per-hook timeout bounds us, and a
    // permission hook may legitimately wait for the phone.
    let client = Client::new(Paths::resolve().socket).with_timeout(None);
    if !WAIT_EVENTS.contains(&event.as_str()) {
        return forward_hook(&client, hook).map_err(|e| e.to_string());
    }
    // A background wait: if the daemon goes away mid-wait (restart), reconnect.
    // A daemon that is not running at the start means "no Styrman": give up at once.
    let started = Instant::now();
    loop {
        match forward_hook(&client, hook.clone()) {
            Ok(out) => return Ok(out),
            Err(IpcError::NotRunning(_)) if started.elapsed() < Duration::from_millis(500) => {
                return Err("daemon not running".into());
            }
            Err(e) if started.elapsed() > RECONNECT_FOR => return Err(e.to_string()),
            Err(_) => std::thread::sleep(Duration::from_secs(2)),
        }
    }
}

/// The `styr` terminal this hook's agent runs in, from the environment the wrapper
/// set. A Claude Code background session (`claude --bg`) started from inside a
/// wrapper inherits that environment but runs in Claude's own PTY host, not in the
/// wrapper's terminal: it must not claim it, or prompts meant for it would be typed
/// into whatever that terminal shows. So for Claude, the wrapper has to be one of
/// our ancestors. (Codex's shared server is matched to its terminal in the daemon.)
fn launch_id(agent: AgentKind) -> Option<String> {
    let launch = std::env::var("STYR_LAUNCH_ID")
        .ok()
        .filter(|s| !s.is_empty())?;
    if agent != AgentKind::Claude {
        return Some(launch);
    }
    let wrapper: Option<u32> = std::env::var("STYR_WRAPPER_PID")
        .ok()
        .and_then(|p| p.parse().ok());
    // Unknown (the process table can't be read): keep the launch, as before.
    match under_wrapper(std::os::unix::process::parent_id(), wrapper, proc_info) {
        Some(false) => None,
        _ => Some(launch),
    }
}

/// Whether `pid` or one of its ancestors is the wrapper: the process `wrapper`
/// names, or (from a wrapper too old to name itself) any process called `styr`.
/// None when an ancestor can't be read.
fn under_wrapper(
    mut pid: u32,
    wrapper: Option<u32>,
    info: impl Fn(u32) -> Option<(u32, String)>,
) -> Option<bool> {
    for _ in 0..64 {
        if pid <= 1 {
            return Some(false);
        }
        let (ppid, name) = info(pid)?;
        let found = match wrapper {
            Some(w) => pid == w,
            None => name == "styr",
        };
        if found {
            return Some(true);
        }
        pid = ppid;
    }
    None
}

/// A process's parent and short name.
#[cfg(target_os = "macos")]
fn proc_info(pid: u32) -> Option<(u32, String)> {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: `info` is a properly sized, writable proc_bsdinfo.
    let n = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTBSDINFO,
            0,
            (&raw mut info).cast(),
            size,
        )
    };
    if n != size {
        return None;
    }
    let name: Vec<u8> = info
        .pbi_comm
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    Some((info.pbi_ppid, String::from_utf8_lossy(&name).into_owned()))
}

#[cfg(not(target_os = "macos"))]
fn proc_info(pid: u32) -> Option<(u32, String)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (open, close) = (stat.find('(')?, stat.rfind(')')?);
    let name = stat[open + 1..close].to_owned();
    let ppid = stat[close + 2..].split_whitespace().nth(1)?.parse().ok()?;
    Some((ppid, name))
}

/// The agent process that ran this hook: our parent, skipping shell wrappers
/// (`sh -c`, the plugin's `styr-hook` shim).
fn find_agent_pid() -> Option<u32> {
    let mut pid = std::os::unix::process::parent_id();
    for _ in 0..4 {
        let out = std::process::Command::new("ps")
            .args(["-o", "ppid=,comm=", "-p", &pid.to_string()])
            .output()
            .ok()?;
        let line = String::from_utf8_lossy(&out.stdout);
        let (ppid, comm) = line.trim().split_once(char::is_whitespace)?;
        let name = comm.trim().rsplit('/').next()?.trim_start_matches('-');
        if matches!(name, "sh" | "bash" | "zsh" | "dash" | "styr-hook" | "env") {
            pid = ppid.trim().parse().ok()?;
            continue;
        }
        return (pid > 1).then_some(pid);
    }
    None
}

/// The agent's version from its executable's real path: Claude Code installs to
/// `…/claude/versions/<version>` and `claude` is a symlink to it. No process is run.
fn version_of_pid(pid: u32) -> Option<String> {
    let out = std::process::Command::new("ps")
        .args(["-o", "comm=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    let exe = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    let real = std::fs::canonicalize(&exe).ok()?;
    version_from_path(&real).or_else(|| version_from_cli(&real))
}

/// `<agent> --version` (agy's binary isn't versioned by path); first dotted number.
fn version_from_cli(exe: &std::path::Path) -> Option<String> {
    if exe.file_name()? != "agy" {
        return None;
    }
    let out = std::process::Command::new(exe)
        .arg("--version")
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    text.split_whitespace()
        .find(|w| {
            w.split('.').count() >= 2
                && w.split('.')
                    .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
        })
        .map(str::to_owned)
}

pub fn version_from_path(p: &std::path::Path) -> Option<String> {
    let name = p.file_name()?.to_str()?;
    let looks_like_version = name.split('.').count() >= 2
        && name
            .split('.')
            .all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()));
    looks_like_version.then(|| name.to_owned())
}

/// Append the raw invocation to a JSONL file (for building fixtures / debugging).
fn record(path: &std::ffi::OsStr, agent: AgentKind, event: &str, payload: &serde_json::Value) {
    let line = serde_json::json!({"agent": agent, "event": event, "payload": payload});
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(f, "{line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table<'a>(rows: &'a [(u32, u32, &'a str)]) -> impl Fn(u32) -> Option<(u32, String)> + 'a {
        |pid| {
            rows.iter()
                .find(|r| r.0 == pid)
                .map(|r| (r.1, r.2.to_owned()))
        }
    }

    #[test]
    fn a_hook_under_the_wrapper_keeps_its_terminal() {
        // hook sh <- claude <- styr (wrapper 20) <- zsh <- launchd
        let t = [
            (40, 30, "sh"),
            (30, 20, "claude"),
            (20, 10, "styr"),
            (10, 1, "zsh"),
        ];
        assert_eq!(under_wrapper(40, Some(20), table(&t)), Some(true));
        assert_eq!(under_wrapper(40, None, table(&t)), Some(true));
    }

    #[test]
    fn a_background_session_that_inherited_the_launch_does_not() {
        // claude --bg-pty-host was started from the wrapper but now hangs off launchd.
        let t = [(40, 30, "sh"), (30, 25, "claude"), (25, 1, "claude")];
        assert_eq!(under_wrapper(40, Some(20), table(&t)), Some(false));
        assert_eq!(under_wrapper(40, None, table(&t)), Some(false));
    }

    #[test]
    fn an_unreadable_ancestor_is_unknown() {
        let t = [(40, 30, "sh")];
        assert_eq!(under_wrapper(40, Some(20), table(&t)), None);
    }

    #[test]
    fn this_process_can_be_read() {
        let me = std::process::id();
        let (ppid, name) = proc_info(me).expect("own process");
        assert_eq!(ppid, std::os::unix::process::parent_id());
        assert!(!name.is_empty());
    }
}
