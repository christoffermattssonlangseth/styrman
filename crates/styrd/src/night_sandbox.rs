//! Running agent-written code for a night (the project's checks and the plan's
//! `eval`) in a jail: on macOS under `sandbox-exec` with a profile that allows
//! writes only inside the attempt's worktree and a per-run temp folder, and no
//! network; on Linux under `bwrap` when it's installed (the same limits), else
//! unconfined, which the notebook says. Commands run in their own process group,
//! and a time limit kills the whole group.

use anyhow::{Context, Result, bail};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The macOS profile: everything as usual, except writes (only the worktree, the
/// run's temp folder and devices) and the network (local sockets only).
const PROFILE: &str = r#"(version 1)
(allow default)
(deny network*)
(allow network* (local unix-socket))
(allow network* (remote unix-socket))
(deny file-write*)
(allow file-write*
  (subpath (param "TREE"))
  (subpath (param "TMP"))
  (literal "/dev/null")
  (literal "/dev/zero")
  (literal "/dev/tty")
  (literal "/dev/dtracehelper")
  (regex #"^/dev/fd/"))
"#;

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
                "sandboxed (sandbox-exec: writes only in its worktree, no network)"
            }
            Self::Bwrap => "sandboxed (bwrap: writes only in its worktree, no network)",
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

/// A worktree's jail for one run: the worktree and a temp folder made for it.
pub(crate) struct Jail {
    pub tree: PathBuf,
    pub tmp: tempfile::TempDir,
    pub how: Confinement,
}

impl Jail {
    pub(crate) fn new(tree: &Path) -> Result<Self> {
        let tree = tree.canonicalize().context("the worktree")?;
        let tmp = tempfile::Builder::new()
            .prefix("styrman-night-")
            .tempdir()
            .context("a temp folder for the run")?;
        Ok(Self {
            tree,
            tmp,
            how: Confinement::here(),
        })
    }

    pub(crate) fn tmp_path(&self) -> PathBuf {
        self.tmp
            .path()
            .canonicalize()
            .unwrap_or_else(|_| self.tmp.path().to_path_buf())
    }

    /// `program args…` inside the jail.
    pub(crate) fn command(&self, program: &OsString, args: &[OsString]) -> Command {
        let tmp = self.tmp_path();
        let mut cmd = match self.how {
            Confinement::SandboxExec => {
                let mut c = Command::new("/usr/bin/sandbox-exec");
                c.arg("-D")
                    .arg(format!("TREE={}", self.tree.display()))
                    .arg("-D")
                    .arg(format!("TMP={}", tmp.display()))
                    .arg("-p")
                    .arg(PROFILE)
                    .arg(program)
                    .args(args);
                c
            }
            Confinement::Bwrap => {
                let mut c = Command::new("bwrap");
                c.args(["--ro-bind", "/", "/", "--dev", "/dev", "--proc", "/proc"])
                    .arg("--bind")
                    .arg(&self.tree)
                    .arg(&self.tree)
                    .arg("--bind")
                    .arg(&tmp)
                    .arg(&tmp)
                    .args(["--unshare-net", "--die-with-parent", "--"])
                    .arg(program)
                    .args(args);
                c
            }
            Confinement::None => {
                let mut c = Command::new(program);
                c.args(args);
                c
            }
        };
        cmd.env("TMPDIR", &tmp)
            .env("TMP", &tmp)
            .env("TEMP", &tmp)
            .env("STYRMAN_NIGHT", "1");
        for (k, _) in std::env::vars_os() {
            let k2 = k.to_string_lossy();
            if k2.starts_with("STYR") && k2 != "STYRMAN_NIGHT" {
                cmd.env_remove(&k);
            }
        }
        cmd
    }

    /// A program that runs `<shell> [-l] -c <script>` inside the jail, for code
    /// (like the checks) that starts commands through a `checks::Shell`.
    pub(crate) fn shell_wrapper(&self, shell: &str, login: bool) -> Result<PathBuf> {
        let tmp = self.tmp_path();
        let path = tmp.join(".styrman-jail.sh");
        let q = |s: &str| format!("'{}'", s.replace('\'', r"'\''"));
        let profile = tmp.join(".styrman-jail.sb");
        std::fs::write(&profile, PROFILE)?;
        let inner = format!("{}{}", q(shell), if login { " -l" } else { "" });
        let line = match self.how {
            Confinement::SandboxExec => format!(
                "exec /usr/bin/sandbox-exec -D TREE={} -D TMP={} -f {} {inner} \"$@\"",
                q(&self.tree.to_string_lossy()),
                q(&tmp.to_string_lossy()),
                q(&profile.to_string_lossy())
            ),
            Confinement::Bwrap => format!(
                "exec bwrap --ro-bind / / --dev /dev --proc /proc --bind {t} {t} --bind {m} {m} --unshare-net --die-with-parent -- {inner} \"$@\"",
                t = q(&self.tree.to_string_lossy()),
                m = q(&tmp.to_string_lossy())
            ),
            Confinement::None => format!("exec {inner} \"$@\""),
        };
        std::fs::write(
            &path,
            format!(
                "#!/bin/sh\nexport TMPDIR={t} TMP={t} TEMP={t} STYRMAN_NIGHT=1\n{line}\n",
                t = q(&tmp.to_string_lossy())
            ),
        )?;
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))?;
        Ok(path)
    }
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
    let mut cmd = jail.command(&OsString::from("/bin/sh"), &["-c".into(), command.into()]);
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
        // The checks' shell wrapper jails the same way.
        let w = jail.shell_wrapper("/bin/sh", false).unwrap();
        let st = Command::new(&w)
            .arg("-c")
            .arg(&cmd)
            .current_dir(&jail.tree)
            .status()
            .unwrap();
        assert!(!st.success());
        assert!(!outside.join("escaped.txt").exists());
        let st = Command::new(&w)
            .arg("-c")
            .arg("echo z > via-wrapper.txt")
            .current_dir(&jail.tree)
            .status()
            .unwrap();
        assert!(st.success());
    }
}
