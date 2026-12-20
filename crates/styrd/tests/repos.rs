use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use styr_core::checks::{ChecksBrief, ChecksRun, ChecksState};
use styr_core::event::{
    EventKind, EventSource, Level, PermissionOutcome, Resolver, StartKind, ToolInfo, ToolKind,
    TurnEndReason, now_ms,
};
use styr_core::ids::{AgentKind, NativeSessionRef, RequestId, SessionId};
use styr_core::ipc::{Request, Response, SessionRole, SessionUpdate};
use styr_testkit::TestDaemon;
use styrd::Daemon;
use styrd::store::Store;

async fn ipc(daemon: &Arc<Daemon>, request: Request) -> Response {
    let request = serde_json::from_value(serde_json::to_value(request).unwrap()).unwrap();
    let response = daemon.handle(request).await;
    serde_json::from_value(serde_json::to_value(response).unwrap()).unwrap()
}

fn git_layout(base: &Path) -> (PathBuf, PathBuf, PathBuf) {
    // The metadata from an empty repo with two linked worktrees. A symbolic
    // HEAD is sufficient for the digest, so this fixture needs no Git writes.
    let main = base.join("main repo");
    let common = main.join(".git");
    fs::create_dir_all(common.join("objects")).unwrap();
    fs::create_dir_all(common.join("refs/heads")).unwrap();
    fs::write(common.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    let inside = common.join("tasks/inside");
    let external = base.join("external checkout");
    for (name, tree) in [("inside", &inside), ("external", &external)] {
        let gitdir = common.join("worktrees").join(name);
        fs::create_dir_all(&gitdir).unwrap();
        fs::create_dir_all(tree.join("src")).unwrap();
        fs::write(tree.join(".git"), format!("gitdir: {}\n", gitdir.display())).unwrap();
        fs::write(
            gitdir.join("gitdir"),
            format!("{}\n", tree.join(".git").display()),
        )
        .unwrap();
        fs::write(gitdir.join("commondir"), "../..\n").unwrap();
        fs::write(
            gitdir.join("HEAD"),
            format!("ref: refs/heads/topic/{name}\n"),
        )
        .unwrap();
    }
    (main, inside, external)
}

fn seed(
    store: &mut Store,
    agent: AgentKind,
    name: &str,
    cwd: &Path,
    shared: bool,
    at: i64,
    events: Vec<EventKind>,
) -> SessionId {
    let native = NativeSessionRef::new(agent, name);
    let mut update = SessionUpdate::for_native(native.clone());
    update.cwd = Some(cwd.into());
    let (rec, _) = store.upsert_session(&update, at).unwrap();
    store.set_shared(&rec.id, shared, at).unwrap();
    store
        .append(
            &rec.id,
            EventSource::Hook,
            EventKind::SessionStarted {
                agent,
                native,
                cwd: Some(cwd.into()),
                workspace_roots: vec![],
                model: None,
                title: Some(name.into()),
                start: StartKind::New,
            },
            at,
        )
        .unwrap();
    store.set_meta(&format!("name.{}", rec.id), name).unwrap();
    for event in events {
        store.append(&rec.id, EventSource::Hook, event, at).unwrap();
    }
    rec.id
}

fn approval(id: &str, title: &str) -> EventKind {
    EventKind::PermissionRequested {
        request: RequestId::from(id),
        call: None,
        tool: ToolInfo {
            name: "Edit".into(),
            kind: ToolKind::Edit,
            title: title.into(),
            input: json!({}),
            locations: vec![],
        },
        reason: None,
        options: vec![],
        expires_at_ms: None,
    }
}

#[tokio::test]
async fn repos_groups_worktrees_and_reports_recent_shared_activity() {
    let fixture = TestDaemon::stopped();
    let dirs = tempfile::tempdir().unwrap();
    let root = dirs.path().canonicalize().unwrap();
    let (main, inside, external) = git_layout(&root);
    let plain = root.join("plain");
    let other = root.join("other");
    fs::create_dir(&plain).unwrap();
    fs::create_dir(&other).unwrap();
    let now = now_ms();
    let since_ms = now - 86_400_000;
    let ended = || EventKind::SessionEnded { reason: None };
    let mut store = Store::open(&fixture.paths.db).unwrap();
    let parent = seed(
        &mut store,
        AgentKind::Claude,
        "Parent",
        &main,
        true,
        since_ms - 1,
        vec![],
    );
    let helper = seed(
        &mut store,
        AgentKind::Codex,
        "Helper",
        &external.join("src"),
        true,
        now - 600,
        vec![EventKind::TurnEnded {
            turn: None,
            reason: TurnEndReason::EndTurn,
            last_message: Some("\nFirst reply line\nSecond reply line".into()),
        }],
    );
    store
        .set_meta(&format!("helper_of.{helper}"), parent.as_str())
        .unwrap();
    let internal = seed(
        &mut store,
        AgentKind::Antigravity,
        "Internal",
        &inside,
        true,
        now - 500,
        vec![ended()],
    );
    let old = seed(
        &mut store,
        AgentKind::Claude,
        "Old",
        &main,
        true,
        since_ms - 1,
        vec![ended()],
    );
    store
        .append(
            &old,
            EventSource::Daemon,
            EventKind::Notice {
                level: Level::Info,
                text: "Late notice".into(),
            },
            now - 100,
        )
        .unwrap();
    let private = seed(
        &mut store,
        AgentKind::Claude,
        "Private",
        &main,
        false,
        now - 1,
        vec![],
    );
    let error = seed(
        &mut store,
        AgentKind::Codex,
        "Error",
        &plain,
        true,
        now - 250,
        vec![EventKind::Error {
            message: "Failed".into(),
            fatal: true,
        }],
    );
    let waiting = seed(
        &mut store,
        AgentKind::Claude,
        "Waiting",
        &other,
        true,
        now + 1000,
        vec![],
    );
    let check = |name: &str, state, started_ms| ChecksRun {
        brief: ChecksBrief {
            run: name.into(),
            state,
            summary: name.into(),
            passed: None,
            failed: None,
            started_ms,
            duration_ms: (state != ChecksState::Running).then_some(20),
            inferred: false,
        },
        session: Some(helper.clone()),
        root: external.clone(),
        commands: vec![],
        output: String::new(),
        truncated: false,
        freshness: None,
    };
    store
        .save_checks_run(&check("result", ChecksState::Failed, now - 570), None, None)
        .unwrap();
    let daemon = Daemon::open(store, vec![]).unwrap();
    let reply = ipc(
        &daemon,
        Request::Ingest {
            session: SessionUpdate::for_native(NativeSessionRef::new(AgentKind::Codex, "Helper")),
            source: EventSource::Hook,
            events: vec![
                approval("first", "First approval"),
                approval("second", "Newest open approval"),
                approval("third", "Already answered"),
                EventKind::PermissionResolved {
                    request: RequestId::from("third"),
                    outcome: PermissionOutcome::Cancelled,
                    by: Resolver::Daemon,
                },
            ],
        },
    )
    .await;
    assert!(matches!(reply, Response::Ingested { .. }), "{reply:?}");
    // Saving a running check after IPC comes up lets startup recover only
    // older check runs, as it would when the daemon starts a new check.
    Store::open(&fixture.paths.db)
        .unwrap()
        .save_checks_run(
            &check("running", ChecksState::Running, now - 520),
            None,
            None,
        )
        .unwrap();

    let response = ipc(&daemon, Request::ListRepos { since_ms }).await;
    let Response::Repos { repos } = response else {
        panic!("expected repo digest, got {response:?}")
    };
    assert_eq!(
        repos
            .iter()
            .map(|repo| repo.root.as_deref().unwrap())
            .collect::<Vec<_>>(),
        [&main, &other, &plain]
    );
    let git = &repos[0];
    assert!(git.git && git.needs_you);
    assert!(!repos[1].git && !repos[1].needs_you);
    assert_eq!(repos[1].sessions[0].id, waiting);
    assert_eq!(repos[2].sessions[0].id, error);
    let rows = serde_json::to_value(&git.sessions).unwrap();
    let helper_row = &rows[0];
    assert_eq!(helper_row["id"], helper.as_str());
    assert_eq!(helper_row["agent"], "codex");
    assert_eq!(helper_row["name"], "Helper");
    assert_eq!(helper_row["status"], "needs_approval");
    assert_eq!(helper_row["helper_of"], parent.as_str());
    assert_eq!(helper_row["worktree"], json!(&external));
    assert_eq!(helper_row["branch"], "topic/external");
    assert_eq!(
        helper_row["approvals"],
        json!({"count": 2, "newest_title": "Newest open approval"})
    );
    assert_eq!(helper_row["last_reply"], "First reply line");
    assert_eq!(helper_row["checks"]["state"], "failed");
    assert_eq!(helper_row["checks"]["started_ms"], now - 570);
    assert_eq!(rows[1]["id"], internal.as_str());
    assert_eq!(rows[1]["worktree"], json!(&inside));
    assert_eq!(rows[1]["branch"], "topic/inside");
    assert_eq!(rows[1]["status"], "done");
    assert_eq!(rows[2]["id"], parent.as_str());
    assert_eq!(rows[2]["branch"], "main");
    assert!(git.sessions.iter().all(|s| s.id != old && s.id != private));

    let response = ipc(
        &daemon,
        Request::ListRepos {
            since_ms: since_ms - 1,
        },
    )
    .await;
    let Response::Repos { repos } = response else {
        panic!("expected wider repo digest, got {response:?}")
    };
    assert!(repos[0].sessions.iter().any(|session| session.id == old));
}

#[tokio::test]
async fn lead_request_reuses_the_live_role_after_restart() {
    let fixture = TestDaemon::stopped();
    let dir = fixture.paths.data_dir.clone();
    let now = now_ms();
    let mut store = Store::open(&fixture.paths.db).unwrap();
    let live = seed(
        &mut store,
        AgentKind::Claude,
        "Renamed",
        &dir,
        true,
        now - 3,
        vec![],
    );
    let ended = seed(
        &mut store,
        AgentKind::Claude,
        "Earlier Lead",
        &dir,
        true,
        now - 2,
        vec![EventKind::SessionEnded { reason: None }],
    );
    let ordinary = seed(
        &mut store,
        AgentKind::Codex,
        "Lead",
        &dir,
        true,
        now - 1,
        vec![],
    );
    drop(store);
    let db = rusqlite::Connection::open(&fixture.paths.db).unwrap();
    db.execute(
        "UPDATE sessions SET role = 'lead' WHERE id IN (?1, ?2)",
        [live.as_str(), ended.as_str()],
    )
    .unwrap();
    drop(db);
    let daemon = Daemon::open(Store::open(&fixture.paths.db).unwrap(), vec![]).unwrap();
    let request = Request::StartLead {
        agent: AgentKind::Antigravity,
        cwd: dir.join("absent folder"),
        prompt: "fake first prompt".into(),
        cmux_workspace: None,
        force: false,
    };
    let before = daemon.summaries(false).unwrap();
    assert_eq!(
        before.iter().find(|s| s.id == live).unwrap().role,
        Some(SessionRole::Lead)
    );
    let unmarked = before.iter().find(|s| s.id == ordinary).unwrap();
    assert!(
        serde_json::to_value(unmarked)
            .unwrap()
            .get("role")
            .is_none()
    );
    assert_eq!(
        ipc(&daemon, request).await,
        Response::LeadAlreadyLive { session: live },
    );
    assert_eq!(daemon.summaries(false).unwrap().len(), before.len());
}
