//! "Tell me when the checks finish": one push with the verdict of a check run,
//! whether Styrman ran it ("Done, checked") or the session's agent did (`styr
//! check`, `styr turn -- scripts/check`). At most one per session per
//! [`WINDOW`]; runs finishing meanwhile are summarised in one more at its end.

use super::Daemon;
use crate::push::Notification;
use anyhow::Result;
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

/// A finished run, as its push says it.
#[derive(Clone)]
struct Finished {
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

    fn admit(&self, session: &SessionId, run: Finished) -> Admit {
        let mut recent = self.lock();
        match recent.get_mut(session) {
            Some(last) if !last.held.is_empty() || last.sent.elapsed() < WINDOW => {
                last.held.push(run);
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
    fn take(&self, session: &SessionId) -> Vec<Finished> {
        self.lock().get_mut(session).map_or_else(Vec::new, |last| {
            last.sent = Instant::now();
            std::mem::take(&mut last.held)
        })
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

/// The push for one run, or for several held back.
fn notification(session: &SessionId, agent: &str, runs: &[Finished], details: bool) -> Option<Notification> {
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
        let Some(session) = self.session_of_launch(launch) else {
            return Ok(());
        };
        let Some(rec) = self.lock().store.session(&session.id)? else {
            return Ok(());
        };
        let now = styr_core::event::now_ms();
        let brief = ChecksBrief {
            run: ulid::Ulid::generate().to_string().to_lowercase(),
            state: if passed { ChecksState::Passed } else { ChecksState::Failed },
            summary: summary.chars().take(MAX_SUMMARY_CHARS).collect(),
            passed: tests_passed,
            failed: tests_failed,
            started_ms,
            duration_ms: u64::try_from(now.saturating_sub(started_ms)).ok(),
            inferred: false,
            failure: None,
            rehearsed: false,
            by_command: Some(place(folder)),
        };
        self.ingest(
            &SessionUpdate::for_native(rec.native),
            EventSource::Daemon,
            vec![EventKind::Checks { brief }],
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

    fn finished_run(&self, session: &SessionId, brief: &ChecksBrief, cwd: Option<&Path>) -> Finished {
        let passed = brief.state == ChecksState::Passed;
        if let Some(at) = &brief.by_command {
            let short = brief.summary.split(" (").next().unwrap_or_default();
            return Finished {
                at: at.clone(),
                passed,
                short: if passed { brief.summary.clone() } else { short.to_owned() },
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
                    (Some(n), _) => format!("failed: {n} {}", if n == 1 { "test" } else { "tests" }),
                    (None, Some(_)) => verdict.text(false),
                    (None, None) => format!("failed: {}", brief.summary),
                };
                let short = full.split(" (").next().unwrap_or_default().to_owned();
                (short, full)
            }
            _ => {
                let text = format!("checks didn't finish: {}", brief.summary);
                (text.clone(), text)
            }
        };
        Finished { at, passed, short, full }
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
        let agent = match summary.agent {
            AgentKind::Claude => "Claude",
            AgentKind::Antigravity => "agy",
            AgentKind::Codex => "Codex",
            AgentKind::Pty => "Agent",
        };
        let (daemon, limiter) = (self.clone(), limiter.clone());
        let (session, brief) = (session.clone(), brief.clone());
        tokio::spawn(async move {
            let (d, s) = (daemon.clone(), session.clone());
            let cwd = summary.cwd.clone();
            let Ok(run) = tokio::task::spawn_blocking(move || d.finished_run(&s, &brief, cwd.as_deref())).await
            else {
                return;
            };
            let runs = match limiter.admit(&session, run.clone()) {
                Admit::Now => vec![run],
                Admit::Held => return,
                Admit::FlushAt(at) => {
                    tokio::time::sleep_until(at).await;
                    limiter.take(&session)
                }
            };
            let (Some(n), Some(detailed)) = (
                notification(&session, agent, &runs, false),
                notification(&session, agent, &runs, true),
            ) else {
                return;
            };
            let lead = daemon.is_lead_run(&session);
            daemon
                .push_to_devices_filtered(&n, Some(&detailed), false, |device| {
                    device.notify_checks.wants(lead)
                })
                .await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use styr_core::ids::NativeSessionRef;

    fn run(passed: bool) -> Finished {
        let text = if passed { "checks passed" } else { "failed: 1 test (a)" };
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
        assert_eq!(limiter.admit(&a, run(true)), Admit::Now);
        assert_eq!(limiter.admit(&b, run(true)), Admit::Now);
        let at = Instant::now() + WINDOW;
        assert_eq!(limiter.admit(&a, run(true)), Admit::FlushAt(at));
        assert_eq!(limiter.admit(&a, run(false)), Admit::Held);
        tokio::time::sleep_until(at).await;
        let held = limiter.take(&a);
        let n = notification(&a, "Claude", &held, true).unwrap();
        assert_eq!(
            n.body,
            "2 check runs: 1 passed, 1 failed. Latest, repo/main: failed: 1 test (a)"
        );
        // The summary counts as this window's push.
        assert!(matches!(limiter.admit(&a, run(true)), Admit::FlushAt(_)));
    }

    #[test]
    fn an_agents_own_run_shows_in_its_session() {
        let daemon = Daemon::open(crate::store::Store::open_in_memory().unwrap(), vec![]).unwrap();
        let native = NativeSessionRef::new(AgentKind::Claude, "n");
        daemon
            .ingest(&SessionUpdate::for_native(native.clone()), EventSource::Daemon, vec![])
            .unwrap();
        let session = daemon.set_sharing(&native, true).unwrap();
        daemon.terminals.link_pending(&session, "launch");
        let folder = tempfile::tempdir().unwrap();
        let summary = "checks passed (Rust 2)".to_owned();
        daemon
            .checks_verdict("launch", folder.path(), true, summary.clone(), 1, (Some(2), None))
            .unwrap();
        let events = daemon.lock().store.events_since(&session, 0, 100).unwrap();
        let brief = events
            .iter()
            .find_map(|e| match &e.kind {
                EventKind::Checks { brief } => Some(brief),
                _ => None,
            })
            .unwrap();
        assert_eq!((brief.state, &brief.summary), (ChecksState::Passed, &summary));
        assert!(brief.by_command.is_some());
        // Not a "Done, checked" run: the session's badge stays as it was.
        assert!(daemon.checks_brief(&session).is_none());
        assert!(!daemon.is_lead_run(&session));
    }
}
