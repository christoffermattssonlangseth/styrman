//! Slack Socket Mode receives events over an outbound, authenticated websocket.

use super::{Config, Daemon, api, api_base, escape, post};
use crate::permissions::{COMMIT_RECEIPT_TIMEOUT, CommitReceipt, ResolveError};
use crate::policy::{Mode, Person};
use crate::push::Notification;
use anyhow::{Context, Result, ensure};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use styr_core::SessionStatus;
use styr_core::audit::{AuditEntry, AuditKind};
use styr_core::event::{ANSWER_OPTION, OptionKind, PermissionOption, ToolInfo};
use styr_core::ids::{RequestId, SessionId};
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep, timeout};
use tokio_tungstenite::{connect_async, tungstenite::Message};

const CONFIG_POLL: Duration = Duration::from_secs(1);
const FIRST_RETRY: Duration = Duration::from_secs(1);
const MAX_RETRY: Duration = Duration::from_secs(60);
const SOCKET_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) async fn run(daemon: Arc<Daemon>, dir: PathBuf, mut stop: watch::Receiver<bool>) {
    loop {
        let config = daemon.slack.state(&dir).config.clone();
        let changed = async {
            loop {
                sleep(CONFIG_POLL).await;
                let state = daemon.slack.state(&dir);
                match (&config, &state.config) {
                    (None, None) => {}
                    (Some(old), Some(new)) if Arc::ptr_eq(old, new) => {}
                    _ => return,
                }
            }
        };
        let socket = async {
            if let Some(config) = &config
                && let Some(app_token) = &config.app_token
            {
                reconnect(&daemon, &dir, config, app_token).await;
            }
            std::future::pending::<()>().await;
        };
        // Dropping the connection future closes its transport, including when a
        // new config arrives during a handshake or reconnect delay.
        tokio::select! {
            biased;
            _ = stop.wait_for(|stopped| *stopped) => return,
            _ = changed => {}
            _ = socket => {}
        }
    }
}

async fn reconnect(daemon: &Daemon, dir: &Path, config: &Arc<Config>, app_token: &str) {
    let mut backoff = FIRST_RETRY;
    // Confirmations can finish during reconnect, but stop with this config.
    let mut replies = JoinSet::new();
    loop {
        let started = Instant::now();
        if let Err(error) = connected(daemon, dir, config, app_token, &mut replies).await {
            tracing::warn!(%error, "Slack Socket Mode connection failed");
        }
        if started.elapsed() >= MAX_RETRY {
            backoff = FIRST_RETRY;
        }
        sleep(backoff).await;
        backoff = (backoff * 2).min(MAX_RETRY);
    }
}

async fn connected(
    daemon: &Daemon,
    dir: &Path,
    config: &Arc<Config>,
    app_token: &str,
    replies: &mut JoinSet<()>,
) -> Result<()> {
    let client = daemon.slack.client()?;
    let identity = api(client, "auth.test", &config.token, None).await?;
    let bot = identity["user_id"]
        .as_str()
        .filter(|id| super::valid_id(id, ['U', 'W']))
        .context("Slack response is missing the bot user ID")?;
    let opened = api(client, "apps.connections.open", app_token, None).await?;
    let url = opened["url"]
        .as_str()
        .context("Slack response is missing a WebSocket URL")?;
    ensure!(
        socket_url_allowed(url),
        "Slack returned an invalid WebSocket URL"
    );
    let (mut socket, _) = timeout(SOCKET_TIMEOUT, connect_async(url))
        .await
        .context("Slack WebSocket connection timed out")?
        .map_err(|_| anyhow::anyhow!("could not open the Slack WebSocket"))?;

    let mut heartbeat = tokio::time::interval(Duration::from_secs(30));
    let mut last_frame = Instant::now();
    loop {
        tokio::select! {
            _ = heartbeat.tick() => {
                ensure!(last_frame.elapsed() < Duration::from_secs(120), "Slack WebSocket stopped responding");
                send_frame(&mut socket, Message::Ping(Vec::new().into())).await?;
            }
            Some(_) = replies.join_next() => {}
            frame = socket.next() => {
                let frame = match frame {
                    None | Some(Ok(Message::Close(_))) => return Ok(()),
                    Some(Err(_)) => anyhow::bail!("could not read the Slack WebSocket"),
                    Some(Ok(frame)) => frame,
                };
                last_frame = Instant::now();
                match frame {
                    Message::Ping(_) => {
                        // Tungstenite queues the Pong when it reads the Ping.
                        timeout(SOCKET_TIMEOUT, socket.flush()).await
                            .context("Slack WebSocket write timed out")?
                            .map_err(|_| anyhow::anyhow!("could not write to the Slack WebSocket"))?;
                    }
                    Message::Text(text) => {
                        let Ok(envelope) = serde_json::from_str::<Value>(&text) else {
                            continue;
                        };
                        if let Some(id) = envelope["envelope_id"].as_str() {
                            let ack = json!({"envelope_id": id}).to_string();
                            send_frame(&mut socket, Message::Text(ack.into())).await?;
                            if let Some(feedback) = action(daemon, dir, config, bot, &envelope) {
                                let client = client.clone();
                                let config = config.clone();
                                replies.spawn(async move {
                                    if let Err(error) = feedback.send(&client, &config).await {
                                        tracing::warn!(%error, "Slack could not confirm a reply or approval");
                                    }
                                });
                            }
                        }
                        if envelope["type"] == "disconnect" && envelope["reason"] != "warning" {
                            return Ok(());
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

async fn send_frame(
    socket: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    frame: Message,
) -> Result<()> {
    timeout(SOCKET_TIMEOUT, socket.send(frame))
        .await
        .context("Slack WebSocket write timed out")?
        .map_err(|_| anyhow::anyhow!("could not write to the Slack WebSocket"))
}

fn socket_url_allowed(url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(url) else {
        return false;
    };
    if url.scheme() == "wss"
        && url
            .host_str()
            .is_some_and(|host| host.ends_with(".slack.com"))
        && url.username().is_empty()
        && url.password().is_none()
    {
        return true;
    }
    // Fake Slack uses the existing API override and an upgrade on the same local server.
    let Ok(base) = reqwest::Url::parse(&api_base()) else {
        return false;
    };
    url.scheme() == "ws"
        && base.scheme() == "http"
        && url.host() == base.host()
        && url.port_or_known_default() == base.port_or_known_default()
        && matches!(url.host_str(), Some("127.0.0.1" | "[::1]" | "localhost"))
}

#[derive(Clone, Copy)]
enum Decision {
    Allow,
    Deny,
}

impl Decision {
    fn action_id(self) -> &'static str {
        match self {
            Self::Allow => "styrman_allow_once",
            Self::Deny => "styrman_deny",
        }
    }

    fn kind(self) -> OptionKind {
        match self {
            Self::Allow => OptionKind::AllowOnce,
            Self::Deny => OptionKind::RejectOnce,
        }
    }
}

#[derive(Clone)]
pub(super) struct Approval {
    session: SessionId,
    request: RequestId,
    pub(super) root: String,
    block_id: String,
}

impl Approval {
    pub(super) fn blocks(&self, message: &str) -> Value {
        json!([
            {"type": "section", "text": {"type": "mrkdwn", "text": crate::push::shorten(message, 3000), "verbatim": true}},
            {"type": "actions", "block_id": self.block_id, "elements": [
                {"type": "button", "action_id": Decision::Allow.action_id(), "style": "primary",
                 "text": {"type": "plain_text", "text": "Allow once"}},
                {"type": "button", "action_id": Decision::Deny.action_id(), "style": "danger",
                 "text": {"type": "plain_text", "text": "Deny"}}
            ]}
        ])
    }
}

enum Feedback {
    Reply {
        root: String,
        text: String,
    },
    Approval {
        receipt: tokio::sync::oneshot::Receiver<CommitReceipt>,
        ts: String,
        root: String,
        user: String,
        decision: Decision,
    },
}

impl Feedback {
    async fn send(self, client: &reqwest::Client, config: &Config) -> Result<()> {
        match self {
            Self::Reply { root, text } => {
                post(client, config, &escape(&text), Some(&root), None).await?;
            }
            Self::Approval {
                receipt,
                ts,
                root,
                user,
                decision,
            } => match timeout(COMMIT_RECEIPT_TIMEOUT, receipt).await {
                Ok(Ok(CommitReceipt::Committed)) => {
                    let verb = match decision {
                        Decision::Allow => "Allowed",
                        Decision::Deny => "Denied",
                    };
                    api(
                        client,
                        "chat.update",
                        &config.token,
                        Some(&json!({
                            "channel": config.channel, "ts": ts,
                            "text": format!("{verb} by <@{user}>"),
                            "parse": "none", "blocks": []
                        })),
                    )
                    .await?;
                }
                Ok(Ok(CommitReceipt::WriteFailed)) => {
                    post(
                        client,
                        config,
                        "Styrman couldn't save that answer. Check the agent's terminal.",
                        Some(&root),
                        None,
                    )
                    .await?;
                }
                Ok(Ok(CommitReceipt::Closed) | Err(_)) => {
                    post(client, config, "Already answered.", Some(&root), None).await?;
                }
                Err(_) => {
                    post(
                        client,
                        config,
                        "Answer sent. Check the agent's terminal for confirmation.",
                        Some(&root),
                        None,
                    )
                    .await?;
                }
            },
        }
        Ok(())
    }
}

fn action(
    daemon: &Daemon,
    dir: &Path,
    config: &Arc<Config>,
    bot: &str,
    envelope: &Value,
) -> Option<Feedback> {
    let mut state = daemon.slack.state(dir);
    if !config.two_way()
        || !state
            .config
            .as_ref()
            .is_some_and(|c| Arc::ptr_eq(c, config))
    {
        return None;
    }
    let allowed = |user: &str| user != bot && config.allow.iter().any(|id| id == user);
    let payload = &envelope["payload"];
    match envelope["type"].as_str()? {
        "events_api" if payload["type"] == "event_callback" => {
            let event = &payload["event"];
            let user = event["user"].as_str()?;
            if event["type"] != "message"
                || event.get("subtype").is_some()
                || event.get("bot_id").is_some()
                || event["channel"] != config.channel
                || !allowed(user)
            {
                return None;
            }
            let root = event["thread_ts"].as_str()?;
            let session = state.roots.get(root)?.clone();
            let ts = event["ts"].as_str()?;
            let text = event["text"].as_str()?.trim();
            if ts.is_empty()
                || ts == root
                || text.is_empty()
                || state.recent_replies.iter().any(|seen| seen == ts)
            {
                return None;
            }
            if state.recent_replies.len() == 1024 {
                state.recent_replies.pop_front();
            }
            state.recent_replies.push_back(ts.to_owned());
            let id = format!("slack:{}:{ts}", config.channel);
            // Slack entity-escapes these three characters in message text.
            let text = text
                .replace("&lt;", "<")
                .replace("&gt;", ">")
                .replace("&amp;", "&");
            let text = daemon
                .slack_prompt(&session, &text, user, id)
                .unwrap_or_else(|error| {
                    tracing::warn!(%error, "Slack prompt failed");
                    "Could not send this prompt. Open Styrman to check the session.".into()
                });
            Some(Feedback::Reply {
                root: root.into(),
                text,
            })
        }
        "interactive" if payload["type"] == "block_actions" => {
            let user = payload["user"]["id"].as_str()?;
            let container = &payload["container"];
            if !allowed(user)
                || payload["channel"]["id"] != config.channel
                || container["channel_id"] != config.channel
                || !matches!(
                    container["type"].as_str(),
                    Some("message" | "message_attachment")
                )
                || container["is_ephemeral"] == true
                || container["is_app_unfurl"] == true
            {
                return None;
            }
            let ts = container["message_ts"].as_str()?;
            let approval = state.approvals.get(ts)?.clone();
            let [button] = payload["actions"].as_array()?.as_slice() else {
                return None;
            };
            if button["type"] != "button" || button["block_id"] != approval.block_id {
                return None;
            }
            let decision = match button["action_id"].as_str()? {
                id if id == Decision::Allow.action_id() => Decision::Allow,
                id if id == Decision::Deny.action_id() => Decision::Deny,
                _ => return None,
            };
            match daemon.slack_answer(&approval, decision, user) {
                Ok(Answer::Offered(receipt)) => Some(Feedback::Approval {
                    receipt,
                    ts: ts.into(),
                    root: approval.root,
                    user: user.into(),
                    decision,
                }),
                result => {
                    let text = match result {
                        Ok(Answer::AlreadyAnswered) => "Already answered.",
                        Ok(_) => "Answer in the Styrman app.",
                        Err(error) => {
                            tracing::warn!(%error, "Slack permission answer failed");
                            "Could not answer this request. Open the Styrman app."
                        }
                    };
                    Some(Feedback::Reply {
                        root: approval.root,
                        text: text.into(),
                    })
                }
            }
        }
        _ => None,
    }
}

fn binary_approval(tool: &ToolInfo, options: &[PermissionOption]) -> bool {
    !matches!(
        tool.name.as_str(),
        "AskUserQuestion" | "terminal" | crate::terminals::TRUST_FOLDER
    ) && !options.iter().any(|option| option.id == ANSWER_OPTION)
        && [OptionKind::AllowOnce, OptionKind::RejectOnce]
            .iter()
            .all(|kind| options.iter().any(|option| option.kind == *kind))
}

enum Answer {
    Offered(tokio::sync::oneshot::Receiver<CommitReceipt>),
    AlreadyAnswered,
    UseApp,
}

fn local_owner(inner: &crate::daemon::Inner) -> Result<Option<Person>> {
    if inner.store.team_mode()? == Mode::Personal {
        return Ok(None);
    }
    Ok(Some(
        Daemon::task_queue_owner(&inner.store)?.context("no active local owner")?,
    ))
}

impl Daemon {
    pub(super) fn slack_approval(&self, notification: &Notification) -> Result<Option<Approval>> {
        let (Some(session), Some(request)) =
            (&notification.session, notification.permission_request())
        else {
            return Ok(None);
        };
        let request = RequestId::from(request);
        let g = self.lock();
        if !self.broker.is_pending(session, &request)
            || !Self::pending_permission(&g, session, &request)?
                .is_some_and(|(tool, options)| binary_approval(&tool, &options))
        {
            return Ok(None);
        }
        Ok(Some(Approval {
            session: session.clone(),
            request,
            root: String::new(),
            block_id: ulid::Ulid::generate().to_string(),
        }))
    }

    fn slack_prompt(
        &self,
        session: &SessionId,
        text: &str,
        user: &str,
        id: String,
    ) -> Result<String> {
        let owner = local_owner(&self.lock())?;
        let Some(summary) = self.summary(session)?.filter(|s| s.shared) else {
            return Ok("The session is no longer shared.".into());
        };
        if summary.status == SessionStatus::Done {
            return Ok("The session has ended.".into());
        }
        if !summary.accepts_prompts {
            return Ok("This session can't take prompts. Start it through Styrman.".into());
        }
        let source = format!("slack:{user}");
        self.send_prompt(session, text, source.as_str().into(), Some(id))?;
        self.audit(slack_audit(AuditKind::Prompt, text, session, source, owner));
        Ok(format!(
            "Sent to {}.",
            crate::peers::agent_label(summary.agent)
        ))
    }

    fn slack_answer(&self, approval: &Approval, decision: Decision, user: &str) -> Result<Answer> {
        let Approval {
            session, request, ..
        } = approval;
        let g = self.lock();
        if !g.store.session(session)?.is_some_and(|s| s.shared) {
            return Ok(Answer::UseApp);
        }
        let Some((tool, options)) = Self::pending_permission(&g, session, request)? else {
            return Ok(Answer::AlreadyAnswered);
        };
        if !self.broker.is_pending(session, request) {
            return Ok(Answer::AlreadyAnswered);
        }
        let owner = local_owner(&g)?;
        let coverage = if let Some(owner) = &owner {
            let Ok(coverage) = Self::authorize_permission_answer(&g, owner, session, &tool) else {
                return Ok(Answer::UseApp);
            };
            if coverage.is_none()
                && Self::session_coverage(&g, session, Some(&tool))?.is_none()
                && !Self::person_can_receive_notification(
                    &g,
                    owner,
                    Some(session),
                    Some(request.as_str()),
                    false,
                    false,
                )?
            {
                return Ok(Answer::UseApp);
            }
            coverage
        } else {
            None
        };
        if !binary_approval(&tool, &options) {
            return Ok(Answer::UseApp);
        }
        let Some(option) = options.iter().find(|option| option.kind == decision.kind()) else {
            return Ok(Answer::UseApp);
        };
        let source = format!("slack:{user}");
        let kind = match decision {
            Decision::Allow => AuditKind::Approve,
            Decision::Deny => AuditKind::Deny,
        };
        let mut audit = slack_audit(
            kind,
            format!("{} ({request})", option.id),
            session,
            source.clone(),
            owner.clone(),
        );
        if let Some((owner, grant)) = owner.as_ref().zip(coverage.as_ref()) {
            Self::add_coverage_audit(&g.store, owner, grant, &mut audit)?;
        }
        // Hold the session and policy lock through the broker decision, so an
        // unshare or team change cannot slip in between authorization and answering.
        let result =
            self.broker
                .resolve_once(session, request, option, source.as_str().into(), audit);
        match result {
            Ok(receipt) => Ok(Answer::Offered(receipt)),
            Err(ResolveError::NotPending) => Ok(Answer::AlreadyAnswered),
            Err(ResolveError::BadOption(_)) => Ok(Answer::UseApp),
        }
    }
}

fn slack_audit(
    kind: AuditKind,
    detail: impl AsRef<str>,
    session: &SessionId,
    source: String,
    owner: Option<Person>,
) -> AuditEntry {
    let entry = AuditEntry::new(kind, detail)
        .session(session.to_string())
        .device(source);
    if let Some(owner) = owner {
        entry.person(owner.id)
    } else {
        entry
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{policy::Role, store::Store};
    use styr_core::event::{EventKind, EventSource, ToolKind};
    use styr_core::ids::{AgentKind, NativeSessionRef};
    use styr_core::ipc::SessionUpdate;

    #[tokio::test]
    async fn coverage_slack_and_mac_answers_record_the_claimer() {
        use styr_core::team::{AdminChange, ClaimItemRequest, ClaimKind, SetClaimCoverage};
        let f = crate::daemon::team::tests::fixture();
        let d = &f.d;
        d.apply_admin_direct(AdminChange::SetWorkspaceAllow {
            workspace: "harbor".into(),
            prefix: "cargo test".into(),
            remove: false,
        })
        .unwrap();
        d.grant_claim_coverage(
            &f.sam_dev,
            SetClaimCoverage {
                claimer_id: f.sam.clone(),
                cover_id: "p-ada".into(),
                expires_ms: styr_core::event::now_ms() + 1_800_000,
            },
        )
        .unwrap();
        for (request, source) in [("covered-slack", "slack:U_TEST"), ("covered-mac", "mac")] {
            let request = crate::daemon::team::tests::ask(&f, request, "Bash", "cargo test");
            let (_, options) = d.permission_record(&f.sid, &request).unwrap().unwrap();
            let wait = d.wait_for_permission(
                f.sid.clone(),
                request.clone(),
                options,
                Duration::from_secs(5),
            );
            d.claim_item(
                &f.sam_dev,
                ClaimItemRequest {
                    item_kind: ClaimKind::Session,
                    item_id: f.sid.to_string(),
                },
            )
            .unwrap();
            if source == "mac" {
                let (response, _) = tokio::join!(
                    d.handle_as_test_owner(styr_core::ipc::Request::AnswerPermission {
                        session: f.sid.clone(),
                        request: request.clone(),
                        option: "allow".into(),
                    }),
                    wait,
                );
                assert_eq!(response, styr_core::ipc::Response::Ok);
            } else {
                let Answer::Offered(receipt) = d
                    .slack_answer(
                        &Approval {
                            session: f.sid.clone(),
                            request,
                            root: "thread".into(),
                            block_id: "card".into(),
                        },
                        Decision::Allow,
                        "U_TEST",
                    )
                    .unwrap()
                else {
                    panic!("expected an offer");
                };
                wait.await;
                assert!(matches!(receipt.await, Ok(CommitReceipt::Committed)));
            }
            assert!(
                d.lock()
                    .store
                    .audit_entries(0, 100, Some("p-ada"))
                    .unwrap()
                    .iter()
                    .any(
                        |entry| entry.covering_for.as_deref() == Some(f.sam.as_str())
                            && entry.device_id.as_deref() == Some(source)
                            && entry.detail.contains("Ada covering for Sam")
                    )
            );
        }
    }

    #[tokio::test]
    async fn review_perms_losing_slack_offer_has_no_success_audit() {
        let daemon = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let native = NativeSessionRef::new(AgentKind::Claude, "test");
        let session = daemon.set_sharing(&native, true).unwrap();
        let update = SessionUpdate::for_native(native);
        let request = RequestId::generate();
        let options = vec![
            PermissionOption {
                id: "yes".into(),
                kind: OptionKind::AllowOnce,
                label: "Yes".into(),
            },
            PermissionOption {
                id: "no".into(),
                kind: OptionKind::RejectOnce,
                label: "No".into(),
            },
        ];
        let wait = daemon.wait_for_permission(
            session.clone(),
            request.clone(),
            options.clone(),
            Duration::from_secs(5),
        );
        daemon
            .ingest(
                &update,
                EventSource::Hook,
                vec![EventKind::PermissionRequested {
                    request: request.clone(),
                    call: None,
                    reason: None,
                    options,
                    expires_at_ms: None,
                    tool: ToolInfo {
                        name: "Read".into(),
                        title: "Read".into(),
                        kind: ToolKind::Read,
                        input: json!({}),
                        locations: vec![],
                    },
                    decided_by: None,
                    new_command_tokens: None,
                }],
            )
            .unwrap();
        let card = Approval {
            session,
            request,
            root: "thread".into(),
            block_id: "card".into(),
        };
        let Answer::Offered(receipt) = daemon
            .slack_answer(&card, Decision::Allow, "U_TEST")
            .unwrap()
        else {
            panic!("expected an offer")
        };
        daemon
            .ingest(
                &update,
                EventSource::Hook,
                vec![EventKind::TurnEnded {
                    turn: None,
                    reason: styr_core::event::TurnEndReason::Interrupted,
                    last_message: None,
                }],
            )
            .unwrap();
        assert_eq!(wait.await, styr_core::event::PermissionOutcome::Cancelled);
        assert!(matches!(receipt.await, Ok(CommitReceipt::Closed)));
        assert!(
            daemon
                .lock()
                .store
                .audit_entries(0, 100, None)
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn click_rechecks_that_the_local_owner_can_receive_the_approval() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().canonicalize().unwrap();
        let daemon = Daemon::open(
            Store::open(&workspace.join("styrd.sqlite")).unwrap(),
            vec![],
        )
        .unwrap();
        let native = NativeSessionRef::new(AgentKind::Claude, "test");
        let update = SessionUpdate {
            native: Some(native.clone()),
            cwd: Some(workspace.clone()),
            ..Default::default()
        };
        let (session, _) = daemon
            .ingest(
                &update,
                EventSource::Hook,
                vec![EventKind::SharingChanged { shared: true }],
            )
            .unwrap();
        let request = RequestId::generate();
        let options = vec![
            PermissionOption {
                id: "yes".into(),
                kind: OptionKind::AllowOnce,
                label: "Yes".into(),
            },
            PermissionOption {
                id: "no".into(),
                kind: OptionKind::RejectOnce,
                label: "No".into(),
            },
        ];
        let wait = daemon.wait_for_permission(
            session.clone(),
            request.clone(),
            options.clone(),
            Duration::from_secs(5),
        );
        daemon
            .ingest(
                &update,
                EventSource::Hook,
                vec![EventKind::PermissionRequested {
                    request: request.clone(),
                    call: None,
                    reason: None,
                    options,
                    expires_at_ms: None,
                    tool: ToolInfo {
                        name: "Bash".into(),
                        title: "Test".into(),
                        kind: ToolKind::Execute,
                        input: json!({}),
                        locations: vec![],
                    },
                    decided_by: None,
                    new_command_tokens: None,
                }],
            )
            .unwrap();
        let card = daemon
            .slack_approval(&Notification {
                title: "Test".into(),
                body: "Needs your approval".into(),
                session: Some(session.clone()),
                category: Some("PERMISSION"),
                collapse_id: None,
                request: Some(request.to_string()),
            })
            .unwrap()
            .unwrap();

        // Team settings change after Slack posted the card. Only the workspace
        // approver can now receive this request. The local owner still exists.
        {
            let mut g = daemon.lock();
            g.store.set_team_mode(Mode::Team).unwrap();
            g.store
                .add_person("local", "Local owner", Role::Owner, 1)
                .unwrap();
            g.store
                .add_person("approver", "Approver", Role::Approver, 2)
                .unwrap();
            g.store
                .add_workspace("workspace", "Workspace", &workspace, 3)
                .unwrap();
            g.store
                .set_workspace_person("workspace", "approver", true, false)
                .unwrap();
        }
        assert!(matches!(
            daemon
                .slack_answer(&card, Decision::Allow, "UALLOWED")
                .unwrap(),
            Answer::UseApp
        ));
        assert!(daemon.broker.is_pending(&session, &request));

        daemon
            .lock()
            .store
            .set_workspace_person("workspace", "local", true, false)
            .unwrap();
        let Answer::Offered(receipt) = daemon
            .slack_answer(&card, Decision::Deny, "UALLOWED")
            .unwrap()
        else {
            panic!("expected an offer")
        };
        assert_eq!(
            wait.await,
            styr_core::event::PermissionOutcome::Selected {
                option: "no".into(),
                kind: OptionKind::RejectOnce
            }
        );
        assert!(matches!(receipt.await, Ok(CommitReceipt::Committed)));
        assert_eq!(
            daemon
                .lock()
                .store
                .audit_entries(0, 100, None)
                .unwrap()
                .iter()
                .filter(|entry| entry.device_id.as_deref() == Some("slack:UALLOWED"))
                .count(),
            1,
        );
    }
}
