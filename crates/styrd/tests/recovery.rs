//! Recovery after an unclean stop: the report, the Lead's note and Resume. The
//! stop is simulated by editing the stopped daemon's heartbeat file in a temp
//! STYR_HOME; no agent, terminal or real data is involved.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use styr_core::event::{EventKind, EventSource, Origin, StartKind, ToolInfo, ToolKind, now_ms};
use styr_core::ids::RequestId;
use styr_core::ids::{AgentKind, NativeSessionRef, SessionId};
use styr_core::ipc::{Request, Response, SessionUpdate};
use styr_core::recovery::{RecoveryReport, RecoverySuggestion, StopKind};
use styr_core::workload::{WorkloadItem, WorkloadKind, WorkloadState};
use styr_testkit::TestDaemon;
use styrd::Daemon;
use styrd::store::Store;

fn dead_pid() -> u32 {
    let mut child = std::process::Command::new("true").spawn().unwrap();
    let pid = child.id();
    child.wait().unwrap();
    pid
}

/// A shared session whose last turn never ended (working when the stop came).
fn seed_working(db: &Path, agent: AgentKind, native: &str, cwd: &Path, pid: u32) -> SessionId {
    seed(db, agent, native, cwd, pid, true)
}

/// A shared session that asked a question between turns (waiting on an answer).
fn seed_asking(db: &Path, native: &str, cwd: &Path, pid: u32) -> SessionId {
    seed(db, AgentKind::Codex, native, cwd, pid, false)
}

fn seed(db: &Path, agent: AgentKind, native: &str, cwd: &Path, pid: u32, working: bool) -> SessionId {
    let mut store = Store::open(db).unwrap();
    let at = now_ms();
    let native_ref = NativeSessionRef::new(agent, native);
    let mut update = SessionUpdate::for_native(native_ref.clone());
    update.cwd = Some(cwd.into());
    update.agent_pid = Some(pid);
    let (rec, _) = store.upsert_session(&update, at).unwrap();
    store.set_shared(&rec.id, true, at).unwrap();
    for kind in [
        EventKind::SessionStarted {
            agent,
            native: native_ref,
            cwd: Some(cwd.into()),
            workspace_roots: vec![],
            model: None,
            title: Some(format!("{native} title")),
            start: StartKind::New,
        },
    ] {
        store.append(&rec.id, EventSource::Hook, kind, at).unwrap();
    }
    let next = if working {
        EventKind::UserMessage {
            text: "Make the parser fast".into(),
            origin: Origin::Terminal,
            prompt_id: None,
        }
    } else {
        EventKind::PermissionRequested {
            request: RequestId(format!("{native}-question")),
            call: None,
            tool: ToolInfo {
                name: "Bash".into(),
                kind: ToolKind::Execute,
                title: "Run `make`".into(),
                input: serde_json::json!({}),
                locations: vec![],
            },
            reason: None,
            options: vec![],
            expires_at_ms: None,
            decided_by: None,
            command_comparison: None,
        }
    };
    store.append(&rec.id, EventSource::Hook, next, at).unwrap();
    rec.id
}

fn recovery_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("recovery")
}

/// What a daemon that died leaves behind: a heartbeat without the clean stop.
fn simulate_unclean_stop(data_dir: &Path) {
    let dir = recovery_dir(data_dir);
    std::fs::create_dir_all(&dir).unwrap();
    let now = now_ms();
    std::fs::write(
        dir.join("daemon.json"),
        serde_json::json!({"started_ms": now - 60_000, "beat_ms": now - 1_000, "clean": false})
            .to_string(),
    )
    .unwrap();
}

fn queued_turn(data_dir: &Path) {
    let item = WorkloadItem {
        id: "turn-1".into(),
        kind: WorkloadKind::Checks,
        label: "tests".into(),
        session: None,
        queued_at: 1,
        started_at: Some(2),
        state: WorkloadState::Running,
        command: Some("cargo test -q".into()),
        stuck_ms: None,
    };
    std::fs::write(
        recovery_dir(data_dir).join("queue.json"),
        serde_json::to_string(&vec![item]).unwrap(),
    )
    .unwrap();
}

fn report_over_ipc(daemon: &TestDaemon) -> Option<RecoveryReport> {
    match daemon.client().call(&Request::Recovery).unwrap() {
        Response::Recovery { report } => report,
        other => panic!("unexpected {other:?}"),
    }
}

/// The report is made in the background after start.
fn wait_for_report(daemon: &TestDaemon, not: Option<&str>) -> RecoveryReport {
    for _ in 0..300 {
        if let Some(report) = report_over_ipc(daemon)
            && Some(report.id.as_str()) != not
        {
            return report;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("no recovery report");
}

#[test]
fn an_unclean_stop_lists_what_was_working_and_a_clean_one_adds_nothing() {
    let mut daemon = TestDaemon::start();
    // A clean start and stop: nothing to recover.
    assert!(report_over_ipc(&daemon).is_none());
    let folder = tempfile::tempdir().unwrap();
    let mut seeded = None;
    let mut asking = None;
    daemon.while_stopped(|paths| {
        let id = seed_working(&paths.db, AgentKind::Codex, "crash-a", folder.path(), dead_pid());
        seeded = Some(id);
        asking = Some(seed_asking(&paths.db, "crash-b", folder.path(), dead_pid()));
        simulate_unclean_stop(&paths.data_dir);
        queued_turn(&paths.data_dir);
    });
    let id = seeded.unwrap();
    let asking = asking.unwrap();
    let report = wait_for_report(&daemon, None);
    assert_eq!(report.stop, StopKind::DaemonCrash);
    assert_eq!(report.sessions.len(), 2, "{report:?}");
    // Startup closes the question it left open; the report still says it was asked.
    let asked = report.sessions.iter().find(|s| s.session == asking).unwrap();
    assert_eq!(asked.status, styr_core::SessionStatus::NeedsApproval);
    let s = report.sessions.iter().find(|s| s.session == id).unwrap();
    assert_eq!(s.session, id);
    assert!(s.agent_gone, "its pid is dead");
    assert_eq!(s.suggestion, RecoverySuggestion::Resume);
    assert_eq!(s.goal.as_deref(), Some("Make the parser fast"));
    assert_eq!(s.repo.as_deref(), Some(folder.path()));
    assert_eq!(s.uncommitted, None, "not a git folder");
    assert_eq!(report.work.len(), 1);
    assert_eq!(report.work[0].command.as_deref(), Some("cargo test -q"));
    assert_eq!(report.work[0].was, "running");
    // No live Lead: kept for the next one.
    assert_eq!(report.lead_told, None);
    // The reaper ends the dead session afterwards; the report keeps it.
    for _ in 0..300 {
        let ended = daemon
            .sessions(false)
            .iter()
            .any(|s| s.id == id && s.status == styr_core::SessionStatus::Done);
        if ended {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(report_over_ipc(&daemon).unwrap().sessions.len(), 2);

    // A clean restart makes no new report, and nothing is re-run or re-listed.
    daemon.restart();
    std::thread::sleep(Duration::from_millis(300));
    let again = report_over_ipc(&daemon).unwrap();
    assert_eq!(again.id, report.id);
    let beat: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(recovery_dir(&daemon.paths.data_dir).join("daemon.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(beat["clean"], false, "the running daemon hasn't stopped yet");
    daemon.shutdown();
    let beat: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(recovery_dir(&daemon.paths.data_dir).join("daemon.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(beat["clean"], true, "a normal stop is marked clean");
}

const LEAD_WRAPPER: u32 = 4_240_001;
const OWNER_CLIENT: u32 = 4_240_008;
const OWNER_SHELL: u32 = 4_240_009;
const OWNER_LOGIN: u32 = 4_240_014;

static OPENED: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn fake_terminal(
    _: &str,
    _: &Path,
    command: &str,
    _: &str,
    _: Option<&str>,
) -> anyhow::Result<&'static str> {
    OPENED.lock().unwrap().push(command.to_owned());
    Ok("fake terminal")
}

fn launch_of(db: &Path, session: &SessionId) -> String {
    Store::open(db)
        .unwrap()
        .session(session)
        .unwrap()
        .unwrap()
        .launch_id
        .unwrap()
}

#[tokio::test]
async fn the_next_lead_gets_the_list_once_and_resume_opens_the_same_conversation() {
    let fixture = TestDaemon::stopped();
    let data = fixture.paths.data_dir.clone();
    std::fs::create_dir_all(&data).unwrap();
    simulate_unclean_stop(&data);
    let native = "0b6f0e7a-1c1e-4c3e-9d1a-crash";
    let id = seed_working(&fixture.paths.db, AgentKind::Claude, native, &data, dead_pid());
    let store = Store::open(&fixture.paths.db).unwrap();
    let daemon = Daemon::open(store, styrd::default_adapters()).unwrap();
    daemon.reload_push(Some(&data)).unwrap();
    daemon.use_lead_test_terminal(fake_terminal);
    daemon.set_test_processes(&[
        (LEAD_WRAPPER, 1, "styr", true),
        (OWNER_CLIENT, OWNER_SHELL, "styr", false),
        (OWNER_SHELL, OWNER_LOGIN, "zsh", false),
        (OWNER_LOGIN, 1, "login", false),
    ]);
    let pending = daemon.recovery_start(&data).expect("an unclean stop");
    // Saved before the git facts are in, so a second stop can't lose it.
    assert_eq!(daemon.recovery_report().unwrap().sessions[0].session, id);
    let report = daemon.recovery_finish(pending).unwrap();
    assert_eq!(report.sessions[0].session, id);
    assert_eq!(report.sessions[0].suggestion, RecoverySuggestion::Resume);
    assert!(daemon.recovery_card().is_some());

    // The next Lead's first prompt carries the list; told once it has arrived.
    let response = daemon
        .handle_from_test_peer(
            Request::StartLead {
                agent: AgentKind::Codex,
                cwd: data.clone(),
                name: None,
                prompt: String::new(),
                cmux_workspace: None,
                force: false,
                replace: false,
                replaces: None,
            },
            OWNER_CLIENT,
        )
        .await;
    let Response::SessionStarting { session: lead, .. } = response else {
        panic!("Lead launch failed: {response:?}");
    };
    let attach = Request::AttachTerminal {
        launch_id: launch_of(&fixture.paths.db, &lead),
        agent: None,
        cwd: None,
        level: 0,
    };
    let typed = tokio::time::timeout(
        Duration::from_secs(5),
        daemon.handle_from_test_peer(attach, LEAD_WRAPPER),
    )
    .await
    .expect("the Lead got no first prompt");
    let Response::TypePrompt { text } = typed else {
        panic!("expected the first prompt: {typed:?}");
    };
    assert!(text.contains("Styrman: Styrman restarted after a crash"), "{text}");
    assert!(text.contains(&format!("{id} claude")), "{text}");
    assert!(text.contains("→ suggest resume"), "{text}");
    daemon.recovery_check_lead();
    assert_eq!(daemon.recovery_report().unwrap().lead_told, None, "typed, not yet read");
    Store::open(&fixture.paths.db)
        .unwrap()
        .append(
            &lead,
            EventSource::Hook,
            EventKind::UserMessage {
                text,
                origin: Origin::Terminal,
                prompt_id: None,
            },
            now_ms(),
        )
        .unwrap();
    daemon.recovery_check_lead();
    assert_eq!(daemon.recovery_report().unwrap().lead_told, Some(lead.clone()));

    // Resume: the same conversation in a new terminal, once.
    let opened = daemon.resume_recovered(&id).await.unwrap();
    assert_eq!(opened, id);
    let command = OPENED.lock().unwrap().last().cloned().unwrap();
    assert!(command.contains(&format!("styr claude --resume {native}")), "{command}");
    assert!(command.contains("STYR_PRESET_LAUNCH_ID="), "{command}");
    let again = daemon.resume_recovered(&id).await.unwrap_err();
    assert!(format!("{again:#}").contains("already starting"), "{again:#}");
    // Only what the report lists.
    let not_listed = daemon.resume_recovered(&lead).await.unwrap_err();
    assert!(format!("{not_listed:#}").contains("isn't on the recovery list"));

    // The owner puts the card away; the CLI still shows the report.
    daemon.dismiss_recovery(&report.id).unwrap();
    assert!(daemon.recovery_card().is_none());
    assert!(daemon.recovery_report().unwrap().dismissed);

    // A forgotten session leaves the report, on disk too.
    daemon.forget_session(&id).unwrap();
    assert!(daemon.recovery_report().unwrap().sessions.is_empty());
    let saved = std::fs::read_to_string(recovery_dir(&data).join("report.json")).unwrap();
    assert!(!saved.contains("Make the parser fast"), "{saved}");
    let _: Arc<Daemon> = daemon;
}
