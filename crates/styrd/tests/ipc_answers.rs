//! Exercise local IPC dispatch with an in-process daemon and fake process ancestry.

use serde_json::json;
use std::{sync::Arc, time::Duration};
use styr_core::{
    adapter::RawHook,
    event::{EventKind, EventSource, OptionKind, PermissionOption, ToolInfo, ToolKind},
    ids::{AgentKind, NativeSessionRef, RequestId},
    ipc::{Request, Response, SessionUpdate},
};
use styrd::{Daemon, store::Store};

const OWNER_CLI: u32 = 4_400_001;
const OWNER_SHELL: u32 = 4_400_002;
const WRAPPER: u32 = 4_400_003;
const AGENT: u32 = 4_400_004;
const AGENT_CHILD: u32 = 4_400_005;
const UNKNOWN_ANCESTRY: u32 = 4_400_006;
const LOGIN: u32 = 4_400_007;
const LAUNCH: &str = "test-launch";

fn open() -> (tempfile::TempDir, Arc<Daemon>, NativeSessionRef) {
    let dir = tempfile::tempdir().unwrap();
    let native = NativeSessionRef::new(AgentKind::Claude, "test-session");
    let mut store = Store::open_in_memory().unwrap();
    let update = SessionUpdate {
        cwd: Some(dir.path().into()),
        agent_pid: Some(AGENT),
        launch_id: Some(LAUNCH.into()),
        ..SessionUpdate::for_native(native.clone())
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
    (dir, daemon, native)
}

async fn assert_refused(daemon: &Arc<Daemon>, request: &Request, expected: &str) {
    for pid in [AGENT_CHILD, UNKNOWN_ANCESTRY] {
        let response = daemon.handle_from_test_peer(request.clone(), pid).await;
        assert!(
            matches!(&response, Response::Error { message } if message.contains(expected)),
            "peer {pid}: {response:?}"
        );
    }
    let response = daemon.handle(request.clone()).await;
    assert!(
        matches!(&response, Response::Error { message } if message.contains(expected)),
        "missing peer PID: {response:?}"
    );
}

#[tokio::test]
async fn workload_status_is_readable_by_agents_and_changes_require_owner() {
    use styr_core::workload::WorkloadAction;

    let (_dir, daemon, _) = open();
    let request = |action| Request::Workload { action };
    for action in [
        WorkloadAction::Pause { paused: true },
        WorkloadAction::Pause { paused: false },
        WorkloadAction::Cancel {
            id: "missing".into(),
        },
        WorkloadAction::MoveFirst {
            id: "missing".into(),
        },
    ] {
        assert_refused(
            &daemon,
            &request(action),
            "only the machine owner may manage workload",
        )
        .await;
    }

    for paused in [true, false] {
        let Response::Workload { workload: updated } = daemon
            .handle_from_test_peer(request(WorkloadAction::Pause { paused }), OWNER_CLI)
            .await
        else {
            panic!("expected owner to change workload pause state");
        };
        assert_eq!(updated.paused, paused);
        for pid in [AGENT_CHILD, OWNER_CLI, UNKNOWN_ANCESTRY] {
            assert!(
                matches!(
                    daemon.handle_from_test_peer(request(WorkloadAction::Show), pid).await,
                    Response::Workload { workload } if workload == updated
                ),
                "peer {pid}"
            );
        }
    }
}

#[tokio::test]
async fn only_the_owner_can_answer_a_local_bash_approval() {
    let (dir, daemon, native) = open();
    let hook = daemon.handle_from_test_peer(
        Request::Hook {
            hook: RawHook {
                agent: AgentKind::Claude,
                event: "PermissionRequest".into(),
                payload: json!({
                    "session_id": native.native_id,
                    "cwd": dir.path(),
                    "hook_event_name": "PermissionRequest",
                    "tool_name": "Bash",
                    "tool_input": {"command": "pwd"},
                }),
                launched_by_styr: true,
                agent_pid: Some(AGENT),
                launch_id: Some(LAUNCH.into()),
                agent_version: None,
                hook_timeout_secs: None,
            },
        },
        AGENT_CHILD,
    );
    tokio::pin!(hook);
    assert!(futures_util::poll!(&mut hook).is_pending());

    let view = daemon.session_view(&native).unwrap();
    let [request] = view.open_requests.as_slice() else {
        panic!("expected one Bash request, got {:?}", view.open_requests);
    };
    let answer = Request::AnswerPermission {
        session: view.id.clone(),
        request: request.clone(),
        option: "allow".into(),
    };
    assert_refused(
        &daemon,
        &answer,
        "only the machine owner may answer approvals",
    )
    .await;
    assert!(daemon.request_open(&view.id, request));
    assert!(matches!(
        daemon.handle_from_test_peer(answer, OWNER_CLI).await,
        Response::Ok
    ));

    let response = tokio::time::timeout(Duration::from_secs(2), hook)
        .await
        .unwrap();
    assert!(
        matches!(response, Response::HookReply { stdout: Some(value), .. }
        if value["hookSpecificOutput"]["decision"]["behavior"] == "allow")
    );
}

#[tokio::test]
async fn only_the_owner_can_press_keys_over_local_ipc() {
    let (_dir, daemon, native) = open();
    let attach = daemon.handle_from_test_peer(
        Request::AttachTerminal {
            launch_id: LAUNCH.into(),
            agent: None,
            cwd: None,
            level: 4,
        },
        WRAPPER,
    );
    tokio::pin!(attach);
    assert!(futures_util::poll!(&mut attach).is_pending());

    let press = Request::PressKeys {
        session: daemon.session_view(&native).unwrap().id,
        keys: vec!["enter".into()],
    };
    assert_refused(&daemon, &press, "only the machine owner may send keys").await;
    assert!(futures_util::poll!(&mut attach).is_pending());
    assert!(matches!(
        daemon.handle_from_test_peer(press, OWNER_CLI).await,
        Response::Ok
    ));

    let response = tokio::time::timeout(Duration::from_secs(2), attach)
        .await
        .unwrap();
    assert!(matches!(response, Response::PressKeys { keys } if keys == ["enter"]));
}

#[tokio::test]
async fn owner_mail_approval_still_requires_the_phone() {
    let (_dir, daemon, native) = open();
    let request = RequestId::generate();
    let (session, _) = daemon
        .ingest(
            &SessionUpdate::for_native(native),
            EventSource::Daemon,
            vec![EventKind::PermissionRequested {
                request: request.clone(),
                call: None,
                tool: ToolInfo {
                    name: "Styrman mail".into(),
                    kind: ToolKind::Read,
                    title: "Read mail".into(),
                    input: json!({}),
                    locations: vec![],
                },
                reason: None,
                options: vec![PermissionOption {
                    id: "allow".into(),
                    kind: OptionKind::AllowOnce,
                    label: "Allow once".into(),
                }],
                expires_at_ms: None,
                decided_by: None,
                new_command_tokens: None,
            }],
        )
        .unwrap();
    let response = daemon
        .handle_from_test_peer(
            Request::AnswerPermission {
                session,
                request,
                option: "allow".into(),
            },
            OWNER_CLI,
        )
        .await;
    assert!(matches!(response, Response::Error { message }
        if message == "mail access must be approved on the Mac owner's phone"));
}
