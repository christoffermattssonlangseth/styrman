//! A health score per app build: the app says which build it runs
//! (`app_health`), the daemon counts its connects and its drops in the
//! foreground, and the owner gets one push about a build that is clearly worse.
mod common;

use axum::{Json, Router, routing::post};
use common::*;
use serde_json::{Value, json};
use std::time::Duration;
use styr_core::event::now_ms;
use styr_core::ipc::{Request, Response};
use styr_core::phone::ServerMsg;
use styrd::daemon::build_health::{self, BuildScore, Verdict};
use tokio::sync::mpsc::UnboundedReceiver;

const BUILD: &str = "CCCCCCCC-0000-0000-0000-00000000000C";

fn health(foreground: bool) -> Value {
    json!({
        "type": "app_health",
        "build": {
            "version": "0.1.0", "number": "1", "uuids": [BUILD],
            "built": "2026-12-27T10:00:00Z", "platform": "iPhone"
        },
        "foreground": foreground,
        "launch": true,
        "heartbeat_misses": 1
    })
}

/// Connect and read the hello, which must offer build health.
async fn connect_app(ws_url: &str, token: &str) -> Ws {
    let mut ws = connect(ws_url, token).await.unwrap();
    assert!(matches!(
        recv(&mut ws).await,
        ServerMsg::Hello {
            build_health_supported: true,
            ..
        }
    ));
    ws
}

fn scores(daemon: &Daemon) -> Vec<BuildScore> {
    build_health::scores(&daemon.paths.data_dir, None, now_ms())
}

/// Wait until the build's score says what `done` wants.
async fn until(daemon: &Daemon, what: &str, done: impl Fn(&BuildScore) -> bool) -> BuildScore {
    for _ in 0..100 {
        if let Some(score) = scores(daemon).into_iter().find(|s| done(s)) {
            return score;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("{what}: {:?}", scores(daemon));
}

/// One connection that reports and then ends, in the foreground or not.
async fn visit(daemon: &Daemon, ws_url: &str, token: &str, foreground: bool, connects: u32) {
    let mut ws = connect_app(ws_url, token).await;
    send(&mut ws, health(foreground)).await;
    until(daemon, "the report is counted", |s| s.connects == connects).await;
    ws.close(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reporting_app_is_counted_by_build() {
    let daemon = Daemon::start().await;
    let (ws_url, token) = paired_phone(&daemon).await;

    // An app that says nothing about its build (an older one) is not counted.
    let mut old = connect_app(&ws_url, &token).await;
    old.close(None).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(scores(&daemon).is_empty());

    // In the foreground when the connection ends: a drop.
    visit(&daemon, &ws_url, &token, true, 1).await;
    let score = until(&daemon, "the drop is counted", |s| s.drops == 1).await;
    assert_eq!(
        (score.build.as_str(), score.app.as_str()),
        ("uuid-CCCCCCCC", "iPhone")
    );
    assert_eq!(
        (score.devices, score.launches, score.heartbeat_misses),
        (1, 1, 1)
    );
    assert_eq!(score.verdict, Verdict::NotEnoughData);

    // Back after 1.5 s, the app says: the drop just counted, not another. Then
    // gone to the background first: the end is not a drop.
    let mut ws = connect_app(&ws_url, &token).await;
    let mut back = health(false);
    back["reconnect_ms"] = json!(1500);
    send(&mut ws, back).await;
    until(&daemon, "the second connect", |s| s.connects == 2).await;
    ws.close(None).await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let score = scores(&daemon).remove(0);
    assert_eq!((score.connects, score.drops), (2, 1));
    assert_eq!((score.reconnects, score.reconnect_max_ms), (1, 1500));

    // A later report on the same connection changes the foreground only.
    let mut ws = connect_app(&ws_url, &token).await;
    send(&mut ws, health(false)).await;
    until(&daemon, "the third connect", |s| s.connects == 3).await;
    send(&mut ws, json!({"type": "app_health", "foreground": true})).await;
    // Answered in order: once this reply is here, the report before it was taken.
    send(&mut ws, json!({"type": "get_usage"})).await;
    while !matches!(recv(&mut ws).await, ServerMsg::Usage { .. }) {}
    ws.close(None).await.unwrap();
    let score = until(&daemon, "the second drop", |s| s.drops == 2).await;
    assert_eq!(score.connects, 3);
    assert_eq!(
        build_health::verdict(
            &daemon.paths.data_dir,
            None,
            "uuid-CCCCCCCC",
            None,
            now_ms()
        )
        .0
        .exit_code(),
        2
    );
    daemon.stop().await;
}

/// A daemon with a fake push relay.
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
    (daemon, pushes, relay)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_owner_is_told_once_about_a_build_that_keeps_dropping() {
    let (daemon, mut pushes, relay) = daemon_with_relay().await;
    let (ws_url, token) = paired_phone(&daemon).await;
    let mut ws = connect_app(&ws_url, &token).await;
    send(
        &mut ws,
        json!({"type": "register_push", "platform": "fcm", "token": "token", "env": "production"}),
    )
    .await;
    send(&mut ws, json!({"type": "get_usage"})).await;
    while !matches!(recv(&mut ws).await, ServerMsg::Usage { .. }) {}
    send(&mut ws, health(false)).await;
    until(&daemon, "the first connect", |s| s.connects == 1).await;
    ws.close(None).await.unwrap();

    // Two drops are not yet a verdict.
    for n in 1..=2 {
        visit(&daemon, &ws_url, &token, true, n + 1).await;
        until(&daemon, "a drop", |s| s.drops == n).await;
    }
    assert!(
        tokio::time::timeout(Duration::from_secs(1), pushes.recv())
            .await
            .is_err(),
        "no push before the build is clearly worse"
    );
    // The third within its first minutes is.
    visit(&daemon, &ws_url, &token, true, 4).await;
    let score = until(&daemon, "the third drop", |s| s.drops == 3).await;
    assert_eq!(score.verdict, Verdict::Worse, "{}", score.why);
    let push = tokio::time::timeout(Duration::from_secs(5), pushes.recv())
        .await
        .expect("push sent")
        .unwrap();
    assert_eq!(push["data"]["category"], "BUILD_HEALTH");
    assert!(push.to_string().contains("uuid-CCCCCCCC"), "{push}");
    assert_eq!(
        build_health::verdict(
            &daemon.paths.data_dir,
            None,
            "uuid-CCCCCCCC",
            Some("iPhone"),
            now_ms()
        )
        .0
        .exit_code(),
        1
    );

    // More drops of the same build: no second push.
    visit(&daemon, &ws_url, &token, true, 5).await;
    until(&daemon, "the fourth drop", |s| s.drops == 4).await;
    assert!(
        tokio::time::timeout(Duration::from_secs(2), pushes.recv())
            .await
            .is_err(),
        "one push per build"
    );
    daemon.stop().await;
    relay.abort();
}
