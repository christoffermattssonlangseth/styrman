//! "Don't ask me this again": the owner's "Always for this repo" on a question
//! keeps the picked option, and the next session in that repo asking the same
//! question is answered with it (with an Undo). On an approval it offers the same
//! always-allow rule a suggestion would. Destructive questions, yes/no
//! confirmations, typed answers and changed options always ask; nothing is kept
//! unless the answer itself was accepted.

mod common;
use common::*;
use serde_json::{Value, json};
use std::path::Path;
use std::time::Duration;
use styr_core::adapter::RawHook;
use styr_core::event::*;
use styr_core::ids::*;
use styr_core::ipc::{Client, Request, Response};
use styr_core::phone::ServerMsg;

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

/// A repo (a folder with `.git`) in a tempdir.
fn repo() -> (tempfile::TempDir, std::path::PathBuf) {
    let home = tempfile::tempdir().unwrap();
    let root = home.path().canonicalize().unwrap().join("styrman");
    std::fs::create_dir_all(root.join(".git")).unwrap();
    (home, root)
}

async fn share(d: &Daemon, session: &str, cwd: &Path) {
    d.call(Request::Hook {
        hook: hook(session, cwd, "SessionStart", json!({"source": "startup"})),
    })
    .await;
    let r = d
        .call(Request::Hook {
            hook: hook(session, cwd, "UserPromptSubmit", json!({"prompt": "/styr"})),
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

/// A phone (the owner's: personal mode) subscribed to the session from its head.
async fn phone_on_session(d: &Daemon, native: &str) -> (Ws, String) {
    let (url, token) = paired_phone(d).await;
    let mut ws = connect(&url, &token).await.unwrap();
    assert!(matches!(
        recv(&mut ws).await,
        ServerMsg::Hello {
            saved_answers_supported: true,
            ..
        }
    ));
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
        if let ServerMsg::Subscribed { .. } = recv(&mut ws).await {
            return (ws, sid);
        }
    }
}

fn runner_question(question: &str, labels: &[&str]) -> Value {
    let options: Vec<Value> = labels
        .iter()
        .map(|label| json!({"label": label, "description": "One way to run them"}))
        .collect();
    json!({"questions": [{"question": question, "header": "Tests", "multiSelect": false,
                          "options": options}]})
}

fn ask(
    d: &Daemon,
    session: &str,
    cwd: &Path,
    input: Value,
) -> tokio::task::JoinHandle<Option<Value>> {
    spawn_hook(
        d,
        hook(
            session,
            cwd,
            "PermissionRequest",
            json!({"tool_name": "AskUserQuestion", "tool_input": input}),
        ),
    )
}

/// The next open request's id, once its event reaches the phone.
async fn next_request(ws: &mut Ws) -> String {
    loop {
        if let ServerMsg::Event { event } = recv(ws).await
            && let EventKind::PermissionRequested { request, .. } = event.kind
        {
            return request.to_string();
        }
    }
}

async fn next_resolved(
    ws: &mut Ws,
) -> (
    String,
    PermissionOutcome,
    Resolver,
    Option<PermissionDecision>,
) {
    loop {
        if let ServerMsg::Event { event } = recv(ws).await
            && let EventKind::PermissionResolved {
                request,
                outcome,
                by,
                decided_by,
            } = event.kind
        {
            return (request.to_string(), outcome, by, decided_by);
        }
    }
}

async fn resolve(ws: &mut Ws, sid: &str, request: &str, option: &str) {
    send(
        ws,
        json!({"type": "command", "session": sid,
        "command": {"type": "resolve_permission", "request": request, "option": option}}),
    )
    .await;
}

/// Answer with "Always for this repo" on. `picked`: the questions answered by
/// picking offered options.
async fn answer_always(ws: &mut Ws, sid: &str, request: &str, option: &str, picked: &[&str]) {
    send(
        ws,
        json!({"type": "answer_always", "session": sid, "request": request,
               "option": option, "picked": picked}),
    )
    .await;
}

/// The first page of saved answers.
async fn saved(ws: &mut Ws) -> Vec<styr_core::phone::SavedAnswer> {
    send(ws, json!({"type": "get_saved_answers"})).await;
    loop {
        if let ServerMsg::SavedAnswers { answers, next } = recv(ws).await {
            assert_eq!(next, None);
            return answers;
        }
    }
}

/// The saved answers once there are `count` (keeping follows the accepted answer).
async fn saved_when(ws: &mut Ws, count: usize) -> Vec<styr_core::phone::SavedAnswer> {
    for _ in 0..50 {
        let answers = saved(ws).await;
        if answers.len() == count {
            return answers;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("never {count} saved answers");
}

async fn next_error(ws: &mut Ws) -> String {
    loop {
        if let ServerMsg::Error { message, .. } = recv(ws).await {
            return message;
        }
    }
}

/// The ids an Undo or Forget says are gone, or why not.
async fn forgotten(ws: &mut Ws) -> Result<Vec<i64>, String> {
    loop {
        match recv(ws).await {
            ServerMsg::SavedAnswersForgotten { ids, .. } => return Ok(ids),
            ServerMsg::Error { message, .. } => return Err(message),
            _ => {}
        }
    }
}

/// `(rule, answer)` of the offer for an open request.
async fn offer(
    ws: &mut Ws,
    sid: &str,
    request: &str,
) -> (
    Option<styr_core::phone::AlwaysRuleOffer>,
    bool,
    Option<String>,
) {
    send(
        ws,
        json!({"type": "get_always_offer", "session": sid, "request": request}),
    )
    .await;
    loop {
        if let ServerMsg::AlwaysOffer {
            request: r,
            rule,
            answer,
            repo_name,
            ..
        } = recv(ws).await
        {
            assert_eq!(r.to_string(), request);
            return (rule, answer, repo_name);
        }
    }
}

async fn answers_in(reply: tokio::task::JoinHandle<Option<Value>>) -> Value {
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
async fn a_kept_answer_answers_the_next_helper_and_undo_forgets_it() {
    let d = daemon().await;
    let (_home, root) = repo();
    let question = "Which test runner should I use?";
    let input = runner_question(question, &["cargo test", "nextest"]);

    share(&d, "ask-first", &root).await;
    let (mut ws, sid) = phone_on_session(&d, "ask-first").await;
    let pending = ask(&d, "ask-first", &root, input.clone());
    let request = next_request(&mut ws).await;
    let (rule, answer, repo_name) = offer(&mut ws, &sid, &request).await;
    assert!(answer && rule.is_none());
    assert_eq!(repo_name.as_deref(), Some("styrman"));

    // The pick, with "Always for this repo" on: one command.
    let option = format!("answer:{}", json!({ question: "nextest" }));
    answer_always(&mut ws, &sid, &request, &option, &[question]).await;
    assert_eq!(answers_in(pending).await[question], "nextest");
    let kept = saved_when(&mut ws, 1).await;
    assert_eq!(kept[0].question, question);
    assert_eq!(kept[0].answer, "nextest");
    assert_eq!(kept[0].repo, root.to_string_lossy());
    assert_eq!(kept[0].repo_name, "styrman");
    // Answered: the card offers nothing any more.
    let (rule, answer, _) = offer(&mut ws, &sid, &request).await;
    assert!(!answer && rule.is_none());

    // The next helper, in a folder of the same repo, worded a little differently.
    let sub = root.join("crates");
    std::fs::create_dir(&sub).unwrap();
    share(&d, "ask-next", &sub).await;
    let (mut ws2, sid2) = phone_on_session(&d, "ask-next").await;
    let reworded = "Which **test runner** should I use";
    let again = runner_question(reworded, &["nextest", "cargo test"]);
    let answers = answers_in(ask(&d, "ask-next", &sub, again.clone())).await;
    assert_eq!(answers[reworded], "nextest");
    let (auto_request, outcome, by, decided_by) = next_resolved(&mut ws2).await;
    assert_eq!(by, Resolver::Daemon);
    let PermissionOutcome::Selected { option, kind } = outcome else {
        panic!("not selected")
    };
    assert_eq!(kind, OptionKind::Other);
    assert_eq!(answers_of(&option).unwrap()[reworded], "nextest");
    let decided_by = decided_by.expect("says where the answer came from");
    assert_eq!(decided_by.kind, PermissionDecisionKind::SavedAnswer);
    assert_eq!(decided_by.text, "Answered from your earlier choice");
    assert_eq!(decided_by.scope_name, "styrman");
    assert_eq!(
        decided_by.destination,
        Some(PermissionDecisionDestination::SavedAnswers)
    );

    // It is listed for the CLI too.
    let Response::SavedAnswers { answers: listed } = d.call(Request::SavedAnswers).await else {
        panic!("expected the saved answers")
    };
    assert_eq!(listed.len(), 1);

    // Undo on that row: exactly that saved answer is forgotten, and the same
    // question asks again.
    send(
        &mut ws2,
        json!({"type": "undo_saved_answer", "session": sid2, "request": auto_request}),
    )
    .await;
    assert_eq!(forgotten(&mut ws2).await.expect("undone"), vec![kept[0].id]);
    assert!(saved(&mut ws2).await.is_empty());
    let pending = ask(&d, "ask-next", &sub, again);
    let request = next_request(&mut ws2).await;
    // Another answer is kept since: Undo on the old card leaves it alone.
    let option = format!("answer:{}", json!({ reworded: "cargo test" }));
    answer_always(&mut ws2, &sid2, &request, &option, &[reworded]).await;
    assert_eq!(answers_in(pending).await[reworded], "cargo test");
    let replaced = saved_when(&mut ws2, 1).await;
    assert_ne!(replaced[0].id, kept[0].id);
    send(
        &mut ws2,
        json!({"type": "undo_saved_answer", "session": sid2, "request": auto_request}),
    )
    .await;
    let refused = forgotten(&mut ws2)
        .await
        .expect_err("nothing of that card's is left");
    assert!(refused.contains("already forgotten"), "{refused}");
    assert_eq!(saved(&mut ws2).await, replaced);
    // A card the owner answered has no Undo.
    send(
        &mut ws2,
        json!({"type": "undo_saved_answer", "session": sid2, "request": request}),
    )
    .await;
    assert!(forgotten(&mut ws2).await.is_err());
    assert_eq!(saved(&mut ws2).await.len(), 1);
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn changed_options_and_other_repos_still_ask() {
    let d = daemon().await;
    let (_home, root) = repo();
    let question = "Which test runner should I use?";
    share(&d, "opt-first", &root).await;
    let (mut ws, sid) = phone_on_session(&d, "opt-first").await;
    let pending = ask(
        &d,
        "opt-first",
        &root,
        runner_question(question, &["cargo test", "nextest"]),
    );
    let request = next_request(&mut ws).await;
    let option = format!("answer:{}", json!({ question: "nextest" }));
    answer_always(&mut ws, &sid, &request, &option, &[question]).await;
    answers_in(pending).await;
    next_resolved(&mut ws).await;
    saved_when(&mut ws, 1).await;

    // One more option: the card opens and waits for the owner.
    let more = runner_question(question, &["cargo test", "nextest", "both"]);
    let pending = ask(&d, "opt-first", &root, more);
    let request = next_request(&mut ws).await;
    resolve(&mut ws, &sid, &request, &option).await;
    answers_in(pending).await;
    let (_, _, by, decided_by) = next_resolved(&mut ws).await;
    assert_ne!(by, Resolver::Daemon);
    assert!(decided_by.is_none());

    // The same labels, but one now says it does something else.
    let mut other_meaning = runner_question(question, &["cargo test", "nextest"]);
    other_meaning["questions"][0]["options"][1]["description"] =
        json!("Runs against the shared customer dataset");
    let pending = ask(&d, "opt-first", &root, other_meaning);
    let request = next_request(&mut ws).await;
    resolve(&mut ws, &sid, &request, &option).await;
    answers_in(pending).await;
    let (_, _, by, _) = next_resolved(&mut ws).await;
    assert_ne!(by, Resolver::Daemon);

    // The same question in another repo.
    let (_other_home, other) = repo();
    share(&d, "opt-other", &other).await;
    let (mut ws2, sid2) = phone_on_session(&d, "opt-other").await;
    let pending = ask(
        &d,
        "opt-other",
        &other,
        runner_question(question, &["cargo test", "nextest"]),
    );
    let request = next_request(&mut ws2).await;
    resolve(&mut ws2, &sid2, &request, &option).await;
    answers_in(pending).await;
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn destructive_questions_confirmations_and_typed_answers_are_never_kept() {
    let d = daemon().await;
    let (_home, root) = repo();
    share(&d, "risky", &root).await;
    let (mut ws, sid) = phone_on_session(&d, "risky").await;

    // By its wording, and a yes/no confirmation whatever its wording.
    for question in [
        "Push the branch when the tests pass?",
        "Hand the weekly report to the client now?",
    ] {
        let pending = ask(
            &d,
            "risky",
            &root,
            runner_question(question, &["Yes", "No"]),
        );
        let request = next_request(&mut ws).await;
        let (rule, answer, _) = offer(&mut ws, &sid, &request).await;
        assert!(!answer && rule.is_none(), "{question}");
        // An app that sends Always anyway: answered, nothing kept.
        let option = format!("answer:{}", json!({ question: "Yes" }));
        answer_always(&mut ws, &sid, &request, &option, &[question]).await;
        answers_in(pending).await;
        let refused = next_error(&mut ws).await;
        assert!(refused.contains("not kept"), "{refused}");
    }

    // A typed answer is not a pick, even when it reads like an option.
    let question = "Which test runner should I use?";
    for (typed, picked) in [("pytest, obviously", vec![question]), ("nextest", vec![])] {
        let pending = ask(
            &d,
            "risky",
            &root,
            runner_question(question, &["cargo test", "nextest"]),
        );
        let request = next_request(&mut ws).await;
        let option = format!("answer:{}", json!({ question: typed }));
        answer_always(&mut ws, &sid, &request, &option, &picked).await;
        assert_eq!(answers_in(pending).await[question], typed);
        let refused = next_error(&mut ws).await;
        assert!(refused.contains("picked option"), "{refused}");
    }
    assert!(saved(&mut ws).await.is_empty());
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_answer_that_did_not_reach_the_agent_keeps_nothing() {
    let d = daemon().await;
    let (_home, root) = repo();
    let question = "Which test runner should I use?";
    share(&d, "late", &root).await;
    let (mut ws, sid) = phone_on_session(&d, "late").await;
    let pending = ask(
        &d,
        "late",
        &root,
        runner_question(question, &["cargo test", "nextest"]),
    );
    let request = next_request(&mut ws).await;
    // Answered first without Always (as the terminal, or another device, would).
    let first = format!("answer:{}", json!({ question: "cargo test" }));
    resolve(&mut ws, &sid, &request, &first).await;
    assert_eq!(answers_in(pending).await[question], "cargo test");
    next_resolved(&mut ws).await;
    // The phone's Always answer arrives too late: refused, and nothing is kept.
    let late = format!("answer:{}", json!({ question: "nextest" }));
    answer_always(&mut ws, &sid, &request, &late, &[question]).await;
    let refused = next_error(&mut ws).await;
    assert!(refused.contains("already answered"), "{refused}");
    assert!(saved(&mut ws).await.is_empty());
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_answer_is_kept_for_the_repo_the_question_was_asked_in() {
    let d = daemon().await;
    let (_home, root) = repo();
    let (_other_home, other) = repo();
    let question = "Which test runner should I use?";
    // The session started in one repo and asks from another.
    share(&d, "roams", &root).await;
    let (mut ws, sid) = phone_on_session(&d, "roams").await;
    let pending = ask(
        &d,
        "roams",
        &other,
        runner_question(question, &["cargo test", "nextest"]),
    );
    let request = next_request(&mut ws).await;
    let option = format!("answer:{}", json!({ question: "nextest" }));
    answer_always(&mut ws, &sid, &request, &option, &[question]).await;
    answers_in(pending).await;
    next_resolved(&mut ws).await;
    let kept = saved_when(&mut ws, 1).await;
    assert_eq!(kept[0].repo, other.to_string_lossy());

    // Asked where the session started: not answered for the owner.
    let pending = ask(
        &d,
        "roams",
        &root,
        runner_question(question, &["cargo test", "nextest"]),
    );
    let request = next_request(&mut ws).await;
    resolve(&mut ws, &sid, &request, &option).await;
    answers_in(pending).await;
    let (_, _, by, _) = next_resolved(&mut ws).await;
    assert_ne!(by, Resolver::Daemon);
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_approval_offers_the_rule_always_for_this_repo_makes() {
    let d = daemon().await;
    let (_home, root) = repo();
    share(&d, "rule", &root).await;
    let (mut ws, sid) = phone_on_session(&d, "rule").await;
    let bash = |command: &str| {
        hook(
            "rule",
            &root,
            "PermissionRequest",
            json!({"tool_name": "Bash", "tool_input": {"command": command}}),
        )
    };

    // Never for a risky command.
    let pending = spawn_hook(&d, bash("rm -rf target"));
    let request = next_request(&mut ws).await;
    let (rule, answer, _) = offer(&mut ws, &sid, &request).await;
    assert!(rule.is_none() && !answer);
    resolve(&mut ws, &sid, &request, "deny").await;
    pending.await.unwrap();
    next_resolved(&mut ws).await;

    // On the first ask of a learnable one: the rule a suggestion would offer,
    // for the repo and its linked worktrees (helpers work in their own).
    let pending = spawn_hook(&d, bash("cargo test -q"));
    let request = next_request(&mut ws).await;
    let (rule, answer, _) = offer(&mut ws, &sid, &request).await;
    let rule = rule.expect("offered");
    assert!(!answer);
    assert_eq!(
        (rule.kind.as_str(), rule.key.as_str()),
        ("execute", "cargo test")
    );
    assert_eq!(rule.repo, root.to_string_lossy());
    assert_eq!(rule.label, "`cargo test`");
    assert!(rule.worktrees);

    // A deny with Always on keeps nothing.
    answer_always(&mut ws, &sid, &request, "deny", &[]).await;
    pending.await.unwrap();
    let refused = next_error(&mut ws).await;
    assert!(refused.contains("not kept"), "{refused}");

    // The card's "Always for this repo": allow once, and the rule is made.
    let pending = spawn_hook(&d, bash("cargo test -q"));
    let request = next_request(&mut ws).await;
    answer_always(&mut ws, &sid, &request, "allow", &[]).await;
    pending.await.unwrap().expect("allow reply");
    next_resolved(&mut ws).await;
    let mut made = Vec::new();
    for _ in 0..50 {
        send(&mut ws, json!({"type": "get_allow_rules"})).await;
        made = loop {
            if let ServerMsg::AllowRules { rules, .. } = recv(&mut ws).await {
                break rules;
            }
        };
        if !made.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(made.len(), 1);
    assert!(made[0].worktrees);

    // The next one is answered by the rule.
    let out = tokio::time::timeout(
        Duration::from_secs(5),
        spawn_hook(&d, bash("cargo test --workspace")),
    )
    .await
    .expect("answered by the rule")
    .unwrap()
    .expect("hook reply");
    assert_eq!(out["hookSpecificOutput"]["decision"]["behavior"], "allow");
    d.stop().await;
}
