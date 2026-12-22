//! "Your Mac went quiet".
//!
//! While agents are working, this Mac arms a timer at its push relay and keeps
//! pushing it back. A Mac that sleeps, freezes, loses the network or loses power
//! stops doing so, and the relay alerts the owner's phones. When the Mac is back
//! (a jump in the clock, a beat that works again, or a restart), the agents that
//! were working are sorted into resumed and died for one card on the phone.
//!
//! Without a relay (`styr push relay`) there is no alert; the card still shows.
//! What was working is kept in the store's `meta` under `quiet.state`, the card
//! under `quiet.report`. A normal shutdown (`styr service restart`) disarms.

use super::*;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::Path;
use styr_core::phone::PushPlatform;
use styr_core::quiet::{QuietAgent, QuietOutcome, QuietReport};

const TICK: Duration = Duration::from_secs(15);
const BEAT_MS: i64 = 60_000;
/// Silence this long is "quiet", here and at the relay (three missed beats).
const QUIET_AFTER_MS: i64 = 4 * 60_000;
/// Time for agents to reconnect, or be found dead, before the card is written.
const SETTLE_MS: i64 = 90_000;
const MAX_DEVICES: usize = 8;
const STATE: &str = "quiet.state";
const REPORT: &str = "quiet.report";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Working {
    session: SessionId,
    agent: AgentKind,
    repo: String,
    title: Option<String>,
    pid: Option<u32>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct State {
    seen_ms: i64,
    agents: Vec<Working>,
}

struct Lost {
    since_ms: i64,
    back_ms: i64,
    agents: Vec<Working>,
    /// A quick restart: only worth a card if something died.
    only_if_died: bool,
}

/// The relay's timer, as far as this Mac knows.
struct Armed {
    ack_ms: i64,
    agents: Vec<Working>,
}

#[derive(Default)]
pub struct Monitor {
    state: State,
    loaded: bool,
    lost: Option<Lost>,
    armed: Option<Armed>,
    beat_ms: i64,
}

impl Monitor {
    fn lose(&mut self, since_ms: i64, back_ms: i64, agents: Vec<Working>, only_if_died: bool) {
        if agents.is_empty() {
            return;
        }
        match &mut self.lost {
            Some(lost) => {
                lost.since_ms = lost.since_ms.min(since_ms);
                lost.back_ms = back_ms;
                lost.only_if_died &= only_if_died;
                for agent in agents {
                    if !lost.agents.iter().any(|a| a.session == agent.session) {
                        lost.agents.push(agent);
                    }
                }
            }
            None => {
                self.lost = Some(Lost {
                    since_ms,
                    back_ms,
                    agents,
                    only_if_died,
                })
            }
        }
    }
}

fn process_alive(pid: u32) -> bool {
    // SAFETY: kill with signal 0 only checks that the process exists.
    (unsafe { libc::kill(pid as libc::pid_t, 0) }) == 0
        || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

fn clock(ms: i64) -> String {
    let secs = (ms + crate::budget::local_offset(ms)).div_euclid(1000);
    let day = secs.rem_euclid(86_400);
    format!("{:02}:{:02}", day / 3600, day % 3600 / 60)
}

fn alert(host: &str, since_ms: i64, working: usize) -> crate::push::Notification {
    let agents = if working == 1 {
        "1 agent was".to_owned()
    } else {
        format!("{working} agents were")
    };
    crate::push::Notification {
        title: format!("{host} went quiet"),
        body: format!(
            "Stopped answering at {}. {agents} working.",
            clock(since_ms)
        ),
        session: None,
        category: None,
        collapse_id: Some("mac-quiet".into()),
        request: None,
    }
}

impl Daemon {
    /// The card and the alert are for this Mac's owner.
    pub(crate) fn sees_quiet_report(&self, device: &str) -> bool {
        self.check(device, crate::api::Need::Manage, None).is_ok()
    }

    pub fn quiet_report(&self) -> Option<QuietReport> {
        let text = self.lock().store.meta(REPORT).ok().flatten()?;
        serde_json::from_str(&text).ok()
    }

    pub fn dismiss_quiet_report(&self, id: &str) -> Result<()> {
        if self.quiet_report().is_some_and(|r| r.id == id) {
            self.lock().store.set_meta(REPORT, "")?;
            let _ = self.bus.send(BusMsg::QuietChanged);
        }
        Ok(())
    }

    /// Shared sessions in the middle of work.
    fn working_agents(&self) -> Result<Vec<Working>> {
        let g = self.lock();
        let mut out = vec![];
        for (id, tracker) in &g.trackers {
            if !matches!(
                tracker.status(),
                styr_core::SessionStatus::Working | styr_core::SessionStatus::NeedsApproval
            ) {
                continue;
            }
            let Some(r) = g.store.session(id)? else {
                continue;
            };
            if !r.shared {
                continue;
            }
            out.push(Working {
                session: r.id,
                agent: r.native.agent,
                repo: r
                    .cwd
                    .as_deref()
                    .and_then(Path::file_name)
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                title: r.title,
                pid: r.agent_pid,
            });
        }
        out.sort_by(|a, b| a.session.as_str().cmp(b.session.as_str()));
        Ok(out)
    }

    fn quiet_outcome(&self, agent: &Working, back_ms: i64) -> QuietOutcome {
        let Ok(Some(s)) = self.summary(&agent.session) else {
            return QuietOutcome::Died;
        };
        let gone = matches!(
            s.status,
            styr_core::SessionStatus::Done | styr_core::SessionStatus::Error
        );
        let alive = match agent.pid {
            Some(pid) => process_alive(pid),
            // No process to look at: its terminal is back, or it has spoken since.
            None => s.in_terminal_wrapper || s.updated_ms >= back_ms,
        };
        if !gone && alive {
            QuietOutcome::Resumed
        } else {
            QuietOutcome::Died
        }
    }

    fn write_quiet_report(&self, lost: Lost) -> Result<()> {
        let mut agents: Vec<QuietAgent> = lost
            .agents
            .iter()
            .map(|a| QuietAgent {
                session: a.session.clone(),
                agent: a.agent,
                repo: a.repo.clone(),
                title: a.title.clone(),
                outcome: self.quiet_outcome(a, lost.back_ms),
            })
            .collect();
        if lost.only_if_died && agents.iter().all(|a| a.outcome == QuietOutcome::Resumed) {
            return Ok(());
        }
        // An unread card is extended, not replaced: nothing that died gets lost.
        let mut since = lost.since_ms;
        if let Some(old) = self.quiet_report() {
            since = since.min(old.quiet_since_ms);
            for a in old.agents {
                if !agents.iter().any(|n| n.session == a.session) {
                    agents.push(a);
                }
            }
        }
        // What died comes first.
        agents.sort_by_key(|a| a.outcome == QuietOutcome::Resumed);
        let report = QuietReport {
            id: SessionId::generate().0,
            host: Daemon::host_name(),
            quiet_since_ms: since,
            back_ms: lost.back_ms,
            agents,
        };
        self.lock()
            .store
            .set_meta(REPORT, &serde_json::to_string(&report)?)?;
        let _ = self.bus.send(BusMsg::QuietChanged);
        Ok(())
    }

    /// The relay's pushes for the owner's phones.
    fn quiet_pushes(&self, since_ms: i64, working: usize) -> Result<Vec<Value>> {
        let host = Daemon::host_name();
        let n = alert(&host, since_ms, working);
        let devices = self.lock_store_devices()?;
        Ok(devices
            .into_iter()
            .filter(|d| !d.revoked && d.notify && self.sees_quiet_report(&d.id))
            .filter_map(|d| {
                let token = d.push_token.clone()?;
                Some(match d.push_platform {
                    PushPlatform::Apns => crate::push::relay_request(
                        &token,
                        d.push_env.as_deref().unwrap_or("sandbox"),
                        &n,
                    ),
                    PushPlatform::Fcm => json!({
                        "platform": "fcm",
                        "token": token,
                        "data": crate::fcm::data(&n, &host, true),
                        "collapse_key": n.collapse_id,
                    }),
                })
            })
            .take(MAX_DEVICES)
            .collect())
    }

    /// One look at the clock and the agents; `now` is wall-clock milliseconds, which
    /// (unlike a timer) also counts the time asleep. `data_dir` holds `relay.json`.
    pub async fn quiet_tick(&self, m: &mut Monitor, data_dir: &Path, now: i64) -> Result<()> {
        let working = self.working_agents()?;
        if !m.loaded {
            let text = self.lock().store.meta(STATE)?;
            let old: State = text
                .and_then(|t| serde_json::from_str(&t).ok())
                .unwrap_or_default();
            // Back after a restart or a power cut.
            let quick = now - old.seen_ms <= QUIET_AFTER_MS;
            m.lose(old.seen_ms, now, old.agents, quick);
            m.loaded = true;
        } else if now - m.state.seen_ms > QUIET_AFTER_MS {
            // Asleep or frozen since the last look.
            m.lose(m.state.seen_ms, now, m.state.agents.clone(), false);
            if let Some(armed) = &mut m.armed {
                armed.ack_ms = now;
            }
            m.beat_ms = 0;
        }
        let changed = m.state.agents != working;
        m.state = State {
            seen_ms: now,
            agents: working,
        };
        if changed || !m.state.agents.is_empty() {
            let text = serde_json::to_string(&m.state)?;
            self.lock().store.set_meta(STATE, &text)?;
        }
        if now - m.beat_ms >= BEAT_MS || changed {
            m.beat_ms = now;
            self.quiet_beat(m, data_dir, now).await?;
        }
        if m.lost
            .as_ref()
            .is_some_and(|l| now - l.back_ms >= SETTLE_MS)
            && let Some(lost) = m.lost.take()
        {
            self.write_quiet_report(lost)?;
        }
        Ok(())
    }

    /// Push the relay's timer back, or take it away when nothing is working.
    async fn quiet_beat(&self, m: &mut Monitor, data_dir: &Path, now: i64) -> Result<()> {
        let working = m.state.agents.len();
        if working == 0 && m.armed.is_none() {
            return Ok(());
        }
        let pushes = if working == 0 {
            vec![]
        } else {
            self.quiet_pushes(now, working)?
        };
        if pushes.is_empty() && m.armed.is_none() {
            return Ok(());
        }
        let body = if pushes.is_empty() {
            json!({"disarm": true})
        } else {
            json!({"after_secs": QUIET_AFTER_MS / 1000, "pushes": pushes})
        };
        if !watch_relay(data_dir, &body).await {
            return Ok(());
        }
        // The relay was out of reach long enough to have fired: this Mac was quiet
        // to the outside, whatever it was doing.
        if let Some(armed) = m.armed.take()
            && now - armed.ack_ms > QUIET_AFTER_MS
        {
            m.lose(armed.ack_ms, now, armed.agents, false);
        }
        if !pushes.is_empty() {
            m.armed = Some(Armed {
                ack_ms: now,
                agents: m.state.agents.clone(),
            });
        }
        Ok(())
    }
}

/// `true` when the relay took it. A relay without this route (not redeployed yet)
/// just says no.
async fn watch_relay(data_dir: &Path, body: &Value) -> bool {
    let Ok(text) = std::fs::read(data_dir.join(crate::push::RELAY_FILE)) else {
        return false;
    };
    let Ok(relay) = serde_json::from_slice::<crate::push::RelayConfig>(&text) else {
        return false;
    };
    let sent = async {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()?
            .post(format!("{}/v1/watch", relay.url.trim_end_matches('/')))
            .bearer_auth(format!("{}.{}", relay.install_id, relay.secret))
            .json(body)
            .send()
            .await?
            .error_for_status()
    };
    match sent.await {
        Ok(_) => true,
        Err(error) => {
            tracing::debug!(%error, "could not reach the relay's watch");
            false
        }
    }
}

pub async fn run(
    daemon: Arc<Daemon>,
    data_dir: std::path::PathBuf,
    mut stop: tokio::sync::watch::Receiver<bool>,
) {
    let mut monitor = Monitor::default();
    loop {
        tokio::select! {
            _ = stop.wait_for(|v| *v) => break,
            result = daemon.quiet_tick(&mut monitor, &data_dir, now_ms()) => {
                if let Err(error) = result {
                    tracing::warn!(%error, "checking for a quiet spell");
                }
            }
        }
        tokio::select! {
            _ = stop.wait_for(|v| *v) => break,
            _ = tokio::time::sleep(TICK) => {}
        }
    }
    // Stopping on purpose is not going quiet.
    if monitor.armed.is_some() {
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            watch_relay(&data_dir, &json!({"disarm": true})),
        )
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;
    use axum::{Json, Router, routing::post};

    const MIN: i64 = 60_000;

    fn daemon(db: &Path) -> Arc<Daemon> {
        Daemon::open(Store::open(db).unwrap(), vec![]).unwrap()
    }

    fn start_turn(d: &Daemon, native: &str, pid: u32) -> SessionId {
        let native = NativeSessionRef::new(AgentKind::Claude, native);
        let update = SessionUpdate {
            agent_pid: Some(pid),
            cwd: Some("/work/repo".into()),
            ..SessionUpdate::for_native(native.clone())
        };
        d.ingest(
            &update,
            EventSource::Hook,
            vec![EventKind::TurnStarted { turn: None }],
        )
        .unwrap();
        d.set_sharing(&native, true).unwrap()
    }

    /// A pid that belonged to a process which has exited.
    fn dead_pid() -> u32 {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        pid
    }

    async fn relay(dir: &Path) -> tokio::sync::mpsc::UnboundedReceiver<Value> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let router = Router::new().route(
            "/v1/watch",
            post(move |Json(body): Json<Value>| {
                let tx = tx.clone();
                async move {
                    tx.send(body).unwrap();
                    Json(json!({"result": "ok"}))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        std::fs::write(
            dir.join(crate::push::RELAY_FILE),
            serde_json::to_vec(&json!({"url": url, "install_id": "i", "secret": "s"})).unwrap(),
        )
        .unwrap();
        rx
    }

    fn outcomes(r: &QuietReport) -> Vec<(SessionId, QuietOutcome)> {
        r.agents
            .iter()
            .map(|a| (a.session.clone(), a.outcome))
            .collect()
    }

    #[tokio::test]
    async fn arms_while_agents_work_and_reports_after_sleep() {
        let dir = tempfile::tempdir().unwrap();
        let mut beats = relay(dir.path()).await;
        let d = daemon(&dir.path().join("db"));
        {
            let mut g = d.lock();
            g.store
                .insert_device("phone", "Phone", &[0; 32], 1)
                .unwrap();
            g.store
                .set_push_token("phone", &"a".repeat(64), "production", PushPlatform::Apns)
                .unwrap();
        }
        let mut m = Monitor::default();
        let t = 1_000_000_000;
        d.quiet_tick(&mut m, dir.path(), t).await.unwrap();
        assert!(beats.try_recv().is_err(), "nothing working, nothing armed");

        let alive = start_turn(&d, "alive", std::process::id());
        let dead = start_turn(&d, "dead", dead_pid());
        d.quiet_tick(&mut m, dir.path(), t + 15_000).await.unwrap();
        let armed = beats.try_recv().unwrap();
        assert_eq!(armed["after_secs"], 240);
        let body = armed["pushes"][0]["body"].as_str().unwrap();
        assert!(body.ends_with("2 agents were working."), "{body}");
        assert!(!armed.to_string().contains("repo"), "{armed}");

        // Asleep for ten minutes.
        let back = t + 15_000 + 10 * MIN;
        d.quiet_tick(&mut m, dir.path(), back).await.unwrap();
        assert!(d.quiet_report().is_none(), "agents get time to come back");
        d.quiet_tick(&mut m, dir.path(), back + SETTLE_MS)
            .await
            .unwrap();
        let report = d.quiet_report().unwrap();
        assert_eq!(report.quiet_since_ms, t + 15_000);
        assert_eq!(report.back_ms, back);
        assert_eq!(
            outcomes(&report),
            [(dead, QuietOutcome::Died), (alive, QuietOutcome::Resumed)]
        );

        d.dismiss_quiet_report("not this one").unwrap();
        assert!(d.quiet_report().is_some());
        d.dismiss_quiet_report(&report.id).unwrap();
        assert!(d.quiet_report().is_none());
    }

    #[tokio::test]
    async fn a_restart_reports_only_a_long_gap_or_a_death() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("db");
        let t = 1_000_000_000;
        let d = daemon(&db);
        start_turn(&d, "alive", std::process::id());
        d.quiet_tick(&mut Monitor::default(), dir.path(), t)
            .await
            .unwrap();
        drop(d);

        let d = daemon(&db);
        let mut m = Monitor::default();
        d.quiet_tick(&mut m, dir.path(), t + MIN).await.unwrap();
        d.quiet_tick(&mut m, dir.path(), t + MIN + SETTLE_MS)
            .await
            .unwrap();
        assert!(d.quiet_report().is_none(), "a quick restart is silent");
        drop(d);

        let d = daemon(&db);
        let mut m = Monitor::default();
        let back = t + 60 * MIN;
        d.quiet_tick(&mut m, dir.path(), back).await.unwrap();
        d.quiet_tick(&mut m, dir.path(), back + SETTLE_MS)
            .await
            .unwrap();
        assert_eq!(d.quiet_report().unwrap().agents.len(), 1);
    }
}
