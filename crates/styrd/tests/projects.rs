mod common;

use common::{Daemon, connect, paired_phone, recv, send};
use serde_json::json;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use styr_core::event::{EventKind, EventSource};
use styr_core::ids::{AgentKind, NativeSessionRef, SessionId};
use styr_core::ipc::{Request, Response, SessionUpdate};
use styr_core::phone::ServerMsg;
use styr_core::project::Project;
use styr_testkit::TestDaemon;
use styrd::daemon::Daemon as InProcessDaemon;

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

async fn add(daemon: &Arc<InProcessDaemon>, path: &Path) {
    assert!(matches!(
        daemon
            .handle(Request::AddProject {
                path: path.to_str().unwrap().into(),
                name: None
            })
            .await,
        Response::Ok
    ));
}

async fn projects(daemon: &Arc<InProcessDaemon>) -> Vec<Project> {
    let Response::Projects { projects } = daemon.handle(Request::Projects).await else {
        panic!()
    };
    projects
}

fn session(daemon: &InProcessDaemon, native: &str, cwd: &Path) -> SessionId {
    let (id, _) = daemon
        .ingest(
            &SessionUpdate {
                native: Some(NativeSessionRef::new(AgentKind::Claude, native)),
                cwd: Some(cwd.into()),
                ..Default::default()
            },
            EventSource::Hook,
            vec![EventKind::SharingChanged { shared: true }],
        )
        .unwrap();
    id
}

#[tokio::test]
async fn projects_persist_and_cover_folders_worktrees_and_helpers() {
    // Use the testkit's throwaway database, with the daemon running in process
    // and no socket needed for the membership and persistence assertions.
    let fixture = TestDaemon::stopped();
    let open = || {
        InProcessDaemon::open(
            styrd::store::Store::open(&fixture.paths.db).unwrap(),
            vec![],
        )
        .unwrap()
    };
    let mut daemon = open();
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let folder = base.join("group");
    let repo = folder.join("repo");
    let subdir = repo.join("src");
    let internal = repo.join(".git/styrman-worktrees/inner");
    let claude = repo.join(".git/claude-wt/helper");
    let external = base.join("external");
    let unrelated = base.join("unrelated");
    std::fs::create_dir_all(&subdir).unwrap();
    std::fs::create_dir_all(&unrelated).unwrap();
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
    for worktree in [&internal, &claude, &external] {
        git(
            &repo,
            &["worktree", "add", "--detach", worktree.to_str().unwrap()],
        );
    }
    let external_subdir = external.join("deep");
    std::fs::create_dir(&external_subdir).unwrap();
    // An innocent-looking .git file with a mismatched back-pointer must not
    // make this unrelated folder a member of the project.
    std::fs::copy(external.join(".git"), unrelated.join(".git")).unwrap();

    let lead = session(&daemon, "lead", &repo);
    session(&daemon, "subdir", &subdir);
    session(&daemon, "internal", &internal);
    session(&daemon, "claude", &claude);
    let ext = session(&daemon, "external", &external_subdir);
    let in_group = session(&daemon, "folder", &folder);
    let outsider = session(&daemon, "unrelated", &unrelated);
    let helper = session(&daemon, "helper", &unrelated);

    add(&daemon, &folder).await;
    assert_eq!(
        daemon.summary(&lead).unwrap().unwrap().project,
        Some(projects(&daemon).await[0].id.clone())
    );
    add(&daemon, &external_subdir).await;
    add(&daemon, &subdir).await; // The main checkout is already pinned.
    let pins = projects(&daemon).await;
    assert_eq!(pins.len(), 2);
    assert_eq!(pins[1].root, repo.to_str().unwrap());
    assert_eq!(pins[1].name, "repo");
    let project = &pins[1].id;
    let group = &pins[0].id;
    assert_eq!(
        daemon.summary(&lead).unwrap().unwrap().project.as_ref(),
        Some(project)
    );
    assert!(matches!(
        daemon
            .handle(Request::RenameProject {
                id: project.clone(),
                name: " Work ".into()
            })
            .await,
        Response::Ok
    ));
    assert!(matches!(
        daemon
            .handle(Request::MoveProject {
                id: project.clone(),
                to: 0
            })
            .await,
        Response::Ok
    ));

    drop(daemon);
    // Seed the durable parent relationship that a managed helper normally writes.
    // The test never starts a wrapper or an agent.
    styrd::store::Store::open(&fixture.paths.db)
        .unwrap()
        .set_meta(
            &format!("{}{helper}", styrd::peers::HELPER_OF_KEY),
            lead.as_str(),
        )
        .unwrap();
    daemon = open();

    let after = projects(&daemon).await;
    assert_eq!(
        (&after[0].id, after[0].name.as_str(), after[0].sessions_open),
        (project, "Work", 6)
    );
    assert_eq!((&after[1].id, after[1].sessions_open), (group, 1));
    let sessions = daemon.summaries(false).unwrap();
    for native in ["lead", "subdir", "internal", "claude", "external", "helper"] {
        let session = sessions.iter().find(|s| s.native_id == native).unwrap();
        assert_eq!(session.project.as_ref(), Some(project), "{native}");
        assert_eq!(
            daemon.summary(&session.id).unwrap().unwrap().project,
            session.project
        );
    }
    assert_eq!(
        daemon.summary(&in_group).unwrap().unwrap().project.as_ref(),
        Some(group)
    );
    assert_eq!(daemon.summary(&outsider).unwrap().unwrap().project, None);

    assert!(matches!(
        daemon
            .handle(Request::RemoveProject {
                id: project.clone()
            })
            .await,
        Response::Ok
    ));
    assert_eq!(
        daemon.summary(&helper).unwrap().unwrap().project.as_ref(),
        Some(group)
    );
    assert_eq!(daemon.summary(&ext).unwrap().unwrap().project, None);
    drop(daemon);
    daemon = open();
    assert_eq!(
        projects(&daemon)
            .await
            .iter()
            .map(|p| &p.id)
            .collect::<Vec<_>>(),
        [group]
    );
    assert!(repo.is_dir() && external.is_dir() && internal.is_dir());
    assert_eq!(daemon.summaries(false).unwrap().len(), 8);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn phone_projects_round_trip_reconnect_and_broadcast() {
    let daemon = Daemon::start().await;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    daemon
        .call(Request::Ingest {
            session: SessionUpdate {
                native: Some(NativeSessionRef::new(AgentKind::Claude, "shared")),
                cwd: Some(root.clone()),
                ..Default::default()
            },
            source: EventSource::Hook,
            events: vec![EventKind::SharingChanged { shared: true }],
        })
        .await;
    let (url, token) = paired_phone(&daemon).await;
    let mut phone = connect(&url, &token).await.unwrap();
    let mut other = connect(&url, &token).await.unwrap();
    for ws in [&mut phone, &mut other] {
        assert!(matches!(
            recv(ws).await,
            ServerMsg::Hello {
                projects_supported: true,
                ..
            }
        ));
        assert!(matches!(recv(ws).await, ServerMsg::Sessions { .. }));
        send(ws, json!({"type": "list_sessions"})).await;
        assert!(
            matches!(recv(ws).await, ServerMsg::Sessions { .. }),
            "No unsolicited empty Projects on connect"
        );
    }
    send(
        &mut phone,
        json!({"type": "add_project", "path": root, "name": "Project"}),
    )
    .await;
    let mut id = String::new();
    for ws in [&mut phone, &mut other] {
        let ServerMsg::Sessions { sessions } = recv(ws).await else {
            panic!()
        };
        id = sessions[0].project.clone().unwrap();
        let ServerMsg::Projects { projects } = recv(ws).await else {
            panic!()
        };
        assert_eq!(projects[0].id, id);
        assert_eq!(projects[0].name, "Project");
        assert_eq!(projects[0].sessions_open, 1);
    }
    let mut reconnect = connect(&url, &token).await.unwrap();
    assert!(matches!(
        recv(&mut reconnect).await,
        ServerMsg::Hello { .. }
    ));
    assert!(matches!(
        recv(&mut reconnect).await,
        ServerMsg::Sessions { .. }
    ));
    assert!(
        matches!(recv(&mut reconnect).await, ServerMsg::Projects { projects } if projects.len() == 1)
    );
    send(&mut phone, json!({"type": "projects"})).await;
    assert!(
        matches!(recv(&mut phone).await, ServerMsg::Projects { projects } if projects[0].id == id)
    );
    send(&mut phone, json!({"type": "remove_project", "id": id})).await;
    for ws in [&mut phone, &mut other] {
        assert!(
            matches!(recv(ws).await, ServerMsg::Sessions { sessions } if sessions[0].project.is_none())
        );
        assert!(matches!(recv(ws).await, ServerMsg::Projects { projects } if projects.is_empty()));
    }
    drop((phone, other, reconnect));
    daemon.stop().await;
}
