mod common;

use axum::{Json, Router, http::HeaderMap, routing::post};
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use styr_core::event::{EventKind, EventSource, ToolInfo, ToolKind, TurnEndReason};
use styr_core::ids::{AgentKind, NativeSessionRef};
use styr_core::ipc::{Request, Response, SessionUpdate};
use styr_core::phone::{PairResponse, ServerMsg};
use styr_testkit::TestDaemon;
use styrd::daemon::slack::{CONFIG_FILE, Config};
use tokio::sync::mpsc;
use tokio::time::{Instant, sleep, sleep_until, timeout};

const TOKEN: &str = "xoxb-fake-slack-token";
const CHANNEL: &str = "CSTYRTEST";

fn call(daemon: &TestDaemon, request: Request) -> Response {
    daemon.client().call(&request).unwrap()
}

fn ingest(daemon: &TestDaemon, native: &str, event: EventKind) {
    let response = call(
        daemon,
        Request::Ingest {
            session: SessionUpdate {
                native: Some(NativeSessionRef::new(AgentKind::Claude, native)),
                cwd: Some("/work/slack-test".into()),
                ..Default::default()
            },
            source: EventSource::Hook,
            events: vec![event],
        },
    );
    assert!(
        matches!(response, Response::Ingested { .. }),
        "{response:?}"
    );
}

fn share(daemon: &TestDaemon, native: &str) {
    call(
        daemon,
        Request::SetSharing {
            native: NativeSessionRef::new(AgentKind::Claude, native),
            shared: true,
        },
    );
}

fn permission(id: &str, name: &str, title: &str, input: Value) -> EventKind {
    EventKind::PermissionRequested {
        request: id.into(),
        call: None,
        tool: ToolInfo {
            name: name.into(),
            kind: ToolKind::Execute,
            title: title.into(),
            input,
            locations: vec![],
        },
        reason: None,
        options: vec![],
        expires_at_ms: None,
        decided_by: None,
        command_comparison: None,
    }
}

fn ended(reason: TurnEndReason) -> EventKind {
    EventKind::TurnEnded {
        turn: None,
        reason,
        last_message: Some("Finished <!here> & ready.".into()),
    }
}

async fn take(deliveries: &mut mpsc::UnboundedReceiver<Value>, wait: Duration) -> Value {
    timeout(wait, deliveries.recv())
        .await
        .expect("notification did not arrive")
        .expect("fake server stopped")
}

async fn quiet(deliveries: &mut mpsc::UnboundedReceiver<Value>) {
    assert!(
        timeout(Duration::from_millis(350), deliveries.recv())
            .await
            .is_err(),
        "unexpected Slack notification"
    );
}

#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl Write for Logs {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().write(bytes)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn slack_notifications_and_phone_push_are_independent() {
    let home = tempfile::tempdir().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    // This integration binary has one test. Configure the environment before
    // starting the runtimes and their daemon/server threads.
    unsafe {
        std::env::set_var("HOME", home.path());
        std::env::set_var("STYR_HOME", home.path().join(".styrman"));
        std::env::set_var("STYR_SLACK_API", format!("{base}/api"));
    }
    let logs = Logs::default();
    let writer = logs.clone();
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .with_writer(move || writer.clone())
        .try_init()
        .unwrap();

    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let (slack_tx, mut slack_rx) = mpsc::unbounded_channel();
            let (relay_tx, mut relay_rx) = mpsc::unbounded_channel();
            let server = Router::new()
                .route(
                    "/api/chat.postMessage",
                    post(move |headers: HeaderMap, Json(body): Json<Value>| {
                        let slack_tx = slack_tx.clone();
                        async move {
                            assert_eq!(headers["authorization"], format!("Bearer {TOKEN}"));
                            assert_eq!(body["channel"], CHANNEL);
                            let text = body["text"].as_str().unwrap();
                            let result = if text.contains("Stopped with an error") {
                                json!({"ok": false, "error": TOKEN})
                            } else if body.get("thread_ts").is_some() {
                                json!({"ok": true, "ts": "123.457"})
                            } else {
                                json!({"ok": true, "ts": "123.456"})
                            };
                            slack_tx.send(body).unwrap();
                            Json(result)
                        }
                    }),
                )
                .route(
                    "/v1/register",
                    post(|| async { Json(json!({"install_id": "test", "secret": "secret"})) }),
                )
                .route(
                    "/v1/push",
                    post(move |Json(body): Json<Value>| {
                        let relay_tx = relay_tx.clone();
                        async move {
                            relay_tx.send(body).unwrap();
                            Json(json!({"result": "sent"}))
                        }
                    }),
                );
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });

            let mut daemon = TestDaemon::start_as_owner_with_adapters(vec![]);
            let (code, ws_url) = timeout(Duration::from_secs(10), async {
                loop {
                    if let Ok(Response::Pairing { code, urls, .. }) =
                        daemon.client().call(&Request::CreatePairing)
                        && let Some(url) = urls.into_iter().next()
                    {
                        break (code, url);
                    }
                    sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("phone API did not become ready");
            let dir = &daemon.paths.data_dir;
            let file = dir.join(CONFIG_FILE);
            let mut config = Config {
                token: TOKEN.into(),
                channel: CHANNEL.into(),
                app_token: None,
                allow: vec![],
                details: false,
                finished: false,
            };
            let push_status = call(&daemon, Request::PushStatus);
            assert!(matches!(
                push_status,
                Response::PushStatus {
                    configured: false,
                    ..
                }
            ));

            share(&daemon, "main");
            share(&daemon, "quiet");
            share(&daemon, "replies");
            ingest(&daemon, "main", ended(TurnEndReason::Failed));
            quiet(&mut slack_rx).await;

            let paired: PairResponse = reqwest::Client::new()
                .post(format!("{}/v1/pair", common::http_base(&ws_url)))
                .json(&json!({"code": code, "device_name": "Test phone"}))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            let mut ws = common::connect(&ws_url, &paired.token).await.unwrap();
            assert!(matches!(
                common::recv(&mut ws).await,
                ServerMsg::Hello { .. }
            ));
            let ServerMsg::Sessions { sessions } = common::recv(&mut ws).await else {
                panic!("expected sessions");
            };
            let replies = sessions
                .into_iter()
                .find(|s| s.native_id == "replies")
                .unwrap()
                .id;

            config.write(dir).unwrap();
            assert_eq!(
                std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
                0o600
            );
            let turn_started = Instant::now();
            ingest(&daemon, "main", EventKind::TurnStarted { turn: None });
            ingest(&daemon, "quiet", EventKind::TurnStarted { turn: None });
            ingest(
                &daemon,
                "main",
                permission("p1", "Bash", "private command title", json!({})),
            );
            let permission_wait = styrd::push::PERMISSION_PUSH_DELAY + Duration::from_secs(5);
            let first = take(&mut slack_rx, permission_wait).await;
            assert_eq!(first["text"], "*Claude · slack-test*\nNeeds your approval");
            assert!(first.get("thread_ts").is_none());

            config.details = true;
            config.write(dir).unwrap();
            ingest(
                &daemon,
                "main",
                permission(
                    "p2",
                    "AskUserQuestion",
                    "Choose",
                    json!({"questions": [{"question": "Can <!channel> use <this> & that?"}]}),
                ),
            );
            let second = take(&mut slack_rx, permission_wait).await;
            assert_eq!(second["thread_ts"], "123.456");
            assert_eq!(
                second["text"],
                "*Claude · slack-test*\nAsks you: Can &lt;!channel&gt; use &lt;this&gt; &amp; that?"
            );

            sleep_until(turn_started + styrd::push::MIN_TURN_FOR_PUSH + Duration::from_secs(1))
                .await;
            ingest(&daemon, "quiet", ended(TurnEndReason::EndTurn));
            quiet(&mut slack_rx).await;
            config.finished = true;
            config.write(dir).unwrap();
            ingest(&daemon, "main", ended(TurnEndReason::EndTurn));
            let finished = take(&mut slack_rx, Duration::from_secs(5)).await;
            assert_eq!(finished["thread_ts"], "123.456");
            assert_eq!(
                finished["text"],
                "*Claude · slack-test*\nFinished &lt;!here&gt; &amp; ready."
            );

            assert!(matches!(
                call(&daemon, Request::PushRelay { url: base }),
                Response::PushStatus {
                    configured: true,
                    ..
                }
            ));
            common::send(
                &mut ws,
                json!({
                    "type": "register_push", "token": "ab".repeat(32), "env": "production"
                }),
            )
            .await;
            common::send(&mut ws, json!({"type": "get_usage"})).await;
            while !matches!(common::recv(&mut ws).await, ServerMsg::Usage { .. }) {}
            common::send(
                &mut ws,
                json!({"type": "set_notify_replies", "session": replies, "on": true}),
            )
            .await;
            timeout(Duration::from_secs(5), async {
                loop {
                    if matches!(
                        common::recv(&mut ws).await,
                        ServerMsg::SessionUpdated { session } if session.id == replies && session.notify_replies
                    ) {
                        break;
                    }
                }
            })
            .await
            .expect("phone got the updated reply notification setting");
            ingest(&daemon, "replies", EventKind::TurnStarted { turn: None });
            sleep(Duration::from_secs(1)).await;
            ingest(&daemon, "replies", ended(TurnEndReason::EndTurn));
            let relay = take(&mut relay_rx, Duration::from_secs(5)).await;
            assert_eq!(relay["session"], replies.as_str());
            assert_eq!(relay["category"], "TURN");
            assert_eq!(relay["collapse_id"], format!("turn-{replies}"));
            assert_eq!(relay["body"], "Finished, waiting for you");
            quiet(&mut slack_rx).await;

            common::send(
                &mut ws,
                json!({"type": "set_notifications", "on": true, "finished": false}),
            )
            .await;
            common::send(&mut ws, json!({"type": "get_usage"})).await;
            while !matches!(common::recv(&mut ws).await, ServerMsg::Usage { .. }) {}
            ingest(&daemon, "replies", EventKind::TurnStarted { turn: None });
            ingest(&daemon, "replies", ended(TurnEndReason::EndTurn));
            assert!(
                timeout(Duration::from_millis(350), relay_rx.recv())
                    .await
                    .is_err()
            );

            common::send(
                &mut ws,
                json!({"type": "set_notifications", "on": true, "finished": true}),
            )
            .await;
            common::send(&mut ws, json!({"type": "get_usage"})).await;
            while !matches!(common::recv(&mut ws).await, ServerMsg::Usage { .. }) {}
            ws.close(None).await.unwrap();
            timeout(Duration::from_secs(5), async {
                while let Some(Ok(message)) = ws.next().await {
                    if message.is_close() {
                        break;
                    }
                }
            })
            .await
            .expect("phone connection did not close");
            drop(ws);

            ingest(&daemon, "quiet", EventKind::TurnStarted { turn: None });
            sleep(Duration::from_secs(1)).await;
            ingest(&daemon, "quiet", ended(TurnEndReason::EndTurn));
            ingest(&daemon, "replies", ended(TurnEndReason::Interrupted));
            assert!(
                timeout(Duration::from_millis(350), relay_rx.recv())
                    .await
                    .is_err()
            );

            ingest(&daemon, "main", ended(TurnEndReason::Failed));
            let rejected = take(&mut slack_rx, Duration::from_secs(5)).await;
            assert_eq!(rejected["thread_ts"], "123.456");
            let relay = take(&mut relay_rx, Duration::from_secs(5)).await;
            assert_eq!(relay["category"], "TURN_FAILED");
            assert_eq!(relay["body"], "Stopped with an error");
            timeout(Duration::from_secs(5), async {
                loop {
                    let output = String::from_utf8_lossy(&logs.0.lock().unwrap()).into_owned();
                    assert!(!output.contains(TOKEN));
                    if output.contains("Slack rejected chat.postMessage (ok: false)") {
                        break;
                    }
                    sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("Slack rejection was not logged");

            std::fs::remove_file(file).unwrap();
            ingest(&daemon, "main", ended(TurnEndReason::Failed));
            take(&mut relay_rx, Duration::from_secs(5)).await;
            quiet(&mut slack_rx).await;
            daemon.shutdown();
            server.abort();
        });
}
