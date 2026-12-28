//! In-process daemon regression with a private, synthetic history. No agent
//! transcripts, home directory, live agents, or real Styrman data are involved.
use rusqlite::params;
use std::time::{Duration, Instant};
use styr_core::checks::{ChecksBrief, ChecksRun, ChecksState};
use styr_core::event::{EventKind, EventSource, Level, Origin, StartKind, TextMode};
use styr_core::ids::{AgentKind, NativeSessionRef, SessionId};
use styr_core::ipc::{Client, Request, Response, SessionUpdate};
use styr_core::paths::Paths;
use styr_core::{SessionStatus, StatusTracker};
use styrd::{Daemon, store::Store};

const SESSIONS: usize = 500;
const EVENTS: usize = 200;
const ENDED: usize = 450;
// Generous debug-build/loaded CI budget, not a microbenchmark threshold.
const BOUND: Duration = Duration::from_secs(5);

fn native(i: usize) -> NativeSessionRef {
    NativeSessionRef::new(AgentKind::Claude, format!("history-{i}"))
}

fn started(i: usize, start: StartKind) -> EventKind {
    EventKind::SessionStarted {
        agent: AgentKind::Claude,
        native: native(i),
        cwd: None,
        workspace_roots: vec![],
        model: None,
        title: None,
        start,
    }
}

fn prompt(origin: Origin) -> EventKind {
    EventKind::UserMessage {
        text: "A historical prompt".into(),
        origin,
        prompt_id: None,
    }
}

fn check(id: &SessionId, paths: &Paths, run: &str, state: ChecksState) -> ChecksRun {
    ChecksRun {
        brief: ChecksBrief {
            run: run.into(),
            state,
            summary: "historical check".into(),
            passed: Some(3),
            failed: None,
            started_ms: 10,
            duration_ms: Some(5),
            inferred: false,
            failure: None,
            rehearsed: false,
            by_command: None,
        },
        session: Some(id.clone()),
        root: paths.data_dir.join("repo"),
        commands: vec![],
        output: "historical output".repeat(100),
        truncated: false,
        freshness: None,
        rehearsal: None,
    }
}

fn seed(paths: &Paths) -> Vec<SessionId> {
    let mut store = Store::open(&paths.db).unwrap();
    let ids: Vec<_> = (0..SESSIONS)
        .map(|i| {
            let mut update = SessionUpdate::for_native(native(i));
            // Some relationships cross folders; one parent is private.
            update.cwd = Some(
                paths
                    .data_dir
                    .join(if i % 2 == 0 { "repo" } else { "other" }),
            );
            let (r, _) = store.upsert_session(&update, i as i64).unwrap();
            store.set_shared(&r.id, i != 0, i as i64).unwrap();
            r.id
        })
        .collect();
    store
        .set_meta(&format!("name.{}", ids[2]), "Old named session")
        .unwrap();
    store
        .set_meta(&format!("helper_of.{}", ids[3]), ids[0].as_str())
        .unwrap();
    store
        .save_checks_run(
            &check(&ids[2], paths, "older", ChecksState::Failed),
            None,
            None,
        )
        .unwrap();
    store
        .save_checks_run(
            &check(&ids[2], paths, "newer", ChecksState::Passed),
            None,
            None,
        )
        .unwrap();
    store
        .save_checks_run(
            &check(&ids[3], paths, "interrupted", ChecksState::Running),
            None,
            None,
        )
        .unwrap();
    drop(store);

    // Seed in one transaction; fixture creation time isn't startup time. Use
    // the same persisted JSON and indexes as Store::append.
    let mut conn = rusqlite::Connection::open(&paths.db).unwrap();
    let tx = conn.transaction().unwrap();
    {
        let mut insert = tx
            .prepare("INSERT INTO events VALUES (?1, ?2, ?3, 'hook', ?4, ?5)")
            .unwrap();
        let mut update = tx
            .prepare("UPDATE sessions SET last_seq = ?2 WHERE id = ?1")
            .unwrap();
        for (i, id) in ids.iter().enumerate() {
            let events = (1..=EVENTS).map(|seq| match seq {
                1 => started(i, StartKind::New),
                2 => prompt(Origin::Remote(format!("agent:{}", ids[0]).into())),
                3 => prompt(Origin::Terminal), // terminal echo is not a new prompt
                // Trailing notices after SessionEnded must not force a replay.
                n if n == EVENTS - 1 && i < ENDED => EventKind::SessionEnded { reason: None },
                n if n == EVENTS => EventKind::Notice {
                    level: Level::Info,
                    text: "notice".into(),
                },
                _ => EventKind::AssistantMessage {
                    message: format!("message-{seq}").into(),
                    text: format!("Historical answer {seq}: {}", "text ".repeat(50)),
                    mode: TextMode::Final,
                },
            });
            for (seq, kind) in events.enumerate() {
                insert
                    .execute(params![
                        id.as_str(),
                        (seq + 1) as i64,
                        i as i64,
                        kind.name(),
                        serde_json::to_string(&kind).unwrap()
                    ])
                    .unwrap();
            }
            update.execute(params![id.as_str(), EVENTS as i64]).unwrap();
        }
    }
    tx.commit().unwrap();
    ids
}

fn drop_perf_indexes(paths: &Paths) {
    // Exercise the first restart on an existing DB as well: the new indexes
    // have not yet been built.
    rusqlite::Connection::open(&paths.db)
        .unwrap()
        .execute_batch(
            "DROP INDEX events_prompts;
         DROP INDEX events_lifecycle_requests;
         DROP INDEX events_at_ms;",
        )
        .unwrap();
}

#[test]
fn large_history_summaries_match_individual_summaries() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::in_dir(dir.path());
    let ids = seed(&paths);
    drop_perf_indexes(&paths);
    let start = Instant::now();
    let store = Store::open(&paths.db).unwrap();
    let migration = start.elapsed();
    // Compare to the old startup's unconditional replay on the same history.
    let start = Instant::now();
    let expected: std::collections::HashMap<_, _> = ids
        .iter()
        .map(|id| {
            let kinds = store.event_kinds(id).unwrap();
            let tracker = StatusTracker::replay(&kinds);
            (id.clone(), (tracker.status(), tracker.activity()))
        })
        .collect();
    let full_replay = start.elapsed();
    let start = Instant::now();
    let daemon = Daemon::open(store, vec![]).unwrap();
    let open = start.elapsed();

    let start = Instant::now();
    let list = daemon.summaries(true).unwrap();
    let batch = start.elapsed();
    assert_eq!(list.len(), SESSIONS);
    assert_eq!(
        list.iter()
            .filter(|s| s.status == SessionStatus::Done)
            .count(),
        ENDED
    );
    let start = Instant::now();
    for item in &list {
        assert_eq!(daemon.summary(&item.id).unwrap().as_ref(), Some(item));
        assert_eq!((item.status, item.activity.clone()), expected[&item.id]);
    }
    let individual = start.elapsed();
    let shared: Vec<_> = list.into_iter().filter(|s| s.shared).collect();
    assert_eq!(daemon.summaries(false).unwrap(), shared);
    assert_eq!(
        daemon.summary(&ids[2]).unwrap().unwrap().helper_of,
        Some(ids[0].clone())
    );
    let cross = daemon.summary(&ids[3]).unwrap().unwrap();
    assert_eq!(cross.helper_of, Some(ids[0].clone())); // persisted helper
    assert_eq!(cross.asked_by, Some(ids[0].clone())); // cross-folder prompt
    assert_eq!(cross.checks.unwrap().state, ChecksState::Error);
    assert!(daemon.events(&ids[3], EVENTS as u64, 10).unwrap().iter()
        .any(|e| matches!(&e.kind, EventKind::Checks { brief } if brief.state == ChecksState::Error)));
    assert_eq!(
        daemon
            .summary(&ids[2])
            .unwrap()
            .unwrap()
            .checks
            .unwrap()
            .run,
        "newer"
    );
    eprintln!(
        "500 x 200 events: index migration {migration:?}, full replay {full_replay:?}, daemon open {open:?}; individual summaries {individual:?}, batch {batch:?}"
    );
    assert!(
        migration + open < BOUND,
        "store and daemon open took {:?}",
        migration + open
    );
    assert!(batch < BOUND, "summaries took {batch:?}");

    // SessionStarted does not clear the last activity. Reopening a deferred
    // ended session must restore the real tracker before applying new events.
    daemon
        .ingest(
            &SessionUpdate::for_native(native(2)),
            EventSource::Hook,
            vec![started(2, StartKind::Resume)],
        )
        .unwrap();
    let reopened = daemon.summary(&ids[2]).unwrap().unwrap();
    assert_eq!(reopened.status, SessionStatus::Waiting);
    assert!(
        reopened
            .activity
            .unwrap()
            .starts_with("Historical answer 198")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn large_history_listeners_and_status_are_ready_promptly() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::in_dir(dir.path());
    let ids = seed(&paths);
    drop_perf_indexes(&paths);
    let (stop, rx) = tokio::sync::oneshot::channel();
    let p = paths.clone();
    let started = Instant::now();
    let mut server = tokio::spawn(async move {
        styrd::run_with_test_owner(
            p,
            styrd::api::ApiConfig::loopback_ephemeral(),
            vec![],
            async {
                let _ = rx.await;
            },
        )
        .await
    });
    let socket = tokio::time::timeout(BOUND, async {
        while !paths.socket.exists() {
            if server.is_finished() {
                panic!("daemon exited during startup: {:?}", (&mut server).await);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        started.elapsed()
    })
    .await
    .expect("unix socket not bound");

    // A socket pathname alone is not readiness: check real IPC and HTTP.
    let client = Client::new(&paths.socket);
    let c = client.clone();
    let urls = tokio::time::timeout(BOUND, async {
        loop {
            let c = c.clone();
            if let Ok(Response::Pairing { urls, .. }) =
                tokio::task::spawn_blocking(move || c.call(&Request::CreatePairing))
                    .await
                    .unwrap()
                && !urls.is_empty()
            {
                break urls;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("phone API/IPC not ready");
    let http = urls[0]
        .replace("ws://", "http://")
        .replace("/v1/ws", "/v1/health");
    assert!(
        tokio::time::timeout(BOUND, reqwest::get(http))
            .await
            .unwrap()
            .unwrap()
            .status()
            .is_success()
    );
    let ready = started.elapsed();
    let start = Instant::now();
    let Response::Sessions { sessions } = tokio::task::spawn_blocking(move || {
        client.call(&Request::ListSessions {
            include_unshared: true,
        })
    })
    .await
    .unwrap()
    .unwrap() else {
        panic!("expected status response");
    };
    let listed = start.elapsed();
    assert_eq!(sessions.len(), SESSIONS);
    eprintln!("500 x 200 events: socket {socket:?}, IPC + HTTP ready {ready:?}, status {listed:?}");
    assert!(ready < BOUND, "listeners took {ready:?}");
    assert!(listed < BOUND, "status took {listed:?}");

    // Recovery must still close and publish interrupted checks, and must not
    // deadlock by ingesting a check event while holding the store lock.
    tokio::time::timeout(BOUND, async {
        loop {
            let c = Client::new(&paths.socket);
            let id = ids[3].clone();
            let r = tokio::task::spawn_blocking(move || c.call(&Request::Events { session: id, since_seq: EVENTS as u64, limit: 10 })).await.unwrap().unwrap();
            if matches!(r, Response::Events { events } if events.iter().any(|e| matches!(&e.kind, EventKind::Checks { brief } if brief.state == ChecksState::Error))) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }).await.expect("interrupted check not recovered");
    let _ = stop.send(());
    server.await.unwrap().unwrap();
}
