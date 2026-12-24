//! "This looks wrong": the app's screen report is kept on the Mac, and "Fix it"
//! starts one helper on it in its own worktree. One test: it points HOME at a
//! scratch folder, and no real agent or terminal is started.

use std::path::Path;
use std::sync::Mutex;

use serde_json::{Value, json};
use styr_core::adapter::RawHook;
use styr_core::audit::AuditKind;
use styr_core::event::now_ms;
use styr_core::ids::AgentKind;
use styr_testkit::ClaudeScript;
use styrd::{Daemon, auth, store::Store};
use tokio::sync::watch;

const DEVICE: &str = "fake-phone";
const SECRET: &str = "test-secret";

static OPENED: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn fake_terminal(
    _: &str,
    cwd: &Path,
    _: &str,
    _: &str,
    _: Option<&str>,
) -> anyhow::Result<&'static str> {
    OPENED.lock().unwrap().push(cwd.display().to_string());
    Ok("fake terminal")
}

fn git(dir: &Path, args: &[&str]) {
    let ok = std::process::Command::new("git")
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
        .unwrap()
        .status
        .success();
    assert!(ok, "git {args:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn screen_report_is_kept_and_fixed_once() {
    let t = tempfile::tempdir().unwrap();
    let home = t.path().join("home");
    let repo = home.join("styrman");
    std::fs::create_dir_all(repo.join("ios")).unwrap();
    std::fs::create_dir_all(repo.join("crates/styrd")).unwrap();
    std::fs::create_dir_all(home.join(".styrman/bin")).unwrap();
    std::fs::write(home.join(".styrman/bin/claude"), "").unwrap();
    let home = home.canonicalize().unwrap();
    let repo = repo.canonicalize().unwrap();
    // SAFETY: this binary's only test, set before the daemon starts.
    unsafe {
        std::env::set_var("HOME", &home);
        std::env::set_var("GIT_CONFIG_GLOBAL", "/dev/null");
    }

    let data = t.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    let mut store = Store::open(&data.join("styrd.sqlite")).unwrap();
    store
        .insert_device(DEVICE, "Fake iPhone", &auth::hash_secret(SECRET), now_ms())
        .unwrap();
    let daemon = Daemon::open(store, styrd::default_adapters()).unwrap();
    daemon.reload_push(Some(&data)).unwrap();
    daemon.use_lead_test_terminal(fake_terminal);

    let (_stop, stopped) = watch::channel(false);
    let router = styrd::api::router(daemon.clone(), stopped);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1/looks-wrong", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await });

    let token = auth::make_token(DEVICE, SECRET);
    let http = reqwest::Client::new();
    let post = |url: String| http.post(url).bearer_auth(&token);

    // JPEG magic (ff d8 ff e0), base64.
    let report = json!({
        "note": "  the reply shows twice  ",
        "app": {"version": "0.1.0 (1)", "platform": "iPhone"},
        "sessions": [{"session": "01S", "last_seq": 4,
                      "items": [{"id": "4", "kind": "assistant", "on_screen": true}]}],
        "events": [{"at_ms": 1, "what": "connected"}],
        "screenshot": "/9j/4A==",
        "from_a_newer_app": true,
    });
    assert_eq!(
        http.post(&base)
            .json(&report)
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    let bad = post(base.clone())
        .json(&json!({"screenshot": "aGVsbG8="}))
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), 400, "not a JPEG");

    let saved: Value = post(base.clone())
        .json(&report)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = saved["id"].as_str().unwrap().to_owned();
    let dir = data.join("looks-wrong").join(&id);
    assert_eq!(
        std::fs::read(dir.join("screen.jpg")).unwrap(),
        [0xff, 0xd8, 0xff, 0xe0]
    );
    let stored = std::fs::read_to_string(dir.join("report.json")).unwrap();
    assert!(stored.contains("\"the reply shows twice\"") && !stored.contains("/9j/"));

    // Nowhere known to fix it yet: say what to do, start nothing.
    let none = post(format!("{base}/{id}/fix")).send().await.unwrap();
    assert_eq!(none.status(), 400);
    assert!(none.text().await.unwrap().contains("Styrman's source"));
    assert_eq!(
        post(format!("{base}/..%2F../fix"))
            .send()
            .await
            .unwrap()
            .status(),
        400
    );

    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("ios/project.yml"), "name: Styrman\n").unwrap();
    std::fs::write(repo.join("crates/styrd/Cargo.toml"), "[package]\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "start"]);
    let script = ClaudeScript::new("earlier", repo.to_str().unwrap());
    let (event, mut payload) = script.start();
    payload.as_object_mut().unwrap().remove("transcript_path");
    daemon
        .handle_hook(RawHook {
            agent: AgentKind::Claude,
            event,
            payload,
            launched_by_styr: false,
            agent_pid: None,
            launch_id: None,
            agent_version: None,
            hook_timeout_secs: None,
        })
        .await;
    let native = styr_core::ids::NativeSessionRef::new(AgentKind::Claude, "earlier");
    daemon.set_sharing(&native, true).unwrap();

    let fix = || async {
        post(format!("{base}/{id}/fix"))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()
    };
    let first = fix().await;
    let session = first["session"].as_str().expect("a helper").to_owned();
    assert_eq!(
        fix().await["session"],
        session,
        "a second tap starts nothing"
    );
    // The daemon stopped (or the disk filled) before noting which helper it was.
    std::fs::write(dir.join("fix-session"), "starting").unwrap();
    assert_eq!(fix().await["session"], session, "found by its branch");
    assert_eq!(
        std::fs::read_to_string(dir.join("fix-session")).unwrap(),
        session
    );
    let opened = OPENED.lock().unwrap().clone();
    assert_eq!(opened.len(), 1, "{opened:?}");
    assert!(
        opened[0].contains("styrman-worktrees"),
        "own worktree: {opened:?}"
    );

    let list: Value = http
        .get(&base)
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list["reports"][0]["id"], id);
    assert_eq!(list["reports"][0]["fix_session"], session);
    let audit = Store::open(&data.join("styrd.sqlite"))
        .unwrap()
        .audit_entries(0, 20, None)
        .unwrap();
    assert!(audit.iter().any(|e| e.kind == AuditKind::StartSession));
}
