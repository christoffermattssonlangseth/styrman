//! Local IPC writes to pairings, people, roles, team mode, workspaces, devices,
//! rules, sign-in, identities, push relay, usage, agent checks and the morning
//! brief time are owner-only. Agents (and unknown callers) are refused; reads
//! stay open.

use std::sync::Arc;
use styr_core::{
    ids::{AgentKind, NativeSessionRef, SessionId},
    ipc::{AgentWatchMode, Request, Response, SessionUpdate},
};
use styrd::{Daemon, store::Store};

const OWNER_CLI: u32 = 4_500_001;
const OWNER_SHELL: u32 = 4_500_002;
const WRAPPER: u32 = 4_500_003;
const AGENT: u32 = 4_500_004;
const AGENT_CHILD: u32 = 4_500_005;
const UNKNOWN_ANCESTRY: u32 = 4_500_006;
const LOGIN: u32 = 4_500_007;
const LAUNCH: &str = "owner-terminal-launch";
const REFUSAL: &str = "Only the owner can do this from their own terminal.";

fn open() -> (tempfile::TempDir, Arc<Daemon>) {
    let (dir, daemon, _session) = open_with_session();
    (dir, daemon)
}

fn open_with_session() -> (tempfile::TempDir, Arc<Daemon>, SessionId) {
    let dir = tempfile::tempdir().unwrap();
    let native = NativeSessionRef::new(AgentKind::Claude, "owner-terminal-session");
    let mut store = Store::open_in_memory().unwrap();
    let update = SessionUpdate {
        cwd: Some(dir.path().into()),
        agent_pid: Some(AGENT),
        launch_id: Some(LAUNCH.into()),
        ..SessionUpdate::for_native(native)
    };
    let session = store.upsert_session(&update, 1).unwrap().0.id;
    store.set_shared(&session, true, 1).unwrap();
    let daemon = Daemon::open(store, styrd::default_adapters()).unwrap();
    daemon.set_test_processes(&[
        (OWNER_CLI, OWNER_SHELL, "styr", false),
        (OWNER_SHELL, LOGIN, "zsh", false),
        (LOGIN, 1, "login", false),
        (WRAPPER, OWNER_SHELL, "styr", true),
        (AGENT, WRAPPER, "claude", false),
        (AGENT_CHILD, AGENT, "styr", false),
        (UNKNOWN_ANCESTRY, u32::MAX, "styr", false),
    ]);
    (dir, daemon, session)
}

/// Send as a local peer; `None` is a request with no peer PID at all.
async fn ask(daemon: &Arc<Daemon>, request: Request, pid: Option<u32>) -> Response {
    match pid {
        Some(pid) => daemon.handle_from_test_peer(request, pid).await,
        None => daemon.handle(request).await,
    }
}

/// Agent-side callers: a styr CLI inside an agent, an unknown ancestry, and a
/// request with no peer PID at all.
async fn assert_refused_for_agents(daemon: &Arc<Daemon>, request: &Request) {
    for pid in [Some(AGENT_CHILD), Some(UNKNOWN_ANCESTRY), None] {
        let response = ask(daemon, request.clone(), pid).await;
        assert!(
            matches!(&response, Response::Error { message } if message == REFUSAL),
            "peer {pid:?}: {response:?}"
        );
    }
}

#[tokio::test]
async fn agents_cannot_pair_devices_or_change_the_team() {
    let (dir, daemon) = open();
    let workspace = dir.path().join("repo");
    std::fs::create_dir(&workspace).unwrap();
    let requests = [
        Request::CreatePairing,
        Request::CreatePairingFor {
            person: "someone".into(),
        },
        Request::AddPerson {
            name: "Sam".into(),
            role: "member".into(),
        },
        Request::AddPersonWithEmail {
            name: "Sam".into(),
            role: "member".into(),
            email: "sam@example.test".into(),
        },
        Request::SetPersonRole {
            person: "someone".into(),
            role: "owner".into(),
        },
        Request::RemovePerson {
            person: "someone".into(),
        },
        Request::LinkDevice {
            device: "device".into(),
            person: "someone".into(),
        },
        Request::SetTeamMode {
            mode: "team".into(),
        },
        Request::TeamShell { allow: Some(true) },
        Request::AddWorkspace {
            path: workspace.clone(),
            name: None,
        },
        Request::RemoveWorkspace {
            workspace: "missing".into(),
        },
    ];
    for request in &requests {
        assert_refused_for_agents(&daemon, request).await;
    }

    // Nothing changed: the team is still empty and no pairing was minted.
    assert!(matches!(
        ask(&daemon, Request::ListPeople, Some(AGENT_CHILD)).await,
        Response::People { people } if people.is_empty()
    ));
    assert!(matches!(
        ask(&daemon, Request::ListWorkspaces, Some(AGENT_CHILD)).await,
        Response::Workspaces { workspaces } if workspaces.is_empty()
    ));
}

#[tokio::test]
async fn the_owners_terminal_can_still_add_people() {
    let (_dir, daemon) = open();
    let response = ask(
        &daemon,
        Request::AddPerson {
            name: "Sam".into(),
            role: "member".into(),
        },
        Some(OWNER_CLI),
    )
    .await;
    assert!(
        matches!(response, Response::PersonAdded { .. }),
        "owner: {response:?}"
    );
}

#[tokio::test]
async fn read_only_team_requests_stay_open_to_agents() {
    let (_dir, daemon) = open();
    for pid in [Some(AGENT_CHILD), Some(UNKNOWN_ANCESTRY), None] {
        assert!(
            matches!(
                ask(&daemon, Request::GetTeamMode, pid).await,
                Response::TeamMode { .. }
            ),
            "peer {pid:?}"
        );
        assert!(
            matches!(
                ask(&daemon, Request::ListPeople, pid).await,
                Response::People { .. }
            ),
            "peer {pid:?}"
        );
        assert!(
            matches!(
                ask(&daemon, Request::ListWorkspaces, pid).await,
                Response::Workspaces { .. }
            ),
            "peer {pid:?}"
        );
    }
}

#[tokio::test]
async fn agents_cannot_revoke_devices_change_rules_sign_in_or_settings() {
    let (_dir, daemon, session) = open_with_session();
    let requests = [
        Request::RevokeDevice {
            id: "device".into(),
        },
        Request::SetRule {
            scope: "".into(),
            text: "Never push to main".into(),
        },
        Request::SetAutoFresh {
            session,
            enabled: true,
            state_folder: None,
        },
        Request::SetAutoFreshDefault { enabled: true },
        Request::ScreenGlanceAccess {
            device: Some("device".into()),
            on: true,
        },
        Request::SetSignInProvider {
            provider: "microsoft".into(),
            client_id: None,
            allow_personal: None,
            trusted_tenants: vec![],
        },
        Request::SetPersonIdentity {
            person: "someone".into(),
            provider: "microsoft".into(),
            subject: "subject".into(),
        },
        Request::PushRelay {
            url: "http://127.0.0.1:9".into(),
        },
        Request::UsageConfig {
            set: Some(("ignored".into(), 1)),
        },
        Request::UsageKeep {
            rule: Some(styr_core::budget::FreeRule {
                claude_percent: 25,
                codex_percent: 15,
                until_ms: 1,
            }),
        },
        Request::SetAgentWatch {
            mode: AgentWatchMode::Off,
        },
        Request::BriefTime {
            time: Some("08:00".into()),
        },
    ];
    for request in &requests {
        assert_refused_for_agents(&daemon, request).await;
    }
}

#[tokio::test]
async fn the_owners_terminal_can_revoke_a_device_and_set_a_rule() {
    let (_dir, daemon) = open();
    // An unknown device gets past the owner gate; the store is what refuses it.
    let revoke = ask(
        &daemon,
        Request::RevokeDevice {
            id: "missing".into(),
        },
        Some(OWNER_CLI),
    )
    .await;
    assert!(
        !matches!(&revoke, Response::Error { message } if message == REFUSAL),
        "owner: {revoke:?}"
    );
    let rule = ask(
        &daemon,
        Request::SetRule {
            scope: "".into(),
            text: "Run the tests first".into(),
        },
        Some(OWNER_CLI),
    )
    .await;
    assert_eq!(rule, Response::Ok);
}

#[tokio::test]
async fn only_the_owner_may_ask_for_a_restart_and_only_under_launchd() {
    let (_dir, daemon) = open();
    assert_refused_for_agents(&daemon, &Request::RestartDaemon).await;
    // This daemon runs in a test, not as the launchd service: launchd would not
    // start it again.
    let owner = ask(&daemon, Request::RestartDaemon, Some(OWNER_CLI)).await;
    assert!(
        matches!(&owner, Response::Error { message }
            if message.contains("styrd keeps running") && message.contains("com.styrman.styrd")),
        "owner: {owner:?}"
    );
}

#[tokio::test]
async fn reads_of_devices_sign_in_usage_and_brief_time_stay_open() {
    let (_dir, daemon) = open();
    for pid in [Some(AGENT_CHILD), Some(UNKNOWN_ANCESTRY), None] {
        assert!(
            matches!(
                ask(&daemon, Request::ListDevices, pid).await,
                Response::Devices { .. }
            ),
            "peer {pid:?}"
        );
        assert!(
            matches!(
                ask(&daemon, Request::GetSignInConfig, pid).await,
                Response::SignInConfig { .. }
            ),
            "peer {pid:?}"
        );
        assert!(
            matches!(
                ask(&daemon, Request::UsageConfig { set: None }, pid).await,
                Response::UsageConfig { .. }
            ),
            "peer {pid:?}"
        );
        assert!(
            matches!(
                ask(&daemon, Request::BriefTime { time: None }, pid).await,
                Response::BriefTime { .. }
            ),
            "peer {pid:?}"
        );
    }
}
