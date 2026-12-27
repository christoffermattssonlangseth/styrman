//! Your own terminal: a login shell on this machine, opened from the app.
//!
//! Styrman streams the live screen to authorized viewers and audits the terminal
//! lifecycle. The login shell uses its usual history settings.

use crate::daemon::BusMsg;
use anyhow::{Context, Result, bail};
use base64::Engine as _;
use std::collections::HashMap;
use std::io::{ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};
use styr_core::audit::{AuditEntry, AuditKind};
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
const INPUT_QUEUE: usize = 8;
const CLOSE_GRACE: Duration = Duration::from_millis(250);

#[derive(Clone, Default)]
pub(crate) struct ShellActor {
    pub device: String,
    pub person: Option<String>,
}

impl ShellActor {
    fn audit(&self, detail: String) -> AuditEntry {
        let mut entry = AuditEntry::new(AuditKind::Terminal, detail).device(&self.device);
        if let Some(person) = &self.person {
            entry = entry.person(person);
        }
        entry
    }
}

enum CloseReason {
    Requested(ShellActor),
    Idle,
    Shutdown,
    Revoked,
}

impl CloseReason {
    fn label(&self) -> &'static str {
        match self {
            Self::Requested(_) => "close requested",
            Self::Idle => "idle timeout",
            Self::Shutdown => "daemon shutdown",
            Self::Revoked => "access revoked",
        }
    }
}

pub struct Shell {
    pub info: ShellInfo,
    /// Whose it is: the person's id in team mode, else "" (you).
    owner: String,
    master: std::fs::File,
    pid: libc::pid_t,
    input: mpsc::SyncSender<Vec<u8>>,
    closing: Mutex<Option<CloseReason>>,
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
    workers: Mutex<Vec<std::thread::JoinHandle<()>>>,
    stopping: AtomicBool,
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
    pub(crate) fn open(
        &self,
        bus: broadcast::Sender<BusMsg>,
        owner: &str,
        program: &str,
        cwd: &Path,
        dimensions: (u16, u16),
        actor: ShellActor,
        audit: impl Fn(AuditEntry) + Send + 'static,
    ) -> Result<ShellInfo> {
        if !cwd.is_dir() {
            bail!("{} is not a folder", cwd.display());
        }
        let mut workers = lock(&self.workers);
        if self.stopping.load(Ordering::SeqCst) {
            bail!("the daemon is shutting down");
        }
        workers.retain(|worker| !worker.is_finished());
        let mut map = lock(&self.map);
        if map.len() >= MAX_SHELLS {
            bail!("{MAX_SHELLS} terminals are open on this machine already; close one first");
        }
        let (cols, rows) = size(dimensions.0, dimensions.1);
        let (start, started) = mpsc::channel();
        let (input, pending_input) = mpsc::sync_channel(INPUT_QUEUE);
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
        let worker_map = self.map.clone();
        let worker = std::thread::Builder::new()
            .name(format!("{id}-pty"))
            .spawn(move || {
                if let Ok((shell, child)) = started.recv() {
                    run_shell(shell, child, pending_input, worker_map, bus, actor, audit);
                }
            })?;
        let (master, child) = spawn(program, cwd, cols, rows)?;
        let shell = Arc::new(Shell {
            info: info.clone(),
            owner: owner.to_owned(),
            master,
            pid: child.id() as libc::pid_t,
            input,
            closing: Mutex::default(),
            parser: Mutex::new(vt100::Parser::new(nz(rows), nz(cols), 0)),
            frames: Mutex::default(),
            dirty: AtomicBool::new(true),
            revision: AtomicU64::new(0),
            touched: Mutex::new(Instant::now()),
            closed: AtomicBool::new(false),
        });
        map.insert(id, shell.clone());
        // The worker is waiting for its PTY and child.
        start.send((shell, child)).expect("terminal worker waiting");
        workers.push(worker);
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

    /// Reattach only to your own shell at its prompt, in the requested
    /// directory. If the foreground job or cwd cannot be checked, start fresh.
    pub(crate) fn reuse(&self, owner: &str, folder: &Path, except: &[String]) -> Option<ShellInfo> {
        let map = lock(&self.map);
        let shell = map
            .values()
            .filter(|s| {
                s.owner == owner
                    && !except.contains(&s.info.id)
                    && !s.closed.load(Ordering::SeqCst)
                    && lock(&s.closing).is_none()
                    && s.at_prompt_in(folder)
            })
            .max_by_key(|s| s.info.opened_ms)?;
        shell.touch();
        shell.revision.fetch_add(1, Ordering::SeqCst);
        shell.dirty.store(true, Ordering::SeqCst);
        let mut info = shell.info.clone();
        info.cwd = folder.display().to_string();
        Some(info)
    }

    /// Send a whole screen next (a new viewer, or one that missed frames).
    pub fn attach(&self, id: &str, owner: &str) -> Result<ShellInfo> {
        let s = self.get(id, owner)?;
        s.touch();
        s.revision.fetch_add(1, Ordering::SeqCst);
        s.dirty.store(true, Ordering::SeqCst);
        Ok(s.info.clone())
    }

    pub fn input(&self, id: &str, owner: &str, bytes: Vec<u8>) -> Result<()> {
        if bytes.len() > MAX_INPUT {
            bail!("too much input at once");
        }
        let s = self.get(id, owner)?;
        let closing = lock(&s.closing);
        if closing.is_some() || s.closed.load(Ordering::SeqCst) {
            bail!("that terminal is closed");
        }
        s.input.try_send(bytes).map_err(|error| match error {
            mpsc::TrySendError::Full(_) => anyhow::anyhow!("terminal input queue is full"),
            mpsc::TrySendError::Disconnected(_) => anyhow::anyhow!("that terminal is closed"),
        })?;
        s.touch();
        Ok(())
    }

    pub fn resize(&self, id: &str, owner: &str, cols: u16, rows: u16) -> Result<()> {
        let s = self.get(id, owner)?;
        let closing = lock(&s.closing);
        if closing.is_some() || s.closed.load(Ordering::SeqCst) {
            bail!("that terminal is closed");
        }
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

    pub(crate) fn close(&self, id: &str, owner: &str, actor: ShellActor) -> Result<()> {
        let mut map = lock(&self.map);
        let shell = map
            .get(id)
            .filter(|s| s.owner == owner)
            .context("that terminal is closed")?;
        *lock(&shell.closing) = Some(CloseReason::Requested(actor));
        map.remove(id);
        Ok(())
    }

    /// The shell processes of open terminals whose owner passes `keep`.
    pub(crate) fn pids_of(&self, keep: impl Fn(&str) -> bool) -> Vec<u32> {
        lock(&self.map)
            .values()
            .filter(|s| !s.closed.load(Ordering::SeqCst) && keep(&s.owner))
            .filter_map(|s| u32::try_from(s.pid).ok())
            .collect()
    }

    /// Close every terminal whose owner fails `keep` (access was revoked).
    pub(crate) fn close_unless(&self, keep: impl Fn(&str) -> bool) {
        let mut map = lock(&self.map);
        map.retain(|_, shell| {
            if keep(&shell.owner) {
                return true;
            }
            *lock(&shell.closing) = Some(CloseReason::Revoked);
            false
        });
    }

    pub(crate) fn shutdown(&self) {
        let mut workers = lock(&self.workers);
        self.stopping.store(true, Ordering::SeqCst);
        {
            let mut map = lock(&self.map);
            for (_, shell) in map.drain() {
                *lock(&shell.closing) = Some(CloseReason::Shutdown);
            }
        }
        for worker in workers.drain(..) {
            let _ = worker.join();
        }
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

impl Shell {
    fn at_prompt_in(&self, folder: &Path) -> bool {
        // The login shell is the session/process-group leader. A foreground
        // program normally owns a different group; do not disrupt that job.
        let foreground = unsafe { libc::tcgetpgrp(self.master.as_raw_fd()) };
        foreground == self.pid && process_cwd(self.pid).as_deref() == Some(folder)
    }
}

#[cfg(target_os = "linux")]
fn process_cwd(pid: libc::pid_t) -> Option<std::path::PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
}

#[cfg(target_os = "macos")]
fn process_cwd(pid: libc::pid_t) -> Option<std::path::PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let mut info: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of_val(&info) as libc::c_int;
    // SAFETY: info is a zero-initialized, correctly sized writable struct.
    let read = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            (&raw mut info).cast(),
            size,
        )
    };
    if read != size {
        return None;
    }
    let path: Vec<u8> = info
        .pvi_cdir
        .vip_path
        .iter()
        .flatten()
        .map(|&c| c as u8)
        .take_while(|&c| c != 0)
        .collect();
    if path.is_empty() {
        return None;
    }
    Some(std::ffi::OsStr::from_bytes(&path).into())
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn process_cwd(_pid: libc::pid_t) -> Option<std::path::PathBuf> {
    None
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
    if crate::launcher::launches_off() {
        bail!("this daemon starts nothing on the Mac (STYR_NO_LAUNCH)");
    }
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

    // The worker must be able to check for Close even if the slave stops
    // consuming input. All operations on the master use nonblocking I/O.
    if unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } == -1 {
        return Err(std::io::Error::last_os_error()).context("setting nonblocking PTY mode");
    }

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

fn signal_shell(pid: i32, signal: i32) {
    // The worker owns the child and does not reap it before the last signal.
    // The foreground job can have its own process group within the PTY session.
    unsafe {
        libc::kill(-pid, signal);
        libc::kill(pid, signal);
    }
}

fn signal_foreground(master: &std::fs::File, pid: i32, signal: i32) {
    unsafe {
        let group = libc::tcgetpgrp(master.as_raw_fd());
        if group > 0 && group != pid {
            libc::kill(-group, signal);
        }
    }
}

fn run_shell(
    shell: Arc<Shell>,
    mut child: std::process::Child,
    input: mpsc::Receiver<Vec<u8>>,
    map: Map,
    bus: broadcast::Sender<BusMsg>,
    actor: ShellActor,
    audit: impl Fn(AuditEntry),
) {
    audit(actor.audit(format!(
        "opened a terminal ({}) in {}",
        shell.info.name, shell.info.cwd
    )));
    let pid = child.id() as i32;
    let mut buf = [0; 16 * 1024];
    let mut pending = Vec::new();
    let mut written = 0;
    let mut escalation = None;
    let status = loop {
        {
            let mut map = lock(&map);
            let mut closing = lock(&shell.closing);
            if closing.is_none() && lock(&shell.touched).elapsed() > IDLE {
                *closing = Some(CloseReason::Idle);
                map.remove(&shell.info.id);
            }
            if closing.is_some() {
                let signal = match escalation {
                    None => Some(libc::SIGHUP),
                    Some((sent, at)) if Instant::now().duration_since(at) >= CLOSE_GRACE => {
                        Some(if sent == libc::SIGHUP {
                            libc::SIGTERM
                        } else {
                            libc::SIGKILL
                        })
                    }
                    _ => None,
                };
                if let Some(signal) = signal {
                    signal_foreground(&shell.master, pid, signal);
                    signal_shell(pid, signal);
                    escalation = Some((signal, Instant::now()));
                    if signal == libc::SIGKILL {
                        break None;
                    }
                }
            } else {
                match child.try_wait() {
                    Ok(None) => {}
                    result => {
                        shell.closed.store(true, Ordering::SeqCst);
                        map.remove(&shell.info.id);
                        break Some(result);
                    }
                }
                if written == pending.len() {
                    pending = input.try_recv().unwrap_or_default();
                    written = 0;
                }
                if written < pending.len() {
                    if let Ok(n) = (&shell.master).write(&pending[written..]) {
                        written += n;
                    }
                }
            }
        }
        read_screen(&shell, &mut buf);
        send_frame(&shell, &bus);
        std::thread::sleep(FRAME_EVERY);
    };

    read_screen(&shell, &mut buf);
    send_frame(&shell, &bus);
    let status = status
        .unwrap_or_else(|| child.wait().map(Some))
        .ok()
        .flatten();
    let code = status.and_then(|status| status.code());
    let closing = lock(&shell.closing);
    let audit_actor = match closing.as_ref() {
        Some(CloseReason::Requested(requester)) => requester,
        _ => &actor,
    };
    let reason = closing.as_ref().map_or("shell exited", CloseReason::label);
    let outcome = status.map_or_else(
        || "exit status unavailable".into(),
        |status| status.to_string(),
    );
    audit(audit_actor.audit(format!(
        "closed the terminal in {} ({reason}, {outcome})",
        shell.info.cwd
    )));
    let _ = bus.send(BusMsg::ShellClosed(shell.info.id.clone(), code));
}

fn read_screen(shell: &Shell, buf: &mut [u8]) {
    // Bound the work per tick so a flood of output cannot starve Close.
    for _ in 0..16 {
        match (&shell.master).read(buf) {
            Ok(0) => break,
            Ok(n) => {
                lock(&shell.parser).process(&buf[..n]);
                shell.dirty.store(true, Ordering::SeqCst);
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}

fn send_frame(shell: &Shell, bus: &broadcast::Sender<BusMsg>) {
    if shell.dirty.swap(false, Ordering::SeqCst)
        && let Some((data, full, cols, rows)) = shell.frame()
    {
        let _ = bus.send(BusMsg::ShellFrame(
            shell.info.id.clone(),
            data,
            full,
            cols,
            rows,
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_open(
        shells: &Shells,
        bus: broadcast::Sender<BusMsg>,
        cwd: &Path,
        cols: u16,
        rows: u16,
    ) -> Result<ShellInfo> {
        shells.open(
            bus,
            "",
            "/bin/sh",
            cwd,
            (cols, rows),
            ShellActor::default(),
            |_| {},
        )
    }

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
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn reuses_only_idle_shells_in_the_current_folder() {
        let (bus, _) = broadcast::channel(1024);
        let shells = Shells::default();
        let dir = tempfile::tempdir().unwrap();
        let folder = std::fs::canonicalize(dir.path()).unwrap();
        let other = tempfile::tempdir().unwrap();
        let other_folder = std::fs::canonicalize(other.path()).unwrap();
        let info = test_open(&shells, bus, &folder, 80, 24).unwrap();
        let shell = shells.get(&info.id, "").unwrap();
        for _ in 0..100 {
            if shell.at_prompt_in(&folder) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(shells.reuse("", &folder, &[]).unwrap().id, info.id);
        assert!(shells.reuse("other owner", &folder, &[]).is_none());
        assert!(shells.reuse("", &other_folder, &[]).is_none());
        assert!(
            shells
                .reuse("", &folder, std::slice::from_ref(&info.id))
                .is_none()
        );
        shells.input(&info.id, "", b"sleep 10\r".to_vec()).unwrap();
        for _ in 0..100 {
            if !shell.at_prompt_in(&folder) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(shells.reuse("", &folder, &[]).is_none());
        shells.close(&info.id, "", ShellActor::default()).unwrap();
    }

    #[test]
    fn opens_echoes_resizes_and_closes() {
        let (bus, mut rx) = broadcast::channel(1024);
        let shells = Shells::default();
        let dir = tempfile::tempdir().unwrap();
        let info = test_open(&shells, bus, dir.path(), 80, 24).unwrap();
        assert_eq!(info.name, "sh");
        assert_eq!(shells.list("").len(), 1);
        assert!(shells.list("someone else").is_empty());
        assert!(
            shells
                .input(&info.id, "someone else", b"x".to_vec())
                .is_err()
        );

        shells
            .input(&info.id, "", b"echo h''i; pwd\r".to_vec())
            .unwrap();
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
        shells.input(&info.id, "", b"stty size\r".to_vec()).unwrap();
        wait_for(&shells, &info.id, "30 100");
        collect_until((true, 100, 30), &mut frames);
        assert!(frames.contains(&(true, 100, 30)), "{frames:?}");
        drop(collect_until);

        shells.close(&info.id, "", ShellActor::default()).unwrap();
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
        assert!(shells.input(&info.id, "", b"x".to_vec()).is_err());
    }

    #[test]
    fn exit_closes_it_with_the_status() {
        let (bus, mut rx) = broadcast::channel(1024);
        let shells = Shells::default();
        let info = test_open(&shells, bus, Path::new("/"), 0, 0).unwrap();
        shells.input(&info.id, "", b"exit 3\r".to_vec()).unwrap();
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
    fn close_frees_the_slot_and_kills_a_shell_that_ignores_hangup_and_term() {
        let (bus, mut events) = broadcast::channel(64);
        let shells = Shells::default();
        let info = test_open(&shells, bus, Path::new("/"), 0, 0).unwrap();
        shells
            .input(&info.id, "", b"trap '' HUP TERM; echo re''ady\r".to_vec())
            .unwrap();
        wait_for(&shells, &info.id, "ready\n");

        shells.close(&info.id, "", ShellActor::default()).unwrap();
        assert!(shells.list("").is_empty());
        assert!(shells.input(&info.id, "", b"x".to_vec()).is_err());
        assert!(shells.resize(&info.id, "", 100, 30).is_err());
        shells.shutdown();
        assert!(
            std::iter::from_fn(|| events.try_recv().ok())
                .any(|event| matches!(event, BusMsg::ShellClosed(id, None) if id == info.id))
        );
    }

    #[test]
    fn concurrent_opens_respect_the_machine_limit() {
        let (bus, _) = broadcast::channel(64);
        let shells = Shells::default();
        let barrier = std::sync::Barrier::new(MAX_SHELLS + 2);
        let opened = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..MAX_SHELLS + 2)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        test_open(&shells, bus.clone(), Path::new("/"), 0, 0)
                    })
                })
                .collect();
            threads
                .into_iter()
                .filter_map(|thread| thread.join().unwrap().ok())
                .count()
        });
        assert_eq!(opened, MAX_SHELLS);
        assert_eq!(shells.list("").len(), MAX_SHELLS);
        shells.shutdown();
    }

    #[test]
    fn a_missing_folder_is_refused() {
        let (bus, _rx) = broadcast::channel(8);
        let err = test_open(
            &Shells::default(),
            bus,
            Path::new("/no/such/folder"),
            80,
            24,
        )
        .unwrap_err();
        assert!(err.to_string().contains("not a folder"), "{err}");
    }
}
