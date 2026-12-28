mod common;

use common::{Ws, connect, http_base, recv, send};
use futures_util::StreamExt;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::process::Command;
use styr_core::SessionStatus;
use styr_core::event::{EventKind, EventSource, StartKind, ToolInfo, ToolKind, TurnEndReason};
use styr_core::ids::{AgentKind, NativeSessionRef, RequestId, SessionId};
use styr_core::ipc::{CheckoutPeer, Request, Response, SessionSummary, SessionUpdate};
use styr_core::phone::{PairResponse, ServerMsg};
use styr_testkit::TestDaemon;

fn git(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn call(daemon: &TestDaemon, request: Request) -> Response {
    daemon.client().call(&request).unwrap()
}

fn approval_requested() -> EventKind {
    EventKind::PermissionRequested {
        request: RequestId("checkout-approval".into()),
        call: None,
        tool: ToolInfo {
            name: "Edit".into(),
            kind: ToolKind::Edit,
            title: "Edit the checkout".into(),
            input: json!({}),
            locations: vec![],
        },
        reason: None,
        options: vec![],
        expires_at_ms: None,
        decided_by: None,
        new_command_tokens: None,
    }
}

fn ingest(daemon: &TestDaemon, native: &str, cwd: &Path, events: Vec<EventKind>) -> SessionId {
    let mut session = SessionUpdate::for_native(NativeSessionRef::new(AgentKind::Claude, native));
    session.cwd = Some(cwd.into());
    let Response::Ingested { session, .. } = call(
        daemon,
        Request::Ingest {
            session,
            source: EventSource::Hook,
            events,
        },
    ) else {
        panic!("session ingestion failed");
    };
    session
}

async fn pair_phone(daemon: &TestDaemon, person: Option<&str>) -> (String, PairResponse) {
    let Response::Pairing { code, urls, .. } = call(
        daemon,
        person.map_or(Request::CreatePairing, |person| Request::CreatePairingFor {
            person: person.into(),
        }),
    ) else {
        panic!("pairing failed");
    };
    let phone = reqwest::Client::new()
        .post(format!("{}/v1/pair", http_base(&urls[0])))
        .json(&json!({"code": code, "device_name": "Checkout test phone"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    (urls[0].clone(), phone)
}

async fn snapshot(url: &str, phone: &PairResponse) -> (Ws, Vec<SessionSummary>) {
    let mut ws = connect(url, &phone.token).await.unwrap();
    assert!(matches!(
        recv(&mut ws).await,
        ServerMsg::Hello {
            checkout_peers_supported: true,
            ..
        }
    ));
    let ServerMsg::Sessions { sessions } = recv(&mut ws).await else {
        panic!("expected sessions")
    };
    (ws, sessions)
}

async fn updated(ws: &mut Ws, id: &SessionId) -> SessionSummary {
    loop {
        if let ServerMsg::SessionUpdated { session } = recv(ws).await
            && session.id == *id
        {
            return session;
        }
    }
}

async fn launch_peers(ws: &mut Ws, cwd: &Path) -> Vec<CheckoutPeer> {
    send(
        ws,
        json!({"type": "get_checkout_peers", "id": "test-preview", "cwd": cwd}),
    )
    .await;
    loop {
        if let ServerMsg::CheckoutPeers { id, peers } = recv(ws).await {
            assert_eq!(id, "test-preview");
            return peers;
        }
    }
}

fn checkout_layout(base: &Path) -> [PathBuf; 5] {
    let repo = base.join("repo");
    let src = repo.join("src");
    let nested = repo.join("nested");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::create_dir(&nested).unwrap();
    git(&repo, &["init", "-q"]);
    git(
        &repo,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-qm",
            "Initial",
            "--allow-empty",
        ],
    );
    git(&nested, &["init", "-q"]);
    let linked = base.join("linked");
    git(
        &repo,
        &["worktree", "add", "--detach", linked.to_str().unwrap()],
    );
    let alias = base.join("source-alias");
    std::os::unix::fs::symlink(&src, &alias).unwrap();
    [repo, src, linked, nested, alias]
}

#[tokio::test]
async fn checkout_groups_resolve_canonical_worktrees() {
    let fixture = TestDaemon::stopped();
    let [repo, src, linked, nested, alias] = checkout_layout(&fixture.paths.data_dir);
    let daemon = styrd::daemon::Daemon::open(
        styrd::store::Store::open(&fixture.paths.db).unwrap(),
        vec![],
    )
    .unwrap();
    let register = |name, cwd: &Path, shared, working| {
        let mut update = SessionUpdate::for_native(NativeSessionRef::new(AgentKind::Claude, name));
        update.cwd = Some(cwd.into());
        let mut events = vec![EventKind::SharingChanged { shared }];
        if working {
            events.push(EventKind::TurnStarted { turn: None });
        }
        daemon.ingest(&update, EventSource::Hook, events).unwrap().0
    };
    let idle = register("idle", &alias, true, false);
    let peer = register("peer", &repo, true, true);
    let update = SessionUpdate::for_native(NativeSessionRef::new(AgentKind::Claude, "peer"));
    daemon
        .ingest(&update, EventSource::Hook, vec![approval_requested()])
        .unwrap();
    let hidden = register("hidden", &src, false, true);
    let linked_id = register("linked", &linked, true, true);
    let nested_id = register("nested", &nested, true, true);

    // The local --all report includes the unshared session, under the canonical root.
    let Response::CheckoutSessions { checkouts } = daemon
        .handle(Request::ListCheckoutSessions {
            include_unshared: true,
        })
        .await
    else {
        panic!("expected checkout groups");
    };
    for (folder, ids, working) in [
        (&repo, vec![&idle, &peer, &hidden], 2),
        (&linked, vec![&linked_id], 1),
        (&nested, vec![&nested_id], 1),
    ] {
        let canonical = folder.canonicalize().unwrap();
        let group = checkouts
            .iter()
            .find(|g| g.root.as_ref() == Some(&canonical))
            .unwrap();
        assert_eq!(group.working, working);
        assert_eq!(group.sessions.len(), ids.len());
        assert!(
            ids.iter()
                .all(|id| group.sessions.iter().any(|s| &s.id == *id))
        );
    }
}

#[tokio::test]
async fn checkout_activity_tracks_live_peers_and_canonical_worktrees() {
    let daemon = TestDaemon::start_as_owner();
    let [repo, src, linked, nested, alias] = checkout_layout(&daemon.paths.data_dir);

    let share = || EventKind::SharingChanged { shared: true };
    let start = || EventKind::TurnStarted { turn: None };
    let idle = ingest(&daemon, "idle", &alias, vec![share()]);
    let peer = ingest(&daemon, "peer", &repo, vec![share()]);
    let hidden = ingest(&daemon, "hidden", &src, vec![start()]);
    assert_eq!(
        call(
            &daemon,
            Request::RenameSession {
                session: hidden.clone(),
                name: "Private worker".into(),
            }
        ),
        Response::Ok
    );
    ingest(&daemon, "linked", &linked, vec![share(), start()]);
    ingest(&daemon, "nested", &nested, vec![share(), start()]);
    let (url, phone) = pair_phone(&daemon, None).await;
    let (mut ws, sessions) = snapshot(&url, &phone).await;
    assert!(
        sessions
            .iter()
            .all(|s| s.id != hidden && s.checkout_activity.is_none())
    );
    assert!(launch_peers(&mut ws, &src).await.is_empty());

    ingest(&daemon, "peer", &repo, vec![start()]);
    let hint = updated(&mut ws, &idle).await.checkout_activity.unwrap();
    assert_eq!(hint.cwd, alias);
    assert_eq!(hint.peers.len(), 1);
    assert_eq!(hint.peers[0].id, peer);
    assert_eq!(launch_peers(&mut ws, &src).await, hint.peers);
    ingest(&daemon, "peer", &repo, vec![approval_requested()]);
    assert_eq!(
        updated(&mut ws, &peer).await.status,
        SessionStatus::NeedsApproval
    );
    assert_eq!(launch_peers(&mut ws, &src).await, hint.peers);
    let (_, paused) = snapshot(&url, &phone).await;
    assert_eq!(
        paused
            .iter()
            .find(|s| s.id == idle)
            .unwrap()
            .checkout_activity
            .as_ref(),
        Some(&hint),
    );
    send(
        &mut ws,
        json!({"type": "command", "session": idle,
        "command": {"type": "send_prompt", "text": "Keep going", "id": "checkout-test-prompt"}}),
    )
    .await;
    loop {
        match recv(&mut ws).await {
            ServerMsg::PromptQueued { session, id, .. } => {
                assert_eq!(session, idle);
                assert_eq!(id.as_deref(), Some("checkout-test-prompt"));
                break;
            }
            ServerMsg::Error { message, .. } => panic!("{message}"),
            _ => {}
        }
    }

    ingest(
        &daemon,
        "peer",
        &repo,
        vec![EventKind::TurnEnded {
            turn: None,
            reason: TurnEndReason::EndTurn,
            last_message: None,
        }],
    );
    assert!(updated(&mut ws, &idle).await.checkout_activity.is_none());
    ingest(&daemon, "peer", &repo, vec![start()]);
    assert_eq!(
        updated(&mut ws, &idle)
            .await
            .checkout_activity
            .unwrap()
            .peers,
        hint.peers
    );
    ingest(&daemon, "peer", &nested, vec![]);
    assert!(updated(&mut ws, &idle).await.checkout_activity.is_none());
    assert_eq!(
        daemon.session_by_native("peer").unwrap().cwd.as_deref(),
        Some(repo.as_path())
    );

    ingest(&daemon, "peer", &repo, vec![]);
    assert!(updated(&mut ws, &idle).await.checkout_activity.is_some());
    ingest(
        &daemon,
        "peer",
        &repo,
        vec![EventKind::SessionEnded { reason: None }],
    );
    assert!(updated(&mut ws, &idle).await.checkout_activity.is_none());
    ingest(
        &daemon,
        "peer",
        &repo,
        vec![
            EventKind::SessionStarted {
                agent: AgentKind::Claude,
                native: NativeSessionRef::new(AgentKind::Claude, "peer"),
                cwd: Some(repo.clone()),
                workspace_roots: vec![],
                model: None,
                title: None,
                start: StartKind::Resume,
            },
            start(),
        ],
    );
    assert!(updated(&mut ws, &idle).await.checkout_activity.is_some());
    ingest(
        &daemon,
        "peer",
        &repo,
        vec![EventKind::SharingChanged { shared: false }],
    );
    assert!(updated(&mut ws, &idle).await.checkout_activity.is_none());
    assert!(launch_peers(&mut ws, &repo).await.is_empty());
    let (_, sessions) = snapshot(&url, &phone).await;
    assert!(
        sessions
            .iter()
            .all(|s| s.id != peer && s.checkout_activity.is_none())
    );
}

#[tokio::test]
async fn checkout_activity_respects_nested_workspace_membership_and_revocation() {
    let daemon = TestDaemon::start_as_owner();
    let repo = daemon.paths.data_dir.join("repo");
    let restricted = repo.join("restricted");
    std::fs::create_dir_all(&restricted).unwrap();
    git(&repo, &["init", "-q"]);
    let add_person = |name: &str, role: &str| {
        let Response::PersonAdded { person } = call(
            &daemon,
            Request::AddPerson {
                name: name.into(),
                role: role.into(),
            },
        ) else {
            panic!("expected person")
        };
        person.id
    };
    let owner = add_person("Owner", "owner");
    let member = add_person("Member", "member");
    for (name, path) in [("Main", &repo), ("Restricted", &restricted)] {
        assert_eq!(
            call(
                &daemon,
                Request::AddWorkspace {
                    path: path.clone(),
                    name: Some(name.into())
                }
            ),
            Response::Ok
        );
    }
    let membership = |workspace: &str, remove| {
        assert_eq!(
            call(
                &daemon,
                Request::SetWorkspacePerson {
                    workspace: workspace.into(),
                    person: member.clone(),
                    approver: false,
                    remove,
                }
            ),
            Response::Ok
        );
    };
    membership("Main", false);
    assert!(matches!(
        call(
            &daemon,
            Request::SetTeamMode {
                mode: "team".into()
            }
        ),
        Response::TeamMode { .. }
    ));
    let idle = ingest(
        &daemon,
        "idle",
        &repo,
        vec![EventKind::SharingChanged { shared: true }],
    );
    let peer = ingest(
        &daemon,
        "peer",
        &restricted,
        vec![
            EventKind::SharingChanged { shared: true },
            EventKind::TurnStarted { turn: None },
        ],
    );
    assert_eq!(
        call(
            &daemon,
            Request::RenameSession {
                session: peer.clone(),
                name: "Restricted worker".into(),
            }
        ),
        Response::Ok
    );
    let (url, phone) = pair_phone(&daemon, Some(&member)).await;
    let hint = |sessions: Vec<SessionSummary>| {
        sessions
            .into_iter()
            .find(|s| s.id == idle)
            .unwrap()
            .checkout_activity
    };
    let (mut ws, sessions) = snapshot(&url, &phone).await;
    assert!(sessions.iter().any(|session| session.id == peer));
    assert!(
        hint(sessions).is_none(),
        "an out-of-workspace peer must not contribute a name or count"
    );
    assert!(launch_peers(&mut ws, &repo).await.is_empty());
    drop(ws);

    membership("Restricted", false);
    let (mut ws, sessions) = snapshot(&url, &phone).await;
    let peers = hint(sessions).unwrap().peers;
    assert_eq!(peers.len(), 1);
    assert_eq!(peers[0].id, peer);
    assert_eq!(peers[0].name.as_deref(), Some("Restricted worker"));
    assert_eq!(launch_peers(&mut ws, &repo).await, peers);

    // The full session list includes shared sessions outside this member's
    // workspace. Only checkout peers in their workspace may affect the hint.
    membership("Restricted", true);
    let closed = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            match ws.next().await {
                Some(Ok(frame)) if frame.is_close() => break true,
                Some(Ok(_)) => {}
                _ => break false,
            }
        }
    })
    .await;
    assert!(
        matches!(closed, Ok(true)),
        "workspace revocation must close the old phone stream: {closed:?}"
    );
    let (mut ws, sessions) = snapshot(&url, &phone).await;
    assert!(sessions.iter().any(|session| session.id == peer));
    assert!(
        hint(sessions).is_none(),
        "the first snapshot after workspace revocation must clear the hint"
    );
    assert!(launch_peers(&mut ws, &repo).await.is_empty());

    let (owner_url, owner_phone) = pair_phone(&daemon, Some(&owner)).await;
    let (mut owner_ws, sessions) = snapshot(&owner_url, &owner_phone).await;
    assert_eq!(hint(sessions).unwrap().peers, peers);
    assert_eq!(launch_peers(&mut owner_ws, &repo).await, peers);

    // Both open phones get the same base transition for the waiting session.
    // Only the owner may see the restricted working peer in its checkout hint.
    ingest(
        &daemon,
        "idle",
        &repo,
        vec![EventKind::TurnStarted { turn: None }],
    );
    assert_eq!(updated(&mut ws, &idle).await.status, SessionStatus::Working);
    assert_eq!(
        updated(&mut owner_ws, &idle).await.status,
        SessionStatus::Working
    );
    ingest(
        &daemon,
        "idle",
        &repo,
        vec![EventKind::TurnEnded {
            turn: None,
            reason: TurnEndReason::EndTurn,
            last_message: None,
        }],
    );
    let member_update = updated(&mut ws, &idle).await;
    let mut owner_update = updated(&mut owner_ws, &idle).await;
    assert_eq!(member_update.status, SessionStatus::Waiting);
    assert_eq!(owner_update.checkout_activity.take().unwrap().peers, peers);
    assert_eq!(owner_update, member_update);

    assert!(matches!(
        call(
            &daemon,
            Request::SetTeamMode {
                mode: "personal".into()
            }
        ),
        Response::TeamMode { .. }
    ));
    let (personal_url, personal_phone) = pair_phone(&daemon, None).await;
    let (mut personal_ws, sessions) = snapshot(&personal_url, &personal_phone).await;
    assert_eq!(hint(sessions).unwrap().peers, peers);
    assert_eq!(launch_peers(&mut personal_ws, &repo).await, peers);
}
