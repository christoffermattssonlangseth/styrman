//! "Ship it" end to end: a phone, a daemon that stops in the middle of the
//! install (as an install of styrd itself makes it), and the real detached runner.

mod common;

use common::{Ws, connect, http_base, recv, send};
use futures_util::StreamExt;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::time::Duration;
use styr_core::ids::SessionId;
use styr_core::ipc::{Client, Request, Response};
use styr_core::paths::Paths;
use styr_core::phone::{PairResponse, ServerMsg};
use styr_core::ship::{ShipOutcome, ShipRepo};
use styr_core::work::{WorkAction, WorkStage};
use tokio::sync::oneshot;
use tokio_tungstenite::tungstenite;

struct Styrd {
    paths: Paths,
    stop: oneshot::Sender<()>,
    task: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl Styrd {
    async fn start(paths: &Paths) -> Self {
        let (stop, stopped) = oneshot::channel::<()>();
        let task = tokio::spawn(styrd::run_with_test_ship(
            paths.clone(),
            styrd::api::ApiConfig::loopback_ephemeral(),
            env!("CARGO_BIN_EXE_styrd").into(),
            async {
                let _ = stopped.await;
            },
        ));
        let styrd = Self {
            paths: paths.clone(),
            stop,
            task,
        };
        for _ in 0..1500 {
            let pairing = styrd.try_call(Request::CreatePairing).await;
            if matches!(pairing, Some(Response::Pairing { urls, .. }) if !urls.is_empty()) {
                return styrd;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("styrd did not start");
    }

    async fn try_call(&self, request: Request) -> Option<Response> {
        let client = Client::new(&self.paths.socket);
        tokio::task::spawn_blocking(move || client.call(&request).ok())
            .await
            .unwrap()
    }

    async fn call(&self, request: Request) -> Response {
        self.try_call(request).await.expect("styrd answers")
    }

    async fn stop(self) {
        let _ = self.stop.send(());
        self.task.await.unwrap().unwrap();
    }

    async fn url(&self) -> (String, String) {
        let Response::Pairing { code, urls, .. } = self.call(Request::CreatePairing).await else {
            panic!("no pairing");
        };
        (urls[0].clone(), code)
    }
}

fn git(repo: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .current_dir(repo)
        .args(["-c", "user.name=Test", "-c", "user.email=test@example.test"])
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

async fn cards(ws: &mut Ws, ready: impl Fn(&ShipRepo) -> bool) -> ShipRepo {
    let wait = async {
        loop {
            // Not `recv`, which gives up after a few quiet seconds.
            let message = ws.next().await.expect("closed").unwrap();
            let tungstenite::Message::Text(text) = message else {
                continue;
            };
            match serde_json::from_str(text.as_str()).unwrap() {
                ServerMsg::Ship { repos } => {
                    if let Some(card) = repos.into_iter().find(&ready) {
                        return card;
                    }
                }
                ServerMsg::Error { message, id } if id.as_deref() == Some("ship") => {
                    panic!("{message}")
                }
                _ => {}
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(40), wait)
        .await
        .expect("the ship card")
}

async fn wait_for(path: &Path) {
    for _ in 0..1000 {
        if path.exists() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("{} never appeared", path.display());
}

/// A ship in the middle of its install step.
struct UnderWay {
    root: PathBuf,
    repo: PathBuf,
    paths: Paths,
    styrd: Styrd,
    ws: Ws,
    token: String,
    commit: String,
}

/// Ship one item; the install, after `before`, makes `installing`, waits for `go`
/// and makes `late`.
async fn install_under_way(tmp: &Path, before: &str) -> UnderWay {
    let root = tmp.canonicalize().unwrap();
    let paths = Paths::in_dir(&root.join("data"));
    let repo: PathBuf = root.join("harbor");
    std::fs::create_dir_all(repo.join(".styrman")).unwrap();
    let at = |name: &str| root.join(name);
    std::fs::write(
        repo.join(".styrman/ship.toml"),
        format!(
            "[checks]\nrun = 'true'\n[backup]\nneeded = false\n[install]\nrun = '''{before}\ntouch \"{}\"\nwhile ! test -e \"{}\"; do sleep 0.05; done\ntouch \"{}\"'''\n\
             [health]\nrun = 'test -e work.txt && touch \"{}\"'\n[undo]\nrun = 'touch \"{}\"'\n",
            at("installing").display(),
            at("go").display(),
            at("late").display(),
            at("healthy").display(),
            at("undone").display(),
        ),
    )
    .unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "Start"]);
    git(&repo, &["checkout", "-q", "-b", "work"]);
    std::fs::write(repo.join("work.txt"), "work\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "Work"]);
    let commit = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["checkout", "-q", "main"]);

    let styrd = Styrd::start(&paths).await;
    let (url, code) = styrd.url().await;
    let paired: PairResponse = reqwest::Client::new()
        .post(format!("{}/v1/pair", http_base(&url)))
        .json(&json!({"code": code, "device_name": "Test iPhone"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let mut script = styr_testkit::ClaudeScript::new("lead", repo.to_str().unwrap());
    for (event, mut payload) in [script.start(), script.prompt("/styr")] {
        payload.as_object_mut().unwrap().remove("transcript_path");
        let hook =
            serde_json::from_value(json!({"agent": "claude", "event": event, "payload": payload}))
                .unwrap();
        styrd.call(Request::Hook { hook }).await;
    }
    let mut ws = connect(&url, &paired.token).await.unwrap();
    let ServerMsg::Hello { ship_supported, .. } = recv(&mut ws).await else {
        panic!("no hello");
    };
    assert!(ship_supported);
    let session: SessionId = loop {
        if let ServerMsg::Sessions { sessions } = recv(&mut ws).await {
            break sessions[0].id.clone();
        }
    };
    let work = |action| Request::Work {
        action,
        session: Some(session.clone()),
        launch_id: None,
    };
    let add = WorkAction::Add {
        title: "Work".into(),
        stage: None,
        note: None,
    };
    styrd.call(work(add)).await;
    send(&mut ws, json!({"type": "ship_subscribe"})).await;
    let ready = WorkAction::Set {
        item: "Work".into(),
        stage: Some(WorkStage::Ready),
        note: None,
        title: None,
        outline: None,
        commit: Some(commit.clone()),
    };
    styrd.call(work(ready)).await;

    let card = cards(&mut ws, |c| !c.items.is_empty()).await;
    assert!(card.needs_accept);
    send(
        &mut ws,
        json!({"type": "accept_ship", "repo": card.repo, "sha256": card.sha256}),
    )
    .await;
    let card = cards(&mut ws, |c| !c.needs_accept).await;
    send(
        &mut ws,
        json!({
            "type": "start_ship", "repo": card.repo, "sha256": card.sha256,
            "base_commit": card.base_commit,
            "items": [{"id": card.items[0].id, "commit": commit}],
        }),
    )
    .await;
    wait_for(&at("installing")).await;
    UnderWay {
        root,
        repo,
        paths,
        styrd,
        ws,
        token: paired.token,
        commit,
    }
}

/// The installer goes on when its runner is killed, and ignores a polite signal.
/// It must be stopped before the undo, or it would install over what that restored.
#[tokio::test]
async fn an_installer_whose_runner_died_is_stopped_before_the_undo() {
    let tmp = tempfile::tempdir().unwrap();
    let mut ship = install_under_way(tmp.path(), "trap '' TERM").await;
    let runner = format!("ship-run {}", ship.root.display());
    let killed = std::process::Command::new("pkill")
        .args(["-KILL", "-f", &runner])
        .status()
        .unwrap();
    assert!(killed.success(), "no runner to kill");
    let card = cards(&mut ship.ws, |c| {
        c.run.as_ref().is_some_and(|r| r.outcome.is_done())
    })
    .await;
    let run = card.run.unwrap();
    assert_eq!(run.outcome, ShipOutcome::Undone, "{run:?}");
    assert!(ship.root.join("undone").exists());
    std::fs::write(ship.root.join("go"), "").unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!ship.root.join("late").exists(), "the installer went on");
    assert_ne!(git(&ship.repo, &["rev-parse", "main"]), ship.commit);
    drop(ship.ws);
    ship.styrd.stop().await;
}

#[tokio::test]
async fn an_install_that_stops_styrd_still_gets_its_health_check() {
    let tmp = tempfile::tempdir().unwrap();
    let UnderWay {
        root,
        repo,
        paths,
        styrd,
        ws,
        token,
        commit,
    } = install_under_way(tmp.path(), "").await;
    let at = |name: &str| root.join(name);
    drop(ws);
    styrd.stop().await;

    // Nobody but the runner is left.
    std::fs::write(at("go"), "").unwrap();
    wait_for(&at("healthy")).await;

    let styrd = Styrd::start(&paths).await;
    let (url, _) = styrd.url().await;
    let mut ws = connect(&url, &token).await.unwrap();
    send(&mut ws, json!({"type": "ship_subscribe"})).await;
    let card = cards(&mut ws, |c| {
        c.run.as_ref().is_some_and(|r| r.outcome.is_done())
    })
    .await;
    assert_eq!(card.run.unwrap().outcome, ShipOutcome::Installed);
    assert!(
        card.items.is_empty(),
        "it moved to Installed: {:?}",
        card.items
    );
    assert_eq!(git(&repo, &["rev-parse", "main"]), commit);
    assert!(!at("undone").exists());
    drop(ws);
    styrd.stop().await;
}
