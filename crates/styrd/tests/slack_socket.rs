//! Slack's Web API and Socket Mode are both faked on a local server.

mod common;

use axum::{
    Json, Router,
    extract::ws::{Message, WebSocket, WebSocketUpgrade},
    http::HeaderMap,
    routing::{get, post},
};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use std::time::Duration;
use styr_core::adapter::RawHook;
use styr_core::audit::AuditKind;
use styr_core::event::{
    EventKind, OptionKind, Origin, PermissionOutcome, Resolver, ToolInfo, ToolKind,
};
use styr_core::ids::{AgentKind, NativeSessionRef, RequestId, SessionId};
use styr_core::ipc::{Client, HookOutput, Request, Response, forward_hook};
use styrd::daemon::slack::{CONFIG_FILE, Config};
use tokio::sync::mpsc::{self, UnboundedReceiver};
use tokio::time::timeout;

const BOT_TOKEN: &str = "xoxb-fake-slack-token";
const APP_TOKEN: &str = "xapp-fake-slack-token";
const CHANNEL: &str = "CSTYRTEST";
const BOT: &str = "UOWNBOT";
const USER: &str = "UALLOWED";
const WAIT: Duration = Duration::from_secs(5);

type Delivery = (&'static str, String, Value);

struct Slack {
    sockets: UnboundedReceiver<WebSocket>,
    deliveries: UnboundedReceiver<Delivery>,
    auth_checks: Arc<AtomicU64>,
    server: tokio::task::JoinHandle<()>,
}

impl Slack {
    fn start(listener: std::net::TcpListener) -> Self {
        let address = listener.local_addr().unwrap();
        let listener = tokio::net::TcpListener::from_std(listener).unwrap();
        let (socket_tx, sockets) = mpsc::unbounded_channel();
        let (send_tx, deliveries) = mpsc::unbounded_channel();
        let update_tx = send_tx.clone();
        let next_ts = AtomicU64::new(1);
        let auth_checks = Arc::new(AtomicU64::new(0));
        let auth_count = auth_checks.clone();
        let app = Router::new()
            .route(
                "/api/auth.test",
                post(move |headers: HeaderMap| {
                    let auth_count = auth_count.clone();
                    async move {
                        assert_eq!(headers["authorization"], format!("Bearer {BOT_TOKEN}"));
                        auth_count.fetch_add(1, Ordering::SeqCst);
                        Json(json!({"ok": true, "user_id": BOT}))
                    }
                }),
            )
            .route(
                "/api/apps.connections.open",
                post(move |headers: HeaderMap| async move {
                    assert_eq!(headers["authorization"], format!("Bearer {APP_TOKEN}"));
                    Json(json!({"ok": true, "url": format!("ws://{address}/socket")}))
                }),
            )
            .route(
                "/socket",
                get(move |upgrade: WebSocketUpgrade| {
                    let socket_tx = socket_tx.clone();
                    async move {
                        upgrade.on_upgrade(move |socket| async move {
                            socket_tx.send(socket).unwrap();
                        })
                    }
                }),
            )
            .route(
                "/api/chat.postMessage",
                post({
                    let next_ts = Arc::new(next_ts);
                    move |headers: HeaderMap, Json(body): Json<Value>| {
                        let send_tx = send_tx.clone();
                        let n = next_ts.fetch_add(1, Ordering::SeqCst);
                        async move {
                            assert_eq!(headers["authorization"], format!("Bearer {BOT_TOKEN}"));
                            assert_eq!(body["channel"], CHANNEL);
                            let ts = format!("100.{n:06}");
                            send_tx.send(("post", ts.clone(), body)).unwrap();
                            Json(json!({"ok": true, "ts": ts}))
                        }
                    }
                }),
            )
            .route(
                "/api/chat.update",
                post(move |headers: HeaderMap, Json(body): Json<Value>| {
                    let update_tx = update_tx.clone();
                    async move {
                        assert_eq!(headers["authorization"], format!("Bearer {BOT_TOKEN}"));
                        assert_eq!(body["channel"], CHANNEL);
                        update_tx
                            .send(("update", body["ts"].as_str().unwrap().into(), body))
                            .unwrap();
                        Json(json!({"ok": true}))
                    }
                }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            sockets,
            deliveries,
            auth_checks,
            server,
        }
    }

    async fn connect(&mut self, count: u64) -> WebSocket {
        let socket = timeout(WAIT, self.sockets.recv()).await.unwrap().unwrap();
        assert_eq!(self.auth_checks.load(Ordering::SeqCst), count);
        socket
    }

    async fn delivery(&mut self) -> Delivery {
        timeout(
            styrd::push::PERMISSION_PUSH_DELAY + WAIT,
            self.deliveries.recv(),
        )
        .await
        .expect("Slack API call timed out")
        .unwrap()
    }

    async fn quiet(&mut self) {
        if let Ok(unexpected) = timeout(Duration::from_millis(250), self.deliveries.recv()).await {
            panic!("unexpected Slack call: {unexpected:?}");
        }
    }
}

async fn send_envelope(socket: &mut WebSocket, envelope: Value) {
    socket
        .send(Message::Text(envelope.to_string().into()))
        .await
        .unwrap();
    let expected = json!({"envelope_id": envelope["envelope_id"]});
    timeout(WAIT, async {
        while let Some(Ok(frame)) = socket.recv().await {
            if let Message::Text(frame) = frame {
                assert_eq!(serde_json::from_str::<Value>(&frame).unwrap(), expected);
                return;
            }
        }
        panic!("Socket closed before ack");
    })
    .await
    .expect("Slack envelope was not acked");
}

async fn closed(socket: &mut WebSocket) {
    timeout(WAIT, async {
        while let Some(Ok(frame)) = socket.recv().await {
            if matches!(frame, Message::Close(_)) {
                break;
            }
        }
    })
    .await
    .expect("Slack socket did not disconnect");
}

fn message(root: &str) -> Value {
    json!({
        "type": "events_api", "envelope_id": "message",
        "payload": {"type": "event_callback", "event": {
            "type": "message", "ts": "200.000001", "thread_ts": root,
            "channel": CHANNEL, "user": USER, "text": "Run the local checks."
        }}
    })
}

fn click(delivery: &Delivery, action: usize, user: &str) -> Value {
    let (_, ts, body) = delivery;
    let block = &body["blocks"][1];
    let button = &block["elements"][action];
    json!({
        "type": "interactive", "envelope_id": "click",
        "payload": {
            "type": "block_actions", "user": {"id": user},
            "channel": {"id": CHANNEL},
            "container": {"type": "message", "channel_id": CHANNEL, "message_ts": ts, "is_ephemeral": false},
            "actions": [{"type": "button", "action_id": button["action_id"], "block_id": block["block_id"]}]
        }
    })
}

fn spawn_hook(
    daemon: &common::Daemon,
    session: &str,
    event: &str,
    payload: Value,
) -> tokio::task::JoinHandle<HookOutput> {
    let client = Client::new(&daemon.paths.socket).with_timeout(Some(Duration::from_secs(30)));
    let hook = RawHook {
        agent: AgentKind::Claude,
        event: event.into(),
        payload,
        launched_by_styr: false,
        agent_pid: None,
        launch_id: None,
        agent_version: None,
        hook_timeout_secs: None,
    };
    assert_eq!(hook.payload["session_id"], session);
    tokio::task::spawn_blocking(move || forward_hook(&client, hook).unwrap())
}

fn request(daemon: &common::Daemon, session: &str) -> tokio::task::JoinHandle<HookOutput> {
    spawn_hook(
        daemon,
        session,
        "PermissionRequest",
        json!({
            "session_id": session, "cwd": "/work/slack-test", "hook_event_name": "PermissionRequest",
            "tool_name": "Bash", "tool_input": {"command": "ls"},
            "permission_suggestions": [{"type": "addRules", "rules": [{"toolName": "Bash", "ruleContent": "ls"}],
                                        "behavior": "allow", "destination": "localSettings"}]
        }),
    )
}

async fn share(daemon: &common::Daemon, native: &str) -> SessionId {
    let response = daemon
        .call(Request::SetSharing {
            native: NativeSessionRef::new(AgentKind::Claude, native),
            shared: true,
        })
        .await;
    assert!(!matches!(response, Response::Error { .. }), "{response:?}");
    let Response::Sessions { sessions } = daemon
        .call(Request::ListSessions {
            include_unshared: false,
        })
        .await
    else {
        panic!("expected sessions");
    };
    sessions
        .into_iter()
        .find(|s| s.native_id == native)
        .unwrap()
        .id
}

async fn events(daemon: &common::Daemon, session: &SessionId) -> Vec<EventKind> {
    let Response::Events { events } = daemon
        .call(Request::Events {
            session: session.clone(),
            since_seq: 0,
            limit: 100,
        })
        .await
    else {
        panic!("expected events")
    };
    events.into_iter().map(|event| event.kind).collect()
}

#[test]
fn listed_people_can_reply_and_answer_once_in_their_session_threads() {
    // One test in this process. Set the API override before starting any threads.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let home = tempfile::tempdir().unwrap();
    unsafe {
        std::env::set_var("HOME", home.path());
        std::env::set_var("STYR_HOME", home.path().join(".styrman"));
        std::env::set_var(
            "STYR_SLACK_API",
            format!("http://{}/api", listener.local_addr().unwrap()),
        );
    }
    tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap()
        .block_on(async {
            let mut slack = Slack::start(listener);
            let daemon = common::Daemon::start().await;
            let mut config = Config {
                token: BOT_TOKEN.into(), channel: CHANNEL.into(), app_token: Some(APP_TOKEN.into()),
                allow: vec![], details: false, finished: true,
            };
            config.write(&daemon.paths.data_dir).unwrap();
            let mut socket = slack.connect(1).await;

            let main = share(&daemon, "main").await;
            let (_, root, _) = slack.delivery().await;
            let other = share(&daemon, "other").await;
            let (_, other_root, _) = slack.delivery().await;
            assert_ne!(root, other_root);

            send_envelope(&mut socket, message(&root)).await;
            slack.quiet().await;

            config.allow = vec![USER.into(), BOT.into()];
            config.write(&daemon.paths.data_dir).unwrap();
            closed(&mut socket).await;
            let mut socket = slack.connect(2).await;

            let reply = message(&root);
            for (field, value) in [
                ("user", json!("UUNLISTED")),
                ("user", json!(BOT)),
                ("subtype", json!("bot_message")),
                ("bot_id", json!("BOTHER")),
                ("subtype", json!("message_changed")),
                ("channel", json!("COTHER")),
                ("thread_ts", json!(other_root.clone() + "9")),
                ("thread_ts", Value::Null),
            ] {
                let mut ignored = reply.clone();
                ignored["payload"]["event"][field] = value;
                send_envelope(&mut socket, ignored).await;
            }
            slack.quiet().await;
            send_envelope(&mut socket, reply.clone()).await;
            let (_, _, sent) = slack.delivery().await;
            assert_eq!(sent["thread_ts"], root);
            assert_eq!(sent["text"], "Sent to Claude.");
            let waiting = spawn_hook(&daemon, "main", "StopWait", json!({
                "session_id": "main", "cwd": "/work/slack-test", "hook_event_name": "Stop", "stop_hook_active": false
            }));
            let prompt = timeout(WAIT, waiting).await.unwrap().unwrap().exit.unwrap();
            assert!(prompt.stderr.contains("Run the local checks."), "{prompt:?}");
            let confirm = spawn_hook(&daemon, "main", "UserPromptSubmit", json!({
                "session_id": "main", "cwd": "/work/slack-test",
                "prompt": styr_testkit::ClaudeScript::rewake_prompt(&prompt.stderr)
            }));
            timeout(WAIT, confirm).await.unwrap().unwrap();
            assert!(events(&daemon, &main).await.iter().any(|event| matches!(event,
                EventKind::UserMessage { origin: Origin::Remote(source), .. } if source.as_str() == "slack:UALLOWED")));
            assert!(!events(&daemon, &other).await.iter().any(|event| matches!(event, EventKind::UserMessage { .. })));

            send_envelope(&mut socket, json!({"type": "disconnect", "envelope_id": "disconnect", "reason": "refresh_requested"})).await;
            closed(&mut socket).await;
            let mut socket = slack.connect(3).await;
            send_envelope(&mut socket, reply).await; // Delivery retry after reconnect.
            slack.quiet().await;

            let local = share(&daemon, "local").await;
            let (_, local_root, _) = slack.delivery().await;
            let local_hook = request(&daemon, "local");
            let pending = [request(&daemon, "main"), request(&daemon, "other")];
            // The three requests' cards arrive in any order: take them all first, so
            // no card lands while a click is being checked.
            let mut cards = Vec::new();
            for _ in 0..3 {
                cards.push(slack.delivery().await);
            }
            for card in cards {
                if card.2["thread_ts"] == local_root {
                    let request = events(&daemon, &local)
                        .await
                        .into_iter()
                        .find_map(|event| match event {
                            EventKind::PermissionRequested { request, .. } => Some(request),
                            _ => None,
                        })
                        .unwrap();
                    daemon.call(Request::AnswerPermission {
                        session: local.clone(), request, option: "deny".into(),
                    }).await;
                    send_envelope(&mut socket, click(&card, 0, USER)).await;
                    let (method, _, answered) = slack.delivery().await;
                    assert_eq!(method, "post");
                    assert_eq!(answered["thread_ts"], local_root);
                    assert_eq!(answered["text"], "Already answered.");
                    continue;
                }
                let is_main = card.2["thread_ts"] == root;
                let action = usize::from(!is_main);
                assert_eq!(card.2["blocks"][1]["elements"][0]["text"]["text"], "Allow once");
                assert_eq!(card.2["blocks"][1]["elements"][1]["text"]["text"], "Deny");

                let mut forged = click(&card, action, USER);
                forged["payload"]["container"]["message_ts"] = json!("222.000000");
                send_envelope(&mut socket, forged).await;
                let mut wrong_block = click(&card, action, USER);
                wrong_block["payload"]["actions"][0]["block_id"] = json!("another-block");
                send_envelope(&mut socket, wrong_block).await;
                send_envelope(&mut socket, click(&card, action, "UUNLISTED")).await;
                slack.quiet().await;
                assert!(!pending[action].is_finished());

                let valid = click(&card, action, USER);
                send_envelope(&mut socket, valid.clone()).await;
                let (method, ts, updated) = slack.delivery().await;
                assert_eq!(method, "update");
                assert_eq!(ts, card.1);
                let verb = if is_main { "Allowed" } else { "Denied" };
                assert_eq!(updated["text"], format!("{verb} by <@{USER}>"));
                assert_eq!(updated["blocks"], json!([]));

                send_envelope(&mut socket, valid).await;
                let (method, _, answered) = slack.delivery().await;
                assert_eq!(method, "post");
                assert_eq!(answered["thread_ts"], card.2["thread_ts"]);
                assert_eq!(answered["text"], "Already answered.");
            }
            for (index, (hook, session)) in pending.into_iter().zip([&main, &other]).enumerate() {
                let output = timeout(WAIT, hook).await.unwrap().unwrap().stdout.unwrap();
                let decision = &output["hookSpecificOutput"]["decision"];
                let (option, kind) = if index == 0 { ("allow", OptionKind::AllowOnce) } else { ("deny", OptionKind::RejectOnce) };
                assert_eq!(decision["behavior"], option);
                assert!(decision.get("updatedPermissions").is_none());
                assert!(events(&daemon, session).await.iter().any(|event| matches!(event,
                    EventKind::PermissionResolved { outcome: PermissionOutcome::Selected { option: id, kind: selected }, by: Resolver::Phone(source), .. }
                    if id == option && *selected == kind && source.as_str() == "slack:UALLOWED")));
            }

            let local_outcome = timeout(WAIT, local_hook).await.unwrap().unwrap().stdout.unwrap();
            assert_eq!(local_outcome["hookSpecificOutput"]["decision"]["behavior"], "deny");

            // A terminal wait or question only links the user back to the app.
            for (request, name) in [("terminal-wait", "terminal"), ("question", "AskUserQuestion")] {
                daemon.ingest("main", vec![EventKind::PermissionRequested {
                    request: RequestId::from(request), call: None, reason: None,
                    tool: ToolInfo { name: name.into(), title: name.into(), kind: ToolKind::Other, input: json!({}), locations: vec![] },
                    options: vec![], expires_at_ms: None,
                    decided_by: None,
                    command_comparison: None,
                }]).await;
            }
            for _ in 0..2 {
                let (_, _, message) = slack.delivery().await;
                assert_eq!(message["thread_ts"], root);
                assert!(message.get("blocks").is_none());
                assert!(message["text"].as_str().unwrap().ends_with("Answer in the Styrman app."));
            }

            let Response::Audit { entries } = daemon.call(Request::Audit { since_ms: 0, limit: 100, person: None }).await else {
                panic!("expected audit entries");
            };
            let entries: Vec<_> = entries.iter().filter(|entry| entry.device_id.as_deref() == Some("slack:UALLOWED")).collect();
            assert_eq!(entries.len(), 3);
            assert!(entries.iter().any(|entry| entry.kind == AuditKind::Prompt && entry.session.as_deref() == Some(main.as_str())
                && entry.detail == "Run the local checks."));
            assert!(entries.iter().any(|entry| entry.kind == AuditKind::Approve && entry.session.as_deref() == Some(main.as_str())));
            assert!(entries.iter().any(|entry| entry.kind == AuditKind::Deny && entry.session.as_deref() == Some(other.as_str())));

            std::fs::remove_file(daemon.paths.data_dir.join(CONFIG_FILE)).unwrap();
            closed(&mut socket).await;
            assert!(timeout(Duration::from_millis(1200), slack.sockets.recv()).await.is_err());
            daemon.stop().await;
            slack.server.abort();
        });
}
