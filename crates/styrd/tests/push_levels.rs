//! Push levels and bundling over the phone protocol, with a fake push relay.

mod common;

use axum::{Json, Router, routing::post};
use common::{Ws, connect, paired_phone, recv, send};
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::time::Duration;
use styr_core::event::EventKind;
use styr_core::ids::{AgentKind, NativeSessionRef};
use styr_core::ipc::{Request, Response};
use styr_core::phone::{PushLevel, ServerMsg};
use tokio::sync::mpsc;

async fn plan(ws: &mut Ws, message: Value) -> (usize, Vec<String>, Option<i64>) {
    send(ws, message).await;
    loop {
        match recv(ws).await {
            ServerMsg::PushPlan {
                levels,
                times,
                bundle_until_ms,
            } => {
                assert!(levels.values().all(|l| *l == PushLevel::RoundUp));
                return (levels.len(), times, bundle_until_ms);
            }
            ServerMsg::Error { message, .. } => panic!("{message}"),
            _ => {}
        }
    }
}

#[tokio::test]
async fn a_phone_sets_levels_and_gets_one_push() {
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
        Response::PushStatus {
            configured: true,
            ..
        }
    ));
    let (ws_url, token) = paired_phone(&d).await;
    let mut ws = connect(&ws_url, &token).await.unwrap();
    assert!(matches!(
        recv(&mut ws).await,
        ServerMsg::Hello {
            push_levels_supported: true,
            ..
        }
    ));
    send(
        &mut ws,
        json!({"type": "register_push", "token": "ab".repeat(32), "env": "production"}),
    )
    .await;

    let nothing = plan(&mut ws, json!({"type": "get_push_plan"})).await;
    assert_eq!(nothing, (0, vec![], None), "as before until asked");
    let set = plan(
        &mut ws,
        json!({"type": "set_push_levels", "times": ["18:00", "9:00"],
               "levels": {"jobs": "round_up", "someday": "never", "tasks": "now"}}),
    )
    .await;
    assert_eq!(set, (1, vec!["09:00".into(), "18:00".into()], None));
    send(
        &mut ws,
        json!({"type": "set_push_levels", "levels": {}, "times": ["noon"]}),
    )
    .await;
    while !matches!(recv(&mut ws).await, ServerMsg::Error { .. }) {}

    let (_, _, until) = plan(&mut ws, json!({"type": "bundle_finishes", "minutes": 30})).await;
    let left = until.unwrap() - styr_core::event::now_ms();
    assert!((25 * 60_000..=30 * 60_000).contains(&left), "{left}");

    let (_, _, until) = plan(&mut ws, json!({"type": "bundle_finishes", "minutes": 0})).await;
    assert_eq!(until, None);

    // Shared while the app is closed: held, and sent once it no longer waits for a time.
    plan(
        &mut ws,
        json!({"type": "set_push_levels", "times": ["09:00"], "levels": {"shared": "round_up"}}),
    )
    .await;
    ws.close(None).await.unwrap();
    while let Some(Ok(_)) = ws.next().await {}
    drop(ws);
    d.ingest("walk", vec![EventKind::TurnStarted { turn: None }])
        .await;
    d.call(Request::SetSharing {
        native: NativeSessionRef::new(AgentKind::Claude, "walk"),
        shared: true,
    })
    .await;
    assert!(
        tokio::time::timeout(Duration::from_secs(1), pushes.recv())
            .await
            .is_err()
    );
    let mut ws = connect(&ws_url, &token).await.unwrap();
    plan(&mut ws, json!({"type": "set_push_levels"})).await;
    let push = tokio::time::timeout(Duration::from_secs(5), pushes.recv())
        .await
        .expect("the round-up")
        .unwrap();
    assert_eq!(push["category"], "ROUNDUP");
    assert_eq!(push["body"], "1 new session");
    drop(ws);
    d.stop().await;
    server.abort();
}
