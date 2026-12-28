//! Styrman for other apps (docs/apps.md): pairing with a one-time code and PKCE,
//! the app token's scope (and what it is refused), resume by seq, approvals and
//! questions answered by the app, and a revoke that cuts its socket and transfers.
//!
//! Every test points HOME at the same scratch home (set once, before any daemon
//! starts): app folders must be inside home. No test sends a `start` that could
//! launch an agent; starts are only checked where they are refused. Allowed starts go
//! through a fake launcher in `apps.rs`'s own tests.

mod common;
use common::*;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use styr_core::adapter::RawHook;
use styr_core::app_api::{AppEventKind, AppServerMsg};
use styr_core::event::*;
use styr_core::ids::*;
use styr_core::ipc::{Client, Request, Response, SessionUpdate};
use styr_core::phone::ServerMsg;
use styr_testkit::app::{FakeApp, pair, pkce};

/// The scratch home: `Lunta Agent` and `other` are git checkouts, `plain` isn't.
fn home() -> &'static Path {
    static HOME: OnceLock<PathBuf> = OnceLock::new();
    HOME.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap().keep();
        let home = std::fs::canonicalize(dir).unwrap().join("home");
        for dir in ["Lunta Agent/sub", "other", "plain", "../outside"] {
            std::fs::create_dir_all(home.join(dir)).unwrap();
        }
        for repo in ["Lunta Agent", "other", "../outside"] {
            let git = std::process::Command::new("git")
                .args(["init", "-q"])
                .current_dir(home.join(repo))
                .status();
            assert!(git.unwrap().success());
        }
        // SAFETY: set once, before this binary's first daemon starts.
        unsafe { std::env::set_var("HOME", &home) };
        home
    })
}

fn lunta() -> PathBuf {
    home().join("Lunta Agent")
}

async fn daemon() -> Daemon {
    home();
    Daemon::start().await
}

fn hook(session: &str, cwd: &Path, event: &str, extra: Value) -> RawHook {
    let mut payload = json!({"session_id": session, "cwd": cwd, "hook_event_name": event});
    payload
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    RawHook {
        agent: AgentKind::Claude,
        event: event.into(),
        payload,
        launched_by_styr: false,
        agent_pid: None,
        launch_id: None,
        agent_version: None,
        hook_timeout_secs: None,
    }
}

/// A shared Claude session `native` in `cwd`; returns its id.
async fn shared_session(d: &Daemon, native: &str, cwd: &Path) -> SessionId {
    d.call(Request::Hook {
        hook: hook(native, cwd, "SessionStart", json!({"source": "startup"})),
    })
    .await;
    d.call(Request::Hook {
        hook: hook(native, cwd, "UserPromptSubmit", json!({"prompt": "/styr"})),
    })
    .await;
    let Response::Sessions { sessions } = d.call(Request::ListSessions { include_unshared: true }).await
    else {
        panic!("sessions")
    };
    sessions
        .into_iter()
        .find(|s| s.native_id == native)
        .map(|s| s.id)
        .expect("session")
}

async fn ingest(d: &Daemon, native: &str, cwd: &Path, events: Vec<EventKind>) {
    d.call(Request::Ingest {
        session: SessionUpdate {
            native: Some(NativeSessionRef::new(AgentKind::Claude, native)),
            cwd: Some(cwd.into()),
            ..Default::default()
        },
        source: EventSource::Hook,
        events,
    })
    .await;
}

fn spawn_hook(d: &Daemon, h: RawHook) -> tokio::task::JoinHandle<Option<Value>> {
    let c = Client::new(&d.paths.socket).with_timeout(None);
    tokio::task::spawn_blocking(move || {
        styr_core::ipc::forward_hook(&c, h)
            .expect("hook call")
            .stdout
    })
}

/// The HTTP base of the daemon's loopback listener.
async fn base(d: &Daemon) -> String {
    let (_, _, urls) = d.pairing().await;
    http_base(&urls[0])
}

/// A code from the owner's terminal (`styr pair --app`), as the CLI asks for it.
async fn cli_code(d: &Daemon, dir: &str, challenge: Option<&str>) -> Response {
    d.call(Request::CreateAppPairing {
        app: "lunta".into(),
        dir: dir.into(),
        challenge: challenge.map(str::to_owned),
    })
    .await
}

/// A paired, connected app (CLI code, no verifier).
async fn app(d: &Daemon) -> (FakeApp, styr_core::app_api::AppPairResponse) {
    let Response::AppPairing { code, .. } = cli_code(d, "~/Lunta Agent", None).await else {
        panic!("app pairing")
    };
    FakeApp::paired(&base(d).await, &code, None).await
}

/// A subscribe's history: its events, then `subscribed`'s last seq.
async fn history(app: &mut FakeApp) -> (Vec<styr_core::app_api::AppEvent>, u64) {
    let mut seen = vec![];
    loop {
        match app.next().await.unwrap() {
            AppServerMsg::Event { event } => seen.push(event),
            AppServerMsg::Subscribed { last_seq, .. } => return (seen, last_seq),
            AppServerMsg::Session { .. } => {}
            other => panic!("{other:?}"),
        }
    }
}

async fn phone(d: &Daemon) -> (Ws, String) {
    let (url, token) = paired_phone(d).await;
    let ws = connect(&url, &token).await.unwrap();
    (ws, token)
}

/// The phone's reply to `approve_app_pairing`: the code message or the error.
async fn phone_approve(ws: &mut Ws, app: &str, dir: &str, challenge: &str, callback: &str) -> ServerMsg {
    send(
        ws,
        json!({"type": "approve_app_pairing", "app": app, "dir": dir, "challenge": challenge, "callback": callback}),
    )
    .await;
    loop {
        match recv(ws).await {
            m @ ServerMsg::AppPairingCode { .. } => return m,
            m @ ServerMsg::Error { .. } => return m,
            _ => {}
        }
    }
}

/// The phone's reply to `deny_app_pairing`: the refusal or the error.
async fn phone_deny(ws: &mut Ws, app: &str, dir: &str, challenge: &str, callback: Option<&str>) -> ServerMsg {
    let mut msg = json!({"type": "deny_app_pairing", "app": app, "dir": dir, "challenge": challenge});
    if let Some(callback) = callback {
        msg["callback"] = json!(callback);
    }
    send(ws, msg).await;
    loop {
        match recv(ws).await {
            m @ ServerMsg::AppPairingRefused { .. } => return m,
            m @ ServerMsg::Error { .. } => return m,
            _ => {}
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_pairing_reaches_the_app_through_its_callback() {
    let d = daemon().await;
    let (mut ws, _) = phone(&d).await;
    let (_, challenge) = pkce("refused-verifier");
    let callback = "lunta://styrman-paired";

    // The owner refuses: the app gets the same callback as an approval, with error=refused.
    let reply = phone_deny(&mut ws, "lunta", "~/Lunta Agent", &challenge, Some(callback)).await;
    let ServerMsg::AppPairingRefused { app, callback_url } = reply else {
        panic!("expected a refusal, got {reply:?}")
    };
    assert_eq!(app, "lunta");
    assert_eq!(callback_url, "lunta://styrman-paired?error=refused");

    // The callback is optional, as on approval; the refusal is the same.
    let reply = phone_deny(&mut ws, "lunta", "~/Lunta Agent", &challenge, None).await;
    assert!(
        matches!(&reply, ServerMsg::AppPairingRefused { callback_url, .. } if callback_url == "lunta://styrman-paired?error=refused"),
        "{reply:?}"
    );

    // A refusal the daemon can't match is an error with the app-pairing id, as on approval.
    for (app, cb, challenge) in [
        ("evil", callback, challenge.as_str()),
        ("lunta", "evil://steal", challenge.as_str()),
        ("lunta", callback, "not-a-challenge"),
    ] {
        let reply = phone_deny(&mut ws, app, "~/Lunta Agent", challenge, Some(cb)).await;
        assert!(
            matches!(&reply, ServerMsg::Error { id: Some(id), .. } if id == "app-pairing"),
            "{app} {cb}: {reply:?}"
        );
    }

    // A refusal makes no code: a later approval of the same request still works.
    let reply = phone_approve(&mut ws, "lunta", "~/Lunta Agent", &challenge, callback).await;
    assert!(matches!(reply, ServerMsg::AppPairingCode { .. }), "{reply:?}");
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pairing_with_pkce_and_its_refusals() {
    let d = daemon().await;
    let base = base(&d).await;
    let (mut ws, _) = phone(&d).await;
    let (verifier, challenge) = pkce("lunta-verifier");
    let callback = "lunta://styrman-paired";

    // The owner allows it on the phone: a code bound to the canonical folder.
    let ServerMsg::AppPairingCode {
        code,
        dir,
        dir_display,
        callback_url,
        mac_url,
        app,
        ..
    } = phone_approve(&mut ws, "lunta", "~/Lunta Agent", &challenge, callback).await
    else {
        panic!("expected a code")
    };
    assert_eq!(app, "lunta");
    assert_eq!(Path::new(&dir), lunta());
    assert_eq!(dir_display, "~/Lunta Agent");
    assert!(mac_url.starts_with("http://"), "{mac_url}");
    assert!(
        callback_url.starts_with(&format!("{callback}?code={code}&mac=")),
        "{callback_url}"
    );
    assert!(callback_url.contains("&dir=%2F"), "{callback_url}");
    assert!(callback_url.ends_with("Lunta%20Agent"), "{callback_url}");

    // A wrong verifier fails and uses the code up.
    let (wrong, _) = pkce("someone-else");
    assert_eq!(pair(&base, &code, Some(&wrong)).await.0, 403);
    assert_eq!(pair(&base, &code, Some(&verifier)).await.0, 403, "used up");

    // Without the verifier: refused too.
    let ServerMsg::AppPairingCode { code, .. } =
        phone_approve(&mut ws, "lunta", "~/Lunta Agent", &challenge, callback).await
    else {
        panic!()
    };
    assert_eq!(pair(&base, &code, None).await.0, 403);

    // The right verifier: a token, once.
    let ServerMsg::AppPairingCode { code, .. } =
        phone_approve(&mut ws, "lunta", "~/Lunta Agent", &challenge, callback).await
    else {
        panic!()
    };
    let (status, body) = pair(&base, &code, Some(&verifier)).await;
    assert_eq!(status, 200, "{body}");
    // The wire shape of the pairing reply.
    let keys: Vec<&str> = body.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(keys, ["agents", "api", "app", "dir", "id", "token"], "{body}");
    assert_eq!(body["api"], 1);
    assert_eq!(body["app"], "lunta");
    assert_eq!(body["agents"], json!(["claude", "codex"]));
    assert_eq!(Path::new(body["dir"].as_str().unwrap()), lunta());
    assert!(body["token"].as_str().unwrap().starts_with("sa1."));
    assert_eq!(pair(&base, &code, Some(&verifier)).await.0, 403, "reused");
    assert_eq!(pair(&base, "WRONGWRONG", Some(&verifier)).await.0, 403);

    // Bad folders, apps and callbacks are refused before any code exists.
    let outside = home().parent().unwrap().join("outside");
    for (app, dir, cb) in [
        ("lunta", "~", callback),
        ("lunta", "~/", callback),
        ("lunta", "~root/Lunta Agent", callback),
        ("lunta", "Lunta Agent", callback),
        ("lunta", outside.to_str().unwrap(), callback),
        ("lunta", "~/plain", callback),
        ("lunta", "~/missing", callback),
        ("evil", "~/Lunta Agent", callback),
        ("lunta", "~/Lunta Agent", "evil://steal"),
    ] {
        let reply = phone_approve(&mut ws, app, dir, &challenge, cb).await;
        assert!(
            matches!(&reply, ServerMsg::Error { id: Some(id), .. } if id == "app-pairing"),
            "{app} {dir} {cb}: {reply:?}"
        );
    }
    let reply = phone_approve(&mut ws, "lunta", "~/Lunta Agent", "not-a-challenge", callback).await;
    assert!(matches!(reply, ServerMsg::Error { .. }), "{reply:?}");

    // The CLI fallback: with a challenge it needs the verifier, without none.
    let Response::AppPairing { code, dir, dir_display, .. } =
        cli_code(&d, lunta().to_str().unwrap(), Some(&challenge)).await
    else {
        panic!()
    };
    assert_eq!(Path::new(&dir), lunta());
    assert_eq!(dir_display, "~/Lunta Agent");
    assert_eq!(pair(&base, &code, None).await.0, 403);
    let Response::AppPairing { code, .. } = cli_code(&d, "~/Lunta Agent", None).await else {
        panic!()
    };
    assert_eq!(pair(&base, &code, None).await.0, 200);
    for dir in ["~", "~nobody/x", "/tmp", "~/plain"] {
        let c = Client::new(&d.paths.socket);
        let req = Request::CreateAppPairing { app: "lunta".into(), dir: dir.into(), challenge: None };
        let r = tokio::task::spawn_blocking(move || c.call(&req)).await.unwrap();
        assert!(
            matches!(r, Err(_) | Ok(Response::Error { .. })),
            "{dir}: {r:?}"
        );
    }
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_token_reaches_only_its_folder() {
    let d = daemon().await;
    let base = base(&d).await;
    let mine = shared_session(&d, "lunta-1", &lunta()).await;
    let other = shared_session(&d, "other-1", &home().join("other")).await;
    let (mut app, paired) = app(&d).await;

    app.send(json!({"type": "hello", "api": 1})).await;
    let AppServerMsg::Hello { api, features, dir, agents, .. } = app.next().await.unwrap() else {
        panic!("hello")
    };
    assert_eq!(api, 1);
    assert!(features.iter().any(|f| f == "subscribe"));
    assert_eq!(Path::new(&dir), lunta());
    assert_eq!(agents, [AgentKind::Claude, AgentKind::Codex]);

    app.send(json!({"type": "list"})).await;
    let AppServerMsg::Sessions { sessions } = app.next().await.unwrap() else {
        panic!("sessions")
    };
    assert_eq!(sessions.iter().map(|s| &s.id).collect::<Vec<_>>(), [&mine]);

    // Everything aimed at another folder's session is refused, and audited.
    let denied = |m: &AppServerMsg| matches!(m, AppServerMsg::Error { code, .. } if code == "denied");
    for msg in [
        json!({"type": "subscribe", "session": other}),
        json!({"type": "send", "session": other, "text": "hi"}),
        json!({"type": "stop", "session": other}),
        json!({"type": "subscribe", "session": "01NOSUCHSESSION"}),
        json!({"type": "answer", "session": other, "request": "R1", "decision": "allow"}),
        // Agents it may not run (never starts anything here).
        json!({"type": "start", "agent": "antigravity", "prompt": "hi"}),
    ] {
        app.send(msg.clone()).await;
        let reply = app.next().await.unwrap();
        assert!(denied(&reply), "{msg}: {reply:?}");
    }
    app.send(json!({"type": "answer", "request": "R1", "decision": "allow"})).await;
    let reply = app.next().await.unwrap();
    assert!(matches!(&reply, AppServerMsg::Error { code, .. } if code == "not_found"), "{reply:?}");
    // Unknown messages say so; the socket stays open.
    app.send(json!({"type": "create_token"})).await;
    let reply = app.next().await.unwrap();
    assert!(matches!(&reply, AppServerMsg::Error { code, .. } if code == "bad_request"), "{reply:?}");

    let Response::Audit { entries } = d.call(Request::Audit { since_ms: 0, limit: 200, person: None }).await
    else {
        panic!("audit")
    };
    let via: Vec<_> = entries
        .iter()
        .filter(|e| e.detail.starts_with("via Lunta:"))
        .collect();
    assert!(via.len() >= 6, "{via:?}");
    assert!(via.iter().all(|e| e.device_id.as_deref() == Some(&*format!("app:{}", paired.id))));

    // The app token opens no phone route, and a phone token no app route.
    let c = reqwest::Client::new();
    let token = &paired.token;
    for path in ["/v1/files", "/v1/live", &format!("/v1/file/{mine}/x.png")] {
        let r = c.get(format!("{base}{path}")).bearer_auth(token).send().await.unwrap();
        assert_eq!(r.status(), 401, "{path}");
    }
    let (url, phone_token) = paired_phone(&d).await;
    assert!(connect(&url, token).await.is_err(), "app token on /v1/ws");
    assert!(FakeApp::connect(&base, &phone_token).await.is_err(), "phone token on /v1/app/ws");
    let r = c
        .get(format!("{base}/v1/app/file/{other}/x.png"))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403, "another folder's files");

    // Uploads go to Styrman's data folder and come back by name only.
    let r: Value = c
        .post(format!("{base}/v1/app/upload?name=paper.pdf"))
        .bearer_auth(token)
        .body("%PDF-1.4")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let upload = r["upload"].as_str().unwrap();
    assert!(upload.ends_with("paper.pdf") && !upload.contains('/'), "{r}");
    app.send(json!({"type": "send", "session": other, "text": "x", "attachments": [{"upload": upload}]}))
        .await;
    assert!(denied(&app.next().await.unwrap()));

    // Messages are rate-limited per token: a second socket brings no second budget.
    let mut second = FakeApp::connect(&base, token).await.unwrap();
    let mut limited = 0;
    for app in [&mut app, &mut second] {
        for _ in 0..40 {
            app.send(json!({"type": "list"})).await;
        }
        for _ in 0..40 {
            if matches!(app.next().await.unwrap(), AppServerMsg::Error { code, .. } if code == "rate_limited") {
                limited += 1;
            }
        }
    }
    assert!(limited >= 35, "{limited}");
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resume_by_seq_and_live_events() {
    let d = daemon().await;
    let session = shared_session(&d, "lunta-2", &lunta()).await;
    let msg = |id: &str, text: &str| EventKind::AssistantMessage {
        message: MessageId::from(id),
        text: text.into(),
        mode: TextMode::Final,
    };
    ingest(&d, "lunta-2", &lunta(), vec![
        msg("m1", "first"),
        EventKind::TurnEnded { turn: None, reason: TurnEndReason::EndTurn, last_message: Some("first".into()) },
    ])
    .await;
    let (mut app, _) = app(&d).await;

    app.send(json!({"type": "subscribe", "session": session})).await;
    let (all, last) = history(&mut app).await;
    assert!(all.iter().any(|e| matches!(&e.kind, AppEventKind::Message { role, text, .. } if role == "assistant" && text == "first")), "{all:?}");
    assert!(matches!(all.last().unwrap().kind, AppEventKind::TurnEnd { .. }), "{all:?}");
    assert_eq!(all.last().unwrap().seq, last);
    assert!(all.windows(2).all(|w| w[0].seq < w[1].seq));

    // Resume after the one before last: only the turn end again.
    app.send(json!({"type": "subscribe", "session": session, "after_seq": last - 1})).await;
    let (again, same) = history(&mut app).await;
    assert_eq!(same, last);
    assert_eq!(again.len(), 1, "{again:?}");
    assert_eq!(again[0].seq, last);

    // Live: the next event follows with the next seq.
    ingest(&d, "lunta-2", &lunta(), vec![msg("m2", "live")]).await;
    let AppServerMsg::Event { event } = app.until(|m| matches!(m, AppServerMsg::Event { .. })).await else {
        unreachable!()
    };
    assert_eq!(event.seq, last + 1);
    assert!(matches!(&event.kind, AppEventKind::Message { text, .. } if text == "live"));

    // The wire shape of an app event.
    ingest(&d, "lunta-2", &lunta(), vec![
        EventKind::TurnEnded { turn: None, reason: TurnEndReason::Interrupted, last_message: None },
    ])
    .await;
    let raw = loop {
        let raw = app.next_json().await;
        if raw["type"] == "event" {
            break raw;
        }
    };
    assert_eq!(
        raw,
        json!({"type": "event", "session": session, "seq": last + 2, "at_ms": raw["at_ms"],
               "kind": "turn_end", "reason": "interrupted"})
    );
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn approvals_and_questions_answered_by_the_app() {
    let d = daemon().await;
    let session = shared_session(&d, "lunta-3", &lunta()).await;
    // The phone still sees every approval.
    let (mut ws, _) = phone(&d).await;
    send(&mut ws, json!({"type": "subscribe", "session": session, "since_seq": 0})).await;
    let (mut app, _) = app(&d).await;
    app.send(json!({"type": "subscribe", "session": session})).await;
    app.until(|m| matches!(m, AppServerMsg::Subscribed { .. })).await;

    let ask = |d: &Daemon| {
        spawn_hook(
            d,
            hook("lunta-3", &lunta(), "PermissionRequest",
                 json!({"tool_name": "Bash", "tool_input": {"command": "cargo test"}})),
        )
    };
    let approval = |m: &AppServerMsg| matches!(m, AppServerMsg::Event { event } if matches!(event.kind, AppEventKind::Approval { .. }));

    // Allow.
    let pending = ask(&d);
    let AppServerMsg::Event { event } = app.until(approval).await else { unreachable!() };
    let AppEventKind::Approval { request, title, detail, choices } = event.kind else { unreachable!() };
    assert!(!title.is_empty());
    assert_eq!(detail.as_deref(), Some("cargo test"));
    assert_eq!(
        choices.iter().map(|c| c.decision).collect::<Vec<_>>(),
        [styr_core::app_api::AppDecision::Allow, styr_core::app_api::AppDecision::Deny]
    );
    loop {
        if let ServerMsg::Event { event } = recv(&mut ws).await
            && matches!(&event.kind, EventKind::PermissionRequested { request: r, .. } if *r == request)
        {
            break;
        }
    }
    app.send(json!({"type": "answer", "request": request, "decision": "allow", "id": "a1"})).await;
    let reply = app.until(|m| matches!(m, AppServerMsg::Answered { .. } | AppServerMsg::Error { .. })).await;
    assert!(matches!(&reply, AppServerMsg::Answered { id: Some(id), .. } if id == "a1"), "{reply:?}");
    let out = pending.await.unwrap().expect("hook reply");
    assert_eq!(out["hookSpecificOutput"]["decision"]["behavior"], "allow", "{out}");
    let resolved = app
        .until(|m| matches!(m, AppServerMsg::Event { event } if matches!(event.kind, AppEventKind::Resolved { .. })))
        .await;
    assert!(matches!(resolved, AppServerMsg::Event { event } if matches!(&event.kind, AppEventKind::Resolved { outcome, .. } if outcome == "allow")));

    // Deny.
    let pending = ask(&d);
    let AppServerMsg::Event { event } = app.until(approval).await else { unreachable!() };
    let AppEventKind::Approval { request, .. } = event.kind else { unreachable!() };
    app.send(json!({"type": "answer", "request": request, "decision": "deny"})).await;
    app.until(|m| matches!(m, AppServerMsg::Answered { .. })).await;
    let out = pending.await.unwrap().expect("hook reply");
    assert_eq!(out["hookSpecificOutput"]["decision"]["behavior"], "deny", "{out}");

    // A question, answered with a label.
    let input = json!({"questions": [{"question": "Which paper?", "header": "Paper", "multiSelect": false,
        "options": [{"label": "Smith 2020", "description": ""}, {"label": "Lee 2021", "description": ""}]}]});
    let pending = spawn_hook(
        &d,
        hook("lunta-3", &lunta(), "PermissionRequest", json!({"tool_name": "AskUserQuestion", "tool_input": input})),
    );
    let AppServerMsg::Event { event } = app
        .until(|m| matches!(m, AppServerMsg::Event { event } if matches!(event.kind, AppEventKind::Question { .. })))
        .await
    else {
        unreachable!()
    };
    let AppEventKind::Question { request, questions, .. } = event.kind else { unreachable!() };
    assert_eq!(questions[0]["question"], "Which paper?");
    // Allow without answers is refused; with them it goes through.
    app.send(json!({"type": "answer", "request": request, "decision": "allow"})).await;
    let reply = app.until(|m| matches!(m, AppServerMsg::Answered { .. } | AppServerMsg::Error { .. })).await;
    assert!(matches!(&reply, AppServerMsg::Error { code, .. } if code == "bad_request"), "{reply:?}");
    app.send(json!({"type": "answer", "request": request, "decision": "allow",
                    "answers": {"Which paper?": "Lee 2021"}}))
        .await;
    let reply = app.until(|m| matches!(m, AppServerMsg::Answered { .. } | AppServerMsg::Error { .. })).await;
    assert!(matches!(reply, AppServerMsg::Answered { .. }), "{reply:?}");
    let out = pending.await.unwrap().expect("hook reply");
    assert!(out.to_string().contains("Lee 2021"), "{out}");
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn devices_list_and_revoke_cut_the_socket() {
    let d = daemon().await;
    let base = base(&d).await;
    let (mut app, paired) = app(&d).await;
    app.send(json!({"type": "hello", "api": 1})).await;
    app.next().await.unwrap();

    let Response::Devices { devices } = d.call(Request::ListDevices).await else {
        panic!("devices")
    };
    let entry = devices.iter().find(|x| x.id == paired.id).expect("listed");
    assert_eq!(entry.name, "Lunta (app) · ~/Lunta Agent");
    assert!(!entry.revoked);

    assert!(matches!(d.call(Request::RevokeDevice { id: paired.id.clone() }).await, Response::Ok));
    assert!(app.closed().await, "revoke closes the socket");
    assert!(FakeApp::connect(&base, &paired.token).await.is_err(), "and the token is dead");
    let Response::Devices { devices } = d.call(Request::ListDevices).await else {
        panic!("devices")
    };
    assert!(devices.iter().find(|x| x.id == paired.id).unwrap().revoked);
    d.stop().await;
}

/// The phone's next `apps` list, or the error it got instead.
async fn apps(ws: &mut Ws, msg: Value) -> Result<Vec<styr_core::phone::PairedApp>, String> {
    send(ws, msg).await;
    loop {
        match recv(ws).await {
            ServerMsg::Apps { apps } => return Ok(apps),
            ServerMsg::Error { id: Some(id), message } if id == "apps" => return Err(message),
            _ => {}
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_owner_lists_and_revokes_apps_from_the_phone() {
    let d = daemon().await;
    let (mut ws, _) = phone(&d).await;
    let (mut app, paired) = app(&d).await;
    let listed = apps(&mut ws, json!({"type": "list_apps"})).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!((&*listed[0].id, &*listed[0].name), (&*paired.id, "Lunta (app) · ~/Lunta Agent"));
    let revoke = json!({"type": "revoke_app", "id": paired.id});
    assert_eq!(apps(&mut ws, revoke.clone()).await.unwrap(), []);
    assert!(app.closed().await);
    apps(&mut ws, revoke).await.unwrap_err();
    d.stop().await;
}

/// Puts the agent of `native` in `cwd`, with one message there.
async fn say(d: &Daemon, native: &str, cwd: &Path, text: &str) {
    let message = EventKind::AssistantMessage {
        message: MessageId::from(text),
        text: text.into(),
        mode: TextMode::Final,
    };
    ingest(d, native, cwd, vec![message]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_subscription_ends_when_the_session_leaves_the_folder() {
    let d = daemon().await;
    let session = shared_session(&d, "lunta-4", &lunta()).await;
    let (mut app, _) = app(&d).await;
    let secret = |m: &AppServerMsg| format!("{m:?}").contains("secret");
    let ended = |m: &AppServerMsg| matches!(m, AppServerMsg::Unsubscribed { session: s, .. } if *s == session);

    app.send(json!({"type": "subscribe", "session": session})).await;
    let (_, last) = history(&mut app).await;
    // Its agent works in a subfolder, then in another project: nothing of it arrives.
    for away in [lunta().join("sub"), home().join("other")] {
        say(&d, "lunta-4", &away, "secret").await;
        let end = app
            .until(|m| {
                assert!(!secret(m), "{m:?}");
                ended(m)
            })
            .await;
        assert!(ended(&end));
        say(&d, "lunta-4", &away, "secret too").await;
        for msg in [
            json!({"type": "subscribe", "session": session, "after_seq": last}),
            json!({"type": "send", "session": session, "text": "hi"}),
            json!({"type": "stop", "session": session}),
        ] {
            app.send(msg.clone()).await;
            let reply = app.next().await.unwrap();
            assert!(matches!(&reply, AppServerMsg::Error { code, .. } if code == "denied"), "{msg}: {reply:?}");
        }
        app.send(json!({"type": "list"})).await;
        assert_eq!(app.next().await.unwrap(), AppServerMsg::Sessions { sessions: vec![] });
        // Back in the folder: it can be read again.
        say(&d, "lunta-4", &lunta(), "back").await;
        app.send(json!({"type": "subscribe", "session": session, "after_seq": last})).await;
        app.until(|m| matches!(m, AppServerMsg::Subscribed { .. })).await;
    }
    // Sharing turned off ends it too.
    d.call(Request::Hook {
        hook: hook("lunta-4", &lunta(), "UserPromptSubmit", json!({"prompt": "/styr off"})),
    })
    .await;
    app.until(ended).await;
    d.stop().await;
}

/// Shows `name` in `session` (`styr show`); returns the name it is kept under.
async fn show(d: &Daemon, session: &SessionId, name: &str) -> String {
    let path = d.paths.data_dir.join(name);
    std::fs::write(&path, b"\x89PNG bytes").unwrap();
    let r = d
        .call(Request::ShowFile {
            launch_id: None,
            session: Some(session.to_string()),
            path,
            caption: None,
            command: None,
            inputs: vec![],
        })
        .await;
    assert!(matches!(r, Response::Ok), "{r:?}");
    std::fs::read_dir(d.paths.data_dir.join("shown").join(session.as_str()))
        .unwrap()
        .flatten()
        .map(|f| f.file_name().to_string_lossy().into_owned())
        .find(|f| f.ends_with(name))
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shown_files_and_uploads_stay_with_their_app() {
    let d = daemon().await;
    let base = base(&d).await;
    let session = shared_session(&d, "lunta-5", &lunta()).await;
    let (mut first, one) = app(&d).await;
    let (mut second, two) = app(&d).await;
    let c = reqwest::Client::new();
    let get = |file: String| {
        c.get(format!("{base}/v1/app/file/{session}/{file}")).bearer_auth(&one.token).send()
    };

    let plot = show(&d, &session, "plot.png").await;
    let r = get(plot.clone()).await.unwrap();
    assert_eq!((r.status().as_u16(), &r.headers()["content-type"]), (200, &"image/png".parse().unwrap()));
    assert_eq!(&r.bytes().await.unwrap()[..], b"\x89PNG bytes");
    // Only pictures and PDFs, never through a link, and no other names.
    let data = show(&d, &session, "data.csv").await;
    let shown = d.paths.data_dir.join("shown").join(session.as_str());
    std::os::unix::fs::symlink(home().join("other/.git/config"), shown.join("link.png")).unwrap();
    for file in [data, "link.png".into(), "missing.png".into(), "..%2Fx.png".into()] {
        assert_eq!(get(file.clone()).await.unwrap().status(), 404, "{file}");
    }
    say(&d, "lunta-5", &lunta().join("sub"), "away").await;
    assert_eq!(get(plot).await.unwrap().status(), 403, "its agent left the folder");
    say(&d, "lunta-5", &lunta(), "back").await;

    // One app's upload is nothing to another, even in the same folder.
    let upload = c.post(format!("{base}/v1/app/upload?name=a.txt")).bearer_auth(&one.token).body("hello");
    let r: Value = upload.send().await.unwrap().json().await.unwrap();
    let msg = json!({"type": "send", "session": session, "text": "see", "attachments": [{"upload": r["upload"]}]});
    second.send(msg.clone()).await;
    let reply = second.next().await.unwrap();
    assert!(matches!(&reply, AppServerMsg::Error { code, message, .. } if code == "bad_request" && message.contains("no such upload")), "{reply:?}");
    first.send(msg).await;
    let reply = first.next().await.unwrap();
    assert!(!format!("{reply:?}").contains("no such upload"), "{reply:?}");

    first.send(json!({"type": "list"})).await;
    first.next().await.unwrap();
    first.send(json!({"type": "subscribe", "session": session})).await;
    first.until(|m| matches!(m, AppServerMsg::Subscribed { .. })).await;
    let Response::Audit { entries } = d.call(Request::Audit { since_ms: 0, limit: 200, person: None }).await
    else {
        panic!("audit")
    };
    for what in ["listed sessions", "subscribed", "fetched ", "uploaded "] {
        let device = format!("app:{}", one.id);
        let done = |e: &&styr_core::audit::AuditEntry| {
            e.device_id.as_ref() == Some(&device) && e.detail.starts_with(&format!("via Lunta: {what}"))
        };
        assert_eq!(entries.iter().filter(done).count(), 1, "{what}: {entries:?}");
    }
    assert_ne!(one.id, two.id);
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn revoking_stops_a_replay_to_a_slow_reader_and_an_upload_in_flight() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let d = daemon().await;
    let base = base(&d).await;
    let session = shared_session(&d, "lunta-6", &lunta()).await;
    // Far more history than the socket's buffers hold.
    let text = "x".repeat(256 * 1024);
    for page in 0..20 {
        let events = (0..10)
            .map(|n| EventKind::AssistantMessage {
                message: MessageId::from(format!("m{page}-{n}").as_str()),
                // Each its own: the daemon drops a repeated message.
                text: format!("{page}-{n} {text}"),
                mode: TextMode::Final,
            })
            .collect();
        ingest(&d, "lunta-6", &lunta(), events).await;
    }
    let Response::Sessions { sessions } = d.call(Request::ListSessions { include_unshared: false }).await
    else {
        panic!("sessions")
    };
    assert!(sessions[0].last_seq >= 200, "{}", sessions[0].last_seq);
    let (mut app, paired) = app(&d).await;
    app.send(json!({"type": "subscribe", "session": session})).await;
    app.next().await.unwrap(); // it streams; now the reader stalls

    // Meanwhile an upload has sent half its body.
    let host = base.strip_prefix("http://").unwrap();
    let mut upload = tokio::net::TcpStream::connect(host).await.unwrap();
    let head = format!(
        "POST /v1/app/upload?name=half.txt HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {}\r\nContent-Length: 10\r\n\r\nhalf.",
        paired.token
    );
    upload.write_all(head.as_bytes()).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;

    assert!(matches!(d.call(Request::RevokeDevice { id: paired.id.clone() }).await, Response::Ok));
    let mut events = 1;
    while let Some(msg) = app.next().await {
        assert!(!matches!(msg, AppServerMsg::Subscribed { .. }), "the replay went on");
        events += 1;
    }
    assert!(events < 200, "{events}");

    let _ = upload.write_all(b"done.").await;
    let mut reply = vec![0; 64];
    let n = tokio::time::timeout(std::time::Duration::from_secs(5), upload.read(&mut reply))
        .await
        .expect("the upload is answered")
        .unwrap();
    let reply = String::from_utf8_lossy(&reply[..n]).into_owned();
    assert!(reply.starts_with("HTTP/1.1 403"), "{reply}");
    let kept = d.paths.data_dir.join("uploads").join(format!("app-{}", paired.id));
    assert!(!kept.exists(), "nothing was saved");
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wrong_app_logins_lock_no_one_out() {
    let d = daemon().await;
    let base = base(&d).await;
    let (_, paired) = app(&d).await;
    let c = reqwest::Client::new();
    let mut last = 0;
    for _ in 0..25 {
        let r = c.post(format!("{base}/v1/app/upload?name=x")).bearer_auth("sa1.nobody.x").send();
        last = r.await.unwrap().status().as_u16();
    }
    assert_eq!(last, 429);
    for _ in 0..25 {
        last = pair(&base, "WRONGWRONG", None).await.0;
    }
    assert_eq!(last, 429, "guessing pairing codes is braked");
    // The paired app and a phone still get in.
    assert!(FakeApp::connect(&base, &paired.token).await.is_ok());
    let (url, token) = paired_phone(&d).await;
    assert!(connect(&url, &token).await.is_ok());
    d.stop().await;
}
