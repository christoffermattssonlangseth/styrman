//! A connected app is spared the approval push only while it says it shows the
//! request (`request_shown`); apps that never say so are left as before.
mod common;

use axum::{Json, Router, routing::post};
use common::*;
use futures_util::StreamExt;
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

/// A daemon with a fake push relay and a shared session.
async fn daemon_with_relay() -> (
    Daemon,
    UnboundedReceiver<Value>,
    tokio::task::JoinHandle<()>,
) {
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
                    // A provider that doesn't answer: the daemon gives up after 15 s.
                    if body["token"]
                        .as_str()
                        .is_some_and(|t| t.starts_with("slow"))
                    {
                        tokio::time::sleep(Duration::from_secs(60)).await;
                    }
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
    (daemon, pushes, relay)
}

/// Connect a paired phone; returns the session it sees.
async fn connect_phone(ws_url: &str, token: &str, reports_shown: bool) -> (Ws, SessionId) {
    let mut request = ws_url.into_client_request().unwrap();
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
    (ws, session)
}

async fn register_push(ws: &mut Ws, push_token: &str) {
    send(
        ws,
        json!({
            "type": "register_push", "platform": "fcm", "token": push_token, "env": "production"
        }),
    )
    .await;
    send(ws, json!({"type": "get_usage"})).await;
    while !matches!(recv(ws).await, ServerMsg::Usage { .. }) {}
}

async fn ask(daemon: &Daemon) {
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
                new_command_tokens: None,
            }],
        )
        .await;
}

/// One connected phone with a push token, and an approval that has just been asked for.
async fn waiting_approval(reports_shown: bool) -> Setup {
    let (daemon, pushes, relay) = daemon_with_relay().await;
    let (ws_url, token) = paired_phone(&daemon).await;
    let (mut ws, session) = connect_phone(&ws_url, &token, reports_shown).await;
    register_push(&mut ws, "token").await;
    ask(&daemon).await;
    Setup {
        daemon,
        ws,
        session,
        pushes,
        relay,
    }
}

/// A paired phone that has a push token and is not connected.
async fn offline_phone(daemon: &Daemon, push_token: &str) -> (String, String) {
    let (ws_url, token) = paired_phone(daemon).await;
    let (mut ws, _) = connect_phone(&ws_url, &token, true).await;
    register_push(&mut ws, push_token).await;
    ws.close(None).await.unwrap();
    // Let the daemon see it go.
    while tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .is_ok_and(|m| m.is_some_and(|m| m.is_ok()))
    {}
    tokio::time::sleep(Duration::from_millis(500)).await;
    (ws_url, token)
}

const MARGIN: Duration = Duration::from_secs(4);

impl Setup {
    async fn no_push(&mut self) {
        let wait = PERMISSION_PUSH_DELAY + REQUEST_SHOWN_WAIT + MARGIN;
        assert!(
            tokio::time::timeout(wait, self.pushes.recv())
                .await
                .is_err(),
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

/// Two silent providers hold the first round for 30 s; the connected phone's
/// fallback doesn't wait for them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slow_first_pushes_do_not_delay_the_fallback() {
    let (daemon, mut pushes, relay) = daemon_with_relay().await;
    offline_phone(&daemon, "slow-1").await;
    offline_phone(&daemon, "slow-2").await;
    let (ws_url, token) = paired_phone(&daemon).await;
    let (mut ws, _) = connect_phone(&ws_url, &token, true).await;
    register_push(&mut ws, "stalled").await;
    ask(&daemon).await;
    let limit = PERMISSION_PUSH_DELAY + REQUEST_SHOWN_WAIT + Duration::from_secs(8);
    let push = tokio::time::timeout(limit, pushes.recv())
        .await
        .expect("fallback while the first round is still waiting")
        .unwrap();
    assert_eq!(push["token"], "stalled");
    drop(ws);
    daemon.stop().await;
    relay.abort();
}

/// A phone that connects while the first round is under way still gets its push.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_phone_connecting_during_the_first_round_is_not_dropped() {
    let (daemon, mut pushes, relay) = daemon_with_relay().await;
    offline_phone(&daemon, "slow-1").await;
    let (ws_url, token) = offline_phone(&daemon, "late").await;
    ask(&daemon).await;
    tokio::time::sleep(PERMISSION_PUSH_DELAY + Duration::from_secs(3)).await;
    let (ws, _) = connect_phone(&ws_url, &token, true).await;
    let push = tokio::time::timeout(Duration::from_secs(25), pushes.recv())
        .await
        .expect("push sent")
        .unwrap();
    assert_eq!(push["token"], "late");
    drop(ws);
    daemon.stop().await;
    relay.abort();
}

/// Losing the socket while the app has its time to show the request loses nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_phone_disconnecting_before_the_fallback_still_gets_it() {
    let mut s = waiting_approval(true).await;
    tokio::time::sleep(PERMISSION_PUSH_DELAY + Duration::from_secs(3)).await;
    s.ws.close(None).await.unwrap();
    let push = tokio::time::timeout(REQUEST_SHOWN_WAIT + MARGIN, s.pushes.recv())
        .await
        .expect("push sent")
        .unwrap();
    assert_eq!(push["token"], "token");
    s.stop().await;
}

async fn add_person(daemon: &Daemon, name: &str, role: &str) -> String {
    let response = daemon
        .call(Request::AddPerson {
            name: name.into(),
            role: role.into(),
        })
        .await;
    let Response::PersonAdded { person } = response else {
        panic!("{response:?}")
    };
    person.id
}

async fn pair_person(daemon: &Daemon, person: &str) -> (String, String) {
    let response = daemon
        .call(Request::CreatePairingFor {
            person: person.into(),
        })
        .await;
    let Response::Pairing { code, urls, .. } = response else {
        panic!("{response:?}")
    };
    let paired: styr_core::phone::PairResponse = pair(daemon, &http_base(&urls[0]), &code)
        .await
        .json()
        .await
        .unwrap();
    (urls[0].clone(), paired.token)
}

/// A viewer sees the request but may not answer it: their app showing it must
/// not silence the alert to the approver whose app stalled.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_viewer_showing_the_request_does_not_stop_the_approvers_push() {
    let (daemon, mut pushes, relay) = daemon_with_relay().await;
    let repo = tempfile::tempdir().unwrap();
    daemon
        .call(Request::Ingest {
            session: styr_core::ipc::SessionUpdate {
                native: Some(NativeSessionRef::new(AgentKind::Claude, "s1")),
                cwd: Some(repo.path().to_path_buf()),
                ..Default::default()
            },
            source: EventSource::Hook,
            events: vec![EventKind::Notice {
                level: Level::Info,
                text: "work".into(),
            }],
        })
        .await;
    assert_eq!(
        daemon
            .call(Request::AddWorkspace {
                path: repo.path().to_path_buf(),
                name: Some("review".into()),
            })
            .await,
        Response::Ok
    );
    let approver = add_person(&daemon, "Approver", "owner").await;
    let viewer = add_person(&daemon, "Viewer", "viewer").await;
    for (person, is_approver) in [(&approver, true), (&viewer, false)] {
        assert_eq!(
            daemon
                .call(Request::SetWorkspacePerson {
                    workspace: "review".into(),
                    person: person.clone(),
                    approver: is_approver,
                    remove: false,
                })
                .await,
            Response::Ok
        );
    }
    daemon
        .call(Request::SetTeamMode {
            mode: "team".into(),
        })
        .await;

    let (url, token) = pair_person(&daemon, &approver).await;
    let (mut stalled, session) = connect_phone(&url, &token, true).await;
    register_push(&mut stalled, "approver").await;
    let (url, token) = pair_person(&daemon, &viewer).await;
    let (mut watching, _) = connect_phone(&url, &token, true).await;
    ask(&daemon).await;
    send(
        &mut watching,
        json!({"type": "request_shown", "session": session, "id": "r-1"}),
    )
    .await;
    let limit = PERMISSION_PUSH_DELAY + REQUEST_SHOWN_WAIT + MARGIN;
    let push = tokio::time::timeout(limit, pushes.recv())
        .await
        .expect("push sent")
        .unwrap();
    assert_eq!(push["token"], "approver");
    drop((stalled, watching));
    daemon.stop().await;
    relay.abort();
}
