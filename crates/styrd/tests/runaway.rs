use axum::{Json, Router, routing::post};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::time::Duration;
use styr_core::adapter::RawHook;
use styr_core::event::{EventKind, Level};
use styr_core::ids::{AgentKind, SessionId};
use styr_core::ipc::{IpcError, Request, Response, forward_hook};
use styr_core::phone::PairResponse;
use styr_testkit::TestDaemon;
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};

fn hook(daemon: &TestDaemon, session: &str, event: &str, prompt: Option<&str>) {
    forward_hook(
        &daemon.client(),
        RawHook {
            agent: AgentKind::Claude,
            event: event.into(),
            payload: json!({
                "session_id": session,
                "cwd": daemon.paths.data_dir,
                "hook_event_name": event,
                "prompt": prompt,
                "stop_hook_active": false,
            }),
            launched_by_styr: true,
            agent_pid: None,
            launch_id: Some(format!("launch-{session}")),
            agent_version: None,
            hook_timeout_secs: None,
        },
    )
    .unwrap();
}

fn receive_prompt(daemon: &TestDaemon, session: &str, expected: &str) {
    let response = daemon
        .client()
        .call(&Request::AttachTerminal {
            launch_id: format!("launch-{session}"),
            agent: None,
            cwd: None,
            level: styr_core::ipc::WRAPPER_LEVEL,
        })
        .unwrap();
    let Response::TypePrompt { text } = response else {
        panic!("{response:?}")
    };
    assert!(text.contains(expected), "{text}");
    hook(daemon, session, "UserPromptSubmit", Some(&text));
    hook(daemon, session, "Stop", None);
}

fn send(
    daemon: &TestDaemon,
    sender: &str,
    target: &SessionId,
    ask: bool,
) -> Result<Response, IpcError> {
    let launch_id = format!("launch-{sender}");
    let text = "thanks".into();
    let request = if ask {
        Request::Ask {
            launch_id: Some(launch_id),
            to: target.to_string(),
            text,
            wait_secs: None,
            cmux_workspace: None,
            size: None,
            model: None,
            effort: None,
        }
    } else {
        Request::SendPeerPrompt {
            launch_id,
            session: target.clone(),
            text,
        }
    };
    daemon.client().call(&request)
}

fn assert_stopped(result: Result<Response, IpcError>) {
    let Err(IpcError::Remote(message)) = result else {
        panic!("{result:?}")
    };
    assert!(message.starts_with("stopped: "), "{message}");
    assert!(message.contains("have exchanged 8 messages with no person in between."));
    assert!(message.ends_with("Tell the user what you need and wait for them."));
}

fn warning_count(daemon: &TestDaemon, native: &str) -> usize {
    daemon.events(native).iter().filter(|event| matches!(
        &event.kind,
        EventKind::Notice { level: Level::Warning, text } if text.contains("Messaging paused")
    )).count()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn async_ping_pong_stops_and_warns_once_until_someone_replies() {
    let daemon = TestDaemon::start_as_owner();
    let (observed, mut deliveries) = tokio::sync::mpsc::unbounded_channel();
    let router = Router::new()
        .route(
            "/v1/register",
            post(|| async { Json(json!({"install_id": "install", "secret": "secret"})) }),
        )
        .route(
            "/v1/fcm",
            post(move |Json(body): Json<Value>| {
                let observed = observed.clone();
                async move {
                    if body["data"]["title"] == "Agent messaging paused" {
                        observed.send(body).unwrap();
                    }
                    Json(json!({"result": "sent"}))
                }
            }),
        );
    let relay = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay_url = format!("http://{}", relay.local_addr().unwrap());
    let relay_task = tokio::spawn(async move { axum::serve(relay, router).await.unwrap() });
    assert!(matches!(
        daemon
            .client()
            .call(&Request::PushRelay { url: relay_url })
            .unwrap(),
        Response::PushStatus {
            configured: true,
            ..
        }
    ));

    let Response::Pairing { code, urls, .. } =
        daemon.client().call(&Request::CreatePairing).unwrap()
    else {
        panic!("expected pairing details")
    };
    let base = urls[0].replace("ws://", "http://").replace("/v1/ws", "");
    let http = reqwest::Client::new();
    let phone: PairResponse = http
        .post(format!("{base}/v1/pair"))
        .json(&json!({"code": code, "device_name": "Fake phone"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let mut request = urls[0].as_str().into_client_request().unwrap();
    request.headers_mut().insert(
        "authorization",
        format!("Bearer {}", phone.token).parse().unwrap(),
    );
    let (mut ws, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    let _hello = ws.next().await.unwrap().unwrap();
    ws.send(Message::Text(
        json!({
            "type": "register_push", "platform": "fcm", "token": "fake-token", "env": "production"
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let status = daemon.client().call(&Request::PushStatus).unwrap();
            if matches!(status, Response::PushStatus { devices_with_token, .. } if !devices_with_token.is_empty()) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.unwrap();

    let [a, b, _] = ["alpha", "beta", "gamma"].map(|native| {
        hook(&daemon, native, "SessionStart", None);
        hook(&daemon, native, "UserPromptSubmit", Some("/styr"));
        hook(&daemon, native, "Stop", None);
        daemon.session_by_native(native).unwrap().id
    });
    let exchange = || {
        for _ in 0..4 {
            send(&daemon, "alpha", &b, true).unwrap();
            receive_prompt(&daemon, "beta", "thanks");
            send(&daemon, "beta", &a, false).unwrap();
            receive_prompt(&daemon, "alpha", "thanks");
        }
    };
    exchange();
    assert_stopped(send(&daemon, "alpha", &b, true));
    assert_stopped(send(&daemon, "beta", &a, false));

    let push = tokio::time::timeout(Duration::from_secs(5), deliveries.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(push["data"]["category"], "TURN_FAILED");
    assert!(
        push["data"]["body"]
            .as_str()
            .unwrap()
            .contains("paused until you reply in one of them")
    );
    assert_eq!(warning_count(&daemon, "alpha"), 1);
    assert_eq!(warning_count(&daemon, "beta"), 1);
    assert_eq!(warning_count(&daemon, "gamma"), 0);

    send(&daemon, "gamma", &a, false).unwrap();
    receive_prompt(&daemon, "alpha", "thanks");
    assert_stopped(send(&daemon, "alpha", &b, true));

    hook(
        &daemon,
        "alpha",
        "UserPromptSubmit",
        Some("human reply in alpha"),
    );
    hook(&daemon, "alpha", "Stop", None);
    exchange();
    assert_stopped(send(&daemon, "beta", &a, false));

    let push = tokio::time::timeout(Duration::from_secs(5), deliveries.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(push["data"]["session"], b.as_str());
    assert_eq!(warning_count(&daemon, "alpha"), 2);
    assert_eq!(warning_count(&daemon, "beta"), 2);

    http.post(format!("{base}/v1/prompt/{b}"))
        .bearer_auth(&phone.token)
        .json(&json!({"text": "human reply from the phone in beta"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    receive_prompt(&daemon, "beta", "human reply");
    send(&daemon, "alpha", &b, true).unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(200), deliveries.recv())
            .await
            .is_err()
    );
    ws.close(None).await.unwrap();
    relay_task.abort();
}
