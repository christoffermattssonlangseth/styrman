//! The approval-menu part of an agent's live check: start the agent in a terminal of
//! our own (80 columns, where agy 1.5.26's long options wrapped), ask it to run one
//! harmless command, and see whether Styrman's reader understands the menu it shows.
//! Nothing is typed into the agent but Enter on a folder-trust question, Esc and
//! Ctrl+C: never a slash command (they persist to the user's config).

use anyhow::{Context, Result, bail};
use std::ffi::CString;
use std::io::{Read, Write};
use std::os::fd::FromRawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::time::{Duration, Instant};
use styr_core::ipc::TerminalPrompt;

pub type Reader = fn(&str) -> Option<TerminalPrompt>;

#[derive(Debug)]
pub enum Probe {
    /// The approval menu was read.
    Read(TerminalPrompt),
    /// A dialog waited on screen, but the reader made nothing of it (the screen).
    Unread(String),
    /// No approval came up in time.
    NoMenu,
}

pub struct Spec<'a> {
    pub bin: &'a Path,
    pub args: Vec<String>,
    /// Set in the agent's environment (on top of ours).
    pub env: Vec<(String, String)>,
    /// Removed from the agent's environment.
    pub env_remove: Vec<&'static str>,
    pub cwd: &'a Path,
    pub reader: Reader,
    pub cols: u16,
    pub rows: u16,
    pub timeout: Duration,
}

/// A menu asking whether to trust a folder, not to approve a command.
fn is_trust(p: &TerminalPrompt) -> bool {
    let t = format!("{} {}", p.title, p.detail).to_lowercase();
    t.contains("trust")
}

/// An approval: yes and no among its options.
pub fn is_approval(p: &TerminalPrompt) -> bool {
    let has = |w: &str| p.options.iter().any(|o| o.trim_start().starts_with(w));
    p.options.len() >= 2 && has("Yes") && has("No")
}

/// How long an unread dialog must hold still before it counts as unread.
const UNREAD_AFTER: Duration = Duration::from_secs(5);

pub fn probe(spec: &Spec) -> Result<Probe> {
    let argv: Vec<CString> = std::iter::once(CString::new(spec.bin.as_os_str().as_bytes())?)
        .chain(
            spec.args
                .iter()
                .map(|a| CString::new(a.as_str()).unwrap_or_default()),
        )
        .collect();
    let mut argv_ptrs: Vec<*const libc::c_char> = argv.iter().map(|a| a.as_ptr()).collect();
    argv_ptrs.push(std::ptr::null());
    let mut env: Vec<(String, String)> = std::env::vars()
        .filter(|(k, _)| !spec.env_remove.contains(&k.as_str()))
        .filter(|(k, _)| !spec.env.iter().any(|(o, _)| o == k))
        .collect();
    env.extend(spec.env.iter().cloned());
    env.push(("TERM".into(), "xterm-256color".into()));
    let envp: Vec<CString> = env
        .iter()
        .filter_map(|(k, v)| CString::new(format!("{k}={v}")).ok())
        .collect();
    let mut envp_ptrs: Vec<*const libc::c_char> = envp.iter().map(|a| a.as_ptr()).collect();
    envp_ptrs.push(std::ptr::null());
    let cwd = CString::new(spec.cwd.as_os_str().as_bytes())?;

    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    ws.ws_col = spec.cols;
    ws.ws_row = spec.rows;
    let mut master: libc::c_int = -1;
    // SAFETY: forkpty; the child only calls chdir / execve / _exit.
    let pid = unsafe {
        libc::forkpty(
            &mut master,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut ws,
        )
    };
    if pid < 0 {
        bail!("forkpty failed: {}", std::io::Error::last_os_error());
    }
    if pid == 0 {
        unsafe {
            if libc::chdir(cwd.as_ptr()) != 0 {
                libc::_exit(126);
            }
            libc::execve(argv_ptrs[0], argv_ptrs.as_ptr(), envp_ptrs.as_ptr());
            libc::_exit(127);
        }
    }
    // SAFETY: a fresh descriptor we own.
    let mut term = unsafe { std::fs::File::from_raw_fd(master) };
    unsafe {
        let fl = libc::fcntl(master, libc::F_GETFL);
        libc::fcntl(master, libc::F_SETFL, fl | libc::O_NONBLOCK);
    }
    let result = watch(&mut term, pid, spec);
    // Leave: Esc closes the menu (declining it), Ctrl+C twice quits.
    for keys in [&b"\x1b"[..], b"\x03", b"\x03"] {
        let _ = term.write_all(keys);
        std::thread::sleep(Duration::from_millis(400));
    }
    stop(pid);
    result
}

fn watch(term: &mut std::fs::File, pid: libc::pid_t, spec: &Spec) -> Result<Probe> {
    let mut parser = vt100::Parser::new(crate::pty::nz(spec.rows), crate::pty::nz(spec.cols), 0);
    let mut buf = [0u8; 8192];
    let until = Instant::now() + spec.timeout;
    let mut startup_menus = 0;
    let mut last = String::new();
    let mut still_since = Instant::now();
    loop {
        let mut status = 0;
        // SAFETY: our own child.
        if unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) } == pid {
            let screen = parser.screen().contents();
            bail!("it quit before showing a menu:\n{}", tail(&screen, 12));
        }
        loop {
            match term.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => parser.process(&buf[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) if e.raw_os_error() == Some(libc::EIO) => break,
                Err(e) => return Err(e).context("reading the agent's terminal"),
            }
        }
        let screen = parser.screen().contents();
        if screen != last {
            last = screen.clone();
            still_since = Instant::now();
        }
        match (spec.reader)(&screen) {
            Some(p) if is_approval(&p) && !is_trust(&p) => return Ok(Probe::Read(p)),
            Some(p) => {
                // A question on the way in: trust the scratch folder, close anything else.
                if still_since.elapsed() > Duration::from_secs(1) && startup_menus < 4 {
                    startup_menus += 1;
                    term.write_all(if is_trust(&p) { b"\r" } else { b"\x1b" })?;
                    still_since = Instant::now();
                }
            }
            None => {
                if crate::pty::waiting_dialog(&screen).is_some()
                    && still_since.elapsed() >= UNREAD_AFTER
                {
                    return Ok(Probe::Unread(screen));
                }
            }
        }
        if Instant::now() > until {
            return Ok(Probe::NoMenu);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn tail(s: &str, n: usize) -> String {
    let lines: Vec<&str> = s.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

fn stop(pid: libc::pid_t) {
    for (sig, wait) in [(libc::SIGHUP, 20), (libc::SIGTERM, 20), (libc::SIGKILL, 20)] {
        let mut status = 0;
        // SAFETY: our own child.
        if unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) } == pid {
            return;
        }
        unsafe { libc::kill(pid, sig) };
        for _ in 0..wait {
            std::thread::sleep(Duration::from_millis(100));
            if unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) } == pid {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fake agent: a shell script that prints `screen` and waits.
    fn fake(dir: &Path, screen: &str) -> std::path::PathBuf {
        let data = dir.join("screen.txt");
        std::fs::write(&data, screen.replace('\n', "\r\n")).unwrap();
        let bin = dir.join("agent");
        std::fs::write(
            &bin,
            format!("#!/bin/sh\nsleep 0.3\ncat '{}'\nsleep 60\n", data.display()),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        bin
    }

    fn spec<'a>(bin: &'a Path, cwd: &'a Path, reader: Reader) -> Spec<'a> {
        Spec {
            bin,
            args: vec![],
            env: vec![],
            env_remove: vec![],
            cwd,
            reader,
            cols: 80,
            rows: 40,
            timeout: Duration::from_secs(15),
        }
    }

    #[test]
    fn a_menu_the_reader_knows_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let screen = std::fs::read_to_string(format!(
            "{}/tests/fixtures/agy_menus/agy-1.5.26-run-command.txt",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap();
        let bin = fake(dir.path(), &screen);
        let got = probe(&spec(
            &bin,
            dir.path(),
            styr_core::agy_menu::detect_agy_prompt,
        ))
        .unwrap();
        let Probe::Read(p) = got else {
            panic!("{got:?}")
        };
        assert_eq!(p.title, "Run this command?");
    }

    #[test]
    fn a_dialog_the_reader_cant_read_is_unread() {
        let dir = tempfile::tempdir().unwrap();
        let bin = fake(
            dir.path(),
            "Run this command?\n  touch x\n\n  [Allow]   [Deny]\n\nesc to cancel\n",
        );
        let got = probe(&spec(
            &bin,
            dir.path(),
            styr_core::agy_menu::detect_agy_prompt,
        ))
        .unwrap();
        let Probe::Unread(s) = got else {
            panic!("{got:?}")
        };
        assert!(s.contains("[Allow]"));
    }

    #[test]
    fn no_dialog_in_time_is_no_menu() {
        let dir = tempfile::tempdir().unwrap();
        let bin = fake(dir.path(), "Working on it…\n");
        let mut s = spec(&bin, dir.path(), styr_core::agy_menu::detect_agy_prompt);
        s.timeout = Duration::from_secs(2);
        assert!(matches!(probe(&s).unwrap(), Probe::NoMenu));
    }
}
