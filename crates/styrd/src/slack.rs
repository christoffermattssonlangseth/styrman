//! Notifications and optional Socket Mode replies in a Slack channel.

#[path = "slack/socket.rs"]
mod socket;
pub(crate) use socket::run;

use super::{Daemon, policy::Mode};
use crate::push::{Notification, RELAY_MAX_BODY, RELAY_MAX_TITLE, shorten};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use styr_core::ids::SessionId;

pub const CONFIG_FILE: &str = "slack.json";

#[derive(Deserialize, Serialize)]
pub struct Config {
    pub token: String,
    pub channel: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_token: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow: Vec<String>,
    #[serde(default)]
    pub details: bool,
    #[serde(default)]
    pub finished: bool,
}

impl Config {
    pub fn two_way(&self) -> bool {
        self.app_token.is_some() && !self.allow.is_empty()
    }

    pub fn load(dir: &Path) -> Result<Option<Self>> {
        match fs::read(dir.join(CONFIG_FILE)) {
            Ok(bytes) => {
                let config: Self = serde_json::from_slice(&bytes)
                    .map_err(|_| anyhow::anyhow!("invalid slack.json"))?;
                config.validate()?;
                Ok(Some(config))
            }
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).context("reading slack.json"),
        }
    }

    pub fn write(&self, dir: &Path) -> Result<()> {
        self.validate()?;
        fs::create_dir_all(dir)?;
        // NamedTempFile creates a private (0600) file. Rename keeps readers
        // from seeing half a config and replaces any previous permissions.
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        file.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
        file.write_all(&serde_json::to_vec_pretty(self)?)?;
        file.persist(dir.join(CONFIG_FILE)).map_err(|e| e.error)?;
        Ok(())
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            valid_token(&self.token, "xoxb-"),
            "expected a Slack bot token beginning with xoxb-"
        );
        ensure!(
            self.app_token
                .as_ref()
                .is_none_or(|token| valid_token(token, "xapp-")),
            "expected a Slack app-level token beginning with xapp-"
        );
        ensure!(
            self.allow.iter().all(|id| valid_id(id, ['U', 'W'])),
            "expected Slack user IDs beginning with U or W"
        );
        ensure!(
            valid_id(&self.channel, ['C', 'G']),
            "expected a Slack channel ID"
        );
        Ok(())
    }

    pub async fn test_message(&self) -> Result<()> {
        post(
            &client()?,
            self,
            "*Styrman*\nSlack notifications are working.",
            None,
            None,
        )
        .await?;
        Ok(())
    }
}

fn valid_token(token: &str, prefix: &str) -> bool {
    token.starts_with(prefix)
        && token.len() > prefix.len()
        && token.bytes().all(|b| b.is_ascii_graphic())
}

fn valid_id(id: &str, prefixes: [char; 2]) -> bool {
    id.starts_with(prefixes)
        && id.len() > 1
        && id
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

fn includes(category: Option<&str>, finished: bool) -> bool {
    match category {
        Some("PERMISSION" | "PERMISSION_REMINDER" | "QUESTION" | "TURN_FAILED" | "JOB") => true,
        Some("TURN" | "SHARED") => finished,
        _ => false,
    }
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .build()?)
}

async fn post(
    client: &reqwest::Client,
    config: &Config,
    text: &str,
    thread_ts: Option<&str>,
    blocks: Option<Value>,
) -> Result<String> {
    let mut payload = json!({
        "channel": config.channel,
        "text": text,
        "parse": "none",
        "unfurl_links": false,
        "unfurl_media": false,
    });
    if let Some(ts) = thread_ts {
        payload["thread_ts"] = ts.into();
    }
    if let Some(blocks) = blocks {
        payload["blocks"] = blocks;
    }
    let response = api(client, "chat.postMessage", &config.token, Some(&payload)).await?;
    response["ts"]
        .as_str()
        .filter(|ts| !ts.is_empty())
        .map(str::to_owned)
        .context("Slack response is missing ts")
}

fn api_base() -> String {
    std::env::var("STYR_SLACK_API").unwrap_or_else(|_| "https://slack.com/api".into())
}

async fn api(
    client: &reqwest::Client,
    method: &str,
    token: &str,
    payload: Option<&Value>,
) -> Result<Value> {
    let base = api_base();
    let mut request = client
        .post(format!("{}/{method}", base.trim_end_matches('/')))
        .bearer_auth(token);
    request = match payload {
        Some(payload) => request.json(payload),
        None => request.header(
            reqwest::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded",
        ),
    };
    let response = request.send().await.map_err(|e| {
        if e.is_timeout() {
            anyhow::anyhow!("Slack request timed out")
        } else {
            anyhow::anyhow!("could not reach the Slack API")
        }
    })?;
    ensure!(
        response.status().is_success(),
        "Slack returned HTTP {}",
        response.status()
    );
    // Avoid logging the provider's raw response or errors containing request data.
    let response: serde_json::Value = response
        .json()
        .await
        .map_err(|_| anyhow::anyhow!("invalid Slack response"))?;
    ensure!(
        response["ok"] == true,
        "Slack rejected {method} (ok: false)"
    );
    Ok(response)
}

type Thread = Arc<tokio::sync::Mutex<Option<String>>>;

#[derive(Default)]
struct State {
    stamp: Option<(SystemTime, u64, u64)>,
    config: Option<Arc<Config>>,
    threads: HashMap<SessionId, Thread>,
    roots: HashMap<String, SessionId>,
    approvals: HashMap<String, socket::Approval>,
    recent_replies: VecDeque<String>,
}

impl State {
    fn refresh(&mut self, dir: &Path) -> Result<()> {
        let stamp = match fs::metadata(dir.join(CONFIG_FILE)) {
            Ok(m) => m.modified().map(|time| Some((time, m.dev(), m.ino()))),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        };
        if stamp.as_ref().is_ok_and(|stamp| *stamp == self.stamp) {
            return Ok(());
        }
        let previous = self.config.take();
        self.stamp = None;
        let loaded = stamp.context("checking slack.json").and_then(|stamp| {
            self.stamp = stamp;
            if stamp.is_some() {
                Config::load(dir)
            } else {
                Ok(None)
            }
        });
        if !matches!((&previous, &loaded), (Some(old), Ok(Some(new)))
            if old.channel == new.channel && old.token == new.token)
        {
            self.threads.clear();
            self.roots.clear();
            self.approvals.clear();
            self.recent_replies.clear();
        }
        self.config = loaded?.map(Arc::new);
        Ok(())
    }
}

#[derive(Default)]
pub(crate) struct Slack {
    state: Mutex<State>,
    client: std::sync::OnceLock<reqwest::Client>,
}

impl Slack {
    fn client(&self) -> Result<&reqwest::Client> {
        if let Some(client) = self.client.get() {
            return Ok(client);
        }
        let client = client()?;
        Ok(self.client.get_or_init(|| client))
    }

    fn state(&self, dir: &Path) -> std::sync::MutexGuard<'_, State> {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Err(error) = state.refresh(dir) {
            tracing::warn!(%error, "could not load Slack notifications");
        }
        state
    }

    pub(crate) fn enabled(&self, dir: &Path) -> bool {
        self.state(dir).config.is_some()
    }
}

impl Daemon {
    pub(crate) fn push_to_slack(
        self: &Arc<Self>,
        n: &Notification,
        detailed: Option<&Notification>,
    ) {
        if !includes(n.category, true) {
            return;
        }
        let daemon = self.clone();
        let short = n.clone();
        let detailed = detailed.cloned();
        tokio::spawn(async move {
            let Some(dir) = daemon.data_dir_path() else {
                return;
            };
            let (config, thread) = {
                let mut state = daemon.slack.state(&dir);
                let Some(config) = state
                    .config
                    .clone()
                    .filter(|c| includes(short.category, c.finished))
                else {
                    return;
                };
                let thread = short
                    .session
                    .as_ref()
                    .map(|id| state.threads.entry(id.clone()).or_default().clone());
                (config, thread)
            };
            let result = async {
                // Hold the session's lock over the request so concurrent sends share one root.
                let mut root = match &thread {
                    Some(thread) => Some(thread.lock().await),
                    None => None,
                };
                let current = daemon.slack.state(&dir).config.clone();
                let Some(current) = current.filter(|current| Arc::ptr_eq(current, &config)) else {
                    return Ok(());
                };
                if !daemon.slack_owner_can_receive(&short)? {
                    return Ok(());
                }
                let (title, body) = if current.details {
                    let n = detailed.as_ref().unwrap_or(&short);
                    (n.title.clone(), n.body.clone())
                } else {
                    // A job's phone body can include an agent summary or failure detail.
                    let body = if short.category == Some("JOB") {
                        "Open Styrman to review the run."
                    } else {
                        &short.body
                    };
                    (
                        shorten(&short.title, RELAY_MAX_TITLE),
                        shorten(body, RELAY_MAX_BODY),
                    )
                };
                let body = if short.category == Some("SHARED") {
                    "Session shared."
                } else {
                    &body
                };
                let mut message = format!("*{}*\n{}", escape(&title), escape(body));
                let approval = if current.two_way() {
                    let approval = daemon.slack_approval(&short)?;
                    if approval.is_none()
                        && matches!(
                            short.category,
                            Some("QUESTION" | "PERMISSION" | "PERMISSION_REMINDER")
                        )
                    {
                        message.push_str("\nAnswer in the Styrman app.");
                    }
                    approval
                } else {
                    None
                };
                if !short.request_is_open(&daemon) {
                    return Ok(());
                }
                let ts = post(
                    daemon.slack.client()?,
                    &current,
                    &message,
                    root.as_deref().and_then(Option::as_deref),
                    approval.as_ref().map(|approval| approval.blocks(&message)),
                )
                .await?;
                if let (Some(session), Some(thread), Some(root)) =
                    (&short.session, &thread, root.as_deref_mut())
                {
                    let mut state = daemon.slack.state(&dir);
                    if state
                        .threads
                        .get(session)
                        .is_some_and(|t| Arc::ptr_eq(t, thread))
                    {
                        let root = root.get_or_insert_with(|| ts.clone());
                        state.roots.insert(root.clone(), session.clone());
                        if let Some(mut approval) = approval {
                            approval.root.clone_from(root);
                            state.approvals.insert(ts, approval);
                        }
                    }
                }
                Ok::<_, anyhow::Error>(())
            }
            .await;
            if let Err(error) = result {
                tracing::warn!(%error, "Slack notification failed");
            }
        });
    }

    fn slack_owner_can_receive(&self, n: &Notification) -> Result<bool> {
        let g = self.lock();
        if g.store.team_mode()? == Mode::Personal {
            return Ok(true);
        }
        let Some(owner) = Self::task_queue_owner(&g.store)? else {
            return Ok(false);
        };
        if n.category == Some("JOB") {
            drop(g);
            return self.person_can_receive_job_push(&owner, n.request.as_deref());
        }
        Self::person_can_receive_notification(
            &g,
            &owner,
            n.session.as_ref(),
            n.decision_request(),
            n.category == Some("TURN"),
            n.category == Some("QUESTION"),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_selected_categories_go_to_slack() {
        for category in [
            "PERMISSION",
            "PERMISSION_REMINDER",
            "QUESTION",
            "TURN_FAILED",
            "JOB",
        ] {
            assert!(includes(Some(category), false));
            assert!(includes(Some(category), true));
        }
        for category in ["TURN", "SHARED"] {
            assert!(!includes(Some(category), false));
            assert!(includes(Some(category), true));
        }
        for category in [
            "BRIEF",
            "ADMIN",
            "USAGE_DECISION",
            "USAGE_RESULT",
            "TASK",
            "TASK_DUE",
            "DECK",
            "BUDGET",
            "HANDOFF",
            "AGENT_UPDATE",
            "UNKNOWN",
        ] {
            assert!(!includes(Some(category), true));
        }
        assert!(!includes(None, true));
    }

    #[test]
    fn escapes_slack_mentions_links_and_existing_entities() {
        assert_eq!(
            escape("<!channel> <!here> <https://example.com|click> & &lt;"),
            "&lt;!channel&gt; &lt;!here&gt; &lt;https://example.com|click&gt; &amp; &amp;lt;"
        );
    }

    #[test]
    fn socket_mode_is_opt_in_and_validates_credentials() {
        let config: Config = serde_json::from_value(json!({
            "token": "xoxb-fake-slack-token", "channel": "CFIRST"
        }))
        .unwrap();
        config.validate().unwrap();
        assert!(!config.two_way());
        let mut config = Config {
            app_token: Some("xoxb-wrong-token-kind".into()),
            allow: vec!["UALLOWED".into()],
            ..config
        };
        assert!(config.validate().is_err());
        config.app_token = Some("xapp-fake-slack-token".into());
        config.allow.push("display name".into());
        assert!(config.validate().is_err());
        config.allow.pop();
        config.validate().unwrap();
        assert!(config.two_way());
    }

    #[test]
    fn config_reloads_and_resets_threads_when_the_destination_changes() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = State::default();
        state.refresh(dir.path()).unwrap();
        assert!(state.config.is_none());

        let mut config = Config {
            token: "xoxb-fake-slack-token".into(),
            channel: "CFIRST".into(),
            app_token: None,
            allow: vec![],
            details: false,
            finished: false,
        };
        config.write(dir.path()).unwrap();
        state.refresh(dir.path()).unwrap();
        assert!(!state.config.as_ref().unwrap().details);
        assert_eq!(
            fs::metadata(dir.path().join(CONFIG_FILE))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        state.threads.insert("session".into(), Thread::default());

        config.details = true;
        config.write(dir.path()).unwrap();
        state.refresh(dir.path()).unwrap();
        assert!(state.config.as_ref().unwrap().details);
        assert_eq!(state.threads.len(), 1);

        config.channel = "CSECOND".into();
        config.write(dir.path()).unwrap();
        state.refresh(dir.path()).unwrap();
        assert_eq!(state.config.as_ref().unwrap().channel, "CSECOND");
        assert!(state.threads.is_empty());

        fs::remove_file(dir.path().join(CONFIG_FILE)).unwrap();
        state.refresh(dir.path()).unwrap();
        assert!(state.config.is_none());
    }

    #[test]
    fn team_visibility_follows_the_local_owner_without_a_paired_phone() {
        use crate::policy::Role;
        use crate::store::Store;
        use styr_core::event::{EventKind, EventSource, TurnEndReason};
        use styr_core::ids::{AgentKind, NativeSessionRef};
        use styr_core::ipc::SessionUpdate;

        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().canonicalize().unwrap();
        let daemon = Daemon::open(
            Store::open(&workspace.join("styrd.sqlite")).unwrap(),
            vec![],
        )
        .unwrap();
        let (session, _) = daemon
            .ingest(
                &SessionUpdate {
                    native: Some(NativeSessionRef::new(AgentKind::Claude, "test")),
                    cwd: Some(workspace.clone()),
                    ..Default::default()
                },
                EventSource::Hook,
                vec![EventKind::SharingChanged { shared: true }],
            )
            .unwrap();
        let notification = crate::push::notification_for(
            &EventKind::TurnEnded {
                turn: None,
                reason: TurnEndReason::Failed,
                last_message: None,
            },
            &session,
            "Claude",
            "workspace",
            false,
            None,
        )
        .unwrap();
        assert!(daemon.slack_owner_can_receive(&notification).unwrap());

        {
            let mut g = daemon.lock();
            g.store.set_team_mode(Mode::Team).unwrap();
            g.store
                .add_person("local", "Local owner", Role::Owner, 1)
                .unwrap();
            g.store
                .add_person("other", "Other owner", Role::Owner, 2)
                .unwrap();
            g.store
                .add_workspace("workspace", "Workspace", &workspace, 3)
                .unwrap();
            g.store
                .set_workspace_person("workspace", "other", true, false)
                .unwrap();
        }
        assert!(!daemon.slack_owner_can_receive(&notification).unwrap());
        daemon
            .lock()
            .store
            .set_workspace_person("workspace", "local", true, false)
            .unwrap();
        assert!(daemon.slack_owner_can_receive(&notification).unwrap());
    }
}
