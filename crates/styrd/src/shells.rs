//! Your own terminal: a login shell on this machine, opened from the app.
//!
//! It is not an agent session: it isn't shared with peers, isn't in the session
//! list and keeps no history. The screen goes to the app the way an agent's live
//! terminal does (vt100 snapshots and diffs as base64 ANSI, `ServerMsg::ShellFrame`),
//! and only to the person who opened it. What's typed is never logged or stored;
//! opening and closing are (audit log, `AuditKind::Terminal`).
//!
//! A shell lives until it exits, the app closes it, styrd stops (its PTY closes,
//! so the shell gets a hangup), or nobody has typed in it or looked at it for
//! `IDLE`.

use crate::daemon::BusMsg;
use anyhow::{Context, Result, bail};
use base64::Engine as _;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use styr_core::phone::ShellInfo;
use tokio::sync::broadcast;

/// Open terminals per machine, for everyone together.
pub const MAX_SHELLS: usize = 8;
/// Screen changes are sent at most this often.
const FRAME_EVERY: Duration = Duration::from_millis(30);
/// A whole screen now and then, so a lost diff heals.
const FULL_FRAME_INTERVAL: Duration = Duration::from_secs(5);
/// A terminal nobody has typed in or looked at for this long is closed.
const IDLE: Duration = Duration::from_secs(12 * 3600);
/// One keystroke message at most (a paste).
pub const MAX_INPUT: usize = 64 * 1024;

pub struct Shell {
    pub info: ShellInfo,
    /// Whose it is: the person's id in team mode, else "" (you).
    owner: String,
    master: std::fs::File,
    pid: i32,
    parser: Mutex<vt100::Parser>,
    frames: Mutex<Frames>,
    dirty: AtomicBool,
    /// Bumped by attach and resize: the next frame is a whole screen.
    revision: AtomicU64,
    touched: Mutex<Instant>,
    closed: AtomicBool,
}

#[derive(Default)]
struct Frames {
    previous: Option<vt100::Screen>,
    full_at: Option<(Instant, u64)>,
}

type Map = Arc<Mutex<HashMap<String, Arc<Shell>>>>;

#[derive(Default)]
pub struct Shells {
    map: Map,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

fn nz(n: u16) -> std::num::NonZeroU16 {
    std::num::NonZeroU16::new(n).unwrap_or(std::num::NonZeroU16::MIN)
}

fn size(cols: u16, rows: u16) -> (u16, u16) {
    let cols = if cols == 0 { 80 } else { cols.clamp(20, 400) };
    let rows = if rows == 0 { 24 } else { rows.clamp(5, 200) };
    (cols, rows)
}

impl Shells {
    /// Start `program` as a login shell in `cwd`, `cols`×`rows` (0: 80×24).
    pub fn open(
        &self,
        bus: broadcast::Sender<BusMsg>,
        owner: &str,
        program: &str,
        cwd: &Path,
        cols: u16,
        rows: u16,
    ) -> Result<ShellInfo> {
        if !cwd.is_dir() {
            bail!("{} is not a folder", cwd.display());
        }
        if lock(&self.map).len() >= MAX_SHELLS {
            bail!("{MAX_SHELLS} terminals are open on this machine already; close one first");
        }
        let (cols, rows) = size(cols, rows);
        let (master, child) = spawn(program, cwd, cols, rows)?;
        let pid = child.id() as i32;
        let id = format!("sh-{}", ulid::Ulid::generate().to_string().to_lowercase());
        let name = Path::new(program)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| program.to_owned());
        let info = ShellInfo {
            id: id.clone(),
            cwd: cwd.display().to_string(),
            name,
            opened_ms: styr_core::event::now_ms(),
        };
        let shell = Arc::new(Shell {
            info: info.clone(),
            owner: owner.to_owned(),
            master,
            pid,
            parser: Mutex::new(vt100::Parser::new(nz(rows), nz(cols), 0)),
            frames: Mutex::default(),
            dirty: AtomicBool::new(true),
            revision: AtomicU64::new(0),
            touched: Mutex::new(Instant::now()),
            closed: AtomicBool::new(false),
        });
        lock(&self.map).insert(id.clone(), shell.clone());

        let reader = shell.master.try_clone().context("cloning the terminal")?;
        let (s, map, b) = (shell.clone(), self.map.clone(), bus.clone());
        std::thread::Builder::new()
            .name(format!("{id}-read"))
            .spawn(move || read_loop(s, reader, child, map, b))?;
        let s = shell;
        std::thread::Builder::new()
            .name(format!("{id}-frames"))
            .spawn(move || frame_loop(s, bus))?;
        Ok(info)
    }

    /// Someone's own terminal, if it's open.
    fn get(&self, id: &str, owner: &str) -> Result<Arc<Shell>> {
        lock(&self.map)
            .get(id)
            .filter(|s| s.owner == owner && !s.closed.load(Ordering::SeqCst))
            .cloned()
            .context("that terminal is closed")
    }

    pub fn list(&self, owner: &str) -> Vec<ShellInfo> {
        let mut out: Vec<ShellInfo> = lock(&self.map)
            .values()
            .filter(|s| s.owner == owner && !s.closed.load(Ordering::SeqCst))
            .map(|s| s.info.clone())
            .collect();
        out.sort_by_key(|i| i.opened_ms);
        out
    }

    /// Whether `id` is `owner`'s and open (the API checks before forwarding frames).
    pub fn owns(&self, id: &str, owner: &str) -> bool {
        self.get(id, owner).is_ok()
    }

    /// Send a whole screen next (a new viewer, or one that missed frames).
    pub fn attach(&self, id: &str, owner: &str) -> Result<ShellInfo> {
        let s = self.get(id, owner)?;
        s.touch();
        s.revision.fetch_add(1, Ordering::SeqCst);
        s.dirty.store(true, Ordering::SeqCst);
        Ok(s.info.clone())
    }

    /// `attach` for a viewer that already checked it may see `id`.
    pub fn reattach(&self, id: &str) -> bool {
        let Some(s) = lock(&self.map).get(id).cloned() else {
            return false;
        };
        s.revision.fetch_add(1, Ordering::SeqCst);
        s.dirty.store(true, Ordering::SeqCst);
        true
    }

    pub fn input(&self, id: &str, owner: &str, bytes: &[u8]) -> Result<()> {
        if bytes.len() > MAX_INPUT {
            bail!("too much input at once");
        }
        let s = self.get(id, owner)?;
        s.touch();
        (&s.master)
            .write_all(bytes)
            .context("writing to the terminal")
    }

    pub fn resize(&self, id: &str, owner: &str, cols: u16, rows: u16) -> Result<()> {
        let s = self.get(id, owner)?;
        s.touch();
        if (cols, rows) == (0, 0) {
            return Ok(());
        }
        let (cols, rows) = size(cols, rows);
        let mut parser = lock(&s.parser);
        if parser.screen().size() == (nz(rows), nz(cols)) {
            return Ok(());
        }
        let ws = winsize(cols, rows);
        // SAFETY: master is our open PTY master; ws lives through the call.
        if unsafe { libc::ioctl(s.master.as_raw_fd(), libc::TIOCSWINSZ, &ws) } != 0 {
            bail!("resizing: {}", std::io::Error::last_os_error());
        }
        parser.screen_mut().set_size(nz(rows), nz(cols));
        s.revision.fetch_add(1, Ordering::SeqCst);
        s.dirty.store(true, Ordering::SeqCst);
        Ok(())
    }

    /// Hang up the shell and everything it started.
    pub fn close(&self, id: &str, owner: &str) -> Result<ShellInfo> {
        let s = self.get(id, owner)?;
        s.hang_up();
        Ok(s.info.clone())
    }

    /// The screen as plain text (tests).
    #[cfg(test)]
    fn contents(&self, id: &str) -> String {
        lock(&lock(&self.map)[id].parser).screen().contents()
    }
}

impl Shell {
    fn touch(&self) {
        *lock(&self.touched) = Instant::now();
    }

    fn hang_up(&self) {
        // The shell leads its own session and process group (setsid).
        // SAFETY: plain kill(2) calls on our child's group and pid.
        unsafe {
            libc::kill(-self.pid, libc::SIGHUP);
            libc::kill(self.pid, libc::SIGHUP);
        }
    }

    /// The next frame to send: the whole screen, or what changed since the last.
    fn frame(&self) -> Option<(String, bool, u16, u16)> {
        let screen = lock(&self.parser).screen().clone();
        let revision = self.revision.load(Ordering::SeqCst);
        let now = Instant::now();
        let mut frames = lock(&self.frames);
        let diff_ok = frames
            .previous
            .as_ref()
            .is_some_and(|p| p.size() == screen.size())
            && frames.full_at.is_some_and(|(at, rev)| {
                rev == revision && now.duration_since(at) < FULL_FRAME_INTERVAL
            });
        let (bytes, full) = if diff_ok {
            let diff = screen.state_diff(frames.previous.as_ref().expect("checked"));
            if diff.is_empty() {
                return None;
            }
            (diff, false)
        } else {
            frames.full_at = Some((now, revision));
            (screen.state_formatted(), true)
        };
        let (rows, cols) = screen.size();
        frames.previous = Some(screen);
        Some((
            base64::engine::general_purpose::STANDARD.encode(bytes),
            full,
            cols.get(),
            rows.get(),
        ))
    }
}

fn winsize(cols: u16, rows: u16) -> libc::winsize {
    libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    }
}

fn cloexec(fd: i32) {
    // SAFETY: fcntl on an fd we own.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
    }
}

/// A PTY with `program -l` on its other end, as its own session with the PTY as
/// its controlling terminal (so job control and Ctrl-C work).
fn spawn(
    program: &str,
    cwd: &Path,
    cols: u16,
    rows: u16,
) -> Result<(std::fs::File, std::process::Child)> {
    let (mut master, mut slave) = (-1, -1);
    let mut ws = winsize(cols, rows);
    // SAFETY: openpty fills in two fds; the name and termios pointers may be null.
    let r = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut ws,
        )
    };
    if r != 0 {
        bail!("openpty failed: {}", std::io::Error::last_os_error());
    }
    // Agents and tmux sessions started later mustn't inherit either end.
    cloexec(master);
    cloexec(slave);
    // SAFETY: both fds were just opened and are owned here.
    let (master, slave) = unsafe {
        (
            std::fs::File::from_raw_fd(master),
            OwnedFd::from_raw_fd(slave),
        )
    };

    let mut cmd = std::process::Command::new(program);
    cmd.arg("-l")
        .current_dir(cwd)
        .stdin(slave.try_clone()?)
        .stdout(slave.try_clone()?)
        .stderr(slave)
        .env("TERM", "xterm-256color")
        .env("COLORTERM", "truecolor")
        .env("TERM_PROGRAM", "Styrman")
        .env_remove("TMUX")
        .env_remove("TMUX_PANE");
    if std::env::var_os("LANG").is_none() && std::env::var_os("LC_ALL").is_none() {
        // launchd and systemd give no locale; shells then mangle UTF-8.
        cmd.env("LANG", "en_US.UTF-8");
    }
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = cmd.spawn().with_context(|| format!("starting {program}"))?;
    Ok((master, child))
}

fn read_loop(
    shell: Arc<Shell>,
    mut reader: std::fs::File,
    mut child: std::process::Child,
    map: Map,
    bus: broadcast::Sender<BusMsg>,
) {
    let mut buf = [0u8; 16 * 1024];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                lock(&shell.parser).process(&buf[..n]);
                shell.dirty.store(true, Ordering::SeqCst);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            // EIO: the shell and everything holding the terminal are gone.
            Err(_) => break,
        }
    }
    let code = child.wait().ok().and_then(|s| s.code());
    // The last of the screen first, then the close.
    shell.dirty.store(true, Ordering::SeqCst);
    if let Some((data, full, cols, rows)) = shell.frame() {
        let _ = bus.send(BusMsg::ShellFrame(
            shell.info.id.clone(),
            data,
            full,
            cols,
            rows,
        ));
    }
    shell.closed.store(true, Ordering::SeqCst);
    lock(&map).remove(&shell.info.id);
    tracing::info!(shell = %shell.info.id, ?code, "terminal closed");
    let _ = bus.send(BusMsg::ShellClosed(shell.info.id.clone(), code));
}

fn frame_loop(shell: Arc<Shell>, bus: broadcast::Sender<BusMsg>) {
    while !shell.closed.load(Ordering::SeqCst) {
        std::thread::sleep(FRAME_EVERY);
        if lock(&shell.touched).elapsed() > IDLE {
            tracing::info!(shell = %shell.info.id, "closing an idle terminal");
            shell.hang_up();
        }
        if !shell.dirty.swap(false, Ordering::SeqCst) {
            continue;
        }
        if let Some((data, full, cols, rows)) = shell.frame() {
            let _ = bus.send(BusMsg::ShellFrame(
                shell.info.id.clone(),
                data,
                full,
                cols,
                rows,
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wait_for(shells: &Shells, id: &str, text: &str) {
        for _ in 0..500 {
            if shells.contents(id).contains(text) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("never saw {text:?} in:\n{}", shells.contents(id));
    }

    #[test]
    fn opens_echoes_resizes_and_closes() {
        let (bus, mut rx) = broadcast::channel(1024);
        let shells = Shells::default();
        let dir = tempfile::tempdir().unwrap();
        let info = shells.open(bus, "", "/bin/sh", dir.path(), 80, 24).unwrap();
        assert_eq!(info.name, "sh");
        assert_eq!(shells.list("").len(), 1);
        assert!(shells.list("someone else").is_empty());
        assert!(shells.input(&info.id, "someone else", b"x").is_err());

        shells.input(&info.id, "", b"echo h''i; pwd\r").unwrap();
        wait_for(&shells, &info.id, "hi\n");
        let real = std::fs::canonicalize(dir.path()).unwrap();
        wait_for(&shells, &info.id, &real.display().to_string());

        // A whole screen first, then at the new size after a resize.
        let mut frames = vec![];
        let mut collect_until = |want: (bool, u16, u16), frames: &mut Vec<_>| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !frames.contains(&want) && Instant::now() < deadline {
                match rx.try_recv() {
                    Ok(BusMsg::ShellFrame(id, _, full, cols, rows)) => {
                        assert_eq!(id, info.id);
                        frames.push((full, cols, rows));
                    }
                    Ok(_) => {}
                    Err(_) => std::thread::sleep(Duration::from_millis(10)),
                }
            }
        };
        collect_until((true, 80, 24), &mut frames);
        assert_eq!(frames.first(), Some(&(true, 80, 24)), "{frames:?}");

        shells.resize(&info.id, "", 100, 30).unwrap();
        shells.input(&info.id, "", b"stty size\r").unwrap();
        wait_for(&shells, &info.id, "30 100");
        collect_until((true, 100, 30), &mut frames);
        assert!(frames.contains(&(true, 100, 30)), "{frames:?}");
        drop(collect_until);

        shells.close(&info.id, "").unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match rx.try_recv() {
                Ok(BusMsg::ShellClosed(id, _)) if id == info.id => break,
                Ok(_) => {}
                Err(_) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10))
                }
                Err(e) => panic!("no close: {e:?}"),
            }
        }
        assert!(shells.list("").is_empty());
        assert!(shells.input(&info.id, "", b"x").is_err());
    }

    #[test]
    fn exit_closes_it_with_the_status() {
        let (bus, mut rx) = broadcast::channel(1024);
        let shells = Shells::default();
        let info = shells
            .open(bus, "", "/bin/sh", Path::new("/"), 0, 0)
            .unwrap();
        shells.input(&info.id, "", b"exit 3\r").unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let code = loop {
            match rx.try_recv() {
                Ok(BusMsg::ShellClosed(_, code)) => break code,
                Ok(_) => {}
                Err(_) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10))
                }
                Err(e) => panic!("no close: {e:?}"),
            }
        };
        assert_eq!(code, Some(3));
    }

    #[test]
    fn a_missing_folder_is_refused() {
        let (bus, _rx) = broadcast::channel(8);
        let err = Shells::default()
            .open(bus, "", "/bin/sh", Path::new("/no/such/folder"), 80, 24)
            .unwrap_err();
        assert!(err.to_string().contains("not a folder"), "{err}");
    }
}
