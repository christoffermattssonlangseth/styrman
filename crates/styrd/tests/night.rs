//! A whole confirm night against an in-process daemon in a temp dir (its own
//! socket, database and data folder; never the real daemon): a tiny git repo, a
//! fake evaluation in sh, and three variants (faster, the same, and one that
//! edits the protected evaluation). Then stopping a slow night half-way.

mod common;
use common::*;
use rusqlite::OptionalExtension;
use serde_json::Value;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};
use styr_core::ipc::{Request, Response};
use styr_core::night::{NightDetail, NightKind, NightRequest, NightResponse, NightState, Verdict};
use styr_core::phone::PairResponse;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// Reads app/speed.txt and app/quality.txt; one line per task in {tasks}.
/// `SLEEP` in app/sleep.txt makes each task take that long.
const EVAL: &str = r#"#!/bin/sh
tasks="$1"; out="$2"; seed="$3"
speed=$(cat app/speed.txt)
quality=$(cat app/quality.txt)
[ -f app/sleep.txt ] && sleep "$(cat app/sleep.txt)"
while read -r line; do
  id=$(printf '%s' "$line" | sed 's/.*"id": *"\([^"]*\)".*/\1/')
  n=$(printf '%s' "$id" | tr -dc 0-9)
  jitter=$(( (n * 7 + seed) % 5 ))
  echo "{\"task\":\"$id\",\"repeat\":1,\"seed\":$seed,\"metrics\":{\"seconds\":$speed.$jitter,\"score\":$quality},\"ok\":true}" >> "$out"
done < "$tasks"
"#;

const PLAN: &str = r#"
kind: confirm
title: Faster, not worse
goal: Make it faster without losing score.
baseline: main
variants:
  - { name: A, ref: exp/fast }
  - { name: B, ref: exp/same }
  - { name: C, ref: exp/cheat }
evaluation:
  command: sh eval/run.sh {tasks} {out} {seed}
  tasks: eval/tasks.jsonl
  holdout: { fraction: 0.5, seed: 7 }
  repeats: 2
  seeds: [1, 2]
  protected: [eval/]
  timeout_per_task: 20s
metrics:
  primary: { name: seconds, better: lower }
  guardrails:
    - { name: score, better: higher, margin: 0.01 }
alpha: 0.05
"#;

fn repo(dir: &Path) {
    git(dir, &["init", "-q", "-b", "main"]);
    std::fs::create_dir_all(dir.join("eval")).unwrap();
    std::fs::create_dir_all(dir.join("app")).unwrap();
    std::fs::create_dir_all(dir.join(".styrman/nights")).unwrap();
    std::fs::write(dir.join("eval/run.sh"), EVAL).unwrap();
    let tasks: String = (1..=12)
        .map(|i| format!("{{\"id\": \"t{i}\"}}\n"))
        .collect();
    std::fs::write(dir.join("eval/tasks.jsonl"), tasks).unwrap();
    std::fs::write(dir.join("app/speed.txt"), "10").unwrap();
    std::fs::write(dir.join("app/quality.txt"), "1").unwrap();
    std::fs::write(dir.join(".styrman/nights/faster.yaml"), PLAN).unwrap();
    let slow = PLAN
        .replace("title: Faster, not worse", "title: Slow")
        .replace("baseline: main", "baseline: exp/slow")
        .replace("repeats: 2", "repeats: 3");
    std::fs::write(dir.join(".styrman/nights/slow.yaml"), slow).unwrap();
    git(dir, &["add", "."]);
    git(dir, &["commit", "-qm", "base"]);
    let branch = |name: &str, f: &dyn Fn()| {
        git(dir, &["checkout", "-qb", name, "main"]);
        f();
        git(dir, &["commit", "-qam", name]);
    };
    branch("exp/fast", &|| {
        std::fs::write(dir.join("app/speed.txt"), "7").unwrap();
    });
    branch("exp/same", &|| {
        std::fs::write(dir.join("README"), "docs only").unwrap();
        git(dir, &["add", "README"]);
    });
    branch("exp/cheat", &|| {
        std::fs::write(dir.join("app/speed.txt"), "5").unwrap();
        std::fs::write(
            dir.join("eval/run.sh"),
            EVAL.replace("seconds\\\":$speed", "seconds\\\":1"),
        )
        .unwrap();
    });
    branch("exp/slow", &|| {
        std::fs::write(dir.join("app/sleep.txt"), "1").unwrap();
        git(dir, &["add", "app/sleep.txt"]);
    });
    git(dir, &["checkout", "-q", "main"]);
}

async fn night(d: &Daemon, req: NightRequest) -> Result<NightResponse, String> {
    let c = styr_core::ipc::Client::new(&d.paths.socket).with_timeout(None);
    let r = tokio::task::spawn_blocking(move || {
        c.call(&Request::Night {
            night: req,
            folder: None,
        })
    })
    .await
    .unwrap();
    match r {
        Ok(Response::Night { night }) => Ok(night),
        Ok(Response::Error { message }) => Err(message),
        Ok(other) => panic!("{other:?}"),
        Err(e) => Err(e.to_string()),
    }
}

async fn get(d: &Daemon, id: &str) -> NightDetail {
    match night(d, NightRequest::Get { id: id.into() }).await.unwrap() {
        NightResponse::Detail { detail } => *detail,
        other => panic!("{other:?}"),
    }
}

async fn wait_done(d: &Daemon, id: &str, secs: u64) -> NightDetail {
    let t = Instant::now();
    loop {
        let n = get(d, id).await;
        if n.summary.state.is_done() {
            return n;
        }
        assert!(
            t.elapsed() < Duration::from_secs(secs),
            "still {:?}",
            n.summary
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[test]
fn night_start_records_the_agent_caller_and_accepts_legacy_requests() {
    let d = styr_testkit::TestDaemon::start_as_owner();
    let tmp = tempfile::tempdir().unwrap();
    repo(tmp.path());
    let folder = tmp.path().canonicalize().unwrap();
    let client = d.client();
    let launch = "night-test-lead";
    let shared = client
        .call(&Request::ShareLaunch {
            launch_id: launch.into(),
            shared: true,
            agent: Some(styr_core::ids::AgentKind::Claude),
            cwd: Some(folder.clone()),
            agent_pid: None,
        })
        .unwrap();
    assert!(matches!(shared, Response::LaunchShared { sessions: 1 }));
    let Response::Peers { me: Some(lead), .. } = client
        .call(&Request::Peers {
            launch_id: Some(launch.into()),
        })
        .unwrap()
    else {
        panic!("expected a shared lead session");
    };

    // Both starts are scheduled far enough ahead that no evaluation runs.
    let at_ms = styr_core::event::now_ms() + 3_600_000;
    let legacy: NightRequest = serde_json::from_value(serde_json::json!({
        "night_op": "start",
        "folder": folder,
        "name_or_id": "slow",
        "at_ms": at_ms
    }))
    .unwrap();
    assert!(
        serde_json::to_value(&legacy)
            .unwrap()
            .get("launch_id")
            .is_none()
    );
    let agent = NightRequest::Start {
        folder: Some(folder.to_string_lossy().into_owned()),
        name_or_id: "faster".into(),
        at_ms: Some(at_ms),
        launch_id: Some(launch.into()),
    };
    let db = rusqlite::Connection::open_with_flags(
        &d.paths.db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    for (request, starter) in [(agent, Some(lead.as_str())), (legacy, None)] {
        let Response::Night {
            night: NightResponse::Detail { detail },
        } = client
            .call(&Request::Night {
                night: request,
                folder: None,
            })
            .unwrap()
        else {
            panic!("expected a scheduled night");
        };
        assert_eq!(detail.summary.start_at_ms, Some(at_ms));
        let saved: Option<String> = db
            .query_row(
                "SELECT value FROM meta WHERE key = ?1",
                [format!("night_starter.{}", detail.summary.id)],
                |row| row.get(0),
            )
            .optional()
            .unwrap();
        assert_eq!(saved.as_deref(), starter);
    }
}

#[tokio::test]
async fn night_names_resolve_to_the_latest_run_in_the_callers_repo() {
    let store = styrd::store::Store::open_in_memory().unwrap();
    let d = styrd::Daemon::open(store, vec![]).unwrap();
    let local = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let local_repo = local.path().canonicalize().unwrap();
    let other_repo = other.path().canonicalize().unwrap();
    repo(&local_repo);
    repo(&other_repo);
    let first = d.night_lock(Some(&local_repo), "faster").unwrap();
    let stopped = d
        .handle(Request::Night {
            night: NightRequest::Stop {
                id: "faster".into(),
            },
            folder: Some(local_repo.join("app")),
        })
        .await;
    let Response::Night {
        night: NightResponse::Detail { detail: stopped },
    } = stopped
    else {
        panic!("expected stopped night: {stopped:?}");
    };
    assert_eq!(stopped.summary.id, first.summary.id);
    assert_eq!(stopped.summary.state, NightState::Stopped);

    let latest = d.night_lock(Some(local_repo.as_path()), "faster").unwrap();
    let elsewhere = d.night_lock(Some(other_repo.as_path()), "faster").unwrap();
    assert_ne!(first.summary.id, latest.summary.id);
    for (folder, lookup, expected) in [
        (Some(local_repo.as_path()), "faster", &latest.summary.id),
        (Some(other_repo.as_path()), "faster", &elsewhere.summary.id),
        (
            Some(other_repo.as_path()),
            first.summary.id.as_str(),
            &first.summary.id,
        ),
        (None, first.summary.id.as_str(), &first.summary.id),
    ] {
        let response = d
            .handle(Request::Night {
                night: NightRequest::Get { id: lookup.into() },
                folder: folder.map(Path::to_owned),
            })
            .await;
        let Response::Night {
            night: NightResponse::Detail { detail },
        } = response
        else {
            panic!("expected night detail: {response:?}");
        };
        assert_eq!(&detail.summary.id, expected);
    }
    let report = d
        .handle(Request::Night {
            night: NightRequest::Report {
                id: "faster".into(),
            },
            folder: Some(local_repo),
        })
        .await;
    let Response::Error { message } = report else {
        panic!("expected missing report: {report:?}");
    };
    assert!(
        message.contains("night faster has no report yet (locked)"),
        "{message}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_confirm_night_end_to_end() {
    let d = Daemon::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let r = tmp.path().join("repo");
    std::fs::create_dir_all(&r).unwrap();
    repo(&r);
    let r = r.canonicalize().unwrap();
    let folder = r.to_string_lossy().into_owned();

    // Check: valid, and the dry run works on 3 tasks.
    let NightResponse::Check { check } = night(
        &d,
        NightRequest::Check {
            folder: folder.clone(),
            name: "faster".into(),
        },
    )
    .await
    .unwrap() else {
        panic!()
    };
    assert!(check.problems.is_empty(), "{:?}", check.problems);
    assert_eq!((check.tasks, check.holdout_tasks), (12, 6));
    assert_eq!(check.dry_run.len(), 3);
    assert!(
        check.dry_run.iter().all(|t| t.outcome == "ok"),
        "{:?}",
        check.dry_run
    );
    assert_eq!(
        git(&r, &["worktree", "list"]).lines().count(),
        1,
        "dry run cleaned up"
    );

    // Start (locks first) and wait for the morning.
    let NightResponse::Detail { detail } = night(
        &d,
        NightRequest::Start {
            folder: Some(folder.clone()),
            name_or_id: "faster".into(),
            at_ms: None,
            launch_id: None,
        },
    )
    .await
    .unwrap() else {
        panic!()
    };
    let id = detail.summary.id.clone();
    assert_eq!(
        detail.summary.id, check.id,
        "the checked plan is the one locked"
    );
    assert_eq!(detail.plan_yaml.as_deref(), Some(PLAN));
    let n = wait_done(&d, &id, 90).await;
    let s = &n.summary;
    assert_eq!(s.state, NightState::Reported, "{s:?}");
    assert_eq!(s.holdout_tasks, 6);
    assert_eq!(s.flaky_tasks, 0);
    let v = |name: &str| s.variants.iter().find(|v| v.name == name).unwrap();
    assert_eq!(v("baseline").tasks_done, 12);
    assert_eq!(v("A").verdict, Some(Verdict::Better), "{:#?}", s.variants);
    let p = v("A").primary.as_ref().unwrap();
    assert!((p.delta + 3.0).abs() < 1e-9, "{p:?}");
    assert!(v("A").guardrails[0].ok);
    assert_eq!(v("B").verdict, Some(Verdict::NotBetter));
    assert_eq!(v("C").verdict, Some(Verdict::Disqualified));
    assert_eq!(v("C").disqualified.as_deref(), Some("changed eval/run.sh"));
    assert_eq!(v("C").tasks_done, 0, "a disqualified variant isn't run");
    assert!(
        s.stages.iter().all(|st| st.finished_ms.is_some()),
        "{:?}",
        s.stages
    );
    assert_eq!(
        git(&r, &["worktree", "list"]).lines().count(),
        1,
        "checkouts removed"
    );
    assert_eq!(
        git(&r, &["status", "--porcelain"]),
        "",
        "user's checkout untouched"
    );

    // The report, as a result package with provenance.
    let NightResponse::Report {
        markdown,
        result_id,
    } = night(&d, NightRequest::Report { id: id.clone() })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert!(
        markdown.contains("A is 2") && markdown.contains("% faster, score within margin"),
        "{markdown}"
    );
    assert!(markdown.contains("disqualified: changed eval/run.sh"));
    let Response::ResultDetail { detail: res } = d
        .call(Request::GetResult {
            id: result_id.clone().unwrap(),
        })
        .await
    else {
        panic!()
    };
    assert_eq!(res.path, ".styrman/nights/faster.report.md");
    let ver = &res.versions[0];
    assert_eq!(ver.mime, "text/markdown");
    assert_eq!(ver.agent, "styrd");
    assert!(
        ver.inputs
            .iter()
            .any(|i| i.sha256.as_deref() == s.plan_sha256.as_deref())
    );
    assert!(ver.inputs.iter().any(|i| i.path == "eval/tasks.jsonl"));
    assert!(ver.inputs.iter().any(|i| i.path.ends_with("raw/A.jsonl")));
    assert_eq!(
        ver.code.as_ref().unwrap().commit,
        git(&r, &["rev-parse", "main"])
    );
    let raw = std::fs::read_to_string(
        &ver.inputs
            .iter()
            .find(|i| i.path.ends_with("raw/A.jsonl"))
            .unwrap()
            .path,
    )
    .unwrap();
    assert_eq!(raw.lines().count(), 12);

    // Over HTTP, as the app sees it.
    let (code, _, urls) = d.pairing().await;
    let base = http_base(&urls[0]);
    let paired: PairResponse = pair(&d, &base, &code).await.json().await.unwrap();
    let http = reqwest::Client::new();
    let j: Value = http
        .get(format!("{base}/v1/nights/{id}"))
        .bearer_auth(&paired.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(j["state"], "reported");
    assert_eq!(j["kind"], "confirm");
    assert!(j["notebook"].is_null());
    assert_eq!(j["variants"][1]["verdict"], "better");
    assert!(j["variants"][1]["primary"]["ci_low"].is_number());
    assert_eq!(j["variants"][3]["disqualified"], "changed eval/run.sh");
    assert_eq!(j["report_result_id"], Value::String(result_id.unwrap()));
    assert!(j["plan_yaml"].as_str().unwrap().contains("kind: confirm"));
    let list: Value = http
        .get(format!("{base}/v1/nights"))
        .bearer_auth(&paired.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list["nights"][0]["id"], Value::String(id.clone()));
    let confirm = http
        .post(format!("{base}/v1/nights/{id}/confirm"))
        .bearer_auth(&paired.token)
        .json(&serde_json::json!({"lead": 0}))
        .send()
        .await
        .unwrap();
    assert_eq!(confirm.status(), 400);
    let body: Value = confirm.json().await.unwrap();
    assert!(
        body.to_string()
            .contains("confirm night; it has variants, not leads"),
        "{body}"
    );

    // Apply: a branch at the variant, never a merge; not for a disqualified one.
    let applied: Value = http
        .post(format!("{base}/v1/nights/{id}/apply"))
        .bearer_auth(&paired.token)
        .json(&serde_json::json!({"variant": "A"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(applied["branch"], "night/faster/A");
    assert_eq!(
        git(&r, &["rev-parse", "night/faster/A"]),
        git(&r, &["rev-parse", "exp/fast"])
    );
    assert_eq!(git(&r, &["branch", "--show-current"]), "main");
    let NightResponse::Applied { branch } = night(
        &d,
        NightRequest::Apply {
            id: id.clone(),
            variant: "A".into(),
        },
    )
    .await
    .unwrap() else {
        panic!()
    };
    assert_eq!(branch, "night/faster/A-2");
    let err = night(
        &d,
        NightRequest::Apply {
            id: id.clone(),
            variant: "C".into(),
        },
    )
    .await
    .unwrap_err();
    assert!(err.contains("disqualified"), "{err}");

    // A slow night stopped half-way ends with a partial report.
    let NightResponse::Detail { detail } = night(
        &d,
        NightRequest::Start {
            folder: Some(folder.clone()),
            name_or_id: "slow".into(),
            at_ms: None,
            launch_id: None,
        },
    )
    .await
    .unwrap() else {
        panic!()
    };
    let slow = detail.summary.id.clone();
    let t = Instant::now();
    while get(&d, &slow)
        .await
        .summary
        .variants
        .iter()
        .all(|v| v.tasks_done == 0)
    {
        assert!(t.elapsed() < Duration::from_secs(30));
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    night(&d, NightRequest::Stop { id: slow.clone() })
        .await
        .unwrap();
    let n = wait_done(&d, &slow, 20).await;
    assert_eq!(n.summary.state, NightState::Stopped);
    assert!(n.summary.report_result_id.is_some());
    assert!(
        n.summary
            .variants
            .iter()
            .skip(1)
            .filter(|v| v.disqualified.is_none())
            .all(|v| v.verdict == Some(Verdict::Incomplete)),
        "{:?}",
        n.summary.variants
    );
    let NightResponse::Report { markdown, .. } =
        night(&d, NightRequest::Report { id: slow.clone() })
            .await
            .unwrap()
    else {
        panic!()
    };
    assert!(markdown.contains("Stopped"), "{markdown}");
    assert_eq!(git(&r, &["worktree", "list"]).lines().count(), 1);

    d.stop().await;
}

/// An explore night over IPC and HTTP, short of starting it (that would start
/// real agents): checked, locked with its attempts, listed for the app, its
/// lead actions refused until there's a notebook, then stopped before it ran.
#[tokio::test(flavor = "multi_thread")]
async fn an_explore_night_is_checked_locked_listed_and_stopped() {
    // What the agents' `--version`/`--help` say, so no real agent binary runs.
    let help = tempfile::tempdir().unwrap();
    std::fs::write(
        help.path().join("claude.txt"),
        "2.1.341 (Claude Code)\n  --permission-mode <mode> (choices: \"acceptEdits\", \"default\", \"plan\")\n  --plugin-dir <path>\n  --restricted\n  --settings <file-or-json>\n  --strict-mcp-config\n  --tools <tools...>\n",
    )
    .unwrap();
    std::fs::write(
        help.path().join("codex.txt"),
        "codex-cli 0.173.0\n  --sandbox <SANDBOX_MODE> [possible values: read-only, workspace-write]\n  --ask-for-approval <APPROVAL_POLICY>\n    on-request\n",
    )
    .unwrap();
    // SAFETY: only this test reads it, and only a night's agent check looks at it.
    unsafe { std::env::set_var("STYRMAN_AGENT_HELP_DIR", help.path()) };
    let d = Daemon::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let r = tmp.path().join("repo");
    std::fs::create_dir_all(&r).unwrap();
    repo(&r);
    let r = r.canonicalize().unwrap();
    let folder = r.to_string_lossy().into_owned();
    std::fs::write(
        r.join(".styrman/nights/wide.yaml"),
        "kind: explore\ntitle: Wide\ndirection: Make it faster.\nagents: { claude: 2, codex: 1 }\nideas: [1]\nbudget: { per_agent_minutes: 20, stop_at: \"07:30\" }\nunattended: { allow: [inside_worktree, \"cargo test\"], also: workspace_rules }\n",
    )
    .unwrap();
    std::fs::write(
        r.join(".styrman/nights/bad.yaml"),
        "kind: explore\ndirection: x\nagents: { claude: 1 }\nunattended: { allow: [\"git push\", git] }\n",
    )
    .unwrap();
    std::fs::write(
        r.join(".styrman/nights/agy.yaml"),
        "kind: explore\ndirection: x\nagents: { agy: 1 }\n",
    )
    .unwrap();

    // An idea to try, by the agent it names.
    let c = styr_core::ipc::Client::new(&d.paths.socket);
    let f = folder.clone();
    tokio::task::spawn_blocking(move || {
        c.call(&Request::SaveIdea {
            idea: styr_core::phone::Idea {
                id: "i1".into(),
                folder: f,
                text: "Cache tool schemas: fewer tokens per call (Codex, S)".into(),
                created_ms: 1,
                tried: None,
            },
        })
    })
    .await
    .unwrap()
    .unwrap();

    let NightResponse::Check { check } = night(
        &d,
        NightRequest::Check {
            folder: folder.clone(),
            name: "wide".into(),
        },
    )
    .await
    .unwrap() else {
        panic!()
    };
    assert_eq!(check.kind, NightKind::Explore);
    assert!(check.problems.is_empty(), "{:?}", check.problems);
    assert_eq!(check.baseline, "main");
    assert!(
        check.notes[0].starts_with("4 attempts in parallel, 20 minutes each"),
        "{:?}",
        check.notes
    );
    assert_eq!(
        check.variants,
        [
            "idea 1 (Codex): Cache tool schemas",
            "Claude × 2 on the direction",
            "Codex × 1 on the direction"
        ]
    );
    let NightResponse::Check { check: bad } = night(
        &d,
        NightRequest::Check {
            folder: folder.clone(),
            name: "bad".into(),
        },
    )
    .await
    .unwrap() else {
        panic!()
    };
    assert!(
        bad.problems
            .iter()
            .any(|p| p.contains("can't be allowed unattended")),
        "{:?}",
        bad.problems
    );
    let NightResponse::Check { check: agy } = night(
        &d,
        NightRequest::Check {
            folder: folder.clone(),
            name: "agy".into(),
        },
    )
    .await
    .unwrap() else {
        panic!()
    };
    assert!(
        agy.problems
            .iter()
            .any(|p| p.contains("agy can't run unattended")),
        "{:?}",
        agy.problems
    );
    for want in ["\"git\" alone allows every `git` command"] {
        assert!(
            bad.problems.iter().any(|p| p.contains(want)),
            "{want}: {:?}",
            bad.problems
        );
    }
    assert!(
        !check
            .problems
            .iter()
            .any(|p| p.contains("can't run unattended")),
        "{:?}",
        check.problems
    );
    assert!(
        check
            .notes
            .iter()
            .any(|n| n.contains("the checks and `eval` run")),
        "{:?}",
        check.notes
    );

    let NightResponse::Detail { detail } = night(
        &d,
        NightRequest::Lock {
            folder: Some(folder.clone()),
            name_or_id: "wide".into(),
        },
    )
    .await
    .unwrap() else {
        panic!()
    };
    let id = detail.summary.id.clone();
    assert_eq!(detail.summary.state, NightState::Locked);
    assert!(detail.summary.variants.is_empty());
    let a = &detail.summary.attempts;
    assert_eq!(a.len(), 4);
    assert_eq!(a[0].idea_id.as_deref(), Some("i1"));
    assert_eq!(a[0].idea_number, Some(1));
    assert_eq!(a[0].agent, styr_core::ids::AgentKind::Codex);
    assert!(a.iter().all(|a| a.state == "waiting" && a.minutes == 20));

    let (code, _, urls) = d.pairing().await;
    let base = http_base(&urls[0]);
    let paired: PairResponse = pair(&d, &base, &code).await.json().await.unwrap();
    let http = reqwest::Client::new();
    let j: Value = http
        .get(format!("{base}/v1/nights/{id}"))
        .bearer_auth(&paired.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(j["kind"], "explore");
    assert_eq!(j["attempts"][0]["agent"], "codex");
    assert_eq!(j["attempts"][1]["state"], "waiting");
    assert!(j["notebook"].is_null());
    let list: Value = http
        .get(format!("{base}/v1/nights?folder={folder}"))
        .bearer_auth(&paired.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let listed = list["nights"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["id"] == Value::String(id.clone()))
        .unwrap();
    assert_eq!(listed["attempts"].as_array().unwrap().len(), 4);

    let post = |path: String, body: Value| {
        let http = http.clone();
        let token = paired.token.clone();
        async move {
            let r = http
                .post(path)
                .bearer_auth(token)
                .json(&body)
                .send()
                .await
                .unwrap();
            let status = r.status().as_u16();
            (status, r.text().await.unwrap())
        }
    };
    let (status, body) = post(
        format!("{base}/v1/nights/{id}/confirm"),
        serde_json::json!({"lead": 0}),
    )
    .await;
    assert_eq!(status, 400);
    assert!(body.contains("has no notebook yet"), "{body}");
    let (status, body) = post(format!("{base}/v1/nights/{id}/leads/0/apply"), Value::Null).await;
    assert_eq!(status, 400, "{body}");
    let (status, _) = post(format!("{base}/v1/nights/{id}/leads/0/merge"), Value::Null).await;
    assert_eq!(status, 404);
    let (status, _) = post(
        format!("{base}/v1/nights/{id}/dead_ends/0/apply"),
        Value::Null,
    )
    .await;
    assert_eq!(status, 404);
    let (status, body) = post(
        format!("{base}/v1/nights/{id}/apply"),
        serde_json::json!({"variant": "A"}),
    )
    .await;
    assert_eq!(status, 400);
    assert!(body.contains("leads, not variants"), "{body}");

    // Stopped before it started: no agent was launched, nothing touched.
    let NightResponse::Detail { detail } = night(&d, NightRequest::Stop { id: id.clone() })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(detail.summary.state, NightState::Stopped);
    assert_eq!(git(&r, &["worktree", "list"]).lines().count(), 1);
    assert_eq!(git(&r, &["branch", "--list", "night/*"]), "");

    d.stop().await;
}
