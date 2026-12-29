//! Phone notifications through APNs and FCM, directly or through the push relay.

use crate::checkpoints::TurnDiffStat;
use crate::daemon::roundup::Delivery;
use crate::daemon::{BusMsg, Daemon};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use styr_core::checks::ChecksState;
use styr_core::event::{Event, EventKind, TurnEndReason, now_ms};
use styr_core::ids::{RequestId, SessionId};
use styr_core::phone::PushPlatform;
use tokio::sync::{broadcast, watch};

pub const CONFIG_FILE: &str = "apns.json";
pub const KEY_FILE: &str = "apns-key.p8";
/// Credentials for a push relay (`styr push relay <url>`), used when there's no own key.
pub const RELAY_FILE: &str = "relay.json";
/// What the relay accepts (it refuses longer text: only short alerts pass through it).
pub(crate) const RELAY_MAX_TITLE: usize = 120;
pub(crate) const RELAY_MAX_BODY: usize = 240;
const FINISH_QUOTE_LIMIT: usize = 80;

/// A push relay registration: the relay holds the app publisher's APNs key, so people
/// without an Apple developer key still get notifications. It only ever receives the
/// device token and the short alert text (details are always off through a relay).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RelayConfig {
    pub url: String,
    pub install_id: String,
    pub secret: String,
}
/// Wait this long before pushing a permission request; skip it if answered by then.
pub const PERMISSION_PUSH_DELAY: Duration = Duration::from_secs(8);
/// How long a connected app gets to say it displayed a request before the push
/// it was spared goes out after all.
pub const REQUEST_SHOWN_WAIT: Duration = Duration::from_secs(10);
/// One follow-up for a still-open request.
pub const PERMISSION_REMINDER_DELAY: Duration = Duration::from_secs(180);

fn reminder_due(minutes: u32, elapsed: Duration) -> bool {
    elapsed >= Duration::from_secs(u64::from(minutes) * 60)
}
/// Only push "finished" for turns at least this long (quick terminal turns stay quiet).
/// A message another agent sent (`styr ask`), not you.
fn from_agent(origin: &styr_core::event::Origin) -> bool {
    matches!(origin, styr_core::event::Origin::Remote(d)
        if d.as_str().starts_with(crate::peers::AGENT_DEVICE_PREFIX))
}

pub const MIN_TURN_FOR_PUSH: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PushConfig {
    pub key_id: String,
    pub team_id: String,
    /// The app's bundle id.
    pub topic: String,
    /// Include command titles and reply excerpts in notifications (off by default).
    #[serde(default)]
    pub details: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Notification {
    pub title: String,
    pub body: String,
    pub session: Option<SessionId>,
    pub category: Option<&'static str>,
    pub collapse_id: Option<String>,
    /// A permission/question request ID or a finished turn reference (turn-<sequence>).
    pub request: Option<String>,
}

impl Notification {
    pub(crate) fn permission_request(&self) -> Option<&str> {
        self.request
            .as_deref()
            .filter(|_| matches!(self.category, Some("PERMISSION" | "PERMISSION_REMINDER")))
    }

    pub(crate) fn decision_request(&self) -> Option<&str> {
        self.permission_request().or_else(|| {
            self.request
                .as_deref()
                .filter(|_| self.category == Some("QUESTION"))
        })
    }

    pub(crate) fn request_is_open(&self, daemon: &Daemon) -> bool {
        if self.category == Some("QUESTION")
            && let Some(session) = &self.session
        {
            // The question may no longer be in the pending index when its
            // queued alert is sent. Keep the old routing while it is shared.
            return daemon
                .summary(session)
                .ok()
                .flatten()
                .is_some_and(|summary| summary.shared);
        }
        if matches!(
            self.category,
            Some("PERMISSION" | "PERMISSION_REMINDER")
        ) && let (Some(session), Some(request)) = (&self.session, self.request.as_deref())
        {
            return daemon.notification_request_open(session, &request.into());
        }
        true
    }

    pub fn payload(&self) -> serde_json::Value {
        let mut aps = serde_json::json!({
            "alert": {"title": self.title, "body": self.body},
            "sound": "default",
        });
        if let Some(s) = &self.session {
            aps["thread-id"] = s.as_str().into();
        }
        if let Some(c) = self.category {
            aps["category"] = c.into();
        }
        if self.session.is_some() || self.category == Some("USAGE_DECISION") {
            aps["mutable-content"] = 1.into();
        }
        let mut p = serde_json::json!({ "aps": aps });
        if let Some(s) = &self.session {
            p["session"] = s.as_str().into();
        }
        if let Some(r) = &self.request {
            p["request"] = r.as_str().into();
        }
        p
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendResult {
    Sent,
    /// The token is dead (app deleted, or a sandbox/production mismatch): forget it.
    BadToken(String),
    Failed(String),
}

pub struct Pusher {
    pub(crate) failures: Arc<crate::daemon::health::Failures>,
    #[cfg(feature = "testkit")]
    test_relay: std::sync::OnceLock<(tokio::sync::mpsc::UnboundedSender<serde_json::Value>, SendResult)>,
    pub cfg: PushConfig,
    apns_key: Option<jsonwebtoken::EncodingKey>,
    fcm: Option<crate::fcm::Fcm>,
    relay: Option<RelayConfig>,
    client: reqwest::Client,
    jwt: Mutex<Option<(String, Instant)>>,
}

impl Pusher {
    /// `Ok(None)` when push isn't set up.
    pub fn load(dir: &Path) -> Result<Option<Self>> {
        let cfg_path = dir.join(CONFIG_FILE);
        let (mut cfg, apns_key) = if cfg_path.exists() {
            let cfg =
                serde_json::from_slice(&std::fs::read(&cfg_path)?).context("reading apns.json")?;
            let pem = std::fs::read(dir.join(KEY_FILE)).context("reading the APNs key")?;
            let key = jsonwebtoken::EncodingKey::from_ec_pem(&pem)
                .context("the APNs key is not a valid .p8 (EC) key")?;
            (cfg, Some(key))
        } else {
            (
                PushConfig {
                    key_id: String::new(),
                    team_id: String::new(),
                    topic: String::new(),
                    details: false,
                },
                None,
            )
        };
        let fcm = crate::fcm::Fcm::load(dir)?;
        let fcm_details_path = dir.join(styr_core::paths::FCM_DETAILS_FILE);
        if apns_key.is_none() && fcm.is_some() && fcm_details_path.exists() {
            cfg.details = serde_json::from_slice::<serde_json::Value>(&std::fs::read(
                fcm_details_path,
            )?)?["details"]
                .as_bool()
                .unwrap_or(false);
        }
        let relay_path = dir.join(RELAY_FILE);
        let relay = if relay_path.exists() && (apns_key.is_none() || fcm.is_none()) {
            Some(
                serde_json::from_slice(&std::fs::read(&relay_path)?)
                    .context("reading relay.json")?,
            )
        } else {
            None
        };
        if apns_key.is_none() && fcm.is_none() && relay.is_none() {
            return Ok(None);
        }
        Ok(Some(Self {
            failures: Default::default(),
            #[cfg(feature = "testkit")]
            test_relay: Default::default(),
            cfg,
            apns_key,
            fcm,
            relay,
            client: reqwest::Client::builder()
                .timeout(Duration::from_secs(15))
                .build()?,
            jwt: Mutex::new(None),
        }))
    }

    pub fn relay_url(&self) -> Option<&str> {
        self.relay.as_ref().map(|r| r.url.as_str())
    }

    pub fn supports_apns(&self) -> bool {
        self.apns_key.is_some() || self.relay.is_some()
    }

    pub(crate) fn supports_platform(&self, platform: PushPlatform) -> bool {
        match platform {
            PushPlatform::Apns => self.supports_apns(),
            PushPlatform::Fcm => self.fcm.is_some() || self.relay.is_some(),
        }
    }

    pub(crate) fn apns_details(&self) -> bool {
        self.send_details(PushPlatform::Apns)
    }

    fn send_details(&self, platform: PushPlatform) -> bool {
        self.cfg.details
            && match platform {
                PushPlatform::Apns => self.apns_key.is_some(),
                PushPlatform::Fcm => self.fcm.is_some(),
            }
    }

    fn token(&self, key: &jsonwebtoken::EncodingKey) -> Result<String> {
        let mut g = self.jwt.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((t, at)) = g.as_ref()
            && at.elapsed() < Duration::from_secs(40 * 60)
        {
            return Ok(t.clone());
        }
        let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::ES256);
        header.kid = Some(self.cfg.key_id.clone());
        let claims = serde_json::json!({"iss": self.cfg.team_id, "iat": now_ms() / 1000});
        let t = jsonwebtoken::encode(&header, &claims, key)?;
        *g = Some((t.clone(), Instant::now()));
        Ok(t)
    }

    pub async fn send(&self, device_token: &str, env: &str, n: &Notification) -> SendResult {
        let Some(key) = &self.apns_key else {
            return match &self.relay {
                Some(r) => self.send_via_relay(r, device_token, env, n).await,
                None => SendResult::Failed("APNs is not configured".into()),
            };
        };
        self.apns(
            key,
            device_token,
            env,
            "alert",
            &self.cfg.topic,
            10,
            n.collapse_id.as_deref(),
            &n.payload(),
        )
        .await
    }

    /// A Live Activity push (`payload` from `live::payload`).
    pub async fn send_live(
        &self,
        token: &str,
        env: &str,
        payload: &serde_json::Value,
        priority: u8,
    ) -> SendResult {
        let result = if let Some(key) = &self.apns_key {
            let topic = format!("{}.push-type.liveactivity", self.cfg.topic);
            self.apns(
                key,
                token,
                env,
                "liveactivity",
                &topic,
                priority,
                None,
                payload,
            )
            .await
        } else if let Some(r) = &self.relay {
            self.relay_post(
                r,
                "live",
                &relay_live_request(token, env, payload, priority),
            )
            .await
        } else {
            return SendResult::Failed("APNs is not configured".into());
        };
        self.failures.record(&result);
        result
    }

    pub(crate) async fn send_to_device(
        &self,
        device: &crate::store::DeviceRecord,
        token: &str,
        notification: &Notification,
        detailed: Option<&Notification>,
    ) -> SendResult {
        let n = if self.send_details(device.push_platform) {
            detailed.unwrap_or(notification)
        } else {
            notification
        };
        let result = match device.push_platform {
            PushPlatform::Apns => {
                let env = device.push_env.as_deref().unwrap_or("sandbox");
                self.send(token, env, n).await
            }
            PushPlatform::Fcm => self.send_fcm(token, n, &Daemon::host_name()).await,
        };
        // A missing provider is a configuration choice. A failed health
        // notification must not keep its own failure window open forever.
        if self.supports_platform(device.push_platform) && n.category != Some("DAEMON_HEALTH") {
            self.failures.record(&result);
        }
        result
    }

    async fn send_fcm(&self, token: &str, n: &Notification, machine: &str) -> SendResult {
        if let Some(fcm) = &self.fcm {
            return fcm
                .send(&self.client, token, n, machine)
                .await
                .unwrap_or_else(|e| SendResult::Failed(format!("FCM: {e}")));
        }
        let Some(relay) = &self.relay else {
            return SendResult::Failed("FCM is not configured".into());
        };
        let body = serde_json::json!({
            "platform": "fcm",
            "token": token,
            "data": crate::fcm::data(n, machine, true),
            "collapse_key": n.collapse_id,
        });
        self.relay_post(relay, "fcm", &body).await
    }

    #[allow(clippy::too_many_arguments)]
    async fn apns(
        &self,
        key: &jsonwebtoken::EncodingKey,
        device_token: &str,
        env: &str,
        push_type: &str,
        topic: &str,
        priority: u8,
        collapse_id: Option<&str>,
        payload: &serde_json::Value,
    ) -> SendResult {
        let host = if env == "production" {
            "api.push.apple.com"
        } else {
            "api.sandbox.push.apple.com"
        };
        let jwt = match self.token(key) {
            Ok(t) => t,
            Err(e) => return SendResult::Failed(format!("signing: {e}")),
        };
        let mut req = self
            .client
            .post(format!("https://{host}/3/device/{device_token}"))
            .bearer_auth(jwt)
            .header("apns-topic", topic)
            .header("apns-push-type", push_type)
            .header("apns-priority", priority.to_string())
            .json(payload);
        if let Some(c) = collapse_id {
            req = req.header("apns-collapse-id", c.chars().take(64).collect::<String>());
        }
        match req.send().await {
            Ok(r) if r.status().is_success() => SendResult::Sent,
            Ok(r) => {
                let status = r.status().as_u16();
                let reason = r
                    .json::<serde_json::Value>()
                    .await
                    .ok()
                    .and_then(|v| v["reason"].as_str().map(str::to_owned))
                    .unwrap_or_default();
                if status == 410
                    || reason == "BadDeviceToken"
                    || reason == "Unregistered"
                    || reason == "DeviceTokenNotForTopic"
                {
                    SendResult::BadToken(reason)
                } else {
                    SendResult::Failed(format!("{status} {reason}"))
                }
            }
            Err(e) => SendResult::Failed(e.to_string()),
        }
    }
}

impl Pusher {
    async fn send_via_relay(
        &self,
        r: &RelayConfig,
        device_token: &str,
        env: &str,
        n: &Notification,
    ) -> SendResult {
        self.relay_post(r, "push", &relay_request(device_token, env, n))
            .await
    }

    /// Capture the same payload the relay would get without a TCP listener.
    #[cfg(feature = "testkit")]
    #[doc(hidden)]
    pub fn use_test_relay(&self, tx: tokio::sync::mpsc::UnboundedSender<serde_json::Value>) {
        self.use_test_relay_result(tx, SendResult::Sent);
    }

    #[cfg(feature = "testkit")]
    #[doc(hidden)]
    pub fn use_test_relay_result(
        &self,
        tx: tokio::sync::mpsc::UnboundedSender<serde_json::Value>,
        result: SendResult,
    ) {
        self.test_relay.set((tx, result)).expect("one relay per test pusher");
    }

    async fn relay_post(
        &self,
        r: &RelayConfig,
        route: &str,
        body: &serde_json::Value,
    ) -> SendResult {
        #[cfg(feature = "testkit")]
        if let Some((tx, result)) = self.test_relay.get() {
            return match tx.send(body.clone()) {
                Ok(()) => result.clone(),
                Err(_) => SendResult::Failed("test relay disconnected".into()),
            };
        }
        let resp = self
            .client
            .post(format!("{}/v1/{route}", r.url.trim_end_matches('/')))
            .bearer_auth(format!("{}.{}", r.install_id, r.secret))
            .json(body)
            .send()
            .await;
        match resp {
            Ok(resp) => {
                let status = resp.status().as_u16();
                let v: serde_json::Value = resp.json().await.unwrap_or_default();
                match v["result"].as_str() {
                    Some("sent") => SendResult::Sent,
                    Some("bad_token") => {
                        SendResult::BadToken(v["reason"].as_str().unwrap_or("").to_owned())
                    }
                    _ => SendResult::Failed(format!(
                        "relay: {status} {}",
                        v["reason"].as_str().or(v["error"].as_str()).unwrap_or("")
                    )),
                }
            }
            Err(e) => SendResult::Failed(format!("relay: {e}")),
        }
    }
}

pub(crate) fn shorten(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_owned()
    } else {
        format!("{}…", s.chars().take(max - 1).collect::<String>())
    }
}

/// What we send the relay: the token and the short alert, nothing else.
pub fn relay_request(device_token: &str, env: &str, n: &Notification) -> serde_json::Value {
    let mut v = serde_json::json!({
        "token": device_token,
        "env": if env == "production" { "production" } else { "sandbox" },
        "title": shorten(&n.title, RELAY_MAX_TITLE),
        "body": shorten(&n.body, RELAY_MAX_BODY),
    });
    if let Some(s) = &n.session {
        v["session"] = s.as_str().into();
    }
    if let Some(c) = n.category {
        v["category"] = c.into();
    }
    if let Some(c) = &n.collapse_id {
        v["collapse_id"] = c.chars().take(64).collect::<String>().into();
    }
    if let Some(r) = &n.request {
        v["request"] = r.chars().take(64).collect::<String>().into();
    }
    v
}

/// What a Live Activity push sends to the relay: the token and the activity's state
/// (counts, and agent · folder · status rows); the relay builds the APNs payload.
fn relay_live_request(
    token: &str,
    env: &str,
    payload: &serde_json::Value,
    priority: u8,
) -> serde_json::Value {
    let aps = &payload["aps"];
    serde_json::json!({
        "token": token,
        "env": if env == "production" { "production" } else { "sandbox" },
        "event": aps["event"],
        "state": aps["content-state"],
        "priority": priority,
    })
}

/// Register this Mac with a push relay and store its credentials (0600).
pub async fn register_relay(dir: &Path, url: &str) -> Result<()> {
    anyhow::ensure!(
        url.starts_with("https://") || url.starts_with("http://127.0.0.1:"),
        "the relay URL must start with https://"
    );
    let url = url.trim_end_matches('/').to_owned();
    let v: serde_json::Value = reqwest::Client::new()
        .post(format!("{url}/v1/register"))
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .context("couldn't reach the relay")?
        .error_for_status()
        .context("the relay refused to register")?
        .json()
        .await?;
    let cfg = RelayConfig {
        url,
        install_id: v["install_id"]
            .as_str()
            .context("no install_id")?
            .to_owned(),
        secret: v["secret"].as_str().context("no secret")?.to_owned(),
    };
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(dir.join(RELAY_FILE))?;
    std::io::Write::write_all(&mut f, &serde_json::to_vec_pretty(&cfg)?)?;
    Ok(())
}

/// What to push for an event of a shared session (pure; unit-tested).
pub fn notification_for(
    kind: &EventKind,
    session: &SessionId,
    agent: &str,
    repo: &str,
    details: bool,
    turn_took: Option<Duration>,
) -> Option<Notification> {
    notification_for_event(kind, session, agent, repo, details, turn_took, false)
}

fn notification_for_event(
    kind: &EventKind,
    session: &SessionId,
    agent: &str,
    repo: &str,
    details: bool,
    turn_took: Option<Duration>,
    notify_every_reply: bool,
) -> Option<Notification> {
    let title = format!("{agent} · {repo}");
    match kind {
        EventKind::SharingChanged { shared: true } => Some(Notification {
            title,
            body: "Now on your phone. Tap to follow along.".into(),
            session: Some(session.clone()),
            category: Some("SHARED"),
            collapse_id: Some(format!("share-{session}")),
            request: None,
        }),
        // A dialog in the terminal Styrman can't read: it opens the session, whose
        // terminal view has the keys to answer it.
        EventKind::PermissionRequested { tool, request, .. } if tool.name == "terminal" => {
            Some(Notification {
                title,
                body: "Is waiting for you in its terminal".into(),
                session: Some(session.clone()),
                category: Some("QUESTION"),
                collapse_id: Some(format!("perm-{session}")),
                request: Some(request.to_string()),
            })
        }
        // "Do you trust this folder?": said plainly (answering no quits the agent).
        EventKind::PermissionRequested { tool, request, .. }
            if tool.name == crate::terminals::TRUST_FOLDER =>
        {
            Some(Notification {
                title,
                body: format!("Is waiting: {agent} asks to trust the folder"),
                session: Some(session.clone()),
                category: Some("PERMISSION"),
                collapse_id: Some(format!("perm-{session}")),
                request: Some(request.to_string()),
            })
        }
        // Claude's multiple-choice question: no Allow / Deny on it; it opens the
        // session, where the question card is.
        EventKind::PermissionRequested { tool, request, .. } if tool.name == "AskUserQuestion" => {
            let q = tool.input["questions"][0]["question"]
                .as_str()
                .map(|q| q.chars().take(160).collect::<String>());
            Some(Notification {
                title,
                body: match q {
                    Some(q) if details => format!("Asks you: {q}"),
                    _ => "Asks you a question".into(),
                },
                session: Some(session.clone()),
                category: Some("QUESTION"),
                collapse_id: Some(format!("perm-{session}")),
                request: Some(request.to_string()),
            })
        }
        EventKind::PermissionRequested { tool, request, .. } => Some(Notification {
            title,
            body: if details {
                format!("Needs your approval: {}", tool.title)
            } else {
                "Needs your approval".into()
            },
            session: Some(session.clone()),
            category: Some("PERMISSION"),
            collapse_id: Some(format!("perm-{session}")),
            request: Some(request.to_string()),
        }),
        // One push per goal: the outcome, then what styrd knows about it.
        EventKind::GoalReport { report } => {
            let mut body = if details {
                utf16_prefix(&report.outcome, 140).to_owned()
            } else {
                "A goal report is ready".into()
            };
            let mut facts = Vec::new();
            if let Some(checks) = &report.checks {
                facts.push(
                    match checks.state {
                        ChecksState::Passed => "checks passed",
                        ChecksState::Running => "checks running",
                        _ => "checks failed",
                    }
                    .to_owned(),
                );
            }
            facts.extend(report.cost_line());
            if report.decision.is_some() {
                facts.push("needs a decision".into());
            }
            if !facts.is_empty() {
                body.push('\n');
                body.push_str(&facts.join(" · "));
            }
            Some(Notification {
                title,
                body,
                session: Some(session.clone()),
                category: Some("GOAL_REPORT"),
                collapse_id: Some(format!("goal-report-{session}")),
                request: None,
            })
        }
        // Checks finish after the report was pushed: only bad news is worth another.
        EventKind::GoalReportUpdate {
            checks: Some(checks),
            answer: None,
            closed: false,
            ..
        } if checks.state.is_bad() => Some(Notification {
            title,
            body: if details {
                format!(
                    "Goal report: checks now failing ({})",
                    utf16_prefix(&checks.summary, 100)
                )
            } else {
                "Goal report: checks now failing".into()
            },
            session: Some(session.clone()),
            category: Some("GOAL_REPORT"),
            collapse_id: Some(format!("goal-report-{session}")),
            request: None,
        }),
        EventKind::TurnEnded {
            reason,
            last_message,
            ..
        } => {
            let failed = *reason == TurnEndReason::Failed;
            // Stopped (from the phone or with Esc): you know already.
            if *reason == TurnEndReason::Interrupted {
                return None;
            }
            if !failed && !notify_every_reply && turn_took.is_none_or(|d| d < MIN_TURN_FOR_PUSH) {
                return None;
            }
            let body = if failed {
                "Stopped with an error".into()
            } else if details && let Some(m) = last_message {
                let line = m
                    .lines()
                    .map(str::trim)
                    .find(|l| !l.is_empty())
                    .unwrap_or("Finished");
                utf16_prefix(line, 140).to_owned()
            } else {
                "Finished, waiting for you".into()
            };
            Some(Notification {
                title,
                body,
                session: Some(session.clone()),
                // The phone can refresh the first line from this Mac.
                category: Some(if failed { "TURN_FAILED" } else { "TURN" }),
                collapse_id: Some(format!("turn-{session}")),
                request: None,
            })
        }
        _ => None,
    }
}

fn append_finish_summary(
    n: &mut Notification,
    changes: Option<&TurnDiffStat>,
    checks: Option<(ChecksState, Option<u32>)>,
    reply: Option<&str>,
) {
    let budget = RELAY_MAX_BODY.saturating_sub(n.body.encode_utf16().count() + 1);
    let mut parts = Vec::new();
    if let Some(stat) = changes.filter(|stat| stat.files > 0) {
        let files = if stat.files == 1 { "file" } else { "files" };
        parts.push(format!(
            "{} {files} +{} −{}",
            stat.files, stat.added, stat.removed
        ));
    }
    if let Some((state, failed)) = checks.filter(|(state, _)| *state != ChecksState::Running) {
        parts.push(match state {
            ChecksState::Passed => "checks passed".into(),
            _ => failed.filter(|n| *n > 0).map_or_else(
                || "checks failed".into(),
                |n| format!("checks failed ({n})"),
            ),
        });
    }
    let mut line = parts.join(" · ");
    let separator = if line.is_empty() { "" } else { " · " };
    let quote_budget = budget
        .saturating_sub(line.encode_utf16().count() + separator.encode_utf16().count() + 2)
        .min(FINISH_QUOTE_LIMIT);
    if let Some(reply) = reply
        && quote_budget >= 2
        && let Some(quote) = finish_quote(
            reply,
            n.body.lines().next().unwrap_or_default(),
            quote_budget,
        )
    {
        line.push_str(separator);
        line.push('\'');
        line.push_str(&quote);
        line.push('\'');
    }
    if !line.is_empty() && line.encode_utf16().count() <= budget {
        n.body.push('\n');
        n.body.push_str(&line);
    }
}

fn finish_quote(reply: &str, first_line: &str, budget: usize) -> Option<String> {
    let reply = reply.trim();
    let sentence = reply
        .char_indices()
        .find(|(i, c)| {
            matches!(c, '.' | '!' | '?' | '。' | '！' | '？')
                && (matches!(c, '。' | '！' | '？')
                    || reply[i + c.len_utf8()..]
                        .chars()
                        .next()
                        .is_none_or(char::is_whitespace))
        })
        .map_or(reply, |(i, c)| &reply[..i + c.len_utf8()]);
    let line = sentence.split_whitespace().collect::<Vec<_>>().join(" ");
    let first_line = first_line.split_whitespace().collect::<Vec<_>>().join(" ");
    let truncated = line.encode_utf16().count() > budget;
    let excerpt = if truncated {
        utf16_prefix(&line, budget - 1).trim_end()
    } else {
        &line
    };
    if excerpt.is_empty() || first_line.starts_with(excerpt) {
        return None;
    }
    Some(if truncated {
        format!("{excerpt}…")
    } else {
        line
    })
}

fn utf16_prefix(text: &str, mut budget: usize) -> &str {
    for (index, c) in text.char_indices() {
        let Some(left) = budget.checked_sub(c.len_utf16()) else {
            return &text[..index];
        };
        budget = left;
    }
    text
}

impl Daemon {
    fn summarize_finished_turn(
        &self,
        ev: &Event,
        n: &mut Notification,
        detailed: Option<&mut Notification>,
    ) {
        let EventKind::TurnEnded { last_message, .. } = &ev.kind else {
            return;
        };
        let changes = self.finished_turn_changes(ev);
        let checks = self.finished_turn_checks(ev);
        append_finish_summary(n, changes.as_ref(), checks, None);
        if let Some(detailed) = detailed {
            append_finish_summary(detailed, changes.as_ref(), checks, last_message.as_deref());
        }
    }
}

/// Whether a phone's settings let `category` through. Approvals, errors and a
/// job run that's ready or failed need notifications on; finished turns and
/// new sessions also "when a turn finishes".
/// A test push (no category) always goes.
pub fn wants(d: &crate::store::DeviceRecord, category: Option<&str>) -> bool {
    match category {
        None => true,
        Some(
            "PERMISSION"
            | "PERMISSION_REMINDER"
            | "QUESTION"
            | "TURN_FAILED"
            | "ADMIN"
            | "AGENT_UPDATE"
            | "STUCK_RUN"
            | "MACHINE"
            | "SHIP"
            | "DECK"
            | "TASK"
            | "TASK_DUE"
            | "MAC_QUIET"
            | "MAC_RECOVERY"
            | "DAEMON_HEALTH"
            | "BUILD_HEALTH"
            | "HANDOFF"
            | "BRIEF"
            | "BUDGET"
            | "BILLING"
            | "GOAL_LIMIT"
            | "GOAL_PERMIT"
            | "GOAL_REPORT"
            | "CHECKS"
            | "JOB"
            | "USAGE_DECISION"
            | "USAGE_RESULT"
            | crate::daemon::roundup::CATEGORY,
        ) => d.notify,
        Some(_) => d.notify && d.notify_finished,
    }
}

impl Daemon {
    /// Send to every paired phone with a push token that isn't connected right now
    /// (a connected app is in the foreground and already shows it).
    pub async fn push_to_devices(
        self: &Arc<Self>,
        n: &Notification,
        include_connected: bool,
    ) -> Vec<(String, SendResult)> {
        self.push_to_devices_with_details(n, None, include_connected)
            .await
    }

    async fn push_to_devices_with_details(
        self: &Arc<Self>,
        n: &Notification,
        detailed: Option<&Notification>,
        include_connected: bool,
    ) -> Vec<(String, SendResult)> {
        self.push_to_slack(n, detailed);
        self.push_to_devices_filtered(n, detailed, include_connected, |_| true)
            .await
    }

    pub(crate) async fn push_to_devices_filtered(
        self: &Arc<Self>,
        n: &Notification,
        detailed: Option<&Notification>,
        include_connected: bool,
        filter: impl Fn(&crate::store::DeviceRecord) -> bool,
    ) -> Vec<(String, SendResult)> {
        let Some(pusher) = self.pusher() else {
            return vec![];
        };
        let devices = match self.lock_store_devices() {
            Ok(d) => d,
            Err(e) => {
                tracing::warn!("listing devices for push: {e:#}");
                return vec![];
            }
        };
        let mut results = vec![];
        for d in devices {
            if !filter(&d) {
                continue;
            }
            let (Some(token), false) = (d.push_token.clone(), d.revoked) else {
                continue;
            };
            // An app that's open shows it already. A finish that's being held is kept all
            // the same: its round-up counts the answers still waiting by then.
            if !include_connected && self.is_device_live(&d.id) && !self.holds_finish(&d.id, n) {
                continue;
            }
            if !wants(&d, n.category)
                || !self.can_receive_push(&d.id, n).await
                || !n.request_is_open(self)
                || !self.push_goes_now(&d.id, n)
            {
                continue;
            }
            let r = pusher.send_to_device(&d, &token, n, detailed).await;
            match &r {
                SendResult::Sent => tracing::info!(device = %d.id, title = %n.title, "push sent"),
                SendResult::BadToken(why) => {
                    tracing::warn!(device = %d.id, %why, "push provider rejected the token; forgetting it");
                    let _ = self.forget_push_token(&d);
                }
                SendResult::Failed(why) => tracing::warn!(device = %d.id, %why, "push failed"),
            }
            results.push((d.id, r));
        }
        results
    }

    /// Whether `n` is for the person this phone belongs to.
    pub(crate) async fn can_receive_push(self: &Arc<Self>, device: &str, n: &Notification) -> bool {
        // An agent update is about this Mac: for its owner's phones, like admin news.
        if matches!(n.category, Some("MAC_QUIET" | "DAEMON_HEALTH" | "BUILD_HEALTH")) {
            // A worse build of the app is for those who manage this Mac, too.
            self.sees_quiet_report(device)
        } else if n.category == Some("MAC_RECOVERY") {
            // It names this Mac's folders: the owner's phones only.
            self.sees_recovery(device)
        } else if n.category == Some("BRIEF") {
            self.can_receive_brief_push(device).unwrap_or(false)
        } else if n.category == Some("ADMIN") {
            self.can_receive_admin_request(device, n.request.as_deref())
        } else if matches!(n.category, Some("AGENT_UPDATE" | "SHIP")) {
            // A ship is about this Mac too.
            self.can_receive_admin(device)
        } else if matches!(n.category, Some("STUCK_RUN" | "MACHINE")) {
            self.can_receive_stuck(device, n.session.as_ref())
        } else if matches!(n.category, Some("USAGE_DECISION" | "USAGE_RESULT")) {
            self.can_receive_usage(device, n.request.as_deref())
        } else if matches!(n.category, Some("TASK" | "TASK_DUE")) {
            let daemon = self.clone();
            let device = device.to_owned();
            let id = n.request.clone();
            let due = n.category == Some("TASK_DUE");
            tokio::task::spawn_blocking(move || {
                id.is_some_and(|id| {
                    daemon
                        .can_receive_task_push(&device, &id, due)
                        .unwrap_or(false)
                })
            })
            .await
            .unwrap_or(false)
        } else if n.category == Some("JOB") {
            // A job run is for those who see its repository's jobs, with or
            // without a session (a run that couldn't start has none).
            self.can_receive_job_push(device, n.request.as_deref()).unwrap_or_else(|error| {
                tracing::warn!(%error, %device, "could not resolve job push recipients");
                false
            })
        } else {
            self.can_receive_notification(
                device, n.session.as_ref(), n.decision_request(), n.category == Some("TURN"), n.category == Some("QUESTION"),
            ).unwrap_or_else(|error| {
                tracing::warn!(%error, %device, "could not resolve notification recipients");
                false
            })
        }
    }

    /// Batch posts by route; count only tasks still visible to each recipient.
    pub(super) async fn push_task_batch(
        self: &Arc<Self>,
        collapse_id: &str,
        batch: Vec<styr_core::task::TaskSummary>,
        deck: bool,
    ) {
        let Some(pusher) = self.pusher() else {
            return;
        };
        let Ok(devices) = self.lock_store_devices() else {
            return;
        };
        for d in devices {
            let (Some(token), false) = (d.push_token.clone(), d.revoked) else {
                continue;
            };
            let daemon = self.clone();
            let device = d.id.clone();
            let batch = batch.clone();
            let eligible = tokio::task::spawn_blocking(move || {
                batch
                    .into_iter()
                    .filter(|t| daemon.can_receive_post_push(&device, &t.id))
                    .collect::<Vec<_>>()
            })
            .await
            .unwrap_or_default();
            let Some(first) = eligible.first() else {
                continue;
            };
            let n =
                crate::daemon::task::task_notification(first, eligible.len(), collapse_id, deck);
            if !wants(&d, n.category) {
                continue;
            }
            match self.push_delivery(&d.id, &n) {
                Delivery::Now => {}
                Delivery::Drop => continue,
                Delivery::Hold => {
                    // One by one, so the round-up counts those still open then.
                    let held = eligible.iter().all(|task| {
                        let id = format!("task-{}", task.id);
                        let one = crate::daemon::task::task_notification(task, 1, &id, deck);
                        !self.push_goes_now(&d.id, &one)
                    });
                    if held {
                        continue;
                    }
                }
            }
            if let SendResult::BadToken(_) = pusher.send_to_device(&d, &token, &n, None).await {
                let _ = self.forget_push_token(&d);
            }
        }
    }

    pub(crate) fn direct_push_allowed(&self, device: &str, category: Option<&str>) -> bool {
        category != Some("BRIEF") || self.can_receive_brief_push(device).unwrap_or(false)
    }

    /// Send a notification only to the non-revoked devices belonging to `person_id`.
    /// Used for team hand-offs ("<name> handed you an item") with no item content.
    pub async fn push_to_person(
        self: &Arc<Self>,
        person_id: &str,
        n: &Notification,
    ) -> Vec<(String, SendResult)> {
        self.push_to_person_filtered(person_id, n, true).await
    }

    pub(crate) async fn push_to_person_filtered(
        self: &Arc<Self>,
        person_id: &str,
        n: &Notification,
        include_connected: bool,
    ) -> Vec<(String, SendResult)> {
        let Some(pusher) = self.pusher() else {
            return vec![];
        };
        let devices = match self.lock_store_devices() {
            Ok(d) => d,
            Err(e) => {
                tracing::warn!("listing devices for hand-off push: {e:#}");
                return vec![];
            }
        };
        let mut results = vec![];
        for d in devices {
            if !include_connected && self.is_device_live(&d.id) {
                continue;
            }
            let (Some(token), false) = (d.push_token.clone(), d.revoked) else {
                continue;
            };
            if !wants(&d, n.category) || !self.device_belongs_to_person(&d.id, person_id) {
                continue;
            }
            if !self.direct_push_allowed(&d.id, n.category) {
                continue;
            }
            if matches!(n.category, Some("TASK" | "TASK_DUE")) {
                let daemon = self.clone();
                let device = d.id.clone();
                let id = n.request.clone();
                let due = n.category == Some("TASK_DUE");
                if !tokio::task::spawn_blocking(move || {
                    id.is_some_and(|id| {
                        daemon
                            .can_receive_task_push(&device, &id, due)
                            .unwrap_or(false)
                    })
                })
                .await
                .unwrap_or(false)
                {
                    continue;
                }
            }
            if !self.push_goes_now(&d.id, n) {
                continue;
            }
            let r = pusher.send_to_device(&d, &token, n, None).await;
            match &r {
                SendResult::Sent => {
                    tracing::info!(device = %d.id, title = %n.title, "hand-off push sent")
                }
                SendResult::BadToken(why) => {
                    tracing::warn!(device = %d.id, %why, "push provider rejected the token; forgetting it");
                    let _ = self.forget_push_token(&d);
                }
                SendResult::Failed(why) => {
                    tracing::warn!(device = %d.id, %why, "hand-off push failed")
                }
            }
            results.push((d.id, r));
        }
        results
    }
}

struct NotifierEvents {
    bus: broadcast::Receiver<BusMsg>,
    scheduled: HashSet<(SessionId, RequestId)>,
    recovered: VecDeque<Event>,
    reconcile_at: Option<tokio::time::Instant>,
    retry_delay: Duration,
}

impl NotifierEvents {
    fn new(bus: broadcast::Receiver<BusMsg>) -> Self {
        Self {
            bus,
            scheduled: HashSet::new(),
            recovered: VecDeque::new(),
            reconcile_at: None,
            retry_delay: Duration::from_secs(1),
        }
    }

    fn schedule(&mut self, daemon: &Daemon, session: &SessionId, request: &RequestId) -> bool {
        daemon.notification_request_open(session, request)
            && self.scheduled.insert((session.clone(), request.clone()))
    }

    fn retry_reconciliation(&mut self) {
        if self.reconcile_at.is_none() {
            self.reconcile_at = Some(tokio::time::Instant::now() + self.retry_delay);
            self.retry_delay = (self.retry_delay * 2).min(Duration::from_secs(30));
        }
    }

    fn reconcile(&mut self, daemon: &Daemon) {
        self.reconcile_at = None;
        match daemon.open_permission_events() {
            Ok(events) => {
                self.scheduled.retain(|(session, request)| {
                    daemon.notification_request_open(session, request)
                });
                self.recovered.extend(events.into_iter().filter(|ev| {
                    matches!(&ev.kind, EventKind::PermissionRequested { request, .. }
                        if !self.scheduled.contains(&(ev.session.clone(), request.clone())))
                }));
            }
            Err(error) => {
                tracing::warn!(%error, "could not recover approval alerts after event lag");
                self.retry_reconciliation();
            }
        }
    }

    async fn next(&mut self, daemon: &Daemon, stop: &mut watch::Receiver<bool>) -> Option<Event> {
        loop {
            if *stop.borrow() {
                return None;
            }
            if let Some(ev) = self.recovered.pop_front() {
                return Some(ev);
            }
            if self.reconcile_at.is_none() {
                self.retry_delay = Duration::from_secs(1);
            }
            let reconcile_at = self.reconcile_at;
            let msg = tokio::select! {
                biased;
                _ = stop.wait_for(|v| *v) => return None,
                _ = async {
                    if let Some(at) = reconcile_at {
                        tokio::time::sleep_until(at).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    self.reconcile(daemon);
                    continue;
                }
                m = self.bus.recv() => m,
            };
            match msg {
                Ok(BusMsg::Event(ev)) => {
                    if let EventKind::PermissionResolved { request, .. } = &ev.kind {
                        self.scheduled
                            .remove(&(ev.session.clone(), request.clone()));
                    }
                    return Some(ev);
                }
                Ok(BusMsg::SessionChanged(change)) if change.is_removal() => {
                    self.scheduled.retain(|(session, request)| {
                        session != &change.id || daemon.notification_request_open(session, request)
                    });
                }
                Ok(_) => {}
                Err(broadcast::error::RecvError::Lagged(_)) if self.reconcile_at.is_none() => {
                    self.reconcile(daemon);
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    }
}

/// Watch the event bus and push for shared sessions.
pub async fn run_notifier(daemon: Arc<Daemon>, mut stop: watch::Receiver<bool>) {
    let mut events = NotifierEvents::new(daemon.subscribe());
    let mut turn_started: HashMap<SessionId, Instant> = HashMap::new();
    // Sessions whose current turn another agent asked for (`styr ask`): its reply goes
    // back to that agent, so its end isn't news for you. Approvals still notify.
    let mut asked_by_agent = HashSet::new();
    // Sessions whose current turn filed a goal report: that push is the news, so
    // the turn's end doesn't send a second one.
    let mut reported = HashSet::new();
    let checks = crate::daemon::checks_notify::Limiter::default();
    daemon.resume_held_checks(&checks);
    // Failed checks just pushed, by the sessions whose goal report would say it again.
    let mut covered: HashMap<SessionId, (Instant, bool)> = HashMap::new();
    while let Some(mut ev) = events.next(&daemon, &mut stop).await {
        Daemon::redact_unscoped_permission_explanations(std::slice::from_mut(&mut ev));
        // A session that just ran out of budget: one push, with who could go on.
        if daemon.take_budget_push(&ev.session) && daemon.pusher().is_some() {
            let d = daemon.clone();
            let session = ev.session.clone();
            tokio::spawn(async move {
                let b = d.clone();
                if let Ok(Some(n)) =
                    tokio::task::spawn_blocking(move || b.budget_notification(&session)).await
                {
                    d.push_to_devices(&n, false).await;
                }
            });
        }
        if let EventKind::Checks { brief } | EventKind::AgentChecks { brief } = &ev.kind {
            daemon.notify_checks_finished(&checks, &ev.session, brief);
            // Only "Done, checked" runs also update goal reports.
            if matches!(ev.kind, EventKind::Checks { .. })
                && brief.state.is_bad()
                && !brief.rehearsed
                && daemon.pusher().is_some()
            {
                let (sessions, lead) = daemon.checks_alert_covers(&ev.session);
                for session in sessions {
                    covered.insert(session, (Instant::now(), lead));
                }
            }
            continue;
        }
        // Its failed turn is that same news.
        if matches!(
            ev.kind,
            EventKind::TurnEnded {
                reason: TurnEndReason::Failed,
                ..
            }
        ) && daemon.session_out(&ev.session).is_some()
        {
            continue;
        }
        if matches!(ev.kind, EventKind::TurnStarted { .. }) {
            reported.remove(&ev.session);
            turn_started.insert(ev.session.clone(), Instant::now());
            continue;
        }
        if let EventKind::UserMessage { origin, .. } = &ev.kind {
            if from_agent(origin) {
                asked_by_agent.insert(ev.session.clone());
            } else {
                asked_by_agent.remove(&ev.session);
            }
            continue;
        }
        if !matches!(
            ev.kind,
            EventKind::PermissionRequested { .. }
                | EventKind::TurnEnded { .. }
                | EventKind::SharingChanged { shared: true }
                | EventKind::GoalReport { .. }
                | EventKind::GoalReportUpdate { .. }
        ) {
            continue;
        }
        if daemon.pusher().is_none()
            && !daemon
                .data_dir_path()
                .is_some_and(|dir| daemon.slack.enabled(&dir))
        {
            continue;
        }
        let summary = match daemon.summary(&ev.session) {
            Ok(Some(summary)) => summary,
            Ok(None) => continue,
            Err(error) => {
                if matches!(ev.kind, EventKind::PermissionRequested { .. }) {
                    tracing::warn!(%error, session = %ev.session, "could not prepare approval alert");
                    events.retry_reconciliation();
                }
                continue;
            }
        };
        if !summary.shared {
            continue;
        }
        let quiet = match &ev.kind {
            EventKind::TurnEnded { .. } => asked_by_agent.remove(&ev.session),
            // A helper an agent started isn't something you shared.
            EventKind::SharingChanged { .. } => summary.helper_of.is_some(),
            _ => false,
        };
        match &ev.kind {
            EventKind::GoalReport { .. } => {
                reported.insert(ev.session.clone());
            }
            EventKind::TurnEnded { reason, .. } => {
                if reported.remove(&ev.session)
                    && *reason == TurnEndReason::EndTurn
                    && !summary.notify_replies
                {
                    turn_started.remove(&ev.session);
                    continue;
                }
            }
            _ => {}
        }
        let notify_every_reply = summary.notify_replies
            && matches!(&ev.kind, EventKind::TurnEnded { reason, .. }
                if !matches!(reason, TurnEndReason::Interrupted | TurnEndReason::Failed));
        if quiet && !notify_every_reply {
            continue;
        }
        let repo = summary
            .cwd
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "session".into());
        let agent = match summary.agent {
            styr_core::ids::AgentKind::Claude => "Claude",
            styr_core::ids::AgentKind::Antigravity => "agy",
            styr_core::ids::AgentKind::Codex => "Codex",
            styr_core::ids::AgentKind::Pty => "Agent",
        };
        let took = if matches!(ev.kind, EventKind::TurnEnded { .. }) {
            turn_started.remove(&ev.session).map(|t| t.elapsed())
        } else {
            None
        };
        let notification = |details| {
            notification_for_event(
                &ev.kind,
                &ev.session,
                agent,
                &repo,
                details,
                took,
                notify_every_reply,
            )
        };
        let Some(mut n) = notification(false) else {
            // Too short for a push of its own, but a phone that's bundling counts it.
            let short =
                notification_for_event(&ev.kind, &ev.session, agent, &repo, false, took, true);
            if let Some(mut n) = short.filter(|n| n.category == Some("TURN")) {
                n.request = Some(format!("turn-{}", ev.seq));
                // A helper's question its Lead looks at first: nothing is bundled
                // before it decides, and a question that comes to you is a push of
                // its own.
                if let Some(hold) = daemon.lead_answer_hold(&ev) {
                    let d = daemon.clone();
                    tokio::spawn(async move {
                        if crate::daemon::lead_answers::owner_gets_it(hold).await {
                            d.push_to_devices(&n, false).await;
                        }
                    });
                } else {
                    daemon.bundle_short_finish(&n).await;
                }
            }
            continue;
        };
        if matches!(ev.kind, EventKind::TurnEnded { .. }) {
            n.request = Some(format!("turn-{}", ev.seq));
        }
        let detailed = notification(true).map(|mut detailed| {
            detailed.request.clone_from(&n.request);
            detailed
        });
        // A recurring job's session: named after the job, not its worktree folder.
        let (mut n, mut detailed) = (n, detailed);
        if let Some((job, repo_name)) = daemon.job_of_session(&ev.session) {
            let trust = matches!(&ev.kind, EventKind::PermissionRequested { tool, .. }
                if tool.name == crate::terminals::TRUST_FOLDER);
            for n in std::iter::once(&mut n).chain(detailed.as_mut()) {
                n.title = format!("Job {job} · {repo_name}");
                if trust {
                    n.body = format!("Job {job} is waiting: {agent} asks to trust the folder");
                }
            }
        }
        let d = daemon.clone();
        // A helper's question its Lead looks at first: pushed only if it comes to you.
        let hold = daemon.lead_answer_hold(&ev);
        if let EventKind::PermissionRequested { request, .. } = &ev.kind {
            if !events.schedule(&daemon, &ev.session, request) {
                continue;
            }
            let request = request.clone();
            let session = ev.session.clone();
            tokio::spawn(async move {
                if let Some(hold) = hold
                    && !crate::daemon::lead_answers::owner_gets_it(hold).await
                {
                    return;
                }
                let started = tokio::time::Instant::now();
                tokio::time::sleep(PERMISSION_PUSH_DELAY).await;
                // Still unanswered? Hook approvals (Claude) and menus read off the
                // screen (Codex, agy) both show as an open request on the session.
                if !n.request_is_open(&d) {
                    return;
                }
                // Connected apps are left to show it themselves; those that report
                // what they display get the push if nobody does in time. One
                // snapshot puts each phone in one group, whatever its socket does
                // while the pushes go out.
                let connected = d.connected_phones();
                let skipped_at = tokio::time::Instant::now();
                d.push_to_slack(&n, detailed.as_ref());
                let first = d.push_to_devices_filtered(&n, detailed.as_ref(), true, |device| {
                    !connected.contains_key(&device.id)
                });
                // Timed on its own: a slow provider mustn't delay it.
                let fallback = async {
                    if !connected.values().any(|reports| *reports) {
                        return;
                    }
                    tokio::time::sleep_until(skipped_at + REQUEST_SHOWN_WAIT).await;
                    if n.request_is_open(&d) && !d.was_request_shown(&session, &request) {
                        d.push_to_devices_filtered(&n, detailed.as_ref(), true, |device| {
                            connected.get(&device.id) == Some(&true)
                        })
                        .await;
                    }
                };
                tokio::join!(first, fallback);
                let mut reminded = std::collections::HashSet::new();
                let mut reminder = n;
                reminder.body = "Still waiting for you to review this request".into();
                reminder.category = Some("PERMISSION_REMINDER");
                reminder.request = Some(request.to_string());
                // Read preferences afresh at each minute so a change while a request
                // waits applies without scheduling duplicate reminders.
                for minute in 1..=30 {
                    tokio::time::sleep_until(started + Duration::from_secs(minute * 60)).await;
                    if !d.notification_request_open(&session, &request) {
                        break;
                    }
                    if Duration::from_secs(minute * 60) == PERMISSION_REMINDER_DELAY {
                        d.push_to_slack(&reminder, None);
                    }
                    let results = d
                        .push_to_devices_filtered(&reminder, None, true, |device| {
                            reminder_due(device.reminder_minutes, Duration::from_secs(minute * 60))
                                && !reminded.contains(&device.id)
                        })
                        .await;
                    reminded.extend(results.into_iter().map(|(id, _)| id));
                }
            });
        } else {
            // The session setting only widens delivery to phones. Slack keeps its
            // usual turn-length and peer-reply filters.
            let notify_slack =
                !quiet && (!notify_every_reply || took.is_some_and(|d| d >= MIN_TURN_FOR_PUSH));
            // The checks push already told these phones; the card still updates.
            let heard = matches!(ev.kind, EventKind::GoalReportUpdate { .. })
                .then(|| covered.remove(&ev.session))
                .flatten()
                .filter(|(at, _)| at.elapsed() < Duration::from_secs(60))
                .map(|(_, lead)| lead);
            tokio::spawn(async move {
                if let Some(hold) = hold
                    && !crate::daemon::lead_answers::owner_gets_it(hold).await
                {
                    return;
                }
                if matches!(n.category, Some("TURN" | "TURN_FAILED")) {
                    d.summarize_finished_turn(&ev, &mut n, detailed.as_mut());
                }
                if notify_slack {
                    d.push_to_slack(&n, detailed.as_ref());
                }
                d.push_to_devices_filtered(&n, detailed.as_ref(), notify_every_reply, |device| {
                    !heard.is_some_and(|lead| device.notify_checks.wants(lead))
                })
                .await;
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use styr_core::event::{ToolInfo, ToolKind};

    fn tool() -> ToolInfo {
        ToolInfo {
            name: "Bash".into(),
            kind: ToolKind::Execute,
            title: "Run `rm -rf build`".into(),
            input: serde_json::json!({}),
            locations: vec![],
        }
    }

    fn perm() -> EventKind {
        EventKind::PermissionRequested {
            request: "r".into(),
            call: None,
            tool: tool(),
            reason: None,
            options: vec![],
            expires_at_ms: None,
            decided_by: None,
            command_comparison: None,
        }
    }

    #[tokio::test]
    async fn events_notifier_recovers_unscheduled_open_requests_after_lag() {
        use styr_core::adapter::RawHook;
        use styr_core::event::{EventSource, Level};
        use styr_core::ids::{AgentKind, NativeSessionRef};
        use styr_core::ipc::SessionUpdate;
        use styr_testkit::ClaudeScript;

        let home = tempfile::tempdir().unwrap();
        let daemon = Daemon::open(
            crate::store::Store::open_in_memory().unwrap(),
            crate::default_adapters(),
        )
        .unwrap();
        let native = NativeSessionRef::new(AgentKind::Claude, "approval");
        let session = daemon.set_sharing(&native, true).unwrap();
        let other = NativeSessionRef::new(AgentKind::Claude, "event-burst");
        let other_id = daemon.set_sharing(&other, true).unwrap();
        let mut events = NotifierEvents::new(daemon.subscribe());
        let (_stop, mut stopped) = watch::channel(false);
        let script = ClaudeScript::new("approval", home.path().to_str().unwrap());
        let permission = |command| {
            let (event, mut payload) =
                script.permission("Bash", serde_json::json!({"command": command}));
            payload.as_object_mut().unwrap().remove("transcript_path");
            RawHook {
                agent: AgentKind::Claude,
                event,
                payload,
                launched_by_styr: false,
                agent_pid: None,
                launch_id: None,
                agent_version: None,
                hook_timeout_secs: None,
            }
        };
        let first = daemon.handle_hook(permission("pwd"));
        tokio::pin!(first);
        assert!(futures_util::poll!(&mut first).is_pending());
        let EventKind::PermissionRequested {
            request: scheduled, ..
        } = events.next(&daemon, &mut stopped).await.unwrap().kind
        else {
            panic!("expected first approval");
        };
        assert!(events.schedule(&daemon, &session, &scheduled));

        let second = daemon.handle_hook(permission("ls"));
        tokio::pin!(second);
        assert!(futures_util::poll!(&mut second).is_pending());
        let burst = || {
            daemon
                .ingest(
                    &SessionUpdate::for_native(other.clone()),
                    EventSource::Hook,
                    vec![
                        EventKind::Notice {
                            level: Level::Info,
                            text: "progress".into()
                        };
                        1100
                    ],
                )
                .unwrap()
        };
        burst();
        let alert = events.next(&daemon, &mut stopped).await.unwrap();
        let notification = notification_for(&alert.kind, &session, "Claude", "repo", false, None)
            .expect("recovered approval notification");
        let EventKind::PermissionRequested {
            request: recovered, ..
        } = alert.kind
        else {
            panic!("expected the missed approval before subsequent traffic");
        };
        assert_eq!(alert.session, session);
        assert_ne!(recovered, scheduled);
        assert!(events.schedule(&daemon, &session, &recovered));
        assert!(notification.request_is_open(&daemon));

        burst();
        assert_eq!(
            events.next(&daemon, &mut stopped).await.unwrap().session,
            other_id
        );
        daemon.set_sharing(&native, false).unwrap();
        assert!(!daemon.notification_request_open(&session, &scheduled));
        assert!(!notification.request_is_open(&daemon));
        for reply in [
            tokio::time::timeout(Duration::from_secs(2), first).await,
            tokio::time::timeout(Duration::from_secs(2), second).await,
        ] {
            assert!(reply.unwrap().stdout.is_none());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn events_review_notifier_retries_a_failed_reconciliation_without_more_lag() {
        use styr_core::event::{EventSource, Level};
        use styr_core::ids::{AgentKind, NativeSessionRef};
        use styr_core::ipc::SessionUpdate;
        let home = tempfile::tempdir().unwrap();
        let db = home.path().join("notify.sqlite");
        let daemon = Daemon::open(crate::store::Store::open(&db).unwrap(), vec![]).unwrap();
        let native = NativeSessionRef::new(AgentKind::Claude, "approval");
        let session = daemon.set_sharing(&native, true).unwrap();
        let mut events = NotifierEvents::new(daemon.subscribe());
        let (_stop, mut stopped) = watch::channel(false);
        let ingest = |kinds| {
            daemon
                .ingest(
                    &SessionUpdate::for_native(native.clone()),
                    EventSource::Hook,
                    kinds,
                )
                .unwrap()
        };
        let first = RequestId::from("first");
        let mut first_event = perm();
        if let EventKind::PermissionRequested { request, .. } = &mut first_event {
            *request = first.clone();
        }
        ingest(vec![first_event]);
        events.next(&daemon, &mut stopped).await.unwrap();
        assert!(events.schedule(&daemon, &session, &first));

        ingest(vec![perm()]);
        ingest(vec![
            EventKind::Notice {
                level: Level::Info,
                text: "progress".into()
            };
            1100
        ]);
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch("ALTER TABLE events RENAME TO events_unavailable")
            .unwrap();
        assert!(matches!(
            events.next(&daemon, &mut stopped).await.unwrap().kind,
            EventKind::Notice { .. }
        ));
        assert!(events.scheduled.contains(&(session.clone(), first)));
        conn.execute_batch("ALTER TABLE events_unavailable RENAME TO events")
            .unwrap();
        tokio::time::advance(Duration::from_secs(1)).await;
        let recovered = events.next(&daemon, &mut stopped).await.unwrap();
        assert!(
            matches!(recovered.kind, EventKind::PermissionRequested { request, .. } if request.as_str() == "r")
        );
    }

    fn ended(reason: TurnEndReason) -> EventKind {
        EventKind::TurnEnded {
            turn: None,
            reason,
            last_message: Some("Fixed the flaky test.\nDetails…".into()),
        }
    }

    #[test]
    fn only_newly_bad_checks_push_again_for_a_report() {
        use styr_core::checks::{ChecksBrief, ChecksState};
        let update = |state, answer: Option<&str>| EventKind::GoalReportUpdate {
            report_id: "r".into(),
            checks: Some(ChecksBrief {
                rehearsed: false,
                by_command: None,
                run: "1".into(),
                state,
                summary: "2 failing".into(),
                passed: None,
                failed: Some(2),
                started_ms: 1,
                duration_ms: None,
                inferred: false,
                failure: None,
            }),
            removals: None,
            answer: answer.map(Into::into),
            closed: false,
        };
        let push = |kind| {
            notification_for_event(&kind, &"s".into(), "Claude", "repo", true, None, false)
        };
        assert!(
            push(update(ChecksState::Failed, None))
                .unwrap()
                .body
                .contains("2 failing")
        );
        assert!(push(update(ChecksState::Passed, None)).is_none());
        assert!(push(update(ChecksState::Failed, Some("Install it"))).is_none());
    }

    #[test]
    fn a_goal_report_pushes_its_outcome_and_facts() {
        let s = SessionId::new("S");
        let report = EventKind::GoalReport {
            report: Box::new(styr_core::goal_report::GoalReport {
                outcome: "Sign-in works again".into(),
                spent_cents: Some(310),
                limit_cents: Some(1000),
                decision: Some("Install it?".into()),
                ..Default::default()
            }),
        };
        let n = notification_for(&report, &s, "Claude", "styrman", true, None).unwrap();
        assert_eq!(n.category, Some("GOAL_REPORT"));
        assert_eq!(n.body, "Sign-in works again\n$3.10 of $10.00 · needs a decision");
        let quiet = notification_for(&report, &s, "Claude", "styrman", false, None).unwrap();
        assert!(quiet.body.starts_with("A goal report is ready\n"), "{}", quiet.body);
    }

    #[test]
    fn a_trust_question_says_so_plainly() {
        let s = SessionId::from("S");
        let p = styr_core::ipc::TerminalPrompt {
            title: "Do you trust this folder?".into(),
            detail: "/work/repo".into(),
            options: vec!["No, exit".into(), "Yes, I trust this folder".into()],
            selected: 0,
            keys: vec![],
        };
        let mut t = crate::terminals::menu_tool(&p);
        assert_eq!(t.name, crate::terminals::TRUST_FOLDER);
        assert_eq!(t.title, "Trust the folder /work/repo");
        t.locations = vec![];
        let ev = EventKind::PermissionRequested {
            request: "r".into(),
            call: None,
            tool: t,
            reason: Some(p.title.clone()),
            options: vec![],
            expires_at_ms: None,
            decided_by: None,
            command_comparison: None,
        };
        let n = notification_for(&ev, &s, "Claude", "repo", false, None).unwrap();
        assert_eq!(n.body, "Is waiting: Claude asks to trust the folder");
        assert_eq!(n.category, Some("PERMISSION"));
        // Codex's hook review mentions trust but isn't about the folder.
        let hooks = styr_core::ipc::TerminalPrompt {
            title: "Hooks need review".into(),
            options: vec!["Trust all and continue".into()],
            ..p
        };
        assert_ne!(
            crate::terminals::menu_tool(&hooks).name,
            crate::terminals::TRUST_FOLDER
        );
    }

    #[test]
    fn a_question_says_what_it_asks_and_has_no_allow_button() {
        let s = SessionId::from("S");
        let mut t = tool();
        t.name = "AskUserQuestion".into();
        t.input = serde_json::json!({"questions": [{"question": "Which next?", "options": []}]});
        let ev = EventKind::PermissionRequested {
            request: "r".into(),
            call: None,
            tool: t,
            reason: None,
            options: vec![],
            expires_at_ms: None,
            decided_by: None,
            command_comparison: None,
        };
        let n = notification_for(&ev, &s, "Claude", "reCORD", true, None).unwrap();
        assert_eq!(
            (n.body.as_str(), n.category),
            ("Asks you: Which next?", Some("QUESTION"))
        );
        assert_eq!(n.request.as_deref(), Some("r"));
        let payload = n.payload();
        assert_eq!(payload["request"], "r");
        assert_eq!(payload["aps"]["category"], "QUESTION");
        assert_eq!(relay_request("token", "production", &n)["request"], "r");
        let quiet = notification_for(&ev, &s, "Claude", "reCORD", false, None).unwrap();
        assert_eq!(quiet.body, "Asks you a question");
    }

    #[test]
    fn permission_reminder_threshold() {
        assert!(!reminder_due(
            3,
            PERMISSION_REMINDER_DELAY - Duration::from_secs(1)
        ));
        assert!(reminder_due(3, PERMISSION_REMINDER_DELAY));
        assert!(!reminder_due(5, PERMISSION_REMINDER_DELAY));
    }

    #[test]
    fn a_phone_chooses_which_notifications_it_gets() {
        let phone = |notify, notify_finished| crate::store::DeviceRecord {
            id: "d".into(),
            name: "Phone".into(),
            secret_hash: vec![],
            created_ms: 0,
            last_seen_ms: None,
            revoked: false,
            push_token: None,
            push_env: None,
            push_platform: PushPlatform::Apns,
            activity_token: None,
            start_token: None,
            notify,
            notify_finished,
            notify_checks: Default::default(),
            reminder_minutes: 3,
        };
        let all = phone(true, true);
        let needs_you = phone(true, false);
        let off = phone(false, false);
        for c in ["PERMISSION", "TURN_FAILED", "TURN", "SHARED"] {
            assert!(wants(&all, Some(c)));
            assert!(!wants(&off, Some(c)));
        }
        assert!(wants(&needs_you, Some("PERMISSION")));
        assert!(wants(&needs_you, Some("PERMISSION_REMINDER")));
        assert!(!wants(&off, Some("PERMISSION_REMINDER")));
        assert!(wants(&needs_you, Some("TURN_FAILED")));
        assert!(wants(&needs_you, Some("GOAL_LIMIT")));
        assert!(!wants(&off, Some("GOAL_LIMIT")));
        assert!(wants(&needs_you, Some("GOAL_PERMIT")));
        assert!(wants(&needs_you, Some("TASK_DUE")));
        assert!(!wants(&off, Some("TASK_DUE")));
        assert!(!wants(&needs_you, Some("TURN")));
        assert!(!wants(&needs_you, Some("SHARED")));
        // A job run that's ready or failed waits for you: not a finished turn.
        assert!(wants(&needs_you, Some("JOB")));
        assert!(!wants(&off, Some("JOB")));
        // `styr push test` always arrives.
        assert!(wants(&off, None));
    }

    #[test]
    fn sharing_a_session_notifies() {
        let s = SessionId::from("S");
        let n = notification_for(
            &EventKind::SharingChanged { shared: true },
            &s,
            "agy",
            "styrman",
            false,
            None,
        )
        .unwrap();
        assert_eq!(
            (n.title.as_str(), n.body.as_str()),
            ("agy · styrman", "Now on your phone. Tap to follow along.")
        );
        assert_eq!(n.payload()["session"], "S", "tapping opens the session");
        assert!(
            notification_for(
                &EventKind::SharingChanged { shared: false },
                &s,
                "agy",
                "r",
                false,
                None
            )
            .is_none()
        );
    }

    #[test]
    fn private_by_default() {
        let s = SessionId::from("S");
        let n = notification_for(&perm(), &s, "Claude", "styrman", false, None).unwrap();
        assert_eq!(
            (n.title.as_str(), n.body.as_str()),
            ("Claude · styrman", "Needs your approval")
        );
        assert!(
            !n.payload().to_string().contains("rm -rf"),
            "no command text without details"
        );
        assert_eq!(n.payload()["aps"]["category"], "PERMISSION");
        assert_eq!(n.payload()["session"], "S");
        let n = notification_for(
            &ended(TurnEndReason::EndTurn),
            &s,
            "Claude",
            "styrman",
            false,
            Some(Duration::from_secs(60)),
        )
        .unwrap();
        assert_eq!(n.body, "Finished, waiting for you");
    }

    #[test]
    fn reasoning_never_makes_a_push() {
        let s = SessionId::from("S");
        let kind = EventKind::Reasoning {
            message: styr_core::ids::MessageId("r".into()),
            text: "SECRET-REASONING".into(),
            mode: styr_core::event::TextMode::Final,
        };
        assert!(notification_for(&kind, &s, "Claude", "r", true, None).is_none());
    }

    #[test]
    fn details_when_enabled() {
        let s = SessionId::from("S");
        assert!(
            notification_for(&perm(), &s, "Claude", "r", true, None)
                .unwrap()
                .body
                .contains("rm -rf build")
        );
        let n = notification_for(
            &ended(TurnEndReason::EndTurn),
            &s,
            "Claude",
            "r",
            true,
            Some(Duration::from_secs(60)),
        )
        .unwrap();
        assert_eq!(n.body, "Fixed the flaky test.");
    }

    #[tokio::test]
    async fn finish_summary_in_apns_and_fcm_payloads_without_head() {
        use styr_core::adapter::RawHook;
        use styr_core::checks::{ChecksBrief, ChecksRun};
        use styr_core::ids::{AgentKind, NativeSessionRef};
        use styr_testkit::ClaudeScript;

        let repo = tempfile::tempdir().unwrap();
        let root = repo.path();
        assert!(
            std::process::Command::new("git")
                .args(["init", "-q"])
                .current_dir(root)
                .status()
                .unwrap()
                .success()
        );
        std::fs::write(root.join("login"), "old\n").unwrap();
        let home = tempfile::tempdir().unwrap();
        let database = home.path().join("test.sqlite");
        let daemon = Daemon::open(
            crate::store::Store::open(&database).unwrap(),
            crate::default_adapters(),
        )
        .unwrap();
        let native = NativeSessionRef::new(AgentKind::Claude, "finished");
        let session = daemon.set_sharing(&native, true).unwrap();
        let mut script = ClaudeScript::new("finished", root.to_str().unwrap());
        let hook = |(event, mut payload): (String, serde_json::Value)| {
            payload.as_object_mut().unwrap().remove("transcript_path");
            daemon.handle_hook(RawHook {
                agent: AgentKind::Claude,
                event,
                payload,
                launched_by_styr: false,
                agent_pid: None,
                launch_id: None,
                agent_version: None,
                hook_timeout_secs: None,
            })
        };
        // The second turn reuses the first turn's unchanged checkpoint.
        hook(script.prompt("Look at login")).await;
        hook(script.stop("Looked at login.")).await;
        hook(script.prompt("Fix login")).await;
        std::fs::write(root.join("login"), "new\nredirect\n").unwrap();
        std::fs::write(root.join("test"), "regression\n").unwrap();
        hook(script.stop("Fixed the login redirect. Added a test.")).await;
        let events = daemon.events(&session, 0, 100).unwrap();
        let mut ends = events
            .iter()
            .filter(|e| matches!(e.kind, EventKind::TurnEnded { .. }));
        let previous = ends.next().unwrap();
        let ev = ends.next().unwrap();
        let mut run = ChecksRun {
            brief: ChecksBrief {
                run: "this-turn".into(),
                state: ChecksState::Failed,
                summary: "2 failures".into(),
                passed: None,
                failed: Some(2),
                started_ms: 1,
                duration_ms: None,
                inferred: false,
                failure: None,
                rehearsed: false,
                by_command: None,
            },
            session: Some(session.clone()),
            root: root.to_owned(),
            commands: vec![],
            output: String::new(),
            truncated: false,
            freshness: None,
            rehearsal: None,
        };
        let mut store = crate::store::Store::open(&database).unwrap();
        store.save_checks_run(&run, Some(ev.seq), None).unwrap();
        run.brief.run = "other-turn".into();
        run.brief.state = ChecksState::Passed;
        run.brief.started_ms = 2;
        store
            .save_checks_run(&run, Some(previous.seq), None)
            .unwrap();

        let notification = |details| {
            notification_for(
                &ev.kind,
                &session,
                "Claude",
                "repo",
                details,
                Some(MIN_TURN_FOR_PUSH),
            )
            .unwrap()
        };
        let (mut private, mut detailed) = (notification(false), notification(true));
        private.request = Some(format!("turn-{}", ev.seq));
        detailed.request.clone_from(&private.request);
        // The worker is independent of notification delivery. Wait here only
        // to test the payload when its result is already available.
        tokio::time::timeout(Duration::from_secs(5), async {
            while daemon.finished_turn_changes(ev).is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        daemon.summarize_finished_turn(ev, &mut private, Some(&mut detailed));

        let private_body = "Finished, waiting for you\n2 files +3 −1 · checks failed (2)";
        let detailed_body =
            "Fixed the login redirect. Added a test.\n2 files +3 −1 · checks failed (2)";
        assert_eq!(private.payload()["aps"]["alert"]["body"], private_body);
        let relay = relay_request("token", "production", &private);
        assert_eq!(relay["title"], "Claude · repo");
        assert_eq!(relay["body"], private_body);
        assert_eq!(relay["category"], "TURN");
        assert_eq!(relay["request"], private.request.as_deref().unwrap());
        assert_eq!(
            crate::fcm::data(&private, "Mac", true)["body"],
            private_body
        );
        assert_eq!(
            crate::fcm::data(&detailed, "Mac", false)["body"],
            detailed_body
        );

        hook(script.prompt("Next turn")).await;
        assert!(daemon.finished_turn_changes(ev).is_none());
        std::fs::write(root.join("test"), "changed\n").unwrap();
        let (_, payload) = script.stop("");
        hook(("StopFailure".into(), payload)).await;
        let failed = daemon
            .events(&session, 0, 100)
            .unwrap()
            .into_iter()
            .rfind(|ev| {
                matches!(
                    ev.kind,
                    EventKind::TurnEnded {
                        reason: TurnEndReason::Failed,
                        ..
                    }
                )
            })
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while daemon.finished_turn_changes(&failed).is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let mut failure =
            notification_for(&failed.kind, &session, "Claude", "repo", false, None).unwrap();
        daemon.summarize_finished_turn(&failed, &mut failure, None);
        assert_eq!(failure.payload()["aps"]["category"], "TURN_FAILED");
        assert_eq!(
            failure.payload()["aps"]["alert"]["body"],
            "Stopped with an error\n1 file +1 −1"
        );
    }

    #[test]
    fn finish_summary_omits_empty_parts_and_unfinished_checks() {
        let s = SessionId::from("S");
        let mut n = notification_for(
            &ended(TurnEndReason::EndTurn),
            &s,
            "Claude",
            "repo",
            false,
            Some(MIN_TURN_FOR_PUSH),
        )
        .unwrap();
        append_finish_summary(&mut n, Some(&TurnDiffStat::default()), None, Some(" \n "));
        assert_eq!(n.body, "Finished, waiting for you");
        append_finish_summary(&mut n, None, Some((ChecksState::Running, None)), None);
        assert_eq!(n.body, "Finished, waiting for you");
    }

    #[test]
    fn finish_summary_handles_a_non_git_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let s = SessionId::from("S");
        assert!(crate::checkpoints::TurnDiff::read(dir.path(), &s, 1).is_none());
    }

    #[test]
    fn finish_summary_bounds_a_details_on_body() {
        let s = SessionId::from("S");
        let reply = format!("{}. Another sentence.", "😀".repeat(140));
        let ev = EventKind::TurnEnded {
            turn: None,
            reason: TurnEndReason::EndTurn,
            last_message: Some(reply.clone()),
        };
        let mut n =
            notification_for(&ev, &s, "Claude", "repo", true, Some(MIN_TURN_FOR_PUSH)).unwrap();
        assert_eq!(n.body.encode_utf16().count(), 140);
        let stat = TurnDiffStat {
            files: 1,
            added: 2,
            removed: 3,
        };
        append_finish_summary(
            &mut n,
            Some(&stat),
            Some((ChecksState::Passed, None)),
            Some(&reply),
        );
        assert_eq!(n.body.lines().nth(1), Some("1 file +2 −3 · checks passed"));
        assert!(n.body.encode_utf16().count() <= RELAY_MAX_BODY);

        let mut n = notification_for(
            &ended(TurnEndReason::Failed),
            &s,
            "Claude",
            "repo",
            true,
            None,
        )
        .unwrap();
        append_finish_summary(&mut n, None, None, Some(&reply));
        assert!(n.body.starts_with("Stopped with an error\n'😀"));
        assert!(n.body.ends_with("…'"));
        assert!(n.body.encode_utf16().count() <= RELAY_MAX_BODY);
    }

    #[test]
    fn finish_summary_counts_renames_and_binary_files() {
        let stat =
            TurnDiffStat::from_numstat(concat!("4\t2\ttext\0-\t-\timage\0", "0\t0\t\0old\0new\0",));
        assert_eq!(
            stat,
            Some(TurnDiffStat {
                files: 3,
                added: 4,
                removed: 2,
            })
        );
    }

    #[test]
    fn messages_from_agents_are_told_apart_from_yours() {
        use styr_core::event::Origin;
        assert!(from_agent(&Origin::Remote("agent:01ABC".into())));
        assert!(from_agent(&Origin::Remote("agent:mac".into())));
        assert!(!from_agent(&Origin::Remote("01PHONE".into())));
        assert!(!from_agent(&Origin::Terminal));
    }

    #[test]
    fn short_turns_stay_quiet_but_failures_always_notify() {
        let s = SessionId::from("S");
        assert!(
            notification_for(
                &ended(TurnEndReason::EndTurn),
                &s,
                "Claude",
                "r",
                false,
                Some(Duration::from_secs(5))
            )
            .is_none()
        );
        assert!(
            notification_for(
                &ended(TurnEndReason::EndTurn),
                &s,
                "Claude",
                "r",
                false,
                None
            )
            .is_none()
        );
        assert!(
            notification_for(
                &ended(TurnEndReason::Failed),
                &s,
                "Claude",
                "r",
                false,
                Some(Duration::from_secs(1))
            )
            .is_some()
        );
        assert!(
            notification_for(
                &EventKind::SessionEnded { reason: None },
                &s,
                "Claude",
                "r",
                false,
                None
            )
            .is_none()
        );
    }

    #[test]
    fn loads_a_real_p8_and_signs() {
        let dir = tempfile::tempdir().unwrap();
        assert!(
            Pusher::load(dir.path()).unwrap().is_none(),
            "not configured"
        );
        // A throwaway P-256 key in PKCS#8 PEM, the same format Apple's .p8 uses.
        let pem = "-----BEGIN PRIVATE KEY-----\nMIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQg2ZaMME9b1YbcA/zc\npw3PUvosUfHYYcpozXNShutIXUqhRANCAAQbSqCMyTopuE7hNgakdW/UZkePBjsb\nm64HsF9Ju2FyqmltNuXBKjmcn+9Typ6Y18Zs9XBsIx60j+TLv/3FR/Bo\n-----END PRIVATE KEY-----\n";
        std::fs::write(dir.path().join(KEY_FILE), pem).unwrap();
        let cfg = PushConfig {
            key_id: "ABC123DEFG".into(),
            team_id: "TEAM123456".into(),
            topic: "x".into(),
            details: false,
        };
        std::fs::write(
            dir.path().join(CONFIG_FILE),
            serde_json::to_vec(&cfg).unwrap(),
        )
        .unwrap();
        let p = Pusher::load(dir.path()).unwrap().unwrap();
        let key = p.apns_key.as_ref().unwrap();
        let jwt = p.token(key).unwrap();
        assert_eq!(jwt.split('.').count(), 3);
        assert_eq!(p.token(key).unwrap(), jwt, "cached");
        let header: serde_json::Value = serde_json::from_slice(
            &base64::Engine::decode(
                &base64::engine::general_purpose::URL_SAFE_NO_PAD,
                jwt.split('.').next().unwrap(),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            (header["alg"].as_str(), header["kid"].as_str()),
            (Some("ES256"), Some("ABC123DEFG"))
        );
    }
}

#[cfg(test)]
mod relay_tests {
    use super::*;
    use std::sync::Arc;
    use tokio::sync::Mutex as AsyncMutex;

    fn note(body: &str) -> Notification {
        Notification {
            title: "Codex · styrman".into(),
            body: body.into(),
            session: Some("01SESSION".into()),
            category: Some("PERMISSION"),
            collapse_id: Some("perm-01SESSION".into()),
            request: Some("r1".into()),
        }
    }

    #[test]
    fn only_the_short_alert_goes_to_the_relay() {
        let v = relay_request(&"ab".repeat(32), "production", &note(&"x".repeat(500)));
        let keys: Vec<_> = v.as_object().unwrap().keys().cloned().collect();
        assert_eq!(
            keys,
            [
                "body",
                "category",
                "collapse_id",
                "env",
                "request",
                "session",
                "title",
                "token"
            ]
        );
        assert_eq!(v["body"].as_str().unwrap().chars().count(), RELAY_MAX_BODY);
        assert_eq!(v["env"], "production");
        assert_eq!(relay_request("aa", "weird", &note("b"))["env"], "sandbox");
    }

    #[tokio::test]
    async fn register_then_push_through_a_relay() {
        use axum::{Json, Router, http::HeaderMap, routing::post};
        let seen: Arc<AsyncMutex<Vec<(String, serde_json::Value)>>> = Arc::default();
        let s = seen.clone();
        let app = Router::new()
            .route(
                "/v1/register",
                post(|| async { Json(serde_json::json!({"install_id": "inst", "secret": "sec"})) }),
            )
            .route(
                "/v1/push",
                post(move |h: HeaderMap, Json(v): Json<serde_json::Value>| {
                    let s = s.clone();
                    async move {
                        let auth = h["authorization"].to_str().unwrap().to_owned();
                        let dead = v["token"] == "dead";
                        s.lock().await.push((auth, v));
                        Json(if dead {
                            serde_json::json!({"result": "bad_token", "reason": "Unregistered"})
                        } else {
                            serde_json::json!({"result": "sent"})
                        })
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let dir = tempfile::tempdir().unwrap();
        register_relay(dir.path(), &url).await.unwrap();
        let mode = std::fs::metadata(dir.path().join(RELAY_FILE))
            .unwrap()
            .permissions();
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            mode.mode() & 0o777,
            0o600,
            "credentials readable only by the user"
        );

        let p = Pusher::load(dir.path()).unwrap().expect("relay mode");
        assert_eq!(p.relay_url(), Some(url.as_str()));
        assert!(!p.cfg.details, "details are always off through a relay");
        assert_eq!(
            p.send("abcd", "sandbox", &note("Needs your approval"))
                .await,
            SendResult::Sent
        );
        assert_eq!(
            p.send("dead", "sandbox", &note("x")).await,
            SendResult::BadToken("Unregistered".into())
        );
        let seen = seen.lock().await;
        assert_eq!(seen[0].0, "Bearer inst.sec");
        assert_eq!(seen[0].1["body"], "Needs your approval");
        // An own key takes precedence over a relay.
        assert!(
            register_relay(dir.path(), "http://example.com")
                .await
                .is_err(),
            "https only"
        );
    }
}
