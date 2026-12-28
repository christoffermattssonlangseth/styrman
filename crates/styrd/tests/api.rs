//! The phone API over real TCP + WebSocket: pairing, auth, snapshot, backfill,
//! live events, list updates, unsharing and revocation.

mod common;
use common::*;
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::time::Duration;
use styr_core::event::*;
use styr_core::ids::*;
use styr_core::ipc::{Request, Response, TerminalMenuAnswer, TerminalMenuOutcome};
use styr_core::phone::{PairResponse, ServerMsg};
use tokio_tungstenite::tungstenite;

fn user(text: &str) -> EventKind {
    EventKind::UserMessage {
        text: text.into(),
        origin: Origin::Terminal,
        prompt_id: None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn phone_api_end_to_end() {
    let d = Daemon::start().await;
    let (code, host, urls) = d.pairing().await;
    let ws_url = urls[0].clone();
    assert!(ws_url.starts_with("ws://127.0.0.1:"), "{ws_url}");
    let base = http_base(&ws_url);

    // Health needs no token.
    let h: Value = reqwest::get(format!("{base}/v1/health"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(h["ok"], true);

    // Wrong code → 401; the right one works exactly once.
    assert_eq!(pair(&d, &base, "WRONGCODE1").await.status(), 401);
    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/pair"))
        .json(&json!({"code": code.to_lowercase(), "device_name": "Test iPhone"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let paired: PairResponse = resp.json().await.unwrap();
    assert_eq!(paired.host, host);
    assert!(paired.token.starts_with("sd1."));
    assert_eq!(
        pair(&d, &base, &code).await.status(),
        401,
        "codes are one-time"
    );

    // No token / bad token → refused before the upgrade.
    assert!(connect(&ws_url, "sd1.nope.nope").await.is_err());
    let forged = format!("{}x", paired.token);
    assert!(connect(&ws_url, &forged).await.is_err());

    // A shared session with some history, and an unshared one.
    d.call(Request::SetSharing {
        native: NativeSessionRef::new(AgentKind::Claude, "s1"),
        shared: true,
    })
    .await;
    d.ingest("s1", vec![user("one"), user("two")]).await;
    d.ingest("hidden", vec![user("private")]).await;

    let mut ws = connect(&ws_url, &paired.token)
        .await
        .expect("connect with token");
    let ServerMsg::Hello {
        device_id,
        protocol,
        usage_supported,
        ..
    } = recv(&mut ws).await
    else {
        panic!()
    };
    assert_eq!(
        (device_id.as_str(), protocol),
        (paired.device_id.as_str(), 1)
    );
    let ServerMsg::Sessions { sessions } = recv(&mut ws).await else {
        panic!()
    };
    assert_eq!(sessions.len(), 1, "unshared sessions are invisible");
    let sid = sessions[0].id.clone();

    // Usage monitoring reads a Mac app's snapshot: only a Mac offers it.
    assert_eq!(usage_supported, cfg!(target_os = "macos"));
    send(&mut ws, json!({"type": "get_usage"})).await;
    // The pace block (gear, forecasts) rides along; Normal is the default gear.
    let ServerMsg::Usage { pace: Some(pace), .. } = recv(&mut ws).await else {
        panic!("usage with pace");
    };
    assert_eq!(pace.gear, styr_core::budget::GearMode::Normal);
    assert!(pace.free.is_none());

    let http = reqwest::Client::new();
    let live_url = format!("{base}/v1/live");
    assert_eq!(http.get(&live_url).send().await.unwrap().status(), 401);
    let snapshot: serde_json::Value = http
        .get(&live_url)
        .bearer_auth(&paired.token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        snapshot["rows"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| { row["session"] == sid.as_str() && row.get("line").is_none() })
    );

    // A session in a few words, for the notification extension.
    let brief_url = format!("{base}/v1/brief/{sid}");
    assert_eq!(http.get(&brief_url).send().await.unwrap().status(), 401);
    let brief: serde_json::Value = http
        .get(&brief_url)
        .bearer_auth(&paired.token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        brief["agent"].is_string() && brief["repo"].is_string(),
        "{brief}"
    );
    assert!(brief["status"].is_string(), "{brief}");
    let missing = http
        .get(format!("{base}/v1/brief/nope"))
        .bearer_auth(&paired.token)
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 404);
    assert_eq!(brief["accepts_prompts"], true, "{brief}");

    // A reply typed into a notification: sent like a prompt from the app (queued
    // here: no agent is waiting for one).
    let prompt_url = format!("{base}/v1/prompt/{sid}");
    let body = json!({"text": "run the tests"});
    let r = http.post(&prompt_url).json(&body).send().await.unwrap();
    assert_eq!(r.status(), 401);
    let r: serde_json::Value = http
        .post(&prompt_url)
        .bearer_auth(&paired.token)
        .json(&body)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(r["queued"], true, "{r}");
    let r = http
        .post(format!("{base}/v1/prompt/nope"))
        .bearer_auth(&paired.token)
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 409);

    // Unknown/unshared sessions cannot be subscribed to.
    send(&mut ws, json!({"type": "subscribe", "session": "nope"})).await;
    assert!(matches!(recv(&mut ws).await, ServerMsg::Error { .. }));

    // A cached cursor beyond the daemon's head gets the real head, without backfill.
    send(
        &mut ws,
        json!({"type": "subscribe", "session": sid, "since_seq": 99}),
    )
    .await;
    assert!(matches!(
        recv(&mut ws).await,
        ServerMsg::Subscribed { last_seq: 3, .. }
    ));

    // Subscribe from seq 1: backfill the rest, then live events.
    send(
        &mut ws,
        json!({"type": "subscribe", "session": sid, "since_seq": 1}),
    )
    .await;
    let ServerMsg::Events { events, .. } = recv(&mut ws).await else {
        panic!()
    };
    assert_eq!(events.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![2, 3]);
    let ServerMsg::Subscribed { last_seq, .. } = recv(&mut ws).await else {
        panic!()
    };
    assert_eq!(last_seq, 3);

    d.ingest("s1", vec![user("three")]).await;
    let mut got_event = false;
    let mut got_update = false;
    while !(got_event && got_update) {
        match recv(&mut ws).await {
            ServerMsg::Event { event } => {
                assert_eq!(event.seq, 4);
                assert_eq!(event.kind, user("three"));
                got_event = true;
            }
            ServerMsg::SessionUpdated { session } => {
                assert_eq!(session.id, sid);
                got_update = true;
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    // Activity in an unshared session leaks nothing.
    d.ingest("hidden", vec![user("still private")]).await;
    // Unsharing removes the session from the phone.
    d.call(Request::SetSharing {
        native: NativeSessionRef::new(AgentKind::Claude, "s1"),
        shared: false,
    })
    .await;
    loop {
        match recv(&mut ws).await {
            ServerMsg::SessionRemoved { id } => {
                assert_eq!(id, sid);
                break;
            }
            ServerMsg::SessionUpdated { session } => panic!("leaked {session:?}"),
            ServerMsg::Event { event } => panic!("leaked {event:?}"),
            _ => {}
        }
    }

    // Revoking the device closes its live connection and kills the token.
    let suffix = &paired.device_id;
    assert!(matches!(
        d.call(Request::RevokeDevice { id: suffix.clone() }).await,
        Response::Ok
    ));
    let closed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match ws.next().await {
                None | Some(Err(_)) | Some(Ok(tungstenite::Message::Close(_))) => return,
                _ => {}
            }
        }
    })
    .await;
    assert!(closed.is_ok(), "revoked connection must close");
    assert!(connect(&ws_url, &paired.token).await.is_err());

    match d.call(Request::ListDevices).await {
        Response::Devices { devices } => {
            assert_eq!(devices.len(), 1);
            assert!(devices[0].revoked);
            assert!(devices[0].last_seen_ms.is_some());
        }
        other => panic!("{other:?}"),
    }
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_closes_open_phone_connections() {
    let d = Daemon::start().await;
    let (code, _, urls) = d.pairing().await;
    let base = http_base(&urls[0]);
    let paired: PairResponse = reqwest::Client::new()
        .post(format!("{base}/v1/pair"))
        .json(&json!({"code": code, "device_name": "x"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let mut ws = connect(&urls[0], &paired.token).await.unwrap();
    recv(&mut ws).await;
    // Must not hang on the open WebSocket.
    tokio::time::timeout(Duration::from_secs(10), d.stop())
        .await
        .expect("daemon stopped with a phone connected");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn browsers_and_token_guessing_are_refused() {
    let d = Daemon::start().await;
    let (code, _, urls) = d.pairing().await;
    let base = http_base(&urls[0]);
    let http = reqwest::Client::new();

    // Anything carrying an Origin header (a web page) is refused, even with a valid code.
    let r = http
        .post(format!("{base}/v1/pair"))
        .header("origin", "https://evil.example")
        .json(&json!({"code": code, "device_name": "x"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    let r = http
        .get(format!("{base}/v1/health"))
        .header("origin", "http://localhost")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    // The code was not consumed by the refused request.
    let (_, token) = (
        (),
        http.post(format!("{base}/v1/pair"))
            .json(&json!({"code": code, "device_name": "x"}))
            .send()
            .await
            .unwrap()
            .json::<PairResponse>()
            .await
            .unwrap()
            .token,
    );
    let mut req =
        tungstenite::client::IntoClientRequest::into_client_request(urls[0].as_str()).unwrap();
    req.headers_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    req.headers_mut()
        .insert("origin", "https://evil.example".parse().unwrap());
    assert!(
        tokio_tungstenite::connect_async(req).await.is_err(),
        "browser WebSocket refused"
    );

    // Oversized pairing bodies are refused.
    let big = "x".repeat(64 * 1024);
    let r = http
        .post(format!("{base}/v1/pair"))
        .json(&json!({"code": big, "device_name": "x"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 413);

    // Guessing tokens: after 20 failures even the right token is refused for a minute.
    for _ in 0..20 {
        assert!(connect(&urls[0], "sd1.guess.guess").await.is_err());
    }
    let mut req =
        tungstenite::client::IntoClientRequest::into_client_request(urls[0].as_str()).unwrap();
    req.headers_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    match tokio_tungstenite::connect_async(req).await {
        Err(tungstenite::Error::Http(resp)) => assert_eq!(resp.status(), 429),
        other => panic!("expected 429, got {:?}", other.map(|_| ())),
    }
    d.stop().await;
}

/// A menu read off a Codex terminal reaches a phone that is already watching the
/// session (live, not only after reopening it), and the phone's answer goes back
/// to the terminal as a menu selection.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn screen_permission_reaches_a_watching_phone_live() {
    let d = Daemon::start().await;
    let (code, _host, urls) = d.pairing().await;
    let ws_url = urls[0].clone();
    let base = http_base(&ws_url);
    let paired: PairResponse = pair(&d, &base, &code).await.json().await.unwrap();

    // A shared Codex session running in `styr codex` (terminal "L").
    let hook = |event: &str, extra: Value| {
        let mut payload = json!({"session_id": "cx1", "cwd": "/work/repo", "hook_event_name": event,
            "model": "m", "permission_mode": "default", "transcript_path": null});
        payload
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        styr_core::adapter::RawHook {
            agent: AgentKind::Codex,
            event: event.into(),
            payload,
            launched_by_styr: true,
            agent_pid: None,
            launch_id: Some("L".into()),
            agent_version: None,
            hook_timeout_secs: None,
        }
    };
    d.call(Request::Hook {
        hook: hook("SessionStart", json!({"source": "startup"})),
    })
    .await;
    d.call(Request::ShareLaunch {
        launch_id: "L".into(),
        shared: true,
        agent: None,
        cwd: None,
        agent_pid: None,
    })
    .await;
    d.call(Request::Hook {
        hook: hook(
            "PreToolUse",
            json!({"turn_id": "t", "tool_name": "Bash", "tool_input": {"command": "touch x"}, "tool_use_id": "c1"}),
        ),
    })
    .await;
    // The wrapper is attached and waiting for something to do.
    let sock = d.paths.socket.clone();
    let wrapper = tokio::task::spawn_blocking(move || {
        styr_core::ipc::Client::new(sock)
            .with_timeout(None)
            .call(&Request::AttachTerminal {
                launch_id: "L".into(),
                agent: Some(AgentKind::Codex),
                cwd: Some("/work/repo".into()),
                level: styr_core::ipc::WRAPPER_LEVEL,
            })
    });

    // The phone opens the session and watches it.
    let mut ws = connect(&ws_url, &paired.token).await.unwrap();
    let ServerMsg::Hello { .. } = recv(&mut ws).await else {
        panic!()
    };
    let ServerMsg::Sessions { sessions } = recv(&mut ws).await else {
        panic!()
    };
    let sid = sessions
        .iter()
        .find(|s| s.native_id == "cx1")
        .unwrap()
        .id
        .clone();
    send(
        &mut ws,
        json!({"type": "subscribe", "session": sid, "since_seq": 0}),
    )
    .await;
    // The asynchronously attaching terminal may broadcast a SessionUpdated
    // before the subscribe response. Wait for this session's backfill and ack.
    let mut backfilled = false;
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            match recv(&mut ws).await {
                ServerMsg::SessionUpdated { .. } => {}
                ServerMsg::Events { .. } => backfilled = true,
                ServerMsg::Subscribed { session, .. } if session == sid => break,
                other => panic!("unexpected subscription message: {other:?}"),
            }
        }
    })
    .await
    .expect("session subscribed");
    assert!(backfilled, "subscription backfilled history");

    // Codex shows its approval menu; the wrapper reports it.
    let prompt = styr_core::ipc::TerminalPrompt {
        title: "Would you like to run the following command?".into(),
        detail: "$ touch x".into(),
        options: vec![
            "Yes, proceed".into(),
            "No, and tell Codex what to do differently".into(),
        ],
        selected: 0,
        keys: Vec::new(),
    };
    let menu_id = RequestId::generate();
    d.call(Request::TerminalPrompt {
        blocked_without_card: false,
        launch_id: "L".into(),
        menu_id: Some(menu_id.clone()),
        prompt: Some(prompt),
    })
    .await;

    // Live on the phone, without reopening the session.
    let request = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let ServerMsg::Event { event } = recv(&mut ws).await
                && let EventKind::PermissionRequested {
                    request, options, ..
                } = event.kind
            {
                assert_eq!(options.len(), 2);
                return request;
            }
        }
    })
    .await
    .expect("the card arrives live");

    // Answering on the phone selects the option in the terminal.
    send(
        &mut ws,
        json!({"type": "command", "session": sid, "command": {"type": "resolve_permission", "request": request, "option": "opt-1"}}),
    )
    .await;
    let r = tokio::time::timeout(Duration::from_secs(5), wrapper)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let Response::AnswerTerminalMenu {
        menu_id: actual,
        attempt,
        answer,
        ..
    } = r
    else {
        panic!("{r:?}");
    };
    assert_eq!(actual, menu_id);
    assert_eq!(answer, TerminalMenuAnswer::Select { index: 1 });
    // The pending answer must not hold up the next command on this socket.
    send(&mut ws, json!({"type": "list_sessions"})).await;
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if matches!(recv(&mut ws).await, ServerMsg::Sessions { .. }) {
                break;
            }
        }
    })
    .await
    .expect("session list while the menu answer is pending");
    ws.close(None).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(Ok(message)) = ws.next().await {
            if message.is_close() {
                break;
            }
        }
    })
    .await
    .expect("the phone socket closed before the wrapper confirms");
    d.call(Request::TerminalMenuOutcome {
        launch_id: "L".into(),
        attempt,
        outcome: TerminalMenuOutcome::Sent,
    })
    .await;
    // Completion audits the authorized answer even though its phone disconnected.
    let mut entries = vec![];
    for _ in 0..100 {
        let audit = d
            .call(Request::Audit {
                since_ms: 0,
                limit: 1,
                person: None,
            })
            .await;
        let Response::Audit { entries: e } = audit else {
            panic!("{audit:?}")
        };
        if e.first()
            .is_some_and(|e| e.kind == styr_core::audit::AuditKind::Deny)
        {
            entries = e;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        entries.first().map(|e| e.kind),
        Some(styr_core::audit::AuditKind::Deny)
    );
    assert_eq!(entries[0].session.as_deref(), Some(sid.as_str()));
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_another_agent_prompts_shows_as_helping_it() {
    let d = Daemon::start().await;
    let from = |device: &str, text: &str| EventKind::UserMessage {
        text: text.into(),
        origin: Origin::Remote(DeviceId::from(device)),
        prompt_id: None,
    };
    for n in ["asker", "reviewer"] {
        d.call(Request::SetSharing {
            native: NativeSessionRef::new(AgentKind::Claude, n),
            shared: true,
        })
        .await;
    }
    d.ingest("asker", vec![user("plan the analysis")]).await;
    d.ingest("reviewer", vec![from("PHONE", "what is this repo?")])
        .await;
    let sessions = all_sessions(&d).await;
    let id = |n: &str| {
        sessions
            .iter()
            .find(|s| s.native_id == n)
            .unwrap()
            .id
            .clone()
    };
    let (asker, reviewer) = (id("asker"), id("reviewer"));
    let helper_of = |s: &[styr_core::ipc::SessionSummary]| {
        s.iter()
            .find(|s| s.id == reviewer)
            .unwrap()
            .helper_of
            .clone()
    };
    assert_eq!(helper_of(&sessions), None, "you started it");

    // The asker's agent sends it a review by id.
    d.ingest(
        "reviewer",
        vec![from(&format!("agent:{asker}"), "review §694")],
    )
    .await;
    assert_eq!(helper_of(&all_sessions(&d).await), Some(asker.clone()));

    // Your own prompt takes it back.
    d.ingest("reviewer", vec![from("PHONE", "thanks, now this")])
        .await;
    assert_eq!(helper_of(&all_sessions(&d).await), None);
    d.stop().await;
}

async fn all_sessions(d: &Daemon) -> Vec<styr_core::ipc::SessionSummary> {
    let Response::Sessions { sessions } = d
        .call(Request::ListSessions {
            include_unshared: true,
        })
        .await
    else {
        panic!()
    };
    sessions
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rules_and_pipeline_phone_protocol() {
    let d = Daemon::start().await;
    let (code, _, urls) = d.pairing().await;
    let url = &urls[0];
    let paired: PairResponse = pair(&d, &http_base(url), &code).await.json().await.unwrap();
    let mut ws = connect(url, &paired.token).await.unwrap();
    let mut observer = connect(url, &paired.token).await.unwrap();
    for socket in [&mut ws, &mut observer] {
        assert!(matches!(recv(socket).await, ServerMsg::Hello { .. }));
        assert!(matches!(recv(socket).await, ServerMsg::Sessions { .. }));
    }
    send(&mut ws, json!({"type":"get_rules"})).await;
    assert!(matches!(recv(&mut ws).await, ServerMsg::Rules { rules } if rules.is_empty()));
    send(
        &mut ws,
        json!({"type":"set_rule","scope":"","text":"Use local fixtures"}),
    )
    .await;
    let ServerMsg::Rules { rules } = recv(&mut ws).await else {
        panic!("expected rules")
    };
    assert_eq!(rules[0].text, "Use local fixtures");
    // Rules are notes now: every phone hears the change as notes.
    for socket in [&mut ws, &mut observer] {
        assert!(
            matches!(recv(socket).await, ServerMsg::Notes { notes } if notes[0].text == "Use local fixtures")
        );
    }

    send(&mut ws, json!({"type":"list_tasks"})).await;
    assert!(
        matches!(recv(&mut ws).await, ServerMsg::Tasks { tasks, paused: true } if tasks.is_empty())
    );
    send(
        &mut ws,
        json!({"type":"add_task","folder":"/fixture/project","text":"Write tests"}),
    )
    .await;
    let ServerMsg::Tasks {
        tasks,
        paused: true,
    } = recv(&mut ws).await
    else {
        panic!("expected queued task")
    };
    assert_eq!(tasks[0].created_by, format!("phone:{}", paired.device_id));
    let wire = serde_json::to_value(&tasks[0]).unwrap();
    assert_eq!(wire["state"], "queued");
    assert_eq!(wire["position"], 0, "its place in the folder's queue");
    assert!(
        matches!(recv(&mut observer).await, ServerMsg::Tasks { tasks: pushed, paused: true } if pushed == tasks)
    );
    // The mutating phone also receives the push.
    assert!(matches!(recv(&mut ws).await, ServerMsg::Tasks { .. }));
    send(
        &mut ws,
        json!({"type":"update_task","id":tasks[0].id,"text":"Add a regression suite","position":0}),
    )
    .await;
    assert!(
        matches!(recv(&mut ws).await, ServerMsg::Tasks { tasks, .. } if tasks[0].text == "Add a regression suite")
    );
    drop(ws);
    drop(observer);
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ideas_sync_phone_and_cli_changes_to_all_connections() {
    let d = Daemon::start().await;
    let (url, token) = paired_phone(&d).await;
    let mut phone = connect(&url, &token).await.unwrap();
    let mut observer = connect(&url, &token).await.unwrap();
    for ws in [&mut phone, &mut observer] {
        assert!(matches!(recv(ws).await, ServerMsg::Hello { .. }));
        assert!(matches!(recv(ws).await, ServerMsg::Sessions { .. }));
    }

    send(&mut phone, json!({"type": "get_ideas"})).await;
    assert!(matches!(recv(&mut phone).await, ServerMsg::Ideas { ideas } if ideas.is_empty()));
    let mut idea = styr_core::phone::Idea {
        id: "c5164ccf-ce67-4798-aede-06199b4d25b7".into(),
        folder: "/work/repo".into(),
        text: "Add a fixture".into(),
        created_ms: 123,
        tried: None,
    };
    send(&mut phone, json!({"type": "save_idea", "idea": idea})).await;
    for ws in [&mut phone, &mut observer] {
        assert!(matches!(recv(ws).await, ServerMsg::Ideas { ideas } if ideas == [idea.clone()]));
    }

    idea.text = "Update an existing fixture".into();
    assert!(matches!(
        d.call(Request::SaveIdea { idea: idea.clone() }).await,
        Response::Ok
    ));
    for ws in [&mut phone, &mut observer] {
        assert!(matches!(recv(ws).await, ServerMsg::Ideas { ideas } if ideas == [idea.clone()]));
    }

    send(&mut phone, json!({"type": "delete_idea", "id": idea.id})).await;
    for ws in [&mut phone, &mut observer] {
        assert!(matches!(recv(ws).await, ServerMsg::Ideas { ideas } if ideas.is_empty()));
    }
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn notes_sync_to_every_phone_and_proposals_wait() {
    let d = Daemon::start().await;
    let (url, token) = paired_phone(&d).await;
    let mut phone = connect(&url, &token).await.unwrap();
    let mut observer = connect(&url, &token).await.unwrap();
    for ws in [&mut phone, &mut observer] {
        assert!(matches!(recv(ws).await, ServerMsg::Hello { .. }));
        assert!(matches!(recv(ws).await, ServerMsg::Sessions { .. }));
    }
    send(&mut phone, json!({"type": "get_notes"})).await;
    assert!(matches!(recv(&mut phone).await, ServerMsg::Notes { notes } if notes.is_empty()));

    send(
        &mut phone,
        json!({"type": "add_note", "scope": "", "text": "Use local fixtures", "pinned": true}),
    )
    .await;
    let mut id = 0;
    for ws in [&mut phone, &mut observer] {
        let ServerMsg::Notes { notes } = recv(ws).await else {
            panic!("expected notes")
        };
        assert_eq!(notes.len(), 1);
        assert!(notes[0].pinned && !notes[0].proposed);
        assert_eq!(notes[0].by, "you");
        id = notes[0].id;
    }
    send(
        &mut phone,
        json!({"type": "edit_note", "id": id, "pinned": false}),
    )
    .await;
    assert!(matches!(recv(&mut phone).await, ServerMsg::Notes { notes } if !notes[0].pinned));
    let _ = recv(&mut observer).await;

    // A proposal (as a team member would send it) waits; dismissing it removes it.
    send(
        &mut phone,
        json!({"type": "propose_note", "scope": "", "text": "Never force-push"}),
    )
    .await;
    let ServerMsg::Notes { notes } = recv(&mut phone).await else {
        panic!("expected notes")
    };
    let proposal = notes.iter().find(|n| n.proposed).unwrap().id;
    let Response::Rules { text } = d
        .call(Request::RulesFor {
            cwd: "/fixture".into(),
        })
        .await
    else {
        panic!("expected rules")
    };
    assert!(
        !text.unwrap().contains("force-push"),
        "a proposal reaches no agent"
    );
    send(&mut phone, json!({"type": "dismiss_note", "id": proposal})).await;
    assert!(matches!(recv(&mut phone).await, ServerMsg::Notes { notes } if notes.len() == 1));
    // Deciding twice is an error, not a crash.
    send(&mut phone, json!({"type": "accept_note", "id": proposal})).await;
    assert!(matches!(recv(&mut phone).await, ServerMsg::Error { .. }));
    send(&mut phone, json!({"type": "delete_note", "id": id})).await;
    assert!(matches!(recv(&mut phone).await, ServerMsg::Notes { notes } if notes.is_empty()));
    d.stop().await;
}

/// Team mode: owners and approvers add and decide notes; members only propose.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn team_members_propose_notes_and_approvers_decide() {
    let d = Daemon::start().await;
    let owner = add_team_person(&d, "Ana", "owner").await;
    let member = add_team_person(&d, "Mia", "member").await;
    let viewer = add_team_person(&d, "Vik", "viewer").await;
    enable_team_mode(&d).await;

    let (url, member_phone) = pair_for_person(&d, &member.id).await;
    let mut member_ws = open_team_socket(&url, &member_phone.token).await;
    for refused in [
        json!({"type": "add_note", "scope": "", "text": "x"}),
        json!({"type": "set_rule", "scope": "", "text": "x"}),
        json!({"type": "accept_note", "id": 1}),
        json!({"type": "dismiss_note", "id": 1}),
        json!({"type": "edit_note", "id": 1, "text": "y"}),
        json!({"type": "delete_note", "id": 1}),
    ] {
        send(&mut member_ws, refused).await;
        expect_team_denial(&mut member_ws).await;
    }
    send(
        &mut member_ws,
        json!({"type": "propose_note", "scope": "", "text": "Ask Ana before deploys"}),
    )
    .await;
    let ServerMsg::Notes { notes } = recv(&mut member_ws).await else {
        panic!("expected notes")
    };
    assert!(notes[0].proposed);
    assert_eq!(notes[0].by, "Mia");

    let (url, viewer_phone) = pair_for_person(&d, &viewer.id).await;
    let mut viewer_ws = open_team_socket(&url, &viewer_phone.token).await;
    send(
        &mut viewer_ws,
        json!({"type": "propose_note", "scope": "", "text": "x"}),
    )
    .await;
    expect_team_denial(&mut viewer_ws).await;
    send(&mut viewer_ws, json!({"type": "get_notes"})).await;
    assert!(matches!(recv(&mut viewer_ws).await, ServerMsg::Notes { notes } if notes.len() == 1));

    let (url, owner_phone) = pair_for_person(&d, &owner.id).await;
    let mut owner_ws = open_team_socket(&url, &owner_phone.token).await;
    send(
        &mut owner_ws,
        json!({"type": "accept_note", "id": notes[0].id}),
    )
    .await;
    assert!(
        matches!(recv(&mut owner_ws).await, ServerMsg::Notes { notes } if !notes[0].proposed && notes[0].by == "Mia")
    );
    send(
        &mut owner_ws,
        json!({"type": "add_note", "scope": "", "text": "Owner's note"}),
    )
    .await;
    assert!(
        matches!(recv(&mut owner_ws).await, ServerMsg::Notes { notes } if notes.iter().any(|n| n.by == "Ana"))
    );
    d.stop().await;
}

/// Team mode checks both the initial snapshot and subsequent messages.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn team_mode_checks_the_person_behind_each_phone() {
    let d = Daemon::start().await;
    let owner = add_team_person(&d, "Ana", "owner").await;
    let viewer = add_team_person(&d, "Vik", "viewer").await;
    let (url, token) = paired_phone(&d).await;
    let rule = json!({"type":"set_rule","scope":"","text":"Use local fixtures"});

    let mut personal_socket = open_team_socket(&url, &token).await;
    send(&mut personal_socket, rule.clone()).await;
    assert!(matches!(
        recv(&mut personal_socket).await,
        ServerMsg::Rules { .. }
    ));
    assert!(matches!(
        recv(&mut personal_socket).await,
        ServerMsg::Notes { .. }
    ));

    enable_team_mode(&d).await;
    expect_phone_closed(&mut personal_socket).await;

    let mut stranger = connect(&url, &token).await.unwrap();
    expect_team_denial(&mut stranger).await;
    expect_phone_closed(&mut stranger).await;
    assert_eq!(
        reqwest::Client::new()
            .get(format!("{}/v1/live", http_base(&url)))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap()
            .status(),
        403
    );

    let (url, viewer_phone) = pair_for_person(&d, &viewer.id).await;
    let mut viewer_ws = open_team_socket(&url, &viewer_phone.token).await;
    send(&mut viewer_ws, rule.clone()).await;
    expect_team_denial(&mut viewer_ws).await;
    send(&mut viewer_ws, json!({"type":"get_rules"})).await;
    assert!(matches!(
        recv(&mut viewer_ws).await,
        ServerMsg::Rules { .. }
    ));

    let (url, owner_phone) = pair_for_person(&d, &owner.id).await;
    let mut owner_ws = open_team_socket(&url, &owner_phone.token).await;
    send(&mut owner_ws, rule).await;
    assert!(matches!(recv(&mut owner_ws).await, ServerMsg::Rules { .. }));

    let denied = team_denials(&d).await;
    assert!(
        denied
            .iter()
            .any(|e| e.person_id.as_deref() == Some(viewer.id.as_str()))
    );
    assert!(denied.iter().any(|e| e.person_id.is_none()));
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn team_mode_refuses_and_audits_viewer_notification_actions() {
    let d = Daemon::start().await;
    add_team_person(&d, "Ana", "owner").await;
    let viewer = add_team_person(&d, "Vik", "viewer").await;
    let session = team_test_session(&d).await;
    enable_team_mode(&d).await;
    let (url, phone) = pair_for_person(&d, &viewer.id).await;
    let base = http_base(&url);
    let http = reqwest::Client::new();
    for (path, body) in [
        (
            format!("/v1/permission/{session}/request"),
            json!({"option": "allow"}),
        ),
        (
            format!("/v1/prompt/{session}"),
            json!({"text": "private text"}),
        ),
    ] {
        let response = http
            .post(format!("{base}{path}"))
            .bearer_auth(&phone.token)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 403);
        let body: Value = response.json().await.unwrap();
        assert!(body["error"].as_str().unwrap().starts_with("Not allowed:"));
    }

    let denied = team_denials(&d).await;
    assert_eq!(denied.len(), 2, "{denied:?}");
    for entry in &denied {
        assert_eq!(entry.device_id.as_deref(), Some(phone.device_id.as_str()));
        assert_eq!(entry.person_id.as_deref(), Some(viewer.id.as_str()));
        assert_eq!(entry.session.as_deref(), Some(session.as_str()));
        assert!(!entry.detail.contains("private text"));
    }
    assert!(denied.iter().any(|e| e.detail.starts_with("Approve:")));
    assert!(denied.iter().any(|e| e.detail.starts_with("Prompt:")));
    let response = http
        .post(format!("{base}/v1/upload/{session}?name=test.txt"))
        .bearer_auth(&phone.token)
        .body("attachment")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 403);
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn team_mode_closes_open_sockets_when_a_person_is_removed() {
    let d = Daemon::start().await;
    let owner = add_team_person(&d, "Ana", "owner").await;
    let viewer = add_team_person(&d, "Vik", "viewer").await;
    enable_team_mode(&d).await;
    let (url, viewer_phone) = pair_for_person(&d, &viewer.id).await;
    let (_, owner_phone) = pair_for_person(&d, &owner.id).await;
    let mut viewer_ws = open_team_socket(&url, &viewer_phone.token).await;
    let mut owner_ws = open_team_socket(&url, &owner_phone.token).await;

    assert_eq!(
        d.call(Request::RemovePerson { person: viewer.id }).await,
        Response::Ok
    );
    expect_phone_closed(&mut viewer_ws).await;
    expect_phone_closed(&mut owner_ws).await;
    let mut denied = connect(&url, &viewer_phone.token).await.unwrap();
    expect_team_denial(&mut denied).await;
    expect_phone_closed(&mut denied).await;
    open_team_socket(&url, &owner_phone.token).await;
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn team_mode_member_cannot_commit_even_from_their_own_session() {
    let d = Daemon::start().await;
    add_team_person(&d, "Ana", "owner").await;
    let member = add_team_person(&d, "Min", "member").await;
    let session = team_test_session(&d).await;
    assert!(
        styrd::store::Store::open(&d.paths.db)
            .unwrap()
            .set_session_started_by(&session, Some(&member.id))
            .unwrap()
    );
    enable_team_mode(&d).await;
    let (url, phone) = pair_for_person(&d, &member.id).await;
    let mut ws = open_team_socket(&url, &phone.token).await;
    send(
        &mut ws,
        json!({
            "type": "commit", "session": session, "message": "Member commit", "push": true
        }),
    )
    .await;
    expect_team_denial(&mut ws).await;
    let denied = team_denials(&d).await;
    assert_eq!(denied.len(), 1, "{denied:?}");
    assert_eq!(denied[0].person_id.as_deref(), Some(member.id.as_str()));
    assert_eq!(denied[0].session.as_deref(), Some(session.as_str()));
    d.stop().await;
}

async fn add_team_person(d: &Daemon, name: &str, role: &str) -> styr_core::ipc::PersonInfo {
    let response = d
        .call(Request::AddPerson {
            name: name.into(),
            role: role.into(),
        })
        .await;
    let Response::PersonAdded { person } = response else {
        panic!("{response:?}")
    };
    person
}

async fn enable_team_mode(d: &Daemon) {
    assert_eq!(
        d.call(Request::SetTeamMode {
            mode: "team".into()
        })
        .await,
        Response::TeamMode {
            mode: "team".into()
        }
    );
}

async fn pair_for_person(d: &Daemon, person: &str) -> (String, PairResponse) {
    let response = d
        .call(Request::CreatePairingFor {
            person: person.into(),
        })
        .await;
    let Response::Pairing { code, urls, .. } = response else {
        panic!("{response:?}")
    };
    let paired = pair(d, &http_base(&urls[0]), &code)
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    (urls[0].clone(), paired)
}

async fn team_test_session(d: &Daemon) -> SessionId {
    d.ingest("team-session", vec![user("work")]).await;
    let native = NativeSessionRef::new(AgentKind::Claude, "team-session");
    assert_eq!(
        d.call(Request::SetSharing {
            native,
            shared: true
        })
        .await,
        Response::Ok
    );
    let response = d
        .call(Request::ListSessions {
            include_unshared: false,
        })
        .await;
    let Response::Sessions { sessions } = response else {
        panic!("{response:?}")
    };
    sessions[0].id.clone()
}

async fn open_team_socket(url: &str, token: &str) -> Ws {
    let mut ws = connect(url, token).await.unwrap();
    assert!(matches!(recv(&mut ws).await, ServerMsg::Hello { .. }));
    assert!(matches!(recv(&mut ws).await, ServerMsg::Sessions { .. }));
    ws
}

async fn expect_team_denial(ws: &mut Ws) {
    let response = recv(ws).await;
    assert!(
        matches!(&response, ServerMsg::Error { message, .. } if message.starts_with("Not allowed:")),
        "{response:?}"
    );
}

async fn expect_phone_closed(ws: &mut Ws) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match ws.next().await {
                None | Some(Err(_)) | Some(Ok(tungstenite::Message::Close(_))) => return,
                Some(Ok(tungstenite::Message::Ping(_) | tungstenite::Message::Pong(_))) => {}
                message => panic!("sent application data instead of closing: {message:?}"),
            }
        }
    })
    .await
    .expect("phone connection did not close");
}

async fn team_denials(d: &Daemon) -> Vec<styr_core::audit::AuditEntry> {
    let response = d
        .call(Request::Audit {
            since_ms: 0,
            limit: 50,
            person: None,
        })
        .await;
    let Response::Audit { entries } = response else {
        panic!("{response:?}")
    };
    entries
        .into_iter()
        .filter(|e| e.kind == styr_core::audit::AuditKind::Denied)
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn workspace_scopes_phone_permission_answers() {
    let d = Daemon::start().await;
    add_team_person(&d, "Ana", "owner").await;
    let member = add_team_person(&d, "Min", "member").await;
    let approver = add_team_person(&d, "Vic", "approver").await;
    let cwd = d.paths.data_dir.join("project");
    std::fs::create_dir(&cwd).unwrap();
    assert_eq!(
        d.call(Request::AddWorkspace {
            path: cwd.clone(),
            name: Some("Project".into())
        })
        .await,
        Response::Ok
    );
    for (person, approver) in [(&member, false), (&approver, true)] {
        assert_eq!(
            d.call(Request::SetWorkspacePerson {
                workspace: "Project".into(),
                person: person.id.clone(),
                approver,
                remove: false,
            })
            .await,
            Response::Ok
        );
    }
    assert_eq!(
        d.call(Request::SetWorkspaceAllow {
            workspace: "Project".into(),
            prefix: "git   status".into(),
            remove: false,
        })
        .await,
        Response::Ok
    );
    let native = NativeSessionRef::new(AgentKind::Claude, "workspace-session");
    let mut update = styr_core::ipc::SessionUpdate::for_native(native.clone());
    update.cwd = Some(cwd.clone());
    let Response::Ingested { session, .. } = d
        .call(Request::Ingest {
            session: update,
            source: EventSource::Hook,
            events: vec![user("work")],
        })
        .await
    else {
        panic!("no session")
    };
    assert_eq!(
        d.call(Request::SetSharing {
            native,
            shared: true
        })
        .await,
        Response::Ok
    );
    assert!(
        styrd::store::Store::open(&d.paths.db)
            .unwrap()
            .set_session_started_by(&session, Some(&member.id))
            .unwrap()
    );
    enable_team_mode(&d).await;

    let (url, member_phone) = pair_for_person(&d, &member.id).await;
    let (_, approver_phone) = pair_for_person(&d, &approver.id).await;
    let mut member_ws = open_team_socket(&url, &member_phone.token).await;
    send(
        &mut member_ws,
        json!({"type": "subscribe", "session": session, "since_seq": 0}),
    )
    .await;
    while !matches!(recv(&mut member_ws).await, ServerMsg::Subscribed { .. }) {}
    let http = reqwest::Client::new();
    let base = http_base(&url);
    let answer = |request: &str, token: &str| {
        http.post(format!("{base}/v1/permission/{session}/{request}"))
            .bearer_auth(token)
            .json(&json!({"option": "allow"}))
            .send()
    };
    assert_eq!(
        answer("unknown-request", &approver_phone.token)
            .await
            .unwrap()
            .status(),
        403
    );

    for (command, allowed) in [("git   status --short", true), ("git diff", false)] {
        let socket = d.paths.socket.clone();
        let hook = styr_core::adapter::RawHook {
            agent: AgentKind::Claude,
            event: "PermissionRequest".into(),
            payload: json!({
                "session_id": "workspace-session", "cwd": cwd,
                "tool_name": "Bash", "tool_input": {"command": command}
            }),
            launched_by_styr: false,
            agent_pid: None,
            launch_id: None,
            agent_version: None,
            hook_timeout_secs: Some(20),
        };
        let pending = tokio::task::spawn_blocking(move || {
            let client = styr_core::ipc::Client::new(socket).with_timeout(None);
            styr_core::ipc::forward_hook(&client, hook)
                .unwrap()
                .stdout
                .unwrap()
        });
        let request = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let ServerMsg::Event { event } = recv(&mut member_ws).await
                    && let EventKind::PermissionRequested { request, .. } = event.kind
                {
                    break request;
                }
            }
        })
        .await
        .unwrap();
        if allowed {
            assert_eq!(
                answer(request.as_str(), &member_phone.token)
                    .await
                    .unwrap()
                    .status(),
                200
            );
        } else {
            send(&mut member_ws, json!({
                "type": "command", "session": session,
                "command": {"type": "resolve_permission", "request": request, "option": "allow"},
            })).await;
            loop {
                if let ServerMsg::Error { message, .. } = recv(&mut member_ws).await {
                    assert!(message.starts_with("Not allowed:"), "{message}");
                    break;
                }
            }
            assert_eq!(
                answer(request.as_str(), &approver_phone.token)
                    .await
                    .unwrap()
                    .status(),
                200
            );
        }
        let output = tokio::time::timeout(Duration::from_secs(5), pending)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            output["hookSpecificOutput"]["decision"]["behavior"],
            "allow"
        );
    }
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn expanded_notification_fetches_the_exact_turn() {
    let d = Daemon::start().await;
    let (url, token) = paired_phone(&d).await;
    let native = NativeSessionRef::new(AgentKind::Claude, "notification-turn");
    assert_eq!(
        d.call(Request::SetSharing {
            native: native.clone(),
            shared: true
        })
        .await,
        Response::Ok
    );
    let response = d
        .call(Request::Ingest {
            session: styr_core::ipc::SessionUpdate::for_native(native),
            source: EventSource::Hook,
            events: [
                "First answer\n\n```sh\ngit status\n```\n\nNext:\n- Show changes",
                "A newer answer",
            ]
            .into_iter()
            .map(|text| EventKind::TurnEnded {
                turn: None,
                reason: TurnEndReason::EndTurn,
                last_message: Some(text.into()),
            })
            .collect(),
        })
        .await;
    let Response::Ingested { session, seqs } = response else {
        panic!("{response:?}")
    };
    let brief = format!("{}/v1/brief/{session}", http_base(&url));
    let client = reqwest::Client::new();
    let get = |url: String| client.get(url).bearer_auth(&token).send();
    let preview: Value = get(brief.clone()).await.unwrap().json().await.unwrap();
    assert!(preview.get("answer").is_none());
    let expanded = format!("{brief}?expanded=true&turn={}", seqs[0]);
    assert_eq!(client.get(&expanded).send().await.unwrap().status(), 401);
    let card: Value = get(expanded)
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        card["answer"]
            .as_str()
            .unwrap()
            .contains("```sh\ngit status\n```")
    );
    assert_eq!(card["next_steps"], json!(["Show changes"]));
    assert_eq!(
        get(format!("{brief}?expanded=true&turn=9999"))
            .await
            .unwrap()
            .status(),
        404
    );
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn phone_team_admin_changes_need_an_owner_decision() {
    use styr_core::team::{AdminRequest, AdminStatus, PendingAdminRequests, TeamPeople};
    let d = Daemon::start().await;
    let owner = add_team_person(&d, "Owner", "owner").await;
    let member = add_team_person(&d, "Member", "member").await;
    enable_team_mode(&d).await;
    let (url, owner_phone) = pair_for_person(&d, &owner.id).await;
    let (_, member_phone) = pair_for_person(&d, &member.id).await;
    let base = http_base(&url);
    let path = format!("{base}/v1/admin/requests");
    let http = reqwest::Client::new();
    let proposal =
        json!({"type":"add_person", "name":"New", "role":"member", "email":"new@example.org"});
    let create = |token: &str| http.post(&path).bearer_auth(token).json(&proposal).send();
    let decide = |id: &str, token: &str, decision: &str| {
        http.post(format!("{path}/{id}/decision"))
            .bearer_auth(token)
            .json(&json!({"decision":decision}))
            .send()
    };
    assert_eq!(create(&member_phone.token).await.unwrap().status(), 403);
    let response = create(&owner_phone.token).await.unwrap();
    assert_eq!(response.status(), 202);
    let first: AdminRequest = response.json().await.unwrap();
    assert_eq!(first.status, AdminStatus::Pending);
    let list: PendingAdminRequests = http
        .get(&path)
        .bearer_auth(&owner_phone.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list.requests, [first.clone()]);
    assert_eq!(
        decide(&first.id, &member_phone.token, "approve")
            .await
            .unwrap()
            .status(),
        403
    );
    let denied: AdminRequest = decide(&first.id, &owner_phone.token, "deny")
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(denied.status, AdminStatus::Denied);

    let second: AdminRequest = create(&owner_phone.token)
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let people = || {
        http.get(format!("{base}/v1/people"))
            .bearer_auth(&member_phone.token)
            .send()
    };
    let before: TeamPeople = people().await.unwrap().json().await.unwrap();
    assert!(!before.people.iter().any(|p| p.name == "New"));
    let approved: AdminRequest = decide(&second.id, &owner_phone.token, "approve")
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(approved.status, AdminStatus::Approved);
    let after: TeamPeople = people().await.unwrap().json().await.unwrap();
    assert_eq!(
        after
            .people
            .iter()
            .filter(|p| p.email.as_deref() == Some("new@example.org"))
            .count(),
        1
    );
    assert_eq!(
        decide(&second.id, &owner_phone.token, "approve")
            .await
            .unwrap()
            .status(),
        404
    );

    let Response::Audit { entries } = d
        .call(Request::Audit {
            since_ms: 0,
            limit: 50,
            person: None,
        })
        .await
    else {
        panic!("missing audit")
    };
    for (id, verdict) in [(&first.id, "denied"), (&second.id, "approved")] {
        assert!(
            entries
                .iter()
                .any(|e| e.detail.contains(id) && e.detail.contains("submitted"))
        );
        assert!(
            entries
                .iter()
                .any(|e| e.detail.contains(id) && e.detail.contains(verdict))
        );
    }
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn android_push_registers_sends_a_test_and_forgets_an_unregistered_token() {
    use axum::{Json, Router, http::HeaderMap, routing::post};

    let (observed, mut deliveries) = tokio::sync::mpsc::unbounded_channel();
    let relay = Router::new()
        .route(
            "/v1/register",
            post(|| async { Json(json!({"install_id": "install", "secret": "secret"})) }),
        )
        .route(
            "/v1/fcm",
            post(move |headers: HeaderMap, Json(body): Json<Value>| {
                let observed = observed.clone();
                async move {
                    assert_eq!(headers["authorization"], "Bearer install.secret");
                    observed.send(body).unwrap();
                    Json(json!({"result": "bad_token", "reason": "UNREGISTERED"}))
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let relay_task = tokio::spawn(async move { axum::serve(listener, relay).await.unwrap() });

    let d = Daemon::start().await;
    assert!(matches!(
        d.call(Request::PushRelay { url }).await,
        Response::PushStatus {
            configured: true,
            ..
        }
    ));
    let (ws_url, token) = paired_phone(&d).await;
    let mut ws = connect(&ws_url, &token).await.unwrap();
    let ServerMsg::Hello { host, .. } = recv(&mut ws).await else {
        panic!("expected hello")
    };
    assert!(matches!(recv(&mut ws).await, ServerMsg::Sessions { .. }));
    send(&mut ws, json!({
        "type": "register_push", "platform": "fcm", "token": "FCM:Mixed-Case", "env": "production"
    })).await;
    // The following response arrives after the registration has been handled.
    send(&mut ws, json!({"type": "get_usage"})).await;
    assert!(matches!(recv(&mut ws).await, ServerMsg::Usage { .. }));

    assert!(
        matches!(d.call(Request::PushStatus).await, Response::PushStatus {
        devices_with_token, ..
    } if devices_with_token == ["Test iPhone (fcm)"])
    );
    assert!(
        matches!(d.call(Request::PushTest).await, Response::PushResults { results }
        if results.len() == 1 && results[0].1.contains("UNREGISTERED"))
    );
    assert_eq!(
        deliveries.try_recv().unwrap(),
        json!({
            "platform": "fcm", "token": "FCM:Mixed-Case", "collapse_key": "styrman-test",
            "data": {"title": "Styrman", "body": "Push notifications work.", "category": "", "session": "", "machine": host}
        })
    );
    assert!(
        matches!(d.call(Request::PushStatus).await, Response::PushStatus {
        devices_with_token, ..
    } if devices_with_token.is_empty())
    );
    drop(ws);
    d.stop().await;
    relay_task.abort();
}

/// A failed answer (nothing waiting, or a race lost) is not audited as an approval.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_resolved_answers_are_audited() {
    let d = Daemon::start().await;
    let (ws_url, token) = paired_phone(&d).await;
    let base = http_base(&ws_url);
    d.call(Request::SetSharing {
        native: NativeSessionRef::new(AgentKind::Claude, "s1"),
        shared: true,
    })
    .await;
    d.ingest(
        "s1",
        vec![EventKind::PermissionRequested {
            request: RequestId::from("r-1"),
            call: None,
            reason: None,
            options: vec![PermissionOption {
                id: "allow".into(),
                label: "Allow".into(),
                kind: OptionKind::AllowOnce,
            }],
            expires_at_ms: None,
            tool: ToolInfo {
                name: "Bash".into(),
                kind: ToolKind::Execute,
                title: "ls".into(),
                input: json!({"command": "ls"}),
                locations: vec![],
            },
            decided_by: None,
            command_comparison: None,
        }],
    )
    .await;
    let mut ws = connect(&ws_url, &token).await.unwrap();
    let _hello = recv(&mut ws).await;
    let ServerMsg::Sessions { sessions } = recv(&mut ws).await else {
        panic!()
    };
    let sid = sessions[0].id.clone();

    // No agent is waiting on r-1, so both answers fail.
    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/permission/{sid}/r-1"))
        .bearer_auth(&token)
        .json(&json!({"option": "allow"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 409);
    send(
        &mut ws,
        json!({"type": "command", "session": sid, "command": {"type": "resolve_permission", "request": "r-1", "option": "allow"}}),
    )
    .await;
    assert!(matches!(recv(&mut ws).await, ServerMsg::Error { .. }));

    let Response::Audit { entries } = d
        .call(Request::Audit {
            since_ms: 0,
            limit: 100,
            person: None,
        })
        .await
    else {
        panic!()
    };
    assert!(
        !entries
            .iter()
            .any(|e| e.kind == styr_core::audit::AuditKind::Approve),
        "{entries:?}"
    );
}

/// The next sailing board a phone receives.
async fn sail_board(
    ws: &mut Ws,
) -> (
    Option<String>,
    Vec<styr_core::phone::SailEntry>,
    Option<u32>,
) {
    loop {
        if let ServerMsg::SailBoard {
            workspace,
            entries,
            place,
            ..
        } = recv(ws).await
        {
            return (workspace, entries, place);
        }
    }
}

/// The sailing game's leaderboard: per team-mode workspace, each person's best run,
/// seen by the workspace's people and the owner; nothing kept anywhere else.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sailing_runs_make_a_board_per_workspace() {
    let d = Daemon::start().await;
    let owner = add_team_person(&d, "Ana", "owner").await;
    let member = add_team_person(&d, "Mia", "member").await;
    let viewer = add_team_person(&d, "Vik", "viewer").await;
    let outsider = add_team_person(&d, "Ola", "member").await;
    let cwd = d.paths.data_dir.join("harbour");
    std::fs::create_dir(&cwd).unwrap();
    assert_eq!(
        d.call(Request::AddWorkspace {
            path: cwd.clone(),
            name: Some("Harbour".into())
        })
        .await,
        Response::Ok
    );
    for person in [&member, &viewer] {
        assert_eq!(
            d.call(Request::SetWorkspacePerson {
                workspace: "Harbour".into(),
                person: person.id.clone(),
                approver: false,
                remove: false,
            })
            .await,
            Response::Ok
        );
    }
    let native = NativeSessionRef::new(AgentKind::Claude, "sail-session");
    let mut update = styr_core::ipc::SessionUpdate::for_native(native.clone());
    update.cwd = Some(cwd.clone());
    let Response::Ingested { session, .. } = d
        .call(Request::Ingest {
            session: update,
            source: EventSource::Hook,
            events: vec![user("work")],
        })
        .await
    else {
        panic!("no session")
    };
    assert_eq!(
        d.call(Request::SetSharing {
            native,
            shared: true
        })
        .await,
        Response::Ok
    );
    // A session outside any workspace.
    let elsewhere = team_test_session(&d).await;

    // Personal mode: no board, and a run is kept nowhere.
    let (url, token) = paired_phone(&d).await;
    let mut personal = open_team_socket(&url, &token).await;
    send(
        &mut personal,
        json!({"type": "post_sail_run", "session": session, "miles": 9.0, "coins": 1}),
    )
    .await;
    assert_eq!(sail_board(&mut personal).await, (None, vec![], None));

    enable_team_mode(&d).await;
    let (url, member_phone) = pair_for_person(&d, &member.id).await;
    let mut member_ws = open_team_socket(&url, &member_phone.token).await;
    send(
        &mut member_ws,
        json!({"type": "get_sail_board", "session": session}),
    )
    .await;
    assert_eq!(
        sail_board(&mut member_ws).await,
        (Some("Harbour".into()), vec![], None)
    );
    for (miles, coins) in [(3.0, 2), (1.0, 8)] {
        send(
            &mut member_ws,
            json!({"type": "post_sail_run", "session": session, "miles": miles, "coins": coins}),
        )
        .await;
        let (_, entries, place) = sail_board(&mut member_ws).await;
        assert_eq!(place, Some(1));
        assert_eq!(entries.len(), 1, "only the best run counts");
        assert_eq!((entries[0].miles, entries[0].coins), (3.0, 2));
        assert!(entries[0].me && entries[0].name == "Mia");
    }
    // Nonsense is refused.
    send(
        &mut member_ws,
        json!({"type": "post_sail_run", "session": session, "miles": -1.0, "coins": 0}),
    )
    .await;
    assert!(matches!(
        recv(&mut member_ws).await,
        ServerMsg::Error { .. }
    ));

    // A viewer may post their own run.
    let (url, viewer_phone) = pair_for_person(&d, &viewer.id).await;
    let mut viewer_ws = open_team_socket(&url, &viewer_phone.token).await;
    send(
        &mut viewer_ws,
        json!({"type": "post_sail_run", "session": session, "miles": 4.5, "coins": 0}),
    )
    .await;
    let (_, entries, place) = sail_board(&mut viewer_ws).await;
    assert_eq!(place, Some(1));
    let names: Vec<_> = entries
        .iter()
        .map(|e| (e.rank, e.name.as_str(), e.me))
        .collect();
    assert_eq!(names, vec![(1, "Vik", true), (2, "Mia", false)]);

    // Someone outside the workspace sees no board, and their run isn't kept.
    let (url, outsider_phone) = pair_for_person(&d, &outsider.id).await;
    let mut outsider_ws = open_team_socket(&url, &outsider_phone.token).await;
    send(
        &mut outsider_ws,
        json!({"type": "post_sail_run", "session": session, "miles": 50.0, "coins": 0}),
    )
    .await;
    assert_eq!(sail_board(&mut outsider_ws).await, (None, vec![], None));

    // The owner sees it; a session outside any workspace has none.
    let (url, owner_phone) = pair_for_person(&d, &owner.id).await;
    let mut owner_ws = open_team_socket(&url, &owner_phone.token).await;
    send(
        &mut owner_ws,
        json!({"type": "get_sail_board", "session": session}),
    )
    .await;
    let (workspace, entries, place) = sail_board(&mut owner_ws).await;
    assert_eq!(workspace.as_deref(), Some("Harbour"));
    assert_eq!(place, None);
    assert_eq!(entries.len(), 2);
    assert!(entries.iter().all(|e| !e.me && e.name != "Ola"));
    send(
        &mut owner_ws,
        json!({"type": "get_sail_board", "session": elsewhere}),
    )
    .await;
    assert_eq!(sail_board(&mut owner_ws).await, (None, vec![], None));
    d.stop().await;
}

/// A repository with a commit and `jobs` as its jobs file.
fn jobs_repo(dir: &std::path::Path, jobs: &str) {
    std::fs::create_dir_all(dir.join(".styrman")).unwrap();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["init", "-q", "-b", "main"]);
    std::fs::write(dir.join("README"), "hi\n").unwrap();
    git(&["add", "-A"]);
    git(&["commit", "-q", "-m", "first"]);
    std::fs::write(dir.join(".styrman/jobs.toml"), jobs).unwrap();
}

/// The next `jobs` message a phone receives that `pred` accepts.
async fn jobs_msg(
    ws: &mut Ws,
    pred: impl Fn(&[styr_core::jobs::JobInfo], &[styr_core::jobs::JobRun]) -> bool,
) -> (
    Vec<styr_core::jobs::JobInfo>,
    Vec<styr_core::jobs::JobRun>,
    Vec<styr_core::jobs::JobsFileError>,
    Vec<styr_core::jobs::JobsFilePending>,
) {
    loop {
        match recv(ws).await {
            ServerMsg::Jobs {
                jobs,
                runs,
                errors,
                pending,
            } if pred(&jobs, &runs) => {
                return (jobs, runs, errors, pending);
            }
            ServerMsg::Error { message, .. } => panic!("{message}"),
            _ => {}
        }
    }
}

/// The next message that isn't a (broadcast) `jobs` list.
async fn not_jobs(ws: &mut Ws) -> ServerMsg {
    loop {
        match recv(ws).await {
            ServerMsg::Jobs { .. } => {}
            other => return other,
        }
    }
}

/// Recurring jobs (docs/jobs.md) over the phone protocol and `styr jobs`: the
/// list, pausing, a run that can't start, review refusals, a broken file, and in
/// team mode who sees and may act on which repository's jobs. No agent is ever
/// started here (the job's base branch doesn't exist).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recurring_jobs_over_the_phone() {
    use styr_core::jobs::{JobOutcome, JobsRequest, JobsResponse, TriggerKind};
    let d = Daemon::start().await;
    let root = d.paths.data_dir.canonicalize().unwrap();
    let inside = root.join("harbour/app");
    let outside = root.join("lab");
    let jobs = "[[job]]\nname = \"deps\"\nagent = \"claude\"\nschedule = \"daily 03:00\"\nbase = \"nope\"\nprompt = \"Update deps.\"\n\n[[job]]\nname = \"qc\"\nagent = \"codex\"\nwatch = \"data/in\"\nprompt = \"QC.\"\n";
    jobs_repo(&inside, jobs);
    jobs_repo(&outside, jobs);
    let inside_s = inside.to_string_lossy().into_owned();
    let outside_s = outside.to_string_lossy().into_owned();

    // `styr jobs check`.
    let Response::Jobs {
        jobs: JobsResponse::Check { jobs: checked },
    } = d
        .call(Request::Jobs {
            jobs: JobsRequest::Check {
                repo: outside_s.clone(),
            },
        })
        .await
    else {
        panic!()
    };
    assert_eq!(checked.len(), 2);
    assert_eq!(checked[0].next.len(), 3);
    assert!(checked[1].trigger.starts_with("watch data/in"));

    let (url, token) = paired_phone(&d).await;
    let mut ws = open_team_socket(&url, &token).await;
    send(&mut ws, json!({"type": "get_jobs", "repo": inside_s})).await;
    // The answer (not a broadcast of every repository's jobs).
    let (list, runs, errors, pending) = jobs_msg(&mut ws, |j, _| {
        !j.is_empty() && j.iter().all(|j| j.repo == inside_s)
    })
    .await;
    assert_eq!(list.len(), 2);
    assert!(runs.is_empty() && errors.is_empty());
    assert_eq!(list[0].repo, inside_s);
    assert_eq!(list[0].repo_name, "app");
    assert_eq!(list[0].trigger, TriggerKind::Schedule);
    // A jobs file nobody accepted: nothing in it runs or can be run.
    assert!(
        list.iter()
            .all(|j| j.waiting_acceptance && j.next_run_ms.is_none())
    );
    assert_eq!(pending.len(), 1);
    assert!(
        pending[0].first && pending[0].changes.len() == 2,
        "{pending:?}"
    );
    send(
        &mut ws,
        json!({"type": "run_job_now", "repo": inside_s, "job": "deps"}),
    )
    .await;
    let ServerMsg::Error { message, .. } = not_jobs(&mut ws).await else {
        panic!()
    };
    assert!(message.contains("nobody has accepted it"), "{message}");
    send(
        &mut ws,
        json!({"type": "accept_jobs_file", "repo": inside_s, "sha256": pending[0].sha256}),
    )
    .await;
    let (list, _, _, pending) = jobs_msg(&mut ws, |j, _| {
        j.iter()
            .any(|j| j.repo == inside_s && !j.waiting_acceptance)
    })
    .await;
    assert!(pending.iter().all(|p| p.repo != inside_s));
    assert!(list[0].next_run_ms.is_some());
    assert_eq!(list[1].watch.as_deref(), Some("data/in"));
    assert_eq!(list[1].min_gap_minutes, Some(30));

    send(
        &mut ws,
        json!({"type": "pause_job", "repo": inside_s, "job": "deps", "paused": true}),
    )
    .await;
    let (list, ..) = jobs_msg(&mut ws, |j, _| j.iter().any(|j| j.paused)).await;
    let deps = list
        .iter()
        .find(|j| j.name == "deps" && j.repo == inside_s)
        .unwrap();
    assert_eq!(deps.next_run_ms, None);

    // Run by hand (paused or not): the base doesn't exist, so it fails at once.
    send(
        &mut ws,
        json!({"type": "run_job_now", "repo": inside_s, "job": "deps"}),
    )
    .await;
    let (_, runs, ..) = jobs_msg(&mut ws, |_, r| {
        r.iter().any(|r| r.outcome == JobOutcome::Failed)
    })
    .await;
    let run = runs[0].clone();
    assert!(
        run.reason.as_deref().unwrap().contains("no branch nope"),
        "{run:?}"
    );
    assert!(!run.needs_review && run.branch.is_none() && run.session.is_none());
    for t in ["approve_job_run", "discard_job_run", "get_job_run_diff"] {
        send(&mut ws, json!({"type": t, "run": run.id})).await;
        let ServerMsg::Error { message, .. } = not_jobs(&mut ws).await else {
            panic!("{t}")
        };
        assert!(
            message.contains("nothing to") || message.contains("no branch"),
            "{t}: {message}"
        );
    }
    send(
        &mut ws,
        json!({"type": "run_job_now", "repo": inside_s, "job": "nope"}),
    )
    .await;
    let ServerMsg::Error { message, .. } = not_jobs(&mut ws).await else {
        panic!()
    };
    assert!(message.contains("no job \"nope\""), "{message}");

    // A broken file shows as an error beside the others.
    send(&mut ws, json!({"type": "get_jobs", "repo": outside_s})).await;
    jobs_msg(&mut ws, |j, _| j.iter().any(|j| j.repo == outside_s)).await;
    std::fs::write(
        outside.join(".styrman/jobs.toml"),
        "[[job]]\nnmae = \"x\"\n",
    )
    .unwrap();
    send(&mut ws, json!({"type": "get_jobs"})).await;
    let (list, _, errors, _) = jobs_msg(&mut ws, |j, _| j.iter().all(|j| j.repo == inside_s)).await;
    assert_eq!(list.len(), 2);
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(errors[0].message.contains("did you mean \"name\""));
    std::fs::write(outside.join(".styrman/jobs.toml"), jobs).unwrap();

    // Team mode: a member sees only their workspace's jobs and can't act; an
    // approver acts only in their workspaces.
    let _owner = add_team_person(&d, "Ana", "owner").await;
    let member = add_team_person(&d, "Mia", "member").await;
    let approver = add_team_person(&d, "Abe", "approver").await;
    assert_eq!(
        d.call(Request::AddWorkspace {
            path: root.join("harbour"),
            name: Some("Harbour".into())
        })
        .await,
        Response::Ok
    );
    for (p, a) in [(&member, false), (&approver, true)] {
        assert_eq!(
            d.call(Request::SetWorkspacePerson {
                workspace: "Harbour".into(),
                person: p.id.clone(),
                approver: a,
                remove: false,
            })
            .await,
            Response::Ok
        );
    }
    enable_team_mode(&d).await;
    let (url, member_phone) = pair_for_person(&d, &member.id).await;
    let mut member_ws = open_team_socket(&url, &member_phone.token).await;
    send(&mut member_ws, json!({"type": "get_jobs"})).await;
    let (list, runs, ..) = jobs_msg(&mut member_ws, |j, _| !j.is_empty()).await;
    assert!(list.iter().all(|j| j.repo == inside_s), "{list:?}");
    assert_eq!(runs.len(), 1);
    // A member can't make another repository's jobs live by asking about it,
    // nor learn whether a path exists by trying to act on it.
    let secret = root.join("secret");
    jobs_repo(&secret, jobs);
    send(
        &mut member_ws,
        json!({"type": "get_jobs", "repo": secret.to_string_lossy()}),
    )
    .await;
    let ServerMsg::Error { message, .. } = not_jobs(&mut member_ws).await else {
        panic!()
    };
    assert!(
        message.contains("isn't in one of your workspaces"),
        "{message}"
    );
    for (t, repo) in [
        ("run_job_now", "/no/such/repo"),
        ("pause_job", "/no/such/repo"),
        ("accept_jobs_file", inside_s.as_str()),
    ] {
        send(
            &mut member_ws,
            json!({"type": t, "repo": repo, "job": "deps", "paused": true, "sha256": "x"}),
        )
        .await;
        let ServerMsg::Error { message, .. } = not_jobs(&mut member_ws).await else {
            panic!("{t}")
        };
        assert!(message.starts_with("Not allowed:"), "{t}: {message}");
    }
    send(
        &mut member_ws,
        json!({"type": "run_job_now", "repo": inside_s, "job": "deps"}),
    )
    .await;
    let reply = not_jobs(&mut member_ws).await;
    assert!(
        matches!(&reply, ServerMsg::Error { message, .. } if message.starts_with("Not allowed:")),
        "{reply:?}"
    );
    let (url, approver_phone) = pair_for_person(&d, &approver.id).await;
    let mut approver_ws = open_team_socket(&url, &approver_phone.token).await;
    send(
        &mut approver_ws,
        json!({"type": "pause_job", "repo": outside_s, "job": "deps", "paused": true}),
    )
    .await;
    let ServerMsg::Error { message, .. } = not_jobs(&mut approver_ws).await else {
        panic!()
    };
    assert!(
        message.contains("isn't in one of your workspaces"),
        "{message}"
    );
    send(
        &mut approver_ws,
        json!({"type": "pause_job", "repo": inside_s, "job": "deps", "paused": false}),
    )
    .await;
    let (list, ..) = jobs_msg(&mut approver_ws, |j, _| {
        j.iter().any(|j| j.name == "deps" && !j.paused)
    })
    .await;
    assert!(list.iter().all(|j| j.repo == inside_s));
    // An approver outside their workspaces: refused before the path is looked at.
    send(
        &mut approver_ws,
        json!({"type": "run_job_now", "repo": "/no/such/repo", "job": "deps"}),
    )
    .await;
    let ServerMsg::Error { message, .. } = not_jobs(&mut approver_ws).await else {
        panic!()
    };
    assert!(
        message.contains("isn't in one of your workspaces"),
        "{message}"
    );
    // The member's question didn't register the secret repository.
    let (url, owner_phone) = pair_for_person(&d, &_owner.id).await;
    let mut owner_ws = open_team_socket(&url, &owner_phone.token).await;
    send(&mut owner_ws, json!({"type": "get_jobs"})).await;
    let (list, ..) = jobs_msg(&mut owner_ws, |j, _| !j.is_empty()).await;
    let secret_s = secret.to_string_lossy();
    assert!(list.iter().all(|j| j.repo != secret_s), "{list:?}");
    d.stop().await;
}

#[tokio::test]
async fn phone_reviews_a_saved_session_branch_without_launching_an_agent() {
    let d = Daemon::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().canonicalize().unwrap();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "user.name=Test User",
                "-c",
                "user.email=test@example.com",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["commit", "--allow-empty", "-qm", "base"]);
    let base = git(&["rev-parse", "HEAD"]);
    let sid = SessionId::generate();
    let branch = "styrman/claude-test";
    let tree = repo.join(".git/styrman-worktrees").join(sid.as_str());
    git(&["worktree", "add", "-qb", branch, tree.to_str().unwrap()]);
    std::fs::write(tree.join("change"), "agent").unwrap();
    let tree_out = std::process::Command::new("git")
        .arg("-C")
        .arg(&tree)
        .args(["add", "change"])
        .status()
        .unwrap();
    assert!(tree_out.success());
    git(&["-C", tree.to_str().unwrap(), "commit", "-qm", "change"]);
    let row = json!({
        "info": {"session": sid, "agent": "claude", "repo": repo, "branch": branch,
                 "base": "main", "commits": 0, "ready": false, "checks": null, "review": null},
        "tree": tree, "base_commit": base, "checked_tip": null
    });
    rusqlite::Connection::open(&d.paths.db)
        .unwrap()
        .execute(
            "INSERT INTO session_branches VALUES (?1, ?2, 0)",
            [sid.as_str(), &row.to_string()],
        )
        .unwrap();

    let owner = add_team_person(&d, "Branch owner", "owner").await;
    let member = add_team_person(&d, "Branch member", "member").await;
    assert_eq!(
        d.call(Request::AddWorkspace {
            path: repo.clone(),
            name: Some("Branch repo".into())
        })
        .await,
        Response::Ok
    );
    assert_eq!(
        d.call(Request::SetWorkspacePerson {
            workspace: "Branch repo".into(),
            person: member.id.clone(),
            approver: false,
            remove: false,
        })
        .await,
        Response::Ok
    );
    enable_team_mode(&d).await;

    let (url, phone) = pair_for_person(&d, &member.id).await;
    let mut ws = open_team_socket(&url, &phone.token).await;
    send(&mut ws, json!({"type": "get_session_branches"})).await;
    let ServerMsg::SessionBranches { branches } = not_jobs(&mut ws).await else {
        panic!()
    };
    assert_eq!(branches.len(), 1);
    assert!(branches[0].ready);
    assert_eq!(branches[0].commits, 1);
    send(
        &mut ws,
        json!({"type": "review_session_branch", "session": sid, "action": "discard"}),
    )
    .await;
    assert!(matches!(not_jobs(&mut ws).await, ServerMsg::Error { .. }));
    assert!(tree.is_dir());

    let (url, phone) = pair_for_person(&d, &owner.id).await;
    let mut ws = open_team_socket(&url, &phone.token).await;
    send(
        &mut ws,
        json!({"type": "review_session_branch", "session": sid, "action": "apply"}),
    )
    .await;
    let reviewed = not_jobs(&mut ws).await;
    let ServerMsg::SessionBranchReviewed { result } = reviewed else {
        panic!("expected branch review, got {reviewed:?}")
    };
    assert_eq!(
        result.branch.review,
        Some(styr_core::jobs::JobReview::Merged)
    );
    assert!(!tree.exists());
    assert_eq!(
        std::fs::read_to_string(repo.join("change")).unwrap(),
        "agent"
    );
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn routing_and_usage_report_phone_protocol() {
    let d = Daemon::start().await;
    let (code, _, urls) = d.pairing().await;
    let url = &urls[0];
    let paired: PairResponse = pair(&d, &http_base(url), &code).await.json().await.unwrap();
    let mut ws = connect(url, &paired.token).await.unwrap();
    assert!(matches!(recv(&mut ws).await, ServerMsg::Hello { .. }));
    assert!(matches!(recv(&mut ws).await, ServerMsg::Sessions { .. }));

    send(&mut ws, json!({"type":"get_routing"})).await;
    let ServerMsg::Routing { routing } = recv(&mut ws).await else {
        panic!("expected routing")
    };
    assert_eq!(routing.rules.len(), 9);
    assert!(routing.rules.iter().all(|r| !r.overridden));
    assert_eq!(routing.bias.to_string(), "light");

    send(
        &mut ws,
        json!({"type":"set_routing_rule","kind":"hands_on_code","agent":"codex",
               "model":"gpt-5","effort":"high"}),
    )
    .await;
    let ServerMsg::Routing { routing } = recv(&mut ws).await else {
        panic!("expected routing")
    };
    let row = routing
        .rules
        .iter()
        .find(|r| r.kind.name() == "hands-on-code")
        .unwrap();
    assert!(row.overridden);
    assert_eq!(row.model.as_deref(), Some("gpt-5"));
    assert_eq!(row.effort.as_deref(), Some("high"));

    // The daemon's validation text reaches the phone.
    send(
        &mut ws,
        json!({"type":"set_routing_rule","kind":"drive","agent":"claude",
               "model":"gpt-5","effort":"medium"}),
    )
    .await;
    let ServerMsg::Error { message, .. } = recv(&mut ws).await else {
        panic!("expected a validation error")
    };
    assert!(message.contains("unknown model"), "{message}");

    send(&mut ws, json!({"type":"set_routing_bias","bias":"strong"})).await;
    let ServerMsg::Routing { routing } = recv(&mut ws).await else {
        panic!("expected routing")
    };
    assert_eq!(routing.bias.to_string(), "strong");

    send(&mut ws, json!({"type":"reset_routing"})).await;
    let ServerMsg::Routing { routing } = recv(&mut ws).await else {
        panic!("expected routing")
    };
    assert!(routing.rules.iter().all(|r| !r.overridden));
    assert_eq!(routing.bias.to_string(), "strong", "reset keeps the bias");

    send(
        &mut ws,
        json!({"type":"get_usage_report","tz_offset_minutes":120}),
    )
    .await;
    let ServerMsg::UsageReport { report } = recv(&mut ws).await else {
        panic!("expected a usage report")
    };
    assert_eq!(report.days.len(), 14);
    assert!(report.today.is_empty() && report.week.is_empty());
    drop(ws);
    d.stop().await;
}

#[tokio::test]
async fn phone_dismisses_a_long_session_warning() {
    use styr_core::{adapter::RawHook, ipc::Request};
    use styr_testkit::ClaudeScript;
    let d = Daemon::start().await;
    let dir = tempfile::tempdir().unwrap();
    let transcript = dir.path().join("fake.jsonl");
    std::fs::write(
        &transcript,
        include_bytes!("fixtures/long-session-claude.jsonl"),
    )
    .unwrap();
    // Recorded on claude-opus-5-5: measure against 200k as when it was recorded.
    d.call(Request::LongSessionConfig {
        set: Some(("window:claude-opus-5-5".into(), "200000".into())),
    })
    .await;
    let mut agent = ClaudeScript::new("dismiss-api", dir.path().to_string_lossy());
    for (event, mut payload) in [
        agent.start(),
        agent.prompt("/styr"),
        agent.prompt("Finish the review"),
    ] {
        payload["transcript_path"] = json!(transcript);
        d.call(Request::Hook {
            hook: RawHook {
                agent: AgentKind::Claude,
                event,
                payload,
                launched_by_styr: false,
                agent_pid: None,
                launch_id: None,
                agent_version: None,
                hook_timeout_secs: None,
            },
        })
        .await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (event, mut payload) = agent.stop("Review done");
    payload["transcript_path"] = json!(transcript);
    d.call(Request::Hook {
        hook: RawHook {
            agent: AgentKind::Claude,
            event,
            payload,
            launched_by_styr: false,
            agent_pid: None,
            launch_id: None,
            agent_version: None,
            hook_timeout_secs: None,
        },
    })
    .await;

    let (ws_url, token) = paired_phone(&d).await;
    let mut ws = connect(&ws_url, &token).await.unwrap();
    // Hello, then the session list (with the 65% warning once the Stop is processed).
    let mut sid = None;
    for _ in 0..100 {
        send(&mut ws, json!({"type": "list_sessions"})).await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline {
            let Ok(msg) = tokio::time::timeout(Duration::from_millis(300), recv(&mut ws)).await
            else {
                break;
            };
            if let ServerMsg::Sessions { sessions } = msg
                && let Some(s) = sessions
                    .iter()
                    .find(|s| s.long_session.as_ref().is_some_and(|l| l.warning.is_some()))
            {
                sid = Some(s.id.clone());
            }
        }
        if sid.is_some() {
            break;
        }
    }
    let sid = sid.expect("a long-session warning is offered");

    send(
        &mut ws,
        json!({"type": "dismiss_long_session", "session": sid}),
    )
    .await;
    let mut cleared = false;
    for _ in 0..50 {
        let Ok(msg) = tokio::time::timeout(Duration::from_millis(300), recv(&mut ws)).await else {
            continue;
        };
        match msg {
            ServerMsg::SessionUpdated { session } if session.id == sid => {
                cleared = session
                    .long_session
                    .as_ref()
                    .is_none_or(|l| l.warning.is_none());
                if cleared {
                    break;
                }
            }
            ServerMsg::Error { message, .. } => panic!("{message}"),
            _ => {}
        }
    }
    assert!(cleared, "the warning is cleared for the session");

    // An unknown session is an error reply, not a silent success.
    send(
        &mut ws,
        json!({"type": "dismiss_long_session", "session": "nope"}),
    )
    .await;
    loop {
        if matches!(recv(&mut ws).await, ServerMsg::Error { .. }) {
            break;
        }
    }
}

fn turn_end() -> EventKind {
    EventKind::TurnEnded {
        turn: None,
        reason: TurnEndReason::EndTurn,
        last_message: Some("Done.\n\nNext:\n- Run the tests".into()),
    }
}

/// A shared session with one finished turn (seq 2), a paired phone and its session id.
async fn finished_turn(d: &Daemon, native: &str) -> (String, String, String, u64) {
    d.call(Request::SetSharing {
        native: NativeSessionRef::new(AgentKind::Claude, native),
        shared: true,
    })
    .await;
    d.ingest(native, vec![user("go"), turn_end()]).await;
    let (ws_url, token) = paired_phone(d).await;
    let mut ws = connect(&ws_url, &token).await.unwrap();
    let _hello = recv(&mut ws).await;
    let ServerMsg::Sessions { sessions } = recv(&mut ws).await else {
        panic!()
    };
    (
        http_base(&ws_url),
        token,
        sessions[0].id.to_string(),
        sessions[0].last_seq,
    )
}

async fn post_step(base: &str, token: &str, sid: &str, turn: Option<u64>) -> (u16, Value) {
    let r = reqwest::Client::new()
        .post(format!("{base}/v1/prompt/{sid}"))
        .bearer_auth(token)
        .json(&json!({"text": "Run the tests", "turn": turn}))
        .send()
        .await
        .unwrap();
    (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
}

/// A next-step button carries its turn: current once, never twice; plain replies unchecked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn next_step_button_is_sent_once() {
    let d = Daemon::start().await;
    let (base, token, sid, last_seq) = finished_turn(&d, "steps-once").await;
    // The brief names the turn its buttons belong to.
    let brief: Value = reqwest::Client::new()
        .get(format!("{base}/v1/brief/{sid}"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    // The TurnEnded event (a status event may follow it): that is the turn's number.
    let turn = brief["next_steps_turn"].as_u64().expect("turn of the buttons");
    assert!(turn <= last_seq, "{brief}");
    let (status, body) = post_step(&base, &token, &sid, Some(turn)).await;
    assert_eq!(status, 200, "{body}");
    let (status, body) = post_step(&base, &token, &sid, Some(turn)).await;
    assert_eq!(status, 409, "{body}");
    assert!(body["error"].as_str().unwrap().contains("already sent"), "{body}");
    // A typed reply (no turn) is independent of the buttons.
    let (status, _) = post_step(&base, &token, &sid, None).await;
    assert_eq!(status, 200);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn next_step_button_is_refused_after_the_session_moved_on() {
    let d = Daemon::start().await;
    let (base, token, sid, turn) = finished_turn(&d, "steps-stale").await;
    d.ingest("steps-stale", vec![user("something else")]).await;
    let (status, body) = post_step(&base, &token, &sid, Some(turn)).await;
    assert_eq!(status, 409, "{body}");
    assert!(body["error"].as_str().unwrap().contains("out of date"), "{body}");
}

/// A regular prompt accepted after the turn (still queued, no message event yet) also
/// supersedes the button: the check is made where prompts are accepted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn next_step_button_is_refused_after_a_queued_prompt() {
    let d = Daemon::start().await;
    let (base, token, sid, turn) = finished_turn(&d, "steps-queued").await;
    let (status, _) = post_step(&base, &token, &sid, None).await;
    assert_eq!(status, 200);
    let (status, body) = post_step(&base, &token, &sid, Some(turn)).await;
    assert_eq!(status, 409, "{body}");
    assert!(body["error"].as_str().unwrap().contains("out of date"), "{body}");
}
