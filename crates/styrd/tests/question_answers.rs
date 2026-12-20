//! A Claude question card (AskUserQuestion through the PermissionRequest hook) must
//! never get stuck: answered by an option tap, by a typed message, after a phone
//! reconnect, and a refused answer says why. The input is the real one from the
//! 2026-12-20 "Sidan 23" question (long Swedish descriptions, quotes in the text).

mod common;
use common::*;
use serde_json::{Value, json};
use std::time::Duration;
use styr_core::adapter::RawHook;
use styr_core::event::*;
use styr_core::ids::*;
use styr_core::ipc::{Client, Request, Response};
use styr_core::phone::ServerMsg;

fn fixture() -> Value {
    serde_json::from_str(include_str!("fixtures/ask-user-question-sidan-23.json")).unwrap()
}

fn question_text(input: &Value) -> String {
    input["questions"][0]["question"].as_str().unwrap().to_owned()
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

fn spawn_hook(d: &Daemon, h: RawHook) -> tokio::task::JoinHandle<Option<Value>> {
    let c = Client::new(&d.paths.socket).with_timeout(None);
    tokio::task::spawn_blocking(move || {
        styr_core::ipc::forward_hook(&c, h)
            .expect("hook call")
            .stdout
    })
}

async fn daemon() -> Daemon {
    Daemon::start_with_adapters(vec![std::sync::Arc::new(
        styr_adapter_claude::ClaudeAdapter::default(),
    )])
    .await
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
    assert!(matches!(r, Response::HookReply { stdout: Some(_), .. }));
}

async fn phone_on_session(d: &Daemon, native: &str) -> (Ws, String) {
    let (url, token) = paired_phone(d).await;
    let (ws, sid, _) = connect_on_session(&url, &token, native).await;
    (ws, sid)
}

/// Connects, subscribes from the session's head, and returns the open requests
/// the daemon reports with the subscription.
async fn connect_on_session(
    url: &str,
    token: &str,
    native: &str,
) -> (Ws, String, Vec<styr_core::phone::PendingRequest>) {
    let mut ws = connect(url, token).await.unwrap();
    recv(&mut ws).await; // hello
    let ServerMsg::Sessions { sessions } = recv(&mut ws).await else {
        panic!()
    };
    let s = sessions
        .iter()
        .find(|s| s.native_id == native)
        .expect("shared session listed");
    let sid = s.id.to_string();
    send(
        &mut ws,
        json!({"type": "subscribe", "session": sid, "since_seq": s.last_seq}),
    )
    .await;
    loop {
        if let ServerMsg::Subscribed { pending_requests, .. } = recv(&mut ws).await {
            return (ws, sid, pending_requests);
        }
    }
}

/// The open question card's request id, once its event reaches the phone.
async fn next_question(ws: &mut Ws) -> String {
    loop {
        if let ServerMsg::Event { event } = recv(ws).await
            && let EventKind::PermissionRequested {
                request, options, ..
            } = event.kind
        {
            assert_eq!(options.len(), 1);
            assert_eq!(options[0].id, ANSWER_OPTION);
            return request.to_string();
        }
    }
}

async fn next_resolved(ws: &mut Ws) -> PermissionOutcome {
    loop {
        if let ServerMsg::Event { event } = recv(ws).await
            && let EventKind::PermissionResolved { outcome, .. } = event.kind
        {
            return outcome;
        }
    }
}

async fn ask(d: &Daemon, session: &str, input: Value) -> tokio::task::JoinHandle<Option<Value>> {
    spawn_hook(
        d,
        hook(
            session,
            "PermissionRequest",
            json!({"tool_name": "AskUserQuestion", "tool_input": input}),
        ),
    )
}

async fn resolve(ws: &mut Ws, sid: &str, request: &str, option: &str) {
    send(ws, json!({"type": "command", "session": sid,
        "command": {"type": "resolve_permission", "request": request, "option": option}}))
    .await;
}

async fn send_prompt(ws: &mut Ws, sid: &str, text: &str) {
    send(ws, json!({"type": "command", "session": sid,
        "command": {"type": "send_prompt", "text": text, "id": "typed-1"}}))
    .await;
}

async fn answers_of_reply(reply: tokio::task::JoinHandle<Option<Value>>) -> Value {
    let reply = tokio::time::timeout(Duration::from_secs(5), reply)
        .await
        .expect("the answer reached the hook")
        .unwrap()
        .expect("hook reply");
    let d = &reply["hookSpecificOutput"]["decision"];
    assert_eq!(d["behavior"], "allow");
    d["updatedInput"]["answers"].clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_real_question_is_answered_by_an_option_tap() {
    let d = daemon().await;
    share(&d, "q-tap").await;
    let (mut ws, sid) = phone_on_session(&d, "q-tap").await;
    let input = fixture();
    let pending = ask(&d, "q-tap", input.clone()).await;
    let request = next_question(&mut ws).await;

    // What the app sends for the first option (JSONSerialization, sorted keys).
    let label = input["questions"][0]["options"][0]["label"].as_str().unwrap();
    let option = format!("answer:{}", json!({ question_text(&input): label }));
    resolve(&mut ws, &sid, &request, &option).await;
    assert!(matches!(next_resolved(&mut ws).await, PermissionOutcome::Selected { .. }));
    let answers = answers_of_reply(pending).await;
    assert_eq!(answers[question_text(&input)], label);
    d.stop().await;
}

/// The app sends a typed message that answers a single-question card as that
/// card's free-text answer, with the card's request id (no daemon guessing).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_free_text_answer_goes_through_the_answer_path() {
    let d = daemon().await;
    share(&d, "q-typed").await;
    let (mut ws, sid) = phone_on_session(&d, "q-typed").await;
    let input = fixture();
    let pending = ask(&d, "q-typed", input.clone()).await;
    let request = next_question(&mut ws).await;

    let text = "Ta bort labyrinten och byt sidan mot ett pussel";
    let option = format!("answer:{}", json!({ question_text(&input): text }));
    resolve(&mut ws, &sid, &request, &option).await;
    assert!(matches!(next_resolved(&mut ws).await, PermissionOutcome::Selected { .. }));
    assert_eq!(answers_of_reply(pending).await[question_text(&input)], text);
    d.stop().await;
}

/// A SendPrompt is never taken for an answer: it queues as on any session, and the
/// card stays open and answerable.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_send_prompt_does_not_answer_the_question() {
    let d = daemon().await;
    share(&d, "q-prompt").await;
    let (mut ws, sid) = phone_on_session(&d, "q-prompt").await;
    let pending = ask(&d, "q-prompt", fixture()).await;
    let request = next_question(&mut ws).await;

    send_prompt(&mut ws, &sid, "an old draft").await;
    loop {
        match recv(&mut ws).await {
            ServerMsg::PromptQueued { .. } | ServerMsg::Error { .. } => break,
            ServerMsg::Event { event }
                if matches!(event.kind, EventKind::PermissionResolved { .. }) =>
            {
                panic!("a prompt answered the question")
            }
            _ => {}
        }
    }
    resolve(&mut ws, &sid, &request, r#"answer:{"a":"b"}"#).await;
    assert!(matches!(next_resolved(&mut ws).await, PermissionOutcome::Selected { .. }));
    answers_of_reply(pending).await;
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_message_does_not_answer_several_questions_and_stays_queued() {
    let d = daemon().await;
    share(&d, "q-many").await;
    let (mut ws, sid) = phone_on_session(&d, "q-many").await;
    let mut input = fixture();
    let second = input["questions"][0].clone();
    input["questions"].as_array_mut().unwrap().push(second);
    let pending = ask(&d, "q-many", input).await;
    let request = next_question(&mut ws).await;

    send_prompt(&mut ws, &sid, "which one?").await;
    loop {
        match recv(&mut ws).await {
            ServerMsg::PromptQueued { .. } => break,
            ServerMsg::Event { event }
                if matches!(event.kind, EventKind::PermissionResolved { .. }) =>
            {
                panic!("a message answered a two-question card")
            }
            _ => {}
        }
    }
    // The card is still open and answerable.
    let option = r#"answer:{"a":"b"}"#;
    resolve(&mut ws, &sid, &request, option).await;
    assert!(matches!(next_resolved(&mut ws).await, PermissionOutcome::Selected { .. }));
    answers_of_reply(pending).await;
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_open_question_is_sent_again_after_a_reconnect() {
    let d = daemon().await;
    share(&d, "q-reconnect").await;
    let (url, token) = paired_phone(&d).await;
    let (mut ws, _, none_yet) = connect_on_session(&url, &token, "q-reconnect").await;
    assert!(none_yet.is_empty());
    let input = fixture();
    let pending = ask(&d, "q-reconnect", input.clone()).await;
    let request = next_question(&mut ws).await;
    drop(ws);

    // Subscribing from the head, as a phone that already has the history does.
    let (mut ws, sid, back) = connect_on_session(&url, &token, "q-reconnect").await;
    assert_eq!(back.len(), 1, "the open card comes back");
    assert_eq!(back[0].request.to_string(), request);
    let label = input["questions"][0]["options"][2]["label"].as_str().unwrap();
    let option = format!("answer:{}", json!({ question_text(&input): label }));
    resolve(&mut ws, &sid, &request, &option).await;
    assert!(matches!(next_resolved(&mut ws).await, PermissionOutcome::Selected { .. }));
    assert_eq!(answers_of_reply(pending).await[question_text(&input)], label);
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_answer_says_why_and_the_card_stays_open() {
    let d = daemon().await;
    share(&d, "q-refused").await;
    let (mut ws, sid) = phone_on_session(&d, "q-refused").await;
    let pending = ask(&d, "q-refused", fixture()).await;
    let request = next_question(&mut ws).await;

    for (option, why) in [
        ("answer", "empty or malformed"),
        ("answer:{}", "empty or malformed"),
        ("answer:not json", "empty or malformed"),
    ] {
        resolve(&mut ws, &sid, &request, option).await;
        loop {
            if let ServerMsg::Error { message, id } = recv(&mut ws).await {
                assert_eq!(id.as_deref(), Some(format!("permission-{request}").as_str()));
                assert!(message.contains(why), "{message}");
                break;
            }
        }
    }
    resolve(&mut ws, &sid, "no-such-request", r#"answer:{"a":"b"}"#).await;
    loop {
        if let ServerMsg::Error { message, .. } = recv(&mut ws).await {
            assert!(message.contains("already answered or closed"), "{message}");
            break;
        }
    }
    resolve(&mut ws, &sid, &request, r#"answer:{"a":"b"}"#).await;
    assert!(matches!(next_resolved(&mut ws).await, PermissionOutcome::Selected { .. }));
    answers_of_reply(pending).await;
    d.stop().await;
}
