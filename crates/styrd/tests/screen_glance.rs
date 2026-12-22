//! A screen glance, with a script standing in for `screencapture` and `sips`
//! (tests never picture the real screen).

mod common;

use common::*;
use serde_json::json;
use std::os::unix::fs::PermissionsExt;
use styr_core::audit::AuditKind;
use styr_core::ipc::{Request, Response};
use styr_core::phone::{PairResponse, ServerMsg};
use styrd::screen_glance::CaptureTools;

fn script(dir: &std::path::Path, name: &str, body: &str) -> std::path::PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// The capture writes "picture" to its last argument; scaling adds " scaled".
fn tools(dir: &std::path::Path) -> CaptureTools {
    CaptureTools {
        capture: script(dir, "capture", r#"for f; do :; done; printf picture > "$f""#),
        scale: script(dir, "scale", r#"for f; do :; done; printf ' scaled' >> "$f""#),
        allowed: || true,
    }
}

async fn glance(ws: &mut Ws, id: &str) -> (bool, Option<String>, Option<String>) {
    send(ws, json!({"type":"request_screen_glance","request_id":id})).await;
    loop {
        if let ServerMsg::ScreenGlance {
            request_id,
            ok,
            image,
            error,
        } = recv(ws).await
        {
            assert_eq!(request_id, id);
            return (ok, image, error);
        }
    }
}

async fn fetch(url: &str, token: &str, image: &str) -> reqwest::Response {
    reqwest::Client::new()
        .get(format!("{}/v1/file/screen-glance/{image}", http_base(url)))
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
}

fn temp_entries(d: &Daemon) -> usize {
    std::fs::read_dir(d.paths.data_dir.join("tmp")).map_or(0, |e| e.count())
}

#[tokio::test]
async fn the_owner_gets_one_picture_and_nothing_is_kept() {
    let bin = tempfile::tempdir().unwrap();
    let d = Daemon::start_with_capture(tools(bin.path())).await;
    let (url, token) = paired_phone(&d).await;
    let (_, other) = paired_phone(&d).await;
    let mut ws = connect(&url, &token).await.unwrap();

    let (ok, image, error) = glance(&mut ws, "g1").await;
    assert!(ok, "{error:?}");
    let image = image.unwrap();
    assert_eq!(temp_entries(&d), 0);

    // Another device can't take it.
    assert_eq!(fetch(&url, &other, &image).await.status(), 404);
    let got = fetch(&url, &token, &image).await;
    assert_eq!(got.status(), 200);
    assert_eq!(got.headers()["content-type"], "image/jpeg");
    assert_eq!(got.headers()["cache-control"], "no-store");
    assert_eq!(got.bytes().await.unwrap().as_ref(), b"picture scaled");
    assert_eq!(fetch(&url, &token, &image).await.status(), 404);

    // At most one per five seconds per device.
    let (ok, image, error) = glance(&mut ws, "g2").await;
    assert!(!ok);
    assert_eq!(image, None);
    assert!(error.unwrap().contains("Wait a few seconds"));

    let Response::Audit { entries } = d
        .call(Request::Audit {
            since_ms: 0,
            limit: 50,
            person: None,
        })
        .await
    else {
        panic!("missing audit log");
    };
    assert!(entries.iter().any(|e| e.kind == AuditKind::ScreenGlance));
    d.stop().await;
}

#[tokio::test]
async fn a_failed_or_empty_capture_says_so_and_leaves_no_file() {
    let bin = tempfile::tempdir().unwrap();
    for (name, body) in [
        ("fails", r#"for f; do :; done; printf half > "$f"; exit 1"#),
        ("empty", "exit 0"),
    ] {
        let mut tools = tools(bin.path());
        tools.capture = script(bin.path(), name, body);
        let d = Daemon::start_with_capture(tools).await;
        let (url, token) = paired_phone(&d).await;
        let mut ws = connect(&url, &token).await.unwrap();
        let (ok, image, error) = glance(&mut ws, "g").await;
        assert!(!ok && image.is_none(), "{name}");
        assert!(error.unwrap().contains("Couldn't capture"), "{name}");
        assert_eq!(temp_entries(&d), 0, "{name}");
        d.stop().await;
    }
}

#[tokio::test]
async fn without_screen_recording_nothing_is_captured() {
    let bin = tempfile::tempdir().unwrap();
    let mut tools = tools(bin.path());
    tools.allowed = || false;
    let d = Daemon::start_with_capture(tools).await;
    let (url, token) = paired_phone(&d).await;
    let mut ws = connect(&url, &token).await.unwrap();
    let (ok, _, error) = glance(&mut ws, "g").await;
    assert!(!ok);
    assert!(error.unwrap().starts_with("Allow Screen Recording for styrd"));
    d.stop().await;
}

#[tokio::test]
async fn a_team_member_is_refused() {
    let bin = tempfile::tempdir().unwrap();
    let d = Daemon::start_with_capture(tools(bin.path())).await;
    d.call(Request::AddPerson {
        name: "Owner".into(),
        role: "owner".into(),
    })
    .await;
    let Response::PersonAdded { person } = d
        .call(Request::AddPerson {
            name: "Member".into(),
            role: "member".into(),
        })
        .await
    else {
        panic!("no person");
    };
    d.call(Request::SetTeamMode {
        mode: "team".into(),
    })
    .await;
    let Response::Pairing { code, urls, .. } = d
        .call(Request::CreatePairingFor {
            person: person.id.clone(),
        })
        .await
    else {
        panic!("no pairing");
    };
    let paired: PairResponse = pair(&d, &http_base(&urls[0]), &code)
        .await
        .json()
        .await
        .unwrap();
    let mut ws = connect(&urls[0], &paired.token).await.unwrap();
    let (ok, image, error) = glance(&mut ws, "g").await;
    assert!(!ok && image.is_none());
    assert!(error.unwrap().starts_with("Not allowed:"));
    assert_eq!(fetch(&urls[0], &paired.token, "x").await.status(), 403);
    assert_eq!(temp_entries(&d), 0);
    d.stop().await;
}
