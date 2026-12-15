mod common;

use axum::{Router, body::Bytes, http::HeaderMap, routing::post};
use base64::{Engine, engine::general_purpose::STANDARD};
use common::http_base;
use hmac::{Hmac, KeyInit, Mac};
use reqwest::{Client, Method, RequestBuilder, StatusCode};
use serde_json::{Value, json};
use sha2::Sha256;
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use styr_core::{
    event::now_ms,
    ipc::{Request, Response},
    phone::PairResponse,
};
use styr_testkit::TestDaemon;
use tokio::{sync::mpsc, time::timeout};

fn create_token(d: &TestDaemon, name: &str) -> (String, String) {
    let Response::TaskTokenCreated { token, signing_key } = d
        .client()
        .call(&Request::TaskTokenCreate {
            name: name.into(),
            launch_id: None,
        })
        .unwrap()
    else {
        panic!("expected credentials")
    };
    (token, signing_key)
}

async fn pairing(d: &TestDaemon) -> (String, String) {
    timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(Response::Pairing { code, urls, .. }) =
                d.client().call(&Request::CreatePairing)
                && let Some(url) = urls.first()
            {
                return (http_base(url), code);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("phone API did not start")
}

async fn pair(d: &TestDaemon, http: &Client) -> (String, String) {
    let (base, code) = pairing(d).await;
    let phone: PairResponse = http
        .post(format!("{base}/v1/pair"))
        .json(&json!({"code": code, "device_name": "Test iPhone"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    (base, phone.token)
}

fn pick() -> Value {
    json!({
        "type":"pick","title":"Review","source":"Poster", "due":"2027-01-03T09:00:00+01:00",
        "items":[{"id":"one","options":[{"id":"a","text":"A"},{"id":"b","text":"B"}]}]
    })
}

fn keyed_post(http: &Client, url: &str, token: &str, key: &str, body: &Value) -> RequestBuilder {
    http.post(url)
        .bearer_auth(token)
        .header("Idempotency-Key", key)
        .json(body)
}

async fn created_response(request: RequestBuilder) -> reqwest::Response {
    let response = request.send().await.unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    response
}

#[tokio::test]
async fn lost_post_response_replays_across_restart_and_after_closure() {
    let mut d = TestDaemon::start_as_owner();
    let http = Client::new();
    let (base, phone) = pair(&d, &http).await;
    let url = format!("{base}/v1/tasks");
    let (token, _) = create_token(&d, "retrying poster");
    let body = pick();
    // The client receives the status but loses the response body and task ID.
    drop(created_response(keyed_post(&http, &url, &token, "lost", &body)).await);
    let task: Value = created_response(keyed_post(&http, &url, &token, "lost", &body))
        .await
        .json()
        .await
        .unwrap();
    let id = task["id"].as_str().unwrap();
    let closed: Value = http
        .delete(format!("{url}/{id}"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(closed["state"], "cancelled");
    d.restart();
    let (base, _) = pairing(&d).await;
    let url = format!("{base}/v1/tasks");
    let replayed: Value = created_response(keyed_post(&http, &url, &token, "lost", &body))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(replayed, task);
    assert_eq!(replayed["state"], "open");
    let queue: Value = http
        .get(format!("{url}?closed_limit=10"))
        .bearer_auth(&phone)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let cards = queue["tasks"].as_array().unwrap();
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0]["id"], id);
    assert_eq!(cards[0]["state"], "cancelled");
}

#[tokio::test]
async fn concurrent_posts_with_the_same_key_share_one_task_and_one_closure() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let callback_url = format!("http://{}/closed", listener.local_addr().unwrap());
    let app = Router::new().route(
        "/closed",
        post(move |headers: HeaderMap, body: Bytes| {
            let tx = tx.clone();
            async move {
                tx.send((headers, body)).unwrap();
                StatusCode::NO_CONTENT
            }
        }),
    );
    let receiver = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let d = TestDaemon::start_as_owner();
    let http = Client::new();
    let (base, phone) = pair(&d, &http).await;
    let url = format!("{base}/v1/tasks");
    let (token, signing_key) = create_token(&d, "concurrent poster");
    let mut body = pick();
    body["callback_url"] = json!(callback_url);
    let mut posts = tokio::task::JoinSet::new();
    for _ in 0..8 {
        let request = keyed_post(&http, &url, &token, "concurrent", &body);
        posts.spawn(async move {
            created_response(request)
                .await
                .json::<Value>()
                .await
                .unwrap()
        });
    }
    let task = posts.join_next().await.unwrap().unwrap();
    while let Some(retry) = posts.join_next().await {
        assert_eq!(retry.unwrap(), task);
    }
    let id = task["id"].as_str().unwrap();
    let queue: Value = http
        .get(&url)
        .bearer_auth(&phone)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(queue["tasks"].as_array().unwrap().len(), 1);
    assert_eq!(
        std::fs::read_dir(d.paths.data_dir.join("posted-tasks"))
            .unwrap()
            .count(),
        1
    );

    let mut changed = body.clone();
    changed["title"] = json!("Another task");
    let conflict = keyed_post(&http, &url, &token, "concurrent", &changed)
        .send()
        .await
        .unwrap();
    assert_eq!(conflict.status(), StatusCode::CONFLICT);
    assert!(
        conflict
            .text()
            .await
            .unwrap()
            .contains("different request body")
    );

    for _ in 0..2 {
        http.delete(format!("{url}/{id}"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
    }
    let callback = next_callback(&mut rx, &signing_key).await;
    assert_eq!(callback["id"], id);
    assert_eq!(callback["state"], "cancelled");
    assert!(
        timeout(Duration::from_millis(400), rx.recv())
            .await
            .is_err()
    );
    receiver.abort();
}

async fn post_task(http: &Client, url: &str, token: &str, body: &Value) -> reqwest::Response {
    http.post(url)
        .bearer_auth(token)
        .json(body)
        .send()
        .await
        .unwrap()
}

async fn posted_id(http: &Client, url: &str, token: &str, body: &Value) -> String {
    let res = post_task(http, url, token, body).await;
    assert_eq!(res.status(), StatusCode::CREATED);
    let summary: Value = res.json().await.unwrap();
    assert_eq!(summary["state"], "open");
    assert_eq!(summary["type"], body["type"]);
    assert_eq!(summary["total"], 1);
    summary["id"].as_str().unwrap().into()
}

#[tokio::test]
async fn posting_credentials_are_local_and_scoped_to_their_own_tasks() {
    let d = TestDaemon::start_as_owner();
    let http = Client::new();
    let (base, phone) = pair(&d, &http).await;
    let url = format!("{base}/v1/tasks");
    let (token, _) = create_token(&d, "poster");
    let (other, _) = create_token(&d, "other");
    let agent_daemon = TestDaemon::start();
    let agent = Some("managed-agent".into());
    for req in [
        Request::TaskTokenCreate {
            name: "no".into(),
            launch_id: agent.clone(),
        },
        Request::TaskTokenList {
            launch_id: agent.clone(),
        },
        Request::TaskTokenRevoke {
            name: "poster".into(),
            launch_id: agent,
        },
    ] {
        assert!(
            agent_daemon.client()
                .call(&req)
                .unwrap_err()
                .to_string()
                .contains("machine owner")
        );
    }
    let names = d
        .client()
        .call(&Request::TaskTokenList { launch_id: None })
        .unwrap();
    assert_eq!(
        names,
        Response::TaskTokens {
            names: vec!["other".into(), "poster".into()]
        }
    );

    let mut wrong = token.clone();
    let last = wrong.pop().unwrap();
    wrong.push(if last == 'a' { 'b' } else { 'a' });
    for bad in [&wrong, &phone] {
        assert_eq!(post_task(&http, &url, bad, &pick()).await.status(), 401);
    }
    let id = posted_id(&http, &url, &token, &pick()).await;
    let url_with_id = format!("{url}/{id}");

    for method in [Method::GET, Method::DELETE] {
        let response = http
            .request(method, &url_with_id)
            .bearer_auth(&other)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 404);
    }
    assert_eq!(
        http.delete(&url_with_id)
            .bearer_auth(&phone)
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    assert_eq!(
        http.get(&url)
            .bearer_auth(&token)
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    assert_eq!(
        http.post(format!("{url_with_id}/answers"))
            .bearer_auth(&token)
            .json(&json!({"id":"one","answer":"a"}))
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    assert_eq!(
        http.get(&url_with_id)
            .bearer_auth(&phone)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );

    assert_eq!(
        d.client()
            .call(&Request::TaskTokenRevoke {
                name: "poster".into(),
                launch_id: None,
            })
            .unwrap(),
        Response::Ok
    );
    assert_eq!(post_task(&http, &url, &token, &pick()).await.status(), 401);
    for method in [Method::GET, Method::DELETE] {
        assert_eq!(
            http.request(method, &url_with_id)
                .bearer_auth(&token)
                .send()
                .await
                .unwrap()
                .status(),
            401
        );
    }
    let (replacement, _) = create_token(&d, "poster");
    assert_eq!(
        http.get(&url_with_id)
            .bearer_auth(replacement)
            .send()
            .await
            .unwrap()
            .status(),
        404
    );

    // Each token has its own open-task cap; other tokens are not blocked by it.
    let (busy, _) = create_token(&d, "busy");
    let body = pick();
    let first: Value = created_response(keyed_post(&http, &url, &busy, "slot", &body))
        .await
        .json()
        .await
        .unwrap();
    let (distinct, _) = create_token(&d, "different scope");
    let other_task: Value = created_response(keyed_post(&http, &url, &distinct, "slot", &body))
        .await
        .json()
        .await
        .unwrap();
    assert_ne!(other_task["id"], first["id"]);
    for _ in 0..49 {
        posted_id(&http, &url, &busy, &pick()).await;
    }
    assert_eq!(post_task(&http, &url, &busy, &pick()).await.status(), 400);
    let at_cap: Value = created_response(keyed_post(&http, &url, &busy, "slot", &body))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(at_cap, first);
    posted_id(&http, &url, &other, &pick()).await;
}

#[tokio::test]
async fn uploads_use_task_folders_and_shared_validation() {
    let d = TestDaemon::start_as_owner();
    let http = Client::new();
    let (base, phone) = pair(&d, &http).await;
    let url = format!("{base}/v1/tasks");
    let (token, _) = create_token(&d, "uploads");
    let png = b"\x89PNG\r\n\x1a\n";
    let mut item = pick();
    item["items"][0]["options"][0]["image"] = json!("assets/a.png");
    item["files"] = json!({"assets/a.png":STANDARD.encode(png)});
    let id = posted_id(&http, &url, &token, &item).await;
    let root = d.paths.data_dir.join("posted-tasks");
    let folder = root.join(&id);
    assert_eq!(std::fs::read(folder.join("assets/a.png")).unwrap(), png);
    for (name, value) in [
        ("items.json", &item["items"]),
        ("task.json", &json!({"title":"Review","source":"Poster"})),
    ] {
        let saved: Value =
            serde_json::from_slice(&std::fs::read(folder.join(name)).unwrap()).unwrap();
        assert_eq!(&saved, value);
    }
    let asset = http
        .get(format!("{url}/{id}/items/0/image"))
        .bearer_auth(&phone)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert_eq!(asset.as_ref(), png);

    for bad in [
        "../escape.png",
        "/outside.png",
        "assets/../escape.png",
        "ANSWERS.JSONL",
        "items.json/x",
    ] {
        let mut bad_item = item.clone();
        bad_item["files"][bad] = json!(STANDARD.encode(png));
        assert_eq!(
            post_task(&http, &url, &token, &bad_item).await.status(),
            400,
            "{bad}"
        );
    }
    assert!(!d.paths.data_dir.join("escape.png").exists());
    assert!(!root.join("escape.png").exists());
    let mut bad_item = item.clone();
    bad_item["items"][0]["options"][0]["image"] = json!("../assets/a.png");
    assert_eq!(
        post_task(&http, &url, &token, &bad_item).await.status(),
        400
    );
    let mut bad_item = item;
    bad_item["files"]["assets/a.png"] = json!(STANDARD.encode(vec![0; 2 * 1024 * 1024 + 1]));
    assert_eq!(
        post_task(&http, &url, &token, &bad_item).await.status(),
        400
    );
    let mut bad_item = pick();
    bad_item["callback_url"] = json!("file:///tmp/callback");
    assert_eq!(
        post_task(&http, &url, &token, &bad_item).await.status(),
        400
    );
    bad_item["callback_url"] = Value::Null;
    bad_item["to"] = json!("Someone");
    assert_eq!(
        post_task(&http, &url, &token, &bad_item).await.status(),
        400
    );
    assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);

    let oversized = http
        .post(&url)
        .bearer_auth(&token)
        .header("Content-Type", "application/json")
        .body(vec![b' '; 32 * 1024 * 1024 + 1])
        .send()
        .await
        .unwrap();
    assert_eq!(oversized.status(), StatusCode::PAYLOAD_TOO_LARGE);

    let mut many = pick();
    many["files"] = Value::Object(
        (0..257)
            .map(|n| (format!("f/{n}"), json!("")))
            .collect(),
    );
    assert_eq!(post_task(&http, &url, &token, &many).await.status(), 400);
    let mut long = pick();
    long["files"] = json!({ "a".repeat(513): "" });
    assert_eq!(post_task(&http, &url, &token, &long).await.status(), 400);
    assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);

    // A posting token on phone routes is refused without locking out phones.
    for _ in 0..20 {
        let r = http.get(&url).bearer_auth(&token).send().await.unwrap();
        assert_eq!(r.status(), 401);
    }
    let r = http.get(&url).bearer_auth(&phone).send().await.unwrap();
    assert_eq!(r.status(), 200);
}

fn record_path(d: &TestDaemon, id: &str) -> std::path::PathBuf {
    d.paths.data_dir.join("decks").join(format!("{id}.json"))
}

fn read_record(path: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

async fn next_callback(
    rx: &mut mpsc::UnboundedReceiver<(HeaderMap, Bytes)>,
    signing_key: &str,
) -> Value {
    let (headers, body) = timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(!headers.contains_key("authorization"));
    assert_eq!(headers["content-type"], "application/json");
    let signature = headers["x-styrman-signature"]
        .to_str()
        .unwrap()
        .strip_prefix("sha256=")
        .unwrap();
    let mut mac = Hmac::<Sha256>::new_from_slice(&hex::decode(signing_key).unwrap()).unwrap();
    mac.update(&body);
    mac.verify_slice(&hex::decode(signature).unwrap()).unwrap();
    let mut body: Value = serde_json::from_slice(&body).unwrap();
    // The signed send time lets receivers reject replays.
    let sent = body
        .as_object_mut()
        .unwrap()
        .remove("sent_ms")
        .and_then(|v| v.as_i64())
        .expect("signed sent_ms");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    assert!((now - 60_000..=now + 1_000).contains(&sent));
    body
}

#[tokio::test]
async fn callbacks_for_done_cancelled_and_expired_persist_across_restart() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let fail = Arc::new(AtomicBool::new(false));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let callback_url = format!("http://{}/closed", listener.local_addr().unwrap());
    let app = Router::new().route(
        "/closed",
        post({
            let fail = fail.clone();
            move |headers: HeaderMap, body: Bytes| {
                let tx = tx.clone();
                let fail = fail.clone();
                async move {
                    tx.send((headers, body)).unwrap();
                    if fail.load(Ordering::Relaxed) {
                        StatusCode::SERVICE_UNAVAILABLE
                    } else {
                        StatusCode::NO_CONTENT
                    }
                }
            }
        }),
    );
    let receiver = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let mut d = TestDaemon::start_as_owner();
    let http = Client::new();
    let (base, phone) = pair(&d, &http).await;
    let url = format!("{base}/v1/tasks");
    let (token, signing_key) = create_token(&d, "callbacks");
    let mut item = pick();
    item["callback_url"] = json!(callback_url);

    let done = posted_id(&http, &url, &token, &item).await;
    let path = format!("{url}/{done}");
    let progress: Value = http
        .post(format!("{path}/answers"))
        .bearer_auth(&phone)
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
    let detail: Value = http
        .get(&path)
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(detail["state"], "done");
    assert_eq!(detail["answers"][0]["answer"], "b");
    let body = next_callback(&mut rx, &signing_key).await;
    assert_eq!(
        body,
        json!({"id":done,"state":"done","title":"Review","answers":detail["answers"]})
    );

    fail.store(true, Ordering::Relaxed);
    let cancelled = posted_id(&http, &url, &token, &item).await;
    let path = format!("{url}/{cancelled}");
    for _ in 0..2 {
        let detail: Value = http
            .delete(&path)
            .bearer_auth(&token)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(detail["state"], "cancelled");
        assert_eq!(detail["answers"], json!([]));
    }
    let body = next_callback(&mut rx, &signing_key).await;
    assert_eq!(
        body,
        json!({"id":cancelled,"state":"cancelled","title":"Review","answers":[]})
    );

    let expired = posted_id(&http, &url, &token, &item).await;
    let interrupted = posted_id(&http, &url, &token, &item).await;
    // Shutdown waits for the worker to save the outcome of an active request.
    d.shutdown();
    assert_eq!(
        read_record(&record_path(&d, &done))["posting"]["callback"]["delivery"],
        "delivered"
    );
    let path = record_path(&d, &cancelled);
    let mut record = read_record(&path);
    let pending = &mut record["posting"]["callback"]["delivery"]["pending"];
    assert_eq!(pending["attempts"], 1);
    assert!(pending["next_ms"].as_i64().unwrap() > now_ms());
    // Test a persisted retry immediately on restart without a real minute of waiting.
    pending["next_ms"] = json!(0);
    std::fs::write(path, serde_json::to_vec(&record).unwrap()).unwrap();
    let path = record_path(&d, &expired);
    let mut record = read_record(&path);
    record["created_ms"] = json!(now_ms() - 8 * 86_400_000);
    record["task"]["due_ms"] = Value::Null;
    std::fs::write(path, serde_json::to_vec(&record).unwrap()).unwrap();
    let path = record_path(&d, &interrupted);
    let mut record = read_record(&path);
    record["closed_state"] = json!("cancelled");
    record["closed_ms"] = json!(now_ms());
    record["posting"]["callback"]["delivery"] = json!("in_flight");
    std::fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();

    fail.store(false, Ordering::Relaxed);
    d.restart();
    let (base, _) = pairing(&d).await;
    let status: Value = http
        .get(format!("{base}/v1/tasks/{done}"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["state"], "done");
    let mut states = [
        next_callback(&mut rx, &signing_key).await,
        next_callback(&mut rx, &signing_key).await,
    ];
    states.sort_by_key(|v| v["state"].as_str().unwrap().to_string());
    assert_eq!(
        states,
        [
            json!({"id":cancelled,"state":"cancelled","title":"Review","answers":[]}),
            json!({"id":expired,"state":"expired","title":"Review","answers":[]}),
        ]
    );
    assert!(
        timeout(Duration::from_millis(300), rx.recv())
            .await
            .is_err()
    );
    d.shutdown();
    for id in [&done, &cancelled, &expired] {
        assert_eq!(
            read_record(&record_path(&d, id))["posting"]["callback"]["delivery"],
            "delivered"
        );
    }
    assert_eq!(
        read_record(&path)["posting"]["callback"]["delivery"],
        "failed"
    );
    receiver.abort();
}
