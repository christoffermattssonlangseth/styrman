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
        command_comparison: None,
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
            json!({"questions": [{"question": "Should I run git reset HEAD?",
                                  "options": [{"label": "git clean"}]}]}),
        )],
    )
    .await;

    let line = fetch(&d, &url, &token).await;
    assert_eq!(line.needs_you, 2);
    assert!(line.text.starts_with("2 things need you."), "{}", line.text);
    let oldest = line.oldest.expect("a request is open");
    assert_eq!(oldest.request.as_str(), "R1");
    assert_eq!(oldest.spoken, "Claude in repo wants to run a command.");

    // A question is announced, never read out: it can hold commands and code.
    d.call(Request::SetSharing {
        native: NativeSessionRef::new(AgentKind::Claude, "first"),
        shared: false,
    })
    .await;
    let spoken = fetch(&d, &url, &token).await.oldest.unwrap().spoken;
    assert_eq!(
        spoken,
        "Claude in repo has a question. Open Styrman to read it."
    );

    // No token, no status.
    let r = reqwest::get(format!("{}/v1/status-line", http_base(&url)))
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
}

async fn person(d: &Daemon, name: &str, role: &str) -> String {
    let r = d
        .call(Request::AddPerson {
            name: name.into(),
            role: role.into(),
        })
        .await;
    let Response::PersonAdded { person } = r else {
        panic!("{r:?}")
    };
    person.id
}

async fn phone_of(d: &Daemon, person: &str) -> (String, String) {
    let r = d
        .call(Request::CreatePairingFor {
            person: person.into(),
        })
        .await;
    let Response::Pairing { code, urls, .. } = r else {
        panic!("{r:?}")
    };
    let paired: styr_core::phone::PairResponse = pair(d, &http_base(&urls[0]), &code)
        .await
        .json()
        .await
        .unwrap();
    (urls[0].clone(), paired.token)
}

/// A shared Claude session in `cwd` with one open request.
async fn asking(d: &Daemon, native: &str, cwd: &std::path::Path, request: &str) -> SessionId {
    std::fs::create_dir_all(cwd).unwrap();
    let native = NativeSessionRef::new(AgentKind::Claude, native);
    let mut update = styr_core::ipc::SessionUpdate::for_native(native.clone());
    update.cwd = Some(cwd.into());
    d.call(Request::SetSharing {
        native,
        shared: true,
    })
    .await;
    let r = d
        .call(Request::Ingest {
            session: update,
            source: EventSource::Hook,
            events: vec![asks(request, "Bash", ToolKind::Execute, json!({}))],
        })
        .await;
    let Response::Ingested { session, .. } = r else {
        panic!("{r:?}")
    };
    session
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn team_phones_hear_their_workspaces_only_and_only_the_owner_the_lead() {
    let d = Daemon::start().await;
    let owner = person(&d, "Ana", "owner").await;
    let member = person(&d, "Mia", "member").await;
    let ours = d.paths.data_dir.join("harbour");
    let theirs = d.paths.data_dir.join("secret");

    // The older request is outside the member's workspace.
    asking(&d, "outside", &theirs, "R-secret").await;
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let inside = asking(&d, "inside", &ours, "R-ours").await;
    rusqlite::Connection::open(&d.paths.db)
        .unwrap()
        .execute(
            "UPDATE sessions SET role = 'lead' WHERE id = ?1",
            [inside.as_str()],
        )
        .unwrap();
    d.call(Request::AddWorkspace {
        path: ours,
        name: Some("Harbour".into()),
    })
    .await;
    d.call(Request::SetWorkspacePerson {
        workspace: "Harbour".into(),
        person: member.clone(),
        approver: false,
        remove: false,
    })
    .await;
    d.call(Request::SetTeamMode {
        mode: "team".into(),
    })
    .await;

    let (url, token) = phone_of(&d, &member).await;
    let line = fetch(&d, &url, &token).await;
    assert_eq!(line.needs_you, 1);
    let oldest = line.oldest.unwrap();
    assert_eq!(oldest.request.as_str(), "R-ours");
    assert!(!oldest.spoken.contains("secret"), "{}", oldest.spoken);
    assert_eq!(line.lead, None);

    let (url, token) = phone_of(&d, &owner).await;
    let line = fetch(&d, &url, &token).await;
    assert_eq!(line.needs_you, 2);
    assert_eq!(line.oldest.unwrap().request.as_str(), "R-secret");
    assert_eq!(line.lead, Some(inside));
}
