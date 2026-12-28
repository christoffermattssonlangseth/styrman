//! "Tell me when the checks finish": one push with the verdict of a check run,
//! whether Styrman ran it ("Done, checked") or the session's agent did (`styr
//! check`, `styr turn -- scripts/check`). At most one per session per
//! [`WINDOW`]; runs finishing meanwhile are summarised in one more at its end.
//! Held runs are kept in the database, so a restart doesn't lose them.

use super::Daemon;
use crate::push::Notification;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use styr_core::checks::{ChecksBrief, ChecksState, Verdict};
use styr_core::event::{EventKind, EventSource};
use styr_core::ids::{AgentKind, SessionId};
use styr_core::ipc::{SessionRole, SessionUpdate};
use tokio::time::{Duration, Instant};

const WINDOW: Duration = Duration::from_secs(600);
const MAX_SUMMARY_CHARS: usize = 300;
/// Meta key of a session's held runs.
const HELD_KEY: &str = "checks_held/";

/// A finished run, as its push says it.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Finished {
    at: String,
    passed: bool,
    /// Without test names, for the relay.
    short: String,
    full: String,
}

struct Recent {
    sent: Instant,
    held: Vec<Finished>,
}

#[derive(Default, Clone)]
pub(crate) struct Limiter(Arc<Mutex<HashMap<SessionId, Recent>>>);

impl Limiter {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<SessionId, Recent>> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// `save` keeps the held runs, under the limiter's lock so writes stay in order.
    fn admit(&self, session: &SessionId, run: Finished, save: impl FnOnce(&[Finished])) -> Admit {
        let mut recent = self.lock();
        match recent.get_mut(session) {
            Some(last) if !last.held.is_empty() || last.sent.elapsed() < WINDOW => {
                last.held.push(run);
                save(&last.held);
                // The first one held waits for the window; it takes the rest.
                if last.held.len() > 1 {
                    Admit::Held
                } else {
                    Admit::FlushAt(last.sent + WINDOW)
                }
            }
            _ => {
                let sent = Instant::now();
                recent.insert(session.clone(), Recent { sent, held: vec![] });
                Admit::Now
            }
        }
    }

    /// The runs held for `session`, counted as sent now.
    fn take(&self, session: &SessionId, save: impl FnOnce(&[Finished])) -> Vec<Finished> {
        self.lock().get_mut(session).map_or_else(Vec::new, |last| {
            last.sent = Instant::now();
            save(&[]);
            std::mem::take(&mut last.held)
        })
    }

    /// Runs a previous daemon still held.
    fn restore(&self, session: SessionId, held: Vec<Finished>) {
        let sent = Instant::now();
        self.lock().insert(session, Recent { sent, held });
    }
}

#[derive(Debug, PartialEq)]
enum Admit {
    Now,
    Held,
    FlushAt(Instant),
}

/// "repo/branch" of the checkout holding `folder` (a worktree counts as its repository).
fn place(folder: &Path) -> String {
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(folder)
            .args(args)
            .output()
            .ok()?;
        let text = String::from_utf8(out.stdout).ok()?.trim().to_owned();
        (out.status.success() && !text.is_empty()).then_some(text)
    };
    let repo = git(&["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .map(std::path::PathBuf::from)
        .and_then(|dir| dir.parent().map(Path::to_owned))
        .unwrap_or_else(|| folder.to_owned());
    let repo = repo
        .file_name()
        .map_or_else(|| "session".into(), |n| n.to_string_lossy().into_owned());
    match git(&["symbolic-ref", "--short", "-q", "HEAD"]) {
        Some(branch) => format!("{repo}/{branch}"),
        None => repo,
    }
}

/// What a failure says without details: a count at most. Summaries can hold
/// check names, commands or a config file's contents.
fn short_failed(tests: Option<u32>) -> String {
    match tests.filter(|n| *n > 0) {
        Some(1) => "failed: 1 test".into(),
        Some(n) => format!("failed: {n} tests"),
        None => "checks failed".into(),
    }
}

/// The push for one run, or for several held back.
fn notification(
    session: &SessionId,
    agent: &str,
    runs: &[Finished],
    details: bool,
) -> Option<Notification> {
    let last = runs.last()?;
    let text = if details { &last.full } else { &last.short };
    let body = if runs.len() == 1 {
        format!("{}: {text}", last.at)
    } else {
        let failed = runs.iter().filter(|r| !r.passed).count();
        format!(
            "{} check runs: {} passed, {failed} failed. Latest, {}: {text}",
            runs.len(),
            runs.len() - failed,
            last.at
        )
    };
    Some(Notification {
        title: format!("{agent} · checks"),
        body,
        session: Some(session.clone()),
        category: Some("CHECKS"),
        collapse_id: Some(format!("checks-{session}")),
        request: None,
    })
}

impl Daemon {
    /// An agent's own check run ended: show it in the session of `launch`.
    pub(crate) fn checks_verdict(
        &self,
        launch: &str,
        folder: &Path,
        passed: bool,
        summary: String,
        started_ms: i64,
        (tests_passed, tests_failed): (Option<u32>, Option<u32>),
    ) -> Result<()> {
        // Outside the gate: it runs git.
        let at = place(folder);
        // As in interrupted-check recovery: a session being forgotten meanwhile
        // must not be recreated by this ingest.
        let _gate = self.prompt_gate.lock().unwrap_or_else(|p| p.into_inner());
        let Some(session) = self.session_of_launch(launch) else {
            return Ok(());
        };
        let Some(rec) = self.lock().store.session(&session.id)? else {
            return Ok(());
        };
        let now = styr_core::event::now_ms();
        let brief = ChecksBrief {
            run: ulid::Ulid::generate().to_string().to_lowercase(),
            state: if passed {
                ChecksState::Passed
            } else {
                ChecksState::Failed
            },
            summary: summary.chars().take(MAX_SUMMARY_CHARS).collect(),
            passed: tests_passed,
            failed: tests_failed,
            started_ms,
            duration_ms: u64::try_from(now.saturating_sub(started_ms)).ok(),
            inferred: false,
            failure: None,
            rehearsed: false,
            by_command: Some(at),
        };
        self.ingest(
            &SessionUpdate::for_native(rec.native),
            EventSource::Daemon,
            vec![EventKind::AgentChecks { brief }],
        )?;
        Ok(())
    }

    /// Whether this session is a Lead, or one a Lead started.
    fn is_lead_run(&self, session: &SessionId) -> bool {
        let lead = |id: &SessionId| {
            self.lock()
                .store
                .session(id)
                .ok()
                .flatten()
                .is_some_and(|rec| rec.role == Some(SessionRole::Lead))
        };
        lead(session) || self.started_by_agent(session).is_some_and(|by| lead(&by))
    }

    fn finished_run(
        &self,
        session: &SessionId,
        brief: &ChecksBrief,
        cwd: Option<&Path>,
    ) -> Finished {
        let passed = brief.state == ChecksState::Passed;
        if let Some(at) = &brief.by_command {
            // A pass is only counts (`Verdict::text`).
            return Finished {
                at: at.clone(),
                passed,
                short: if passed {
                    brief.summary.clone()
                } else {
                    short_failed(brief.failed)
                },
                full: brief.summary.clone(),
            };
        }
        let stored = self
            .lock()
            .store
            .checks_run(&brief.run)
            .ok()
            .flatten()
            .map(|s| s.run)
            .filter(|run| run.session.as_ref() == Some(session));
        let root = stored.as_ref().map(|run| run.root.as_path()).or(cwd);
        let at = root.map_or_else(|| "session".into(), place);
        let (short, full) = match brief.state {
            ChecksState::Passed => {
                let text = match brief.passed {
                    Some(1) => "checks passed (1 test)".to_owned(),
                    Some(n) if n > 0 => format!("checks passed ({n} tests)"),
                    _ => "checks passed".to_owned(),
                };
                (text.clone(), text)
            }
            ChecksState::Failed => {
                let mut verdict = Verdict::default();
                if let Some(run) = &stored {
                    run.output.lines().for_each(|line| verdict.feed(line));
                }
                // The brief's count covers output the stored tail no longer has.
                let full = match (brief.failed.filter(|n| *n > 0), verdict.counts().1) {
                    (Some(n), Some(seen)) if n == seen => verdict.text(false),
                    (Some(n), _) => {
                        format!("failed: {n} {}", if n == 1 { "test" } else { "tests" })
                    }
                    (None, Some(_)) => verdict.text(false),
                    (None, None) => format!("failed: {}", brief.summary),
                };
                let tests = brief.failed.filter(|n| *n > 0).or(verdict.counts().1);
                (short_failed(tests), full)
            }
            _ => (
                "checks didn't finish".to_owned(),
                format!("checks didn't finish: {}", brief.summary),
            ),
        };
        Finished {
            at,
            passed,
            short,
            full,
        }
    }

    /// Push a finished run's verdict, now or with the others at the window's end.
    pub(crate) fn notify_checks_finished(
        self: &Arc<Self>,
        limiter: &Limiter,
        session: &SessionId,
        brief: &ChecksBrief,
    ) {
        if brief.state == ChecksState::Running || brief.rehearsed || self.pusher().is_none() {
            return;
        }
        let Ok(Some(summary)) = self.summary(session) else {
            return;
        };
        if !summary.shared {
            return;
        }
        let (daemon, limiter) = (self.clone(), limiter.clone());
        let (session, brief) = (session.clone(), brief.clone());
        tokio::spawn(async move {
            let (d, s) = (daemon.clone(), session.clone());
            let cwd = summary.cwd.clone();
            let Ok(run) =
                tokio::task::spawn_blocking(move || d.finished_run(&s, &brief, cwd.as_deref()))
                    .await
            else {
                return;
            };
            // A run nobody would hear of doesn't use up the window.
            if !daemon.has_checks_recipient(&session, &run).await {
                return;
            }
            let save = |held: &[Finished]| daemon.save_held_checks(&session, held);
            match limiter.admit(&session, run.clone(), save) {
                Admit::Now => daemon.push_checks(&session, &[run]).await,
                Admit::Held => {}
                Admit::FlushAt(at) => daemon.flush_checks(&limiter, &session, at).await,
            }
        });
    }

    /// Send what a previous daemon still held when it stopped.
    pub(crate) fn resume_held_checks(self: &Arc<Self>, limiter: &Limiter) {
        if self.pusher().is_none() {
            return;
        }
        for (session, held) in self.held_checks() {
            limiter.restore(session.clone(), held);
            let (daemon, limiter) = (self.clone(), limiter.clone());
            tokio::spawn(async move {
                daemon
                    .flush_checks(&limiter, &session, Instant::now())
                    .await;
            });
        }
    }

    async fn flush_checks(self: &Arc<Self>, limiter: &Limiter, session: &SessionId, at: Instant) {
        tokio::time::sleep_until(at).await;
        let runs = limiter.take(session, |held| self.save_held_checks(session, held));
        self.push_checks(session, &runs).await;
    }

    fn save_held_checks(&self, session: &SessionId, held: &[Finished]) {
        let key = format!("{HELD_KEY}{session}");
        let saved = if held.is_empty() {
            self.lock().store.delete_meta(&key)
        } else {
            serde_json::to_string(held)
                .map_err(anyhow::Error::from)
                .and_then(|value| self.lock().store.set_meta(&key, &value))
        };
        if let Err(error) = saved {
            tracing::warn!(%error, %session, "could not keep held check verdicts");
        }
    }

    fn held_checks(&self) -> Vec<(SessionId, Vec<Finished>)> {
        let rows = self
            .lock()
            .store
            .meta_with_prefix(HELD_KEY)
            .unwrap_or_default();
        rows.into_iter()
            .filter_map(|(key, value)| {
                let session = SessionId::from(key.strip_prefix(HELD_KEY)?);
                Some((session, serde_json::from_str(&value).ok()?))
            })
            .collect()
    }

    /// The notification for `runs`, without and with details. None once the session
    /// is no longer shared: it may have been unshared while they were held.
    fn checks_notifications(
        &self,
        session: &SessionId,
        runs: &[Finished],
    ) -> Option<(Notification, Notification)> {
        let summary = self.summary(session).ok()??;
        if !summary.shared {
            return None;
        }
        let agent = match summary.agent {
            AgentKind::Claude => "Claude",
            AgentKind::Antigravity => "agy",
            AgentKind::Codex => "Codex",
            AgentKind::Pty => "Agent",
        };
        Some((
            notification(session, agent, runs, false)?,
            notification(session, agent, runs, true)?,
        ))
    }

    async fn has_checks_recipient(self: &Arc<Self>, session: &SessionId, run: &Finished) -> bool {
        let Some((n, _)) = self.checks_notifications(session, std::slice::from_ref(run)) else {
            return false;
        };
        let lead = self.is_lead_run(session);
        for device in self.lock_store_devices().unwrap_or_default() {
            if !device.revoked
                && device.push_token.is_some()
                && device.notify_checks.wants(lead)
                && crate::push::wants(&device, n.category)
                && self.can_receive_push(&device.id, &n).await
            {
                return true;
            }
        }
        false
    }

    async fn push_checks(self: &Arc<Self>, session: &SessionId, runs: &[Finished]) {
        let Some((n, detailed)) = self.checks_notifications(session, runs) else {
            return;
        };
        let lead = self.is_lead_run(session);
        // Connected phones too: the app drops the banner for the conversation on screen.
        self.push_to_devices_filtered(&n, Some(&detailed), true, |device| {
            device.notify_checks.wants(lead)
        })
        .await;
    }

    /// The failed "Done, checked" run of `session` is being pushed: the sessions whose
    /// goal report would repeat it (its own and those that started it), and whether
    /// it counts as a Lead's run.
    pub(crate) fn checks_alert_covers(&self, session: &SessionId) -> (Vec<SessionId>, bool) {
        if !matches!(self.summary(session), Ok(Some(s)) if s.shared) {
            return (vec![], false);
        }
        let mut covered = vec![session.clone()];
        while covered.len() < 8
            && let Some(by) = covered.last().and_then(|id| self.started_by_agent(id))
            && !covered.contains(&by)
        {
            covered.push(by);
        }
        (covered, self.is_lead_run(session))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use styr_core::ids::NativeSessionRef;

    fn run(passed: bool) -> Finished {
        let text = if passed {
            "checks passed"
        } else {
            "failed: 1 test (a)"
        };
        Finished {
            at: "repo/main".into(),
            passed,
            short: text.split(" (").next().unwrap().into(),
            full: text.into(),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn one_push_per_session_per_window_then_a_summary() {
        let limiter = Limiter::default();
        let (a, b) = (SessionId::from("a"), SessionId::from("b"));
        assert_eq!(limiter.admit(&a, run(true), |_| {}), Admit::Now);
        assert_eq!(limiter.admit(&b, run(true), |_| {}), Admit::Now);
        let at = Instant::now() + WINDOW;
        assert_eq!(limiter.admit(&a, run(true), |_| {}), Admit::FlushAt(at));
        assert_eq!(limiter.admit(&a, run(false), |_| {}), Admit::Held);
        tokio::time::sleep_until(at).await;
        let held = limiter.take(&a, |_| {});
        let n = notification(&a, "Claude", &held, true).unwrap();
        assert_eq!(
            n.body,
            "2 check runs: 1 passed, 1 failed. Latest, repo/main: failed: 1 test (a)"
        );
        // The summary counts as this window's push.
        assert!(matches!(
            limiter.admit(&a, run(true), |_| {}),
            Admit::FlushAt(_)
        ));
    }

    #[test]
    fn an_agents_own_run_shows_in_its_session() {
        let daemon = Daemon::open(crate::store::Store::open_in_memory().unwrap(), vec![]).unwrap();
        let native = NativeSessionRef::new(AgentKind::Claude, "n");
        daemon
            .ingest(
                &SessionUpdate::for_native(native.clone()),
                EventSource::Daemon,
                vec![],
            )
            .unwrap();
        let session = daemon.set_sharing(&native, true).unwrap();
        daemon.terminals.link_pending(&session, "launch");
        let folder = tempfile::tempdir().unwrap();
        let summary = "checks passed (Rust 2)".to_owned();
        daemon
            .checks_verdict(
                "launch",
                folder.path(),
                true,
                summary.clone(),
                1,
                (Some(2), None),
            )
            .unwrap();
        let events = daemon.lock().store.events_since(&session, 0, 100).unwrap();
        let brief = events
            .iter()
            .find_map(|e| match &e.kind {
                EventKind::AgentChecks { brief } => Some(brief),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            (brief.state, &brief.summary),
            (ChecksState::Passed, &summary)
        );
        assert!(brief.by_command.is_some());
        // Not a "Done, checked" run: the session's badge stays as it was.
        assert!(daemon.checks_brief(&session).is_none());
        assert!(!daemon.is_lead_run(&session));
        // Unshared while its verdicts were held: nothing more goes out.
        assert!(
            daemon
                .checks_notifications(&session, &[run(true)])
                .is_some()
        );
        daemon.set_sharing(&native, false).unwrap();
        assert!(
            daemon
                .checks_notifications(&session, &[run(true)])
                .is_none()
        );
    }

    #[tokio::test]
    async fn held_runs_survive_a_restart() {
        let daemon = Daemon::open(crate::store::Store::open_in_memory().unwrap(), vec![]).unwrap();
        let session = SessionId::from("a");
        let limiter = Limiter::default();
        let save = |held: &[Finished]| daemon.save_held_checks(&session, held);
        assert_eq!(limiter.admit(&session, run(true), save), Admit::Now);
        assert!(matches!(
            limiter.admit(&session, run(false), save),
            Admit::FlushAt(_)
        ));
        let kept = daemon.held_checks();
        assert_eq!(kept.len(), 1);
        let after = Limiter::default();
        after.restore(kept[0].0.clone(), kept[0].1.clone());
        let held = after.take(&session, save);
        assert_eq!((held.len(), held[0].passed), (1, false));
        assert!(daemon.held_checks().is_empty());
    }

    #[test]
    fn a_config_error_stays_on_the_mac_without_details() {
        let daemon = Daemon::open(crate::store::Store::open_in_memory().unwrap(), vec![]).unwrap();
        let brief = ChecksBrief {
            run: "r".into(),
            state: ChecksState::Error,
            summary: "line 3: unexpected rnu = Str(\"deploy --key hunter2\")".into(),
            passed: None,
            failed: None,
            started_ms: 1,
            duration_ms: None,
            inferred: false,
            failure: None,
            rehearsed: false,
            by_command: None,
        };
        let run = daemon.finished_run(&SessionId::from("a"), &brief, None);
        assert_eq!(run.short, "checks didn't finish");
        assert!(run.full.contains("hunter2"));
    }
}
