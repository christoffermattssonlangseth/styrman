//! Agent update watch: notice when Claude Code, Codex or agy changes version, check
//! the new version at once (`styr doctor --live --agent <a>`, in the background), and
//! tell the user how it went before a broken approval menu leaves them stuck.
//!
//! State lives in the store's meta table:
//! - `seen.<agent>`: the version last seen (from the agent's hooks);
//! - `updates`: the last few version changes (JSON list of [`AgentUpdate`]);
//! - `check.<agent>`: the last live check (JSON [`AgentCheck`]);
//! - `watch.tried.<agent>`: the version an automatic check last ran for (one per version);
//! - `agent_watch`: `on` (default), `all` (push passing checks too) or `off`.

use super::*;
use std::time::Duration;
use styr_core::ipc::{AgentCheck, AgentUpdate, AgentWatchMode};

/// How many version changes `styr agents` keeps.
const UPDATES_KEPT: usize = 20;
/// The longest an automatic check waits for the agent's own sessions to finish a turn.
const MAX_DEFER: Duration = Duration::from_secs(60 * 60);
/// The longest an automatic check may take before it counts as failed.
pub const CHECK_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// What `Daemon` keeps for the watch outside the store.
#[derive(Default)]
pub struct AgentWatch {
    /// Woken when a version changes, so the check starts at once.
    pub kick: tokio::sync::Notify,
    /// The agent being checked right now.
    checking: Mutex<Option<AgentKind>>,
    /// When a due check was first put off because the agent was mid-turn.
    deferred: Mutex<HashMap<AgentKind, std::time::Instant>>,
}

/// The agents whose versions are watched.
pub const WATCHED: [AgentKind; 3] = [AgentKind::Claude, AgentKind::Codex, AgentKind::Antigravity];

pub fn agent_name(agent: AgentKind) -> &'static str {
    match agent {
        AgentKind::Claude => "Claude Code",
        AgentKind::Antigravity => "agy",
        AgentKind::Codex => "Codex",
        AgentKind::Pty => "agent",
    }
}

/// The line for a finished check: "Codex 0.174.0 installed — checked, works".
pub fn check_line(agent: AgentKind, c: &AgentCheck) -> String {
    let name = agent_name(agent);
    if c.ok {
        format!("{name} {} installed — checked, works", c.version)
    } else if c.failures.is_empty() {
        format!(
            "{name} {} installed — its check failed. Styrman will be updated.",
            c.version
        )
    } else {
        format!(
            "{name} {} installed — {}. Styrman will be updated.",
            c.version,
            c.failures.join("; ")
        )
    }
}

fn now_ms() -> i64 {
    styr_core::event::now_ms()
}

impl Daemon {
    /// A hook reported `version` of `agent`. A change from the version seen before is
    /// recorded (audit + `styr agents`) and wakes the watch to check it.
    pub(crate) fn saw_agent_version(&self, agent: AgentKind, version: &str) {
        let key = format!("seen.{agent}");
        let previous = {
            let mut g = self.lock();
            let previous = g.store.meta(&key).ok().flatten();
            if previous.as_deref() == Some(version) {
                return;
            }
            let _ = g.store.set_meta(&key, version);
            previous
        };
        tracing::info!(%agent, version, ?previous, "agent version");
        let Some(from) = previous else {
            return;
        };
        let update = AgentUpdate {
            agent,
            from: from.clone(),
            to: version.to_owned(),
            at_ms: now_ms(),
        };
        {
            let mut g = self.lock();
            let mut list: Vec<AgentUpdate> = g
                .store
                .meta("updates")
                .ok()
                .flatten()
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default();
            list.push(update);
            let skip = list.len().saturating_sub(UPDATES_KEPT);
            list.drain(..skip);
            if let Ok(s) = serde_json::to_string(&list) {
                let _ = g.store.set_meta("updates", &s);
            }
        }
        self.audit(audit::AuditEntry::new(
            audit::AuditKind::AgentUpdate,
            format!("{} updated from {from} to {version}", agent_name(agent)),
        ));
        self.agent_watch.kick.notify_one();
    }

    pub fn agent_updates(&self) -> Vec<AgentUpdate> {
        self.lock()
            .store
            .meta("updates")
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn last_check(&self, agent: AgentKind) -> Option<AgentCheck> {
        self.lock()
            .store
            .meta(&format!("check.{agent}"))
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str(&s).ok())
    }

    /// Record a live check; a passing one marks the version verified.
    pub fn record_check(&self, agent: AgentKind, check: &AgentCheck) -> Result<()> {
        if check.ok {
            self.mark_verified(agent, &check.version)?;
        }
        self.lock()
            .store
            .set_meta(&format!("check.{agent}"), &serde_json::to_string(check)?)?;
        if check.automatic || !check.ok {
            self.audit(audit::AuditEntry::new(
                audit::AuditKind::AgentUpdate,
                check_line(agent, check),
            ));
        }
        Ok(())
    }

    pub fn agent_watch_mode(&self) -> AgentWatchMode {
        self.lock()
            .store
            .meta("agent_watch")
            .ok()
            .flatten()
            .and_then(|s| s.parse().ok())
            .unwrap_or_default()
    }

    pub fn set_agent_watch_mode(&self, mode: AgentWatchMode) -> Result<()> {
        self.lock().store.set_meta("agent_watch", mode.as_str())?;
        if mode != AgentWatchMode::Off {
            self.agent_watch.kick.notify_one();
        }
        Ok(())
    }

    pub fn agent_checking(&self) -> Option<AgentKind> {
        *self
            .agent_watch
            .checking
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }

    /// Any of the user's own sessions of `agent` in the middle of a turn.
    fn agent_busy(&self, agent: AgentKind) -> bool {
        let g = self.lock();
        g.store.sessions().is_ok_and(|all| {
            all.iter().any(|r| {
                r.native.agent == agent
                    && g.trackers.get(&r.id).is_some_and(|t| {
                        matches!(
                            t.status(),
                            styr_core::SessionStatus::Working
                                | styr_core::SessionStatus::NeedsApproval
                        )
                    })
            })
        })
    }

    /// The next agent whose current version wants an automatic check, with that
    /// version: not verified, not checked or tried at this version, and (for up to
    /// an hour) none of its sessions mid-turn.
    pub(crate) fn due_check(&self) -> Option<(AgentKind, String)> {
        if self.agent_watch_mode() == AgentWatchMode::Off {
            return None;
        }
        for agent in WATCHED {
            let Some(version) = self
                .lock()
                .store
                .meta(&format!("seen.{agent}"))
                .ok()
                .flatten()
            else {
                continue;
            };
            if self.is_verified(agent, &version)
                || self.last_check(agent).is_some_and(|c| c.version == version)
                || self
                    .lock()
                    .store
                    .meta(&format!("watch.tried.{agent}"))
                    .ok()
                    .flatten()
                    .as_deref()
                    == Some(version.as_str())
            {
                continue;
            }
            // Only versions that arrived as an update: a first sighting (a new install
            // of Styrman) keeps the plain "not checked yet" warning.
            if !self
                .agent_updates()
                .iter()
                .any(|u| u.agent == agent && u.to == version)
            {
                continue;
            }
            if self.agent_busy(agent) {
                let mut d = self
                    .agent_watch
                    .deferred
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                let since = *d.entry(agent).or_insert_with(std::time::Instant::now);
                if since.elapsed() < MAX_DEFER {
                    continue;
                }
            }
            return Some((agent, version));
        }
        None
    }

    /// Run every due check, one at a time, with `run` (which starts the check and
    /// returns once it's over; the check reports itself through `AgentChecked`), then
    /// tell the user how it went.
    pub(crate) async fn run_due_checks<F, Fut>(self: &Arc<Self>, run: F)
    where
        F: Fn(AgentKind) -> Fut,
        Fut: std::future::Future<Output = Result<()>>,
    {
        while let Some((agent, version)) = self.due_check() {
            let _ = self
                .lock()
                .store
                .set_meta(&format!("watch.tried.{agent}"), &version);
            self.agent_watch
                .deferred
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&agent);
            *self
                .agent_watch
                .checking
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = Some(agent);
            tracing::info!(%agent, version, "checking the new agent version");
            let outcome = run(agent).await;
            *self
                .agent_watch
                .checking
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = None;
            // The check reports itself; one that didn't (crashed, timed out, the
            // agent couldn't start) is recorded here as failed.
            let check = match self.last_check(agent) {
                Some(c) if c.version == version => c,
                _ => {
                    let why = match outcome {
                        Err(e) => format!("its check didn't finish ({e:#})"),
                        Ok(()) => "its check didn't finish".to_owned(),
                    };
                    let c = AgentCheck {
                        version: version.clone(),
                        at_ms: now_ms(),
                        ok: false,
                        failures: vec![why],
                        automatic: true,
                    };
                    if let Err(e) = self.record_check(agent, &c) {
                        tracing::warn!("recording the agent check: {e:#}");
                    }
                    c
                }
            };
            tracing::info!(%agent, ok = check.ok, "agent check: {}", check_line(agent, &check));
            if let Some(n) = self.check_notification(agent, &check) {
                self.push_to_devices(&n, true).await;
            }
        }
    }

    /// The push for a finished check: always for a failure, for a pass only with
    /// `styr config agent-watch all`.
    pub(crate) fn check_notification(
        &self,
        agent: AgentKind,
        check: &AgentCheck,
    ) -> Option<crate::push::Notification> {
        if check.ok && self.agent_watch_mode() != AgentWatchMode::All {
            return None;
        }
        Some(crate::push::Notification {
            title: format!("Styrman · {} updated", agent_name(agent)),
            body: check_line(agent, check),
            session: None,
            category: Some("AGENT_UPDATE"),
            collapse_id: Some(format!("agent-update-{agent}")),
            request: None,
        })
    }
}

/// Start `styr doctor --live --agent <a> --auto` in the user's login shell (their
/// PATH, as in a terminal) and wait for it, up to [`CHECK_TIMEOUT`].
pub async fn run_check_process(agent: AgentKind) -> Result<()> {
    anyhow::ensure!(
        !crate::launcher::launches_off(),
        "this daemon starts nothing on the Mac (STYR_NO_LAUNCH)"
    );
    let styr = std::env::current_exe()?
        .parent()
        .map(|d| d.join("styr"))
        .filter(|p| p.is_file())
        .context("styr isn't next to styrd")?;
    let quoted = format!("'{}'", styr.display().to_string().replace('\'', r"'\''"));
    let mut child = tokio::process::Command::new(crate::launcher::login_shell())
        .arg("-lc")
        .arg(format!(
            "{quoted} doctor --live --agent {} --auto >/dev/null 2>&1",
            agent.as_str()
        ))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("starting the check")?;
    match tokio::time::timeout(CHECK_TIMEOUT, child.wait()).await {
        Ok(status) => {
            status?;
            Ok(())
        }
        Err(_) => {
            let _ = child.kill().await;
            anyhow::bail!("it took over {} minutes", CHECK_TIMEOUT.as_secs() / 60)
        }
    }
}

/// The watch: wakes when a version changes (and every few minutes, for checks put
/// off while the agent was busy) and runs whatever check is due.
pub async fn run(daemon: Arc<Daemon>, mut stop: tokio::sync::watch::Receiver<bool>) {
    // An in-process daemon with no agent adapters must not probe or launch
    // installed agents. The service supplies all of the normal adapters.
    if WATCHED.iter().all(|agent| daemon.adapter(*agent).is_none()) {
        return;
    }
    let mut last_look: Option<std::time::Instant> = None;
    loop {
        if last_look.is_none_or(|t| t.elapsed() >= LOOK_EVERY) {
            last_look = Some(std::time::Instant::now());
            for (agent, version) in installed_versions().await {
                daemon.saw_agent_version(agent, &version);
            }
        }
        daemon.run_due_checks(run_check_process).await;
        tokio::select! {
            _ = stop.wait_for(|v| *v) => return,
            _ = daemon.agent_watch.kick.notified() => {}
            _ = tokio::time::sleep(Duration::from_secs(5 * 60)) => {}
        }
    }
}

/// How often the installed agents are asked their version (also at start), so an
/// update is checked before the first session runs on it, and Codex, whose hooks
/// don't say their version, is watched too.
const LOOK_EVERY: Duration = Duration::from_secs(60 * 60);

/// The installed version of each agent found on this machine (`<agent> --version`,
/// past Styrman's wrappers, ten seconds at most each).
async fn installed_versions() -> Vec<(AgentKind, String)> {
    let mut found = vec![];
    for (agent, bin) in [
        (AgentKind::Claude, "claude"),
        (AgentKind::Codex, "codex"),
        (AgentKind::Antigravity, "agy"),
    ] {
        let Some(path) = crate::gatekeeper::real_bin(bin) else {
            continue;
        };
        let mut cmd = tokio::process::Command::new(&path);
        cmd.arg("--version")
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        let Ok(Ok(out)) = tokio::time::timeout(Duration::from_secs(10), cmd.output()).await else {
            continue;
        };
        if let Some(v) = first_version(&String::from_utf8_lossy(&out.stdout)) {
            found.push((agent, v));
        }
    }
    found
}

/// The first dotted number in `--version` output: "codex-cli 0.173.0" → 0.173.0,
/// "2.1.340 (Claude Code)" → 2.1.340.
fn first_version(text: &str) -> Option<String> {
    text.split_whitespace()
        .map(|w| w.trim_start_matches('v'))
        .find(|w| {
            w.split('.').count() >= 2
                && w.split('.')
                    .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
        })
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    #[test]
    fn version_lines_of_each_agent() {
        use super::first_version as f;
        assert_eq!(f("codex-cli 0.173.0\n").as_deref(), Some("0.173.0"));
        assert_eq!(f("2.1.340 (Claude Code)\n").as_deref(), Some("2.1.340"));
        assert_eq!(f("agy v1.5.26").as_deref(), Some("1.5.26"));
        assert_eq!(f("no version here"), None);
    }

    use super::*;
    use crate::store::Store;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn daemon() -> Arc<Daemon> {
        Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap()
    }

    #[test]
    fn a_new_version_is_recorded_as_an_update_and_audited() {
        let d = daemon();
        d.saw_agent_version(AgentKind::Codex, "0.173.0");
        assert!(
            d.agent_updates().is_empty(),
            "a first sighting is no update"
        );
        assert_eq!(d.due_check(), None);
        d.saw_agent_version(AgentKind::Codex, "0.173.0");
        d.saw_agent_version(AgentKind::Codex, "0.174.0");
        let u = d.agent_updates();
        assert_eq!(u.len(), 1);
        assert_eq!(
            (u[0].from.as_str(), u[0].to.as_str()),
            ("0.173.0", "0.174.0")
        );
        let audit = d.lock().store.audit_entries(0, 10, None).unwrap();
        assert!(
            audit.iter().any(|e| e.kind == audit::AuditKind::AgentUpdate
                && e.detail == "Codex updated from 0.173.0 to 0.174.0"),
            "{audit:?}"
        );
        assert_eq!(d.due_check(), Some((AgentKind::Codex, "0.174.0".into())));
    }

    #[test]
    fn updates_are_capped() {
        let d = daemon();
        for i in 0..30 {
            d.saw_agent_version(AgentKind::Claude, &format!("2.{i}.0"));
        }
        let u = d.agent_updates();
        assert_eq!(u.len(), UPDATES_KEPT);
        assert_eq!(u.last().unwrap().to, "2.29.0");
    }

    fn check(version: &str, ok: bool, failures: &[&str]) -> AgentCheck {
        AgentCheck {
            version: version.into(),
            at_ms: 1,
            ok,
            failures: failures.iter().map(|s| s.to_string()).collect(),
            automatic: true,
        }
    }

    #[tokio::test]
    async fn a_due_check_runs_once_per_version_and_a_pass_verifies() {
        let d = daemon();
        d.saw_agent_version(AgentKind::Codex, "0.173.0");
        d.saw_agent_version(AgentKind::Codex, "0.174.0");
        let runs = Arc::new(AtomicUsize::new(0));
        let (d2, r2) = (d.clone(), runs.clone());
        d.run_due_checks(move |agent| {
            let (d, r) = (d2.clone(), r2.clone());
            async move {
                r.fetch_add(1, Ordering::SeqCst);
                assert_eq!(d.agent_checking(), Some(agent));
                d.record_check(agent, &check("0.174.0", true, &[]))
            }
        })
        .await;
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert!(d.is_verified(AgentKind::Codex, "0.174.0"));
        assert!(d.agent_warnings().is_empty(), "{:?}", d.agent_warnings());
        assert_eq!(d.agent_checking(), None);
        // Nothing more to do for this version.
        d.run_due_checks(|_| async { panic!("ran twice") }).await;
    }

    #[tokio::test]
    async fn a_failing_check_warns_in_plain_words_and_pushes() {
        let d = daemon();
        d.saw_agent_version(AgentKind::Antigravity, "1.5.26");
        d.saw_agent_version(AgentKind::Antigravity, "1.5.27");
        let d2 = d.clone();
        d.run_due_checks(move |agent| {
            let d = d2.clone();
            async move {
                d.record_check(
                    agent,
                    &check(
                        "1.5.27",
                        false,
                        &["approvals may need the terminal: its menu didn't read"],
                    ),
                )
            }
        })
        .await;
        assert!(!d.is_verified(AgentKind::Antigravity, "1.5.27"));
        assert_eq!(
            d.agent_warnings(),
            vec![
                "agy 1.5.27 installed — approvals may need the terminal: its menu didn't read. Styrman will be updated."
            ]
        );
        let c = d.last_check(AgentKind::Antigravity).unwrap();
        let n = d.check_notification(AgentKind::Antigravity, &c).unwrap();
        assert_eq!(n.category, Some("AGENT_UPDATE"));
        assert!(n.body.starts_with("agy 1.5.27 installed — approvals"));
        d.run_due_checks(|_| async { panic!("ran twice") }).await;
    }

    #[tokio::test]
    async fn a_check_that_never_reports_counts_as_failed() {
        let d = daemon();
        d.saw_agent_version(AgentKind::Claude, "2.1.0");
        d.saw_agent_version(AgentKind::Claude, "2.2.0");
        d.run_due_checks(|_| async { anyhow::bail!("it took over 10 minutes") })
            .await;
        let c = d.last_check(AgentKind::Claude).unwrap();
        assert!(!c.ok);
        assert_eq!(c.version, "2.2.0");
        assert!(c.failures[0].contains("didn't finish"), "{c:?}");
    }

    #[test]
    fn passing_checks_push_only_when_asked() {
        let d = daemon();
        let pass = check("0.174.0", true, &[]);
        assert_eq!(
            check_line(AgentKind::Codex, &pass),
            "Codex 0.174.0 installed — checked, works"
        );
        assert!(d.check_notification(AgentKind::Codex, &pass).is_none());
        d.set_agent_watch_mode(AgentWatchMode::All).unwrap();
        assert!(d.check_notification(AgentKind::Codex, &pass).is_some());
    }

    #[test]
    fn off_means_no_automatic_check() {
        let d = daemon();
        d.saw_agent_version(AgentKind::Codex, "0.173.0");
        d.saw_agent_version(AgentKind::Codex, "0.174.0");
        d.set_agent_watch_mode(AgentWatchMode::Off).unwrap();
        assert_eq!(d.agent_watch_mode(), AgentWatchMode::Off);
        assert_eq!(d.due_check(), None);
        assert!(
            d.agent_warnings()[0].contains("hasn't been checked"),
            "{:?}",
            d.agent_warnings()
        );
    }
}
