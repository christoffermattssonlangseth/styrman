//! The permission round-trip: a blocking `PermissionRequest` hook, answered from
//! the phone, by timeout, or abandoned (answered in the terminal).
//! Only the timeout test uses a short permission window.

mod common;
use common::*;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::time::{Duration, Instant};
use styr_core::adapter::RawHook;
use styr_core::event::*;
use styr_core::ids::*;
use styr_core::ipc::{Client, Request, Response};
use styr_core::phone::ServerMsg;

const TIMEOUT_SECS: u64 = 2;

async fn daemon(timeout: u64) -> Daemon {
    Daemon::start_with_adapters(vec![std::sync::Arc::new(
        styr_adapter_claude::ClaudeAdapter {
            config: styr_adapter_claude::ClaudeConfig {
                permission_timeout: Some(Duration::from_secs(timeout)),
            },
        },
    )])
    .await
}

fn hook(session: &str, event: &str, extra: Value) -> RawHook {
    let mut payload = json!({"session_id": session, "cwd": "/work/repo", "hook_event_name": event});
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

fn permission_hook(session: &str) -> RawHook {
    hook(
        session,
        "PermissionRequest",
        json!({"tool_name": "Bash", "tool_input": {"command": "rm -rf build"},
               "permission_suggestions": [{"type": "addRules", "rules": [{"toolName": "Bash", "ruleContent": "rm -rf build"}],
                                           "behavior": "allow", "destination": "localSettings"}]}),
    )
}

/// Send a hook the way `styr hook` does, on a blocking thread; returns its stdout JSON.
fn spawn_hook(d: &Daemon, h: RawHook) -> tokio::task::JoinHandle<Option<Value>> {
    let c = Client::new(&d.paths.socket).with_timeout(None);
    tokio::task::spawn_blocking(move || {
        styr_core::ipc::forward_hook(&c, h)
            .expect("hook call")
            .stdout
    })
}

async fn share(d: &Daemon, session: &str) {
    d.call(Request::Hook {
        hook: hook(session, "SessionStart", json!({"source": "startup"})),
    })
    .await;
    let r = d
        .call(Request::Hook {
            hook: hook(session, "UserPromptSubmit", json!({"prompt": "/styr"})),
        })
        .await;
    assert!(matches!(
        r,
        Response::HookReply {
            stdout: Some(_),
            ..
        }
    ));
}

/// Wait for the next `permission_requested` event on the phone; returns its request id.
async fn next_request(ws: &mut Ws) -> String {
    loop {
        if let ServerMsg::Event { event } = recv(ws).await
            && let EventKind::PermissionRequested {
                request, options, ..
            } = event.kind
        {
            assert_eq!(
                options.iter().map(|o| o.id.as_str()).collect::<Vec<_>>(),
                vec!["allow", "always", "deny"]
            );
            return request.to_string();
        }
    }
}

async fn next_resolution(ws: &mut Ws) -> (PermissionOutcome, Resolver) {
    let (_, outcome, by) = next_resolved_request(ws).await;
    (outcome, by)
}

async fn next_resolved_request(ws: &mut Ws) -> (String, PermissionOutcome, Resolver) {
    loop {
        if let ServerMsg::Event { event } = recv(ws).await
            && let EventKind::PermissionResolved {
                request,
                outcome,
                by,
                ..
            } = event.kind
        {
            return (request.to_string(), outcome, by);
        }
    }
}

async fn phone_on_session(d: &Daemon, session_native: &str) -> (Ws, String) {
    let (url, token) = paired_phone(d).await;
    let mut ws = connect(&url, &token).await.unwrap();
    recv(&mut ws).await; // hello
    let ServerMsg::Sessions { sessions } = recv(&mut ws).await else {
        panic!()
    };
    let s = sessions
        .iter()
        .find(|s| s.native_id == session_native)
        .expect("shared session listed");
    let sid = s.id.to_string();
    send(
        &mut ws,
        json!({"type": "subscribe", "session": sid, "since_seq": s.last_seq}),
    )
    .await;
    loop {
        if let ServerMsg::Subscribed { .. } = recv(&mut ws).await {
            break;
        }
    }
    (ws, sid)
}

/// Skip events and list updates until an error message arrives.
async fn expect_error(ws: &mut Ws) -> String {
    loop {
        match recv(ws).await {
            ServerMsg::Error { message, .. } => return message,
            ServerMsg::Event { .. } | ServerMsg::SessionUpdated { .. } => continue,
            other => panic!("unexpected {other:?}"),
        }
    }
}

async fn answer(ws: &mut Ws, sid: &str, request: &str, option: &str) {
    send(ws, json!({"type": "command", "session": sid,
                    "command": {"type": "resolve_permission", "request": request, "option": option}}))
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn phone_allows_once_and_always() {
    let d = daemon(60).await;
    share(&d, "s1").await;
    let (mut ws, sid) = phone_on_session(&d, "s1").await;

    // Allow once.
    let pending = spawn_hook(&d, permission_hook("s1"));
    let req = next_request(&mut ws).await;
    answer(&mut ws, &sid, &req, "allow").await;
    let out = pending.await.unwrap().expect("allow reply");
    assert_eq!(
        out,
        json!({"hookSpecificOutput": {"hookEventName": "PermissionRequest", "decision": {"behavior": "allow"}}})
    );
    let (outcome, by) = next_resolution(&mut ws).await;
    assert_eq!(
        outcome,
        PermissionOutcome::Selected {
            option: "allow".into(),
            kind: OptionKind::AllowOnce
        }
    );
    assert!(matches!(by, Resolver::Phone(_)));

    // Always: Claude's own suggestion comes back as updatedPermissions.
    let pending = spawn_hook(&d, permission_hook("s1"));
    let req = next_request(&mut ws).await;
    answer(&mut ws, &sid, &req, "always").await;
    let out = pending.await.unwrap().unwrap();
    let decision = &out["hookSpecificOutput"]["decision"];
    assert_eq!(decision["behavior"], "allow");
    assert_eq!(decision["updatedPermissions"][0]["type"], "addRules");

    // Deny, and a second answer to the same request is refused.
    let pending = spawn_hook(&d, permission_hook("s1"));
    let req = next_request(&mut ws).await;
    answer(&mut ws, &sid, &req, "nonsense").await;
    let msg = expect_error(&mut ws).await;
    assert!(
        msg.contains("not an option"),
        "unknown option is rejected: {msg}"
    );
    answer(&mut ws, &sid, &req, "deny").await;
    let out = pending.await.unwrap().unwrap();
    assert_eq!(out["hookSpecificOutput"]["decision"]["behavior"], "deny");
    answer(&mut ws, &sid, &req, "allow").await;
    let msg = expect_error(&mut ws).await;
    assert!(msg.contains("already answered or closed"), "{msg}");
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_answer_falls_back_to_the_terminal() {
    let d = daemon(TIMEOUT_SECS).await;
    share(&d, "s2").await;
    let (mut ws, _) = phone_on_session(&d, "s2").await;
    let started = Instant::now();
    let out = tokio::time::timeout(
        Duration::from_secs(15),
        spawn_hook(&d, permission_hook("s2")),
    )
    .await
    .expect("unanswered hook timed out")
    .unwrap();
    let waited = started.elapsed();
    assert_eq!(
        out, None,
        "timeout prints nothing: Claude shows its own prompt"
    );
    assert!(waited >= Duration::from_secs(TIMEOUT_SECS), "{waited:?}");
    next_request(&mut ws).await;
    assert_eq!(
        next_resolution(&mut ws).await,
        (PermissionOutcome::TimedOut, Resolver::Daemon)
    );
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hook_going_away_means_answered_in_the_terminal() {
    let d = daemon(60).await;
    share(&d, "s3").await;
    let (mut ws, sid) = phone_on_session(&d, "s3").await;

    // Like a hook process Claude killed: send the request, then hang up.
    let line = serde_json::to_string(&Request::Hook {
        hook: permission_hook("s3"),
    })
    .unwrap();
    let sock = d.paths.socket.clone();
    let stream = tokio::task::spawn_blocking(move || {
        let s = std::os::unix::net::UnixStream::connect(sock).unwrap();
        (&s).write_all(format!("{line}\n").as_bytes()).unwrap();
        s
    })
    .await
    .unwrap();
    let req = next_request(&mut ws).await;
    drop(stream);
    assert_eq!(
        next_resolution(&mut ws).await,
        (PermissionOutcome::Cancelled, Resolver::Terminal)
    );
    // The phone can no longer answer it.
    answer(&mut ws, &sid, &req, "allow").await;
    let msg = expect_error(&mut ws).await;
    assert!(msg.contains("already answered or closed"), "{msg}");
    d.stop().await;
}

fn parallel_permission_hooks(session: &str) -> [RawHook; 3] {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/claude-parallel-permissions.jsonl"
    );
    styr_testkit::load_fixture(path)
        .into_iter()
        .map(|(event, payload)| hook(session, &event, payload))
        .collect::<Vec<_>>()
        .try_into()
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn claude_tool_completion_keeps_the_other_bash_approval_answerable() {
    let d = daemon(60).await;
    let session = "parallel-bash";
    share(&d, session).await;
    let (mut ws, sid) = phone_on_session(&d, session).await;
    let [first, second, finished] = parallel_permission_hooks(session);
    let _first_hook = spawn_hook(&d, first);
    let first = next_request(&mut ws).await;
    let second_hook = spawn_hook(&d, second);
    let second = next_request(&mut ws).await;

    d.call(Request::Hook { hook: finished }).await;
    assert_eq!(
        next_resolved_request(&mut ws).await,
        (first, PermissionOutcome::Cancelled, Resolver::Terminal)
    );
    answer(&mut ws, &sid, &second, "allow").await;
    let (resolved, outcome, by) = next_resolved_request(&mut ws).await;
    assert_eq!(resolved, second);
    assert!(matches!(outcome, PermissionOutcome::Selected { .. }));
    assert!(matches!(by, Resolver::Phone(_)));
    let reply = second_hook
        .await
        .unwrap()
        .expect("phone answer reached the hook");
    assert_eq!(reply["hookSpecificOutput"]["decision"]["behavior"], "allow");
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn claude_tool_completion_closes_a_single_terminal_answer() {
    let d = daemon(60).await;
    let session = "single-bash";
    share(&d, session).await;
    let (mut ws, sid) = phone_on_session(&d, session).await;
    let [request, _, finished] = parallel_permission_hooks(session);
    let _pending = spawn_hook(&d, request);
    let request = next_request(&mut ws).await;

    d.call(Request::Hook { hook: finished }).await;
    assert_eq!(
        next_resolved_request(&mut ws).await,
        (
            request.clone(),
            PermissionOutcome::Cancelled,
            Resolver::Terminal
        )
    );
    answer(&mut ws, &sid, &request, "allow").await;
    let msg = expect_error(&mut ws).await;
    assert!(msg.contains("already answered or closed"), "{msg}");
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn claude_tool_completion_leaves_ambiguous_approvals_open() {
    let d = daemon(60).await;
    let session = "identical-bash";
    share(&d, session).await;
    let (mut ws, sid) = phone_on_session(&d, session).await;
    let [request, _, finished] = parallel_permission_hooks(session);
    let first_hook = spawn_hook(&d, request.clone());
    let first = next_request(&mut ws).await;
    let second_hook = spawn_hook(&d, request);
    let second = next_request(&mut ws).await;

    d.call(Request::Hook { hook: finished }).await;
    for (request, pending) in [(first, first_hook), (second, second_hook)] {
        answer(&mut ws, &sid, &request, "allow").await;
        let (resolved, outcome, by) = next_resolved_request(&mut ws).await;
        assert_eq!(resolved, request);
        assert!(matches!(outcome, PermissionOutcome::Selected { .. }));
        assert!(matches!(by, Resolver::Phone(_)));
        let reply = pending
            .await
            .unwrap()
            .expect("phone answer reached the hook");
        assert_eq!(reply["hookSpecificOutput"]["decision"]["behavior"], "allow");
    }
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn claude_tool_completion_leaves_approvals_open_when_a_record_is_missing() {
    let d = daemon(60).await;
    let session = "unrecorded-bash";
    let [request, _, finished] = parallel_permission_hooks(session);
    // The tracker sees the private request, but the daemon has no stored input.
    d.call(Request::Hook {
        hook: request.clone(),
    })
    .await;
    d.ingest(session, vec![EventKind::SharingChanged { shared: true }])
        .await;
    let (mut ws, sid) = phone_on_session(&d, session).await;
    let pending = spawn_hook(&d, request);
    let request = next_request(&mut ws).await;

    d.call(Request::Hook { hook: finished }).await;
    answer(&mut ws, &sid, &request, "allow").await;
    let (resolved, outcome, by) = next_resolved_request(&mut ws).await;
    assert_eq!(resolved, request);
    assert!(matches!(outcome, PermissionOutcome::Selected { .. }));
    assert!(matches!(by, Resolver::Phone(_)));
    let reply = pending
        .await
        .unwrap()
        .expect("phone answer reached the hook");
    assert_eq!(reply["hookSpecificOutput"]["decision"]["behavior"], "allow");
    d.stop().await;
}

/// A background task's (or subagent's) tool finishing must not cancel the question
/// still waiting on the phone; its own tool finishing does.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn another_tool_finishing_keeps_the_question_open() {
    let d = daemon(60).await;
    share(&d, "s9").await;
    let (mut ws, _sid) = phone_on_session(&d, "s9").await;
    let question = json!({"questions": [
        {"question": "Colour?", "options": [{"label": "Red"}, {"label": "Blue"}]}]});
    let ask = hook(
        "s9",
        "PermissionRequest",
        json!({"tool_name": "AskUserQuestion", "tool_input": question}),
    );
    let _pending = spawn_hook(&d, ask);
    loop {
        if let ServerMsg::Event { event } = recv(&mut ws).await
            && matches!(event.kind, EventKind::PermissionRequested { .. })
        {
            break;
        }
    }
    d.call(Request::Hook {
        hook: hook(
            "s9",
            "PostToolUse",
            json!({"tool_name": "Bash", "tool_use_id": "bg1", "tool_input": {"command": "make"},
                   "tool_response": {"stdout": "ok"}}),
        ),
    })
    .await;
    assert!(
        tokio::time::timeout(Duration::from_millis(500), next_resolution(&mut ws))
            .await
            .is_err(),
        "the question was cancelled by another tool finishing"
    );
    let mut answered = question;
    answered["answers"] = json!({"Colour?": "Blue"});
    d.call(Request::Hook {
        hook: hook(
            "s9",
            "PostToolUse",
            json!({"tool_name": "AskUserQuestion", "tool_use_id": "q1", "tool_input": answered,
                   "tool_response": {}}),
        ),
    })
    .await;
    assert_eq!(
        next_resolution(&mut ws).await,
        (PermissionOutcome::Cancelled, Resolver::Terminal)
    );
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unshared_sessions_never_wait() {
    let d = daemon(60).await;
    d.call(Request::Hook {
        hook: hook("s4", "SessionStart", json!({"source": "startup"})),
    })
    .await;
    let out = tokio::time::timeout(
        Duration::from_secs(10),
        spawn_hook(&d, permission_hook("s4")),
    )
    .await
    .expect("no waiting without /styr")
    .unwrap();
    assert_eq!(out, None);
    // And the raw IPC answer arrives right away too.
    let sock = d.paths.socket.clone();
    let line = serde_json::to_string(&Request::Hook {
        hook: permission_hook("s4"),
    })
    .unwrap();
    let reply = tokio::task::spawn_blocking(move || {
        let s = std::os::unix::net::UnixStream::connect(sock).unwrap();
        (&s).write_all(format!("{line}\n").as_bytes()).unwrap();
        let mut l = String::new();
        BufReader::new(&s).read_line(&mut l).unwrap();
        l
    })
    .await
    .unwrap();
    assert!(reply.contains("hook_reply"), "{reply}");
    d.stop().await;
}

/// The notification route: the phone's extension reads the request from the Mac and
/// answers it over HTTP with its device token (no WebSocket, no app open).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn answered_from_a_notification() {
    let d = daemon(60).await;
    share(&d, "n1").await;
    let (url, token) = paired_phone(&d).await;
    let base = http_base(&url);
    let mut ws = connect(&url, &token).await.unwrap();
    recv(&mut ws).await; // hello
    let ServerMsg::Sessions { sessions } = recv(&mut ws).await else {
        panic!()
    };
    let s = sessions
        .iter()
        .find(|s| s.native_id == "n1")
        .unwrap()
        .clone();
    let sid = s.id.to_string();
    send(
        &mut ws,
        json!({"type": "subscribe", "session": sid, "since_seq": s.last_seq}),
    )
    .await;
    loop {
        if let ServerMsg::Subscribed { .. } = recv(&mut ws).await {
            break;
        }
    }

    let pending = spawn_hook(&d, permission_hook("n1"));
    let req = next_request(&mut ws).await;
    let http = reqwest::Client::new();
    let path = format!("{base}/v1/permission/{sid}/{req}");

    // No token: refused.
    assert_eq!(http.get(&path).send().await.unwrap().status(), 401);

    // What the notification shows: the actual command.
    let v: Value = http
        .get(&path)
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(v["open"], true);
    assert_eq!(v["agent"], "Claude");
    assert_eq!(v["repo"], "repo");
    assert_eq!(v["text"], "rm -rf build");
    assert!(
        v["options"]
            .as_array()
            .unwrap()
            .iter()
            .any(|o| o["kind"] == "allow_once")
    );

    // Allow from the notification.
    let r = http
        .post(&path)
        .bearer_auth(&token)
        .json(&json!({"option": "allow"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let out = pending.await.unwrap().expect("allow reply");
    assert_eq!(out["hookSpecificOutput"]["decision"]["behavior"], "allow");

    // Answered: closed, and a second answer is refused.
    let v: Value = http
        .get(&path)
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(v["open"], false);
    let r = http
        .post(&path)
        .bearer_auth(&token)
        .json(&json!({"option": "allow"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 409);

    // Unknown request.
    let r = http
        .get(format!("{base}/v1/permission/{sid}/nope"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);
    d.stop().await;
}

/// The app's safe screen: the open request is listed with what it asks, can be
/// answered over HTTP, and is then gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn safe_screen_lists_open_requests() {
    let d = daemon(60).await;
    share(&d, "n1").await;
    let (url, token) = paired_phone(&d).await;
    let base = http_base(&url);
    let http = reqwest::Client::new();
    let safe = format!("{base}/v1/safe");
    assert_eq!(http.get(&safe).send().await.unwrap().status(), 401);

    let pending = spawn_hook(&d, permission_hook("n1"));
    let get = || async {
        let v: Value = http
            .get(&safe)
            .bearer_auth(&token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        v["sessions"][0].clone()
    };
    let mut session = get().await;
    for _ in 0..200 {
        if session["requests"][0].is_object() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        session = get().await;
    }
    assert_eq!(session["repo"], "repo");
    assert_eq!(session["status"], "needs_approval");
    let request = &session["requests"][0];
    assert_eq!(request["text"], "rm -rf build");
    assert!(request["detail"].as_str().unwrap().contains("rm -rf build"));

    let path = format!(
        "{base}/v1/permission/{}/{}",
        session["id"].as_str().unwrap(),
        request["id"].as_str().unwrap()
    );
    let r = http
        .post(&path)
        .bearer_auth(&token)
        .json(&json!({"option": "allow"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    pending.await.unwrap().expect("allow reply");
    assert!(get().await["requests"].as_array().unwrap().is_empty());
    d.stop().await;
}

/// One huge request is cut (and then only deniable); another one is unaffected.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn safe_screen_snapshot_is_bounded() {
    let d = daemon(60).await;
    share(&d, "n1").await;
    share(&d, "n2").await;
    let (url, token) = paired_phone(&d).await;
    let base = http_base(&url);
    let huge = format!("echo {}", "x".repeat(200_000));
    let big = spawn_hook(
        &d,
        hook(
            "n1",
            "PermissionRequest",
            json!({"tool_name": "Bash", "tool_input": {"command": huge}}),
        ),
    );
    let small = spawn_hook(&d, permission_hook("n2"));
    let http = reqwest::Client::new();
    let mut body = String::new();
    let mut requests = Vec::new();
    for _ in 0..200 {
        body = http
            .get(format!("{base}/v1/safe"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        let v: Value = serde_json::from_str(&body).unwrap();
        requests = v["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|s| s["requests"].as_array().unwrap().clone())
            .collect();
        if requests.len() == 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert_eq!(requests.len(), 2);
    assert!(body.len() < 40_000, "{}", body.len());
    let cut = requests.iter().find(|r| r["truncated"] == true).unwrap();
    assert_eq!(cut["text"].as_str().unwrap().len(), 8_000);
    let whole = requests.iter().find(|r| r["truncated"] != true).unwrap();
    assert_eq!(whole["text"], "rm -rf build");
    big.abort();
    small.abort();
    d.stop().await;
}

/// Images and files from the phone: saved under the data folder, path returned.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn phone_uploads_a_file_for_a_message() {
    let d = daemon(60).await;
    share(&d, "u1").await;
    let (url, token) = paired_phone(&d).await;
    let base = http_base(&url);
    let mut ws = connect(&url, &token).await.unwrap();
    recv(&mut ws).await; // hello
    let ServerMsg::Sessions { sessions } = recv(&mut ws).await else {
        panic!()
    };
    let sid = sessions
        .iter()
        .find(|s| s.native_id == "u1")
        .unwrap()
        .id
        .to_string();
    let http = reqwest::Client::new();
    let path = format!("{base}/v1/upload/{sid}?name=..%2F..%2Fsecret%20photo.png");

    assert_eq!(
        http.post(&path).body("x").send().await.unwrap().status(),
        401
    );

    let v: Value = http
        .post(&path)
        .bearer_auth(&token)
        .body(b"\x89PNG fake".to_vec())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let saved = std::path::PathBuf::from(v["path"].as_str().unwrap());
    assert!(
        saved.starts_with(&d.paths.data_dir),
        "inside Styrman's folder: {}",
        saved.display()
    );
    assert!(
        saved.to_string_lossy().ends_with("-secret photo.png"),
        "a safe name: {}",
        saved.display()
    );
    assert_eq!(std::fs::read(&saved).unwrap(), b"\x89PNG fake");

    let r = http
        .post(format!("{base}/v1/upload/nope?name=a.txt"))
        .bearer_auth(&token)
        .body("x")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    let big = vec![0u8; styrd::uploads::MAX_BYTES + 1];
    let r = http
        .post(&path)
        .bearer_auth(&token)
        .body(big.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 413);

    let r = http
        .post(format!("{base}/v1/upload/{sid}?name=recording.MOV"))
        .bearer_auth(&token)
        .body(big)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let v: Value = r.json().await.unwrap();
    let saved = std::path::Path::new(v["path"].as_str().unwrap());
    assert!(saved.starts_with(&d.paths.data_dir));
    assert_eq!(
        saved.metadata().unwrap().len(),
        styrd::uploads::MAX_BYTES as u64 + 1,
    );
    d.stop().await;
}

/// The app's crash reports and the files agents show: over HTTP, with the device
/// token only.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn phone_sends_reports_and_fetches_shown_files() {
    let d = daemon(60).await;
    share(&d, "f1").await;
    let (url, token) = paired_phone(&d).await;
    let base = http_base(&url);
    let http = reqwest::Client::new();

    let report = r#"{"crashDiagnostics":[{"diagnosticMetaData":{"signal":9}}]}"#;
    let url_d = format!("{base}/v1/diagnostics");
    assert_eq!(
        http.post(&url_d)
            .body(report)
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    let r = http
        .post(&url_d)
        .bearer_auth(&token)
        .body(report)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let saved: Vec<_> = std::fs::read_dir(d.paths.data_dir.join("diagnostics"))
        .unwrap()
        .flatten()
        .collect();
    assert_eq!(saved.len(), 1);

    let mut ws = connect(&url, &token).await.unwrap();
    recv(&mut ws).await; // hello
    let ServerMsg::Sessions { sessions } = recv(&mut ws).await else {
        panic!()
    };
    let sid = sessions
        .iter()
        .find(|s| s.native_id == "f1")
        .unwrap()
        .id
        .clone();
    let fig = d.paths.data_dir.join("fig.png");
    std::fs::write(&fig, b"\x89PNG fig").unwrap();
    let r = d
        .call(styr_core::ipc::Request::ShowFile {
            launch_id: None,
            session: Some(sid.to_string()),
            path: fig,
            caption: None,
            command: None,
            inputs: vec![],
        })
        .await;
    assert!(matches!(r, styr_core::ipc::Response::Ok), "{r:?}");
    let file = std::fs::read_dir(d.paths.data_dir.join("shown").join(sid.as_str()))
        .unwrap()
        .flatten()
        .next()
        .unwrap()
        .file_name()
        .to_string_lossy()
        .into_owned();
    let url_f = format!("{base}/v1/file/{sid}/{file}");
    assert_eq!(http.get(&url_f).send().await.unwrap().status(), 401);
    let r = http.get(&url_f).bearer_auth(&token).send().await.unwrap();
    assert_eq!(r.headers()["content-type"], "image/png");
    assert_eq!(r.bytes().await.unwrap().as_ref(), b"\x89PNG fig");
    let r = http
        .get(format!("{base}/v1/file/{sid}/..%2F..%2Fstyrd.db"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);
}

/// A Bash request from a session working in `cwd`.
fn command_hook(session: &str, cwd: &std::path::Path, command: &str) -> RawHook {
    let mut h = hook(
        session,
        "PermissionRequest",
        json!({"tool_name": "Bash", "tool_input": {"command": command},
               "permission_suggestions": [{"type": "addRules", "rules": [{"toolName": "Bash", "ruleContent": command}],
                                           "behavior": "allow", "destination": "localSettings"}]}),
    );
    h.payload["cwd"] = json!(cwd);
    h
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn command_comparison_follows_manual_allows_in_the_original_repo() {
    let d = daemon(60).await;
    let repo = tempfile::tempdir().unwrap();
    let root = repo.path().canonicalize().unwrap();
    let sub = root.join("src");
    let other = root.join("nested");
    std::fs::create_dir(root.join(".git")).unwrap();
    std::fs::create_dir(&sub).unwrap();
    std::fs::create_dir_all(other.join(".git")).unwrap();
    share(&d, "compare").await;
    let (mut ws, sid) = phone_on_session(&d, "compare").await;
    let original = "git push origin main";
    let changed = "git push --force origin prod";
    for (folder, command, expected, option) in [
        (&root, changed, None, "deny"),
        (&sub, original, None, "allow"),
        (&other, changed, None, "allow"),
        (&root, changed, Some(vec!["--force", "prod"]), "deny"),
        (&root, original, Some(vec![]), "deny"),
        (&sub, original, Some(vec![]), "deny"),
    ] {
        let pending = spawn_hook(&d, command_hook("compare", folder, command));
        let (request, comparison) = loop {
            if let ServerMsg::Event { event } = recv(&mut ws).await
                && let EventKind::PermissionRequested {
                    request,
                    command_comparison,
                    ..
                } = event.kind
            {
                break (request, command_comparison);
            }
        };
        assert_eq!(
            comparison,
            expected.map(|v| CommandComparison {
                new_command_tokens: v.into_iter().map(String::from).collect(),
                command_folder_changed: folder != &sub,
                command_flags_removed: false,
            })
        );
        answer(&mut ws, &sid, request.as_str(), option).await;
        pending.await.unwrap().expect("hook reply");
        next_resolution(&mut ws).await;
    }
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn allowed_often_it_offers_a_rule_that_then_answers_for_you() {
    let d = daemon(60).await;
    let repo = tempfile::tempdir().unwrap();
    let root = repo.path().canonicalize().unwrap();
    std::fs::create_dir(root.join(".git")).unwrap();
    let cwd = root.join("crates");
    std::fs::create_dir(&cwd).unwrap();
    let mut start = hook("s-learn", "SessionStart", json!({"source": "startup"}));
    start.payload["cwd"] = json!(cwd);
    d.call(Request::Hook { hook: start }).await;
    let mut styr = hook("s-learn", "UserPromptSubmit", json!({"prompt": "/styr"}));
    styr.payload["cwd"] = json!(cwd);
    d.call(Request::Hook { hook: styr }).await;
    let (mut ws, sid) = phone_on_session(&d, "s-learn").await;

    // Allowed five times (with different arguments): the fifth brings the offer.
    for n in 1..=5 {
        let pending = spawn_hook(
            &d,
            command_hook("s-learn", &cwd, &format!("cargo test -q {n}")),
        );
        let req = next_request(&mut ws).await;
        answer(&mut ws, &sid, &req, "allow").await;
        pending.await.unwrap().expect("allow reply");
        if n < 5 {
            next_resolution(&mut ws).await;
        }
    }
    let suggestion = loop {
        match recv(&mut ws).await {
            ServerMsg::AllowSuggestion { suggestion, .. } => break suggestion,
            ServerMsg::Event { .. } | ServerMsg::SessionUpdated { .. } => continue,
            other => panic!("unexpected {other:?}"),
        }
    };
    assert_eq!(suggestion.key, "cargo test");
    assert_eq!(suggestion.kind, "execute");
    assert_eq!(suggestion.count, 5);
    assert_eq!(suggestion.repo, root.to_string_lossy());
    assert_eq!(suggestion.label, "`cargo test`");

    send(
        &mut ws,
        json!({"type": "add_allow_rule", "repo": suggestion.repo,
                          "kind": suggestion.kind, "key": suggestion.key}),
    )
    .await;
    let rules = loop {
        match recv(&mut ws).await {
            ServerMsg::AllowRules { rules, enabled } => {
                assert!(enabled);
                break rules;
            }
            ServerMsg::Event { .. } | ServerMsg::SessionUpdated { .. } => continue,
            other => panic!("unexpected {other:?}"),
        }
    };
    assert_eq!(rules.len(), 1);

    // Now answered at once, allow once, and the timeline says so.
    let out = spawn_hook(&d, command_hook("s-learn", &cwd, "cargo test --workspace"))
        .await
        .unwrap()
        .expect("answered by the rule");
    assert_eq!(out["hookSpecificOutput"]["decision"]["behavior"], "allow");
    assert!(out["hookSpecificOutput"]["decision"]["updatedPermissions"].is_null());
    let notice = loop {
        if let ServerMsg::Event { event } = recv(&mut ws).await
            && let EventKind::Notice { text, .. } = event.kind
        {
            break text;
        }
    };
    assert!(
        notice.starts_with("Allowed by your rule: `cargo test`"),
        "{notice}"
    );

    // Chained, it still asks.
    let pending = spawn_hook(&d, command_hook("s-learn", &cwd, "cargo test && rm -rf x"));
    let req = next_request(&mut ws).await;
    answer(&mut ws, &sid, &req, "deny").await;
    assert_eq!(
        pending.await.unwrap().unwrap()["hookSpecificOutput"]["decision"]["behavior"],
        "deny"
    );

    // Turned off, it asks again; and the CLI lists the rule.
    let Response::AllowRules { rules, .. } = d.call(Request::AllowRules).await else {
        panic!()
    };
    assert_eq!(rules.len(), 1);
    let id = rules[0].id;
    assert!(!rules[0].worktrees);
    send(
        &mut ws,
        json!({"type": "set_allow_rule_worktrees", "id": id, "on": true}),
    )
    .await;
    loop {
        if let ServerMsg::AllowRules { rules, enabled } = recv(&mut ws).await {
            assert!(enabled);
            assert_eq!(rules[0].id, id);
            assert!(rules[0].worktrees);
            break;
        }
    }
    assert!(matches!(
        d.call(Request::SetAllowRuleWorktrees { id, on: false })
            .await,
        Response::Ok
    ));
    let Response::AllowRules { rules, .. } = d.call(Request::AllowRules).await else {
        panic!()
    };
    assert!(!rules[0].worktrees);
    // Each switch is audited with the rule and repo it changed.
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
    for state in ["on", "off"] {
        assert!(
            entries.iter().any(|e| {
                e.detail.starts_with(&format!("always-allow rule {id}: "))
                    && e.detail.contains(" in ")
                    && e.detail.ends_with(&format!(", linked worktrees {state}"))
            }),
            "{entries:?}"
        );
    }
    d.call(Request::SetLearnApprovals { on: false }).await;
    let pending = spawn_hook(&d, command_hook("s-learn", &cwd, "cargo test"));
    let req = next_request(&mut ws).await;
    answer(&mut ws, &sid, &req, "allow").await;
    pending.await.unwrap().unwrap();
    d.stop().await;
}
