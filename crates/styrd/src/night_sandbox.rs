//! Running agent-written code for a night (the project's checks and the plan's
//! `eval`) in a jail: on macOS under `sandbox-exec` with a profile that allows
//! writes only inside the attempt's worktree (never its `.git` link) and a
//! per-run temp folder, no network and no local sockets outside those two (so
//! never styrd's own socket), and no way to start other apps; on Linux under
//! `bwrap` when it's installed (the same limits), else unconfined, which the
//! notebook says. Commands run in their own process group, and a time limit
//! kills the whole group.
//!
//! The profile is passed inline (`-p`), never through a file the jail could
//! rewrite between two runs.

use anyhow::{Context, Result, bail};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The macOS profile. Parameters: TREE (the worktree), TMP (the run's temp
/// folder), GITLINK (the worktree's `.git` file), SOCK (styrd's socket), UTMP
/// (the user's temp folder: Foundation tools like `swift` make their own
/// `TemporaryDirectory.*` there), CARGO (`~/.cargo`: only its lock files).
pub(crate) const PROFILE: &str = r#"(version 1)
(allow default)
(deny network*)
(allow network-bind network-inbound
  (local unix-socket (subpath (param "TREE")) (subpath (param "TMP"))))
(allow network-outbound
  (remote unix-socket (subpath (param "TREE")) (subpath (param "TMP"))))
(deny network*
  (local unix-socket (literal (param "SOCK")))
  (remote unix-socket (literal (param "SOCK"))))
(deny process-exec
  (literal "/usr/bin/open")
  (literal "/bin/launchctl")
  (literal "/usr/bin/osascript")
  (literal "/usr/bin/automator")
  (literal "/usr/bin/shortcuts")
  (literal "/usr/bin/pbcopy")
  (literal "/usr/bin/pbpaste"))
(deny mach-lookup
  (global-name "com.apple.coreservices.launchservicesd")
  (global-name "com.apple.coreservices.appleevents")
  (global-name "com.apple.pasteboard.1")
  (global-name-regex #"^com\.apple\.lsd\."))
(deny file-write*)
(allow file-write*
  (subpath (param "TREE"))
  (subpath (param "TMP"))
  (subpath (param "TARGET"))
  (regex (string-append "^" (regex-quote (param "UTMP")) "/TemporaryDirectory[.][A-Za-z0-9]+(/|$)"))
  (regex (string-append "^" (regex-quote (param "CARGO")) "/[.](package-cache|package-cache-mutate|global-cache)(-journal|-wal|-shm)?$"))
  (literal "/dev/null")
  (literal "/dev/zero")
  (literal "/dev/tty")
  (literal "/dev/dtracehelper")
  (regex #"^/dev/fd/"))
(deny file-write* (literal (param "GITLINK")))
"#;

/// Written by the script before the command: build output goes to the jail's
/// build folder (the attempt's own, kept across its checks; never a target
/// folder the user's shell may name), and nothing is fetched.
const PREAMBLE: &str = "export CARGO_TARGET_DIR=\"$STYRMAN_JAIL_TARGET\" CARGO_NET_OFFLINE=true; ";

/// How a jailed command is confined.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Confinement {
    SandboxExec,
    Bwrap,
    None,
}

impl Confinement {
    pub(crate) fn here() -> Self {
        if cfg!(target_os = "macos") && Path::new("/usr/bin/sandbox-exec").is_file() {
            Self::SandboxExec
        } else if cfg!(target_os = "linux") && which("bwrap").is_some() {
            Self::Bwrap
        } else {
            Self::None
        }
    }

    /// For the notebook: what the checks and eval ran under.
    pub(crate) fn describe(self) -> &'static str {
        match self {
            Self::SandboxExec => {
                "sandboxed (sandbox-exec: writes only in its worktree and a temp folder, no network, no local sockets, no starting apps)"
            }
            Self::Bwrap => {
                "sandboxed (bwrap: writes only in its worktree and a temp folder, no network, styrd's socket hidden)"
            }
            Self::None => "not sandboxed (no sandbox-exec or bwrap on this machine)",
        }
    }
}

fn which(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|p| {
        std::env::split_paths(&p)
            .map(|d| d.join(name))
            .find(|c| c.is_file())
    })
}

fn canonical(p: &Path) -> PathBuf {
    p.canonicalize().unwrap_or_else(|_| p.to_path_buf())
}

/// The user's own temp folder (where `confstr` puts it, not `$TMPDIR`).
fn user_temp() -> PathBuf {
    let mut buf = vec![0u8; 1024];
    // SAFETY: a buffer of the length given.
    let n = unsafe {
        libc::confstr(
            libc_cs_darwin_user_temp_dir(),
            buf.as_mut_ptr().cast(),
            buf.len(),
        )
    };
    if n > 0 && n <= buf.len() {
        buf.truncate(n - 1);
        if let Ok(s) = String::from_utf8(buf) {
            return canonical(Path::new(s.trim_end_matches('/')));
        }
    }
    PathBuf::from("/nonexistent-styrman-user-temp")
}

#[cfg(target_os = "macos")]
fn libc_cs_darwin_user_temp_dir() -> libc::c_int {
    libc::_CS_DARWIN_USER_TEMP_DIR
}

#[cfg(not(target_os = "macos"))]
fn libc_cs_darwin_user_temp_dir() -> libc::c_int {
    -1
}

/// How to run a program jailed: what goes before it, and its environment.
#[derive(Debug, Clone, Default)]
pub(crate) struct Wrap {
    pub prefix: Vec<String>,
    pub env: Vec<(String, String)>,
    /// Shell text run before a script (see `PREAMBLE`).
    pub preamble: String,
}

/// A worktree's jail for one run: the worktree and a temp folder made for it.
pub(crate) struct Jail {
    pub tree: PathBuf,
    pub tmp: tempfile::TempDir,
    /// Build output (writable): the attempt's own folder, else in `tmp`.
    pub target: Option<PathBuf>,
    pub how: Confinement,
}

impl Jail {
    #[cfg(test)]
    pub(crate) fn new(tree: &Path) -> Result<Self> {
        Self::with_target(tree, None)
    }

    /// With a build folder kept across runs (outside the worktree's files).
    pub(crate) fn with_target(tree: &Path, target: Option<&Path>) -> Result<Self> {
        let tree = tree.canonicalize().context("the worktree")?;
        let tmp = tempfile::Builder::new()
            .prefix("styrman-night-")
            .tempdir()
            .context("a temp folder for the run")?;
        Ok(Self {
            tree,
            tmp,
            target: target.map(canonical),
            how: Confinement::here(),
        })
    }

    pub(crate) fn target_path(&self) -> PathBuf {
        self.target
            .clone()
            .unwrap_or_else(|| self.tmp_path().join("cargo-target"))
    }

    pub(crate) fn tmp_path(&self) -> PathBuf {
        canonical(self.tmp.path())
    }

    /// What runs a program inside this jail.
    pub(crate) fn wrap(&self) -> Wrap {
        let tmp = self.tmp_path();
        let s = |p: &Path| p.to_string_lossy().into_owned();
        let sock = crate::ipc::SOCKET
            .get()
            .cloned()
            .unwrap_or_else(|| PathBuf::from("/nonexistent-styrman-socket"));
        let prefix = match self.how {
            Confinement::SandboxExec => {
                let home = std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .unwrap_or_default();
                let mut v = vec!["/usr/bin/sandbox-exec".to_owned()];
                for (k, val) in [
                    ("TREE", s(&self.tree)),
                    ("TMP", s(&tmp)),
                    ("TARGET", s(&self.target_path())),
                    ("GITLINK", s(&self.tree.join(".git"))),
                    ("SOCK", s(&sock)),
                    ("UTMP", s(&user_temp())),
                    ("CARGO", s(&canonical(&home.join(".cargo")))),
                ] {
                    v.push("-D".into());
                    v.push(format!("{k}={val}"));
                }
                v.push("-p".into());
                v.push(PROFILE.into());
                v
            }
            Confinement::Bwrap => {
                let mut v: Vec<String> = [
                    "bwrap",
                    "--ro-bind",
                    "/",
                    "/",
                    "--dev",
                    "/dev",
                    "--proc",
                    "/proc",
                ]
                .map(str::to_owned)
                .to_vec();
                for d in [&self.tree, &tmp, &self.target_path()] {
                    if d.exists() {
                        v.extend(["--bind".into(), s(d), s(d)]);
                    }
                }
                // The worktree's `.git` link stays as it is.
                let link = self.tree.join(".git");
                if link.exists() {
                    v.extend(["--ro-bind".into(), s(&link), s(&link)]);
                }
                // styrd's socket out of sight.
                if let Some(dir) = sock.parent().filter(|d| d.is_dir()) {
                    v.extend(["--tmpfs".into(), s(dir)]);
                }
                v.extend([
                    "--unshare-net".into(),
                    "--die-with-parent".into(),
                    "--".into(),
                ]);
                v
            }
            Confinement::None => vec![],
        };
        let t = s(&tmp);
        Wrap {
            prefix,
            env: vec![
                ("TMPDIR".into(), t.clone()),
                ("TMP".into(), t.clone()),
                ("TEMP".into(), t.clone()),
                ("STYRMAN_JAIL_TMP".into(), t),
                ("STYRMAN_JAIL_TARGET".into(), s(&self.target_path())),
                ("STYRMAN_NIGHT".into(), "1".into()),
            ],
            preamble: PREAMBLE.into(),
        }
    }

    /// `program args…` inside the jail.
    pub(crate) fn command(&self, program: &OsString, args: &[OsString]) -> Command {
        let w = self.wrap();
        let mut cmd = match w.prefix.split_first() {
            Some((first, rest)) => {
                let mut c = Command::new(first);
                c.args(rest).arg(program).args(args);
                c
            }
            None => {
                let mut c = Command::new(program);
                c.args(args);
                c
            }
        };
        strip_styr_env(&mut cmd);
        for (k, v) in &w.env {
            cmd.env(k, v);
        }
        cmd
    }
}

/// styrd's own variables stay out of agent-written code.
pub(crate) fn strip_styr_env(cmd: &mut Command) {
    for (k, _) in std::env::vars_os() {
        let k2 = k.to_string_lossy();
        if k2.starts_with("STYR") {
            cmd.env_remove(&k);
        }
    }
}

/// Whether a failure looks like the jail stopped it (a write, socket or program
/// it refused) rather than the code itself failing.
pub(crate) fn blocked_by_jail(output: &str) -> Option<String> {
    const SIGNS: &[&str] = &[
        "Operation not permitted",
        "operation not permitted",
        "permissionDenied",
        "Read-only file system",
        "sandbox-exec:",
        "Could not resolve host",
        "failed to download",
        "network is unreachable",
        "Network is unreachable",
        "offline mode",
        "--offline",
    ];
    output
        .lines()
        .find(|l| SIGNS.iter().any(|s| l.contains(s)))
        .map(|l| l.trim().chars().take(160).collect())
}

/// Run `cmd` (its own process group) for at most `timeout`: (success, stdout,
/// stderr). At the limit the whole group is killed, and output still held open
/// by a stray grandchild isn't waited for.
pub(crate) fn run_bounded(mut cmd: Command, timeout: Duration) -> Result<(bool, String, String)> {
    use std::io::Read;
    use std::os::unix::process::CommandExt;
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let mut child = cmd.spawn().context("starting the command")?;
    let pid = child.id() as i32;
    let (tx, rx) = std::sync::mpsc::channel::<(bool, String)>();
    let mut readers = 0;
    for (is_out, pipe) in [
        (
            true,
            child
                .stdout
                .take()
                .map(|p| Box::new(p) as Box<dyn Read + Send>),
        ),
        (
            false,
            child
                .stderr
                .take()
                .map(|p| Box::new(p) as Box<dyn Read + Send>),
        ),
    ] {
        let Some(mut pipe) = pipe else { continue };
        let tx = tx.clone();
        readers += 1;
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = (&mut pipe).take(4 << 20).read_to_end(&mut buf);
            let _ = tx.send((is_out, String::from_utf8_lossy(&buf).into_owned()));
        });
    }
    drop(tx);
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break Some(st);
        }
        if Instant::now() >= deadline {
            // SAFETY: signalling our own child's process group.
            unsafe {
                libc::killpg(pid, libc::SIGKILL);
            }
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    // Whatever is left of the group once the main process is gone (a daemonized
    // grandchild holding the pipes).
    unsafe {
        libc::killpg(pid, libc::SIGKILL);
    }
    let (mut out, mut err) = (String::new(), String::new());
    let until = Instant::now() + Duration::from_secs(2);
    for _ in 0..readers {
        let left = until.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok((true, s)) => out = s,
            Ok((false, s)) => err = s,
            Err(_) => break,
        }
    }
    match status {
        None => bail!("timed out after {}s", timeout.as_secs()),
        Some(st) => Ok((st.success(), out, err)),
    }
}

/// `command` via `/bin/sh -c` in `jail.tree`, jailed and bounded.
pub(crate) fn run_shell(
    jail: &Jail,
    command: &str,
    timeout: Duration,
) -> Result<(bool, String, String)> {
    let script = format!("{}{command}", jail.wrap().preamble);
    let mut cmd = jail.command(&OsString::from("/bin/sh"), &["-c".into(), script.into()]);
    cmd.current_dir(&jail.tree);
    run_bounded(cmd, timeout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_timeout_kills_grandchildren_and_does_not_wait_for_their_pipes() {
        let t = tempfile::tempdir().unwrap();
        let jail = Jail::new(t.path()).unwrap();
        let started = Instant::now();
        // The grandchild keeps stdout open long after `sh` is gone.
        let r = run_shell(&jail, "sleep 30 & sleep 30", Duration::from_millis(300));
        assert!(r.is_err());
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        // Exits at once, but leaves a child holding the pipe.
        let started = Instant::now();
        let (ok, out, _) = run_shell(
            &jail,
            "echo hi; (sleep 30 &) ; exit 0",
            Duration::from_secs(5),
        )
        .unwrap();
        assert!(ok);
        assert!(out.contains("hi") || out.is_empty());
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_jail_allows_writes_only_in_the_worktree_and_temp() {
        let t = tempfile::tempdir().unwrap();
        let tree = t.path().join("tree");
        let outside = t.path().join("outside");
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let jail = Jail::new(&tree).unwrap();
        if jail.how != Confinement::SandboxExec {
            return;
        }
        let probe = run_shell(&jail, "true", Duration::from_secs(10)).unwrap();
        if !probe.0 {
            // Already inside a sandbox that forbids nesting (some CI runners).
            eprintln!("sandbox-exec unavailable here: {}", probe.2);
            return;
        }
        let (ok, _, _) = run_shell(
            &jail,
            "echo x > inside.txt && echo y > \"$TMPDIR/t\"",
            Duration::from_secs(10),
        )
        .unwrap();
        assert!(ok);
        assert!(tree.join("inside.txt").exists());
        let cmd = format!("echo x > '{}'", outside.join("escaped.txt").display());
        let (ok, _, _) = run_shell(&jail, &cmd, Duration::from_secs(10)).unwrap();
        assert!(!ok);
        assert!(!outside.join("escaped.txt").exists());
        assert!(!outside.join("escaped.txt").exists());
        // Its `.git` link can't be rewritten.
        std::fs::write(tree.join(".git"), "gitdir: /x\n").unwrap();
        let (ok, _, _) = run_shell(
            &jail,
            "echo 'gitdir: /evil' > .git",
            Duration::from_secs(10),
        )
        .unwrap();
        assert!(!ok);
        assert_eq!(
            std::fs::read_to_string(tree.join(".git")).unwrap(),
            "gitdir: /x\n"
        );
        // No starting apps.
        let (ok, _, _) = run_shell(&jail, "/usr/bin/open -h", Duration::from_secs(10)).unwrap();
        assert!(!ok);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_jailed_process_cant_reach_a_socket_outside() {
        use std::os::unix::net::UnixListener;
        let t = tempfile::tempdir().unwrap();
        let base = t.path().canonicalize().unwrap();
        let tree = base.join("tree");
        std::fs::create_dir_all(&tree).unwrap();
        let jail = Jail::new(&tree).unwrap();
        if jail.how != Confinement::SandboxExec
            || !run_shell(&jail, "true", Duration::from_secs(10)).unwrap().0
        {
            return;
        }
        let outside = base.join("o.sock");
        let inside = tree.join("i.sock");
        let _a = UnixListener::bind(&outside).unwrap();
        let _b = UnixListener::bind(&inside).unwrap();
        let connect = |p: &Path| {
            format!(
                "/usr/bin/python3 -c \"import socket; s=socket.socket(socket.AF_UNIX); s.connect('{}')\"",
                p.display()
            )
        };
        if !Path::new("/usr/bin/python3").exists() {
            return;
        }
        let (ok, _, err) = run_shell(&jail, &connect(&outside), Duration::from_secs(20)).unwrap();
        assert!(!ok, "connected outside");
        assert!(err.contains("not permitted"), "{err}");
        let (ok, _, err) = run_shell(&jail, &connect(&inside), Duration::from_secs(20)).unwrap();
        assert!(ok, "{err}");
    }

    #[test]
    fn builds_go_to_the_attempts_own_folder_across_runs() {
        let t = tempfile::tempdir().unwrap();
        let tree = t.path().join("tree");
        let target = t.path().join("targets/attempt");
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::create_dir_all(&target).unwrap();
        let target = target.canonicalize().unwrap();
        for n in 1..=2 {
            let jail = Jail::with_target(&tree, Some(&target)).unwrap();
            let (ok, out, err) = run_shell(
                &jail,
                &format!("echo $CARGO_TARGET_DIR; touch \"$CARGO_TARGET_DIR/run{n}\""),
                Duration::from_secs(10),
            )
            .unwrap();
            assert!(ok, "{err}");
            assert_eq!(out.trim(), target.to_string_lossy());
        }
        assert!(target.join("run1").exists() && target.join("run2").exists());
        assert!(std::fs::read_dir(&tree).unwrap().next().is_none());
    }

    #[test]
    fn the_profile_and_prefix_come_from_styrd_not_from_a_file() {
        let t = tempfile::tempdir().unwrap();
        let jail = Jail::new(t.path()).unwrap();
        let w = jail.wrap();
        if jail.how == Confinement::SandboxExec {
            assert_eq!(w.prefix[0], "/usr/bin/sandbox-exec");
            assert_eq!(w.prefix.last().unwrap(), PROFILE);
            assert!(!w.prefix.iter().any(|a| a == "-f"));
        }
        assert!(std::fs::read_dir(jail.tmp_path()).unwrap().next().is_none());
        assert!(w.preamble.contains("CARGO_TARGET_DIR"));
        assert_eq!(
            blocked_by_jail("x\nerror: couldn't write: Operation not permitted (os error 1)\n")
                .as_deref(),
            Some("error: couldn't write: Operation not permitted (os error 1)")
        );
        assert_eq!(blocked_by_jail("test failed: expected 2"), None);
    }
}
