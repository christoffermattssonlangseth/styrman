//! Your own terminal over the phone API: open, type, read, resize, close; only for
//! the owner (and approvers when allowed); opening and closing are audited, typing
//! never is.

mod common;

use base64::{Engine, engine::general_purpose::STANDARD};
use common::*;
use serde_json::json;
use std::time::{Duration, Instant};
use styr_core::ipc::{Request, Response};
use styr_core::phone::{PairResponse, ServerMsg, ShellInfo};

/// The app's view of a terminal: whole screens and diffs fed to a vt100 parser.
struct Screen {
    parser: vt100::Parser,
    size: (u16, u16),
}

impl Screen {
    fn new() -> Self {
        Self {
            parser: vt100::Parser::new(nz(24), nz(80), 0),
            size: (80, 24),
        }
    }

    fn feed(&mut self, data: &str, full: bool, cols: u16, rows: u16) {
        if full {
            self.parser = vt100::Parser::new(nz(rows), nz(cols), 0);
            self.size = (cols, rows);
        }
        self.parser.process(&STANDARD.decode(data).unwrap());
    }

    fn text(&self) -> String {
        self.parser.screen().contents()
    }
}

fn nz(n: u16) -> std::num::NonZeroU16 {
    std::num::NonZeroU16::new(n).unwrap()
}

/// Feed frames of `shell` until `done` says so (10 s at most).
async fn until(ws: &mut Ws, shell: &str, screen: &mut Screen, done: impl Fn(&Screen) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done(screen) {
        assert!(
            Instant::now() < deadline,
            "gave up; screen:\n{}",
            screen.text()
        );
        match recv(ws).await {
            ServerMsg::ShellFrame {
                shell: id,
                data,
                full,
                cols,
                rows,
            } if id == shell => screen.feed(&data, full, cols, rows),
            ServerMsg::Error { message, .. } => panic!("{message}"),
            _ => {}
        }
    }
}

async fn open(ws: &mut Ws, cwd: &str) -> ShellInfo {
    send(
        ws,
        json!({"type": "open_shell", "cwd": cwd, "cols": 80, "rows": 24}),
    )
    .await;
    loop {
        match recv(ws).await {
            ServerMsg::ShellOpened { shell } => return shell,
            ServerMsg::Error { message, .. } => panic!("{message}"),
            _ => {}
        }
    }
}

fn input(text: &str) -> String {
    STANDARD.encode(text)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn open_type_read_resize_and_close_a_terminal() {
    let d = Daemon::start().await;
    let (url, token) = paired_phone(&d).await;
    let mut ws = connect(&url, &token).await.unwrap();
    match recv(&mut ws).await {
        ServerMsg::Hello {
            shell_supported, ..
        } => assert!(shell_supported, "the owner may open terminals"),
        other => panic!("{other:?}"),
    }
    let dir = tempfile::tempdir().unwrap();
    let folder = std::fs::canonicalize(dir.path()).unwrap();
    let shell = open(&mut ws, folder.to_str().unwrap()).await;
    assert_eq!(shell.cwd, folder.display().to_string());
    let mut screen = Screen::new();

    // Typed as `h''i`, so only the output reads "hi".
    send(
        &mut ws,
        json!({"type": "shell_input", "shell": shell.id, "data": input("echo h''i-there\r")}),
    )
    .await;
    until(&mut ws, &shell.id, &mut screen, |s| {
        s.text().contains("hi-there")
    })
    .await;

    send(
        &mut ws,
        json!({"type": "shell_resize", "shell": shell.id, "cols": 100, "rows": 30}),
    )
    .await;
    send(
        &mut ws,
        json!({"type": "shell_input", "shell": shell.id, "data": input("stty size\r")}),
    )
    .await;
    until(&mut ws, &shell.id, &mut screen, |s| {
        s.size == (100, 30) && s.text().contains("30 100")
    })
    .await;

    // A second connection lists it and gets the whole screen on attach.
    let mut other = connect(&url, &token).await.unwrap();
    send(&mut other, json!({"type": "list_shells"})).await;
    loop {
        if let ServerMsg::Shells { shells } = recv(&mut other).await {
            assert_eq!(shells, [shell.clone()]);
            break;
        }
    }
    send(
        &mut other,
        json!({"type": "attach_shell", "shell": shell.id}),
    )
    .await;
    let mut seen = Screen::new();
    until(&mut other, &shell.id, &mut seen, |s| {
        s.text().contains("hi-there")
    })
    .await;

    send(&mut ws, json!({"type": "close_shell", "shell": shell.id})).await;
    for socket in [&mut ws, &mut other] {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            assert!(Instant::now() < deadline, "no shell_closed");
            if let ServerMsg::ShellClosed { shell: id, .. } = recv(socket).await {
                assert_eq!(id, shell.id);
                break;
            }
        }
    }
    send(&mut ws, json!({"type": "list_shells"})).await;
    loop {
        if let ServerMsg::Shells { shells } = recv(&mut ws).await {
            assert!(shells.is_empty());
            break;
        }
    }

    // Opening and closing are in the audit log; what was typed is not.
    let Response::Audit { entries } = d
        .call(Request::Audit {
            since_ms: 0,
            limit: 50,
            person: None,
        })
        .await
    else {
        panic!()
    };
    let terminal: Vec<_> = entries
        .iter()
        .filter(|e| e.kind == styr_core::audit::AuditKind::Terminal)
        .map(|e| e.detail.as_str())
        .collect();
    assert_eq!(terminal.len(), 2, "{terminal:?}");
    assert!(terminal.iter().any(|d| d.starts_with("opened a terminal")));
    assert!(
        terminal
            .iter()
            .any(|d| d.starts_with("closed the terminal"))
    );
    assert!(
        !entries
            .iter()
            .any(|e| e.detail.contains("h''i") || e.detail.contains("stty")),
        "typing was logged: {entries:?}"
    );
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shell_exit_audits_reason_and_opening_device() {
    let d = Daemon::start().await;
    let (url, token) = paired_phone(&d).await;
    let mut ws = connect(&url, &token).await.unwrap();
    let shell = open(&mut ws, "~").await;
    send(
        &mut ws,
        json!({"type": "shell_input", "shell": shell.id, "data": input("exit 7\r")}),
    )
    .await;
    loop {
        if let ServerMsg::ShellClosed { shell: id, code } = recv(&mut ws).await {
            assert_eq!(id, shell.id);
            assert_eq!(code, Some(7));
            break;
        }
    }

    let Response::Audit { entries } = d
        .call(Request::Audit {
            since_ms: 0,
            limit: 50,
            person: None,
        })
        .await
    else {
        panic!()
    };
    let opened = entries
        .iter()
        .find(|entry| entry.detail.starts_with("opened a terminal"))
        .unwrap();
    let closed = entries
        .iter()
        .find(|entry| entry.detail.starts_with("closed the terminal"))
        .unwrap();
    assert!(opened.device_id.is_some());
    assert_eq!(opened.device_id, closed.device_id);
    assert!(closed.detail.contains("shell exited"));
    assert!(closed.detail.contains("exit status: 7"));
    d.stop().await;
}

async fn person(d: &Daemon, name: &str, role: &str) -> String {
    match d
        .call(Request::AddPerson {
            name: name.into(),
            role: role.into(),
        })
        .await
    {
        Response::PersonAdded { person } => person.id,
        other => panic!("{other:?}"),
    }
}

async fn phone_of(d: &Daemon, person: &str) -> (String, String) {
    let Response::Pairing { code, urls, .. } = d
        .call(Request::CreatePairingFor {
            person: person.into(),
        })
        .await
    else {
        panic!()
    };
    let paired: PairResponse = pair(d, &http_base(&urls[0]), &code)
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    (urls[0].clone(), paired.token)
}

/// Connects and reads the hello: whether this phone may open terminals.
async fn hello(url: &str, token: &str) -> (Ws, bool) {
    let mut ws = connect(url, token).await.unwrap();
    let ServerMsg::Hello {
        shell_supported, ..
    } = recv(&mut ws).await
    else {
        panic!()
    };
    assert!(matches!(recv(&mut ws).await, ServerMsg::Sessions { .. }));
    (ws, shell_supported)
}

async fn refused(ws: &mut Ws) {
    send(ws, json!({"type": "open_shell", "cols": 80, "rows": 24})).await;
    match recv(ws).await {
        ServerMsg::Error { message, .. } => {
            assert!(message.starts_with("Not allowed:"), "{message}")
        }
        other => panic!("opened for someone not allowed: {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_owner_may_open_a_terminal_in_team_mode() {
    let d = Daemon::start().await;
    let owner = person(&d, "Ana", "owner").await;
    let viewer = person(&d, "Vik", "viewer").await;
    let member = person(&d, "Mo", "member").await;
    let approver = person(&d, "Pat", "approver").await;
    assert!(matches!(
        d.call(Request::SetTeamMode {
            mode: "team".into()
        })
        .await,
        Response::TeamMode { .. }
    ));

    for who in [&viewer, &member, &approver] {
        let (url, token) = phone_of(&d, who).await;
        let (mut ws, may) = hello(&url, &token).await;
        assert!(!may, "{who} was offered a terminal");
        refused(&mut ws).await;
        send(&mut ws, json!({"type": "list_shells"})).await;
        assert!(matches!(recv(&mut ws).await, ServerMsg::Error { .. }));
    }

    // The owner may; their terminal is theirs alone.
    let (url, token) = phone_of(&d, &owner).await;
    let (mut owner_ws, may) = hello(&url, &token).await;
    assert!(may);
    let shell = open(&mut owner_ws, "~").await;

    // Approvers only once the owner allows it, and then not into the owner's terminal.
    assert_eq!(
        d.call(Request::TeamShell { allow: Some(true) }).await,
        Response::TeamShell { allow: true }
    );
    let (url, token) = phone_of(&d, &approver).await;
    let (mut ws, may) = hello(&url, &token).await;
    assert!(may);
    send(&mut ws, json!({"type": "list_shells"})).await;
    assert!(matches!(recv(&mut ws).await, ServerMsg::Shells { shells } if shells.is_empty()));
    send(
        &mut ws,
        json!({"type": "shell_input", "shell": shell.id, "data": input("echo nope\r")}),
    )
    .await;
    assert!(matches!(recv(&mut ws).await, ServerMsg::Error { .. }));
    // Viewers never.
    let (url, token) = phone_of(&d, &viewer).await;
    let (mut ws, may) = hello(&url, &token).await;
    assert!(!may);
    refused(&mut ws).await;

    send(
        &mut owner_ws,
        json!({"type": "close_shell", "shell": shell.id}),
    )
    .await;
    d.stop().await;
}
