//! A fake phone and CLI must remain responsive while a deck-folder read stalls.
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    process::Command,
    sync::mpsc,
    time::{Duration, Instant},
};
use styr_core::{
    deck::{DeckDetail, DeckLabels},
    ipc::{Request, Response},
    phone::PairResponse,
};
use styr_testkit::TestDaemon;

// Restore an ordinary log before releasing the writer, including on panic.
// This also lets a regression that opens the file twice finish shutting down.
struct BlockedRead {
    path: PathBuf,
    _release: mpsc::Sender<()>,
}
impl Drop for BlockedRead {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::write(&self.path, "");
    }
}

#[tokio::test]
async fn deck_lists_and_detail_survive_blocked_answer_read() {
    let d = TestDaemon::start_as_owner();
    let client = d.client();
    // TestDaemon starts as soon as the socket appears; wait for the API too.
    let deadline = Instant::now() + Duration::from_secs(5);
    let (code, urls) = loop {
        if let Ok(Response::Pairing { code, urls, .. }) = client.call(&Request::CreatePairing)
            && !urls.is_empty()
        {
            break (code, urls);
        }
        assert!(Instant::now() < deadline, "daemon API didn't start");
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    let base = urls
        .iter()
        .find(|u| u.contains("127.0.0.1"))
        .unwrap()
        .replace("ws://", "http://")
        .replace("/v1/ws", "");
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let phone: PairResponse = http
        .post(format!("{base}/v1/pair"))
        .json(&json!({"code": code, "device_name": "fake-phone"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let list = format!("{base}/v1/decks");
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(
        folder.path().join("items.json"),
        r#"[{"id":"s1","image":"x.png"},{"id":"s2","image":"x.png"}]"#,
    )
    .unwrap();
    std::fs::write(folder.path().join("x.png"), b"\x89PNG\r\n\x1a\n").unwrap();
    let Response::Deck { deck } = client
        .call(&Request::DeckCreate {
            folder: folder.path().into(),
            labels: DeckLabels::parse("right=yes,left=no").unwrap(),
        })
        .unwrap()
    else {
        panic!("expected deck")
    };
    let detail = format!("{list}/{}", deck.id);
    http.post(format!("{detail}/answers"))
        .bearer_auth(&phone.token)
        .json(&json!({"id":"s1","label":"yes"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    // A FIFO supplies a controlled blocking read in place of the real TCC
    // stall, without accessing any protected folders. Keep the writer open
    // until the assertions finish; dropping the sender releases it on panic.
    let log = folder.path().join("answers.jsonl");
    std::fs::remove_file(&log).unwrap();
    assert!(Command::new("mkfifo").arg(&log).status().unwrap().success());
    let (opened, ready) = mpsc::channel();
    let (release, blocked) = mpsc::channel();
    let held = BlockedRead {
        path: log.clone(),
        _release: release,
    };
    let writer = std::thread::spawn(move || {
        let _file = std::fs::OpenOptions::new().write(true).open(log).unwrap();
        let _ = opened.send(());
        let _ = blocked.recv();
    });
    let request = http.get(&detail).bearer_auth(&phone.token);
    let reading = tokio::spawn(async move {
        request
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<DeckDetail>()
            .await
            .unwrap()
    });
    // Yield the runtime so the HTTP request starts before the handshake.
    tokio::task::spawn_blocking(move || ready.recv_timeout(Duration::from_secs(3)))
        .await
        .unwrap()
        .expect("detail never opened fake answer file");
    let started = Instant::now();
    let Response::Decks { decks } = client.call(&Request::DeckList).unwrap() else {
        panic!("expected deck list");
    };
    assert_eq!(decks[0].answered, 1);
    assert!(started.elapsed() < Duration::from_secs(1));

    let decks: Value = tokio::time::timeout(Duration::from_secs(1), async {
        http.get(&list)
            .bearer_auth(&phone.token)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap()
    })
    .await
    .expect("phone list blocked on the deck");
    assert_eq!(decks["decks"][0]["answered"], 1);
    let result = tokio::time::timeout(Duration::from_secs(3), reading)
        .await
        .expect("detail did not time out")
        .unwrap();
    assert_eq!(result.summary.answered, 1);
    assert_eq!(result.items[0].label.as_deref(), Some("yes"));
    assert!(result.summary.notice.unwrap().contains("macOS privacy"));
    drop(held);
    writer.join().unwrap();
}
