//! A connected app is spared the approval push only while it says it shows the
//! request (`request_shown`); apps that never say so are left as before.
mod common;

use axum::{Json, Router, routing::post};
use common::*;
use serde_json::{Value, json};
use std::time::Duration;
use styr_core::event::*;
use styr_core::ids::*;
use styr_core::ipc::{Request, Response};
use styr_core::phone::{REQUEST_SHOWN_HEADER, ServerMsg};
use styrd::push::{PERMISSION_PUSH_DELAY, REQUEST_SHOWN_WAIT};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

struct Setup {
    daemon: Daemon,
    ws: Ws,
    session: SessionId,
    pushes: UnboundedReceiver<Value>,
    relay: tokio::task::JoinHandle<()>,
}

/// A daemon with a fake push relay, one connected phone with a push token, and
/// an approval that has just been asked for.
async fn waiting_approval(reports_shown: bool) -> Setup {
    let (observed, pushes) = tokio::sync::mpsc::unbounded_channel();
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
                    let _ = observed.send(body);
                    Json(json!({"result": "sent"}))
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let relay = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let daemon = Daemon::start().await;
    assert!(matches!(
        daemon.call(Request::PushRelay { url }).await,
        Response::PushStatus {
            configured: true,
            ..
        }
    ));
    daemon
        .call(Request::SetSharing {
            native: NativeSessionRef::new(AgentKind::Claude, "s1"),
            shared: true,
        })
        .await;
    let (ws_url, token) = paired_phone(&daemon).await;
    let mut request = ws_url.as_str().into_client_request().unwrap();
    request
        .headers_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    if reports_shown {
        request
            .headers_mut()
            .insert(REQUEST_SHOWN_HEADER, "1".parse().unwrap());
    }
    let (mut ws, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    assert!(matches!(
        recv(&mut ws).await,
        ServerMsg::Hello {
            request_shown_supported: true,
            ..
        }
    ));
    let ServerMsg::Sessions { sessions } = recv(&mut ws).await else {
        panic!("expected sessions")
    };
    let session = sessions[0].id.clone();
    send(&mut ws, json!({
        "type": "register_push", "platform": "fcm", "token": "token", "env": "production"
    }))
    .await;
    send(&mut ws, json!({"type": "get_usage"})).await;
    while !matches!(recv(&mut ws).await, ServerMsg::Usage { .. }) {}

    daemon
        .ingest(
            "s1",
            vec![EventKind::PermissionRequested {
                request: RequestId::from("r-1"),
                call: None,
                reason: None,
                options: vec![],
                expires_at_ms: None,
                tool: ToolInfo {
                    name: "Bash".into(),
                    kind: ToolKind::Execute,
                    title: "ls".into(),
                    input: json!({"command": "ls"}),
                    locations: vec![],
                },
                decided_by: None,
            }],
        )
        .await;
    Setup {
        daemon,
        ws,
        session,
        pushes,
        relay,
    }
}

const MARGIN: Duration = Duration::from_secs(4);

impl Setup {
    async fn no_push(&mut self) {
        let wait = PERMISSION_PUSH_DELAY + REQUEST_SHOWN_WAIT + MARGIN;
        assert!(
            tokio::time::timeout(wait, self.pushes.recv()).await.is_err(),
            "unexpected push"
        );
    }

    async fn stop(self) {
        drop(self.ws);
        self.daemon.stop().await;
        self.relay.abort();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_connected_app_that_never_shows_the_request_gets_the_push() {
    let mut s = waiting_approval(true).await;
    let early = PERMISSION_PUSH_DELAY + REQUEST_SHOWN_WAIT - Duration::from_secs(2);
    assert!(
        tokio::time::timeout(early, s.pushes.recv()).await.is_err(),
        "the app has its time to show it first"
    );
    let push = tokio::time::timeout(MARGIN + MARGIN, s.pushes.recv())
        .await
        .expect("push sent")
        .unwrap();
    assert_eq!(push["data"]["category"], "PERMISSION");
    s.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shown_request_is_not_pushed() {
    let mut s = waiting_approval(true).await;
    let session = s.session.to_string();
    send(
        &mut s.ws,
        json!({"type": "request_shown", "session": session, "id": "r-1"}),
    )
    .await;
    s.no_push().await;
    s.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_app_that_cannot_report_is_left_as_before() {
    let mut s = waiting_approval(false).await;
    s.no_push().await;
    s.stop().await;
}
