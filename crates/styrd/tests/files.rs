//! The file browser over HTTP with the phone's token: listing, reading, secrets,
//! escapes and the audit. One test: it points HOME at a scratch folder.

mod common;
use common::*;
use serde_json::Value;
use styr_core::audit::AuditKind;
use styr_core::ipc::{Request, Response};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn file_browser_over_http() {
    let t = tempfile::tempdir().unwrap();
    let home = t.path().join("home");
    std::fs::create_dir_all(home.join("proj")).unwrap();
    std::fs::create_dir_all(t.path().join("outside")).unwrap();
    std::fs::write(home.join("proj/notes.md"), "# Hi\n").unwrap();
    std::fs::write(home.join(".env"), "TOKEN=1").unwrap();
    std::fs::write(t.path().join("outside/x.txt"), "x").unwrap();
    std::os::unix::fs::symlink(t.path().join("outside"), home.join("out")).unwrap();
    // SAFETY: this binary's only test, set before the daemon starts.
    unsafe { std::env::set_var("HOME", &home) };

    let d = Daemon::start().await;
    let (ws, token) = paired_phone(&d).await;
    let base = http_base(&ws);
    let c = reqwest::Client::new();
    let get = |path: &str| c.get(format!("{base}{path}")).bearer_auth(&token).send();

    let r = c.get(format!("{base}/v1/files")).send().await.unwrap();
    assert_eq!(r.status(), 401, "needs the token");

    let l: Value = get("/v1/files").await.unwrap().json().await.unwrap();
    let names: Vec<&str> = l["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["out", "proj"], "{l}");
    assert!(l["parent"].is_null());
    let l: Value = get("/v1/files?hidden=true")
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        l["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["name"] == ".env" && e["blocked"] == true)
    );

    let r = get("/v1/files/read?path=~/proj/notes.md").await.unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["content-type"], "text/markdown");
    assert_eq!(r.headers()["x-styr-size"], "5");
    assert_eq!(r.headers()["x-styr-partial"], "0");
    assert_eq!(r.text().await.unwrap(), "# Hi\n");
    let r = get("/v1/files/read?path=proj/notes.md&offset=2&limit=1")
        .await
        .unwrap();
    assert_eq!(r.headers()["x-styr-partial"], "1");
    assert_eq!(r.text().await.unwrap(), "H");

    for (path, status) in [
        ("/v1/files/read?path=.env", 403),
        ("/v1/files/read?path=../outside/x.txt", 403),
        ("/v1/files/read?path=out/x.txt", 403),
        ("/v1/files?path=proj/../..", 403),
        ("/v1/files/read?path=proj/nope", 404),
    ] {
        let r = get(path).await.unwrap();
        assert_eq!(r.status(), status, "{path}");
        let body: Value = r.json().await.unwrap();
        if path.ends_with(".env") {
            assert!(body.to_string().contains("not shown for safety"), "{body}");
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
    let opened: Vec<_> = entries
        .iter()
        .filter(|e| e.kind == AuditKind::FileOpen)
        .collect();
    assert_eq!(
        opened.len(),
        1,
        "one open; listings, chunks and refusals aren't: {entries:?}"
    );
    assert!(opened[0].detail.ends_with("proj/notes.md"));
    assert!(opened[0].device_id.is_some());
    d.stop().await;
}
