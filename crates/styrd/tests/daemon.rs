//! End-to-end over the real Unix socket: start styrd in-process, talk to it with
//! the same sync client `styr` uses, restart it, and check what survives.

use serde_json::json;
use std::time::Duration;
use styr_core::SessionStatus;
use styr_core::event::*;
use styr_core::ids::*;
use styr_core::ipc::{Client, IpcError, Request, Response, SessionUpdate};
use styr_core::paths::Paths;
use tokio::sync::oneshot;

struct Running {
    stop: oneshot::Sender<()>,
    task: tokio::task::JoinHandle<anyhow::Result<()>>,
}

async fn start(paths: &Paths) -> Running {
    let (stop, rx) = oneshot::channel::<()>();
    let p = paths.clone();
    let task = tokio::spawn(async move {
        styrd::run_with(p, styrd::api::ApiConfig::loopback_ephemeral(), async {
            let _ = rx.await;
        })
        .await
    });
    for _ in 0..200 {
        if paths.socket.exists() {
            return Running { stop, task };
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("styrd did not start");
}

impl Running {
    async fn stop(self) {
        let _ = self.stop.send(());
        self.task.await.unwrap().unwrap();
    }
}

async fn call(paths: &Paths, req: Request) -> Result<Response, IpcError> {
    let c = Client::new(&paths.socket);
    tokio::task::spawn_blocking(move || c.call(&req))
        .await
        .unwrap()
}

fn native(id: &str) -> NativeSessionRef {
    NativeSessionRef::new(AgentKind::Claude, id)
}

fn update(id: &str) -> SessionUpdate {
    SessionUpdate {
        native: Some(native(id)),
        cwd: Some("/work/repo".into()),
        ..Default::default()
    }
}

fn started(id: &str) -> EventKind {
    EventKind::SessionStarted {
        agent: AgentKind::Claude,
        native: native(id),
        cwd: Some("/work/repo".into()),
        workspace_roots: vec![],
        model: None,
        title: None,
        start: StartKind::New,
    }
}

fn permission(req: &str) -> EventKind {
    EventKind::PermissionRequested {
        request: req.into(),
        call: Some("toolu_1".into()),
        tool: ToolInfo {
            name: "Bash".into(),
            kind: ToolKind::Execute,
            title: "Run `rm -rf build`".into(),
            input: json!({"command": "rm -rf build"}),
            locations: vec![],
        },
        reason: None,
        options: vec![],
        expires_at_ms: None,
        decided_by: None,
        new_command_tokens: None,
    }
}

async fn ingest(paths: &Paths, id: &str, events: Vec<EventKind>) -> (SessionId, Vec<u64>) {
    match call(
        paths,
        Request::Ingest {
            session: update(id),
            source: EventSource::Hook,
            events,
        },
    )
    .await
    .unwrap()
    {
        Response::Ingested { session, seqs } => (session, seqs),
        other => panic!("unexpected {other:?}"),
    }
}

async fn sessions(paths: &Paths, include_unshared: bool) -> Vec<styr_core::ipc::SessionSummary> {
    match call(paths, Request::ListSessions { include_unshared })
        .await
        .unwrap()
    {
        Response::Sessions { sessions } => sessions,
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test]
async fn hello_and_fail_open_when_down() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::in_dir(dir.path());
    // Nothing running: the client must report NotRunning (hooks turn this into a no-op).
    let err = call(&paths, Request::Hello).await.unwrap_err();
    assert!(err.is_not_running(), "{err:?}");

    let d = start(&paths).await;
    match call(&paths, Request::Hello).await.unwrap() {
        Response::Hello { protocol, pid, .. } => {
            assert_eq!(protocol, styr_core::ipc::PROTOCOL_VERSION);
            assert_eq!(pid, std::process::id());
        }
        other => panic!("unexpected {other:?}"),
    }
    // Garbage in → an error response, not a crash.
    // (blocking I/O off the runtime thread, or the in-process daemon can't answer)
    let sock = paths.socket.clone();
    let line = tokio::task::spawn_blocking(move || {
        use std::io::{BufRead, Write};
        let raw = std::os::unix::net::UnixStream::connect(sock).unwrap();
        (&raw).write_all(b"not json\n").unwrap();
        let mut line = String::new();
        std::io::BufReader::new(&raw).read_line(&mut line).unwrap();
        line
    })
    .await
    .unwrap();
    assert!(line.contains("\"result\":\"error\""), "{line}");
    d.stop().await;
    assert!(!paths.socket.exists(), "socket removed on shutdown");
}

#[tokio::test]
async fn second_instance_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::in_dir(dir.path());
    let d = start(&paths).await;
    let err = styrd::run_with(
        paths.clone(),
        styrd::api::ApiConfig::loopback_ephemeral(),
        async {},
    )
    .await
    .unwrap_err();
    assert!(format!("{err}").contains("already running"), "{err}");
    // …and the first one still answers.
    assert!(matches!(
        call(&paths, Request::Hello).await.unwrap(),
        Response::Hello { .. }
    ));
    d.stop().await;
}

#[tokio::test]
async fn unshared_sessions_keep_only_lifecycle_and_are_hidden() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::in_dir(dir.path());
    let d = start(&paths).await;

    let user = EventKind::UserMessage {
        text: "secret prompt".into(),
        origin: Origin::Terminal,
        prompt_id: None,
    };
    let (sid, seqs) = ingest(&paths, "s1", vec![started("s1"), user.clone()]).await;
    assert_eq!(
        seqs,
        vec![1],
        "only SessionStarted is persisted before sharing"
    );
    assert!(
        sessions(&paths, false).await.is_empty(),
        "hidden from the phone list"
    );
    let all = sessions(&paths, true).await;
    assert_eq!(all.len(), 1);
    assert_eq!(
        all[0].status,
        SessionStatus::Working,
        "status still tracked in memory"
    );

    call(
        &paths,
        Request::SetSharing {
            native: native("s1"),
            shared: true,
        },
    )
    .await
    .unwrap();
    call(
        &paths,
        Request::SetSharing {
            native: native("s1"),
            shared: true,
        },
    )
    .await
    .unwrap(); // idempotent
    let (_, seqs) = ingest(&paths, "s1", vec![user]).await;
    assert_eq!(seqs, vec![3]);
    let listed = sessions(&paths, false).await;
    assert_eq!(listed.len(), 1);
    assert!(listed[0].shared);

    let evs = match call(
        &paths,
        Request::Events {
            session: sid,
            since_seq: 0,
            limit: 100,
        },
    )
    .await
    .unwrap()
    {
        Response::Events { events } => events,
        other => panic!("unexpected {other:?}"),
    };
    let names: Vec<_> = evs.iter().map(|e| e.kind.name()).collect();
    assert_eq!(
        names,
        vec!["session_started", "sharing_changed", "user_message"]
    );
    d.stop().await;
}

#[tokio::test]
async fn restart_keeps_history_and_cancels_open_permissions() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::in_dir(dir.path());
    let d = start(&paths).await;
    call(
        &paths,
        Request::SetSharing {
            native: native("s1"),
            shared: true,
        },
    )
    .await
    .unwrap();
    let (sid, _) = ingest(
        &paths,
        "s1",
        vec![
            started("s1"),
            EventKind::UserMessage {
                text: "clean up".into(),
                origin: Origin::Terminal,
                prompt_id: None,
            },
            permission("r1"),
        ],
    )
    .await;
    assert_eq!(
        sessions(&paths, false).await[0].status,
        SessionStatus::NeedsApproval
    );
    d.stop().await;

    let d = start(&paths).await;
    let s = &sessions(&paths, false).await[0];
    assert_eq!(s.id, sid, "same session id after restart");
    assert_eq!(
        s.status,
        SessionStatus::Working,
        "dangling request no longer blocks"
    );
    let evs = match call(
        &paths,
        Request::Events {
            session: sid.clone(),
            since_seq: 0,
            limit: 100,
        },
    )
    .await
    .unwrap()
    {
        Response::Events { events } => events,
        other => panic!("unexpected {other:?}"),
    };
    let last = evs.last().unwrap();
    assert_eq!(last.source, EventSource::Daemon);
    assert_eq!(
        last.kind,
        EventKind::PermissionResolved {
            request: "r1".into(),
            outcome: PermissionOutcome::Cancelled,
            by: Resolver::Daemon,
            decided_by: None,
        }
    );
    // Seqs stay contiguous across the restart.
    assert_eq!(
        evs.iter().map(|e| e.seq).collect::<Vec<_>>(),
        (1..=evs.len() as u64).collect::<Vec<_>>()
    );
    d.stop().await;
}

#[test]
fn sessions_whose_process_died_are_ended_and_can_be_forgotten() {
    let store = styrd::store::Store::open_in_memory().unwrap();
    let d = styrd::Daemon::open(store, styrd::default_adapters()).unwrap();
    // A process that has really exited, and one that is alive (this test).
    let mut child = std::process::Command::new("true").spawn().unwrap();
    let dead_pid = child.id();
    child.wait().unwrap();
    let mut dead = update("dead");
    dead.agent_pid = Some(dead_pid);
    let mut alive = update("alive");
    alive.agent_pid = Some(std::process::id());
    d.ingest(&dead, EventSource::Hook, vec![started("dead")])
        .unwrap();
    d.ingest(&alive, EventSource::Hook, vec![started("alive")])
        .unwrap();
    d.set_sharing(&native("dead"), true).unwrap();

    assert_eq!(d.reap_dead_sessions().unwrap(), 1);
    assert_eq!(d.reap_dead_sessions().unwrap(), 0, "only once");
    let all = d.summaries(true).unwrap();
    let status = |n: &str| all.iter().find(|s| s.native_id == n).unwrap().status;
    assert_eq!(status("dead"), SessionStatus::Done);
    assert_eq!(status("alive"), SessionStatus::Waiting);

    let id = all
        .iter()
        .find(|s| s.native_id == "dead")
        .unwrap()
        .id
        .clone();
    assert!(d.forget_session(&id).unwrap());
    assert!(
        d.summaries(true)
            .unwrap()
            .iter()
            .all(|s| s.native_id != "dead")
    );
    assert!(
        d.events(&id, 0, 10).unwrap().is_empty(),
        "history deleted too"
    );
}

#[test]
fn a_reply_from_the_transcript_and_the_hook_is_kept_once_per_turn() {
    let store = styrd::store::Store::open_in_memory().unwrap();
    let d = styrd::Daemon::open(store, styrd::default_adapters()).unwrap();
    let s = update("said");
    d.ingest(&s, EventSource::Hook, vec![started("said")])
        .unwrap();
    d.set_sharing(&native("said"), true).unwrap();
    let said = |text: &str, id: &str| EventKind::AssistantMessage {
        message: MessageId(id.into()),
        text: text.into(),
        mode: TextMode::Final,
    };
    let ask = |text: &str| EventKind::UserMessage {
        text: text.into(),
        origin: Origin::Terminal,
        prompt_id: None,
    };
    d.ingest(&s, EventSource::Hook, vec![ask("go")]).unwrap();
    // Read from the transcript as it was written, then the same text at the turn's end.
    let (_, a) = d
        .ingest(
            &s,
            EventSource::Transcript,
            vec![said("Checking.", "t1"), said("Done: all green.", "t2")],
        )
        .unwrap();
    let (_, b) = d
        .ingest(
            &s,
            EventSource::Hook,
            vec![said("Done: all green.", "hook")],
        )
        .unwrap();
    assert_eq!((a.len(), b.len()), (2, 0), "the hook's copy is dropped");
    // The next turn may say the same thing again.
    d.ingest(&s, EventSource::Hook, vec![ask("again")]).unwrap();
    let (_, c) = d
        .ingest(
            &s,
            EventSource::Hook,
            vec![said("Done: all green.", "hook2")],
        )
        .unwrap();
    assert_eq!(c.len(), 1);
}
