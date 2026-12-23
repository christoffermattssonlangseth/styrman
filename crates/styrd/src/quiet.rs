//! "Your Mac went quiet".
//!
//! Paired Macs watch each other. The owner's phone, paired with both, hands one a
//! token for the other (`MacWatchGrant`); while agents are working a Mac then
//! reports every minute, and a watcher that hears nothing for three minutes pushes
//! the owner with its own key, once per outage. A push relay (`styr push relay`),
//! if registered, holds the same kind of timer. When the Mac is back (a jump in the
//! clock, a watcher saying it alerted, or a restart), the agents that were working
//! are sorted into resumed and died for one card on the phone.
//!
//! In the store's `meta`: `quiet.state` (what was working), `quiet.report` (the
//! card), `quiet.id`, `quiet.macs` (Macs watched here) and `quiet.links` (Macs
//! reported to). A normal shutdown (`styr service restart`) stands watchers down.

use super::*;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;
use styr_core::phone::PushPlatform;
use styr_core::quiet::{
    MacBeat, MacBeatReply, MacWatchGrant, QuietAgent, QuietOutcome, QuietReport,
};

const TICK: Duration = Duration::from_secs(15);
const BEAT_MS: i64 = 60_000;
/// Silence this long is "quiet", here and at the relay (three missed beats).
const QUIET_AFTER_MS: i64 = 3 * 60_000;
/// Time for agents to reconnect, or be found dead, before the card is written.
const SETTLE_MS: i64 = 90_000;
const MAX_DEVICES: usize = 8;
/// A Mac that keeps waking and dozing alerts at most this often.
const REPEAT_MS: i64 = 30 * 60_000;
const MAX_MACS: usize = 16;
const ID: &str = "quiet.id";
const MACS: &str = "quiet.macs";
const LINKS: &str = "quiet.links";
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
    /// A card still owed, so a restart neither drops nor repeats it.
    #[serde(default)]
    lost: Option<Lost>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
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

/// A Mac that reports here.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Watched {
    token_sha256: Vec<u8>,
    host: String,
    working: u32,
    /// Its last beat (this Mac's clock).
    since_ms: i64,
    /// A push that reached nobody: wait again before the next try.
    retry_ms: i64,
    alerted_ms: Option<i64>,
    alerted: bool,
    /// Told to the watched Mac with its next beat.
    report_since_ms: Option<i64>,
    /// Counts beats: a push sent for an earlier one no longer counts.
    generation: u64,
}

/// A Mac this one reports to.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Link {
    urls: Vec<String>,
    token: String,
}

/// The watching side's view of its own clock.
#[derive(Default)]
pub struct Watcher {
    seen_ms: Option<i64>,
    /// Set at start and after sleeping: silence before it proves nothing.
    grace_from_ms: i64,
}

#[derive(Default)]
pub struct Monitor {
    state: State,
    loaded: bool,
    lost: Option<Lost>,
    /// The store holds a `lost` that may need clearing.
    stored_lost: bool,
    armed: Option<Armed>,
    /// What each watching Mac was last told is working.
    told: BTreeMap<String, Vec<Working>>,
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

fn alert(id: &str, host: &str, since_ms: i64, working: usize) -> crate::push::Notification {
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
        category: Some("MAC_QUIET"),
        collapse_id: Some(format!("mac-quiet-{id}")),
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
        {
            // Compare and clear together: a newer card may be on its way.
            let mut g = self.lock();
            let shown: Option<QuietReport> = g
                .store
                .meta(REPORT)?
                .and_then(|t| serde_json::from_str(&t).ok());
            if shown.is_none_or(|r| r.id != id) {
                return Ok(());
            }
            g.store.set_meta(REPORT, "")?;
        }
        let _ = self.bus.send(BusMsg::QuietChanged);
        Ok(())
    }

    /// This Mac's name among the Macs that watch each other.
    fn quiet_id(&self) -> Result<String> {
        let mut g = self.lock();
        if let Some(id) = g.store.meta(ID)?.filter(|id| !id.is_empty()) {
            return Ok(id);
        }
        let id = SessionId::generate().0;
        g.store.set_meta(ID, &id)?;
        Ok(id)
    }

    fn quiet_map<T: serde::de::DeserializeOwned>(&self, key: &str) -> Result<BTreeMap<String, T>> {
        let text = self.lock().store.meta(key)?;
        Ok(text
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default())
    }

    /// Read, change and write one of the maps without anyone in between.
    fn change_quiet_map<T, R>(
        &self,
        key: &str,
        change: impl FnOnce(&mut BTreeMap<String, T>) -> R,
    ) -> Result<R>
    where
        T: Serialize + serde::de::DeserializeOwned,
    {
        let mut g = self.lock();
        let mut map = g
            .store
            .meta(key)?
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        let out = change(&mut map);
        g.store.set_meta(key, &serde_json::to_string(&map)?)?;
        Ok(out)
    }

    pub fn mac_watch_message(&self) -> Result<styr_core::phone::ServerMsg> {
        Ok(styr_core::phone::ServerMsg::MacWatch {
            id: self.quiet_id()?,
            can_push: self.pusher().is_some(),
            watches: self.quiet_map::<Watched>(MACS)?.into_keys().collect(),
            watchers: self.quiet_map::<Link>(LINKS)?.into_keys().collect(),
        })
    }

    pub fn create_mac_watch(&self, watched: &str, host: &str) -> Result<MacWatchGrant> {
        let watcher = self.quiet_id()?;
        anyhow::ensure!(
            !watched.is_empty()
                && watched.len() <= 40
                && watched.bytes().all(|b| b.is_ascii_alphanumeric())
                && watched != watcher,
            "not another Mac"
        );
        let token = hex::encode(rand::random::<[u8; 32]>());
        let added = self.change_quiet_map::<Watched, _>(MACS, |macs| {
            if macs.len() >= MAX_MACS && !macs.contains_key(watched) {
                return false;
            }
            macs.insert(
                watched.into(),
                Watched {
                    token_sha256: crate::auth::hash_secret(&token),
                    host: host.chars().take(64).collect(),
                    ..Default::default()
                },
            );
            true
        })?;
        anyhow::ensure!(added, "already watching {MAX_MACS} Macs");
        let urls = self
            .api_urls()
            .iter()
            .filter_map(|u| {
                let base = u.strip_suffix("/v1/ws")?;
                // The local-network fallback's certificate is only pinned by phones.
                base.strip_prefix("ws://").map(|b| format!("http://{b}"))
            })
            .collect();
        Ok(MacWatchGrant {
            watcher,
            watched: watched.into(),
            token,
            urls,
        })
    }

    pub fn add_mac_watcher(&self, grant: MacWatchGrant) -> Result<()> {
        anyhow::ensure!(
            grant.watched == self.quiet_id()? && grant.watcher != grant.watched,
            "that grant is for another Mac"
        );
        anyhow::ensure!(
            grant.urls.len() <= 8
                && grant
                    .urls
                    .iter()
                    .all(|u| u.starts_with("http://") || u.starts_with("https://")),
            "unusable watcher address"
        );
        let added = self.change_quiet_map::<Link, _>(LINKS, |links| {
            if links.len() >= MAX_MACS && !links.contains_key(&grant.watcher) {
                return false;
            }
            links.insert(
                grant.watcher,
                Link {
                    urls: grant.urls,
                    token: grant.token,
                },
            );
            true
        })?;
        anyhow::ensure!(added, "already reporting to {MAX_MACS} Macs");
        Ok(())
    }

    pub fn forget_mac_watch(&self, id: &str) -> Result<()> {
        self.change_quiet_map::<Watched, _>(MACS, |m| m.remove(id))?;
        if let Some(link) = self.change_quiet_map::<Link, _>(LINKS, |m| m.remove(id))? {
            // Or it would miss this Mac's beats and alert.
            let me = self.quiet_id()?;
            let body = MacBeat {
                host: Daemon::host_name(),
                working: 0,
            };
            tokio::spawn(async move { send_beat(&me, &link, &body).await });
        }
        Ok(())
    }

    /// A watched Mac reported. `None`: not a Mac watched here, or the wrong token.
    pub fn receive_mac_beat(
        &self,
        id: &str,
        token: &str,
        beat: &MacBeat,
        now: i64,
    ) -> Result<Option<MacBeatReply>> {
        self.change_quiet_map::<Watched, _>(MACS, |macs| {
            let mac = macs.get_mut(id)?;
            if !crate::auth::secret_matches(token, &mac.token_sha256) {
                return None;
            }
            mac.host = beat.host.chars().take(64).collect();
            mac.working = beat.working;
            mac.since_ms = now;
            mac.retry_ms = 0;
            mac.alerted = false;
            mac.generation += 1;
            Some(MacBeatReply {
                alerted_since_ms: mac.report_since_ms.take(),
            })
        })
    }

    /// The watching side: push the owner about a Mac that stopped reporting.
    pub async fn watch_tick(self: &Arc<Self>, w: &mut Watcher, now: i64) -> Result<()> {
        if w.seen_ms.is_none_or(|seen| now - seen > QUIET_AFTER_MS) {
            w.grace_from_ms = now;
        }
        w.seen_ms = Some(now);
        for id in self.quiet_map::<Watched>(MACS)?.into_keys() {
            // Read just before sending: it may have reported while another push went out.
            let Some(mac) = self.quiet_map::<Watched>(MACS)?.remove(&id) else {
                continue;
            };
            let heard = mac.since_ms.max(mac.retry_ms).max(w.grace_from_ms);
            if mac.working == 0
                || mac.alerted
                || now - heard < QUIET_AFTER_MS
                || mac.alerted_ms.is_some_and(|at| now - at < REPEAT_MS)
            {
                continue;
            }
            let n = alert(&id, &mac.host, mac.since_ms, mac.working as usize);
            let sent = self
                .push_to_devices_filtered(&n, None, true, |_| true)
                .await
                .iter()
                .any(|(_, r)| *r == crate::push::SendResult::Sent);
            self.change_quiet_map::<Watched, _>(MACS, |macs| {
                let Some(m) = macs
                    .get_mut(&id)
                    .filter(|m| m.token_sha256 == mac.token_sha256)
                else {
                    return;
                };
                // A beat that arrived while sending wins: nothing left to retry.
                let current = m.generation == mac.generation;
                if sent {
                    m.alerted = current;
                    m.alerted_ms = Some(now);
                    // The owner was told, so the Mac still owes a card.
                    m.report_since_ms = Some(mac.since_ms);
                } else if current {
                    m.retry_ms = now;
                }
            })?;
        }
        Ok(())
    }

    /// Report to the Macs that watch this one; `standing_down` says nothing works.
    async fn mac_beats(&self, m: &mut Monitor, now: i64, standing_down: bool) -> Result<()> {
        let working = if standing_down {
            vec![]
        } else {
            m.state.agents.clone()
        };
        let body = MacBeat {
            host: Daemon::host_name(),
            working: working.len() as u32,
        };
        let id = self.quiet_id()?;
        for (watcher, link) in self.quiet_map::<Link>(LINKS)? {
            // Nothing to report, and nothing to take back.
            if working.is_empty() && !m.told.contains_key(&watcher) {
                continue;
            }
            match send_beat(&id, &link, &body).await {
                Beat::Heard(reply) => {
                    let told = if working.is_empty() {
                        m.told.remove(&watcher)
                    } else {
                        m.told.insert(watcher, working.clone())
                    };
                    if let Some(since) = reply.alerted_since_ms {
                        let agents = told.unwrap_or_else(|| working.clone());
                        m.lose(since, now, agents, false);
                    }
                }
                // The watcher forgot this Mac: the phone links them again if it should.
                Beat::Refused => {
                    m.told.remove(&watcher);
                    self.change_quiet_map::<Link, _>(LINKS, |l| l.remove(&watcher))?;
                }
                Beat::Unreachable => {}
            }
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
        let mut g = self.lock();
        let old: Option<QuietReport> = g
            .store
            .meta(REPORT)?
            .and_then(|t| serde_json::from_str(&t).ok());
        if let Some(old) = old {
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
        g.store.set_meta(REPORT, &serde_json::to_string(&report)?)?;
        drop(g);
        let _ = self.bus.send(BusMsg::QuietChanged);
        Ok(())
    }

    /// The relay's pushes for the owner's phones.
    fn quiet_pushes(&self, since_ms: i64, working: usize) -> Result<Vec<Value>> {
        let host = Daemon::host_name();
        let n = alert(&self.quiet_id()?, &host, since_ms, working);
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
        let first = !m.loaded;
        if first {
            let text = self.lock().store.meta(STATE)?;
            let old: State = text
                .and_then(|t| serde_json::from_str(&t).ok())
                .unwrap_or_default();
            if let Some(mut lost) = old.lost {
                lost.back_ms = now;
                m.lost = Some(lost);
                m.stored_lost = true;
            }
            // The relay may still hold a timer for what was working.
            if !old.agents.is_empty() {
                m.armed = Some(Armed {
                    ack_ms: now,
                    agents: vec![],
                });
            }
            // Back after a restart or a power cut.
            let quick = now - old.seen_ms <= QUIET_AFTER_MS;
            m.lose(old.seen_ms, now, old.agents, quick);
            m.loaded = true;
            // A watcher may still hold what was working before the restart.
            for watcher in self.quiet_map::<Link>(LINKS)?.into_keys() {
                m.told.insert(watcher, vec![]);
            }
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
            lost: None,
        };
        if now - m.beat_ms >= BEAT_MS || changed {
            m.beat_ms = now;
            self.mac_beats(m, now, false).await?;
            self.quiet_beat(m, data_dir, now).await?;
        }
        if m.lost
            .as_ref()
            .is_some_and(|l| now - l.back_ms >= SETTLE_MS)
            && let Some(lost) = m.lost.take()
        {
            self.write_quiet_report(lost)?;
        }
        // The first look replaces the old snapshot even when nothing works now.
        if first || changed || !m.state.agents.is_empty() || m.lost.is_some() || m.stored_lost {
            m.state.lost = m.lost.clone();
            let text = serde_json::to_string(&m.state)?;
            self.lock().store.set_meta(STATE, &text)?;
            m.stored_lost = m.lost.is_some();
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
enum Beat {
    Heard(MacBeatReply),
    Refused,
    Unreachable,
}

async fn send_beat(id: &str, link: &Link, body: &MacBeat) -> Beat {
    let Ok(client) = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .no_proxy()
        .build()
    else {
        return Beat::Unreachable;
    };
    for url in &link.urls {
        let sent = client
            .post(format!("{url}/v1/mac-watch"))
            .bearer_auth(format!("{id}.{}", link.token))
            .json(body)
            .send()
            .await;
        match sent {
            Ok(r) if r.status().is_success() => {
                return Beat::Heard(r.json().await.unwrap_or_default());
            }
            Ok(r) if r.status() == reqwest::StatusCode::UNAUTHORIZED => return Beat::Refused,
            Ok(r) => tracing::debug!(status = %r.status(), "the watching Mac refused a beat"),
            Err(error) => tracing::debug!(%error, "could not reach the watching Mac"),
        }
    }
    Beat::Unreachable
}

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
    let mut watcher = Watcher::default();
    loop {
        tokio::select! {
            _ = stop.wait_for(|v| *v) => break,
            result = daemon.quiet_tick(&mut monitor, &data_dir, now_ms()) => {
                if let Err(error) = result {
                    tracing::warn!(%error, "checking for a quiet spell");
                }
            }
        }
        // Its own step, so reporting outward never delays listening for others.
        tokio::select! {
            _ = stop.wait_for(|v| *v) => break,
            result = daemon.watch_tick(&mut watcher, now_ms()) => {
                if let Err(error) = result {
                    tracing::warn!(%error, "watching the other Macs");
                }
            }
        }
        tokio::select! {
            _ = stop.wait_for(|v| *v) => break,
            _ = tokio::time::sleep(TICK) => {}
        }
    }
    // Stopping on purpose is not going quiet.
    let _ = tokio::time::timeout(
        Duration::from_secs(3),
        daemon.mac_beats(&mut monitor, now_ms(), true),
    )
    .await;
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
        assert_eq!(armed["after_secs"], 180);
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
        // It works on, and then the Mac is gone for an hour.
        start_turn(&d, "alive", std::process::id());
        d.quiet_tick(&mut m, dir.path(), t + MIN + SETTLE_MS + 15_000)
            .await
            .unwrap();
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

    #[tokio::test]
    async fn an_idle_restart_does_not_report_again() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("db");
        let t = 1_000_000_000;
        let d = daemon(&db);
        start_turn(&d, "one", std::process::id());
        d.quiet_tick(&mut Monitor::default(), dir.path(), t)
            .await
            .unwrap();
        d.set_sharing(&NativeSessionRef::new(AgentKind::Claude, "one"), false)
            .unwrap();
        drop(d);

        // Back after an hour with nothing working, and restarted before the card.
        let back = t + 60 * MIN;
        let d = daemon(&db);
        d.quiet_tick(&mut Monitor::default(), dir.path(), back)
            .await
            .unwrap();
        drop(d);
        let d = daemon(&db);
        let mut m = Monitor::default();
        d.quiet_tick(&mut m, dir.path(), back + MIN).await.unwrap();
        d.quiet_tick(&mut m, dir.path(), back + MIN + SETTLE_MS)
            .await
            .unwrap();
        let report = d.quiet_report().expect("the card survives a restart");
        d.dismiss_quiet_report(&report.id).unwrap();
        drop(d);

        let d = daemon(&db);
        let mut m = Monitor::default();
        d.quiet_tick(&mut m, dir.path(), back + 90 * MIN)
            .await
            .unwrap();
        d.quiet_tick(&mut m, dir.path(), back + 90 * MIN + SETTLE_MS)
            .await
            .unwrap();
        assert!(d.quiet_report().is_none(), "one outage, one report");
    }

    #[tokio::test]
    async fn a_mac_that_reports_during_a_push_is_not_alerted() {
        let dir = tempfile::tempdir().unwrap();
        let b = daemon(&dir.path().join("db"));
        add_phone(&b);
        let macs: Vec<_> = ["first", "second"]
            .iter()
            .map(|id| (id.to_string(), b.create_mac_watch(id, id).unwrap().token))
            .collect();
        let beat = |working| MacBeat {
            host: "x".into(),
            working,
        };
        for (id, token) in &macs {
            b.receive_mac_beat(id, token, &beat(1), 0).unwrap();
        }
        // While the first push is out, both Macs report back idle.
        let (tx, mut pushes) = tokio::sync::mpsc::unbounded_channel();
        let (daemon, back) = (b.clone(), macs.clone());
        let provider = Router::new().route(
            "/v1/push",
            post(move || {
                for (id, token) in &back {
                    let idle = MacBeat {
                        host: "x".into(),
                        working: 0,
                    };
                    daemon.receive_mac_beat(id, token, &idle, 4 * MIN).unwrap();
                }
                tx.send(()).unwrap();
                async { Json(json!({"result": "sent"})) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, provider).await.unwrap() });
        std::fs::write(
            dir.path().join(crate::push::RELAY_FILE),
            serde_json::to_vec(&json!({"url": url, "install_id": "i", "secret": "s"})).unwrap(),
        )
        .unwrap();
        b.reload_push(Some(dir.path())).unwrap();

        let mut w = Watcher {
            seen_ms: Some(3 * MIN),
            grace_from_ms: 0,
        };
        b.watch_tick(&mut w, 4 * MIN).await.unwrap();
        assert!(pushes.try_recv().is_ok());
        assert!(pushes.try_recv().is_err(), "the second was already back");
        let watched = b.quiet_map::<Watched>(MACS).unwrap();
        assert!(watched.values().all(|m| !m.alerted && m.retry_ms == 0));
    }

    fn add_phone(d: &Daemon) {
        let mut g = d.lock();
        g.store
            .insert_device("phone", "Phone", &[0; 32], 1)
            .unwrap();
        g.store
            .set_push_token("phone", &"a".repeat(64), "production", PushPlatform::Apns)
            .unwrap();
    }

    fn id_of(d: &Daemon) -> String {
        d.quiet_id().unwrap()
    }

    #[tokio::test]
    async fn two_macs_watch_each_other() {
        let (a_dir, b_dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = daemon(&a_dir.path().join("db"));
        let b = daemon(&b_dir.path().join("db"));

        // The watcher's pushes go to a fake provider.
        let (tx, mut pushes) = tokio::sync::mpsc::unbounded_channel();
        let provider = Router::new().route(
            "/v1/push",
            post(move |Json(body): Json<Value>| {
                let tx = tx.clone();
                async move {
                    tx.send(body).unwrap();
                    Json(json!({"result": "sent"}))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, provider).await.unwrap() });
        std::fs::write(
            b_dir.path().join(crate::push::RELAY_FILE),
            serde_json::to_vec(&json!({"url": url, "install_id": "i", "secret": "s"})).unwrap(),
        )
        .unwrap();
        b.reload_push(Some(b_dir.path())).unwrap();
        add_phone(&b);

        // And the watcher's real API.
        let (_stop, stopped) = tokio::sync::watch::channel(false);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        b.set_api_urls(vec![format!("ws://{address}/v1/ws")]);
        let router = crate::api::router_with(b.clone(), stopped, false);
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let grant = b.create_mac_watch(&id_of(&a), "Main Mac").unwrap();
        assert!(b.create_mac_watch(&id_of(&b), "itself").is_err());
        assert!(b.add_mac_watcher(grant.clone()).is_err(), "not for B");
        a.add_mac_watcher(grant).unwrap();
        let beat = MacBeat {
            host: "x".into(),
            working: 1,
        };
        assert!(
            b.receive_mac_beat(&id_of(&a), "wrong", &beat, 0)
                .unwrap()
                .is_none()
        );

        let alive = start_turn(&a, "alive", std::process::id());
        let dead = start_turn(&a, "dead", dead_pid());
        let mut w = Watcher::default();
        let mut m = Monitor::default();
        let t = now_ms();
        b.watch_tick(&mut w, t).await.unwrap();
        a.quiet_tick(&mut m, a_dir.path(), t).await.unwrap();

        b.watch_tick(&mut w, t + 170_000).await.unwrap();
        assert!(pushes.try_recv().is_err(), "not three minutes yet");
        b.watch_tick(&mut w, t + 200_000).await.unwrap();
        let push = pushes.try_recv().unwrap();
        assert!(push["title"].as_str().unwrap().ends_with("went quiet"));
        let body = push["body"].as_str().unwrap();
        assert!(body.ends_with("2 agents were working."), "{body}");
        b.watch_tick(&mut w, t + 300_000).await.unwrap();
        assert!(pushes.try_recv().is_err(), "once per outage");

        // The next beat gets through: the watched Mac learns it was missed.
        a.quiet_tick(&mut m, a_dir.path(), t + MIN).await.unwrap();
        a.quiet_tick(&mut m, a_dir.path(), t + MIN + SETTLE_MS)
            .await
            .unwrap();
        assert_eq!(
            outcomes(&a.quiet_report().unwrap()),
            [(dead, QuietOutcome::Died), (alive, QuietOutcome::Resumed)]
        );

        // A watcher that slept itself starts counting again.
        let later = t + 120 * MIN;
        b.watch_tick(&mut w, later).await.unwrap();
        assert!(pushes.try_recv().is_err());

        // Stopping on purpose stands the watcher down.
        a.mac_beats(&mut m, later, true).await.unwrap();
        b.watch_tick(&mut w, later + 170_000).await.unwrap();
        b.watch_tick(&mut w, later + 200_000).await.unwrap();
        assert!(pushes.try_recv().is_err());

        // Forgotten by the watcher: the watched Mac stops reporting.
        b.forget_mac_watch(&id_of(&a)).unwrap();
        a.quiet_tick(&mut m, a_dir.path(), later + 210_000)
            .await
            .unwrap();
        a.mac_beats(&mut m, later + 280_000, false).await.unwrap();
        assert!(a.quiet_map::<Link>(LINKS).unwrap().is_empty());
    }
}
