//! `styrd`, the Styrman daemon. A library so integration tests can run it in-process.

pub mod api;
pub mod auth;
mod budget;
pub mod changes;
pub mod checkpoints;
mod command_diff;
pub mod daemon;
pub mod diagnostics;
mod fcm;
pub mod fd_limit;
pub mod files;
pub mod follow;
pub mod gatekeeper;
pub mod idp;
pub mod ipc;
pub mod lan;
pub mod launcher;
pub mod live;
pub mod models;
pub mod peers;
pub mod permissions;
pub mod policy;
pub mod prompts;
pub mod push;
pub mod quick;
mod runaway;
pub mod screen_glance;
mod self_restart;
pub mod shells;
pub mod shown;
pub mod speech;
mod status_line;
pub mod store;
pub mod terminals;
pub mod uploads;
mod usage;
mod usage_probe;
pub mod workload;

#[cfg(test)]
#[path = "../tests/common/limits.rs"]
mod test_limits;

use anyhow::{Context, Result, bail};
use std::fs::File;
use std::future::Future;
use std::sync::Arc;
use styr_core::paths::Paths;

pub use daemon::Daemon;
pub use self_restart::RESTART_EXIT_CODE;

/// Why a daemon that shut down cleanly stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stopped {
    Normally,
    /// The owner asked for a restart: exit with `RESTART_EXIT_CODE`.
    ToRestart,
}

/// Session history and keys are private: data dir 0700, its files 0600.
fn restrict_permissions(paths: &Paths) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(&paths.data_dir, std::fs::Permissions::from_mode(0o700));
    if let Ok(entries) = std::fs::read_dir(&paths.data_dir) {
        for e in entries.flatten() {
            let p = e.path();
            if p.is_file() {
                let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600));
            }
        }
    }
}

/// Holds the single-instance lock for as long as it lives.
pub struct InstanceLock(#[allow(dead_code)] File);

pub fn lock_instance(paths: &Paths) -> Result<InstanceLock> {
    std::fs::create_dir_all(&paths.data_dir)?;
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(paths.daemon_lock())?;
    // A just-stopped instance (or a child process mid-exec) can hold the lock for a
    // moment; retry briefly before declaring another daemon alive.
    for _ in 0..20 {
        match file.try_lock() {
            Ok(()) => return Ok(InstanceLock(file)),
            Err(std::fs::TryLockError::WouldBlock) => {
                std::thread::sleep(std::time::Duration::from_millis(100))
            }
            Err(std::fs::TryLockError::Error(e)) => return Err(e).context("locking instance"),
        }
    }
    match file.try_lock() {
        Ok(()) => Ok(InstanceLock(file)),
        Err(std::fs::TryLockError::WouldBlock) => {
            bail!(
                "another styrd is already running for {}",
                paths.data_dir.display()
            )
        }
        Err(std::fs::TryLockError::Error(e)) => Err(e).context("locking instance"),
    }
}

/// How long the phone can answer a permission, if set: `STYR_PERMISSION_TIMEOUT`
/// seconds. Unset, it's as long as the agent lets the hook wait (a day for Claude).
pub fn permission_timeout() -> Option<std::time::Duration> {
    std::env::var("STYR_PERMISSION_TIMEOUT")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|s| *s >= 1)
        .map(std::time::Duration::from_secs)
}

/// Every adapter this build knows about.
pub fn default_adapters() -> Vec<Arc<dyn styr_core::adapter::AgentAdapter>> {
    vec![
        Arc::new(styr_adapter_claude::ClaudeAdapter {
            config: styr_adapter_claude::ClaudeConfig {
                permission_timeout: permission_timeout(),
            },
        }),
        Arc::new(styr_adapter_agy::AntigravityAdapter),
        Arc::new(styr_adapter_codex::CodexAdapter),
        Arc::new(styr_adapter_pty::PtyAdapter),
    ]
}

/// Run the daemon until `shutdown` resolves, with the phone API configured from the environment.
pub async fn run(paths: Paths, shutdown: impl Future<Output = ()>) -> Result<Stopped> {
    let data_dir = paths.data_dir.clone();
    run_daemon(paths, api::ApiConfig::from_env(), default_adapters(), shutdown, |daemon| {
        daemon.workload.configure(&data_dir);
        // Only here: tests run a daemon through the functions below, and must not
        // depend on how busy the machine they run on is.
        daemon.machine.configure(&data_dir);
        daemon.self_restart.configure();
    })
    .await
}

pub async fn run_with(
    paths: Paths,
    api_cfg: api::ApiConfig,
    shutdown: impl Future<Output = ()>,
) -> Result<()> {
    run_with_adapters(paths, api_cfg, default_adapters(), shutdown).await
}

/// Run with explicitly configured adapters, so in-process tests can choose
/// their own permission timeouts without modifying the process environment.
pub async fn run_with_adapters(
    paths: Paths,
    api_cfg: api::ApiConfig,
    adapters: Vec<Arc<dyn styr_core::adapter::AgentAdapter>>,
    shutdown: impl Future<Output = ()>,
) -> Result<()> {
    let data_dir = paths.data_dir.clone();
    run_daemon(paths, api_cfg, adapters, shutdown, |daemon| {
        daemon.workload.configure(&data_dir);
    })
    .await
    .map(drop)
}

/// Runs an in-process test daemon whose own PID can exercise owner IPC.
#[cfg(feature = "testkit")]
pub async fn run_with_test_owner(
    paths: Paths,
    api_cfg: api::ApiConfig,
    adapters: Vec<Arc<dyn styr_core::adapter::AgentAdapter>>,
    shutdown: impl Future<Output = ()>,
) -> Result<()> {
    run_daemon(paths, api_cfg, adapters, shutdown, |daemon| {
        daemon.callers.allow_test_owner();
    })
    .await
    .map(drop)
}

/// `run_with_test_owner`, with stand-ins for the programs a screen glance runs.
#[cfg(feature = "testkit")]
pub async fn run_with_test_capture(
    paths: Paths,
    api_cfg: api::ApiConfig,
    adapters: Vec<Arc<dyn styr_core::adapter::AgentAdapter>>,
    tools: screen_glance::CaptureTools,
    shutdown: impl Future<Output = ()>,
) -> Result<()> {
    run_daemon(paths, api_cfg, adapters, shutdown, |daemon| {
        daemon.callers.allow_test_owner();
        daemon.screen_glance.set_tools(tools);
    })
    .await
    .map(drop)
}

/// `run_with_test_owner`, with `program` as the styrd that carries out ships and
/// `/bin/sh` as the shell of their steps.
#[cfg(feature = "testkit")]
pub async fn run_with_test_ship(
    paths: Paths,
    api_cfg: api::ApiConfig,
    program: std::path::PathBuf,
    shutdown: impl Future<Output = ()>,
) -> Result<()> {
    run_daemon(paths, api_cfg, default_adapters(), shutdown, |daemon| {
        daemon.callers.allow_test_owner();
        daemon.use_ship_runner(program);
    })
    .await
    .map(drop)
}

/// Make session `id` the Lead in the database at `db`, with a work item under way
/// and one that needs you on `helpers`, while no daemon runs on it (the crash
/// rehearsal's fake daemon, so the app shows its Lead row and Work list).
#[cfg(feature = "testkit")]
pub fn mark_lead_offline(db: &std::path::Path, id: &str, name: &str, helpers: &[String]) -> Result<()> {
    use styr_core::ids::SessionId;
    use styr_core::work::{WorkItem, WorkStage};
    let mut store = store::Store::open(db)?;
    let lead = SessionId::new(id.to_owned());
    store.mark_lead(&lead, name)?;
    let now = styr_core::event::now_ms();
    for (n, (title, stage)) in [("Chaos work under way", WorkStage::Writing), ("Chaos work that needs you", WorkStage::NeedsYou)]
        .into_iter()
        .enumerate()
    {
        store.save_work_item(&WorkItem {
            id: format!("chaos-work-{n}"),
            session: lead.clone(),
            title: title.into(),
            stage,
            note: Some("From the crash rehearsal's fake daemon".into()),
            outline: vec!["Step one".into(), "Step two".into()],
            helpers: helpers.iter().skip(n).take(2).map(|h| SessionId::new(h.clone())).collect(),
            commit: None,
            updated_ms: now,
            derived: Default::default(),
        })?;
    }
    Ok(())
}

/// The detached process that carries out a ship (`styrd ship-run <dir>`,
/// daemon/ship/runner.rs).
pub fn run_ship(dir: Option<&str>) -> Result<()> {
    daemon::ship::runner::main(dir)
}

async fn run_daemon(
    paths: Paths,
    api_cfg: api::ApiConfig,
    adapters: Vec<Arc<dyn styr_core::adapter::AgentAdapter>>,
    shutdown: impl Future<Output = ()>,
    configure: impl FnOnce(&Daemon),
) -> Result<Stopped> {
    let _lock = lock_instance(&paths)?;
    // Only one daemon runs, so any capture folder here was abandoned.
    screen_glance::sweep(&paths.data_dir, std::time::Duration::ZERO);
    let listener = ipc::bind(&paths.socket)?;
    let initial = api::bind_initial(&api_cfg).await;
    let result = (async {
        let store = store::Store::open(&paths.db)?;
        restrict_permissions(&paths);
        let (daemon, stale_checks) = Daemon::open_for_service(store, adapters)?;
        configure(&daemon);
        // Before anything ends dead sessions: what an unclean stop interrupted.
        let interrupted = daemon.recovery_start(&paths.data_dir);
        daemon.builds.configure(paths.build_root());
        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        // Set the data directory and push configuration before exposing state.
        match daemon.reload_push(Some(&paths.data_dir)) {
            Ok(true) => tracing::info!("push notifications on"),
            Ok(false) => tracing::info!("push notifications off (run `styr push setup`)"),
            Err(e) => tracing::warn!("push notifications off: {e:#}"),
        }
        if let Err(e) = daemon.long_session_config(None) {
            tracing::warn!(%e, "long-session settings");
        }
        // Restore queued launch state before accepting new launch requests.
        if let Err(error) = daemon.recover_usage_queue() {
            tracing::warn!(%error, "could not recover queued usage starts");
        }
        let d = daemon.clone();
        let _ = tokio::task::spawn_blocking(move || {
            if let Err(error) = d.recover_posted_tasks() {
                tracing::warn!(%error, "could not recover posted tasks");
            }
            // Inherited runs may have live processes. Register them before accepting new work.
            d.resume_job_runs();
            d.resume_nights();
            d.resume_ships();
        }).await;
        // Start the notifier alongside listeners, not after slow maintenance.
        let health = daemon::health::start(daemon.clone(), stop_rx.clone());
        let notifier = tokio::spawn(push::run_notifier(daemon.clone(), stop_rx.clone()));
        let quiet = tokio::spawn(daemon::quiet::run(
            daemon.clone(), paths.data_dir.clone(), stop_rx.clone(),
        ));
        let recovery_watch = tokio::spawn(daemon::recovery::run(
            daemon.clone(), interrupted, stop_rx.clone(),
        ));
        let roundups = tokio::spawn(daemon::roundup::run(daemon.clone(), stop_rx.clone()));
        let slack = tokio::spawn(daemon::slack::run(
            daemon.clone(), paths.data_dir.clone(), stop_rx.clone(),
        ));
        let claim_coverage = tokio::spawn(daemon.clone().run_claim_coverage(stop_rx.clone()));
        let task_deadlines = tokio::spawn(daemon.clone().run_task_deadlines(stop_rx.clone()));
        let task_callbacks = tokio::spawn(daemon.clone().run_task_callbacks(stop_rx.clone()));
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let deck_share = daemon::deck_share::start(
            daemon.clone(), &paths.data_dir, api_cfg.share_port, api_cfg.tailscale, stop_rx.clone(),
        ).await;
        let api = tokio::spawn(api::run_listeners_ready(
            daemon.clone(), api_cfg, stop_rx.clone(), initial, Some(ready_tx),
        ));
        {
            let d = daemon.clone();
            tokio::task::spawn_blocking(move || d.prime_deck_folders());
        }
        tracing::info!(socket = %paths.socket.display(), db = %paths.db.display(), "styrd {} ready", styr_core::VERSION);

        let serve = async {
            let stop = async {
                tokio::select! {
                    () = shutdown => {}
                    () = daemon.self_restart.wait() => {}
                }
            };
            let result = ipc::serve(daemon.clone(), listener, stop).await;
            daemon.workload.stop();
            let _ = stop_tx.send(true);
            result
        };
        let maintenance = async {
            let _ = ready_rx.await;
            if *stop_rx.borrow() {
                return;
            }
            // Recovery and filesystem scans can be slow. Don't occupy an async
            // executor thread or delay accepting requests while they run.
            let d = daemon.clone();
            let dir = paths.data_dir.clone();
            let recovery = tokio::task::spawn_blocking(move || {
                uploads::prune(&dir);
                diagnostics::prune(&dir);
                daemon::looks_wrong::prune(&dir);
                d.recover_checks(stale_checks);
                d.recover_review_refs();
                if let Err(e) = daemon::tokens::ensure_price_config(&dir) {
                    tracing::warn!(%e, "could not create token price config");
                }
                d.resume_standalone_ladders();
                d.sweep_builds(daemon::night::explore::BUILDS_KEPT);
            });
            let dispatcher = tokio::spawn(daemon::pipeline::run(daemon.clone(), stop_rx.clone()));
            let live = tokio::spawn(live::run(daemon.clone(), stop_rx.clone()));
            let follower = tokio::spawn(follow::run(daemon.clone(), stop_rx.clone()));
            let tokens = tokio::spawn(daemon::tokens::run(daemon.clone(), stop_rx.clone()));
            let long_sessions = tokio::spawn(daemon::long_sessions::run(daemon.clone(), stop_rx.clone()));
            let circles = tokio::spawn(daemon::circles::run(daemon.clone(), stop_rx.clone()));
            let agent_watch = tokio::spawn(daemon::agent_watch::run(daemon.clone(), stop_rx.clone()));
            let brief_push = tokio::spawn(daemon::morning::run(daemon.clone(), stop_rx.clone()));
            let usage = tokio::spawn(daemon::usage_queue::run(daemon.clone(), stop_rx.clone()));
            let lead_waits = tokio::spawn(daemon::lead_wait::run(daemon.clone(), stop_rx.clone()));
            let lead_answers =
                tokio::spawn(daemon::lead_answers::run(daemon.clone(), stop_rx.clone()));
            let night_shift =
                tokio::spawn(daemon::night_shift::run(daemon.clone(), stop_rx.clone()));
            let jobs = tokio::spawn(daemon::jobs::run(daemon.clone(), stop_rx.clone()));
            let workload = tokio::spawn(workload::refresh(daemon.clone(), stop_rx.clone()));
            let machine = tokio::spawn(daemon::machine_watch::run(daemon.clone(), stop_rx.clone()));
            let builds = tokio::spawn(daemon::build_folders::run(daemon.clone(), stop_rx.clone()));
            let reaper = {
                let d = daemon.clone();
                let mut stop = stop_rx.clone();
                tokio::spawn(async move {
                    loop {
                        let daemon = d.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            if let Err(e) = daemon.reap_dead_sessions() {
                                tracing::warn!("checking for dead sessions: {e:#}");
                            }
                        }).await;
                        tokio::select! {
                            _ = stop.wait_for(|v| *v) => return,
                            _ = tokio::time::sleep(std::time::Duration::from_secs(30)) => {}
                        }
                    }
                })
            };
            let _ = recovery.await;
            let _ = dispatcher.await;
            let _ = live.await;
            let _ = follower.await;
            let _ = tokens.await;
            let _ = long_sessions.await;
            let _ = circles.await;
            let _ = agent_watch.await;
            let _ = brief_push.await;
            let _ = jobs.await;
            let _ = workload.await;
            let _ = machine.await;
            let _ = builds.await;
            let _ = usage.await;
            let _ = lead_waits.await;
            let _ = lead_answers.await;
            let _ = night_shift.await;
            let _ = reaper.await;
        };
        let (result, ()) = tokio::join!(serve, maintenance);
        let _ = api.await;
        if let Some(deck_share) = deck_share
            && tokio::time::timeout(std::time::Duration::from_secs(3), deck_share).await.is_err()
        {
            tracing::warn!("deck share listener did not stop in time");
        }
        let _ = health.await;
        let _ = notifier.await;
        let _ = quiet.await;
        let _ = recovery_watch.await;
        let _ = roundups.await;
        let _ = slack.await;
        let _ = claim_coverage.await;
        let _ = task_deadlines.await;
        let _ = task_callbacks.await;
        daemon.shells.shutdown();
        // Last: everything above stopped on purpose.
        daemon.recovery_clean_stop();
        result.map(|()| {
            if daemon.self_restart.has_begun() {
                Stopped::ToRestart
            } else {
                Stopped::Normally
            }
        })
    }).await;
    let _ = std::fs::remove_file(&paths.socket);
    tracing::info!("styrd stopped");
    result
}

// Run tests that exercise home-directory validation in their own process.
// Changing HOME inside the test runner would race unrelated tests.
#[cfg(test)]
fn isolated_test_home(test: &str) -> Option<tempfile::TempDir> {
    let (_, test) = test.split_once("::").unwrap();
    const CHILD: &str = "STYR_TEST_ISOLATED_HOME";
    if std::env::var(CHILD).as_deref() == Ok(test) {
        let home = std::env::var_os("HOME").unwrap();
        return Some(tempfile::tempdir_in(home).unwrap());
    }
    let home = tempfile::tempdir().unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test])
        .env(CHILD, test)
        .env("HOME", home.path())
        .env("STYR_HOME", home.path().join(".styrman"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "isolated {test}: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    None
}
