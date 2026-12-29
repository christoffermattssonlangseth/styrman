//! `styr service restart` over SSH: launchctl can't reach the login services from
//! there, so the running styrd is asked to stop, and launchd (KeepAlive) starts it
//! again, with the new binary if one was installed. It says no unless it can tell
//! that launchd will, and that the installed styrd starts: one that stays down is
//! out of reach over SSH.

use anyhow::{Context, Result, anyhow, ensure};
use std::io::{Read, Seek};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const LABEL: &str = "com.styrman.styrd";

/// styrd's exit code after such a stop. Not 0: a KeepAlive with `SuccessfulExit`
/// false starts a job again only after a failure.
pub const RESTART_EXIT_CODE: i32 = 75;

/// A shutdown that hangs would leave styrd neither answering nor restarted.
/// launchd gives a job it stops itself the same 20 s before killing it.
const SHUTDOWN_LIMIT: Duration = Duration::from_secs(20);

/// How long the installed styrd may take to say its version.
const VERSION_LIMIT: Duration = Duration::from_secs(5);

struct Service {
    /// The program launchd starts again, or why it wouldn't.
    supervised: Box<dyn Fn() -> Result<PathBuf> + Send + Sync>,
    /// End the process if the shutdown takes longer.
    limit: Option<Duration>,
}

/// Unconfigured (every daemon but the real one, so tests' too) it always refuses.
#[derive(Default)]
pub(crate) struct SelfRestart {
    service: OnceLock<Service>,
    begun: AtomicBool,
    wake: tokio::sync::Notify,
}

impl SelfRestart {
    /// For the real styrd process only: `begin` may end the whole process.
    pub(crate) fn configure(&self) {
        let _ = self.service.set(Service {
            supervised: Box::new(supervised),
            limit: Some(SHUTDOWN_LIMIT),
        });
    }

    /// `Err` says why no working styrd would come back. Runs the installed one, so
    /// it blocks for up to `VERSION_LIMIT`.
    pub(crate) fn ensure_comes_back(&self) -> Result<()> {
        let supervised = match self.service.get() {
            Some(service) => (service.supervised)(),
            None => Err(anyhow!("this styrd does not run as the {LABEL} service")),
        };
        let program =
            supervised.context("styrd keeps running: launchd would not start it again")?;
        says_its_version(&program, VERSION_LIMIT).map_err(|why| {
            anyhow!(
                "the installed styrd doesn't start ({}: {why:#}); not restarting",
                program.display()
            )
        })
    }

    /// Start the shutdown. Call it once the answer is written: the shutdown drops
    /// open connections.
    pub(crate) fn begin(&self) {
        if self.begun.swap(true, Ordering::SeqCst) {
            return;
        }
        tracing::info!("restart asked for: stopping, launchd starts styrd again");
        if let Some(limit) = self.service.get().and_then(|s| s.limit) {
            let _ = std::thread::Builder::new()
                .name("restart-limit".into())
                .spawn(move || {
                    std::thread::sleep(limit);
                    tracing::error!("shutdown took over {limit:?}: ending now for the restart");
                    std::process::exit(RESTART_EXIT_CODE);
                });
        }
        self.wake.notify_one();
    }

    /// Resolves when a restart begins.
    pub(crate) async fn wait(&self) {
        self.wake.notified().await;
    }

    pub(crate) fn has_begun(&self) -> bool {
        self.begun.load(Ordering::SeqCst)
    }
}

/// Run `program --version`, which must print a styrd version and exit 0 in time.
fn says_its_version(program: &Path, limit: Duration) -> Result<()> {
    // A file, not a pipe: something the program left running could hold a pipe open.
    let mut out = tempfile::tempfile()?;
    let mut child = Command::new(program)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(out.try_clone()?)
        // Its errors go to styrd's own log.
        .stderr(Stdio::inherit())
        .process_group(0)
        .spawn()?;
    let until = Instant::now() + limit;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= until {
            if let Ok(group) = libc::pid_t::try_from(child.id()) {
                // SAFETY: only signals the group made for this child, which is not
                // reaped yet, so its id can't belong to anything else.
                unsafe { libc::kill(-group, libc::SIGKILL) };
            }
            let _ = child.kill();
            let _ = child.wait();
            return Err(anyhow!("--version gave no answer within {limit:?}"));
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    ensure!(status.success(), "--version ended with {status}");
    out.rewind()?;
    let mut said = Vec::new();
    out.take(200).read_to_end(&mut said)?;
    let said = String::from_utf8_lossy(&said);
    let said = said.trim();
    ensure!(
        said.strip_prefix("styrd ")
            .is_some_and(|v| v.starts_with(|c: char| c.is_ascii_digit())),
        "--version printed {said:?}, not a styrd version"
    );
    Ok(())
}

/// The program launchd starts when this very process exits.
fn supervised() -> Result<PathBuf> {
    ensure!(
        cfg!(target_os = "macos"),
        "only launchd on macOS is supported"
    );
    let service = std::env::var("XPC_SERVICE_NAME").ok();
    launchd_restarts(
        std::os::unix::process::parent_id(),
        service.as_deref(),
        || {
            let home = std::env::var_os("HOME").context("HOME is not set")?;
            let path = Path::new(&home).join(format!("Library/LaunchAgents/{LABEL}.plist"));
            std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))
        },
    )
}

/// Both the parent and the name count. A shell opened from the app inherits the
/// name, so a styrd started there by hand has it too; and a styrd whose shell has
/// ended belongs to launchd (pid 1) without being its job.
fn launchd_restarts(
    parent: u32,
    service: Option<&str>,
    plist: impl FnOnce() -> Result<String>,
) -> Result<PathBuf> {
    ensure!(
        parent == 1 && service == Some(LABEL),
        "this styrd was not started by launchd as {LABEL} (parent pid {parent}, service {})",
        service.unwrap_or("none")
    );
    let plist = without_comments(&plist()?);
    ensure!(
        keeps_alive(&plist),
        "the {LABEL} launchd agent has no KeepAlive (`styr service install` on the Mac itself writes it)"
    );
    program(&plist).with_context(|| format!("the {LABEL} launchd agent names no program"))
}

fn without_comments(plist: &str) -> String {
    let mut out = String::new();
    let mut rest = plist;
    while let Some((before, comment)) = rest.split_once("<!--") {
        out.push_str(before);
        rest = comment.split_once("-->").map_or("", |(_, after)| after);
    }
    out.push_str(rest);
    out
}

/// What follows `key` in an XML plist.
fn value<'a>(plist: &'a str, key: &str) -> Option<&'a str> {
    let (_, rest) = plist.split_once(&format!("<key>{key}</key>"))?;
    Some(rest.trim_start())
}

/// KeepAlive on, or on for a job that failed (`RESTART_EXIT_CODE` counts as that).
/// Its other conditions say nothing certain about the next start.
fn keeps_alive(plist: &str) -> bool {
    let Some(keep) = value(plist, "KeepAlive") else {
        return false;
    };
    keep.starts_with("<true/>")
        || keep
            .strip_prefix("<dict>")
            .and_then(|dict| dict.split_once("</dict>"))
            .and_then(|(dict, _)| value(dict, "SuccessfulExit"))
            .is_some_and(|v| v.starts_with("<false/>"))
}

fn program(plist: &str) -> Option<PathBuf> {
    let (program, _) = value(plist, "ProgramArguments")?
        .strip_prefix("<array>")?
        .trim_start()
        .strip_prefix("<string>")?
        .split_once("</string>")?;
    Some(
        program
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&amp;", "&")
            .into(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use styr_core::ipc::{Client, Request, Response};
    use styr_core::paths::Paths;

    fn plist(program: &str, keep: &str) -> String {
        format!(
            "<plist version=\"1.0\">\n<dict>\n\t<key>ProgramArguments</key>\n\t<array>\n\t\t\
             <string>{program}</string>\n\t</array>\n\t<key>RunAtLoad</key>\n\t<true/>\n\t{keep}\n\
             </dict>\n</plist>\n"
        )
    }

    const KEEP: &str = "<key>KeepAlive</key>\n\t<true/>";

    fn check(parent: u32, service: Option<&str>, plist: String) -> Result<PathBuf, String> {
        launchd_restarts(parent, service, || Ok(plist)).map_err(|e| format!("{e:#}"))
    }

    #[test]
    fn only_launchds_own_job_may_restart_itself() {
        let ok = plist("/bin/sh", KEEP);
        assert_eq!(check(1, Some(LABEL), ok.clone()), Ok("/bin/sh".into()));
        for (parent, service) in [
            // By hand in a terminal; in a shell from the app, which inherits the
            // name; left behind by its shell; another launchd job.
            (500, None),
            (500, Some(LABEL)),
            (1, None),
            (1, Some("0")),
            (1, Some("com.example.other")),
        ] {
            let why = check(parent, service, ok.clone()).unwrap_err();
            assert!(why.contains("not started by launchd"), "{why}");
        }
        let unread = launchd_restarts(1, Some(LABEL), || Err(anyhow!("no plist"))).unwrap_err();
        assert!(format!("{unread:#}").contains("no plist"));
    }

    #[test]
    fn the_plist_must_start_it_again_after_a_failure() {
        for keep in [
            KEEP,
            "<key>KeepAlive</key>\n<dict>\n<key>SuccessfulExit</key>\n<false/>\n</dict>",
        ] {
            assert_eq!(
                check(1, Some(LABEL), plist("/bin/sh", keep)),
                Ok("/bin/sh".into()),
                "{keep}"
            );
        }
        for keep in [
            "",
            "<key>KeepAlive</key>\n<false/>\n<key>Other</key>\n<true/>",
            "<key>KeepAlive</key>\n<dict>\n<key>SuccessfulExit</key>\n<true/>\n</dict>",
            "<key>KeepAlive</key>\n<dict>\n<key>Crashed</key>\n<true/>\n</dict>",
            "<!-- <key>KeepAlive</key>\n<true/> -->",
        ] {
            let why = check(1, Some(LABEL), plist("/bin/sh", keep)).unwrap_err();
            assert!(why.contains("no KeepAlive"), "{keep}: {why}");
        }
    }

    #[test]
    fn the_program_is_read_from_the_plist() {
        let escaped = plist("/opt/a&amp;b/styrd", KEEP);
        assert_eq!(check(1, Some(LABEL), escaped), Ok("/opt/a&b/styrd".into()));
        let none = check(1, Some(LABEL), KEEP.into()).unwrap_err();
        assert!(none.contains("names no program"), "{none}");
    }

    /// An installed "styrd" that runs `script`.
    fn installed(dir: &Path, script: &str) -> PathBuf {
        let program = dir.join("installed-styrd");
        std::fs::write(&program, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        program
    }

    const WORKS: &str = r#"[ "$*" = --version ] && echo "styrd 9.9.9""#;

    #[test]
    fn the_installed_styrd_must_say_its_version() {
        let dir = tempfile::tempdir().unwrap();
        let try_it = |script: &str, limit| {
            says_its_version(&installed(dir.path(), script), limit).map_err(|e| format!("{e:#}"))
        };
        let long = Duration::from_secs(20);
        assert_eq!(try_it(WORKS, long), Ok(()));
        for (script, expected) in [
            // The right words don't help if it fails.
            ("echo 'styrd 9.9.9'; exit 3", "exit status: 3"),
            ("kill -9 $$", "signal: 9"),
            ("echo 'other 9.9.9'", "not a styrd version"),
            ("echo 'styrd is broken'", "not a styrd version"),
            ("exit 0", "not a styrd version"),
        ] {
            let why = try_it(script, long).unwrap_err();
            assert!(why.contains(expected), "{script}: {why}");
        }
        assert!(says_its_version(&dir.path().join("missing"), long).is_err());
    }

    #[test]
    fn an_installed_styrd_that_hangs_is_given_up_and_ended() {
        let dir = tempfile::tempdir().unwrap();
        let program = installed(dir.path(), "echo 'styrd 9.9.9'; sleep 60");
        let start = Instant::now();
        let why = says_its_version(&program, Duration::from_millis(500)).unwrap_err();
        assert!(why.to_string().contains("no answer"), "{why}");
        assert!(start.elapsed() < Duration::from_secs(30), "did not wait");
    }

    /// Run a daemon that thinks launchd starts it again as `script`, or one that
    /// isn't a service, send it one restart request as the owner, and stop it if it
    /// stays up.
    /// Also says whether its socket was left behind.
    async fn ask_once(script: Option<&str>) -> (crate::Stopped, Result<Response, String>, bool) {
        let dir = tempfile::tempdir().unwrap();
        // Not in the data folder: styrd makes the files there 0600 at its start.
        let bin = tempfile::tempdir().unwrap();
        let program = script.map(|script| installed(bin.path(), script));
        let paths = Paths::in_dir(dir.path());
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let run = crate::run_daemon(
            paths.clone(),
            crate::api::ApiConfig::loopback_ephemeral(),
            crate::default_adapters(),
            async {
                // Dropped without a word: nobody stops this daemon from outside.
                if stopped.await.is_err() {
                    std::future::pending::<()>().await;
                }
            },
            |daemon| {
                daemon.callers.allow_test_owner();
                if let Some(program) = program {
                    let _ = daemon.self_restart.service.set(Service {
                        supervised: Box::new(move || Ok(program.clone())),
                        limit: None,
                    });
                }
            },
        );
        let socket = paths.socket.clone();
        let ask = async {
            let reply = tokio::task::spawn_blocking(move || {
                let client = Client::new(socket);
                for _ in 0..500 {
                    if client.call(&Request::Hello).is_ok() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                let reply = client
                    .call(&Request::RestartDaemon)
                    .map_err(|e| e.to_string());
                if reply.is_err() {
                    client.call(&Request::Hello).expect("still answers");
                }
                reply
            })
            .await
            .unwrap();
            if reply.is_err() {
                let _ = stop.send(());
            }
            reply
        };
        let both = async { tokio::join!(run, ask) };
        let (stopped, reply) = tokio::time::timeout(Duration::from_secs(60), both)
            .await
            .expect("the daemon stops");
        (stopped.unwrap(), reply, paths.socket.exists())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_accepted_restart_is_answered_and_then_stops_the_daemon_cleanly() {
        let (stopped, reply, socket_left) = ask_once(Some(WORKS)).await;
        assert_eq!(
            reply,
            Ok(Response::DaemonRestarting {
                pid: std::process::id()
            })
        );
        assert_eq!(stopped, crate::Stopped::ToRestart);
        assert!(!socket_left, "a clean shutdown");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_daemon_that_is_not_a_service_refuses_and_keeps_running() {
        let (stopped, reply, _) = ask_once(None).await;
        let why = reply.unwrap_err();
        assert!(why.contains("styrd keeps running"), "{why}");
        // It ran on until the test stopped it.
        assert_eq!(stopped, crate::Stopped::Normally);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_daemon_whose_installed_styrd_does_not_start_keeps_running() {
        for script in ["exit 1", "echo nonsense"] {
            let (stopped, reply, _) = ask_once(Some(script)).await;
            let why = reply.unwrap_err();
            assert!(
                why.contains("the installed styrd doesn't start (")
                    && why.ends_with("); not restarting"),
                "{script}: {why}"
            );
            assert_eq!(stopped, crate::Stopped::Normally, "{script}");
        }
    }
}
