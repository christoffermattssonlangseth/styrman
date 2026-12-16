//! Fake hook callers exercise local IPC without starting any agent processes.

use serde_json::json;
use std::sync::Arc;
use styr_core::{
    adapter::RawHook,
    event::{EventKind, EventSource, Origin, StartKind},
    ids::{AgentKind, NativeSessionRef, SessionId},
    ipc::{Request, Response, SessionUpdate},
};
use styrd::{
    Daemon,
    daemon::BusMsg,
    policy::{Mode, Role},
    store::Store,
};

const LEAD: u32 = 4_300_001;
const CHILD: u32 = 4_300_002;
const HOOK: u32 = 4_300_003;
const SHELL: u32 = 4_300_004;
const WRAPPER: u32 = 4_300_005;

fn lead_native() -> NativeSessionRef {
    NativeSessionRef::new(AgentKind::Claude, "lead")
}

fn child_native() -> NativeSessionRef {
    NativeSessionRef::new(AgentKind::Codex, "child")
}

fn seed_lead(store: &mut Store, shared: bool, pid: Option<u32>) -> SessionId {
    let update = SessionUpdate {
        agent_pid: pid,
        launch_id: Some("lead-launch".into()),
        ..SessionUpdate::for_native(lead_native())
    };
    let lead = store.upsert_session(&update, 1).unwrap().0.id;
    store.set_shared(&lead, shared, 1).unwrap();
    lead
}

fn open(store: Store, parent: u32) -> (tempfile::TempDir, Arc<Daemon>) {
    let dir = tempfile::tempdir().unwrap();
    let daemon = Daemon::open(store, styrd::default_adapters()).unwrap();
    daemon.reload_push(Some(dir.path())).unwrap();
    daemon.set_test_processes(&[
        (HOOK, CHILD, "styr", false),
        (CHILD, SHELL, "codex", false),
        (SHELL, parent, "zsh", false),
        (LEAD, WRAPPER, "claude", false),
        (WRAPPER, 1, "styr", true),
        (std::process::id(), LEAD, "styrd", false),
    ]);
    (dir, daemon)
}

async fn hook(daemon: &Arc<Daemon>, event: &str, source: &str, hint: Option<&str>) {
    let payload = json!({
        "session_id": "child",
        "source": source,
        "prompt": "review this change",
    });
    let r = daemon
        .handle_from_test_peer(
            Request::Hook {
                hook: RawHook {
                    agent: AgentKind::Codex,
                    event: event.into(),
                    payload,
                    launched_by_styr: hint.is_some(),
                    agent_pid: None,
                    launch_id: hint.map(str::to_owned),
                    agent_version: None,
                    hook_timeout_secs: None,
                },
            },
            HOOK,
        )
        .await;
    assert!(matches!(r, Response::HookReply { .. }));
}

fn assert_child(daemon: &Daemon, shared: bool, lead: Option<&SessionId>) -> SessionId {
    let child = daemon.session_by_native(&child_native()).unwrap().unwrap();
    let summary = daemon.summary(&child.id).unwrap().unwrap();
    assert_eq!(child.shared, shared);
    assert_eq!(summary.helper_of.as_ref(), lead);
    child.id
}

#[tokio::test]
async fn shared_parent_links_shares_and_attributes_the_first_prompt() {
    let mut store = Store::open_in_memory().unwrap();
    store.set_team_mode(Mode::Team).unwrap();
    store
        .add_person("member", "Member", Role::Member, 0)
        .unwrap();
    let lead = seed_lead(&mut store, true, Some(LEAD));
    store.set_session_started_by(&lead, Some("member")).unwrap();
    let (_dir, daemon) = open(store, LEAD);
    let mut bus = daemon.subscribe();

    hook(&daemon, "SessionStart", "startup", Some("lead-launch")).await;
    let id = assert_child(&daemon, true, Some(&lead));
    let listed = daemon.summaries(false).unwrap();
    assert!(
        listed
            .iter()
            .any(|s| s.id == id && s.helper_of.as_ref() == Some(&lead))
    );
    let record = daemon.session_by_native(&child_native()).unwrap().unwrap();
    assert_eq!(record.agent_pid, Some(CHILD));
    assert_eq!(record.launch_id, None);
    assert_eq!(daemon.session_owner(&id).as_deref(), Some("member"));
    assert!(matches!(bus.try_recv().unwrap(), BusMsg::Event(event)
        if event.session == id && event.kind == EventKind::SharingChanged { shared: true }));
    assert!(matches!(bus.try_recv().unwrap(), BusMsg::SessionChanged(_)));

    hook(&daemon, "UserPromptSubmit", "", Some("lead-launch")).await;
    let events = daemon.events(&id, 0, 20).unwrap();
    let device = format!("agent:{lead}");
    assert!(events.iter().any(|e| matches!(&e.kind,
        EventKind::UserMessage { origin: Origin::Remote(d), .. } if d.as_str() == device
    )));
}

#[tokio::test]
async fn nearest_unshared_agent_blocks_a_shared_ancestor() {
    let mut store = Store::open_in_memory().unwrap();
    seed_lead(&mut store, true, Some(WRAPPER));
    store
        .upsert_session(
            &SessionUpdate {
                agent_pid: Some(LEAD),
                ..SessionUpdate::for_native(NativeSessionRef::new(AgentKind::Claude, "private"))
            },
            1,
        )
        .unwrap();
    let (_dir, daemon) = open(store, LEAD);
    hook(&daemon, "SessionStart", "startup", None).await;
    assert_child(&daemon, false, None);
}

#[tokio::test]
async fn daemon_and_user_shell_origins_stay_private() {
    for parent in [std::process::id(), 1] {
        let mut store = Store::open_in_memory().unwrap();
        seed_lead(&mut store, true, Some(LEAD));
        let (_dir, daemon) = open(store, parent);
        hook(&daemon, "SessionStart", "startup", None).await;
        assert_child(&daemon, false, None);
    }
}

#[tokio::test]
async fn existing_link_is_preserved() {
    let mut store = Store::open_in_memory().unwrap();
    seed_lead(&mut store, true, Some(LEAD));
    let old_lead = store
        .upsert_session(
            &SessionUpdate::for_native(NativeSessionRef::new(AgentKind::Claude, "old-lead")),
            1,
        )
        .unwrap()
        .0
        .id;
    let child = store
        .upsert_session(&SessionUpdate::for_native(child_native()), 1)
        .unwrap()
        .0
        .id;
    store
        .set_meta(&format!("helper_of.{child}"), old_lead.as_str())
        .unwrap();
    let (_dir, daemon) = open(store, LEAD);
    hook(&daemon, "SessionStart", "startup", None).await;
    assert_child(&daemon, false, Some(&old_lead));
}

#[tokio::test]
async fn disabled_setting_survives_restart_and_leaves_new_helpers_private() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("sessions.db");
    let mut store = Store::open(&db).unwrap();
    seed_lead(&mut store, true, Some(LEAD));
    let (_data, daemon) = open(store, LEAD);
    let read = Request::AutoHelpers { enabled: None };
    assert_eq!(
        daemon.handle(read.clone()).await,
        Response::AutoHelpers { enabled: true }
    );
    let disable = Request::AutoHelpers {
        enabled: Some(false),
    };
    assert!(matches!(
        daemon.handle_from_test_peer(disable.clone(), HOOK).await,
        Response::Error { .. }
    ));
    assert_eq!(
        daemon.handle_as_test_owner(disable).await,
        Response::AutoHelpers { enabled: false }
    );
    drop(daemon);

    let (_data, daemon) = open(Store::open(&db).unwrap(), LEAD);
    assert_eq!(
        daemon.handle(read.clone()).await,
        Response::AutoHelpers { enabled: false }
    );
    hook(&daemon, "SessionStart", "startup", Some("lead-launch")).await;
    assert_child(&daemon, false, None);
    assert_eq!(
        daemon
            .session_by_native(&child_native())
            .unwrap()
            .unwrap()
            .launch_id,
        None
    );
    assert_eq!(
        daemon
            .handle_as_test_owner(Request::AutoHelpers {
                enabled: Some(true)
            })
            .await,
        Response::AutoHelpers { enabled: true }
    );
    hook(&daemon, "UserPromptSubmit", "", None).await;
    assert_child(&daemon, false, None);
}

#[tokio::test]
async fn resumed_session_is_not_adopted_as_a_new_helper() {
    let mut store = Store::open_in_memory().unwrap();
    seed_lead(&mut store, true, Some(LEAD));
    let (_dir, daemon) = open(store, LEAD);
    hook(&daemon, "SessionStart", "resume", None).await;
    assert_child(&daemon, false, None);
}

#[tokio::test]
async fn first_normalized_hook_can_use_a_bound_wrapper_when_the_lead_has_no_pid() {
    let mut store = Store::open_in_memory().unwrap();
    let lead = seed_lead(&mut store, true, None);
    let (_dir, daemon) = open(store, LEAD);
    let attach = daemon.handle_from_test_peer(
        Request::AttachTerminal {
            launch_id: "lead-launch".into(),
            agent: None,
            cwd: None,
            level: 1,
        },
        WRAPPER,
    );
    tokio::pin!(attach);
    assert!(futures_util::poll!(&mut attach).is_pending());

    let native = child_native();
    let result = daemon
        .handle_from_test_peer(
            Request::Ingest {
                session: SessionUpdate::for_native(native.clone()),
                source: EventSource::Hook,
                events: vec![EventKind::SessionStarted {
                    agent: native.agent,
                    native,
                    cwd: None,
                    workspace_roots: vec![],
                    model: None,
                    title: None,
                    start: StartKind::New,
                }],
            },
            HOOK,
        )
        .await;
    assert!(matches!(result, Response::Ingested { .. }));
    assert_child(&daemon, true, Some(&lead));
}
