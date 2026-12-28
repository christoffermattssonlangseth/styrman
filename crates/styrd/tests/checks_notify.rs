//! "Tell me when the checks finish": one push per verdict, with a fake push relay.

mod common;

use axum::{Json, Router, routing::post};
use common::{connect, paired_phone, recv, send};
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::time::Duration;
use styr_core::checks::{ChecksBrief, ChecksState};
use styr_core::event::EventKind;
use styr_core::ids::{AgentKind, NativeSessionRef};
use styr_core::ipc::{Request, Response};
use tokio::sync::mpsc;

fn verdict(run: &str) -> EventKind {
    EventKind::Checks {
        brief: ChecksBrief {
            run: run.into(),
            state: ChecksState::Passed,
            summary: "checks passed (Rust 1469, app 781)".into(),
            passed: Some(2250),
            failed: None,
            started_ms: 1,
            duration_ms: Some(1),
            inferred: false,
            failure: None,
            rehearsed: false,
            by_command: Some("styrman/main".into()),
        },
    }
}

async fn next_checks(pushes: &mut mpsc::UnboundedReceiver<Value>, wait: u64) -> Option<Value> {
    tokio::time::timeout(Duration::from_secs(wait), async {
        loop {
            let push = pushes.recv().await?;
            if push["category"] == "CHECKS" {
                return Some(push);
            }
        }
    })
    .await
    .ok()
    .flatten()
}

#[tokio::test]
async fn a_phone_hears_the_verdict_once_when_it_asked() {
    let (tx, mut pushes) = mpsc::unbounded_channel::<Value>();
    let relay = Router::new()
        .route(
            "/v1/register",
            post(|| async { Json(json!({"install_id": "i", "secret": "s"})) }),
        )
        .route(
            "/v1/push",
            post(move |Json(v): Json<Value>| {
                tx.send(v).unwrap();
                async { Json(json!({"result": "sent"})) }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, relay).await.unwrap() });

    let d = common::Daemon::start().await;
    assert!(matches!(
        d.call(Request::PushRelay { url }).await,
        Response::PushStatus { configured: true, .. }
    ));
    let (ws_url, token) = paired_phone(&d).await;
    let mut ws = connect(&ws_url, &token).await.unwrap();
    recv(&mut ws).await;
    send(
        &mut ws,
        json!({"type": "register_push", "token": "ab".repeat(32), "env": "production"}),
    )
    .await;
    d.ingest("plain", vec![EventKind::TurnStarted { turn: None }])
        .await;
    d.call(Request::SetSharing {
        native: NativeSessionRef::new(AgentKind::Claude, "plain"),
        shared: true,
    })
    .await;
    ws.close(None).await.unwrap();
    while let Some(Ok(_)) = ws.next().await {}
    drop(ws);

    // Not a Lead's run, and the phone never chose: nothing.
    d.ingest("plain", vec![verdict("one")]).await;
    assert_eq!(next_checks(&mut pushes, 1).await, None);

    let mut ws = connect(&ws_url, &token).await.unwrap();
    recv(&mut ws).await;
    send(
        &mut ws,
        json!({"type": "set_notifications", "on": true, "finished": true, "checks": "all"}),
    )
    .await;
    // Messages are handled in order: this answer means the setting is saved.
    send(&mut ws, json!({"type": "get_push_plan"})).await;
    while !matches!(recv(&mut ws).await, styr_core::phone::ServerMsg::PushPlan { .. }) {}
    ws.close(None).await.unwrap();
    while let Some(Ok(_)) = ws.next().await {}
    drop(ws);

    // The first run above used this session's push for these ten minutes, so
    // use another session.
    d.ingest("other", vec![EventKind::TurnStarted { turn: None }])
        .await;
    d.call(Request::SetSharing {
        native: NativeSessionRef::new(AgentKind::Claude, "other"),
        shared: true,
    })
    .await;
    d.ingest("other", vec![verdict("two")]).await;
    let push = next_checks(&mut pushes, 5).await.expect("the verdict");
    assert_eq!(
        push["body"],
        "styrman/main: checks passed (Rust 1469, app 781)"
    );
    d.ingest("other", vec![verdict("three")]).await;
    assert_eq!(next_checks(&mut pushes, 1).await, None, "rate limited");
    d.stop().await;
    server.abort();
}
