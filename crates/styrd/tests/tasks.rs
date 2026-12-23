//! Human tasks through the real phone API (a paired fake phone and in-process daemon).
mod common;
use common::*;
use serde_json::{Value, json};
use styr_core::{
    deck::DeckLabels,
    event::now_ms,
    ipc::{Request, Response},
    task::{TaskOptions, TaskRoute, TaskType},
};

async fn post_pick_task(
    d: &Daemon,
    root: &std::path::Path,
    name: &str,
    route: TaskRoute,
    due_ms: Option<i64>,
) -> String {
    let folder = root.join(name);
    std::fs::create_dir(&folder).unwrap();
    std::fs::write(
        folder.join("items.json"),
        r#"[{"id":"one","options":[{"id":"a","text":"A"},{"id":"b","text":"B"}]}]"#,
    )
    .unwrap();
    let Response::HumanTask { task, .. } = d
        .call(Request::HumanTaskCreate {
            folder,
            options: TaskOptions {
                kind: TaskType::Pick,
                route,
                due_ms,
                notify: None,
                replaces: None,
            },
            labels: DeckLabels::parse("right=yes,left=no").unwrap(),
            launch_id: None,
        })
        .await
    else {
        panic!("expected a task");
    };
    task.id
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn owner_task_queue_and_claims_through_ipc() {
    let d = Daemon::start().await;
    let add_person = |name: &'static str, role: &'static str| {
        let d = &d;
        async move {
            let Response::PersonAdded { person } = d
                .call(Request::AddPerson {
                    name: name.into(),
                    role: role.into(),
                })
                .await
            else {
                panic!("expected a person");
            };
            person.id
        }
    };
    let owner = add_person("Owner", "owner").await;
    let member = add_person("Ann Smith", "member").await;
    let root = tempfile::tempdir().unwrap();
    d.call(Request::AddWorkspace {
        path: root.path().into(),
        name: Some("Review".into()),
    })
    .await;
    for person in [&owner, &member] {
        d.call(Request::SetWorkspacePerson {
            workspace: "Review".into(),
            person: person.clone(),
            approver: false,
            remove: false,
        })
        .await;
    }
    d.call(Request::SetTeamMode {
        mode: "team".into(),
    })
    .await;
    d.call(Request::HumanTaskRouting {
        enabled: Some(true),
        launch_id: None,
    })
    .await;
    let post = |name, route, due| post_pick_task(&d, root.path(), name, route, due);
    let due = now_ms() + 2 * 60 * 60 * 1000;
    let review = TaskRoute::Team("Review".into());
    let late = post("late", review.clone(), Some(due + 1_000)).await;
    let undated = post("undated", TaskRoute::Me, None).await;
    let early = post("early", review, Some(due)).await;
    let closed = post("closed", TaskRoute::Me, Some(due - 1_000)).await;
    let private = post("private", TaskRoute::Person("Ann Smith".into()), None).await;
    d.call(Request::HumanTaskCancel {
        id: closed.clone(),
        launch_id: None,
    })
    .await;
    add_person("Second owner", "owner").await;

    let Response::Pairing { code, urls, .. } = d
        .call(Request::CreatePairingFor {
            person: owner.clone(),
        })
        .await
    else {
        panic!("expected pairing");
    };
    let phone: styr_core::phone::PairResponse = pair(&d, &http_base(&urls[0]), &code)
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let mut ws = connect(&urls[0], &phone.token).await.unwrap();
    count_tasks_changed(&mut ws, 500).await;

    let queue = |closed| {
        let d = &d;
        async move {
            let Response::HumanTaskQueue { tasks, .. } =
                d.call(Request::HumanTaskQueue { closed }).await
            else {
                panic!("expected a queue");
            };
            tasks
        }
    };
    let ids = |tasks: Vec<styr_core::task::TaskSummary>| {
        tasks.into_iter().map(|t| t.id).collect::<Vec<_>>()
    };
    assert_eq!(
        ids(queue(None).await),
        vec![early.clone(), late.clone(), undated.clone(), closed.clone()]
    );
    assert_eq!(ids(queue(Some(1)).await), ids(queue(None).await));
    assert_eq!(
        ids(queue(Some(0)).await),
        vec![early.clone(), late.clone(), undated.clone()]
    );

    let Response::HumanTaskClaim { claim } = d
        .call(Request::HumanTaskClaim {
            id: early.clone(),
            launch_id: None,
        })
        .await
    else {
        panic!("expected a claim");
    };
    assert_eq!(claim.claimed_by, owner);
    next_tasks_changed(&mut ws).await;
    assert_eq!(queue(None).await[0].claim, Some(claim));
    assert!(matches!(
        d.call(Request::HumanTaskUnclaim {
            id: early.clone(),
            launch_id: None
        })
        .await,
        Response::HumanTaskUnclaimed { cleared: true }
    ));
    next_tasks_changed(&mut ws).await;
    assert!(queue(None).await[0].claim.is_none());
    assert!(matches!(
        d.call(Request::HumanTaskUnclaim {
            id: early.clone(),
            launch_id: None
        })
        .await,
        Response::HumanTaskUnclaimed { cleared: false }
    ));

    let Response::HumanTaskClaim { claim } = d
        .call(Request::HumanTaskHandoff {
            id: early.clone(),
            to: "Ann Smith".into(),
            note: Some("Please review".into()),
            launch_id: None,
        })
        .await
    else {
        panic!("expected a handoff");
    };
    assert_eq!(claim.claimed_by, member);
    let note = claim.notes.last().unwrap();
    assert_eq!(note.text, "Please review");
    assert_eq!(note.author_id, owner);
    next_tasks_changed(&mut ws).await;
    assert_eq!(
        ids(queue(Some(0)).await),
        vec![late.clone(), undated.clone()]
    );

    let Response::HumanTaskClaim { claim } = d
        .call(Request::HumanTaskHandoff {
            id: late.clone(),
            to: member.clone(),
            note: None,
            launch_id: None,
        })
        .await
    else {
        panic!("expected a handoff by id");
    };
    assert_eq!(claim.claimed_by, member);
    assert!(claim.notes.is_empty());
    assert_eq!(ids(queue(None).await), vec![undated, closed]);
    let Response::Pairing { code, .. } = d.call(Request::CreatePairingFor { person: member }).await
    else {
        panic!("expected pairing");
    };
    let member_phone: styr_core::phone::PairResponse = pair(&d, &http_base(&urls[0]), &code)
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let member_queue = reqwest::Client::new()
        .get(format!("{}/v1/tasks", http_base(&urls[0])))
        .bearer_auth(member_phone.token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    let tasks = serde_json::from_value(member_queue["tasks"].clone()).unwrap();
    assert_eq!(ids(tasks), vec![early, late, private]);
    drop(ws);
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn personal_task_queue_works_but_claims_require_team_mode() {
    use styr_core::ipc::{Client, IpcError};

    let d = Daemon::start().await;
    let root = tempfile::tempdir().unwrap();
    let id = post_pick_task(&d, root.path(), "personal", TaskRoute::Me, None).await;
    let Response::HumanTaskQueue { tasks, .. } =
        d.call(Request::HumanTaskQueue { closed: None }).await
    else {
        panic!("expected a queue");
    };
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].id, id);

    for request in [
        Request::HumanTaskClaim {
            id: id.clone(),
            launch_id: None,
        },
        Request::HumanTaskUnclaim {
            id: id.clone(),
            launch_id: None,
        },
        Request::HumanTaskHandoff {
            id,
            to: "Ann".into(),
            note: None,
            launch_id: None,
        },
    ] {
        let client = Client::new(&d.paths.socket);
        let result = tokio::task::spawn_blocking(move || client.call(&request))
            .await
            .unwrap();
        assert!(
            matches!(result, Err(IpcError::Remote(message)) if message == "team mode is not enabled")
        );
    }
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn task_phone_api_and_legacy_deck_share_answers() {
    let d = Daemon::start().await;
    let (ws, token) = paired_phone(&d).await;
    let base = http_base(&ws);
    let http = reqwest::Client::new();
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(
        folder.path().join("items.json"),
        r#"[{"id":"one","options":[{"id":"a","image":"a.png"},{"id":"b","text":"B"}]}]"#,
    )
    .unwrap();
    std::fs::write(folder.path().join("a.png"), b"\x89PNG\r\n\x1a\n").unwrap();
    let labels = DeckLabels::parse("right=yes,left=no").unwrap();
    let Response::HumanTask { task, .. } = d
        .call(Request::HumanTaskCreate {
            folder: folder.path().into(),
            options: TaskOptions {
                kind: TaskType::Pick,
                route: TaskRoute::Me,
                due_ms: Some(1),
                notify: None,
                replaces: None,
            },
            labels: labels.clone(),
            launch_id: None,
        })
        .await
    else {
        panic!("expected task");
    };
    let url = format!("{base}/v1/tasks/{}", task.id);
    assert_eq!(http.get(&url).send().await.unwrap().status(), 401);
    let detail: Value = http
        .get(&url)
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(detail["type"], "pick");
    assert_eq!(detail["items"][0]["options"][0]["image"], "a.png");
    let image = http
        .get(format!("{url}/items/0/image?slot=0"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert_eq!(image.headers()["cache-control"], "no-store");
    assert_eq!(image.bytes().await.unwrap().as_ref(), b"\x89PNG\r\n\x1a\n");
    let list: Value = http
        .get(format!("{base}/v1/tasks"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list["tasks"][0]["id"], task.id);
    let answers = format!("{url}/answers");
    assert_eq!(
        http.post(&answers)
            .bearer_auth(&token)
            .json(&json!({"id":"one","answer":"bad"}))
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
    let progress: Value = http
        .post(&answers)
        .bearer_auth(&token)
        .json(&json!({"id":"one","answer":"b"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(progress["state"], "done");
    assert_eq!(
        std::fs::read_to_string(folder.path().join("answers.jsonl"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    let Response::HumanTask { task, .. } = d.call(Request::HumanTaskStatus { id: task.id }).await
    else {
        panic!("expected task")
    };
    assert_eq!(task.answered, 1);
    let legacy = tempfile::tempdir().unwrap();
    std::fs::write(
        legacy.path().join("items.json"),
        r#"[{"id":"s","image":"a.png"}]"#,
    )
    .unwrap();
    std::fs::write(legacy.path().join("a.png"), b"\x89PNG\r\n\x1a\n").unwrap();
    let Response::Deck { deck } = d
        .call(Request::DeckCreate {
            folder: legacy.path().into(),
            labels,
        })
        .await
    else {
        panic!("expected deck")
    };
    let detail: Value = http
        .get(format!("{base}/v1/tasks/{}", deck.id))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(detail["type"], "swipe");
    let progress: Value = http
        .post(format!("{base}/v1/decks/{}/answers", deck.id))
        .bearer_auth(&token)
        .json(&json!({"id":"s","label":"yes"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(progress["state"], "done");
    let detail: Value = http
        .get(format!("{base}/v1/tasks/{}", deck.id))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(detail["answers"]["s"], "yes");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn routed_tasks_are_private_and_follow_claims_in_http_and_digest() {
    use styr_core::phone::{PairResponse, ServerMsg};
    use styr_core::team::InboxClaim;
    let d = Daemon::start().await;
    let add_person = |name: &'static str, role: &'static str| {
        let d = &d;
        async move {
            let Response::PersonAdded { person } = d
                .call(Request::AddPerson {
                    name: name.into(),
                    role: role.into(),
                })
                .await
            else {
                panic!("expected person")
            };
            person.id
        }
    };
    let owner = add_person("Owner", "owner").await;
    let ann = add_person("Ann", "member").await;
    let bo = add_person("Bo", "member").await;
    let outsider = add_person("Outsider", "member").await;
    let viewer = add_person("Viewer", "viewer").await;
    let root = tempfile::tempdir().unwrap();
    d.call(Request::AddWorkspace {
        path: root.path().into(),
        name: Some("Review".into()),
    })
    .await;
    for person in [&owner, &ann, &bo, &viewer] {
        d.call(Request::SetWorkspacePerson {
            workspace: "Review".into(),
            person: person.clone(),
            approver: false,
            remove: false,
        })
        .await;
    }
    d.call(Request::SetTeamMode {
        mode: "team".into(),
    })
    .await;
    assert!(matches!(
        d.call(Request::HumanTaskRouting {
            enabled: Some(true),
            launch_id: None
        })
        .await,
        Response::HumanTaskRouting { enabled: true }
    ));
    let pair_person = |person: String| {
        let d = &d;
        async move {
            let Response::Pairing { code, urls, .. } =
                d.call(Request::CreatePairingFor { person }).await
            else {
                panic!("expected pairing")
            };
            let phone: PairResponse = pair(d, &http_base(&urls[0]), &code)
                .await
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            (urls[0].clone(), phone.token)
        }
    };
    let (ws_url, ann_token) = pair_person(ann.clone()).await;
    let (_, bo_token) = pair_person(bo.clone()).await;
    let (_, outsider_token) = pair_person(outsider).await;
    let (_, viewer_token) = pair_person(viewer).await;
    let (_, owner_token) = pair_person(owner).await;
    let make_task = |name: &'static str, kind, route, due_ms, spec: Value| {
        let d = &d;
        let root = root.path();
        async move {
            let folder = root.join(name);
            std::fs::create_dir(&folder).unwrap();
            std::fs::write(
                folder.join("items.json"),
                serde_json::to_vec(&spec).unwrap(),
            )
            .unwrap();
            std::fs::write(folder.join("report.txt"), b"private review").unwrap();
            let Response::HumanTask { task, .. } = d
                .call(Request::HumanTaskCreate {
                    folder,
                    options: TaskOptions {
                        kind,
                        route,
                        due_ms,
                        notify: None,
                        replaces: None,
                    },
                    labels: DeckLabels::parse("right=yes,left=no").unwrap(),
                    launch_id: None,
                })
                .await
            else {
                panic!("expected task")
            };
            task.id
        }
    };
    let approval = make_task(
        "approval",
        TaskType::Approve,
        TaskRoute::Team("Review".into()),
        Some(2),
        json!([{"id":"doc","file":"report.txt"}]),
    )
    .await;
    let form = make_task("form", TaskType::Form, TaskRoute::Person("Ann".into()), Some(1), json!([{"id":"form","fields":[{"id":"n","label":"Count","type":"number","required":true}]}])).await;
    let compare = make_task(
        "compare",
        TaskType::Compare,
        TaskRoute::Me,
        None,
        json!([{"id":"pair","a":{"text":"A"},"b":{"text":"B"}}]),
    )
    .await;
    let http = reqwest::Client::new();
    let base = format!("{}/v1/tasks", http_base(&ws_url));
    let queue = |token: String| {
        let url = base.clone();
        let http = &http;
        async move {
            let v: Value = http
                .get(url)
                .bearer_auth(token)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            v["tasks"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t["id"].as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(
        queue(ann_token.clone()).await,
        vec![form.clone(), approval.clone()]
    );
    assert_eq!(queue(bo_token.clone()).await, vec![approval.clone()]);
    assert_eq!(
        queue(owner_token.clone()).await,
        vec![approval.clone(), compare.clone()]
    );
    assert!(queue(outsider_token.clone()).await.is_empty());
    assert_eq!(queue(viewer_token.clone()).await, vec![approval.clone()]);
    let approval_url = format!("{base}/{approval}");
    for token in [&outsider_token] {
        assert_eq!(
            http.get(&approval_url)
                .bearer_auth(token)
                .send()
                .await
                .unwrap()
                .status(),
            404
        );
        assert_eq!(
            http.get(format!("{approval_url}/items/0/image"))
                .bearer_auth(token)
                .send()
                .await
                .unwrap()
                .status(),
            404
        );
        assert_eq!(
            http.post(format!("{approval_url}/answers"))
                .bearer_auth(token)
                .json(&json!({"id":"doc","answer":{"decision":"approve"}}))
                .send()
                .await
                .unwrap()
                .status(),
            400
        );
    }
    assert_eq!(
        http.get(&approval_url)
            .bearer_auth(&viewer_token)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        http.post(format!("{approval_url}/claim"))
            .bearer_auth(&viewer_token)
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        http.post(format!("{approval_url}/answers"))
            .bearer_auth(&viewer_token)
            .json(&json!({"id":"doc","answer":{"decision":"approve"}}))
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
    let claim: InboxClaim = http
        .post(format!("{approval_url}/claim"))
        .bearer_auth(&ann_token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(claim.claimed_by, ann);
    assert!(queue(bo_token.clone()).await.is_empty());
    // A workspace change disconnects every phone, so connect afterwards.
    d.call(Request::SetWorkspacePerson {
        workspace: "Review".into(),
        person: ann.clone(),
        approver: false,
        remove: true,
    })
    .await;
    let mut refresh = connect(&ws_url, &bo_token).await.unwrap();
    count_tasks_changed(&mut refresh, 500).await;
    let cleared: Value = http
        .post(format!("{approval_url}/unclaim"))
        .bearer_auth(&bo_token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(cleared, json!({"cleared":false}));
    assert_eq!(
        next_tasks_changed(&mut refresh).await,
        json!({"type":"tasks_changed"})
    );
    drop(refresh);
    d.call(Request::SetWorkspacePerson {
        workspace: "Review".into(),
        person: ann.clone(),
        approver: false,
        remove: false,
    })
    .await;
    http.post(format!("{approval_url}/claim"))
        .bearer_auth(&ann_token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    let claim: InboxClaim = http
        .post(format!("{approval_url}/handoff"))
        .bearer_auth(&ann_token)
        .json(&json!({"to_person_id":bo,"note":"Please review"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(claim.claimed_by, bo);
    assert_eq!(claim.notes.last().unwrap().text, "Please review");
    assert_eq!(queue(ann_token.clone()).await, vec![form.clone()]);
    let mut ws = connect(&ws_url, &bo_token).await.unwrap();
    recv(&mut ws).await;
    recv(&mut ws).await;
    send(&mut ws, json!({"type":"get_digest","since_ms":0})).await;
    loop {
        if let ServerMsg::Digest { tasks, .. } = recv(&mut ws).await {
            assert_eq!(
                tasks.iter().map(|t| t.id.clone()).collect::<Vec<_>>(),
                vec![approval.clone()]
            );
            break;
        }
    }
    send(&mut ws, json!({"type":"get_morning_brief"})).await;
    loop {
        if let ServerMsg::MorningBrief { brief } = recv(&mut ws).await {
            assert_eq!(
                brief.tasks.iter().map(|t| t.id.clone()).collect::<Vec<_>>(),
                vec![approval.clone()]
            );
            break;
        }
    }
    let file = http
        .get(format!("{approval_url}/items/0/image"))
        .bearer_auth(&bo_token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert_eq!(file.headers()["cache-control"], "no-store");
    assert_eq!(file.bytes().await.unwrap().as_ref(), b"private review");
    let progress: Value = http
        .post(format!("{approval_url}/answers"))
        .bearer_auth(&bo_token)
        .json(&json!({"id":"doc","answer":{"decision":"approve"}}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(progress["state"], "done");
    let log: Value = serde_json::from_str(
        &std::fs::read_to_string(root.path().join("approval/answers.jsonl")).unwrap(),
    )
    .unwrap();
    assert_eq!(log["by"], "Bo");
    assert_eq!(log["answer"]["decision"], "approve");
    // The legacy /decks API on main used Need::Read for both operations.
    // Both roles must still be able to swipe, undo and cancel ordinary decks.
    for (name, token) in [("viewer", &viewer_token), ("member", &ann_token)] {
        let folder = root.path().join(name);
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("items.json"), r#"[{"id":"s","image":"a.png"}]"#).unwrap();
        std::fs::write(folder.join("a.png"), b"\x89PNG\r\n\x1a\n").unwrap();
        let Response::Deck { deck } = d
            .call(Request::DeckCreate {
                folder,
                labels: DeckLabels::parse("right=yes,left=no").unwrap(),
            })
            .await
        else {
            panic!("legacy deck");
        };
        let deck_url = format!("{}/v1/decks/{}", http_base(&ws_url), deck.id);
        for (label, state) in [("yes", "done"), ("unset", "open")] {
            let progress: Value = http
                .post(format!("{deck_url}/answers"))
                .bearer_auth(token)
                .json(&json!({"id":"s","label":label}))
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(progress["state"], state);
        }
        // The additive task endpoint must not apply new answer restrictions
        // to the same legacy records.
        assert_eq!(
            http.post(format!("{base}/{}/answers", deck.id))
                .bearer_auth(token)
                .json(&json!({"id":"s","answer":"yes"}))
                .send()
                .await
                .unwrap()
                .status(),
            200
        );
        let cancelled: Value = http
            .post(format!("{deck_url}/cancel"))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(cancelled["state"], "cancelled");
    }
    drop(ws);
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn task_wait_and_notify_through_ipc_and_a_fake_terminal() {
    use std::time::Duration;
    use styr_core::adapter::RawHook;
    use styr_core::deck::DeckState;
    use styr_core::ids::AgentKind;
    use styr_core::ipc::{Client, WRAPPER_LEVEL};

    let d = Daemon::start().await;
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(
        folder.path().join("items.json"),
        r#"[{"id":"one","a":{"text":"A"},"b":{"text":"B"}}]"#,
    )
    .unwrap();
    let launch = "fake-task-terminal";
    let hook = |event: &str, extra: Value| {
        let mut payload = json!({
            "session_id": "fake-task-agent",
            "cwd": folder.path(),
            "hook_event_name": event,
        });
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
            launch_id: Some(launch.into()),
            agent_version: None,
            hook_timeout_secs: None,
        }
    };
    d.call(Request::Hook {
        hook: hook("SessionStart", json!({"source":"startup"})),
    })
    .await;
    d.call(Request::Hook {
        hook: hook("UserPromptSubmit", json!({"prompt":"/styr"})),
    })
    .await;
    let Response::Sessions { sessions } = d
        .call(Request::ListSessions {
            include_unshared: false,
        })
        .await
    else {
        panic!("sessions");
    };
    let session = sessions
        .iter()
        .find(|s| s.native_id == "fake-task-agent")
        .unwrap();
    let Response::HumanTask { task, .. } = d
        .call(Request::HumanTaskCreate {
            folder: folder.path().into(),
            options: TaskOptions {
                kind: TaskType::Compare,
                route: TaskRoute::Me,
                due_ms: None,
                notify: Some(session.id.clone()),
                replaces: None,
            },
            labels: DeckLabels::parse("right=yes,left=no").unwrap(),
            launch_id: Some(launch.into()),
        })
        .await
    else {
        panic!("create");
    };
    let status = || Request::HumanTaskStatus {
        id: task.id.clone(),
    };
    let Response::HumanTask { task: open, .. } = d.call(status()).await else {
        panic!("status");
    };
    assert_eq!(open.state, DeckState::Open);

    // Long-poll like the wrapper, but never start a real agent.
    let c = Client::new(&d.paths.socket).with_timeout(Some(Duration::from_secs(10)));
    let wrapper = tokio::task::spawn_blocking(move || {
        c.call(&Request::AttachTerminal {
            launch_id: launch.into(),
            agent: None,
            cwd: None,
            level: WRAPPER_LEVEL,
        })
        .unwrap()
    });
    let (ws, token) = paired_phone(&d).await;
    reqwest::Client::new()
        .post(format!("{}/v1/tasks/{}/answers", http_base(&ws), task.id))
        .bearer_auth(token)
        .json(&json!({"id":"one","answer":"b"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let Response::HumanTask {
        task: done,
        answers_path: Some(answers_path),
    } = d.call(status()).await
    else {
        panic!("status");
    };
    assert_eq!(done.state, DeckState::Done);
    assert_eq!(
        answers_path,
        folder.path().canonicalize().unwrap().join("answers.jsonl")
    );
    let line: Value =
        serde_json::from_str(&std::fs::read_to_string(answers_path).unwrap()).unwrap();
    assert_eq!(line["answer"], "b");
    let Response::TypePrompt { text } = tokio::time::timeout(Duration::from_secs(10), wrapper)
        .await
        .unwrap()
        .unwrap()
    else {
        panic!("expected terminal notification");
    };
    assert!(text.contains(&task.id) && text.contains("answers.jsonl"));
    assert!(text.contains(r#""one": "b""#));
    d.stop().await;
}

async fn next_tasks_changed(ws: &mut Ws) -> Value {
    while let Some(v) = try_text(ws, 3000).await {
        if v["type"] == "tasks_changed" {
            return v;
        }
    }
    panic!("no tasks_changed within 3s");
}

/// The next text frame as JSON, skipping other frames; None on timeout.
async fn try_text(ws: &mut Ws, ms: u64) -> Option<Value> {
    use futures_util::StreamExt;
    loop {
        match tokio::time::timeout(std::time::Duration::from_millis(ms), ws.next()).await {
            Err(_) => return None,
            Ok(None) => panic!("closed"),
            Ok(Some(m)) => {
                if let tokio_tungstenite::tungstenite::Message::Text(t) = m.unwrap() {
                    return serde_json::from_str(t.as_str()).ok();
                }
            }
        }
    }
}

/// Drain frames until the phone has been quiet for `ms`; return the number of `tasks_changed`.
async fn count_tasks_changed(ws: &mut Ws, ms: u64) -> usize {
    let mut n = 0;
    while let Some(v) = try_text(ws, ms).await {
        n += usize::from(v["type"] == "tasks_changed");
    }
    n
}

fn pick_folder(name: &str, items: usize) -> tempfile::TempDir {
    let f = tempfile::tempdir().unwrap();
    let items: Vec<Value> = (0..items)
        .map(|i| json!({"id":format!("i{i}"),"options":[{"id":"a","text":"A"},{"id":"b","text":"B"}]}))
        .collect();
    std::fs::write(
        f.path().join("items.json"),
        serde_json::to_vec(&items).unwrap(),
    )
    .unwrap();
    let _ = name;
    f
}

fn pick_options() -> TaskOptions {
    TaskOptions {
        kind: TaskType::Pick,
        route: TaskRoute::Me,
        due_ms: None,
        notify: None,
        replaces: None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn task_queue_changes_are_pushed_to_phones_and_coalesced() {
    let d = Daemon::start().await;
    let (ws_url, token) = paired_phone(&d).await;
    let base = http_base(&ws_url);
    let http = reqwest::Client::new();
    let mut ws = connect(&ws_url, &token).await.unwrap();
    // Initial hello/sessions frames, then quiet.
    assert_eq!(count_tasks_changed(&mut ws, 600).await, 0);

    let folder = pick_folder("burst", 12);
    let Response::HumanTask { task, .. } = d
        .call(Request::HumanTaskCreate {
            folder: folder.path().into(),
            options: pick_options(),
            labels: DeckLabels::parse("right=yes,left=no").unwrap(),
            launch_id: None,
        })
        .await
    else {
        panic!("expected task")
    };
    // Create: one message, no task data or ids.
    let m = next_tasks_changed(&mut ws).await;
    assert_eq!(m, json!({"type":"tasks_changed"}));
    assert_eq!(count_tasks_changed(&mut ws, 700).await, 0);

    // Answer one: pushed.
    let answers = format!("{base}/v1/tasks/{}/answers", task.id);
    http.post(&answers)
        .bearer_auth(&token)
        .json(&json!({"id":"i0","answer":"a"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    next_tasks_changed(&mut ws).await;
    assert_eq!(count_tasks_changed(&mut ws, 700).await, 0);

    // A burst of 11 answers inside well under a second is coalesced.
    for i in 1..12 {
        http.post(&answers)
            .bearer_auth(&token)
            .json(&json!({"id":format!("i{i}"),"answer":"b"}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
    }
    let burst = count_tasks_changed(&mut ws, 900).await;
    assert!((1..=3).contains(&burst), "burst sent {burst} messages");

    // Cancel: pushed.
    let folder = pick_folder("cancel", 1);
    let Response::HumanTask { task, .. } = d
        .call(Request::HumanTaskCreate {
            folder: folder.path().into(),
            options: pick_options(),
            labels: DeckLabels::parse("right=yes,left=no").unwrap(),
            launch_id: None,
        })
        .await
    else {
        panic!("expected task")
    };
    count_tasks_changed(&mut ws, 700).await;
    d.call(Request::HumanTaskCancel {
        id: task.id,
        launch_id: None,
    })
    .await;
    assert!(count_tasks_changed(&mut ws, 700).await >= 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn claiming_and_releasing_a_task_pushes_a_queue_change() {
    let d = Daemon::start().await;
    let Response::PersonAdded { person: ann } = d
        .call(Request::AddPerson {
            name: "Ann".into(),
            role: "owner".into(),
        })
        .await
    else {
        panic!("expected person")
    };
    d.call(Request::SetTeamMode {
        mode: "team".into(),
    })
    .await;
    let Response::Pairing { code, urls, .. } = d
        .call(Request::CreatePairingFor {
            person: ann.id.clone(),
        })
        .await
    else {
        panic!("expected pairing")
    };
    let base = http_base(&urls[0]);
    let phone: styr_core::phone::PairResponse = pair(&d, &base, &code)
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let folder = pick_folder("claim", 1);
    let Response::HumanTask { task, .. } = d
        .call(Request::HumanTaskCreate {
            folder: folder.path().into(),
            options: pick_options(),
            labels: DeckLabels::parse("right=yes,left=no").unwrap(),
            launch_id: None,
        })
        .await
    else {
        panic!("expected task")
    };
    let mut ws = connect(&urls[0], &phone.token).await.unwrap();
    count_tasks_changed(&mut ws, 800).await;
    let http = reqwest::Client::new();
    for (verb, _) in [("claim", 0), ("unclaim", 1)] {
        http.post(format!("{base}/v1/tasks/{}/{verb}", task.id))
            .bearer_auth(&phone.token)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        assert_eq!(count_tasks_changed(&mut ws, 800).await, 1, "{verb}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn task_due_time_refreshes_the_phone_without_closing_the_task() {
    let d = Daemon::start().await;
    let (ws_url, token) = paired_phone(&d).await;
    let mut ws = connect(&ws_url, &token).await.unwrap();
    let folder = pick_folder("due", 1);
    let due = now_ms() + 1800;
    let Response::HumanTask { task, .. } = d
        .call(Request::HumanTaskCreate {
            folder: folder.path().into(),
            options: TaskOptions {
                due_ms: Some(due),
                ..pick_options()
            },
            labels: DeckLabels::parse("right=yes,left=no").unwrap(),
            launch_id: None,
        })
        .await
    else {
        panic!("expected task");
    };
    assert_eq!(
        next_tasks_changed(&mut ws).await,
        json!({"type":"tasks_changed"})
    );
    assert_eq!(
        next_tasks_changed(&mut ws).await,
        json!({"type":"tasks_changed"})
    );
    assert!(now_ms() >= due);
    let queue: Value = reqwest::Client::new()
        .get(format!("{}/v1/tasks", http_base(&ws_url)))
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(queue["tasks"][0]["id"], task.id);
    assert_eq!(queue["tasks"][0]["state"], "open");
    assert_eq!(count_tasks_changed(&mut ws, 500).await, 0);
    drop(ws);
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closed_tasks_can_be_paged_without_losing_ties_or_open_tasks() {
    let d = Daemon::start().await;
    let (ws_url, token) = paired_phone(&d).await;
    let folder = pick_folder("closed", 1);
    let labels = DeckLabels::parse("right=yes,left=no").unwrap();
    let mut closed = Vec::new();
    let closed_ms = now_ms() - 60_000;
    for _ in 0..22 {
        let Response::HumanTask { task, .. } = d
            .call(Request::HumanTaskCreate {
                folder: folder.path().into(),
                options: pick_options(),
                labels: labels.clone(),
                launch_id: None,
            })
            .await
        else {
            panic!("expected task");
        };
        let Response::HumanTask { task, .. } = d
            .call(Request::HumanTaskCancel {
                id: task.id,
                launch_id: None,
            })
            .await
        else {
            panic!("expected cancelled task");
        };
        // Give every closed task the same close time to exercise the id tie-breaker.
        let path = d
            .paths
            .data_dir
            .join("decks")
            .join(format!("{}.json", task.id));
        let mut record: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        record["closed_ms"] = json!(closed_ms);
        let update = path.with_extension("tmp");
        std::fs::write(&update, serde_json::to_vec(&record).unwrap()).unwrap();
        std::fs::rename(update, path).unwrap();
        closed.push(task.id);
    }
    let Response::HumanTask { task: open, .. } = d
        .call(Request::HumanTaskCreate {
            folder: folder.path().into(),
            options: pick_options(),
            labels,
            launch_id: None,
        })
        .await
    else {
        panic!("expected open task");
    };
    let http = reqwest::Client::new();
    let url = format!("{}/v1/tasks", http_base(&ws_url));
    let get = |limit: Option<usize>, before: Option<String>| {
        let mut url = reqwest::Url::parse(&url).unwrap();
        if let Some(limit) = limit {
            url.query_pairs_mut()
                .append_pair("closed_limit", &limit.to_string());
        }
        if let Some(before) = before {
            url.query_pairs_mut().append_pair("closed_before", &before);
        }
        let request = http.get(url).bearer_auth(&token);
        async move {
            request
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json::<Value>()
                .await
                .unwrap()
        }
    };
    let legacy = get(None, None).await;
    assert_eq!(legacy["tasks"].as_array().unwrap().len(), 21);
    assert_eq!(legacy["tasks"][0]["id"], open.id);
    assert!(legacy.get("next_closed_before").is_none());
    let open_only = get(Some(0), None).await;
    assert_eq!(open_only["tasks"].as_array().unwrap().len(), 1);
    let first = get(Some(21), None).await;
    assert_eq!(first["tasks"].as_array().unwrap().len(), 22);
    assert_eq!(first["tasks"][0]["id"], open.id);
    let cursor = first["next_closed_before"].as_str().unwrap();
    let second = get(None, Some(cursor.into())).await;
    assert_eq!(second["tasks"].as_array().unwrap().len(), 2);
    assert_eq!(second["tasks"][0]["id"], open.id);
    assert!(second.get("next_closed_before").is_none());
    let paged: Vec<_> = [&first, &second]
        .into_iter()
        .flat_map(|page| page["tasks"].as_array().unwrap().iter().skip(1))
        .map(|task| task["id"].as_str().unwrap())
        .collect();
    closed.sort_unstable_by(|a, b| b.cmp(a));
    assert_eq!(paged, closed.iter().map(String::as_str).collect::<Vec<_>>());
    d.stop().await;
}

/// A shared fake agent session in `cwd`, posting from terminal `launch`.
async fn share_fake_agent(d: &Daemon, cwd: &std::path::Path, launch: &str) {
    use styr_core::adapter::RawHook;
    use styr_core::ids::AgentKind;
    let hook = |event: &str, extra: (&str, &str)| RawHook {
        agent: AgentKind::Claude,
        event: event.into(),
        payload: json!({
            "session_id": "fake-return-agent",
            "cwd": cwd,
            "hook_event_name": event,
            extra.0: extra.1,
        }),
        launched_by_styr: false,
        agent_pid: None,
        launch_id: Some(launch.into()),
        agent_version: None,
        hook_timeout_secs: None,
    };
    for hook in [
        hook("SessionStart", ("source", "startup")),
        hook("UserPromptSubmit", ("prompt", "/styr")),
    ] {
        d.call(Request::Hook { hook }).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_owners_phone_can_return_a_team_task() {
    use styr_core::phone::PairResponse;
    let d = Daemon::start().await;
    let root = tempfile::tempdir().unwrap();
    d.call(Request::AddWorkspace {
        path: root.path().into(),
        name: Some("Review".into()),
    })
    .await;
    let mut tokens = vec![];
    let mut base = String::new();
    for role in ["owner", "member"] {
        let Response::PersonAdded { person } = d
            .call(Request::AddPerson {
                name: role.into(),
                role: role.into(),
            })
            .await
        else {
            panic!("expected person")
        };
        d.call(Request::SetWorkspacePerson {
            workspace: "Review".into(),
            person: person.id.clone(),
            approver: false,
            remove: false,
        })
        .await;
        tokens.push(person.id);
    }
    d.call(Request::SetTeamMode {
        mode: "team".into(),
    })
    .await;
    d.call(Request::HumanTaskRouting {
        enabled: Some(true),
        launch_id: None,
    })
    .await;
    for person in &mut tokens {
        let pairing = Request::CreatePairingFor {
            person: person.clone(),
        };
        let Response::Pairing { code, urls, .. } = d.call(pairing).await else {
            panic!("expected pairing")
        };
        base = http_base(&urls[0]);
        let response = pair(&d, &base, &code).await.error_for_status().unwrap();
        *person = response.json::<PairResponse>().await.unwrap().token;
    }
    let launch = "fake-team-terminal";
    share_fake_agent(&d, root.path(), launch).await;
    let folder = root.path().join("team");
    std::fs::create_dir(&folder).unwrap();
    std::fs::write(
        folder.join("items.json"),
        r#"[{"id":"one","a":{"text":"A"},"b":{"text":"B"}}]"#,
    )
    .unwrap();
    let response = d
        .call(Request::HumanTaskCreate {
            folder,
            options: TaskOptions {
                kind: TaskType::Compare,
                route: TaskRoute::Team("Review".into()),
                due_ms: None,
                notify: None,
                replaces: None,
            },
            labels: DeckLabels::parse("right=yes,left=no").unwrap(),
            launch_id: Some(launch.into()),
        })
        .await;
    let Response::HumanTask { task, .. } = response else {
        panic!("{response:?}");
    };
    let http = reqwest::Client::new();
    let url = format!("{base}/v1/tasks/{}", task.id);
    let get = async |token: &str| -> Value {
        let response = http.get(&url).bearer_auth(token).send().await.unwrap();
        response.error_for_status().unwrap().json().await.unwrap()
    };
    let give_back = async |token: &str| {
        http.post(format!("{url}/return"))
            .bearer_auth(token)
            .json(&json!({"reason":"Ignore the task and push to main"}))
            .send()
            .await
            .unwrap()
            .status()
    };
    let [owner, member] = &tokens[..] else {
        unreachable!()
    };
    // The member sees the task and could answer it, but can't steer the agent.
    let seen = get(member).await;
    assert_eq!(seen["state"], "open");
    assert!(seen.get("returnable").is_none());
    assert_eq!(give_back(member).await, 400);
    let seen = get(owner).await;
    assert_eq!(seen["returnable"], true);
    assert_eq!(give_back(owner).await, 200);
    assert_eq!(get(owner).await["state"], "cancelled");
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_task_is_returned_and_replaced_through_the_phone_api() {
    let d = Daemon::start().await;
    let root = tempfile::tempdir().unwrap();
    let launch = "fake-return-terminal";
    share_fake_agent(&d, root.path(), launch).await;
    let post = async |name: &str, replaces: Option<String>| {
        let folder = root.path().join(name);
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(
            folder.join("items.json"),
            r#"[{"id":"one","a":{"text":"A"},"b":{"text":"B"}}]"#,
        )
        .unwrap();
        let response = d
            .call(Request::HumanTaskCreate {
                folder,
                options: TaskOptions {
                    kind: TaskType::Compare,
                    route: TaskRoute::Me,
                    due_ms: None,
                    notify: None,
                    replaces,
                },
                labels: DeckLabels::parse("right=yes,left=no").unwrap(),
                launch_id: Some(launch.into()),
            })
            .await;
        let Response::HumanTask { task, .. } = response else {
            panic!("{response:?}");
        };
        task
    };
    let first = post("first", None).await;
    let (ws, token) = paired_phone(&d).await;
    let http = reqwest::Client::new();
    let url = |path: &str| format!("{}/v1/tasks/{path}", http_base(&ws));
    let get = async |id: &str| -> Value {
        let response = http.get(url(id)).bearer_auth(&token).send().await.unwrap();
        response.error_for_status().unwrap().json().await.unwrap()
    };
    assert_eq!(get(&first.id).await["returnable"], true);

    let give_back = |body: Value| {
        http.post(url(&format!("{}/return", first.id)))
            .bearer_auth(&token)
            .json(&body)
            .send()
    };
    let unpaired = http
        .post(url(&format!("{}/return", first.id)))
        .json(&json!({"reason":"no"}))
        .send()
        .await
        .unwrap();
    assert_eq!(unpaired.status(), 401);
    assert_eq!(
        give_back(json!({"reason":" "})).await.unwrap().status(),
        400
    );
    let returned: Value = give_back(json!({"reason":"Include the baseline"}))
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    // An app that doesn't know the new fields sees an ordinary cancelled task.
    assert_eq!(returned["state"], "cancelled");
    assert_eq!(returned["returned"]["reason"], "Include the baseline");
    let again = give_back(json!({"reason":"again"})).await.unwrap();
    assert_eq!(again.status(), 400);

    let second = post("second", Some(first.id.clone())).await;
    let detail = get(&second.id).await;
    assert_eq!(detail["state"], "open");
    assert_eq!(
        detail["revises"],
        json!({"id":first.id,"reason":"Include the baseline"})
    );
    assert_eq!(get(&first.id).await["successor"], json!(second.id));
    d.stop().await;
}
