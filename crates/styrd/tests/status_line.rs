//! `GET /v1/status-line`, what Siri is told: only shared sessions, the oldest open
//! request, and never the command it asks to run.

mod common;
use common::*;
use serde_json::{Value, json};
use styr_core::event::*;
use styr_core::ids::*;
use styr_core::ipc::{Request, Response};
use styr_core::status_line::StatusLine;

fn asks(request: &str, name: &str, kind: ToolKind, input: Value) -> EventKind {
    EventKind::PermissionRequested {
        request: RequestId::from(request),
        call: None,
        tool: ToolInfo {
            name: name.into(),
            kind,
            title: "rm -rf build".into(),
            input,
            locations: Default::default(),
        },
        reason: None,
        options: vec![],
        expires_at_ms: None,
        decided_by: None,
    }
}

async fn fetch(d: &Daemon, url: &str, token: &str) -> StatusLine {
    let r = reqwest::Client::new()
        .get(format!("{}/v1/status-line", http_base(url)))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200, "{:?}", d.paths.socket);
    r.json().await.unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_line_reads_the_oldest_request_of_shared_sessions() {
    let d = Daemon::start().await;
    let (url, token) = paired_phone(&d).await;

    let empty = fetch(&d, &url, &token).await;
    assert_eq!(empty.text, "Nothing needs you. Nothing is moving or ready.");
    assert!(empty.oldest.is_none() && empty.lead.is_none());

    for native in ["first", "second"] {
        let r = d
            .call(Request::SetSharing {
                native: NativeSessionRef::new(AgentKind::Claude, native),
                shared: true,
            })
            .await;
        assert!(!matches!(r, Response::Error { .. }), "{r:?}");
    }
    let secret = json!({"command": "rm -rf build"});
    // Not shared: it must not be counted or read.
    d.ingest(
        "hidden",
        vec![asks("R0", "Bash", ToolKind::Execute, secret.clone())],
    )
    .await;
    d.ingest("first", vec![asks("R1", "Bash", ToolKind::Execute, secret)])
        .await;
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    d.ingest(
        "second",
        vec![asks(
            "R2",
            "AskUserQuestion",
            ToolKind::Other,
            json!({"questions": [{"question": "Which one?", "options": [{"label": "A"}]}]}),
        )],
    )
    .await;

    let line = fetch(&d, &url, &token).await;
    assert_eq!(line.needs_you, 2);
    assert!(line.text.starts_with("2 things need you."), "{}", line.text);
    let oldest = line.oldest.expect("a request is open");
    assert_eq!(oldest.request.as_str(), "R1");
    assert_eq!(oldest.spoken, "Claude in repo wants to run a command.");

    // No token, no status.
    let r = reqwest::get(format!("{}/v1/status-line", http_base(&url)))
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
}
