//! Human tasks through the real phone API (a paired fake phone and in-process daemon).
mod common;
use common::*;
use serde_json::{Value, json};
use styr_core::{
    deck::DeckLabels,
    ipc::{Request, Response},
    task::{TaskOptions, TaskRoute, TaskType},
};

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
    let Response::HumanTask { task } = d
        .call(Request::HumanTaskCreate {
            folder: folder.path().into(),
            options: TaskOptions {
                kind: TaskType::Pick,
                route: TaskRoute::Me,
                due_ms: Some(1),
                notify: None,
            },
            labels: labels.clone(),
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
    let Response::HumanTask { task } = d.call(Request::HumanTaskStatus { id: task.id }).await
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
