//! Exercise the real WebSocket route with a fake phone and an in-process daemon.
//! An in-memory listener lets these tests run when the sandbox blocks sockets.

use std::{io, path::Path, sync::Arc, time::Duration};

use axum::serve::Listener;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use styr_core::adapter::RawHook;
use styr_core::event::{
    Event, EventKind, EventSource, Level, OptionKind, PermissionDecision,
    PermissionDecisionDestination, PermissionDecisionKind, PermissionDecisionScope,
    PermissionOption, PermissionOutcome, Resolver, ToolInfo, ToolKind, TurnEndReason, now_ms,
};
use styr_core::ids::{AgentKind, NativeSessionRef, RequestId, SessionId};
use styr_core::ipc::{Request, Response, SessionSummary, SessionUpdate, TerminalPrompt};
use styr_core::paths::Paths;
use styr_core::phone::{
    PROMPT_RECEIPTS_HEADER, PendingRequest, PromptStatus, SESSION_ENRICHMENT_HEADER, ServerMsg,
};
use styr_testkit::ClaudeScript;
use styrd::{Daemon, auth, store::Store};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{Message, client::IntoClientRequest},
};

const DEVICE: &str = "fake-phone";
const SECRET: &str = "test-secret";

struct MemoryListener(mpsc::Receiver<DuplexStream>);

impl Listener for MemoryListener {
    type Io = DuplexStream;
    type Addr = ();

    async fn accept(&mut self) -> (Self::Io, ()) {
        match self.0.recv().await {
            Some(stream) => (stream, ()),
            None => std::future::pending().await,
        }
    }

    fn local_addr(&self) -> io::Result<()> {
        Ok(())
    }
}

struct Server {
    daemon: Arc<Daemon>,
    connections: mpsc::Sender<DuplexStream>,
    stop: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl Server {
    fn open(db: &Path) -> Self {
        Self::open_with_gap(db, Duration::from_secs(120))
    }

    fn open_with_gap(db: &Path, gap: Duration) -> Self {
        let mut store = Store::open(db).unwrap();
        if store.device(DEVICE).unwrap().is_none() {
            store
                .insert_device(DEVICE, "Fake iPhone", &auth::hash_secret(SECRET), now_ms())
                .unwrap();
        }
        let daemon = Daemon::open(store, styrd::default_adapters()).unwrap();
        let (connections, streams) = mpsc::channel(4);
        let (stop, stopped) = watch::channel(false);
        let router =
            styrd::api::router_with_catch_up_gap(daemon.clone(), stopped.clone(), true, gap);
        let task = tokio::spawn(async move {
            axum::serve(MemoryListener(streams), router)
                .with_graceful_shutdown(async move {
                    let mut stopped = stopped;
                    let _ = stopped.wait_for(|stopped| *stopped).await;
                })
                .await
                .unwrap();
        });
        Self {
            daemon,
            connections,
            stop,
            task,
        }
    }

    async fn connect(&self) -> Phone {
        self.connect_with_enrichment(false).await
    }

    async fn connect_with_enrichment(&self, enrichment: bool) -> Phone {
        self.connect_with_features(enrichment, false).await
    }

    async fn connect_with_features(&self, enrichment: bool, prompt_receipts: bool) -> Phone {
        self.connect_device(DEVICE, enrichment, prompt_receipts)
            .await
    }

    async fn connect_device(&self, device: &str, enrichment: bool, prompt_receipts: bool) -> Phone {
        self.connect_device_with_menu_keys(device, enrichment, prompt_receipts, false)
            .await
    }

    async fn connect_device_with_menu_keys(
        &self,
        device: &str,
        enrichment: bool,
        prompt_receipts: bool,
        menu_keys: bool,
    ) -> Phone {
        self.connect_with_headers(device, enrichment, prompt_receipts, menu_keys, false).await
    }

    async fn connect_with_headers(
        &self,
        device: &str,
        enrichment: bool,
        prompt_receipts: bool,
        menu_keys: bool,
        health: bool,
    ) -> Phone {
        // Small enough that large history pages wait for the fake phone to read.
        let (phone, server) = tokio::io::duplex(16 * 1024);
        self.connections.send(server).await.unwrap();
        let mut request = "ws://styr.test/v1/ws".into_client_request().unwrap();
        request.headers_mut().insert(
            "authorization",
            format!("Bearer {}", auth::make_token(device, SECRET))
                .parse()
                .unwrap(),
        );
        if health {
            request.headers_mut().insert(styr_core::phone::DAEMON_HEALTH_HEADER, "1".parse().unwrap());
        }
        if enrichment {
            request
                .headers_mut()
                .insert(SESSION_ENRICHMENT_HEADER, "1".parse().unwrap());
        }
        if prompt_receipts {
            request
                .headers_mut()
                .insert(PROMPT_RECEIPTS_HEADER, "1".parse().unwrap());
        }
        if menu_keys {
            request.headers_mut().insert(
                styr_core::phone::TERMINAL_FALLBACK_KEYS_HEADER,
                "1".parse().unwrap(),
            );
        }
        Phone(
            timeout(
                Duration::from_secs(5),
                tokio_tungstenite::client_async(request, phone),
            )
            .await
            .unwrap()
            .unwrap()
            .0,
        )
    }

    async fn stop(self) {
        self.stop.send(true).unwrap();
        timeout(Duration::from_secs(5), self.task)
            .await
            .unwrap()
            .unwrap();
    }
}

struct Phone(WebSocketStream<DuplexStream>);

#[tokio::test]
async fn phone_start_lead_names_and_shares_a_single_lead() {
    use styr_core::audit::AuditKind;
    use styr_core::ipc::SessionRole;

    let fixture = styr_testkit::TestDaemon::stopped();
    let server = Server::open(&fixture.paths.db);
    server
        .daemon
        .reload_push(Some(&fixture.paths.data_dir))
        .unwrap();
    server
        .daemon
        .use_lead_test_terminal(|title, cwd, _, _, workspace| {
            let home = std::fs::canonicalize(std::env::var_os("HOME").unwrap()).unwrap();
            assert_eq!(title, format!("Captain Nimbus {}", "x".repeat(25)));
            assert_eq!(cwd, home);
            assert!(workspace.is_none());
            Ok("fake Lead terminal")
        });

    let mut phone = server.connect().await;
    phone.hello().await;
    phone
        .send(json!({"type": "start_lead", "agent": "pty"}))
        .await;
    loop {
        if let ServerMsg::Error { id, message } = phone.recv().await {
            assert_eq!(id.as_deref(), Some("start-lead"));
            assert!(message.contains("supports claude, codex or agy"));
            break;
        }
    }

    async fn start(phone: &mut Phone, message: Value) -> SessionId {
        phone.send(message).await;
        loop {
            match phone.recv().await {
                ServerMsg::SessionStarting { session } => return session,
                ServerMsg::Error { message, .. } => panic!("Lead launch failed: {message}"),
                ServerMsg::StartQueued { .. } => panic!("Lead unexpectedly queued"),
                _ => {}
            }
        }
    }

    let long_name = format!("Captain\nNim\u{200b}bus\u{202e}\u{001b} {}", "x".repeat(51));
    let lead = start(&mut phone, json!({"type": "start_lead", "name": long_name})).await;
    let sessions = server.daemon.summaries(false).unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].id, lead);
    assert_eq!(sessions[0].role, Some(SessionRole::Lead));
    assert_eq!(sessions[0].agent, AgentKind::Claude);
    let name = format!("Captain Nimbus {}", "x".repeat(25));
    assert_eq!(sessions[0].name.as_deref(), Some(name.as_str()));
    assert_eq!(
        start(&mut phone, json!({"type": "start_lead", "agent": "codex"})).await,
        lead
    );
    assert_eq!(server.daemon.summaries(true).unwrap().len(), 1);

    let store = Store::open(&fixture.paths.db).unwrap();
    let queued = store.queued_prompts().unwrap();
    assert_eq!(queued.len(), 1);
    let (session, queue, prompt) = &queued[0];
    assert_eq!(session, &lead);
    assert_eq!(queue, "terminal");
    let identity =
        format!("Your name is \"{name}\". Refer to yourself as \"{name}\" in replies and digests.");
    assert!(prompt.text.lines().any(|line| line == identity));

    let audit = store.audit_entries(0, 20, None).unwrap();
    assert!(audit.iter().any(|entry| {
        entry.kind == AuditKind::StartSession
            && entry.device_id.as_deref() == Some(DEVICE)
            && entry.detail == "Lead (claude)"
    }));

    drop(phone);
    server.stop().await;
}

#[tokio::test]
async fn phone_start_lead_refuses_a_member_without_launch_rights() {
    let fixture = styr_testkit::TestDaemon::stopped();
    let server = Server::open(&fixture.paths.db);
    server
        .daemon
        .use_lead_test_terminal(|_, _, _, _, _| panic!("unauthorized launch"));
    review_team_member(&server, &fixture.paths.db, &fixture.paths.data_dir).await;

    let mut phone = server.connect().await;
    phone.hello().await;
    phone.send(json!({"type": "start_lead"})).await;
    loop {
        match phone.recv().await {
            ServerMsg::Error { id, message } => {
                assert_eq!(id.as_deref(), Some("start-lead"));
                assert!(message.starts_with("Not allowed:"), "{message}");
                break;
            }
            ServerMsg::SessionStarting { .. } => panic!("unauthorized launch"),
            _ => {}
        }
    }
    assert!(server.daemon.summaries(true).unwrap().is_empty());

    drop(phone);
    server.stop().await;
}

impl Phone {
    async fn recv(&mut self) -> ServerMsg {
        timeout(Duration::from_secs(10), async {
            loop {
                let message = self.0.next().await.expect("phone connected").unwrap();
                if let Message::Text(text) = message {
                    return serde_json::from_str(text.as_str()).unwrap();
                }
            }
        })
        .await
        .expect("phone message")
    }

    async fn send(&mut self, msg: Value) {
        self.0
            .send(Message::Text(msg.to_string().into()))
            .await
            .unwrap();
    }

    async fn hello(&mut self) -> Vec<PendingRequest> {
        self.hello_with_gap().await.0
    }

    async fn hello_with_gap(&mut self) -> (Vec<PendingRequest>, Option<i64>) {
        let ServerMsg::Hello {
            pending_requests,
            catch_up_since_ms,
            ..
        } = self.recv().await
        else {
            panic!("expected hello");
        };
        assert!(matches!(self.recv().await, ServerMsg::Sessions { .. }));
        (pending_requests, catch_up_since_ms)
    }

    async fn disconnect(mut self) {
        self.0.close(None).await.unwrap();
        timeout(Duration::from_secs(5), async {
            while let Some(Ok(message)) = self.0.next().await {
                if matches!(message, Message::Close(_)) {
                    return;
                }
            }
        })
        .await
        .expect("phone disconnect");
    }

    async fn assert_no_catch_up(&mut self) {
        self.send(json!({"type": "list_sessions"})).await;
        loop {
            match self.recv().await {
                ServerMsg::CatchUp { .. } => panic!("unexpected catch-up"),
                ServerMsg::Sessions { .. } => break,
                ServerMsg::Error { message, .. } => panic!("{message}"),
                _ => {}
            }
        }
        // The socket can serve the list command while its catch-up job runs.
        let _ = timeout(Duration::from_millis(100), async {
            loop {
                assert!(!matches!(self.recv().await, ServerMsg::CatchUp { .. }));
            }
        })
        .await;
    }

    async fn catch_up(&mut self) -> ServerMsg {
        loop {
            let message = self.recv().await;
            if matches!(message, ServerMsg::CatchUp { .. }) {
                return message;
            }
        }
    }

    async fn subscribe(&mut self, session: &SessionId, since: u64) {
        self.send(json!({"type": "subscribe", "session": session, "since_seq": since}))
            .await;
    }

    async fn backfill(&mut self, session: &SessionId) -> (Vec<Event>, u64, Vec<PendingRequest>) {
        let mut events = Vec::new();
        loop {
            match self.recv().await {
                ServerMsg::Events {
                    session: id,
                    events: page,
                } if &id == session => events.extend(page),
                ServerMsg::Subscribed {
                    session: id,
                    last_seq,
                    pending_requests,
                } if &id == session => return (events, last_seq, pending_requests),
                ServerMsg::Event { event } if &event.session == session => {
                    panic!("live event before subscribe completed: {}", event.seq);
                }
                ServerMsg::Error { message, .. } => panic!("{message}"),
                _ => {}
            }
        }
    }

    async fn answer(&mut self, pending: &PendingRequest, option: &str) {
        self.send(
            json!({"type": "command", "session": pending.session, "command": {
                "type": "resolve_permission", "request": pending.request, "option": option,
            }}),
        )
        .await;
    }
}

fn native(name: &str) -> NativeSessionRef {
    NativeSessionRef::new(AgentKind::Claude, name)
}

fn append(daemon: &Daemon, name: &str, count: usize) -> u64 {
    let events = (0..count)
        .map(|_| EventKind::Notice {
            level: Level::Info,
            text: "persisted event ".repeat(128),
        })
        .collect();
    let (_, seqs) = daemon
        .ingest(
            &SessionUpdate::for_native(native(name)),
            EventSource::Daemon,
            events,
        )
        .unwrap();
    *seqs.last().unwrap()
}

fn edit_overlap_file(cwd: &Path, path: &str, lines: &[usize], label: &str) {
    let contents: String = (1..=12)
        .map(|line| {
            if lines.contains(&line) {
                format!("{label} {line}\n")
            } else {
                format!("line {line}\n")
            }
        })
        .collect();
    std::fs::write(cwd.join(path), contents).unwrap();
}

fn edit_overlap_repo(parent: &Path, name: &str) -> std::path::PathBuf {
    let repo = parent.join(name);
    std::fs::create_dir(&repo).unwrap();
    review_git(&repo, &["init", "-qb", "main"]);
    edit_overlap_file(&repo, "shared file.txt", &[], "");
    edit_overlap_file(&repo, "other.txt", &[], "");
    review_git(&repo, &["add", "."]);
    review_git(&repo, &["commit", "-qm", "base"]);
    repo
}

#[tokio::test]
async fn edit_overlaps_follow_live_worktrees_and_phone_summaries() {
    fn prepend_line(cwd: &Path) {
        let path = cwd.join("shared file.txt");
        let body = std::fs::read_to_string(&path).unwrap();
        std::fs::write(path, format!("added header\n{body}")).unwrap();
    }

    async fn badges(phone: &mut Phone, state: bool, a: &SessionId, b: &SessionId) {
        let mut pending = std::collections::HashSet::from([a.clone(), b.clone()]);
        while !pending.is_empty() {
            if let ServerMsg::SessionUpdated { session } = phone.recv().await
                && session.edit_overlap == state
            {
                pending.remove(&session.id);
            }
        }
    }

    let home = tempfile::tempdir().unwrap();
    let server = Server::open(&Paths::in_dir(home.path()).db);
    let root = edit_overlap_repo(home.path(), "repo");
    let a_path = home.path().join("first");
    let b_path = home.path().join("second");
    for (path, branch) in [(&a_path, "first"), (&b_path, "second")] {
        review_git(
            &root,
            &["worktree", "add", "-qb", branch, path.to_str().unwrap()],
        );
    }
    let unrelated = edit_overlap_repo(home.path(), "unrelated");
    let (mut a_hook, a) = share(&server, "edit-a", &a_path).await;
    let (mut b_hook, b) = share(&server, "edit-b", &b_path).await;
    let (mut c_hook, c) = share(&server, "edit-c", &unrelated).await;
    let daemon = &server.daemon;
    let mut phone = server.connect().await;
    phone.hello().await;
    for id in [&a, &b] {
        phone
            .subscribe(id, daemon.summary(id).unwrap().unwrap().last_seq)
            .await;
        phone.backfill(id).await;
    }
    let notices = |id: &SessionId| {
        daemon
            .events(id, 0, 100)
            .unwrap()
            .into_iter()
            .filter(|event| match &event.kind {
                EventKind::Notice {
                    level: Level::Info,
                    text,
                } => text == "Private notice",
                _ => false,
            })
            .count()
    };

    // Both branches edit the same file. Only "other.txt" overlaps on the first pass.
    daemon
        .handle_hook(hook(a_hook.prompt("Edit two files")))
        .await;
    edit_overlap_file(&a_path, "shared file.txt", &[4, 5], "first");
    edit_overlap_file(&a_path, "other.txt", &[8, 9], "first");
    daemon.handle_hook(hook(a_hook.stop("Edited first"))).await;

    daemon
        .handle_hook(hook(c_hook.prompt("Edit a separate repository")))
        .await;
    edit_overlap_file(&unrelated, "shared file.txt", &[4, 5], "unrelated");
    edit_overlap_file(&unrelated, "other.txt", &[8], "unrelated");
    daemon
        .handle_hook(hook(c_hook.stop("Edited separately")))
        .await;

    daemon
        .handle_hook(hook(b_hook.prompt("Edit different lines")))
        .await;
    edit_overlap_file(&b_path, "shared file.txt", &[6, 7], "second");
    edit_overlap_file(&b_path, "other.txt", &[8], "second");
    daemon.handle_hook(hook(b_hook.stop("Edited second"))).await;
    badges(&mut phone, true, &a, &b).await;
    for (id, text) in [
        (
            &a,
            "Claude in branch second is also changing other.txt line 8",
        ),
        (
            &b,
            "Claude in branch first is also changing other.txt line 8",
        ),
    ] {
        phone.subscribe(id, 0).await;
        let (history, _, _) = phone.backfill(id).await;
        assert!(history.iter().any(|event| {
            matches!(&event.kind, EventKind::Notice { level: Level::Info, text: notice } if notice == text)
        }));
    }
    assert_eq!(notices(&a), 1);
    assert_eq!(notices(&b), 1);
    assert_eq!(notices(&c), 0);

    // Adding a second overlap sends a notice for that file only, even when
    // the already-reported file gains an overlapping line.
    daemon
        .handle_hook(hook(b_hook.prompt("Edit line five too")))
        .await;
    edit_overlap_file(&b_path, "shared file.txt", &[5, 6, 7], "second");
    edit_overlap_file(&b_path, "other.txt", &[8, 9], "second");
    daemon
        .handle_hook(hook(b_hook.stop("Edited line five")))
        .await;
    let mut seen = std::collections::HashSet::new();
    while seen.len() < 2 {
        if let ServerMsg::Event { event } = phone.recv().await
            && let EventKind::Notice {
                level: Level::Info,
                text,
            } = event.kind
            && text.contains("shared file.txt line 5")
        {
            seen.insert(event.session);
        }
    }
    assert_eq!(
        seen,
        std::collections::HashSet::from([a.clone(), b.clone()])
    );
    assert_eq!(notices(&a), 2);
    assert_eq!(notices(&b), 2);
    assert_eq!(notices(&c), 0);

    // The edits were reverted before the prompt. The turn itself has no diff.
    edit_overlap_file(&b_path, "shared file.txt", &[6, 7], "second");
    edit_overlap_file(&b_path, "other.txt", &[], "");
    daemon
        .handle_hook(hook(b_hook.prompt("Review after the revert")))
        .await;
    daemon
        .handle_hook(hook(b_hook.stop("Reviewed without editing")))
        .await;
    badges(&mut phone, false, &a, &b).await;
    assert_eq!(notices(&a), 2);
    assert_eq!(notices(&b), 2);

    // A committed branch still overlaps until its tip is reachable from main.
    daemon
        .handle_hook(hook(b_hook.prompt("Commit the new overlap")))
        .await;
    edit_overlap_file(&b_path, "other.txt", &[8], "second");
    prepend_line(&b_path);
    review_git(&b_path, &["commit", "-qam", "edit second"]);
    daemon
        .handle_hook(hook(b_hook.stop("Committed edits")))
        .await;
    badges(&mut phone, true, &a, &b).await;
    review_git(&root, &["merge", "--ff-only", "second"]);
    daemon.reap_dead_sessions().unwrap();
    badges(&mut phone, false, &a, &b).await;
    assert_eq!(notices(&a), 3);
    assert_eq!(notices(&b), 3);
    assert_eq!(notices(&c), 0);

    // A new edit on a still-live branch can overlap again after the merge.
    daemon
        .handle_hook(hook(b_hook.prompt("Edit the shared file again")))
        .await;
    edit_overlap_file(&b_path, "shared file.txt", &[4, 5, 6, 7], "second");
    prepend_line(&b_path);
    daemon
        .handle_hook(hook(b_hook.stop("Edited after merging")))
        .await;
    badges(&mut phone, true, &a, &b).await;

    daemon
        .handle_hook(hook(b_hook.prompt("Add an oversized patch")))
        .await;
    let large = b_path.join("large.txt");
    std::fs::write(&large, vec![b'x'; 450 * 1024]).unwrap();
    daemon
        .handle_hook(hook(b_hook.stop("Added a long text file")))
        .await;
    badges(&mut phone, false, &a, &b).await;

    std::fs::remove_file(large).unwrap();
    daemon
        .handle_hook(hook(b_hook.prompt("Review after cleanup")))
        .await;
    daemon
        .handle_hook(hook(b_hook.stop("Reviewed without editing")))
        .await;
    badges(&mut phone, true, &a, &b).await;
    daemon.handle_hook(hook(b_hook.end())).await;
    badges(&mut phone, false, &a, &b).await;
    drop(phone);
    server.stop().await;
}

#[tokio::test]
async fn edit_overlaps_scope_team_notices_and_badges() {
    use styrd::policy::Role;

    let home = tempfile::tempdir().unwrap();
    let db = Paths::in_dir(home.path()).db;
    let server = Server::open(&db);
    let root = edit_overlap_repo(home.path(), "repo");
    let a_path = home.path().join("first");
    let b_path = home.path().join("second");
    let c_path = home.path().join("third");
    for (path, branch) in [(&a_path, "first"), (&b_path, "second"), (&c_path, "third")] {
        review_git(
            &root,
            &["worktree", "add", "-qb", branch, path.to_str().unwrap()],
        );
    }
    let (a_hook, a) = share(&server, "team-edit-a", &a_path).await;
    let (b_hook, b) = share(&server, "team-edit-b", &b_path).await;
    let (c_hook, c) = share(&server, "team-edit-c", &c_path).await;
    review_team_member(&server, &db, home.path()).await;
    {
        let mut store = Store::open(&db).unwrap();
        store
            .add_person("other", "Other", Role::Viewer, now_ms())
            .unwrap();
        store
            .insert_device("other-phone", "Other", &auth::hash_secret(SECRET), now_ms())
            .unwrap();
        store
            .link_device_to_person("other-phone", Some("other"))
            .unwrap();
        for (session, person) in [(&a, "member"), (&b, "member"), (&c, "other")] {
            store.set_session_started_by(session, Some(person)).unwrap();
        }
    }
    let daemon = &server.daemon;
    let workspace_access = |remove| Request::SetWorkspacePerson {
        workspace: "review".into(),
        person: "other".into(),
        approver: false,
        remove,
    };
    assert_eq!(daemon.handle_as_test_owner(workspace_access(false)).await, Response::Ok);

    let mut member = server.connect().await;
    member.hello().await;
    let mut other = server.connect_device("other-phone", false, false).await;
    other.hello().await;
    for (mut script, path, value) in [
        (c_hook, &c_path, "different owner"),
        (a_hook, &a_path, "same owner first"),
        (b_hook, &b_path, "same owner second"),
    ] {
        daemon
            .handle_hook(hook(script.prompt("Edit this worktree")))
            .await;
        edit_overlap_file(path, "shared file.txt", &[5], value);
        daemon.handle_hook(hook(script.stop("Edited"))).await;
    }
    loop {
        if matches!(member.recv().await, ServerMsg::SessionUpdated { session }
            if session.id == a && session.edit_overlap)
        {
            break;
        }
    }
    assert!(!daemon.summary(&c).unwrap().unwrap().edit_overlap);
    let expected = "Claude in branch second is also changing shared file.txt line 5";
    for (phone, expected) in [(&mut member, expected), (&mut other, "Private notice")] {
        phone.subscribe(&a, 0).await;
        let (history, _, _) = phone.backfill(&a).await;
        let notices: Vec<_> = history
            .iter()
            .filter_map(|event| match &event.kind {
                EventKind::Notice { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(notices, [expected]);
    }
    async fn list(phone: &mut Phone) -> Vec<SessionSummary> {
        phone.send(json!({"type": "list_sessions"})).await;
        loop {
            if let ServerMsg::Sessions { sessions } = phone.recv().await {
                return sessions;
            }
        }
    }
    assert!(
        list(&mut other)
            .await
            .iter()
            .any(|session| session.id == a && session.edit_overlap)
    );
    assert_eq!(daemon.handle_as_test_owner(workspace_access(true)).await, Response::Ok);
    drop(other);
    let mut other = server.connect_device("other-phone", true, false).await;
    assert!(matches!(other.recv().await, ServerMsg::Hello { .. }));
    let ServerMsg::SessionsCore { sessions } = other.recv().await else {
        panic!("expected scoped core sessions");
    };
    assert!(sessions.iter().all(|session| !session.edit_overlap));
    drop(other);
    drop(member);
    server.stop().await;
}

#[tokio::test(start_paused = true)]
async fn inbox_waiting_on_follows_peer_asks_and_late_replies() {
    let home = tempfile::tempdir().unwrap();
    let server = Server::open(&Paths::in_dir(home.path()).db);
    let daemon = &server.daemon;
    let (a_script, a) = share(&server, "a", home.path()).await;
    let (mut b_script, b) = share(&server, "b", home.path()).await;
    let (c_script, c) = share(&server, "c", home.path()).await;
    for (name, script) in [("a", &a_script), ("b", &b_script), ("c", &c_script)] {
        let mut start = hook(script.start());
        start.launch_id = Some(name.into());
        start.launched_by_styr = true;
        daemon.handle_hook(start).await;
    }
    let ask = |from: &str, to: &SessionId, wait_secs| {
        let request = Request::Ask {
            launch_id: Some(from.into()),
            to: to.to_string(),
            text: format!("question from {from}"),
            wait_secs: Some(wait_secs),
            cmux_workspace: None,
            size: None,
            model: None,
            effort: None,
        };
        let daemon = daemon.clone();
        tokio::spawn(async move { daemon.handle_as_test_owner(request).await })
    };
    let mut phone = server.connect().await;
    phone.hello().await;
    let a_asks_b = ask("a", &b, 5);
    let action = timeout(Duration::from_secs(2), daemon.attach_terminal("b", false))
        .await
        .unwrap()
        .unwrap();
    let styrd::terminals::TerminalAction::Type(prompt) = action else {
        panic!("expected peer prompt");
    };
    let mut pickup = hook(b_script.prompt(&prompt));
    pickup.launch_id = Some("b".into());
    pickup.launched_by_styr = true;
    daemon.handle_hook(pickup).await;
    daemon
        .ingest(
            &SessionUpdate::for_native(native("b")),
            EventSource::Hook,
            vec![fake_request("inbox-request", "AskUserQuestion")],
        )
        .unwrap();

    async fn update(phone: &mut Phone, id: &SessionId, expected: &[SessionId]) {
        timeout(Duration::from_secs(3), async {
            loop {
                if let ServerMsg::SessionUpdated { session } = phone.recv().await
                    && &session.id == id
                    && session.status.needs_user()
                    && session.waiting_on == expected
                {
                    return;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("missing waiting_on {expected:?} for {id}"));
    }
    update(&mut phone, &b, std::slice::from_ref(&a)).await;

    let c_asks_a = ask("c", &a, 90);
    let chain = vec![a.clone(), c.clone()];
    update(&mut phone, &b, &chain).await;

    let mut fresh = server.connect_with_enrichment(true).await;
    assert!(matches!(fresh.recv().await, ServerMsg::Hello { .. }));
    let ServerMsg::SessionsCore { sessions } = fresh.recv().await else {
        panic!("expected core session list");
    };
    assert_eq!(
        sessions.iter().find(|s| s.id == b).unwrap().waiting_on,
        chain
    );
    drop(fresh);

    assert!(matches!(
        a_asks_b.await.unwrap(),
        Response::AskReply {
            timed_out: true,
            reply: Some(_)
        }
    ));

    // With A's request now in the background, B can ask C, closing the cycle.
    let mut b_asks_c = ask("b", &c, 90);
    let cycle = vec![c.clone(), b.clone()];
    tokio::select! {
        result = &mut b_asks_c => panic!("cycle-closing ask ended early: {result:?}"),
        () = update(&mut phone, &a, &cycle) => {}
    }
    assert_eq!(daemon.summary(&b).unwrap().unwrap().waiting_on, chain);
    b_asks_c.abort();
    assert!(b_asks_c.await.unwrap_err().is_cancelled());

    daemon
        .ingest(
            &SessionUpdate::for_native(native("c")),
            EventSource::Hook,
            vec![EventKind::SessionEnded { reason: None }],
        )
        .unwrap();
    update(&mut phone, &b, &[a]).await;
    c_asks_a.abort();
    assert!(c_asks_a.await.unwrap_err().is_cancelled());

    daemon
        .ingest(
            &SessionUpdate::for_native(native("b")),
            EventSource::Hook,
            vec![EventKind::TurnEnded {
                turn: None,
                reason: TurnEndReason::EndTurn,
                last_message: Some("answered".into()),
            }],
        )
        .unwrap();
    update(&mut phone, &b, &[]).await;
    drop(phone);
    server.stop().await;
}

#[tokio::test(start_paused = true)]
async fn phone_sets_notify_replies_and_it_survives_restart() {
    let home = tempfile::tempdir().unwrap();
    let db = Paths::in_dir(home.path()).db;
    let server = Server::open(&db);
    let id = server.daemon.set_sharing(&native("replies"), true).unwrap();
    let mut phone = server.connect().await;
    assert!(matches!(
        phone.recv().await,
        ServerMsg::Hello {
            notify_replies_supported: true,
            ..
        }
    ));
    let ServerMsg::Sessions { sessions } = phone.recv().await else {
        panic!("expected sessions")
    };
    assert_eq!(sessions.len(), 1);
    assert!(!sessions[0].notify_replies);
    for on in [true, false, true] {
        phone
            .send(json!({"type":"set_notify_replies", "session":id, "on":on}))
            .await;
        assert!(matches!(
            phone.recv().await,
            ServerMsg::SessionUpdated { session } if session.id == id && session.notify_replies == on
        ));
    }
    drop(phone);
    server.stop().await;

    let server = Server::open(&db);
    let mut phone = server.connect().await;
    assert!(matches!(phone.recv().await, ServerMsg::Hello { .. }));
    assert!(matches!(
        phone.recv().await,
        ServerMsg::Sessions { sessions } if sessions.iter().any(|s| s.id == id && s.notify_replies)
    ));
    assert!(server.daemon.forget_session(&id).unwrap());
    drop(phone);
    server.stop().await;
    let store = Store::open(&db).unwrap();
    assert!(
        store
            .meta(&format!("notify_replies.{id}"))
            .unwrap()
            .is_none()
    );
}

#[tokio::test(start_paused = true)]
async fn session_update_burst_sends_one_final_summary() {
    let home = tempfile::tempdir().unwrap();
    let server = Server::open(&Paths::in_dir(home.path()).db);
    let id = server.daemon.set_sharing(&native("burst"), true).unwrap();
    let mut phone = server.connect().await;
    phone.hello().await;

    let mut head = 0;
    for _ in 0..11 {
        head = append(&server.daemon, "burst", 1);
        tokio::time::advance(Duration::from_millis(5)).await;
    }
    server
        .daemon
        .ingest(
            &SessionUpdate::for_native(native("burst")),
            EventSource::Hook,
            vec![EventKind::AssistantMessage {
                message: "burst-final".into(),
                text: "Last activity in the burst".into(),
                mode: styr_core::event::TextMode::Final,
            }],
        )
        .unwrap();
    assert!(
        timeout(Duration::from_millis(40), phone.recv())
            .await
            .is_err()
    );
    let ServerMsg::SessionUpdated { session } = phone.recv().await else {
        panic!("expected the coalesced update");
    };
    assert_eq!(session.id, id);
    assert_eq!(session.last_seq, head + 1);
    assert_eq!(
        session.activity.as_deref(),
        Some("Last activity in the burst")
    );
    assert!(
        timeout(Duration::from_millis(300), phone.recv())
            .await
            .is_err()
    );

    drop(phone);
    server.stop().await;
}

#[tokio::test(start_paused = true)]
async fn status_and_permission_updates_overtake_a_burst_and_keep_event_order() {
    use styr_core::SessionStatus::{NeedsApproval, Waiting, Working};
    let home = tempfile::tempdir().unwrap();
    let server = Server::open(&Paths::in_dir(home.path()).db);
    let native = native("urgent");
    let id = server.daemon.set_sharing(&native, true).unwrap();
    let mut phone = server.connect().await;
    phone.hello().await;
    phone.subscribe(&id, 1).await;
    let (events, initial_head, _) = phone.backfill(&id).await;
    assert!(events.is_empty());
    let head = append(&server.daemon, "urgent", 4);
    for seq in initial_head + 1..=head {
        assert!(matches!(phone.recv().await, ServerMsg::Event { event } if event.seq == seq));
    }

    let started = tokio::time::Instant::now();
    for event in [
        EventKind::TurnStarted { turn: None },
        fake_request("immediate", "Bash"),
        EventKind::PermissionResolved {
            request: "immediate".into(),
            outcome: PermissionOutcome::Cancelled,
            by: Resolver::Daemon,
            decided_by: None,
        },
        EventKind::TurnEnded {
            turn: None,
            reason: TurnEndReason::EndTurn,
            last_message: None,
        },
    ] {
        server
            .daemon
            .ingest(
                &SessionUpdate::for_native(native.clone()),
                EventSource::Hook,
                vec![event],
            )
            .unwrap();
    }
    for (offset, status) in [Working, NeedsApproval, Working, Waiting]
        .into_iter()
        .enumerate()
    {
        let seq = head + offset as u64 + 1;
        let ServerMsg::Event { event } = phone.recv().await else {
            panic!("expected the persisted event before its summary");
        };
        assert_eq!(event.seq, seq);
        if status == NeedsApproval {
            assert!(matches!(event.kind, EventKind::PermissionRequested { .. }));
        }
        let ServerMsg::SessionUpdated { session } = phone.recv().await else {
            panic!("expected a summary for each transition");
        };
        assert_eq!(
            (session.id, session.last_seq, session.status),
            (id.clone(), seq, status)
        );
    }
    assert_eq!(tokio::time::Instant::now(), started);
    assert!(
        timeout(Duration::from_millis(300), phone.recv())
            .await
            .is_err()
    );

    drop(phone);
    server.stop().await;
}

#[tokio::test(start_paused = true)]
async fn unsharing_discards_the_pending_summary() {
    let home = tempfile::tempdir().unwrap();
    let server = Server::open(&Paths::in_dir(home.path()).db);
    let native = native("unshare");
    let id = server.daemon.set_sharing(&native, true).unwrap();
    let mut phone = server.connect().await;
    phone.hello().await;
    for _ in 0..6 {
        append(&server.daemon, "unshare", 1);
    }

    let started = tokio::time::Instant::now();
    server.daemon.set_sharing(&native, false).unwrap();
    assert!(
        matches!(phone.recv().await, ServerMsg::SessionRemoved { id: removed } if removed == id)
    );
    assert_eq!(tokio::time::Instant::now(), started);
    assert!(
        timeout(Duration::from_millis(300), phone.recv())
            .await
            .is_err()
    );
    phone.send(json!({"type": "list_sessions"})).await;
    assert!(matches!(phone.recv().await, ServerMsg::Sessions { sessions } if sessions.is_empty()));
    drop(phone);
    server.stop().await;
}

#[tokio::test]
async fn phone_negotiates_initial_session_enrichment() {
    let home = tempfile::tempdir().unwrap();
    // A minimal checkout fixture. Only read-only root discovery runs in the daemon.
    let git = home.path().join(".git");
    std::fs::create_dir_all(git.join("objects")).unwrap();
    std::fs::create_dir_all(git.join("refs")).unwrap();
    std::fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();

    let server = Server::open(&Paths::in_dir(home.path()).db);
    let (script, id) = share(&server, "enriched", home.path()).await;
    let transcript = home.path().join("enriched.jsonl");
    std::fs::write(
        &transcript,
        format!(
            "{}\n",
            json!({
                "type":"assistant", "message":{
                    "id":"sample", "model":"claude-sonnet-4-6", "usage":{"input_tokens":45}
                }
            })
        ),
    )
    .unwrap();
    let mut stop = hook(script.stop("Done"));
    stop.payload["transcript_path"] = json!(transcript);
    server.daemon.handle_hook(stop).await;
    let mut update = SessionUpdate::for_native(native("enriched"));
    update.title = Some("Enrichment fixture".into());
    let (_, seqs) = server
        .daemon
        .ingest(
            &update,
            EventSource::Daemon,
            vec![fake_request("from-first-frame", "Edit")],
        )
        .unwrap();
    let head = seqs[0];
    let waiting_native = native("waiting-for-checkout");
    let waiting = server.daemon.set_sharing(&waiting_native, true).unwrap();
    let mut update = SessionUpdate::for_native(waiting_native);
    update.cwd = Some(home.path().to_path_buf());
    server
        .daemon
        .ingest(&update, EventSource::Daemon, vec![])
        .unwrap();

    let mut phone = server.connect_with_enrichment(true).await;
    assert!(
        matches!(phone.recv().await, ServerMsg::Hello { pending_requests, .. }
        if pending_requests.len() == 1 && pending_requests[0].session == id && pending_requests[0].seq == head)
    );
    let ServerMsg::SessionsCore { sessions } = phone.recv().await else {
        panic!("expected core sessions immediately after hello");
    };
    let row = sessions.iter().find(|row| row.id == id).unwrap();
    assert_eq!(row.status, styr_core::SessionStatus::NeedsApproval);
    assert_eq!(row.last_seq, head);
    assert!(row.shared);
    assert_eq!(row.title.as_deref(), Some("Enrichment fixture"));
    assert_eq!(row.cwd.as_deref(), Some(home.path()));
    assert!(row.token_usage.is_none());
    assert!(sessions.iter().all(|row| row.checkout_activity.is_none()));

    phone.subscribe(&id, head).await;
    let (mut metadata, mut checkout, mut subscribed) = (false, false, false);
    while !(metadata && checkout && subscribed) {
        match phone.recv().await {
            ServerMsg::SessionsEnriched {
                sessions,
                checkout: None,
            } => {
                let row = sessions.iter().find(|row| row.id == id).unwrap();
                assert_eq!(row.token_usage.as_ref().unwrap().tokens.input, 45);
                metadata = true;
            }
            ServerMsg::SessionsEnriched {
                checkout: Some(activity),
                ..
            } => {
                assert_eq!(activity[&waiting].peers[0].id, id);
                checkout = true;
            }
            ServerMsg::Subscribed {
                session,
                last_seq,
                pending_requests,
            } => {
                assert_eq!(session, id);
                assert_eq!(last_seq, head);
                assert_eq!(pending_requests[0].request.as_str(), "from-first-frame");
                subscribed = true;
            }
            ServerMsg::Sessions { .. } => panic!("enrichment must not replace the list"),
            ServerMsg::Error { message, .. } => panic!("{message}"),
            _ => {}
        }
    }

    let mut old = server.connect().await;
    assert!(
        matches!(old.recv().await, ServerMsg::Hello { pending_requests, .. }
        if pending_requests.len() == 1 && pending_requests[0].session == id)
    );
    let ServerMsg::Sessions { sessions } = old.recv().await else {
        panic!("expected full snapshot for the legacy phone");
    };
    let row = sessions.iter().find(|row| row.id == id).unwrap();
    assert_eq!(row.status, styr_core::SessionStatus::NeedsApproval);
    assert_eq!(row.last_seq, head);
    assert_eq!(row.token_usage.as_ref().unwrap().tokens.input, 45);
    let activity = sessions
        .iter()
        .find(|row| row.id == waiting)
        .unwrap()
        .checkout_activity
        .as_ref()
        .unwrap();
    assert_eq!(activity.peers[0].id, id);
    old.subscribe(&id, head).await;
    assert_eq!(old.backfill(&id).await.1, head);
    drop(phone);
    drop(old);
    server.stop().await;
}

#[tokio::test]
async fn phone_summary_token_totals_follow_new_samples() {
    use std::io::Write;
    let home = tempfile::tempdir().unwrap();
    let server = Server::open(&Paths::in_dir(home.path()).db);
    let (script, id) = share(&server, "token-cache", home.path()).await;
    let transcript = home.path().join("token-cache.jsonl");
    let mut file = std::fs::File::create(&transcript).unwrap();
    let mut phone = server.connect().await;
    phone.hello().await; // Warm the empty lifetime total through the list.
    assert!(
        server
            .daemon
            .summary(&id)
            .unwrap()
            .unwrap()
            .token_usage
            .is_none()
    );

    for (key, input, total) in [("first", 17, 17), ("first", 25, 25), ("next", 12, 37)] {
        writeln!(
            file,
            "{}",
            json!({"type": "assistant", "message": {
                "id": key, "model": "claude-sonnet-4-6", "usage": {"input_tokens": input}
            }})
        )
        .unwrap();
        let mut stop = hook(script.stop("Done"));
        stop.payload["transcript_path"] = json!(transcript);
        server.daemon.handle_hook(stop).await;

        timeout(Duration::from_secs(5), async {
            loop {
                if let ServerMsg::SessionUpdated {
                    session:
                        SessionSummary {
                            id: updated,
                            token_usage: Some(usage),
                            ..
                        },
                } = phone.recv().await
                    && updated == id
                    && usage.tokens.input == total
                {
                    break;
                }
            }
        })
        .await
        .expect("phone got the refreshed token total");
    }
    drop(phone);
    server.stop().await;
}

fn assert_range(events: &[Event], since: u64, head: u64) {
    assert_eq!(
        events.iter().map(|event| event.seq).collect::<Vec<_>>(),
        ((since + 1)..=head).collect::<Vec<_>>(),
    );
}

#[tokio::test]
async fn phone_window_includes_current_turn_and_older_approval_and_pages_backwards() {
    let home = tempfile::tempdir().unwrap();
    let server = Server::open(&Paths::in_dir(home.path()).db);
    let (script, id) = share(&server, "window", home.path()).await;
    let mut observer = server.connect().await;
    observer.hello().await;
    observer
        .subscribe(&id, server.daemon.summary(&id).unwrap().unwrap().last_seq)
        .await;
    observer.backfill(&id).await;
    let daemon = server.daemon.clone();
    let waiting = tokio::spawn(async move {
        daemon
            .handle_hook(hook(script.permission("Bash", json!({"command": "pwd"}))))
            .await
    });
    loop {
        if let ServerMsg::Event { event } = observer.recv().await
            && matches!(event.kind, EventKind::PermissionRequested { .. })
        {
            break;
        }
    }
    drop(observer);

    append(&server.daemon, "window", 900);
    let (_, turn) = server
        .daemon
        .ingest(
            &SessionUpdate::for_native(native("window")),
            EventSource::Daemon,
            vec![
                EventKind::TurnStarted { turn: None },
                EventKind::UserMessage {
                    text: "current prompt".into(),
                    origin: styr_core::event::Origin::Terminal,
                    prompt_id: None,
                },
                EventKind::UserMessage {
                    text: "another part of the current prompt".into(),
                    origin: styr_core::event::Origin::Terminal,
                    prompt_id: None,
                },
            ],
        )
        .unwrap();
    let from = turn[0];
    server
        .daemon
        .ingest(
            &SessionUpdate::for_native(native("window")),
            EventSource::Hook,
            vec![EventKind::TurnStarted { turn: None }],
        )
        .unwrap();
    let head = append(&server.daemon, "window", 16);
    let mut phone = server.connect().await;
    let approval = phone.hello().await.pop().expect("pending approval");
    phone
        .send(json!({"type": "subscribe", "session": id, "tail": 4}))
        .await;
    let window = loop {
        match phone.recv().await {
            ServerMsg::HistoryWindow {
                session,
                window_from_seq,
                last_seq,
                events,
                complete,
            } => {
                assert_eq!(session, id);
                assert_eq!((window_from_seq, last_seq), (from, head));
                assert!(complete, "the current turn fits in one frame");
                break events;
            }
            ServerMsg::Error { message, .. } => panic!("{message}"),
            _ => {}
        }
    };
    assert_eq!(window[0].seq, approval.seq);
    assert!(matches!(
        window[0].kind,
        EventKind::PermissionRequested { .. }
    ));
    assert_range(&window[1..], from - 1, head);

    let mut before = from;
    let mut live_events = Vec::new();
    phone
        .send(
            json!({"type": "get_history_page", "session": id, "before_seq": before, "limit": 128}),
        )
        .await;
    phone.answer(&approval, "allow").await;
    append(&server.daemon, "window", 3);
    while before > 1 {
        loop {
            match phone.recv().await {
                ServerMsg::HistoryPage {
                    session,
                    before_seq,
                    next_before_seq,
                    events,
                } => {
                    assert_eq!((session, before_seq), (id.clone(), before));
                    assert!(next_before_seq < before);
                    assert_range(&events, next_before_seq - 1, before - 1);
                    before = next_before_seq;
                    break;
                }
                ServerMsg::Events { events, .. } => live_events.extend(events),
                ServerMsg::Event { event } => live_events.push(event),
                ServerMsg::Error { message, .. } => panic!("{message}"),
                _ => {}
            }
        }
        if before > 1 {
            phone.send(json!({"type": "get_history_page", "session": id, "before_seq": before, "limit": 128})).await;
        }
    }
    waiting.await.unwrap();
    let live_head = append(&server.daemon, "window", 1);
    while live_events.last().is_none_or(|event| event.seq < live_head) {
        match phone.recv().await {
            ServerMsg::Events { events, .. } => live_events.extend(events),
            ServerMsg::Event { event } => live_events.push(event),
            _ => {}
        }
    }
    assert_range(&live_events, head, live_head);
    assert!(live_events.iter().any(|event| matches!(&event.kind,
        EventKind::PermissionResolved { request, .. } if request == &approval.request)));
    drop(phone);

    let mut legacy = server.connect().await;
    assert!(legacy.hello().await.is_empty());
    legacy.subscribe(&id, 0).await;
    let (events, last, _) = legacy.backfill(&id).await;
    assert_eq!(last, live_head);
    assert_range(&events, 0, last);
    drop(legacy);
    server.stop().await;
}

#[tokio::test]
async fn phone_paged_resume_yields_to_control_and_other_subscriptions() {
    let home = tempfile::tempdir().unwrap();
    let server = Server::open(&Paths::in_dir(home.path()).db);
    let id = server.daemon.set_sharing(&native("long"), true).unwrap();
    let visible = server.daemon.set_sharing(&native("visible"), true).unwrap();
    let head = append(&server.daemon, "long", 2400);
    let visible_head = append(&server.daemon, "visible", 10);
    let mut phone = server.connect().await;
    assert!(matches!(
        phone.recv().await,
        ServerMsg::Hello {
            history_windows_supported: true,
            ..
        }
    ));
    assert!(matches!(phone.recv().await, ServerMsg::Sessions { .. }));
    phone
        .send(json!({
            "type": "subscribe", "session": id, "since_seq": 1, "tail": 0, "background": true
        }))
        .await;
    let ping = b"control traffic".to_vec();
    phone
        .0
        .send(Message::Ping(ping.clone().into()))
        .await
        .unwrap();
    phone.send(json!({"type": "get_sizes"})).await;
    phone
        .send(json!({"type": "subscribe", "session": visible, "tail": 3}))
        .await;
    let mut events = Vec::new();
    let mut saw_reply = false;
    let mut saw_pong = false;
    let mut saw_visible = false;
    loop {
        let frame = timeout(Duration::from_secs(10), phone.0.next())
            .await
            .unwrap()
            .expect("phone connected")
            .unwrap();
        let message = match frame {
            Message::Pong(bytes) if bytes.as_ref() == ping.as_slice() => {
                saw_pong = true;
                continue;
            }
            Message::Text(text) => serde_json::from_str(text.as_str()).unwrap(),
            _ => continue,
        };
        match message {
            ServerMsg::Sizes { .. } => saw_reply = true,
            ServerMsg::HistoryWindow {
                session,
                window_from_seq,
                last_seq,
                events,
                complete,
            } => {
                assert_eq!(
                    (session, window_from_seq, last_seq, complete),
                    (visible.clone(), visible_head - 2, visible_head, true)
                );
                assert_range(&events, visible_head - 3, visible_head);
                saw_visible = true;
            }
            ServerMsg::Events {
                session,
                events: page,
            } if session == id => events.extend(page),
            ServerMsg::Subscribed {
                session, last_seq, ..
            } if session == id => {
                assert!(
                    saw_pong && saw_reply && saw_visible,
                    "a full background replay blocked control traffic"
                );
                assert_eq!(last_seq, head);
                assert_range(&events, 1, head);
                break;
            }
            ServerMsg::Error { message, .. } => panic!("{message}"),
            _ => {}
        }
    }
    drop(phone);
    server.stop().await;
}

#[tokio::test]
async fn phone_replays_exactly_once_during_lag_and_after_restart() {
    let home = tempfile::tempdir().unwrap();
    let db = Paths::in_dir(home.path()).db;
    let server = Server::open(&db);
    let id = server.daemon.set_sharing(&native("replay"), true).unwrap();
    let mut phone = server.connect().await;
    phone.hello().await;
    let first = append(&server.daemon, "replay", 5);
    phone.subscribe(&id, 0).await;
    let (events, head, _) = phone.backfill(&id).await;
    assert_eq!(head, first);
    assert_range(&events, 0, first);
    drop(phone);

    let snapshot = append(&server.daemon, "replay", 520);
    let mut phone = server.connect().await;
    phone.hello().await;
    phone.subscribe(&id, first).await;
    // A coalesced summary from the appends above may arrive first.
    let mut events = loop {
        match phone.recv().await {
            ServerMsg::SessionUpdated { .. } => continue,
            ServerMsg::Events { events, .. } => break events,
            other => panic!("expected the first history page, got {other:?}"),
        }
    };
    // This batch exceeds the daemon's broadcast buffer while the server is
    // blocked writing the rest of the snapshot into the small duplex stream.
    let live = append(&server.daemon, "replay", 1050);
    let (remaining, head, _) = phone.backfill(&id).await;
    assert_eq!(head, snapshot);
    events.extend(remaining);
    assert_range(&events, first, snapshot);
    let mut last = snapshot;
    while last < live {
        let incoming = match phone.recv().await {
            ServerMsg::Events { events, .. } => events,
            ServerMsg::Event { event } => vec![event],
            _ => continue,
        };
        assert_range(&incoming, last, incoming.last().unwrap().seq);
        last = incoming.last().unwrap().seq;
    }
    assert_eq!(last, live);
    // A live marker also checks the transition out of lag recovery.
    let marker = append(&server.daemon, "replay", 1);
    loop {
        match phone.recv().await {
            ServerMsg::Event { event } => {
                assert_eq!(event.seq, marker);
                break;
            }
            ServerMsg::Events { events, .. } => {
                assert_range(&events, live, marker);
                break;
            }
            _ => {}
        }
    }
    // Model a writer that committed and was preempted before publishing.
    // The following live event must fill that gap from the store first.
    let mut store = Store::open(&db).unwrap();
    let unpublished = store
        .append(
            &id,
            EventSource::Daemon,
            EventKind::Notice {
                level: Level::Info,
                text: "committed before publishing".into(),
            },
            now_ms(),
        )
        .unwrap();
    drop(store);
    let next = append(&server.daemon, "replay", 1);
    let mut last = marker;
    while last < next {
        let events = match phone.recv().await {
            ServerMsg::Events { events, .. } => events,
            ServerMsg::Event { event } => vec![event],
            _ => continue,
        };
        assert_range(&events, last, events.last().unwrap().seq);
        if last == marker {
            assert_eq!(events[0], unpublished);
        }
        last = events.last().unwrap().seq;
    }
    drop(phone);
    let before_restart = append(&server.daemon, "replay", 3);
    server.stop().await;

    let server = Server::open(&db);
    let after_restart = append(&server.daemon, "replay", 4);
    assert_eq!(after_restart, before_restart + 4);
    let mut phone = server.connect().await;
    phone.hello().await;
    phone.subscribe(&id, next).await;
    let (events, head, _) = phone.backfill(&id).await;
    assert_eq!(head, after_restart);
    assert_range(&events, next, after_restart);
    drop(phone);
    server.stop().await;
}

fn hook((event, mut payload): (String, Value)) -> RawHook {
    payload.as_object_mut().unwrap().remove("transcript_path");
    RawHook {
        agent: AgentKind::Claude,
        event,
        payload,
        launched_by_styr: false,
        agent_pid: None,
        launch_id: None,
        agent_version: None,
        hook_timeout_secs: None,
    }
}

async fn share(server: &Server, name: &str, cwd: &Path) -> (ClaudeScript, SessionId) {
    let mut script = ClaudeScript::new(name, cwd.to_str().unwrap());
    server.daemon.handle_hook(hook(script.start())).await;
    server
        .daemon
        .handle_hook(hook(script.prompt("/styr")))
        .await;
    let id = server.daemon.session_view(&native(name)).unwrap().id;
    (script, id)
}

fn review_git(cwd: &Path, args: &[&str]) -> String {
    let result = std::process::Command::new("git")
        .current_dir(cwd)
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.test",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    String::from_utf8(result.stdout).unwrap().trim().to_owned()
}

async fn review_changes(
    phone: &mut Phone,
    session: &SessionId,
    review: bool,
    mark: Option<&str>,
) -> (String, Option<styr_core::phone::ChangesReview>) {
    let mut msg = json!({"type": "get_changes", "session": session});
    if review {
        msg["review"] = json!(true);
    }
    if let Some(mark) = mark {
        msg["mark_reviewed"] = json!(mark);
    }
    phone.send(msg).await;
    loop {
        match phone.recv().await {
            ServerMsg::Changes {
                session: sid,
                diff,
                review,
                ..
            } if &sid == session => {
                return (diff, review);
            }
            ServerMsg::Error { message, .. } => panic!("{message}"),
            _ => {}
        }
    }
}

#[tokio::test]
async fn changes_review_persists_exact_worktree_hunks_per_device_and_session() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("db");
    let server = Server::open(&db);
    Store::open(&db)
        .unwrap()
        .insert_device(
            "second-phone",
            "Second phone",
            &auth::hash_secret(SECRET),
            now_ms(),
        )
        .unwrap();
    let main = dir.path().join("main");
    let worktree = dir.path().join("worktree");
    std::fs::create_dir(&main).unwrap();
    review_git(&main, &["init", "-q", "-b", "main"]);
    let original: String = (1..=30).map(|i| format!("line {i}\n")).collect();
    std::fs::write(main.join("app.txt"), &original).unwrap();
    std::fs::write(
        main.join("old-name.txt"),
        "a completely distinct line to rename\n",
    )
    .unwrap();
    std::fs::write(main.join("remove.txt"), "this file will be deleted\n").unwrap();
    std::fs::write(main.join(".gitignore"), "ignored.txt\n").unwrap();
    review_git(&main, &["add", "-A"]);
    review_git(&main, &["commit", "-qm", "Initial"]);
    review_git(
        &main,
        &[
            "worktree",
            "add",
            "-qb",
            "phone-review",
            worktree.to_str().unwrap(),
        ],
    );
    let head = review_git(&worktree, &["rev-parse", "HEAD"]);
    let index = review_git(
        &worktree,
        &["rev-parse", "--path-format=absolute", "--git-path", "index"],
    );
    let (_, session) = share(&server, "changes-review", &worktree).await;
    let reviewed = original.replace("line 2\n", "reviewed edit\n");
    std::fs::write(worktree.join("app.txt"), &reviewed).unwrap();
    review_git(&worktree, &["add", "app.txt"]);
    std::fs::write(worktree.join("notes.txt"), "reviewed note\n").unwrap();
    std::fs::write(worktree.join("ignored.txt"), "ignored and never captured\n").unwrap();
    let index_before = std::fs::read(&index).unwrap();
    let objects_before = review_git(&main, &["count-objects", "-v"]);

    let mut phone = server.connect().await;
    phone.hello().await;
    let (legacy, old) = review_changes(&mut phone, &session, false, None).await;
    assert!(old.is_none());
    let (full, first) = review_changes(&mut phone, &session, true, None).await;
    assert_eq!(full, legacy);
    let first = first.unwrap();
    assert!(first.since.is_none());
    assert!(first.snapshot.is_none());
    assert_eq!(review_git(&main, &["count-objects", "-v"]), objects_before);
    let (_, prepared) = review_changes(&mut phone, &session, true, Some("")).await;
    let prepared = prepared.unwrap();
    assert!(prepared.since.is_none());
    assert!(prepared.snapshot.is_some());
    assert_eq!(review_git(&main, &["count-objects", "-v"]), objects_before);
    let (_, saved) = review_changes(&mut phone, &session, true, prepared.snapshot.as_deref()).await;
    let saved = saved.unwrap().since.unwrap();
    assert_eq!(saved.commit.as_deref(), Some(head.as_str()));
    assert_eq!(saved.diff, "");
    assert_eq!(std::fs::read(index).unwrap(), index_before);
    let ignored = review_git(&worktree, &["hash-object", "ignored.txt"]);
    let all_objects = review_git(
        &main,
        &[
            "cat-file",
            "--batch-all-objects",
            "--batch-check=%(objectname)",
        ],
    );
    assert!(!all_objects.lines().any(|id| id == ignored));

    std::fs::write(
        worktree.join("app.txt"),
        reviewed.replace("line 26\n", "committed later\n"),
    )
    .unwrap();
    review_git(&worktree, &["add", "app.txt"]);
    review_git(&worktree, &["commit", "-qm", "Later edit"]);
    std::fs::rename(worktree.join("old-name.txt"), worktree.join("new-name.txt")).unwrap();
    std::fs::remove_file(worktree.join("remove.txt")).unwrap();
    std::fs::write(worktree.join("notes.txt"), "revised note\n").unwrap();
    let (_, rejected) =
        review_changes(&mut phone, &session, true, prepared.snapshot.as_deref()).await;
    let rejected = rejected.unwrap();
    assert!(rejected.error.unwrap().contains("folder changed"));
    assert_eq!(rejected.since.unwrap().at_ms, saved.at_ms);
    review_git(
        &main,
        &["update-ref", "refs/styrman/reviews/orphan", "HEAD^{tree}"],
    );
    drop(phone);
    server.stop().await;

    let server = Server::open(&db);
    assert!(review_git(&main, &["for-each-ref", "refs/styrman/reviews/orphan"]).is_empty());
    let mut phone = server.connect().await;
    phone.hello().await;
    let (full, after) = review_changes(&mut phone, &session, true, None).await;
    assert!(!full.contains("app.txt"), "{full}");
    let after = after.unwrap();
    let since = after.since.unwrap();
    assert_eq!(since.at_ms, saved.at_ms);
    assert_eq!(since.commit.as_deref(), Some(head.as_str()));
    assert!(
        since.diff.contains("-line 26\n+committed later\n"),
        "{}",
        since.diff
    );
    assert!(
        since.diff.contains("-reviewed note\n+revised note\n"),
        "{}",
        since.diff
    );
    assert!(!since.diff.contains("reviewed edit"), "{}", since.diff);
    assert!(
        since
            .diff
            .contains("rename from old-name.txt\nrename to new-name.txt")
    );
    assert!(
        since
            .diff
            .contains("diff --git a/remove.txt b/remove.txt\ndeleted file mode")
    );
    assert!(!since.diff.contains("ignored.txt"));
    assert!(review_git(&main, &["status", "--short"]).is_empty());

    let (_, other_session) = share(&server, "changes-review-other", &worktree).await;
    let (_, other) = review_changes(&mut phone, &other_session, true, None).await;
    assert!(other.unwrap().since.is_none());
    let mut second = server.connect_device("second-phone", false, false).await;
    second.hello().await;
    let (_, other) = review_changes(&mut second, &session, true, None).await;
    assert!(other.unwrap().since.is_none());
    let (_, updated) = review_changes(&mut phone, &session, true, after.snapshot.as_deref()).await;
    assert_eq!(updated.unwrap().since.unwrap().diff, "");
    assert_eq!(
        review_git(
            &worktree,
            &[
                "for-each-ref",
                "--format=%(refname)",
                "refs/styrman/reviews"
            ]
        )
        .lines()
        .count(),
        1
    );
    let (_, prepared) = review_changes(&mut second, &other_session, true, Some("")).await;
    let (_, marked) = review_changes(
        &mut second,
        &other_session,
        true,
        prepared.unwrap().snapshot.as_deref(),
    )
    .await;
    assert!(marked.unwrap().since.is_some());
    assert!(server.daemon.forget_session(&other_session).unwrap());
    assert_eq!(
        review_git(&main, &["for-each-ref", "refs/styrman/reviews"])
            .lines()
            .count(),
        1
    );
    review_git(
        &main,
        &["worktree", "remove", "--force", worktree.to_str().unwrap()],
    );
    assert_eq!(
        server
            .daemon
            .handle_as_test_owner(Request::RevokeDevice { id: DEVICE.into() })
            .await,
        Response::Ok
    );
    assert!(review_git(&main, &["for-each-ref", "refs/styrman/reviews"]).is_empty());
    drop(phone);
    drop(second);
    server.stop().await;
}

#[tokio::test]
async fn changes_review_rejects_team_members_who_can_read_the_session() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("db");
    let server = Server::open(&db);
    let repo = workload_repo(dir.path(), "team-review", "true");
    let (_, session) = share(&server, "team-review", &repo).await;
    let mut owner = server.connect().await;
    owner.hello().await;
    let (_, prepared) = review_changes(&mut owner, &session, true, Some("")).await;
    let stamp = prepared.unwrap().snapshot.unwrap();
    drop(owner);
    review_team_member(&server, &db, &repo).await;
    let mut phone = server.connect().await;
    phone.hello().await;
    let (_, review) = review_changes(&mut phone, &session, true, None).await;
    assert!(review.is_none());
    phone
        .send(json!({"type": "get_changes", "session": session, "mark_reviewed": stamp}))
        .await;
    loop {
        if let ServerMsg::Error { message, .. } = phone.recv().await {
            assert!(
                message.contains("Only the owner can mark changes reviewed"),
                "{message}"
            );
            break;
        }
    }
    assert!(review_git(&repo, &["for-each-ref", "refs/styrman/reviews"]).is_empty());
    drop(phone);
    server.stop().await;
}

#[tokio::test]
async fn identical_check_failures_share_a_key_across_worktrees() {
    use styr_core::checks::ChecksState;

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("db");
    let server = Server::open(&db);
    server
        .daemon
        .use_workload_test_runner(|_, _, _| panic!("no agent needed for checks"));
    let main = workload_repo(dir.path(), "grouped-checks", "cat diagnostic; exit 1");
    let second = dir.path().join("second");
    let third = dir.path().join("third");
    for (branch, tree) in [("second", &second), ("third", &third)] {
        review_git(
            &main,
            &["worktree", "add", "-qb", branch, tree.to_str().unwrap()],
        );
    }

    let mut cases = Vec::new();
    for (branch, tree, diagnostic) in [
        (
            "main",
            &main,
            "\x1b[31merror[E0308]: mismatched types (2ms)\x1b[0m\n  --> src/lib.rs:5:4",
        ),
        (
            "second",
            &second,
            "error[E0308]: mismatched types (1.2s)\n  --> src/lib.rs:19:2",
        ),
        (
            "third",
            &third,
            "error[E0308]: mismatched types (2ms)\n  --> src/other.rs:5:4",
        ),
    ] {
        std::fs::write(tree.join("diagnostic"), format!("{diagnostic}\n")).unwrap();
        let (_, session) = share(&server, branch, tree).await;
        cases.push((branch, session));
    }

    let owned = cases[0].1.clone();
    let mut phone = server.connect().await;
    phone.hello().await;
    let mut failures = Vec::new();
    for (branch, id) in cases {
        server.daemon.checks_rerun(&id).unwrap();
        let brief = timeout(Duration::from_secs(10), async {
            loop {
                if let ServerMsg::SessionUpdated { session } = phone.recv().await
                    && session.id == id
                    && let Some(brief) = session.checks
                    && brief.state != ChecksState::Running
                {
                    assert!(session.viewer_owns_session);
                    break brief;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(brief.state, ChecksState::Failed);
        let saved = server.daemon.checks_output(&id, &brief.run).await.unwrap();
        assert_eq!(saved.brief, brief);
        let failure = brief.failure.unwrap();
        assert_eq!(failure.branch.as_deref(), Some(branch));
        assert_eq!(failure.command.as_deref(), Some("cat diagnostic; exit 1"));
        assert!(failure.finished_ms.is_some());
        failures.push(failure);
    }
    assert_eq!(failures[0].key, failures[1].key);
    assert_ne!(failures[0].key, failures[2].key);
    assert_eq!(
        failures[0].diagnostic,
        "error[E0308]: mismatched types (2ms)\n--> src/lib.rs"
    );
    drop(phone);

    review_team_member(&server, &db, dir.path()).await;
    Store::open(&db)
        .unwrap()
        .set_session_started_by(&owned, Some("member"))
        .unwrap();
    let mut phone = server.connect().await;
    assert!(matches!(phone.recv().await, ServerMsg::Hello { .. }));
    let ServerMsg::Sessions { sessions } = phone.recv().await else {
        panic!("expected session list");
    };
    assert_eq!(sessions.len(), 3);
    for session in sessions {
        assert_eq!(session.viewer_owns_session, session.id == owned);
    }
    drop(phone);
    server.stop().await;
}

#[tokio::test]
async fn changes_review_flags_checks_until_the_current_tree_is_checked() {
    use styr_core::checks::{ChecksFreshness, ChecksRun, ChecksState};

    async fn run_checks(server: &Server, session: &SessionId, expected: ChecksState) -> ChecksRun {
        let latest = || server.daemon.summary(session).unwrap().unwrap().checks;
        let previous = latest().map(|run| run.run);
        server.daemon.checks_rerun(session).unwrap();
        let brief = timeout(Duration::from_secs(10), async {
            loop {
                if let Some(run) = latest()
                    && Some(&run.run) != previous.as_ref()
                    && run.state != ChecksState::Running
                {
                    break run;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(brief.state, expected);
        let run = server
            .daemon
            .checks_output(session, &brief.run)
            .await
            .unwrap();
        assert_eq!(run.freshness, Some(ChecksFreshness::Matches));
        run
    }

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("db");
    let server = Server::open(&db);
    server
        .daemon
        .use_workload_test_runner(|_, _, _| panic!("no agent needed for checks"));
    let repo = workload_repo(dir.path(), "review-checks", "test ! -e fail");
    let (_, session) = share(&server, "review-checks", &repo).await;
    let (_, other) = share(&server, "review-checks-other-session", &repo).await;
    let mut phone = server.connect().await;
    phone.hello().await;
    let (_, before) = review_changes(&mut phone, &session, true, Some("")).await;
    assert!(before.as_ref().unwrap().snapshot.is_some());
    assert!(!before.as_ref().unwrap().checks_stale);
    let (_, saved) = review_changes(
        &mut phone,
        &session,
        true,
        before.unwrap().snapshot.as_deref(),
    )
    .await;
    assert!(saved.unwrap().since.is_some());
    let checked = run_checks(&server, &session, ChecksState::Passed).await;
    let (_, fresh) = review_changes(&mut phone, &session, true, None).await;
    assert!(!fresh.unwrap().checks_stale);

    std::fs::write(repo.join("new.txt"), "edited after checks\n").unwrap();
    run_checks(&server, &other, ChecksState::Passed).await;
    let mut cancelled = checked;
    cancelled.brief.run = "cancelled-fixture".into();
    cancelled.brief.state = ChecksState::Error;
    cancelled.brief.summary = "Checks were cancelled".into();
    cancelled.brief.started_ms = now_ms();
    Store::open(&db)
        .unwrap()
        .save_checks_run(&cancelled, None, None)
        .unwrap();
    let objects_before = review_git(&repo, &["count-objects", "-v"]);
    let (_, stale) = review_changes(&mut phone, &session, true, None).await;
    let stale = stale.unwrap();
    assert!(stale.checks_stale);
    assert!(stale.since.unwrap().diff.contains("+edited after checks"));
    assert_eq!(review_git(&repo, &["count-objects", "-v"]), objects_before);
    std::fs::write(repo.join("fail"), "").unwrap();
    run_checks(&server, &session, ChecksState::Failed).await;
    let (_, fresh) = review_changes(&mut phone, &session, true, None).await;
    assert!(!fresh.unwrap().checks_stale);
    drop(phone);
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_goal_edits_queue_in_revision_order_and_retries_are_idempotent() {
    async fn save(phone: &mut Phone, lead: &SessionId, member: &SessionId, text: &str) {
        phone
            .send(json!({
                "type": "set_brief", "session": lead, "text": text, "send_to": [member, member]
            }))
            .await;
        loop {
            match phone.recv().await {
                ServerMsg::Briefs { briefs }
                    if briefs.iter().any(|b| &b.session == lead && b.text == text) =>
                {
                    return;
                }
                ServerMsg::Error { message, .. } => panic!("{message}"),
                _ => {}
            }
        }
    }

    let home = tempfile::tempdir().unwrap();
    let db = Paths::in_dir(home.path()).db;
    let server = Server::open(&db);
    Store::open(&db)
        .unwrap()
        .insert_device(
            "goal-editor",
            "Other editor",
            &auth::hash_secret(SECRET),
            now_ms(),
        )
        .unwrap();
    let (_, lead) = share(&server, "goal-lead", home.path()).await;
    let (_, member) = share(&server, "goal-member", home.path()).await;
    let mut first = server.connect().await;
    let mut second = server.connect_device("goal-editor", false, false).await;
    first.hello().await;
    second.hello().await;
    save(&mut first, &lead, &member, "Original goal").await;
    let send =
        |text| json!({"type":"set_brief", "session":lead, "text":text, "send_to":[member, member]});
    tokio::join!(
        first.send(send("First edit")),
        second.send(send("Second edit"))
    );
    loop {
        if let ServerMsg::Briefs { briefs } = first.recv().await
            && briefs
                .iter()
                .any(|b| b.session == lead && b.sent.get(&member) == Some(&3))
        {
            break;
        }
    }

    let db = rusqlite::Connection::open(db).unwrap();
    let queued = || {
        db.prepare("SELECT text, prompt_id FROM queued_prompts WHERE session = ?1 ORDER BY pos")
            .unwrap()
            .query_map([member.as_str()], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    };
    let original = queued();
    assert_eq!(original.len(), 3);
    for (index, (text, id)) in original.iter().enumerate() {
        let rev = index + 1;
        assert!(text.contains(&format!("revision {rev}")), "{original:?}");
        let parts = serde_json::to_string(&(&lead, &member, rev)).unwrap();
        assert_eq!(id.as_deref(), Some(format!("goal-brief:{parts}").as_str()));
    }

    // Older daemons could enqueue before committing the sent marker.
    db.execute("DELETE FROM brief_sent WHERE session = ?1", [lead.as_str()])
        .unwrap();
    let latest: String = db
        .query_row(
            "SELECT text FROM briefs WHERE session = ?1",
            [lead.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    second.send(send(&latest)).await;
    timeout(Duration::from_secs(3), async {
        while db
            .query_row(
                "SELECT rev FROM brief_sent WHERE session = ?1",
                [lead.as_str()],
                |r| r.get::<_, u32>(0),
            )
            .ok()
            != Some(3)
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(queued(), original);
    let sent: i64 = db
        .query_row(
            "SELECT rev FROM brief_sent WHERE session = ?1",
            [lead.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(sent, 3);
    let (_, new_member) = share(&server, "goal-new-member", home.path()).await;
    second.send(json!({
        "type":"set_brief", "session":lead, "revision":1, "text":"Original goal", "send_to":[new_member]
    })).await;
    loop {
        if let ServerMsg::Error { message, .. } = second.recv().await {
            assert!(message.contains("goal changed"), "{message}");
            break;
        }
    }
    assert_eq!(
        db.query_row(
            "SELECT rev FROM briefs WHERE session = ?1",
            [lead.as_str()],
            |r| r.get::<_, u32>(0)
        )
        .unwrap(),
        3
    );

    drop(first);
    drop(second);
    server.stop().await;
}

#[tokio::test]
async fn goal_budget_on_the_phone_defaults_persists_and_can_be_cleared() {
    use styr_core::phone::GoalBudget;
    use styrd::policy::{Mode, Role};

    async fn budget(phone: &mut Phone, lead: &SessionId) -> GoalBudget {
        loop {
            match phone.recv().await {
                ServerMsg::Briefs { briefs } => {
                    if let Some(brief) = briefs.into_iter().find(|brief| &brief.session == lead) {
                        assert_eq!(brief.text, "Ship it");
                        assert_eq!(brief.rev, 1);
                        return brief.goal_budget.unwrap();
                    }
                }
                ServerMsg::Error { message, .. } => panic!("{message}"),
                _ => {}
            }
        }
    }

    let home = tempfile::tempdir().unwrap();
    let db = Paths::in_dir(home.path()).db;
    let server = Server::open(&db);
    let (_, lead) = share(&server, "goal-budget-lead", home.path()).await;
    let mut phone = server.connect().await;
    phone.hello().await;
    phone
        .send(json!({"type":"set_brief", "session":lead, "text":"Ship it"}))
        .await;
    assert_eq!(
        budget(&mut phone, &lead).await,
        GoalBudget {
            limit_cents: None,
            reserve_percent: 20
        }
    );
    phone
        .send(json!({"type":"set_goal_budget", "session":lead, "limit_cents":500}))
        .await;
    assert_eq!(
        budget(&mut phone, &lead).await,
        GoalBudget {
            limit_cents: Some(500),
            reserve_percent: 20
        }
    );
    phone.send(json!({"type":"set_goal_budget", "session":lead, "limit_cents":500, "reserve_percent":35})).await;
    assert_eq!(budget(&mut phone, &lead).await.reserve_percent, 35);
    drop(phone);
    server.stop().await;

    let server = Server::open(&db);
    let mut store = Store::open(&db).unwrap();
    for (device, role) in [(DEVICE, Role::Owner), ("budget-approver", Role::Approver)] {
        store.add_person(device, device, role, now_ms()).unwrap();
        if device != DEVICE {
            store
                .insert_device(device, device, &auth::hash_secret(SECRET), now_ms())
                .unwrap();
        }
        store.link_device_to_person(device, Some(device)).unwrap();
    }
    store.set_team_mode(Mode::Team).unwrap();
    drop(store);
    let mut phone = server.connect().await;
    phone.hello().await;
    phone.send(json!({"type":"get_briefs"})).await;
    assert_eq!(
        budget(&mut phone, &lead).await,
        GoalBudget {
            limit_cents: Some(500),
            reserve_percent: 35
        }
    );
    let mut approver = server.connect_device("budget-approver", false, false).await;
    approver.hello().await;
    approver
        .send(json!({"type":"set_goal_budget", "session":lead}))
        .await;
    loop {
        if let ServerMsg::Error { message, .. } = approver.recv().await {
            assert!(message.contains("only an owner"));
            break;
        }
    }
    drop(approver);
    phone
        .send(json!({"type":"set_goal_budget", "session":lead}))
        .await;
    assert_eq!(
        budget(&mut phone, &lead).await,
        GoalBudget {
            limit_cents: None,
            reserve_percent: 35
        }
    );
    drop(phone);
    server.stop().await;
}

#[tokio::test]
async fn the_auto_handoff_default_is_the_owners_to_change_and_reported_with_edit_rights() {
    use styrd::policy::{Mode, Role};

    async fn default_msg(phone: &mut Phone) -> (bool, bool) {
        loop {
            match phone.recv().await {
                ServerMsg::AutoFreshDefault { enabled, can_edit, .. } => return (enabled, can_edit),
                ServerMsg::Error { message, .. } => panic!("{message}"),
                _ => {}
            }
        }
    }

    let home = tempfile::tempdir().unwrap();
    let db = Paths::in_dir(home.path()).db;
    let server = Server::open(&db);
    let mut store = Store::open(&db).unwrap();
    for (device, role) in [(DEVICE, Role::Owner), ("fresh-approver", Role::Approver)] {
        store.add_person(device, device, role, now_ms()).unwrap();
        if device != DEVICE {
            store
                .insert_device(device, device, &auth::hash_secret(SECRET), now_ms())
                .unwrap();
        }
        store.link_device_to_person(device, Some(device)).unwrap();
    }
    store.set_team_mode(Mode::Team).unwrap();
    drop(store);
    let mut owner = server.connect().await;
    owner.hello().await;
    owner.send(json!({"type":"get_auto_fresh_default"})).await;
    assert_eq!(default_msg(&mut owner).await, (false, true));
    owner
        .send(json!({"type":"set_auto_fresh_default","enabled":true}))
        .await;
    assert_eq!(default_msg(&mut owner).await, (true, true));

    let mut approver = server.connect_device("fresh-approver", false, false).await;
    approver.hello().await;
    approver
        .send(json!({"type":"set_auto_fresh_default","enabled":false}))
        .await;
    loop {
        if let ServerMsg::Error { message, .. } = approver.recv().await {
            assert!(message.contains("only an owner"), "{message}");
            break;
        }
    }
    approver.send(json!({"type":"get_auto_fresh_default"})).await;
    assert_eq!(default_msg(&mut approver).await, (true, false));
    drop((owner, approver));
    server.stop().await;
}

#[tokio::test]
async fn goal_adoption_tracks_the_crew_and_resends_only_to_the_lagging_helper() {
    use styr_core::phone::Brief;
    use styrd::terminals::TerminalAction;

    async fn brief_matching(phone: &mut Phone, ready: impl Fn(&Brief) -> bool) -> Brief {
        loop {
            match phone.recv().await {
                ServerMsg::Briefs { briefs } => {
                    if let Some(brief) = briefs.into_iter().find(&ready) {
                        return brief;
                    }
                }
                ServerMsg::Error { message, .. } => panic!("{message}"),
                _ => {}
            }
        }
    }

    async fn pick_up(server: &Server, script: &mut ClaudeScript, rev: u32) -> String {
        let mut wait = hook(script.stop(""));
        wait.event = "StopWait".into();
        let exit = timeout(Duration::from_secs(2), server.daemon.handle_hook(wait))
            .await
            .unwrap()
            .exit
            .unwrap();
        assert!(exit.stderr.contains(&format!("revision {rev}")));
        server
            .daemon
            .handle_hook(hook(
                script.prompt(&ClaudeScript::rewake_prompt(&exit.stderr)),
            ))
            .await;
        exit.stderr
    }

    let home = tempfile::tempdir().unwrap();
    let paths = Paths::in_dir(home.path());
    let server = Server::open(&paths.db);
    let (mut lead_script, lead) = share(&server, "adoption-lead", home.path()).await;
    let (mut helper_script, helper) = share(&server, "adoption-helper", home.path()).await;
    let (mut lagging_script, lagging) = share(&server, "adoption-lagging", home.path()).await;
    let mut store = Store::open(&paths.db).unwrap();
    for member in [&helper, &lagging] {
        store
            .set_meta(&format!("helper_of.{member}"), lead.as_str())
            .unwrap();
    }
    let mut phone = server.connect().await;
    phone.hello().await;
    let original = "Keep the logs\nShip to one machine";
    let updated = "Keep the logs\nShip to both machines";
    phone
        .send(json!({
            "type":"set_brief", "session":lead, "text":original, "send_to":[lead, helper, lagging]
        }))
        .await;
    let first = brief_matching(&mut phone, |b| b.rev == 1 && b.sent.len() == 3).await;
    assert!(first.adoption.unwrap().picked_up.is_empty());
    for script in [&mut lead_script, &mut helper_script, &mut lagging_script] {
        pick_up(&server, script, 1).await;
        server
            .daemon
            .handle_hook(hook(script.stop("I saw revision one")))
            .await;
    }
    let first = brief_matching(&mut phone, |b| {
        b.adoption.as_ref().unwrap().answered.len() == 3
    })
    .await;
    assert_eq!(
        first.adoption.as_ref().unwrap().picked_up,
        first.adoption.as_ref().unwrap().answered
    );

    let wrapped = |mut hook: RawHook| {
        hook.launch_id = Some("adoption-wrapper".into());
        hook.launched_by_styr = true;
        hook
    };
    server
        .daemon
        .handle_hook(wrapped(hook(lagging_script.start())))
        .await;
    server
        .daemon
        .handle_hook(wrapped(hook(
            lagging_script.prompt("Still working on the old goal"),
        )))
        .await;
    let daemon = server.daemon.clone();
    let terminal = daemon.attach_terminal("adoption-wrapper", false);
    tokio::pin!(terminal);
    assert!(futures_util::poll!(&mut terminal).is_pending());

    phone.send(json!({
        "type":"set_brief", "session":lead, "revision":1, "text":updated, "send_to":[lead, helper]
    })).await;
    let second = brief_matching(&mut phone, |b| {
        b.rev == 2 && b.sent.get(&helper) == Some(&2)
    })
    .await;
    assert_eq!(second.sent.get(&lagging), Some(&1));
    assert_eq!(
        second
            .adoption
            .unwrap()
            .previous_text
            .get("1")
            .map(String::as_str),
        Some(original)
    );
    pick_up(&server, &mut lead_script, 2).await;
    daemon
        .send_prompt(&helper, "A second prompt in the batch", DEVICE.into(), None)
        .unwrap();
    let late_stop = hook(helper_script.stop("A late answer from the previous turn"));
    let batch = pick_up(&server, &mut helper_script, 2).await;
    assert!(batch.contains("A second prompt in the batch"));
    daemon.handle_hook(late_stop).await;
    server
        .daemon
        .handle_hook(hook(lead_script.stop("I saw revision two")))
        .await;
    let second = brief_matching(&mut phone, |b| {
        b.adoption.as_ref().unwrap().answered.get(&lead) == Some(&2)
    })
    .await;
    let adoption = second.adoption.unwrap();
    assert_eq!(adoption.picked_up.get(&helper), Some(&2));
    assert_eq!(adoption.answered.get(&helper), Some(&1));
    assert_eq!(adoption.picked_up.get(&lagging), Some(&1));
    assert_eq!(adoption.answered.get(&lagging), Some(&1));
    daemon
        .handle_hook(hook(helper_script.stop("The final reply to the batch")))
        .await;
    brief_matching(&mut phone, |b| {
        b.adoption.as_ref().unwrap().answered.get(&helper) == Some(&2)
    })
    .await;

    phone
        .send(json!({"type":"resend_brief", "session":lead}))
        .await;
    let result = brief_resend_result(&mut phone, &lead).await;
    assert_eq!(result.queued, 1);
    assert_eq!(result.waiting, 1);
    assert!(result.skipped.is_empty());
    phone.send(json!({"type":"get_briefs"})).await;
    let queued = brief_matching(&mut phone, |b| b.sent.get(&lagging) == Some(&2)).await;
    assert_eq!(queued.adoption.unwrap().picked_up.get(&lagging), Some(&1));
    assert!(
        futures_util::poll!(&mut terminal).is_pending(),
        "working helper must receive no terminal input"
    );
    let db = rusqlite::Connection::open(&paths.db).unwrap();
    let waiting: Vec<String> = db
        .prepare("SELECT session FROM queued_prompts WHERE batch IS NULL")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(waiting, [lagging.as_str()]);

    // The queued resend must never take the place of the user's own message.
    daemon
        .send_prompt(
            &lagging,
            "User message while the agent is working",
            DEVICE.into(),
            None,
        )
        .unwrap();
    let Some(TerminalAction::Type(typed)) = timeout(Duration::from_secs(2), &mut terminal)
        .await
        .unwrap()
    else {
        panic!("the user's message should overtake the resend");
    };
    assert_eq!(typed, "User message while the agent is working");
    let next_terminal = daemon.attach_terminal("adoption-wrapper", false);
    tokio::pin!(next_terminal);
    assert!(futures_util::poll!(&mut next_terminal).is_pending());
    server
        .daemon
        .handle_hook(wrapped(hook(
            lagging_script.stop("Finished the earlier turn"),
        )))
        .await;
    let Some(TerminalAction::Type(text)) = timeout(Duration::from_secs(2), &mut next_terminal)
        .await
        .unwrap()
    else {
        panic!("resend should reach the idle helper");
    };
    assert!(text.contains(updated));
    server
        .daemon
        .handle_hook(wrapped(hook(lagging_script.prompt(&text))))
        .await;
    let picked_up = brief_matching(&mut phone, |b| {
        b.adoption.as_ref().unwrap().picked_up.get(&lagging) == Some(&2)
    })
    .await;
    assert_eq!(picked_up.adoption.unwrap().answered.get(&lagging), Some(&1));
    server
        .daemon
        .handle_hook(wrapped(hook(lagging_script.stop("I saw the resent goal"))))
        .await;
    let answered = brief_matching(&mut phone, |b| {
        b.adoption.as_ref().unwrap().answered.get(&lagging) == Some(&2)
    })
    .await;
    assert_eq!(
        Store::open(&paths.db).unwrap().briefs().unwrap(),
        [answered]
    );
    drop(phone);
    server.stop().await;
}

#[tokio::test]
async fn the_owner_allows_and_revokes_a_goal_permit_from_the_phone() {
    use styr_core::phone::GoalPermitState;
    use styrd::policy::{Mode, Role};

    async fn permit_or_error(
        phone: &mut Phone,
        wanted: GoalPermitState,
    ) -> Result<styr_core::phone::GoalPermit, String> {
        loop {
            match phone.recv().await {
                ServerMsg::Briefs { briefs } => {
                    if let Some(permit) = briefs.into_iter().find_map(|b| b.permit)
                        && permit.state == wanted
                    {
                        return Ok(permit);
                    }
                }
                ServerMsg::Error { message, .. } => return Err(message),
                _ => {}
            }
        }
    }

    let home = tempfile::tempdir().unwrap();
    let db = Paths::in_dir(home.path()).db;
    let server = Server::open(&db);
    let (_, lead) = share(&server, "permit-lead", home.path()).await;
    let mut phone = server.connect().await;
    phone.hello().await;
    phone
        .send(json!({"type":"set_brief", "session":lead, "text":"Ship it"}))
        .await;
    while !matches!(phone.recv().await, ServerMsg::Briefs { briefs } if !briefs.is_empty()) {}
    // As the lead's `styr goal permit` leaves it (tests/repos.rs).
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute(
            "INSERT INTO goal_permits (session, id, rev, checks, state, proposed_ms)
             VALUES (?1, 'P1', 1, '[\"cargo test\"]', 'proposed', 1)",
            [lead.as_str()],
        )
        .unwrap();
    let answer = |permit: &str, allow: bool| json!({"type":"set_goal_permit", "session":lead, "permit":permit, "allow":allow});

    phone.send(answer("P0", true)).await;
    let error = permit_or_error(&mut phone, GoalPermitState::Granted).await;
    assert!(error.unwrap_err().contains("The permit changed"));
    phone.send(answer("P1", true)).await;
    let granted = permit_or_error(&mut phone, GoalPermitState::Granted)
        .await
        .unwrap();
    assert_eq!(granted.checks, ["cargo test"]);
    drop(phone);
    server.stop().await;

    // It's kept over a restart; in a team only an owner may touch it.
    let server = Server::open(&db);
    let mut store = Store::open(&db).unwrap();
    for (device, role) in [(DEVICE, Role::Owner), ("permit-approver", Role::Approver)] {
        store.add_person(device, device, role, now_ms()).unwrap();
        if device != DEVICE {
            store
                .insert_device(device, device, &auth::hash_secret(SECRET), now_ms())
                .unwrap();
        }
        store.link_device_to_person(device, Some(device)).unwrap();
    }
    store.set_team_mode(Mode::Team).unwrap();
    drop(store);
    let mut approver = server.connect_device("permit-approver", false, false).await;
    approver.hello().await;
    approver.send(answer("P1", false)).await;
    let refused = permit_or_error(&mut approver, GoalPermitState::Revoked).await;
    assert!(refused.unwrap_err().contains("only an owner"));
    drop(approver);
    let mut phone = server.connect().await;
    phone.hello().await;
    phone.send(json!({"type":"get_briefs"})).await;
    permit_or_error(&mut phone, GoalPermitState::Granted)
        .await
        .unwrap();
    phone.send(answer("P1", false)).await;
    permit_or_error(&mut phone, GoalPermitState::Revoked)
        .await
        .unwrap();
    drop(phone);
    server.stop().await;
}

async fn brief_resend_result(
    phone: &mut Phone,
    lead: &SessionId,
) -> styr_core::phone::BriefResendResult {
    loop {
        match phone.recv().await {
            ServerMsg::BriefResent { session, result } if &session == lead => return result,
            ServerMsg::Error { message, .. } => panic!("{message}"),
            _ => {}
        }
    }
}

#[tokio::test]
async fn pre_upgrade_goal_recovers_launch_pickup_and_resends_only_to_known_permitted_members() {
    use styr_core::event::{Origin, StartKind};
    use styrd::policy::{Mode, Role};

    let home = tempfile::tempdir().unwrap();
    let db = Paths::in_dir(home.path()).db;
    let mut store = Store::open(&db).unwrap();
    store
        .insert_device(DEVICE, "Member phone", &auth::hash_secret(SECRET), 1)
        .unwrap();
    store
        .add_person("member", "Member", Role::Member, 1)
        .unwrap();
    store.link_device_to_person(DEVICE, Some("member")).unwrap();
    store.set_team_mode(Mode::Team).unwrap();
    let [lead, allowed, denied, unknown, unsent] = [
        "legacy-lead",
        "legacy-allowed",
        "legacy-denied",
        "legacy-unknown",
        "legacy-unsent",
    ]
    .map(|name| {
        let native = native(name);
        let update = SessionUpdate {
            cwd: Some(home.path().to_path_buf()),
            ..SessionUpdate::for_native(native.clone())
        };
        let (record, _) = store.upsert_session(&update, 1).unwrap();
        store.set_shared(&record.id, true, 1).unwrap();
        store
            .append(
                &record.id,
                EventSource::Daemon,
                EventKind::SessionStarted {
                    agent: AgentKind::Claude,
                    native,
                    cwd: update.cwd,
                    workspace_roots: vec![],
                    model: None,
                    title: None,
                    start: StartKind::New,
                },
                1,
            )
            .unwrap();
        record.id
    });
    for member in [&allowed, &unknown, &unsent] {
        store
            .set_session_started_by(member, Some("member"))
            .unwrap();
    }
    for member in [&allowed, &denied, &unknown, &unsent] {
        store
            .set_meta(&format!("helper_of.{member}"), lead.as_str())
            .unwrap();
    }
    store.set_brief(&lead, "Original launch goal", 2).unwrap();
    for member in [&lead, &allowed, &denied, &unknown] {
        store.mark_brief_sent(&lead, member, 1).unwrap();
    }
    for member in [&lead, &allowed, &denied, &unsent] {
        for event in [
            EventKind::TurnStarted {
                turn: Some("initial".into()),
            },
            EventKind::UserMessage {
                text: "Original launch goal".into(),
                origin: Origin::Remote(DEVICE.into()),
                prompt_id: None,
            },
            EventKind::TurnEnded {
                turn: Some("initial".into()),
                reason: TurnEndReason::EndTurn,
                last_message: Some("Working on the initial goal".into()),
            },
        ] {
            store.append(member, EventSource::Hook, event, 3).unwrap();
        }
    }
    store.set_brief(&lead, "Updated goal", 4).unwrap();
    drop(store);
    let legacy = rusqlite::Connection::open(&db).unwrap();
    legacy
        .execute_batch(
            "DROP TABLE brief_adoption; DROP TABLE brief_revisions;
         DELETE FROM meta WHERE key = 'brief_adoption_turns_backfilled';",
        )
        .unwrap();
    drop(legacy);

    let server = Server::open(&db);
    assert_eq!(
        server
            .daemon
            .handle_as_test_owner(Request::AddWorkspace {
                path: home.path().to_path_buf(),
                name: Some("legacy goal".into()),
            })
            .await,
        Response::Ok
    );
    assert_eq!(
        server
            .daemon
            .handle_as_test_owner(Request::SetWorkspacePerson {
                workspace: "legacy goal".into(),
                person: "member".into(),
                approver: false,
                remove: false,
            })
            .await,
        Response::Ok
    );
    let mut phone = server.connect().await;
    phone.hello().await;
    let store = Store::open(&db).unwrap();
    let adoption = store.briefs().unwrap().remove(0).adoption.unwrap();
    assert_eq!(adoption.picked_up, adoption.answered);
    assert_eq!(adoption.picked_up.len(), 3);
    assert_eq!(adoption.picked_up.get(&allowed), Some(&1));
    assert_eq!(adoption.picked_up.get(&unknown), None);

    phone
        .send(json!({"type":"resend_brief", "session":lead}))
        .await;
    let result = brief_resend_result(&mut phone, &lead).await;
    assert_eq!(result.queued, 1);
    assert_eq!(result.skipped.len(), 2);
    for member in [&lead, &denied] {
        assert!(
            result
                .skipped
                .iter()
                .any(|skip| &skip.member == member && skip.reason.starts_with("Not allowed:"))
        );
    }
    let brief = store.briefs().unwrap().remove(0);
    assert_eq!(brief.sent.get(&allowed), Some(&2));
    assert_eq!(brief.sent.get(&unknown), Some(&1));
    assert!(!brief.sent.contains_key(&unsent));
    drop(phone);
    server.stop().await;
}

#[tokio::test]
async fn legacy_rules_refresh_does_not_authorize_an_older_draft() {
    let home = tempfile::tempdir().unwrap();
    let db = Paths::in_dir(home.path()).db;
    let server = Server::open(&db);
    server
        .daemon
        .handle_as_test_owner(Request::SetRule {
            scope: "".into(),
            text: "Rule A".into(),
        })
        .await;
    let mut legacy = server.connect().await;
    legacy.hello().await;
    legacy.send(json!({"type":"get_rules"})).await;
    let ServerMsg::Rules { rules } = legacy.recv().await else {
        panic!("expected rules");
    };
    assert_eq!(rules[0].text, "Rule A");
    let draft_revision = rules[0].revision.unwrap();

    let mut modern = server.connect().await;
    modern.hello().await;
    modern
        .send(json!({"type":"add_note","scope":"","text":"Note B","pinned":true}))
        .await;
    loop {
        match legacy.recv().await {
            ServerMsg::Rules { rules } => {
                assert_eq!(rules[0].text, "Note B\n\nRule A");
                break;
            }
            ServerMsg::Error { message, .. } => panic!("{message}"),
            _ => {}
        }
    }
    legacy.send(json!({"type":"get_rules"})).await;
    let ServerMsg::Rules { rules } = legacy.recv().await else {
        panic!("expected refreshed rules");
    };
    assert_eq!(rules[0].text, "Note B\n\nRule A");
    for revision in [Some(draft_revision), None] {
        legacy
            .send(json!({"type":"set_rule","scope":"","text":"Edited A","revision":revision}))
            .await;
        let ServerMsg::Error { message, .. } = legacy.recv().await else {
            panic!("stale or unversioned save was accepted");
        };
        assert!(message.contains("Reload Rules"));
    }
    legacy
        .send(json!({
            "type":"set_rule","scope":"","text":"Reviewed replacement","revision":rules[0].revision
        }))
        .await;
    let ServerMsg::Rules { rules } = legacy.recv().await else {
        panic!("fresh save was refused");
    };
    assert_eq!(rules[0].text, "Reviewed replacement");
    drop(legacy);
    drop(modern);
    server.stop().await;
}

#[tokio::test]
async fn legacy_rules_can_round_trip_an_oversized_projection_as_its_original_notes() {
    let home = tempfile::tempdir().unwrap();
    let db = Paths::in_dir(home.path()).db;
    let server = Server::open(&db);
    let mut modern = server.connect().await;
    modern.hello().await;
    for (letter, pinned) in [("a", false), ("b", true)] {
        modern
            .send(
                json!({"type":"add_note","scope":"","text":letter.repeat(16_000),"pinned":pinned}),
            )
            .await;
    }
    let before = loop {
        if let ServerMsg::Notes { notes } = modern.recv().await
            && notes.len() == 2
        {
            break notes;
        }
    };
    let mut legacy = server.connect().await;
    legacy.hello().await;
    legacy.send(json!({"type":"get_rules"})).await;
    let ServerMsg::Rules { rules } = legacy.recv().await else {
        panic!("expected rules");
    };
    assert_eq!(rules[0].text.len(), 32_002);
    legacy
        .send(json!({"type":"set_rule","scope":"","text":rules[0].text}))
        .await;
    assert!(matches!(legacy.recv().await, ServerMsg::Rules { .. }));
    legacy
        .send(json!({"type":"set_rule","scope":"","text":"Clipped draft","revision":rules[0].revision}))
        .await;
    let ServerMsg::Error { message, .. } = legacy.recv().await else {
        panic!("changed oversized rule was accepted");
    };
    assert!(message.contains("edit individual notes"));
    modern.send(json!({"type":"get_notes"})).await;
    let ServerMsg::Notes { notes } = modern.recv().await else {
        panic!("expected notes");
    };
    assert_eq!(notes, before);
    drop(modern);
    drop(legacy);
    server.stop().await;
}

#[tokio::test]
async fn stale_note_draft_cannot_edit_or_delete_a_newer_note() {
    let home = tempfile::tempdir().unwrap();
    let server = Server::open(&Paths::in_dir(home.path()).db);
    let mut phone = server.connect().await;
    phone.hello().await;
    phone
        .send(json!({"type":"add_note","scope":"","text":"Original"}))
        .await;
    let ServerMsg::Notes { notes } = phone.recv().await else {
        panic!("expected note");
    };
    let (id, old) = (notes[0].id, notes[0].revision.unwrap());
    phone
        .send(json!({"type":"edit_note","id":id,"text":"Updated","revision":old}))
        .await;
    let ServerMsg::Notes { notes } = phone.recv().await else {
        panic!("expected edit");
    };
    assert_eq!(notes[0].text, "Updated");
    assert_ne!(notes[0].revision, Some(old));
    for command in [
        json!({"type":"edit_note","id":id,"text":"Stale","revision":old}),
        json!({"type":"delete_note","id":id,"revision":old}),
    ] {
        phone.send(command).await;
        assert!(
            matches!(phone.recv().await, ServerMsg::Notes { notes: actual } if actual == notes)
        );
        assert!(
            matches!(phone.recv().await, ServerMsg::Error { message, .. } if message.contains("Reload Notes"))
        );
    }
    phone
        .send(json!({"type":"edit_note","id":id,"text":"Unversioned replacement"}))
        .await;
    assert!(
        matches!(phone.recv().await, ServerMsg::Error { message, .. } if message.contains("Reload Notes"))
    );
    phone.send(json!({"type":"get_notes"})).await;
    assert!(matches!(phone.recv().await, ServerMsg::Notes { notes: actual } if actual == notes));
    drop(phone);
    server.stop().await;
}

async fn prompt(phone: &mut Phone, session_id: &SessionId) -> i64 {
    phone
        .send(
            json!({"type": "command", "session": session_id, "command": {
                "type": "send_prompt", "id": "retry-me", "text": "fake phone prompt",
            }}),
        )
        .await;
    loop {
        match phone.recv().await {
            ServerMsg::PromptQueued {
                session,
                position,
                id,
                at_ms,
                ..
            } => {
                assert_eq!(&session, session_id);
                assert_eq!(position, 1);
                assert_eq!(id.as_deref(), Some("retry-me"));
                return at_ms.unwrap_or_default();
            }
            ServerMsg::PromptDelivered { .. } => {
                panic!("a prompt without pickup was acknowledged as delivered")
            }
            ServerMsg::PromptStatus {
                session,
                id,
                status:
                    PromptStatus::Queued {
                        position: 1,
                        at_ms,
                        recallable: true,
                    },
            } => {
                assert_eq!(&session, session_id);
                assert_eq!(id, "retry-me");
                return at_ms.expect("new app prompts keep their queue time");
            }
            ServerMsg::Error { message, .. } => panic!("{message}"),
            _ => {}
        }
    }
}

async fn recall(phone: &mut Phone, session: &SessionId) -> (bool, Option<String>) {
    recall_id(phone, session, "retry-me").await
}

async fn recall_id(
    phone: &mut Phone,
    session: &SessionId,
    prompt_id: &str,
) -> (bool, Option<String>) {
    phone
        .send(json!({"type":"recall_prompt","session":session,"id":prompt_id}))
        .await;
    loop {
        match phone.recv().await {
            ServerMsg::PromptRecalled {
                session: actual,
                id,
                recalled,
                reason,
                retryable,
            } => {
                assert_eq!(&actual, session);
                assert_eq!(id, prompt_id);
                assert!(!retryable, "expected a final recall result");
                return (recalled, reason);
            }
            ServerMsg::Error { message, .. } => panic!("{message}"),
            _ => {}
        }
    }
}

async fn send_identified(phone: &mut Phone, session: &SessionId, id: &str, text: &str) {
    phone
        .send(json!({"type":"command","session":session,"command":{
            "type":"send_prompt","text":text,"id":id
        }}))
        .await;
}

async fn prompt_status(phone: &mut Phone, session: &SessionId, prompt_id: &str) -> PromptStatus {
    loop {
        match phone.recv().await {
            ServerMsg::PromptStatus {
                session: actual,
                id,
                status,
            } if id == prompt_id => {
                assert_eq!(&actual, session);
                return status;
            }
            ServerMsg::Error { message, .. } => panic!("{message}"),
            _ => {}
        }
    }
}

#[tokio::test]
async fn prompt_recall_missing_session_or_row_is_final_but_prior_success_replays() {
    let home = tempfile::tempdir().unwrap();
    let server = Server::open(&Paths::in_dir(home.path()).db);
    let (_, session) = share(&server, "missing-recall", home.path()).await;
    let mut phone = server.connect_with_features(false, true).await;
    phone.hello().await;
    let unavailable = (
        false,
        Some("This prompt can't be recalled from the app".into()),
    );
    assert_eq!(
        recall_id(&mut phone, &session, "never-sent").await,
        unavailable
    );
    prompt(&mut phone, &session).await;
    assert_eq!(recall(&mut phone, &session).await, (true, None));
    send_identified(&mut phone, &session, "removed", "still waiting").await;
    assert!(matches!(
        prompt_status(&mut phone, &session, "removed").await,
        PromptStatus::Queued { .. }
    ));
    server
        .daemon
        .set_sharing(&native("missing-recall"), false)
        .unwrap();
    server
        .daemon
        .set_sharing(&native("missing-recall"), true)
        .unwrap();
    assert_eq!(
        recall_id(&mut phone, &session, "removed").await,
        unavailable
    );
    assert!(server.daemon.forget_session(&session).unwrap());
    assert_eq!(
        recall_id(&mut phone, &session, "removed").await,
        unavailable
    );
    assert_eq!(recall(&mut phone, &session).await, (true, None));
    drop(phone);
    server.stop().await;
}

#[tokio::test]
async fn prompt_recall_resubscribe_preserves_legacy_waiting_rows_without_enabling_recall() {
    let home = tempfile::tempdir().unwrap();
    let server = Server::open(&Paths::in_dir(home.path()).db);
    let (_, session) = share(&server, "legacy-recall", home.path()).await;
    server
        .daemon
        .send_prompt(
            &session,
            "legacy prompt",
            DEVICE.into(),
            Some("old-id".into()),
        )
        .unwrap();
    let mut phone = server.connect_with_features(false, true).await;
    phone.hello().await;
    phone
        .send(json!({"type":"subscribe","session":session,"prompt_ids":["old-id"]}))
        .await;
    assert_eq!(
        prompt_status(&mut phone, &session, "old-id").await,
        PromptStatus::Queued {
            position: 1,
            at_ms: None,
            recallable: false
        }
    );
    phone.backfill(&session).await;
    assert_eq!(
        recall_id(&mut phone, &session, "old-id").await,
        (
            false,
            Some("This prompt can't be recalled from the app".into())
        )
    );
    assert_eq!(
        server
            .daemon
            .wait_for_prompt(&session, Duration::ZERO)
            .await
            .unwrap()
            .text,
        "legacy prompt"
    );
    drop(phone);
    server.stop().await;
}

#[tokio::test]
async fn prompt_recall_removes_waiting_work_through_restart() {
    let home = tempfile::tempdir().unwrap();
    let paths = Paths::in_dir(home.path());
    let server = Server::open(&paths.db);
    let (_, session) = share(&server, "recalled", home.path()).await;
    let mut phone = server.connect_with_features(false, true).await;
    assert!(matches!(
        phone.recv().await,
        ServerMsg::Hello {
            prompt_recall_supported: true,
            ..
        }
    ));
    assert!(matches!(phone.recv().await, ServerMsg::Sessions { .. }));
    prompt(&mut phone, &session).await;
    assert_eq!(recall(&mut phone, &session).await, (true, None));
    assert!(
        server
            .daemon
            .wait_for_prompt(&session, Duration::ZERO)
            .await
            .is_none()
    );
    drop(phone);
    server.stop().await;

    let server = Server::open(&paths.db);
    let mut phone = server.connect_with_features(false, true).await;
    phone.hello().await;
    assert_eq!(recall(&mut phone, &session).await, (true, None));
    send_identified(&mut phone, &session, "retry-me", "fake phone prompt").await;
    assert_eq!(
        prompt_status(&mut phone, &session, "retry-me").await,
        PromptStatus::Gone
    );
    assert!(
        server
            .daemon
            .wait_for_prompt(&session, Duration::ZERO)
            .await
            .is_none()
    );
    assert!(
        Store::open(&paths.db)
            .unwrap()
            .queued_prompts()
            .unwrap()
            .is_empty()
    );
    drop(phone);
    server.stop().await;
}

#[tokio::test]
async fn prompt_recall_after_hook_dispatch_reports_the_handoff() {
    let home = tempfile::tempdir().unwrap();
    let server = Server::open(&Paths::in_dir(home.path()).db);
    let (mut script, session) = share(&server, "handed-off", home.path()).await;
    let mut phone = server.connect_with_features(false, true).await;
    phone.hello().await;
    phone.subscribe(&session, 0).await;
    phone.backfill(&session).await;
    let queued_at = prompt(&mut phone, &session).await;
    let mut wait = hook(script.stop(""));
    wait.event = "StopWait".into();
    let reply = timeout(Duration::from_secs(2), server.daemon.handle_hook(wait))
        .await
        .unwrap();
    let exit = reply.exit.unwrap();
    assert!(exit.stderr.contains("fake phone prompt"));
    let PromptStatus::Handed { at_ms: handed_at } =
        prompt_status(&mut phone, &session, "retry-me").await
    else {
        panic!("expected a handoff status")
    };
    assert!(handed_at >= queued_at);
    assert_eq!(
        recall(&mut phone, &session).await,
        (false, Some("Already handed to the agent".into()))
    );
    server
        .daemon
        .handle_hook(hook(
            script.prompt(&ClaudeScript::rewake_prompt(&exit.stderr)),
        ))
        .await;
    loop {
        if let ServerMsg::Event { event } = phone.recv().await
            && let EventKind::UserMessage {
                prompt_id: Some(id),
                origin: styr_core::event::Origin::Remote(_),
                ..
            } = event.kind
        {
            assert_eq!(id, "retry-me");
            assert!(event.at_ms >= handed_at);
            assert!(event.app_prompt_read);
            break;
        }
    }
    send_identified(&mut phone, &session, "retry-me", "fake phone prompt").await;
    assert_eq!(
        prompt_status(&mut phone, &session, "retry-me").await,
        PromptStatus::Gone
    );
    drop(phone);
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prompt_recall_and_terminal_dispatch_have_one_winner() {
    let home = tempfile::tempdir().unwrap();
    let server = Server::open(&Paths::in_dir(home.path()).db);
    let (script, session) = share(&server, "recall-race", home.path()).await;
    let mut start = hook(script.start());
    start.launch_id = Some("recall-wrapper".into());
    start.launched_by_styr = true;
    server.daemon.handle_hook(start).await;
    let mut phone = server.connect_with_features(false, true).await;
    phone.hello().await;
    prompt(&mut phone, &session).await;

    let daemon = server.daemon.clone();
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let ready = barrier.clone();
    let wrapper = tokio::spawn(async move {
        ready.wait().await;
        timeout(
            Duration::from_secs(1),
            daemon.attach_terminal("recall-wrapper", false),
        )
        .await
    });
    barrier.wait().await;
    let result = recall(&mut phone, &session).await;
    match (result, wrapper.await.unwrap()) {
        ((true, None), Err(_)) => {}
        ((false, Some(reason)), Ok(Some(styrd::terminals::TerminalAction::Type(text)))) => {
            assert_eq!(reason, "Already handed to the agent");
            assert_eq!(text, "fake phone prompt");
        }
        other => panic!("recall and dispatch disagreed: {other:?}"),
    }
    assert!(
        server
            .daemon
            .wait_for_prompt(&session, Duration::ZERO)
            .await
            .is_none()
    );
    drop(phone);
    server.stop().await;
}

#[tokio::test]
async fn prompt_recall_requires_the_original_app_device_and_syncs_real_queue_state() {
    let home = tempfile::tempdir().unwrap();
    let paths = Paths::in_dir(home.path());
    let server = Server::open(&paths.db);
    Store::open(&paths.db)
        .unwrap()
        .insert_device("other", "Other app", &auth::hash_secret(SECRET), now_ms())
        .unwrap();
    let (script, session) = share(&server, "receipt-sync", home.path()).await;
    let mut phone = server.connect_with_features(false, true).await;
    phone.hello().await;
    let mut other = server.connect_device("other", false, true).await;
    other.hello().await;
    prompt(&mut phone, &session).await;
    send_identified(&mut phone, &session, "next", "next prompt").await;
    let PromptStatus::Queued {
        position: 2,
        at_ms: Some(at_ms),
        recallable: true,
    } = prompt_status(&mut phone, &session, "next").await
    else {
        panic!("expected second queue position")
    };
    assert_eq!(
        recall(&mut other, &session).await,
        (
            false,
            Some("Only the sending device can recall this prompt".into())
        )
    );
    assert_eq!(recall(&mut phone, &session).await, (true, None));
    assert!(
        !recall(&mut other, &session).await.0,
        "another device cannot replay a successful recall"
    );

    send_identified(&mut phone, &session, "next", "next prompt").await;
    assert_eq!(
        prompt_status(&mut phone, &session, "next").await,
        PromptStatus::Queued {
            position: 1,
            at_ms: Some(at_ms),
            recallable: true
        }
    );
    server
        .daemon
        .send_prompt(
            &session,
            "an internal notice",
            "cli".into(),
            Some("task-1".into()),
        )
        .unwrap();
    assert_eq!(
        recall_id(&mut phone, &session, "task-1").await,
        (
            false,
            Some("This prompt can't be recalled from the app".into())
        )
    );
    drop(other);
    drop(phone);

    let mut wait = hook(script.stop(""));
    wait.event = "StopWait".into();
    let output = timeout(Duration::from_secs(2), server.daemon.handle_hook(wait))
        .await
        .unwrap();
    let text = output.exit.unwrap().stderr;
    assert!(text.contains("next prompt") && text.contains("an internal notice"));
    let mut phone = server.connect_with_features(false, true).await;
    phone.hello().await;
    phone
        .send(json!({"type":"subscribe","session":session,"prompt_ids":["next","retry-me"]}))
        .await;
    let next = prompt_status(&mut phone, &session, "next").await;
    assert!(matches!(next, PromptStatus::Handed { at_ms: handed } if handed >= at_ms));
    assert_eq!(
        prompt_status(&mut phone, &session, "retry-me").await,
        PromptStatus::Gone
    );
    phone.backfill(&session).await;
    send_identified(&mut phone, &session, "next", "next prompt").await;
    assert_eq!(prompt_status(&mut phone, &session, "next").await, next);
    drop(phone);
    server.stop().await;
}

#[tokio::test]
async fn prompt_recall_read_receipt_rejects_a_terminal_substring() {
    let home = tempfile::tempdir().unwrap();
    let server = Server::open(&Paths::in_dir(home.path()).db);
    let (mut script, session) = share(&server, "exact-receipt", home.path()).await;
    let wrapped = |mut hook: RawHook| {
        hook.launch_id = Some("receipt-wrapper".into());
        hook.launched_by_styr = true;
        hook
    };
    server
        .daemon
        .handle_hook(wrapped(hook(script.start())))
        .await;
    let mut phone = server.connect_with_features(false, true).await;
    phone.hello().await;
    phone.subscribe(&session, 0).await;
    phone.backfill(&session).await;
    let text = "this whole app prompt is more than forty bytes long";
    send_identified(&mut phone, &session, "exact", text).await;
    assert!(matches!(
        prompt_status(&mut phone, &session, "exact").await,
        PromptStatus::Queued { .. }
    ));
    assert!(matches!(
        timeout(Duration::from_secs(2), server.daemon.attach_terminal("receipt-wrapper", false)).await.unwrap(),
        Some(styrd::terminals::TerminalAction::Type(typed)) if typed == text
    ));
    server
        .daemon
        .handle_hook(wrapped(hook(
            script.prompt(&format!("I am quoting: {text}")),
        )))
        .await;
    server
        .daemon
        .handle_hook(wrapped(hook(script.prompt(text))))
        .await;
    let mut reads = Vec::new();
    while reads.len() < 2 {
        if let ServerMsg::Event { event } = phone.recv().await
            && let EventKind::UserMessage { prompt_id, .. } = event.kind
        {
            reads.push((prompt_id, event.app_prompt_read));
        }
    }
    assert_eq!(reads, [(None, false), (Some("exact".into()), true)]);
    let history = server.daemon.events(&session, 0, 100).unwrap();
    assert!(history.iter().any(|event| {
        event.app_prompt_read
            && matches!(&event.kind, EventKind::UserMessage { prompt_id: Some(id), .. } if id == "exact")
    }));
    drop(phone);
    server.stop().await;
}

#[tokio::test]
async fn durable_prompt_ack_follows_commit_and_failed_insert_can_retry() {
    let home = tempfile::tempdir().unwrap();
    let paths = Paths::in_dir(home.path());
    let server = Server::open(&paths.db);
    let (_, sid) = share(&server, "store-failure", home.path()).await;
    let mut phone = server.connect().await;
    phone.hello().await;
    let conn = rusqlite::Connection::open(&paths.db).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER reject_prompt BEFORE INSERT ON queued_prompts
         BEGIN SELECT RAISE(FAIL, 'test queue write failed'); END;",
    )
    .unwrap();
    let command = json!({"type": "command", "session": sid,
        "command": {"type": "send_prompt", "text": "retry the save", "id": "p-save"}});
    phone.send(command.clone()).await;
    loop {
        match phone.recv().await {
            ServerMsg::Error { id, message } => {
                assert_eq!(id.as_deref(), Some("p-save"));
                assert!(message.contains("test queue write failed"), "{message}");
                break;
            }
            ServerMsg::PromptQueued { .. } | ServerMsg::PromptDelivered { .. } => {
                panic!("acknowledged a failed insert")
            }
            _ => {}
        }
    }
    conn.execute_batch("DROP TRIGGER reject_prompt").unwrap();
    phone.send(command).await;
    loop {
        match phone.recv().await {
            ServerMsg::PromptQueued { id, position, .. } => {
                assert_eq!(id.as_deref(), Some("p-save"));
                assert_eq!(position, 1, "failed insert left no in-memory copy");
                break;
            }
            ServerMsg::Error { message, .. } => panic!("{message}"),
            _ => {}
        }
    }
    let stored = Store::open(&paths.db).unwrap().queued_prompts().unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].2.id.as_deref(), Some("p-save"));
    drop(phone);
    server.stop().await;
}

#[tokio::test]
async fn durable_prompt_review_requires_an_explicit_retry_after_restart() {
    let home = tempfile::tempdir().unwrap();
    let paths = Paths::in_dir(home.path());
    let mut script;
    let session;
    {
        let server = Server::open(&paths.db);
        (script, session) = share(&server, "review", home.path()).await;
        let mut phone = server.connect_with_features(false, true).await;
        phone.hello().await;
        prompt(&mut phone, &session).await;
        let mut wait = hook(script.stop(""));
        wait.event = "StopWait".into();
        let reply = timeout(Duration::from_secs(2), server.daemon.handle_hook(wait))
            .await
            .unwrap();
        assert!(reply.exit.unwrap().stderr.contains("fake phone prompt"));
        drop(phone);
        server.stop().await;
    }

    let server = Server::open(&paths.db);
    let mut phone = server.connect_with_features(false, true).await;
    phone.hello().await;
    phone.subscribe(&session, 0).await;
    let ServerMsg::PromptReviews {
        session: actual,
        reviews,
    } = phone.recv().await
    else {
        panic!("phone did not see the uncertain prompt on subscription");
    };
    assert_eq!(actual, session);
    assert_eq!(reviews.len(), 1);
    assert_eq!(reviews[0].prompt_ids, ["retry-me"]);
    assert_eq!(reviews[0].text, "fake phone prompt");

    // An ordinary reconnect resend with the same id must leave the batch parked.
    send_identified(&mut phone, &session, "retry-me", "fake phone prompt").await;
    assert!(matches!(
        prompt_status(&mut phone, &session, "retry-me").await,
        PromptStatus::Handed { .. }
    ));
    assert!(
        server
            .daemon
            .wait_for_prompt(&session, Duration::ZERO)
            .await
            .is_none()
    );
    phone
        .send(json!({"type": "command", "session": session, "command": {
            "type": "review_prompt", "batch": reviews[0].batch, "retry": true,
        }}))
        .await;
    loop {
        match phone.recv().await {
            ServerMsg::PromptReviews { reviews, .. } => {
                assert!(reviews.is_empty());
                break;
            }
            ServerMsg::Error { message, .. } => panic!("{message}"),
            _ => {}
        }
    }
    assert_eq!(
        recall(&mut phone, &session).await,
        (false, Some("Already handed to the agent".into()))
    );
    let mut wait = hook(script.stop(""));
    wait.event = "StopWait".into();
    let reply = timeout(Duration::from_secs(2), server.daemon.handle_hook(wait))
        .await
        .unwrap();
    let exit = reply.exit.unwrap();
    assert!(exit.stderr.contains("fake phone prompt"));
    server
        .daemon
        .handle_hook(hook(
            script.prompt(&ClaudeScript::rewake_prompt(&exit.stderr)),
        ))
        .await;
    assert!(
        server
            .daemon
            .wait_for_prompt(&session, Duration::ZERO)
            .await
            .is_none()
    );
    drop(phone);
    server.stop().await;
}

#[tokio::test]
async fn ended_terminal_prompt_is_reviewed_even_if_the_phone_missed_the_notice() {
    let home = tempfile::tempdir().unwrap();
    let paths = Paths::in_dir(home.path());
    let server = Server::open(&paths.db);
    let (mut script, session) = share(&server, "terminal-ended", home.path()).await;
    let mut start = hook(script.start());
    start.launch_id = Some("terminal-wrapper".into());
    start.launched_by_styr = true;
    server.daemon.handle_hook(start).await;

    let mut phone = server.connect().await;
    phone.hello().await;
    phone.subscribe(&session, 0).await;
    phone.backfill(&session).await;
    prompt(&mut phone, &session).await;
    assert!(matches!(
        timeout(Duration::from_secs(2), server.daemon.attach_terminal("terminal-wrapper", false))
            .await.unwrap(),
        Some(styrd::terminals::TerminalAction::Type(text)) if text == "fake phone prompt"
    ));

    let mut bus = server.daemon.subscribe();
    server
        .daemon
        .ingest(
            &SessionUpdate::for_native(native("terminal-ended")),
            EventSource::Hook,
            vec![EventKind::SessionEnded { reason: None }],
        )
        .unwrap();
    // Keep the socket task from draining the bus until the review notice has
    // fallen off it. Lag recovery must still find the dispatched batch.
    server
        .daemon
        .ingest(
            &SessionUpdate::for_native(native("terminal-ended")),
            EventSource::Daemon,
            (0..1100)
                .map(|i| EventKind::Notice {
                    level: Level::Info,
                    text: format!("backlog {i}"),
                })
                .collect(),
        )
        .unwrap();
    assert!(matches!(
        bus.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_))
    ));
    loop {
        if let ServerMsg::PromptReviews {
            session: actual,
            reviews,
        } = phone.recv().await
        {
            assert_eq!(actual, session);
            assert_eq!(reviews.len(), 1);
            assert_eq!(reviews[0].prompt_ids, ["retry-me"]);
            break;
        }
    }
    drop(phone);
    server.stop().await;

    let server = Server::open(&paths.db);
    let mut resume = hook(script.start());
    resume.payload["source"] = json!("resume");
    resume.launch_id = Some("resumed-wrapper".into());
    resume.launched_by_styr = true;
    server.daemon.handle_hook(resume).await;
    let mut local = hook(script.prompt("fake phone prompt"));
    local.launch_id = Some("resumed-wrapper".into());
    local.launched_by_styr = true;
    server.daemon.handle_hook(local).await;
    let events = server.daemon.events(&session, 0, 2_000).unwrap();
    assert!(matches!(
        events.iter().rev().find(|ev| matches!(&ev.kind, EventKind::UserMessage { text, .. } if text == "fake phone prompt")).map(|ev| &ev.kind),
        Some(EventKind::UserMessage { origin: styr_core::event::Origin::Terminal, prompt_id: None, .. })
    ));
    let receipt: bool = rusqlite::Connection::open(&paths.db)
        .unwrap()
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM prompt_receipts WHERE session = ?1 AND id = 'retry-me')",
            [session.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!receipt);

    let mut phone = server.connect().await;
    phone.hello().await;
    phone.subscribe(&session, 0).await;
    assert!(
        matches!(phone.recv().await, ServerMsg::PromptReviews { reviews, .. }
        if reviews.len() == 1 && reviews[0].prompt_ids == ["retry-me"])
    );
    drop(phone);
    server.stop().await;
}

const STALE_MENU_WRAPPER: &str = "fake-stale-menu-wrapper";

async fn share_with_terminal_menu(
    server: &Server,
    cwd: &Path,
) -> (ClaudeScript, SessionId, RequestId, RequestId) {
    let (script, session) = share(server, "stale-terminal-menu", cwd).await;
    let mut start = hook(script.start());
    start.launch_id = Some(STALE_MENU_WRAPPER.into());
    start.launched_by_styr = true;
    server.daemon.handle_hook(start).await;
    let menu_id = RequestId::generate();
    server
        .daemon
        .terminal_prompt(
            STALE_MENU_WRAPPER,
            Some(stale_menu_prompt()),
            Some(menu_id.clone()),
        )
        .unwrap();
    let request = server
        .daemon
        .session_view(&native("stale-terminal-menu"))
        .unwrap()
        .open_requests[0]
        .clone();
    (script, session, request, menu_id)
}

fn stale_menu_prompt() -> TerminalPrompt {
    TerminalPrompt {
        title: "Turn on computer use?".into(),
        detail: "Turn on computer use?".into(),
        options: vec!["Not now".into(), "Turn off".into(), "Turn on".into()],
        selected: 0,
        keys: vec![],
    }
}

fn stale_menu_attach() -> Request {
    Request::AttachTerminal {
        launch_id: STALE_MENU_WRAPPER.into(),
        agent: None,
        cwd: None,
        level: styr_core::ipc::WRAPPER_LEVEL,
    }
}

#[tokio::test]
async fn fallback_keys_are_only_on_the_wire_for_phones_that_request_them() {
    let home = tempfile::tempdir().unwrap();
    let server = Server::open(&Paths::in_dir(home.path()).db);
    let (_, session, _, _) = share_with_terminal_menu(&server, home.path()).await;
    let mut old = server.connect().await;
    let mut new = server
        .connect_device_with_menu_keys(DEVICE, false, false, true)
        .await;
    for phone in [&mut old, &mut new] {
        phone.hello().await;
        phone.subscribe(&session, 0).await;
        phone.backfill(&session).await;
    }
    let raw = "  Unknown dialog\n  Enter to select";
    let daemon = server.daemon.clone();
    let attach = daemon.handle(stale_menu_attach());
    tokio::pin!(attach);
    assert!(futures_util::poll!(&mut attach).is_pending());
    let mut fallback = stale_menu_prompt();
    fallback.options.clear();
    fallback.detail = raw.into();
    server
        .daemon
        .terminal_prompt(
            STALE_MENU_WRAPPER,
            Some(fallback),
            Some(RequestId::generate()),
        )
        .unwrap();
    let mut request = None;
    for (phone, supported) in [(&mut old, false), (&mut new, true)] {
        loop {
            if let ServerMsg::Event { event } = phone.recv().await
                && let EventKind::PermissionRequested {
                    request: id,
                    tool,
                    options,
                    ..
                } = event.kind
                && tool.name == "terminal"
            {
                assert_eq!(tool.input["screen"].as_str(), Some(raw));
                if supported {
                    assert_eq!(
                        options.iter().map(|o| o.id.as_str()).collect::<Vec<_>>(),
                        [
                            "key-esc",
                            "key-up",
                            "key-down",
                            "key-left",
                            "key-right",
                            "key-enter"
                        ]
                    );
                } else {
                    assert!(options.is_empty());
                }
                request = Some(id);
                break;
            }
        }
    }
    let request = request.unwrap();
    let stored = server
        .daemon
        .permission_details(&session, &request)
        .unwrap()
        .unwrap();
    assert!(stored.options.is_empty());
    assert!(
        server
            .daemon
            .answer_permission(&session, &request, "key-enter", DEVICE.into())
            .await
            .is_err()
    );
    assert!(futures_util::poll!(&mut attach).is_pending());

    new.send(json!({"type": "command", "session": session, "command": {
        "type": "press_keys", "keys": ["esc"],
    }}))
    .await;
    assert_eq!(
        timeout(Duration::from_secs(2), attach).await.unwrap(),
        Response::PressKeys {
            keys: vec!["esc".into()]
        }
    );

    drop(old);
    drop(new);
    server.stop().await;
}

#[tokio::test]
async fn stopping_with_a_screen_menu_releases_the_prompt_queue() {
    let home = tempfile::tempdir().unwrap();
    let server = Server::open(&Paths::in_dir(home.path()).db);
    let (_, session, request, menu_id) = share_with_terminal_menu(&server, home.path()).await;
    let mut phone = server.connect_with_features(false, true).await;
    phone.hello().await;
    let daemon = server.daemon.clone();
    let attached = daemon.handle(stale_menu_attach());
    tokio::pin!(attached);
    assert!(futures_util::poll!(&mut attached).is_pending());
    prompt(&mut phone, &session).await;
    assert!(
        server
            .daemon
            .summary(&session)
            .unwrap()
            .unwrap()
            .terminal_menu_open
    );

    phone
        .send(json!({"type": "command", "session": session, "command": {"type": "interrupt"}}))
        .await;
    assert_eq!(
        timeout(Duration::from_secs(2), attached).await.unwrap(),
        Response::Interrupt
    );
    assert!(!server.daemon.request_open(&session, &request));
    // A real menu can remain open even after Cancel closes the old request.
    server
        .daemon
        .terminal_prompt(STALE_MENU_WRAPPER, Some(stale_menu_prompt()), Some(menu_id))
        .unwrap();
    let reopened = daemon
        .session_view(&native("stale-terminal-menu"))
        .unwrap()
        .open_requests;
    assert_eq!(reopened.len(), 1);
    assert_ne!(reopened[0], request);
    assert!(
        daemon
            .summary(&session)
            .unwrap()
            .unwrap()
            .terminal_menu_open
    );
    let attached = daemon.handle(stale_menu_attach());
    tokio::pin!(attached);
    assert!(futures_util::poll!(&mut attached).is_pending());
    daemon
        .terminal_prompt(STALE_MENU_WRAPPER, None, None)
        .unwrap();
    assert_eq!(
        timeout(Duration::from_secs(2), attached).await.unwrap(),
        Response::TypePrompt {
            text: "fake phone prompt".into()
        }
    );
    assert!(
        !server
            .daemon
            .summary(&session)
            .unwrap()
            .unwrap()
            .terminal_menu_open
    );
    drop(phone);
    server.stop().await;
}

#[tokio::test]
async fn activity_rechecks_a_missing_terminal_menu_and_releases_the_prompt_queue() {
    let home = tempfile::tempdir().unwrap();
    let server = Server::open(&Paths::in_dir(home.path()).db);
    let (script, session, request, _) = share_with_terminal_menu(&server, home.path()).await;
    let mut phone = server.connect_with_features(false, true).await;
    phone.hello().await;
    let daemon = server.daemon.clone();
    let attached = daemon.handle(stale_menu_attach());
    tokio::pin!(attached);
    assert!(futures_util::poll!(&mut attached).is_pending());
    prompt(&mut phone, &session).await;

    let mut tool = hook(script.pre_tool("tool-id", "Read", json!({"file_path": "/tmp/file"})));
    tool.launch_id = Some(STALE_MENU_WRAPPER.into());
    tool.launched_by_styr = true;
    server.daemon.handle_hook(tool).await;
    assert_eq!(
        timeout(Duration::from_secs(2), attached).await.unwrap(),
        Response::CheckTerminalMenu
    );
    assert!(server.daemon.request_open(&session, &request));
    assert_eq!(
        server
            .daemon
            .handle(Request::TerminalPrompt {
                blocked_without_card: false,
                launch_id: STALE_MENU_WRAPPER.into(),
                prompt: None,
                menu_id: None,
            })
            .await,
        Response::Ok
    );
    assert!(!server.daemon.request_open(&session, &request));
    assert_eq!(
        timeout(
            Duration::from_secs(2),
            server.daemon.handle(stale_menu_attach())
        )
        .await
        .unwrap(),
        Response::TypePrompt {
            text: "fake phone prompt".into()
        }
    );
    drop(phone);
    server.stop().await;
}

/// A team refusal of an answer is addressed to the card (`permission-<request>`), so
/// its failure callback runs and the app shows an error instead of nothing.
#[tokio::test]
async fn a_refused_team_answer_reaches_the_cards_failure_callback() {
    use styrd::policy::{Mode, Role};

    let home = tempfile::tempdir().unwrap();
    let db = Paths::in_dir(home.path()).db;
    let server = Server::open(&db);
    let (_, session, request, _) = share_with_terminal_menu(&server, home.path()).await;
    let mut store = Store::open(&db).unwrap();
    for (device, role) in [(DEVICE, Role::Owner), ("viewer", Role::Viewer)] {
        store.add_person(device, device, role, now_ms()).unwrap();
        if device != DEVICE {
            store
                .insert_device(device, device, &auth::hash_secret(SECRET), now_ms())
                .unwrap();
        }
        store.link_device_to_person(device, Some(device)).unwrap();
    }
    store.set_team_mode(Mode::Team).unwrap();
    drop(store);

    let mut viewer = server.connect_device("viewer", false, true).await;
    assert!(matches!(viewer.recv().await, ServerMsg::Hello { .. }));
    viewer
        .send(json!({"type": "command", "session": session, "command": {
            "type": "resolve_permission", "request": request,
            "option": r#"answer:{"Which?":"A"}"#}}))
        .await;
    loop {
        if let ServerMsg::Error { message, id } = viewer.recv().await {
            assert!(message.starts_with("Not allowed:"), "{message}");
            assert_eq!(id, Some(format!("permission-{request}")));
            break;
        }
    }
    drop(viewer);
    server.stop().await;
}

#[tokio::test]
async fn type_now_requires_the_owner_and_confirmation_then_hands_off_once() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use styrd::policy::{Mode, Role};

    let home = tempfile::tempdir().unwrap();
    let db = Paths::in_dir(home.path()).db;
    let server = Server::open(&db);
    let (_, session, request, _) = share_with_terminal_menu(&server, home.path()).await;
    let mut store = Store::open(&db).unwrap();
    for (device, role) in [
        (DEVICE, Role::Owner),
        ("agent", Role::Member),
        ("viewer", Role::Viewer),
        ("approver", Role::Approver),
    ] {
        store.add_person(device, device, role, now_ms()).unwrap();
        if device != DEVICE {
            store
                .insert_device(device, device, &auth::hash_secret(SECRET), now_ms())
                .unwrap();
        }
        store.link_device_to_person(device, Some(device)).unwrap();
    }
    store.set_team_mode(Mode::Team).unwrap();
    drop(store);
    assert_eq!(
        server
            .daemon
            .handle_as_test_owner(Request::AddWorkspace {
                path: home.path().to_path_buf(),
                name: Some("review".into()),
            })
            .await,
        Response::Ok
    );
    assert_eq!(
        server
            .daemon
            .handle_as_test_owner(Request::SetWorkspacePerson {
                workspace: "review".into(),
                person: "approver".into(),
                approver: true,
                remove: false,
            })
            .await,
        Response::Ok
    );

    let mut owner = server.connect_with_features(false, true).await;
    owner.hello().await;
    let daemon = server.daemon.clone();
    let Request::AttachTerminal {
        launch_id,
        agent,
        cwd,
        ..
    } = stale_menu_attach()
    else {
        unreachable!()
    };
    let attached = daemon.handle(Request::AttachTerminal {
        launch_id,
        agent,
        cwd,
        level: styr_core::ipc::WRAPPER_LEVEL_MENU_OUTCOME,
    });
    tokio::pin!(attached);
    assert!(futures_util::poll!(&mut attached).is_pending());
    prompt(&mut owner, &session).await;
    owner.send(json!({"type": "list_sessions"})).await;
    loop {
        if let ServerMsg::Sessions { sessions } = owner.recv().await {
            let summary = sessions.iter().find(|row| row.id == session).unwrap();
            assert!(summary.can_type_now);
            assert!(!summary.behind);
            break;
        }
    }
    let type_now = |confirmed_menu| {
        json!({
            "type": "type_prompt_now", "session": session, "id": "retry-me", "confirmed_menu": confirmed_menu,
        })
    };
    for device in ["agent", "viewer", "approver"] {
        let mut phone = server.connect_device(device, false, true).await;
        assert!(matches!(phone.recv().await, ServerMsg::Hello { .. }));
        let ServerMsg::Sessions { sessions } = phone.recv().await else {
            panic!("expected sessions")
        };
        assert!(sessions.iter().all(|row| !row.can_type_now));
        phone.send(type_now(true)).await;
        loop {
            if let ServerMsg::Error { message, .. } = phone.recv().await {
                assert!(message.contains("Not allowed"), "{message}");
                break;
            }
        }
        assert!(futures_util::poll!(&mut attached).is_pending());
    }
    owner.send(type_now(false)).await;
    loop {
        if let ServerMsg::Error { message, .. } = owner.recv().await {
            assert_eq!(message, "A menu is open in the terminal. Type anyway?");
            break;
        }
    }
    assert!(futures_util::poll!(&mut attached).is_pending());
    owner.send(type_now(true)).await;
    assert_eq!(
        timeout(Duration::from_secs(2), attached).await.unwrap(),
        Response::TerminalInput {
            data: STANDARD.encode(b"fake phone prompt\r")
        }
    );
    loop {
        if let ServerMsg::PromptStatus { status, .. } = owner.recv().await {
            assert!(matches!(status, PromptStatus::Handed { .. }));
            break;
        }
    }
    assert!(server.daemon.request_open(&session, &request));
    let again = daemon.handle(stale_menu_attach());
    tokio::pin!(again);
    assert!(futures_util::poll!(&mut again).is_pending());
    owner.send(type_now(true)).await;
    loop {
        if let ServerMsg::Error { message, .. } = owner.recv().await {
            assert_eq!(message, "That prompt is no longer waiting.");
            break;
        }
    }
    assert!(futures_util::poll!(&mut again).is_pending());
    drop(owner);
    server.stop().await;
}

#[tokio::test]
async fn phone_can_answer_a_legacy_terminal_menu_and_sees_an_unconfirmed_resolution() {
    let home = tempfile::tempdir().unwrap();
    let server = Server::open(&Paths::in_dir(home.path()).db);
    let (script, session) = share(&server, "legacy-phone-menu", home.path()).await;
    let launch = "older-wrapper";
    let mut start = hook(script.start());
    start.launch_id = Some(launch.into());
    start.launched_by_styr = true;
    server.daemon.handle_hook(start).await;

    let mut phone = server.connect().await;
    phone.hello().await;
    phone.subscribe(&session, 0).await;
    phone.backfill(&session).await;
    assert_eq!(
        server
            .daemon
            .handle(Request::TerminalPrompt {
                blocked_without_card: false,
                launch_id: launch.into(),
                menu_id: None,
                prompt: Some(TerminalPrompt {
                    title: "Do you trust this folder?".into(),
                    detail: home.path().to_string_lossy().into(),
                    options: vec!["Yes, proceed".into(), "No, exit".into()],
                    selected: 0,
                    keys: vec![],
                }),
            })
            .await,
        Response::Ok
    );
    let request = loop {
        if let ServerMsg::Event { event } = phone.recv().await
            && let EventKind::PermissionRequested {
                request, options, ..
            } = event.kind
        {
            assert_eq!(
                options.iter().map(|o| o.label.as_str()).collect::<Vec<_>>(),
                ["Yes, proceed", "No, exit"]
            );
            break request;
        }
    };
    let (mut client, stream) = tokio::io::duplex(16 * 1024);
    server.connections.send(stream).await.unwrap();
    let token = auth::make_token(DEVICE, SECRET);
    let body = r#"{"option":"opt-1"}"#;
    let post = format!(
        "POST /v1/permission/{session}/{request} HTTP/1.1\r\nHost: styr.test\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let answer = async {
        client.write_all(post.as_bytes()).await.unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).await.unwrap();
        response
    };
    let attach = server.daemon.handle(Request::AttachTerminal {
        launch_id: launch.into(),
        agent: None,
        cwd: None,
        level: 5,
    });
    let (response, action) = timeout(Duration::from_secs(2), async {
        tokio::join!(answer, attach)
    })
    .await
    .unwrap();
    let (headers, body) = response.split_once("\r\n\r\n").unwrap();
    assert!(headers.starts_with("HTTP/1.1 200"), "{response}");
    assert_eq!(
        serde_json::from_str::<Value>(body).unwrap()["confirmed"],
        false
    );
    assert_eq!(action, Response::SelectOption { index: 1 });
    loop {
        match phone.recv().await {
            ServerMsg::Event { event } => {
                if let EventKind::PermissionResolved {
                    request: actual,
                    outcome,
                    by,
                    ..
                } = event.kind
                {
                    assert_eq!(actual, request);
                    assert_eq!(
                        outcome,
                        PermissionOutcome::SentUnconfirmed {
                            option: "opt-1".into()
                        }
                    );
                    assert_eq!(by, Resolver::Phone(DEVICE.into()));
                    break;
                }
            }
            ServerMsg::Error { message, .. } => panic!("{message}"),
            _ => {}
        }
    }
    drop(phone);
    server.stop().await;
}

#[tokio::test]
async fn dismissing_a_hook_review_clears_resubscription_without_creating_a_receipt() {
    let home = tempfile::tempdir().unwrap();
    let paths = Paths::in_dir(home.path());
    let server = Server::open(&paths.db);
    let (script, session) = share(&server, "dismiss-review", home.path()).await;
    let mut phone = server.connect().await;
    phone.hello().await;
    prompt(&mut phone, &session).await;
    let mut wait = hook(script.stop(""));
    wait.event = "StopWait".into();
    let reply = timeout(Duration::from_secs(2), server.daemon.handle_hook(wait))
        .await
        .unwrap();
    assert!(reply.exit.unwrap().stderr.contains("fake phone prompt"));
    // Simulate the review deadline passing without waiting a real minute.
    rusqlite::Connection::open(&paths.db)
        .unwrap()
        .execute(
            "UPDATE queued_prompts SET review_after_ms = 0 WHERE batch IS NOT NULL",
            [],
        )
        .unwrap();
    phone.subscribe(&session, 0).await;
    let ServerMsg::PromptReviews { reviews, .. } = phone.recv().await else {
        panic!("expected the parked review");
    };
    let (_, head, _) = phone.backfill(&session).await;
    phone
        .send(json!({"type": "unsubscribe", "session": session}))
        .await;
    // A reply from the same socket establishes that Unsubscribe was processed.
    prompt(&mut phone, &session).await;
    let mut other = server.connect().await;
    other.hello().await;
    other
        .send(json!({"type": "command", "session": session, "command": {
            "type": "review_prompt", "batch": reviews[0].batch, "retry": false,
        }}))
        .await;
    loop {
        match other.recv().await {
            ServerMsg::PromptReviews { reviews, .. } => {
                assert!(reviews.is_empty());
                break;
            }
            ServerMsg::Error { message, .. } => panic!("{message}"),
            _ => {}
        }
    }
    phone.subscribe(&session, head).await;
    assert!(
        matches!(phone.recv().await, ServerMsg::PromptReviews { reviews, .. } if reviews.is_empty())
    );
    drop(phone);
    drop(other);
    server.stop().await;

    let server = Server::open(&paths.db);
    let mut phone = server.connect().await;
    phone.hello().await;
    prompt(&mut phone, &session).await;
    let mut wait = hook(script.stop(""));
    wait.event = "StopWait".into();
    let reply = timeout(Duration::from_secs(2), server.daemon.handle_hook(wait))
        .await
        .unwrap();
    assert!(reply.exit.unwrap().stderr.contains("fake phone prompt"));
    drop(phone);
    server.stop().await;
}

#[tokio::test]
async fn phone_prompt_id_is_acknowledged_on_retry_and_scoped_to_session() {
    let home = tempfile::tempdir().unwrap();
    let server = Server::open(&Paths::in_dir(home.path()).db);
    let (mut script, first) = share(&server, "first", home.path()).await;
    let (_, second) = share(&server, "second", home.path()).await;
    let mut phone = server.connect().await;
    phone.hello().await;
    prompt(&mut phone, &first).await;
    drop(phone);

    let mut phone = server.connect().await;
    phone.hello().await;
    prompt(&mut phone, &first).await;
    prompt(&mut phone, &second).await;
    let second_prompt = server
        .daemon
        .wait_for_prompt(&second, Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(second_prompt.id.as_deref(), Some("retry-me"));

    let mut stop_wait = hook(script.stop(""));
    stop_wait.event = "StopWait".into();
    let reply = timeout(Duration::from_secs(5), server.daemon.handle_hook(stop_wait))
        .await
        .unwrap();
    let exit = reply.exit.expect("Claude's StopWait wakes via exit 2");
    assert_eq!(exit.code, 2);
    assert!(exit.stderr.contains("fake phone prompt"));
    let wake = ClaudeScript::rewake_prompt(&exit.stderr);
    server.daemon.handle_hook(hook(script.prompt(&wake))).await;
    assert!(
        server
            .daemon
            .wait_for_prompt(&first, Duration::ZERO)
            .await
            .is_none()
    );
    prompt(&mut phone, &first).await;
    assert!(
        server
            .daemon
            .wait_for_prompt(&first, Duration::ZERO)
            .await
            .is_none()
    );
    let events = server.daemon.events(&first, 0, 100).unwrap();
    assert_eq!(events.iter().filter(|event| {
        matches!(&event.kind, EventKind::UserMessage { prompt_id: Some(id), .. } if id == "retry-me")
    }).count(), 1);
    drop(phone);
    server.stop().await;
}

fn fake_request(name: &str, tool: &str) -> EventKind {
    EventKind::PermissionRequested {
        request: RequestId::from(name),
        call: None,
        tool: ToolInfo {
            name: tool.into(),
            kind: ToolKind::Other,
            title: tool.into(),
            input: if tool == "AskUserQuestion" {
                json!({"questions": [{"question": "Which option?", "header": "Options",
                    "multiSelect": false, "options": [{"label": "First"}, {"label": "Second"}]}]})
            } else {
                json!({"command": "pwd"})
            },
            locations: vec![],
        },
        reason: None,
        options: vec![if tool == "AskUserQuestion" {
            PermissionOption {
                id: styr_core::event::ANSWER_OPTION.into(),
                label: "Answer".into(),
                kind: OptionKind::Other,
            }
        } else {
            PermissionOption {
                id: "allow".into(),
                label: "Allow".into(),
                kind: OptionKind::AllowOnce,
            }
        }],
        expires_at_ms: None,
        decided_by: None,
        command_comparison: None,
    }
}

#[tokio::test]
async fn catch_up_reports_terminal_answers_expirations_and_open_requests_from_visible_sessions() {
    use styrd::policy::{Mode, Role};

    let home = tempfile::tempdir().unwrap();
    let db = Paths::in_dir(home.path()).db;
    let server = Server::open_with_gap(&db, Duration::from_millis(10));
    let (script, visible) = share(&server, "catch-up", home.path()).await;
    let (_, hidden) = share(&server, "other-person", home.path()).await;
    let mut store = Store::open(&db).unwrap();
    store
        .add_person("owner", "Owner", Role::Owner, now_ms())
        .unwrap();
    store
        .add_person("other", "Other person", Role::Member, now_ms())
        .unwrap();
    store.link_device_to_person(DEVICE, Some("owner")).unwrap();
    store
        .set_session_started_by(&hidden, Some("other"))
        .unwrap();
    store.set_team_mode(Mode::Team).unwrap();
    drop(store);

    let update = SessionUpdate::for_native(native("catch-up"));
    let hidden_update = SessionUpdate::for_native(native("other-person"));
    server
        .daemon
        .ingest(
            &update,
            EventSource::Hook,
            vec![
                fake_request("terminal", "Bash"),
                fake_request("interrupted", "AskUserQuestion"),
                fake_request("own-device", "Read"),
            ],
        )
        .unwrap();
    let mut first = server.connect().await;
    assert_eq!(first.hello().await.len(), 3);
    first.assert_no_catch_up().await;
    first.disconnect().await;
    tokio::time::sleep(Duration::from_millis(20)).await;

    server
        .daemon
        .handle_hook(hook(script.post_tool(
            "call",
            "Bash",
            json!({"command": "pwd"}),
            json!({"stdout": "ok"}),
        )))
        .await;
    let allow = PermissionOutcome::Selected {
        option: "allow".into(),
        kind: OptionKind::AllowOnce,
    };
    server
        .daemon
        .ingest(
            &update,
            EventSource::Daemon,
            vec![
                EventKind::PermissionResolved {
                    request: "own-device".into(),
                    outcome: allow.clone(),
                    by: Resolver::Phone(DEVICE.into()),
                    decided_by: None,
                },
                EventKind::TurnEnded {
                    turn: None,
                    reason: TurnEndReason::Interrupted,
                    last_message: None,
                },
                fake_request("waiting", "AskUserQuestion"),
                fake_request("also-waiting", "Read"),
            ],
        )
        .unwrap();
    server
        .daemon
        .ingest(
            &hidden_update,
            EventSource::Daemon,
            vec![
                fake_request("hidden-answer", "Bash"),
                EventKind::PermissionResolved {
                    request: "hidden-answer".into(),
                    outcome: allow,
                    by: Resolver::Terminal,
                    decided_by: None,
                },
                fake_request("hidden-waiting", "Read"),
            ],
        )
        .unwrap();
    server
        .daemon
        .set_sharing(&native("other-person"), false)
        .unwrap();

    let mut phone = server.connect().await;
    assert_eq!(phone.hello().await.len(), 2);
    let ServerMsg::CatchUp {
        since_ms,
        until_ms,
        items,
        counts,
        history_limited,
    } = phone.recv().await
    else {
        panic!("expected catch-up after the list");
    };
    assert!(until_ms - since_ms >= 10);
    assert!(!history_limited);
    assert_eq!(
        counts,
        styr_core::phone::CatchUpCounts {
            answered: 1,
            expired: 1,
            waiting: 1
        }
    );
    assert_eq!(
        (
            items.answered[0].session.clone(),
            items.answered[0].request.as_str(),
            items.answered[0].title.as_str(),
            items.answered[0].by.as_str()
        ),
        (visible.clone(), "terminal", "Bash", "Terminal")
    );
    assert_eq!(items.answered[0].decision, "Answered");
    assert_eq!(
        (
            items.expired[0].session.clone(),
            items.expired[0].request.as_str(),
            items.expired[0].reason.as_str()
        ),
        (visible.clone(), "interrupted", "Cancelled")
    );
    assert_eq!(items.waiting[0].session, visible);
    assert!(items.waiting[0].question);
    assert!((since_ms..=until_ms).contains(&items.waiting[0].since_ms));
    phone.assert_no_catch_up().await;
    drop(phone);
    server.stop().await;
}

#[tokio::test]
async fn catch_up_skips_short_gaps_and_empty_long_gaps() {
    let home = tempfile::tempdir().unwrap();
    let db = Paths::in_dir(home.path()).db;
    let server = Server::open(&db);
    let (_, id) = share(&server, "short-gap", home.path()).await;
    let mut phone = server.connect().await;
    phone.hello().await;
    phone.disconnect().await;
    tokio::time::sleep(Duration::from_millis(10)).await;
    server
        .daemon
        .ingest(
            &SessionUpdate::for_native(native("short-gap")),
            EventSource::Hook,
            vec![fake_request("waiting", "Bash")],
        )
        .unwrap();
    let mut phone = server.connect().await;
    let (pending, short_gap) = phone.hello_with_gap().await;
    assert_eq!(pending[0].session, id);
    assert_eq!(short_gap, None);
    phone.assert_no_catch_up().await;
    phone.disconnect().await;
    // Hide the session before restarting, so there is no visible work to report.
    server
        .daemon
        .set_sharing(&native("short-gap"), false)
        .unwrap();
    server.stop().await;
    let server = Server::open_with_gap(&db, Duration::ZERO);
    let mut phone = server.connect().await;
    let (pending, empty_long_gap) = phone.hello_with_gap().await;
    assert!(pending.is_empty());
    assert!(
        empty_long_gap.is_some(),
        "an empty qualifying gap still has an identity"
    );
    phone.assert_no_catch_up().await;
    drop(phone);
    server.stop().await;
}

#[tokio::test]
async fn catch_up_presence_does_not_block_hello_or_disconnect_on_a_busy_database() {
    let home = tempfile::tempdir().unwrap();
    let db = Paths::in_dir(home.path()).db;
    let server = Server::open(&db);
    let (_, id) = share(&server, "busy-presence", home.path()).await;
    let mut first = server.connect().await;
    first.hello().await;
    server
        .daemon
        .ingest(
            &SessionUpdate::for_native(native("busy-presence")),
            EventSource::Hook,
            vec![fake_request("record-before-disconnect", "Bash")],
        )
        .unwrap();

    let writer = rusqlite::Connection::open(&db).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    let locked_at = tokio::time::Instant::now();
    let disconnected_after = timeout(Duration::from_secs(2), async {
        first.send(json!({"type":"list_sessions"})).await;
        // The request's own event can arrive first; skip anything before the list.
        loop {
            match first.recv().await {
                ServerMsg::Sessions { sessions, .. } => {
                    assert_eq!(sessions[0].id, id);
                    break;
                }
                _ => continue,
            }
        }
        let before = now_ms();
        first.disconnect().await;
        assert!(!server.daemon.is_device_live(DEVICE));
        before
    }).await.expect("phone must stay responsive while the presence writer is busy");

    tokio::time::sleep_until(locked_at + Duration::from_millis(1_200)).await;
    writer.execute_batch("ROLLBACK").unwrap();
    timeout(Duration::from_secs(3), async {
        loop {
            let at = writer
                .query_row(
                    "SELECT last_connected_ms FROM device_connections WHERE device_id = ?1
                     AND last_cursor = (SELECT seq FROM sqlite_sequence WHERE name = 'catch_up_events')",
                    [DEVICE],
                    |row| row.get::<_, i64>(0),
                )
                .ok();
            if at.is_some_and(|at| at >= disconnected_after) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("disconnect presence must reach the database after the lock is released");
    server.stop().await;
}

#[tokio::test]
async fn catch_up_reports_a_gap_when_the_presence_write_finishes_after_hello() {
    let home = tempfile::tempdir().unwrap();
    let db = Paths::in_dir(home.path()).db;
    let server = Server::open_with_gap(&db, Duration::ZERO);
    let (_, session) = share(&server, "late-presence", home.path()).await;
    let mut first = server.connect().await;
    first.hello().await;
    first.disconnect().await;
    server
        .daemon
        .ingest(
            &SessionUpdate::for_native(native("late-presence")),
            EventSource::Daemon,
            vec![
                fake_request("late-presence", "Bash"),
                EventKind::PermissionResolved {
                    request: "late-presence".into(),
                    outcome: PermissionOutcome::Cancelled,
                    by: Resolver::Daemon,
                    decided_by: None,
                },
            ],
        )
        .unwrap();

    let writer = rusqlite::Connection::open(&db).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    let locked_at = tokio::time::Instant::now();
    let mut phone = server.connect().await;
    assert_eq!(phone.hello_with_gap().await.1, None);
    tokio::time::sleep_until(locked_at + Duration::from_millis(650)).await;
    writer.execute_batch("ROLLBACK").unwrap();

    let ServerMsg::CatchUp { counts, items, .. } = phone.catch_up().await else {
        unreachable!()
    };
    assert_eq!(counts.expired, 1);
    assert_eq!(items.expired[0].session, session);
    phone.disconnect().await;

    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    let mut phone = server.connect().await;
    assert_eq!(phone.hello_with_gap().await.1, None);
    writer.execute_batch("ROLLBACK").unwrap();
    let ServerMsg::CatchUp { counts, .. } = phone.catch_up().await else {
        unreachable!()
    };
    assert_eq!(counts, styr_core::phone::CatchUpCounts::default());
    drop(phone);
    server.stop().await;
}

#[tokio::test]
async fn catch_up_includes_resolutions_committed_after_disconnect_with_the_same_or_earlier_wall_time()
 {
    let home = tempfile::tempdir().unwrap();
    let db = Paths::in_dir(home.path()).db;
    let server = Server::open_with_gap(&db, Duration::ZERO);
    let (_, session) = share(&server, "catch-up-cursor", home.path()).await;
    let mut store = Store::open(&db).unwrap();
    let reader = rusqlite::Connection::open(&db).unwrap();
    let mut first = server.connect().await;
    first.hello().await;
    for request in ["same-millisecond", "clock-corrected"] {
        store
            .append(
                &session,
                EventSource::Hook,
                fake_request(request, "Bash"),
                now_ms(),
            )
            .unwrap();
    }
    first.disconnect().await;
    let disconnected_ms: i64 = timeout(Duration::from_secs(3), async {
        loop {
            if let Ok(at) = reader.query_row(
                "SELECT last_connected_ms FROM device_connections
                 WHERE device_id = ?1 AND last_cursor =
                    (SELECT seq FROM sqlite_sequence WHERE name = 'catch_up_events')",
                [DEVICE],
                |row| row.get(0),
            ) {
                break at;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("disconnect cursor must include the earlier requests");
    for (request, at_ms) in [
        ("same-millisecond", disconnected_ms),
        ("clock-corrected", disconnected_ms - 60_000),
    ] {
        store
            .append(
                &session,
                EventSource::Daemon,
                EventKind::PermissionResolved {
                    request: request.into(),
                    outcome: PermissionOutcome::Cancelled,
                    by: Resolver::Daemon,
                    decided_by: None,
                },
                at_ms,
            )
            .unwrap();
    }
    let mut phone = server.connect().await;
    phone.hello().await;
    let ServerMsg::CatchUp { counts, items, .. } = phone.catch_up().await else {
        unreachable!()
    };
    assert_eq!(counts.expired, 2);
    assert_eq!(items.expired[0].request.as_str(), "clock-corrected");
    assert_eq!(items.expired[1].request.as_str(), "same-millisecond");
    drop(phone);
    server.stop().await;
}

#[tokio::test]
async fn catch_up_preserves_the_gap_across_restart_and_caps_items() {
    let home = tempfile::tempdir().unwrap();
    let db = Paths::in_dir(home.path()).db;
    let server = Server::open_with_gap(&db, Duration::from_millis(10));
    Store::open(&db)
        .unwrap()
        .insert_device(
            "other-phone",
            "Other phone",
            &auth::hash_secret(SECRET),
            now_ms(),
        )
        .unwrap();
    let (_, id) = share(&server, "persistent-gap", home.path()).await;
    let mut phone = server.connect().await;
    phone.hello().await;
    phone.disconnect().await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    let mut events = Vec::new();
    for i in 0..520 {
        let request = format!("request-{i}");
        events.push(fake_request(&request, "Bash"));
        events.push(EventKind::PermissionResolved {
            request: request.into(),
            outcome: PermissionOutcome::TimedOut,
            by: Resolver::Daemon,
            decided_by: None,
        });
    }
    // A later withdrawal of an already timed-out request should count only once.
    events.push(EventKind::PermissionResolved {
        request: "request-0".into(),
        outcome: PermissionOutcome::Cancelled,
        by: Resolver::Terminal,
        decided_by: None,
    });
    for (request, by, notice) in [
        ("remote", Resolver::Phone("other-phone".into()), None),
        (
            "learned",
            Resolver::Daemon,
            Some("Allowed by your rule: test"),
        ),
        (
            "policy",
            Resolver::Daemon,
            Some("Allowed by workspace rule `test`"),
        ),
        ("slack", Resolver::Phone("slack:U123".into()), None),
    ] {
        events.push(fake_request(request, "Bash"));
        events.push(EventKind::PermissionResolved {
            request: request.into(),
            outcome: PermissionOutcome::Selected {
                option: "allow".into(),
                kind: OptionKind::AllowOnce,
            },
            by,
            decided_by: None,
        });
        if let Some(text) = notice {
            events.push(EventKind::Notice {
                level: Level::Info,
                text: text.into(),
            });
        }
    }
    events.push(EventKind::TurnEnded {
        turn: None,
        reason: TurnEndReason::Interrupted,
        last_message: None,
    });
    server
        .daemon
        .ingest(
            &SessionUpdate::for_native(native("persistent-gap")),
            EventSource::Daemon,
            events,
        )
        .unwrap();
    server.stop().await;

    let server = Server::open_with_gap(&db, Duration::from_millis(10));
    let mut phone = server.connect().await;
    assert!(phone.hello().await.is_empty());
    let ServerMsg::CatchUp { counts, items, .. } = phone.recv().await else {
        panic!("expected catch-up after daemon restart");
    };
    assert_eq!(counts.expired, 520);
    assert_eq!(counts.answered, 4);
    assert_eq!(counts.waiting, 0);
    assert_eq!(items.expired.len(), 20);
    assert!(
        items
            .expired
            .iter()
            .all(|item| item.session == id && item.reason == "Timed out")
    );
    assert_eq!(
        items
            .answered
            .iter()
            .map(|item| item.by.as_str())
            .collect::<Vec<_>>(),
        ["Slack", "Workspace policy", "Learned rule", "Other phone"]
    );
    drop(phone);
    server.stop().await;
}

#[tokio::test]
async fn catch_up_waits_for_the_last_socket_to_disconnect() {
    let home = tempfile::tempdir().unwrap();
    let db = Paths::in_dir(home.path()).db;
    let server = Server::open_with_gap(&db, Duration::ZERO);
    let (_, id) = share(&server, "overlap", home.path()).await;
    let mut first = server.connect().await;
    first.hello().await;
    server
        .daemon
        .ingest(
            &SessionUpdate::for_native(native("overlap")),
            EventSource::Hook,
            vec![fake_request("waiting", "Bash")],
        )
        .unwrap();

    let mut second = server.connect().await;
    second.hello().await;
    second.assert_no_catch_up().await;
    first.disconnect().await;
    let mut third = server.connect().await;
    third.hello().await;
    third.assert_no_catch_up().await;
    second.disconnect().await;
    third.disconnect().await;

    let mut reconnected = server.connect().await;
    reconnected.hello().await;
    let ServerMsg::CatchUp { counts, items, .. } = reconnected.recv().await else {
        panic!("expected catch-up once all sockets had disconnected");
    };
    assert_eq!(counts.waiting, 1);
    assert_eq!(items.waiting[0].session, id);
    drop(reconnected);
    server.stop().await;
}

#[tokio::test]
async fn catch_up_survives_a_socket_dropped_during_the_initial_list() {
    let home = tempfile::tempdir().unwrap();
    let server = Server::open_with_gap(&Paths::in_dir(home.path()).db, Duration::ZERO);
    let (_, waiting) = share(&server, "retry-gap", home.path()).await;
    share(&server, "connected-work", home.path()).await;
    let mut first = server.connect().await;
    first.hello().await;
    first.disconnect().await;
    for i in 0..80 {
        server
            .daemon
            .set_sharing(&native(&format!("row-{i}-{}", "x".repeat(256))), true)
            .unwrap();
    }
    server
        .daemon
        .ingest(
            &SessionUpdate::for_native(native("retry-gap")),
            EventSource::Hook,
            vec![
                fake_request("first-gap", "Bash"),
                EventKind::PermissionResolved {
                    request: "first-gap".into(),
                    outcome: PermissionOutcome::Cancelled,
                    by: Resolver::Daemon,
                    decided_by: None,
                },
                fake_request("waiting", "Bash"),
            ],
        )
        .unwrap();

    // The oversized list cannot fit in the fake socket's 16 KiB buffer.
    let mut interrupted = server.connect_with_enrichment(true).await;
    assert!(matches!(interrupted.recv().await, ServerMsg::Hello { .. }));
    // Both events happen after the original reconnect, while the other socket is live.
    tokio::time::sleep(Duration::from_millis(5)).await;
    server
        .daemon
        .ingest(
            &SessionUpdate::for_native(native("connected-work")),
            EventSource::Daemon,
            vec![
                fake_request("connected-resolution", "Bash"),
                EventKind::PermissionResolved {
                    request: "connected-resolution".into(),
                    outcome: PermissionOutcome::Cancelled,
                    by: Resolver::Daemon,
                    decided_by: None,
                },
            ],
        )
        .unwrap();
    drop(interrupted);
    timeout(Duration::from_secs(3), async {
        while server.daemon.is_device_live(DEVICE) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    server
        .daemon
        .ingest(
            &SessionUpdate::for_native(native("connected-work")),
            EventSource::Daemon,
            vec![
                fake_request("second-gap", "Bash"),
                EventKind::PermissionResolved {
                    request: "second-gap".into(),
                    outcome: PermissionOutcome::Cancelled,
                    by: Resolver::Daemon,
                    decided_by: None,
                },
            ],
        )
        .unwrap();
    let mut retry = server.connect().await;
    retry.hello().await;
    let ServerMsg::CatchUp { counts, items, .. } = retry.catch_up().await else {
        unreachable!()
    };
    assert_eq!(counts.waiting, 1);
    assert_eq!(
        counts.expired, 2,
        "both gaps must survive, excluding connected work"
    );
    assert_eq!(items.expired[0].request.as_str(), "second-gap");
    assert_eq!(items.expired[1].request.as_str(), "first-gap");
    assert_eq!(items.waiting[0].session, waiting);
    retry.assert_no_catch_up().await;
    drop(retry);
    server.stop().await;
}

#[test]
fn catch_up_worker_yields_to_subscribe_and_rechecks_visibility_before_send() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let home = tempfile::tempdir().unwrap();
        let server = Server::open_with_gap(&Paths::in_dir(home.path()).db, Duration::ZERO);
        let (_, visible) = share(&server, "still-visible", home.path()).await;
        let (_, hidden) = share(&server, "hidden-before-send", home.path()).await;
        let mut first = server.connect().await;
        first.hello().await;
        first.disconnect().await;
        tokio::time::sleep(Duration::from_millis(5)).await;
        for name in ["still-visible", "hidden-before-send"] {
            server
                .daemon
                .ingest(
                    &SessionUpdate::for_native(native(name)),
                    EventSource::Daemon,
                    vec![
                        fake_request(name, "Bash"),
                        EventKind::PermissionResolved {
                            request: name.into(),
                            outcome: PermissionOutcome::Cancelled,
                            by: Resolver::Daemon,
                            decided_by: None,
                        },
                    ],
                )
                .unwrap();
        }
        let (entered, entry) = tokio::sync::oneshot::channel();
        let (release, gate) = std::sync::mpsc::channel();
        let worker = tokio::task::spawn_blocking(move || {
            let _ = entered.send(());
            let _ = gate.recv_timeout(Duration::from_secs(5));
        });
        entry.await.unwrap();

        let mut phone = server.connect_with_enrichment(true).await;
        assert!(matches!(phone.recv().await, ServerMsg::Hello { .. }));
        let ServerMsg::SessionsCore { sessions } = phone.recv().await else {
            panic!("expected initial list")
        };
        assert!(sessions.iter().any(|session| session.id == hidden));
        let head = sessions
            .iter()
            .find(|session| session.id == visible)
            .unwrap()
            .last_seq;
        phone.subscribe(&visible, head).await;
        loop {
            match phone.recv().await {
                ServerMsg::Subscribed { session, .. } if session == visible => break,
                ServerMsg::CatchUp { .. } => panic!("catch-up bypassed the blocked worker"),
                ServerMsg::Error { message, .. } => panic!("{message}"),
                _ => {}
            }
        }
        server
            .daemon
            .set_sharing(&native("hidden-before-send"), false)
            .unwrap();
        release.send(()).unwrap();
        worker.await.unwrap();
        let ServerMsg::CatchUp { counts, items, .. } = phone.catch_up().await else {
            unreachable!()
        };
        assert_eq!(counts.expired, 1);
        assert_eq!(items.expired[0].session, visible);
        drop(phone);
        server.stop().await;
    });
}

#[tokio::test]
async fn catch_up_reports_hook_disconnect_and_keyboard_menu_as_terminal_answers() {
    let home = tempfile::tempdir().unwrap();
    let server = Server::open_with_gap(&Paths::in_dir(home.path()).db, Duration::ZERO);
    let (script, session) = share(&server, "terminal-answers", home.path()).await;
    let native = native("terminal-answers");
    let launch = "keyboard-wrapper";
    let mut start = hook(script.start());
    start.launch_id = Some(launch.into());
    start.launched_by_styr = true;
    server.daemon.handle_hook(start).await;

    let requested = fake_request("hook-killed", "Bash");
    let EventKind::PermissionRequested {
        request, options, ..
    } = &requested
    else {
        unreachable!()
    };
    let hook_wait = server.daemon.wait_for_permission(
        session.clone(),
        request.clone(),
        options.clone(),
        Duration::from_secs(60),
    );
    server
        .daemon
        .ingest(
            &SessionUpdate::for_native(native.clone()),
            EventSource::Hook,
            vec![requested],
        )
        .unwrap();
    let mut first = server.connect().await;
    first.hello().await;
    first.disconnect().await;
    tokio::time::sleep(Duration::from_millis(5)).await;
    drop(hook_wait);
    server
        .daemon
        .terminal_prompt(
            launch,
            Some(TerminalPrompt {
                title: "Trust this folder?".into(),
                detail: home.path().to_string_lossy().into(),
                options: vec!["Yes, proceed".into(), "No, exit".into()],
                selected: 0,
                keys: vec![],
            }),
            None,
        )
        .unwrap();
    server.daemon.terminal_prompt(launch, None, None).unwrap();

    let daemon = server.daemon.clone();
    let attach = daemon.handle(Request::AttachTerminal {
        launch_id: launch.into(),
        agent: Some(AgentKind::Claude),
        cwd: None,
        level: styr_core::ipc::WRAPPER_LEVEL_MENU_OUTCOME,
    });
    tokio::pin!(attach);
    assert!(futures_util::poll!(&mut attach).is_pending());
    server
        .daemon
        .terminal_prompt(
            launch,
            Some(TerminalPrompt {
                title: "Run pwd?".into(),
                detail: "$ pwd".into(),
                options: vec!["Yes, proceed".into(), "No, exit".into()],
                selected: 0,
                keys: vec![],
            }),
            Some(RequestId::generate()),
        )
        .unwrap();
    let request = server.daemon.session_view(&native).unwrap().open_requests[0].clone();
    let answer = daemon.answer_permission(&session, &request, "opt-0", DEVICE.into());
    tokio::pin!(answer);
    assert!(futures_util::poll!(&mut answer).is_pending());
    let Response::AnswerTerminalMenu { attempt, .. } =
        timeout(Duration::from_secs(2), &mut attach).await.unwrap()
    else {
        panic!("expected a dispatched menu answer");
    };
    server.daemon.terminal_prompt(launch, None, None).unwrap();
    assert!(
        server.daemon.request_open(&session, &request),
        "the outcome is still in flight"
    );
    server
        .daemon
        .finish_menu_answer(
            launch,
            &attempt,
            styr_core::ipc::TerminalMenuOutcome::Failed,
        )
        .unwrap();
    assert!(answer.await.is_err());

    let mut phone = server.connect().await;
    phone.hello().await;
    let ServerMsg::CatchUp { counts, items, .. } = phone.catch_up().await else {
        unreachable!()
    };
    assert_eq!(counts.answered, 2);
    assert_eq!(counts.expired, 1);
    assert_eq!(items.expired[0].request, request);
    assert_eq!(items.expired[0].reason, "Terminal answer failed");
    assert!(
        items.answered.iter().all(|row| row.session == session
            && row.by == "Terminal"
            && row.decision == "Answered")
    );
    drop(phone);
    server.stop().await;
}

#[tokio::test]
async fn catch_up_includes_timed_out_questions_until_the_agent_moves_on() {
    let home = tempfile::tempdir().unwrap();
    let server = Server::open_with_gap(&Paths::in_dir(home.path()).db, Duration::ZERO);
    let (script, id) = share(&server, "terminal-wait", home.path()).await;
    let (_, seqs) = server
        .daemon
        .ingest(
            &SessionUpdate::for_native(native("terminal-wait")),
            EventSource::Hook,
            vec![
                fake_request("question", "AskUserQuestion"),
                EventKind::PermissionResolved {
                    request: "question".into(),
                    outcome: PermissionOutcome::TimedOut,
                    by: Resolver::Daemon,
                    decided_by: None,
                },
            ],
        )
        .unwrap();
    let at = server.daemon.events(&id, seqs[0] - 1, 1).unwrap()[0].at_ms;
    let mut first = server.connect().await;
    assert!(first.hello().await.is_empty());
    first.disconnect().await;
    let mut second = server.connect().await;
    second.hello().await;
    let ServerMsg::CatchUp { counts, items, .. } = second.catch_up().await else {
        unreachable!()
    };
    assert_eq!(counts.expired, 0);
    assert_eq!(counts.waiting, 1);
    let waiting = &items.waiting[0];
    assert_eq!(waiting.since_ms, at);
    assert!(waiting.terminal && waiting.question && waiting.title == "AskUserQuestion");
    server
        .daemon
        .handle_hook(hook(script.post_tool(
            "call",
            "Bash",
            json!({"command":"pwd"}),
            json!({}),
        )))
        .await;
    second.disconnect().await;
    let mut third = server.connect().await;
    third.hello().await;
    third.assert_no_catch_up().await;
    drop(third);
    server.stop().await;
}

#[tokio::test]
async fn catch_up_waiting_requires_permission_for_each_request() {
    use styrd::policy::{Mode, Role};

    let home = tempfile::tempdir().unwrap();
    let db = Paths::in_dir(home.path()).db;
    let server = Server::open_with_gap(&db, Duration::ZERO);
    let (_, session) = share(&server, "team-wait", home.path()).await;
    let mut store = Store::open(&db).unwrap();
    for (device, role) in [("viewer", Role::Viewer), ("member", Role::Member)] {
        store.add_person(device, device, role, now_ms()).unwrap();
        store
            .insert_device(device, device, &auth::hash_secret(SECRET), now_ms())
            .unwrap();
        store.link_device_to_person(device, Some(device)).unwrap();
    }
    store
        .set_session_started_by(&session, Some("member"))
        .unwrap();
    store.set_team_mode(Mode::Team).unwrap();
    drop(store);
    server
        .daemon
        .handle_as_test_owner(Request::AddWorkspace {
            path: home.path().to_path_buf(),
            name: Some("review".into()),
        })
        .await;
    server
        .daemon
        .handle_as_test_owner(Request::SetWorkspacePerson {
            workspace: "review".into(),
            person: "member".into(),
            approver: false,
            remove: false,
        })
        .await;
    for device in ["viewer", "member"] {
        let mut phone = server.connect_device(device, false, false).await;
        phone.hello().await;
        phone.disconnect().await;
    }
    server
        .daemon
        .ingest(
            &SessionUpdate::for_native(native("team-wait")),
            EventSource::Hook,
            vec![
                fake_request("restricted", "Bash"),
                fake_request("question", "AskUserQuestion"),
            ],
        )
        .unwrap();
    let mut viewer = server.connect_device("viewer", false, false).await;
    assert_eq!(viewer.hello().await.len(), 2);
    viewer.assert_no_catch_up().await;
    let mut member = server.connect_device("member", false, false).await;
    member.hello().await;
    let ServerMsg::CatchUp { counts, items, .. } = member.catch_up().await else {
        unreachable!()
    };
    assert_eq!(counts.waiting, 1);
    assert!(
        items.waiting[0].question,
        "the older approval requires an approver"
    );
    assert_eq!(items.waiting[0].session, session);
    drop(viewer);
    drop(member);
    server.stop().await;
}

#[tokio::test]
async fn phone_recovers_pending_requests_after_disconnect_and_sees_restart_cancellations() {
    let home = tempfile::tempdir().unwrap();
    let db = Paths::in_dir(home.path()).db;
    let server = Server::open(&db);
    let (script, id) = share(&server, "pending", home.path()).await;
    let mut phone = server.connect().await;
    phone.hello().await;
    let since = server.daemon.summary(&id).unwrap().unwrap().last_seq;
    phone.subscribe(&id, since).await;
    phone.backfill(&id).await;

    let daemon = server.daemon.clone();
    let wait = tokio::spawn(async move {
        daemon
            .handle_hook(hook(script.permission("Bash", json!({"command": "pwd"}))))
            .await
    });
    let approval = loop {
        if let ServerMsg::Event { event } = phone.recv().await
            && let EventKind::PermissionRequested { request, .. } = event.kind
        {
            break PendingRequest {
                session: event.session,
                request,
                seq: event.seq,
            };
        }
    };
    drop(phone);
    let mut phone = server.connect().await;
    assert_eq!(phone.hello().await, vec![approval.clone()]);
    phone.subscribe(&id, approval.seq).await;
    let (events, _, pending) = phone.backfill(&id).await;
    assert!(events.is_empty());
    assert_eq!(pending, vec![approval.clone()]);
    phone.answer(&approval, "allow").await;
    let reply = timeout(Duration::from_secs(5), wait)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        reply.stdout.unwrap()["hookSpecificOutput"]["decision"]["behavior"],
        "allow"
    );
    drop(phone);

    let (_, seqs) = server
        .daemon
        .ingest(
            &SessionUpdate::for_native(native("pending")),
            EventSource::Hook,
            vec![
                fake_request("approval-before-restart", "Bash"),
                fake_request("question-before-restart", "AskUserQuestion"),
            ],
        )
        .unwrap();
    let since = *seqs.last().unwrap();
    server.stop().await;

    let server = Server::open(&db);
    assert_ne!(
        server.daemon.summary(&id).unwrap().unwrap().status,
        styr_core::SessionStatus::NeedsApproval,
    );
    let mut phone = server.connect().await;
    assert!(phone.hello().await.is_empty());
    phone.subscribe(&id, since).await;
    let (history, last, pending) = phone.backfill(&id).await;
    assert!(pending.is_empty());
    assert_eq!(last, since + 2);
    assert_range(&history, since, last);
    let mut cancelled = vec![];
    for event in history {
        assert_eq!(event.source, EventSource::Daemon);
        let EventKind::PermissionResolved {
            request,
            outcome: PermissionOutcome::Cancelled,
            by: Resolver::Daemon,
            ..
        } = event.kind
        else {
            panic!("expected daemon cancellation: {:?}", event.kind);
        };
        cancelled.push(request);
    }
    assert_eq!(
        cancelled,
        ["approval-before-restart", "question-before-restart"].map(RequestId::from),
    );
    for (request, seq) in cancelled.into_iter().zip(seqs) {
        let pending = PendingRequest {
            session: id.clone(),
            request,
            seq,
        };
        phone.answer(&pending, "allow").await;
        loop {
            if let ServerMsg::Error { message, .. } = phone.recv().await {
                assert_eq!(message, "that request was already answered or closed");
                break;
            }
        }
    }
    drop(phone);
    server.stop().await;
}

#[tokio::test]
async fn phone_pending_requests_follow_team_session_visibility() {
    use styrd::policy::{Mode, Role};

    let home = tempfile::tempdir().unwrap();
    let db = Paths::in_dir(home.path()).db;
    let server = Server::open(&db);
    let mut store = Store::open(&db).unwrap();
    store
        .add_person("viewer", "Viewer", Role::Viewer, now_ms())
        .unwrap();
    store.link_device_to_person(DEVICE, Some("viewer")).unwrap();
    store.set_team_mode(Mode::Team).unwrap();
    drop(store);

    let visible = server.daemon.set_sharing(&native("visible"), true).unwrap();
    let hidden = server.daemon.set_sharing(&native("hidden"), true).unwrap();
    for name in ["visible", "hidden"] {
        server
            .daemon
            .ingest(
                &SessionUpdate::for_native(native(name)),
                EventSource::Hook,
                vec![fake_request(name, "Bash")],
            )
            .unwrap();
    }
    // Unsharing closes the stored request. A later local request stays private.
    server.daemon.set_sharing(&native("hidden"), false).unwrap();
    assert!(
        !server
            .daemon
            .request_open(&hidden, &RequestId::from("hidden"))
    );
    server
        .daemon
        .ingest(
            &SessionUpdate::for_native(native("hidden")),
            EventSource::Hook,
            vec![fake_request("local-only", "Bash")],
        )
        .unwrap();
    assert!(
        server
            .daemon
            .request_open(&hidden, &RequestId::from("local-only"))
    );

    let mut phone = server.connect().await;
    let ServerMsg::Hello {
        pending_requests, ..
    } = phone.recv().await
    else {
        panic!("expected hello");
    };
    let ServerMsg::Sessions { sessions } = phone.recv().await else {
        panic!("expected session list");
    };
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].id, visible);
    assert_eq!(
        pending_requests,
        vec![PendingRequest {
            session: visible.clone(),
            request: "visible".into(),
            seq: sessions[0].last_seq,
        }]
    );

    phone.subscribe(&hidden, 0).await;
    assert!(
        matches!(phone.recv().await, ServerMsg::Error { message, .. }
        if message == format!("unknown session {hidden}"))
    );
    phone.subscribe(&visible, sessions[0].last_seq).await;
    let (events, _, pending) = phone.backfill(&visible).await;
    assert!(events.is_empty());
    assert_eq!(pending, pending_requests);
    drop(phone);
    server.stop().await;
}

#[tokio::test(start_paused = true)]
async fn phone_heartbeat_reaps_silent_connection_and_keeps_pong_peer_live() {
    let home = tempfile::tempdir().unwrap();
    let server = Server::open(&Paths::in_dir(home.path()).db);
    let mut silent = server.connect().await;
    silent.hello().await;
    assert!(server.daemon.is_device_live(DEVICE));

    // The vanished phone never reads the pings or sends any other frames.
    timeout(Duration::from_secs(65), async {
        while server.daemon.is_device_live(DEVICE) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("idle socket should no longer suppress push");
    assert!(matches!(
        silent.0.next().await.unwrap().unwrap(),
        Message::Ping(_)
    ));

    let mut active = server.connect().await;
    active.hello().await;
    // Survive a full idle window by replying to server pings.
    for _ in 0..4 {
        let ping = timeout(Duration::from_secs(25), active.0.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let Message::Ping(bytes) = ping else {
            panic!("expected ping: {ping:?}")
        };
        active.0.send(Message::Pong(bytes)).await.unwrap();
        assert!(server.daemon.is_device_live(DEVICE));
    }
    drop(active);
    drop(silent);
    server.stop().await;
}

fn closed_requests(events: &[Event]) -> Vec<RequestId> {
    events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::PermissionResolved {
                request,
                outcome: PermissionOutcome::Cancelled,
                by: Resolver::Daemon,
                ..
            } => Some(request.clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn a_turn_that_ends_with_an_unanswered_question_closes_it_in_the_history() {
    let home = tempfile::tempdir().unwrap();
    let db = Paths::in_dir(home.path()).db;
    let server = Server::open(&db);
    let (_script, id) = share(&server, "interrupted", home.path()).await;
    let update = SessionUpdate::for_native(native("interrupted"));
    server
        .daemon
        .ingest(
            &update,
            EventSource::Hook,
            vec![fake_request("asked", "AskUserQuestion")],
        )
        .unwrap();
    // Answered (or interrupted) in the terminal: no answer of its own, the turn ends.
    server
        .daemon
        .ingest(
            &update,
            EventSource::Hook,
            vec![EventKind::TurnEnded {
                turn: None,
                reason: TurnEndReason::Interrupted,
                last_message: None,
            }],
        )
        .unwrap();
    let events = server.daemon.events(&id, 0, 1000).unwrap();
    assert_eq!(closed_requests(&events), [RequestId::from("asked")]);
    let closed = events
        .iter()
        .position(|e| matches!(e.kind, EventKind::PermissionResolved { .. }))
        .unwrap();
    assert!(matches!(
        events[closed + 1].kind,
        EventKind::TurnEnded { .. }
    ));
    let mut phone = server.connect().await;
    assert!(phone.hello().await.is_empty());
    server.stop().await;
}

#[tokio::test]
async fn permission_regression_automation_respects_sharing_and_questions() {
    use styr_core::team::ApprovalLevel;

    let home = tempfile::tempdir().unwrap();
    let server = Server::open(&Paths::in_dir(home.path()).db);
    let daemon = &server.daemon;
    let mut store = Store::open(&Paths::in_dir(home.path()).db).unwrap();
    store
        .add_person("owner", "Owner", styrd::policy::Role::Owner, now_ms())
        .unwrap();
    store.link_device_to_person(DEVICE, Some("owner")).unwrap();
    store.set_team_mode(styrd::policy::Mode::Team).unwrap();
    drop(store);
    assert_eq!(
        daemon
            .handle_as_test_owner(Request::AddWorkspace {
                path: home.path().to_path_buf(),
                name: Some("review".into()),
            })
            .await,
        Response::Ok,
    );
    assert_eq!(
        daemon
            .handle_as_test_owner(Request::AddWorkspaceRule {
                workspace: "review".into(),
                tool_kind: "any".into(),
                prefix: None,
                level: ApprovalLevel::AutoAllow,
                allow_shell_chaining: false,
            })
            .await,
        Response::Ok,
    );

    let cwd = home.path().to_str().unwrap();
    let private = ClaudeScript::new("private", cwd);
    daemon.handle_hook(hook(private.start())).await;
    let reply = timeout(
        Duration::from_secs(5),
        daemon.handle_hook(hook(private.permission("Bash", json!({"command": "pwd"})))),
    )
    .await
    .unwrap();
    assert!(reply.stdout.is_none());

    assert_eq!(
        daemon
            .share_launch("deferred", true, None, None, None)
            .unwrap(),
        0,
    );
    let wrapped = ClaudeScript::new("deferred-share", cwd);
    let mut ask = hook(wrapped.permission("Bash", json!({"command": "pwd"})));
    ask.launched_by_styr = true;
    ask.launch_id = Some("deferred".into());
    let reply = timeout(Duration::from_secs(5), daemon.handle_hook(ask))
        .await
        .unwrap();
    assert_eq!(
        reply.stdout.unwrap()["hookSpecificOutput"]["decision"]["behavior"],
        "allow"
    );
    let summary = daemon.session_view(&native("deferred-share")).unwrap();
    assert!(summary.shared);
    let history = daemon.events(&summary.id, 0, 100).unwrap();
    assert_eq!(
        history
            .iter()
            .map(|event| event.kind.name())
            .collect::<Vec<_>>(),
        [
            "sharing_changed",
            "permission_requested",
            "permission_resolved",
            "notice"
        ]
    );

    let (script, id) = share(&server, "question", home.path()).await;
    for level in [ApprovalLevel::AutoAllow, ApprovalLevel::Deny] {
        if level == ApprovalLevel::Deny {
            assert_eq!(
                daemon
                    .handle_as_test_owner(Request::AddWorkspaceRule {
                        workspace: "review".into(),
                        tool_kind: "other".into(),
                        prefix: Some("AskUserQuestion".into()),
                        level,
                        allow_shell_chaining: false,
                    })
                    .await,
                Response::Ok,
            );
        }
        let mut phone = server.connect().await;
        phone.hello().await;
        phone
            .subscribe(&id, daemon.summary(&id).unwrap().unwrap().last_seq)
            .await;
        phone.backfill(&id).await;
        let ask = hook(script.permission(
            "AskUserQuestion",
            json!({"questions": [
                {"question": "Which colour?", "options": [{"label": "Blue"}]}
            ]}),
        ));
        let daemon = daemon.clone();
        let wait = tokio::spawn(async move { daemon.handle_hook(ask).await });
        let approval = loop {
            if let ServerMsg::Event { event } = phone.recv().await
                && let EventKind::PermissionRequested { request, .. } = event.kind
            {
                break PendingRequest {
                    session: event.session,
                    request,
                    seq: event.seq,
                };
            }
        };
        assert!(
            server
                .daemon
                .request_open(&approval.session, &approval.request)
        );
        assert!(!wait.is_finished());
        phone
            .answer(&approval, r#"answer:{"Which colour?":"Blue"}"#)
            .await;
        let reply = timeout(Duration::from_secs(5), wait)
            .await
            .unwrap()
            .unwrap();
        let decision = &reply.stdout.unwrap()["hookSpecificOutput"]["decision"];
        assert_eq!(decision["updatedInput"]["answers"]["Which colour?"], "Blue");
    }
    server.stop().await;
}

#[tokio::test]
async fn permission_regression_team_terminal_controls_require_an_approver() {
    use styrd::policy::{Mode, Role};

    let home = tempfile::tempdir().unwrap();
    let db = Paths::in_dir(home.path()).db;
    let server = Server::open(&db);
    let (_, session) = share(&server, "member-session", home.path()).await;
    let mut store = Store::open(&db).unwrap();
    for (device, role) in [("member", Role::Member), ("approver", Role::Approver)] {
        store.add_person(device, device, role, now_ms()).unwrap();
        store
            .insert_device(device, device, &auth::hash_secret(SECRET), now_ms())
            .unwrap();
        store.link_device_to_person(device, Some(device)).unwrap();
    }
    store
        .set_session_started_by(&session, Some("member"))
        .unwrap();
    store.set_team_mode(Mode::Team).unwrap();
    drop(store);
    assert_eq!(
        server
            .daemon
            .handle_as_test_owner(Request::AddWorkspace {
                path: home.path().to_path_buf(),
                name: Some("review".into()),
            })
            .await,
        Response::Ok
    );
    for device in ["member", "approver"] {
        assert_eq!(
            server
                .daemon
                .handle_as_test_owner(Request::SetWorkspacePerson {
                    workspace: "review".into(),
                    person: device.into(),
                    approver: device == "approver",
                    remove: false,
                })
                .await,
            Response::Ok
        );
    }
    let mut phone = server.connect_device("member", false, false).await;
    phone.hello().await;
    for msg in [
        json!({"type": "terminal_input", "session": session, "data": "YQ=="}),
        json!({"type": "command", "session": session, "command": {"type": "press_keys", "keys": ["a"]}}),
        json!({"type": "command", "session": session, "command": {"type": "set_mode", "mode": "default"}}),
    ] {
        phone.send(msg).await;
        loop {
            if let ServerMsg::Error { message, .. } = phone.recv().await {
                assert!(
                    message.contains("requires a workspace approver or owner"),
                    "{message}"
                );
                break;
            }
        }
    }
    let (_, seqs) = server
        .daemon
        .ingest(
            &SessionUpdate::for_native(native("member-session")),
            EventSource::Pty,
            vec![fake_request("menu", "Bash")],
        )
        .unwrap();
    let pending = PendingRequest {
        session: session.clone(),
        request: "menu".into(),
        seq: seqs[0],
    };
    phone.answer(&pending, "allow").await;
    loop {
        if let ServerMsg::Error { message, .. } = phone.recv().await {
            assert!(
                message.contains("requires a workspace approver or owner"),
                "{message}"
            );
            break;
        }
    }
    let mut approver = server.connect_device("approver", false, false).await;
    approver.hello().await;
    approver.answer(&pending, "allow").await;
    loop {
        if let ServerMsg::Error { id, message } = approver.recv().await {
            // Policy accepted it. This synthetic card has no wrapper to deliver it to.
            assert_eq!(id.as_deref(), Some("permission-menu"));
            assert!(message.contains("no longer waiting"), "{message}");
            break;
        }
    }
    drop(phone);
    drop(approver);
    server.stop().await;
}

#[tokio::test]
async fn permission_regression_a_late_resolution_cannot_replace_the_first() {
    let home = tempfile::tempdir().unwrap();
    let db = Paths::in_dir(home.path()).db;
    let server = Server::open(&db);
    let (script, session) = share(&server, "one-outcome", home.path()).await;
    let mut phone = server.connect().await;
    phone.hello().await;
    phone
        .subscribe(
            &session,
            server.daemon.summary(&session).unwrap().unwrap().last_seq,
        )
        .await;
    phone.backfill(&session).await;
    let daemon = server.daemon.clone();
    let wait = tokio::spawn(async move {
        daemon
            .handle_hook(hook(script.permission("Bash", json!({"command": "pwd"}))))
            .await
    });
    let request = loop {
        if let ServerMsg::Event { event } = phone.recv().await
            && let EventKind::PermissionRequested { request, .. } = event.kind
        {
            break request;
        }
    };
    let update = SessionUpdate::for_native(native("one-outcome"));
    let (_, seqs) = server
        .daemon
        .ingest(
            &update,
            EventSource::Hook,
            vec![EventKind::TurnEnded {
                turn: None,
                reason: TurnEndReason::Interrupted,
                last_message: None,
            }],
        )
        .unwrap();
    let reply = timeout(Duration::from_secs(5), wait)
        .await
        .unwrap()
        .unwrap();
    assert!(reply.stdout.is_none());
    let late = EventKind::PermissionResolved {
        request: request.clone(),
        outcome: PermissionOutcome::Selected {
            option: "allow".into(),
            kind: OptionKind::AllowOnce,
        },
        by: Resolver::Terminal,
        decided_by: None,
    };
    assert!(
        server
            .daemon
            .ingest(&update, EventSource::Hook, vec![late.clone()])
            .unwrap()
            .1
            .is_empty()
    );
    let mut observed = Vec::new();
    while observed.len() < 2 {
        if let ServerMsg::Event { event } = phone.recv().await {
            observed.push(event);
        }
    }
    assert_eq!(
        observed.iter().map(|event| event.seq).collect::<Vec<_>>(),
        seqs
    );
    assert!(matches!(&observed[0].kind, EventKind::PermissionResolved {
        request: id, outcome: PermissionOutcome::Cancelled, by: Resolver::Daemon,
        ..
    } if id == &request));
    assert!(matches!(&observed[1].kind, EventKind::TurnEnded { .. }));
    drop(phone);
    server.stop().await;

    let server = Server::open(&db);
    let daemon = server.daemon.clone();
    let reused = fake_request(request.as_str(), "Bash");
    assert!(
        daemon
            .ingest(
                &update,
                EventSource::Hook,
                vec![reused.clone(), late.clone()]
            )
            .unwrap()
            .1
            .is_empty()
    );
    assert_eq!(
        closed_requests(&daemon.events(&session, 0, 100).unwrap()),
        [request.clone()]
    );
    let other = native("other-outcome");
    let other_id = daemon.set_sharing(&other, true).unwrap();
    let EventKind::PermissionRequested { options, .. } = &reused else {
        unreachable!();
    };
    let wait = daemon.wait_for_permission(
        other_id.clone(),
        request.clone(),
        options.clone(),
        Duration::from_secs(5),
    );
    let update = SessionUpdate::for_native(other);
    daemon
        .ingest(&update, EventSource::Hook, vec![reused])
        .unwrap();
    let answer = daemon.answer_permission(&other_id, &request, "allow", DEVICE.into());
    tokio::pin!(answer);
    // Let the phone offer its selection, then commit a terminal outcome before
    // the hook waiter can persist the phone's selection.
    assert!(futures_util::poll!(&mut answer).is_pending());
    daemon
        .ingest(&update, EventSource::Hook, vec![late.clone()])
        .unwrap();
    assert_eq!(wait.await, PermissionOutcome::Cancelled);
    assert!(
        answer
            .await
            .unwrap_err()
            .contains("already answered or closed")
    );
    let outcomes: Vec<_> = daemon
        .events(&other_id, 0, 100)
        .unwrap()
        .into_iter()
        .filter_map(|event| {
            matches!(event.kind, EventKind::PermissionResolved { .. }).then_some(event.kind)
        })
        .collect();
    assert_eq!(outcomes, [late]);
    server.stop().await;
}

#[tokio::test]
async fn permission_regression_list_activity_follows_open_requests_and_timeouts() {
    let home = tempfile::tempdir().unwrap();
    let server = Server::open(&Paths::in_dir(home.path()).db);
    let (_, session) = share(&server, "permission-titles", home.path()).await;
    let update = SessionUpdate::for_native(native("permission-titles"));
    let daemon = &server.daemon;
    let activity = || daemon.summary(&session).unwrap().unwrap().activity.unwrap();
    let ingest = |events| daemon.ingest(&update, EventSource::Hook, events).unwrap();
    let resolution = |request, outcome| EventKind::PermissionResolved {
        request: RequestId::from(request),
        outcome,
        by: Resolver::Daemon,
        decided_by: None,
    };
    ingest(vec![
        fake_request("older", "Edit a file"),
        fake_request("newest", "List files"),
    ]);
    assert_eq!(activity(), "List files");
    ingest(vec![resolution("newest", PermissionOutcome::Cancelled)]);
    assert_eq!(activity(), "Edit a file");
    ingest(vec![
        fake_request("later", "Read a file"),
        resolution("older", PermissionOutcome::TimedOut),
    ]);
    assert_eq!(activity(), "Read a file");
    ingest(vec![resolution("later", PermissionOutcome::Cancelled)]);
    assert_eq!(activity(), "In the terminal: Edit a file");
    server.stop().await;
}

#[tokio::test]
async fn review_perms_late_completion_leaves_the_other_hook_answerable() {
    let home = tempfile::tempdir().unwrap();
    let server = Server::open(&Paths::in_dir(home.path()).db);
    for (name, second_command) in [("different-input", "ls"), ("same-input", "pwd")] {
        let (script, session) = share(&server, name, home.path()).await;
        let daemon = &server.daemon;
        let first = daemon.handle_hook(hook(script.permission("Bash", json!({"command": "pwd"}))));
        let second = daemon.handle_hook(hook(
            script.permission("Bash", json!({"command": second_command})),
        ));
        tokio::pin!(first, second);
        assert!(futures_util::poll!(&mut first).is_pending());
        let first_id = daemon.session_view(&native(name)).unwrap().open_requests[0].clone();
        assert!(futures_util::poll!(&mut second).is_pending());
        let second_id = daemon
            .session_view(&native(name))
            .unwrap()
            .open_requests
            .into_iter()
            .find(|r| r != &first_id)
            .unwrap();
        let (answer, first) = timeout(Duration::from_secs(5), async {
            tokio::join!(
                daemon.answer_permission(&session, &first_id, "allow", DEVICE.into()),
                first
            )
        })
        .await
        .unwrap();
        answer.unwrap();
        assert!(first.stdout.is_some());
        daemon
            .handle_hook(hook(script.post_tool(
                "first",
                "Bash",
                json!({"command":"pwd"}),
                json!({"stdout":"ok"}),
            )))
            .await;
        assert!(daemon.request_open(&session, &second_id));
        let (answer, second) = timeout(Duration::from_secs(5), async {
            tokio::join!(
                daemon.answer_permission(&session, &second_id, "deny", DEVICE.into()),
                second
            )
        })
        .await
        .unwrap();
        answer.unwrap();
        assert_eq!(
            second.stdout.unwrap()["hookSpecificOutput"]["decision"]["behavior"],
            "deny"
        );
    }
    server.stop().await;
}

async fn review_team_member(server: &Server, db: &Path, cwd: &Path) {
    use styrd::policy::{Mode, Role};
    let mut store = Store::open(db).unwrap();
    store
        .add_person("member", "Member", Role::Member, now_ms())
        .unwrap();
    store.link_device_to_person(DEVICE, Some("member")).unwrap();
    store.set_team_mode(Mode::Team).unwrap();
    drop(store);
    for request in [
        Request::AddWorkspace {
            path: cwd.to_path_buf(),
            name: Some("review".into()),
        },
        Request::SetWorkspacePerson {
            workspace: "review".into(),
            person: "member".into(),
            approver: false,
            remove: false,
        },
    ] {
        assert_eq!(server.daemon.handle_as_test_owner(request).await, Response::Ok);
    }
}

async fn review_wrapped_session(
    server: &Server,
    db: &Path,
    cwd: &Path,
    name: &str,
) -> (ClaudeScript, SessionId) {
    let (script, session) = share(server, name, cwd).await;
    Store::open(db)
        .unwrap()
        .set_session_started_by(&session, Some("member"))
        .unwrap();
    let mut start = hook(script.start());
    start.launch_id = Some(name.into());
    start.launched_by_styr = true;
    server.daemon.handle_hook(start).await;
    (script, session)
}

async fn ready_permission_phone(
    server: &Server,
    device: &str,
    session: &SessionId,
) -> (Phone, u64) {
    let mut phone = server.connect_device(device, false, false).await;
    phone.hello().await;
    let cursor = server.daemon.summary(session).unwrap().unwrap().last_seq;
    phone.subscribe(session, cursor).await;
    phone.backfill(session).await;
    (phone, cursor)
}

async fn next_decided_permission(phone: &mut Phone) -> (OptionKind, Option<PermissionDecision>) {
    loop {
        if let ServerMsg::Event { event } = phone.recv().await
            && let EventKind::PermissionResolved {
                outcome: PermissionOutcome::Selected { kind, .. },
                by: Resolver::Daemon,
                decided_by,
                ..
            } = event.kind
        {
            return (kind, decided_by);
        }
    }
}

#[tokio::test]
async fn permission_decision_workspace_rule_stays_in_its_workspace() {
    use styr_core::team::ApprovalLevel;
    use styrd::policy::Role;
    let home = tempfile::tempdir().unwrap();
    let db = Paths::in_dir(home.path()).db;
    let server = Server::open(&db);
    review_team_member(&server, &db, home.path()).await;
    let mut store = Store::open(&db).unwrap();
    store
        .add_person("other", "Other", Role::Viewer, now_ms())
        .unwrap();
    store
        .insert_device(
            "other-phone",
            "Other phone",
            &auth::hash_secret(SECRET),
            now_ms(),
        )
        .unwrap();
    store
        .link_device_to_person("other-phone", Some("other"))
        .unwrap();
    drop(store);
    for (prefix, level) in [
        ("cargo fmt", ApprovalLevel::AutoAllow),
        ("cargo build", ApprovalLevel::Deny),
    ] {
        assert_eq!(
            server
                .daemon
                .handle_as_test_owner(Request::AddWorkspaceRule {
                    workspace: "review".into(),
                    tool_kind: "execute".into(),
                    prefix: Some(prefix.into()),
                    level,
                    allow_shell_chaining: false,
                })
                .await,
            Response::Ok
        );
    }
    let (script, session) =
        review_wrapped_session(&server, &db, home.path(), "rule-explanation").await;
    let (mut member, cursor) = ready_permission_phone(&server, DEVICE, &session).await;
    let (mut outside, _) = ready_permission_phone(&server, "other-phone", &session).await;
    for (command, expected) in [
        ("cargo fmt", OptionKind::AllowOnce),
        ("cargo build", OptionKind::RejectOnce),
    ] {
        server
            .daemon
            .handle_hook(hook(script.permission("Bash", json!({"command": command}))))
            .await;
        let (kind, decision) = next_decided_permission(&mut member).await;
        let decision = decision.expect("workspace member can see the matching rule");
        assert_eq!(kind, expected);
        assert_eq!(decision.kind, PermissionDecisionKind::WorkspaceRule);
        assert_eq!(decision.scope, PermissionDecisionScope::Workspace);
        assert_eq!(decision.scope_name, "review");
        assert!(decision.workspace_id.is_some());
        assert!(decision.text.contains(command), "{decision:?}");
        assert_eq!(
            decision.destination,
            Some(PermissionDecisionDestination::WorkspaceRules)
        );
        assert_eq!(
            next_decided_permission(&mut outside).await,
            (expected, None)
        );
    }
    // Historical notices predate scoped metadata and may carry private rule text.
    server
        .daemon
        .ingest(
            &SessionUpdate::for_native(native("rule-explanation")),
            EventSource::Daemon,
            vec![EventKind::Notice {
                level: Level::Info,
                text: "Allowed by workspace rule `private historical rule`".into(),
            }],
        )
        .unwrap();
    drop(outside);
    let mut outside = server.connect_device("other-phone", false, false).await;
    outside.hello().await;
    outside.subscribe(&session, cursor).await;
    let (events, _, _) = outside.backfill(&session).await;
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(
                e.kind,
                EventKind::PermissionResolved {
                    decided_by: None,
                    ..
                }
            ))
            .count(),
        2
    );
    assert!(events.iter().any(|e| matches!(&e.kind, EventKind::Notice { text, .. } if text == "Allowed by workspace rules")));
    assert!(
        !serde_json::to_string(&events)
            .unwrap()
            .contains("private historical rule")
    );
    outside.send(json!({
        "type": "subscribe", "session": session, "since_seq": 0, "tail": 128
    })).await;
    loop {
        if let ServerMsg::HistoryWindow { events, complete, .. } = outside.recv().await
            && complete
        {
            assert!(events.iter().any(|e| matches!(
                e.kind, EventKind::PermissionResolved { decided_by: None, .. }
            )));
            assert!(!serde_json::to_string(&events).unwrap().contains("private historical rule"));
            break;
        }
    }
    drop((member, outside));
    server.stop().await;
}

#[tokio::test]
async fn permission_decision_open_explains_the_effective_workspace_gate() {
    use styr_core::team::ApprovalLevel;
    let home = tempfile::tempdir().unwrap();
    let db = Paths::in_dir(home.path()).db;
    let server = Server::open(&db);
    review_team_member(&server, &db, home.path()).await;
    assert_eq!(
        server
            .daemon
            .handle_as_test_owner(Request::AddWorkspaceRule {
                workspace: "review".into(),
                tool_kind: "execute".into(),
                prefix: Some("cargo fmt".into()),
                level: ApprovalLevel::Approver,
                allow_shell_chaining: false,
            })
            .await,
        Response::Ok
    );
    let (script, session) =
        review_wrapped_session(&server, &db, home.path(), "open-explanation").await;
    let nested = home.path().join("nested");
    std::fs::create_dir(&nested).unwrap();
    assert_eq!(
        server.daemon.handle_as_test_owner(Request::AddWorkspace {
            path: nested.clone(), name: Some("nested".into()),
        }).await,
        Response::Ok
    );
    let (mut phone, _) = ready_permission_phone(&server, DEVICE, &session).await;
    for (command, folder, matching_rule) in [
        ("cargo fmt", home.path(), true),
        ("cargo build", home.path(), false),
        ("cargo fmt", nested.as_path(), false),
    ] {
        let daemon = server.daemon.clone();
        let mut request = hook(script.permission("Bash", json!({"command": command})));
        request.payload["cwd"] = json!(folder);
        let pending = tokio::spawn(async move { daemon.handle_hook(request).await });
        loop {
            if let ServerMsg::Event { event } = phone.recv().await
                && let EventKind::PermissionRequested {
                    request,
                    decided_by,
                    ..
                } = event.kind
            {
                if matching_rule {
                    let decision = decided_by.expect("the workspace rule requires an approver");
                    assert_eq!(decision.kind, PermissionDecisionKind::WorkspaceRule);
                    assert!(decision.text.contains("Requires an approver or team owner"));
                    assert_eq!(decision.scope_name, "review");
                } else {
                    assert!(decided_by.is_none(), "the default gate needs no explanation");
                }
                assert!(server.daemon.request_open(&session, &request));
                server
                    .daemon
                    .answer_permission(&session, &request, "allow", DEVICE.into())
                    .await
                    .unwrap();
                break;
            }
        }
        assert!(pending.await.unwrap().stdout.is_some());
    }
    drop(phone);
    server.stop().await;
}

#[tokio::test]
async fn permission_decision_learned_approval() {
    let home = tempfile::tempdir().unwrap();
    let repo = home.path().canonicalize().unwrap().join("example");
    std::fs::create_dir(&repo).unwrap();
    let db = Paths::in_dir(home.path()).db;
    let server = Server::open(&db);
    rusqlite::Connection::open(&db).unwrap().execute(
        "INSERT INTO allow_rules (repo, kind, key, created_ms) VALUES (?1, 'execute', 'cargo test', 1)",
        [repo.to_str().unwrap()],
    ).unwrap();
    let (script, session) = share(&server, "learned-explanation", &repo).await;
    let (mut phone, _) = ready_permission_phone(&server, DEVICE, &session).await;
    server
        .daemon
        .handle_hook(hook(
            script.permission("Bash", json!({"command": "cargo test -q"})),
        ))
        .await;
    let (kind, decision) = next_decided_permission(&mut phone).await;
    let decision = decision.unwrap();
    assert_eq!(kind, OptionKind::AllowOnce);
    assert_eq!(decision.kind, PermissionDecisionKind::LearnedApproval);
    assert_eq!(decision.scope, PermissionDecisionScope::Repo);
    assert_eq!(decision.scope_name, "example");
    assert_eq!(decision.text, "Allowed by your rule ‘cargo test’");
    assert_eq!(
        decision.destination,
        Some(PermissionDecisionDestination::AlwaysAllow)
    );
    drop(phone);
    server.stop().await;
}

#[tokio::test]
async fn permission_decision_night_guard_and_plan() {
    let home = tempfile::tempdir().unwrap();
    let repo = home.path().canonicalize().unwrap().join("example");
    std::fs::create_dir(&repo).unwrap();
    let db = Paths::in_dir(home.path()).db;
    let server = Server::open(&db);
    rusqlite::Connection::open(&db).unwrap().execute(
        "INSERT INTO nights (id, name, folder, kind, title, state, machine, plan_yaml, plan_sha256, created_ms)
         VALUES ('night-1', 'verify', ?1, 'explore', 'Verify', 'building', 'test', ?2, '', 1)",
        [repo.to_str().unwrap(), "kind: explore\ndirection: Verify\nagents: { claude: 1 }\nunattended: { allow: ['cargo test'] }\n"],
    ).unwrap();
    let (script, session) = share(&server, "night-explanation", &repo).await;
    server
        .daemon
        .register_night_session_for_test("night-1", &session, &repo)
        .unwrap();
    let (mut phone, _) = ready_permission_phone(&server, DEVICE, &session).await;
    for (command, expected, source) in [
        (
            "git status",
            OptionKind::AllowOnce,
            PermissionDecisionKind::NightGuard,
        ),
        (
            "cargo test",
            OptionKind::AllowOnce,
            PermissionDecisionKind::NightPlan,
        ),
        (
            "cargo fmt",
            OptionKind::RejectOnce,
            PermissionDecisionKind::NightPlan,
        ),
    ] {
        server
            .daemon
            .handle_hook(hook(script.permission("Bash", json!({"command": command}))))
            .await;
        let (kind, decision) = next_decided_permission(&mut phone).await;
        let decision = decision.unwrap();
        assert_eq!(kind, expected);
        assert_eq!(decision.kind, source);
        assert_eq!(decision.scope_name, "example");
        if source == PermissionDecisionKind::NightPlan {
            assert!(decision.text.contains("the night plan"));
            assert!(decision.change_at.contains(".styrman/nights/verify.yaml"));
        } else {
            assert!(decision.text.contains("the night guard"));
        }
    }
    drop(phone);
    server.stop().await;
}

#[tokio::test]
async fn permission_decision_night_menu_keeps_its_phone_resolver() {
    let home = tempfile::tempdir().unwrap();
    let server = Server::open(&Paths::in_dir(home.path()).db);
    let name = "night-menu-explanation";
    let (script, session) = share(&server, name, home.path()).await;
    let mut start = hook(script.start());
    start.launch_id = Some(name.into());
    start.launched_by_styr = true;
    server.daemon.handle_hook(start).await;
    let (mut phone, _) = ready_permission_phone(&server, DEVICE, &session).await;
    let daemon = server.daemon.clone();

    let attach = daemon.handle(Request::AttachTerminal {
        launch_id: name.into(),
        agent: Some(AgentKind::Claude),
        cwd: None,
        level: styr_core::ipc::WRAPPER_LEVEL_MENU_OUTCOME,
    });
    tokio::pin!(attach);
    assert!(futures_util::poll!(&mut attach).is_pending());
    daemon.terminal_prompt(name, Some(TerminalPrompt {
        title: "Run cargo fmt?".into(),
        detail: "$ cargo fmt".into(),
        options: vec!["Yes, proceed".into(), "No, exit".into()],
        selected: 0,
        keys: vec![],
    }), Some(RequestId::generate())).unwrap();
    let request = daemon.session_view(&native(name)).unwrap().open_requests[0].clone();
    let decision = PermissionDecision {
        kind: PermissionDecisionKind::NightPlan,
        text: "Denied by the night plan".into(),
        scope: PermissionDecisionScope::Repo,
        scope_name: "example".into(),
        workspace_id: None,
        change_at: ".styrman/nights/verify.yaml".into(),
        changed_by: "a maintainer of the night plan".into(),
        destination: None,
    };
    {
        let answer = daemon.resolve_screen_permission(
            &session, &request, "opt-1", "night".into(), false, None, Some(decision.clone()),
        );
        tokio::pin!(answer);
        assert!(futures_util::poll!(&mut answer).is_pending());
        let Response::AnswerTerminalMenu { attempt, .. } =
            timeout(Duration::from_secs(2), &mut attach).await.unwrap()
        else {
            panic!("expected a dispatched menu answer");
        };
        daemon.finish_menu_answer(name, &attempt, styr_core::ipc::TerminalMenuOutcome::Sent).unwrap();
        assert!(answer.await.unwrap().is_ok());
    }

    loop {
        if let ServerMsg::Event { event } = phone.recv().await
            && let EventKind::PermissionResolved { request: resolved, by, decided_by, .. } = event.kind
            && resolved == request
        {
            assert_eq!(by, Resolver::Phone("night".into()));
            assert_eq!(decided_by, Some(decision));
            break;
        }
    }
    drop(phone);
    server.stop().await;
}

#[tokio::test]
async fn review_perms_member_prompts_are_text_only_for_all_phone_routes() {
    let home = tempfile::tempdir().unwrap();
    let db = Paths::in_dir(home.path()).db;
    let server = Server::open(&db);
    review_team_member(&server, &db, home.path()).await;
    let invalid = "plain\u{7f}text";
    let valid = "Résumé\n\tindented text";
    for receipts in [false, true] {
        let name = if receipts { "receipts" } else { "legacy" };
        let (_, session) = review_wrapped_session(&server, &db, home.path(), name).await;
        let attach = server.daemon.handle(Request::AttachTerminal {
            launch_id: name.into(),
            agent: Some(AgentKind::Claude),
            cwd: None,
            level: 5,
        });
        tokio::pin!(attach);
        assert!(futures_util::poll!(&mut attach).is_pending());
        let mut phone = server.connect_with_features(false, receipts).await;
        phone.hello().await;
        phone
            .send(json!({"type":"command","session":session,"command":{
                "type":"send_prompt","text":invalid,"id":"bad"
            }}))
            .await;
        loop {
            if let ServerMsg::Error { message, .. } = phone.recv().await {
                assert!(message.contains("terminal controls"), "{message}");
                break;
            }
        }
        assert!(futures_util::poll!(&mut attach).is_pending());
        phone
            .send(json!({"type":"command","session":session,"command":{
                "type":"send_prompt","text":valid,"id":"good"
            }}))
            .await;
        assert_eq!(
            timeout(Duration::from_secs(2), &mut attach).await.unwrap(),
            Response::TypePrompt { text: valid.into() }
        );
    }

    let (_, session) = review_wrapped_session(&server, &db, home.path(), "notification").await;
    let daemon = server.daemon.clone();
    let attach = daemon.handle(Request::AttachTerminal {
        launch_id: "notification".into(),
        agent: Some(AgentKind::Claude),
        cwd: None,
        level: 5,
    });
    tokio::pin!(attach);
    assert!(futures_util::poll!(&mut attach).is_pending());
    for (text, status) in [(invalid, "409"), (valid, "200")] {
        let (mut client, stream) = tokio::io::duplex(16 * 1024);
        server.connections.send(stream).await.unwrap();
        let token = auth::make_token(DEVICE, SECRET);
        let body = json!({"text": text}).to_string();
        let post = format!(
            "POST /v1/prompt/{session} HTTP/1.1\r\nHost: styr.test\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        client.write_all(post.as_bytes()).await.unwrap();
        let mut response = String::new();
        timeout(Duration::from_secs(5), client.read_to_string(&mut response))
            .await
            .unwrap()
            .unwrap();
        assert!(
            response.starts_with(&format!("HTTP/1.1 {status}")),
            "{response}"
        );
        if status == "409" {
            assert!(futures_util::poll!(&mut attach).is_pending());
        }
    }
    assert_eq!(
        timeout(Duration::from_secs(2), &mut attach).await.unwrap(),
        Response::TypePrompt { text: valid.into() }
    );
    server.stop().await;
}

#[tokio::test]
async fn review_perms_ambiguous_menus_require_an_approver_in_both_wrapper_versions() {
    let home = tempfile::tempdir().unwrap();
    let db = Paths::in_dir(home.path()).db;
    let server = Server::open(&db);
    review_team_member(&server, &db, home.path()).await;
    assert_eq!(
        server
            .daemon
            .handle_as_test_owner(Request::AddWorkspaceRule {
                workspace: "review".into(),
                tool_kind: "any".into(),
                prefix: None,
                level: styr_core::team::ApprovalLevel::Member,
                allow_shell_chaining: false,
            })
            .await,
        Response::Ok
    );
    for modern in [false, true] {
        let name = if modern { "modern-menu" } else { "legacy-menu" };
        let (mut script, session) = review_wrapped_session(&server, &db, home.path(), name).await;
        let tool_id = script.next_tool_id();
        let mut prior = hook(script.pre_tool(&tool_id, "Read", json!({"file_path": "README.md"})));
        prior.launch_id = Some(name.into());
        prior.launched_by_styr = true;
        server.daemon.handle_hook(prior).await;
        let attach = server.daemon.handle(Request::AttachTerminal {
            launch_id: name.into(),
            agent: Some(AgentKind::Claude),
            cwd: None,
            level: if modern {
                styr_core::ipc::WRAPPER_LEVEL_MENU_OUTCOME
            } else {
                5
            },
        });
        tokio::pin!(attach);
        assert!(futures_util::poll!(&mut attach).is_pending());
        let prompt = styr_core::agy_menu::detect_agy_prompt(concat!(
            "Requesting permission for:\n    pwd\nRun this command?\n",
            "> 1. Yes, run command\n  2. No, cancel\n\n",
            "  ↑/↓ Navigate · enter Confirm\n"
        ))
        .unwrap();
        if modern {
            // Exercise a card that was classified using the personal-mode
            // fallback, before policy changed to team mode.
            Store::open(&db).unwrap().set_team_mode(styrd::policy::Mode::Personal).unwrap();
        }
        server
            .daemon
            .terminal_prompt(name, Some(prompt), modern.then(RequestId::generate))
            .unwrap();
        if modern {
            Store::open(&db).unwrap().set_team_mode(styrd::policy::Mode::Team).unwrap();
        }
        let mut phone = server.connect().await;
        let pending = phone
            .hello()
            .await
            .into_iter()
            .find(|p| p.session == session)
            .unwrap();
        phone.answer(&pending, "opt-0").await;
        loop {
            if let ServerMsg::Error { message, .. } = phone.recv().await {
                assert!(
                    message.contains("requires a workspace approver or owner"),
                    "{message}"
                );
                break;
            }
        }
        assert!(futures_util::poll!(&mut attach).is_pending());
    }
    server.stop().await;
}

#[tokio::test]
async fn startup_closes_questions_an_older_daemon_dropped_at_turn_end() {
    let home = tempfile::tempdir().unwrap();
    let db = Paths::in_dir(home.path()).db;
    let server = Server::open(&db);
    let (_script, id) = share(&server, "old-history", home.path()).await;
    server.stop().await;
    // History as an older daemon left it: a request, then the turn end, no answer.
    {
        let mut store = Store::open(&db).unwrap();
        store
            .append(
                &id,
                EventSource::Hook,
                fake_request("dropped", "AskUserQuestion"),
                now_ms(),
            )
            .unwrap();
        store
            .append(
                &id,
                EventSource::Hook,
                EventKind::TurnEnded {
                    turn: None,
                    reason: TurnEndReason::Interrupted,
                    last_message: None,
                },
                now_ms(),
            )
            .unwrap();
    }
    let server = Server::open(&db);
    let events = server.daemon.events(&id, 0, 1000).unwrap();
    assert_eq!(closed_requests(&events), [RequestId::from("dropped")]);
    // A second start finds nothing more to close.
    server.stop().await;
    let server = Server::open(&db);
    let events = server.daemon.events(&id, 0, 1000).unwrap();
    assert_eq!(closed_requests(&events).len(), 1);
    server.stop().await;
}

#[tokio::test]
async fn startup_closes_questions_left_open_in_an_ended_session() {
    let home = tempfile::tempdir().unwrap();
    let db = Paths::in_dir(home.path()).db;
    let server = Server::open(&db);
    let (_script, id) = share(&server, "ended-history", home.path()).await;
    server.stop().await;
    // An older daemon's history: a question, a restart, then the session ended.
    {
        let mut store = Store::open(&db).unwrap();
        store
            .append(
                &id,
                EventSource::Hook,
                fake_request("left", "AskUserQuestion"),
                now_ms(),
            )
            .unwrap();
        store
            .append(
                &id,
                EventSource::Hook,
                EventKind::SessionEnded { reason: None },
                now_ms(),
            )
            .unwrap();
    }
    let server = Server::open(&db);
    let events = server.daemon.events(&id, 0, 1000).unwrap();
    assert_eq!(closed_requests(&events), [RequestId::from("left")]);
    server.stop().await;
    let server = Server::open(&db);
    let events = server.daemon.events(&id, 0, 1000).unwrap();
    assert_eq!(closed_requests(&events).len(), 1);
    server.stop().await;
}

/// Last night's conditions: a session with a long history, a phone that reads slowly
/// through a small buffer, new events arriving all the time, and the app's own
/// heartbeat (a ping every 25 s; alive if a pong or any frame arrives within 3 s).
/// The daemon must keep the connection for ten minutes and deliver every event.
#[tokio::test(start_paused = true)]
async fn a_slow_phone_on_a_busy_session_keeps_its_connection() {
    let home = tempfile::tempdir().unwrap();
    let server = Server::open(&Paths::in_dir(home.path()).db);
    let session = server.daemon.set_sharing(&native("busy"), true).unwrap();
    let head = append(&server.daemon, "busy", 3000);

    let mut phone = server.connect().await;
    phone.hello().await;
    phone.subscribe(&session, 0).await;

    // Live events keep arriving while the history is read.
    let writer = {
        let daemon = server.daemon.clone();
        tokio::spawn(async move {
            for tick in 1u64.. {
                tokio::time::sleep(Duration::from_millis(500)).await;
                // Now and then a burst larger than the daemon's event buffer.
                append(&daemon, "busy", if tick % 120 == 0 { 1500 } else { 3 });
            }
        })
    };

    let started = tokio::time::Instant::now();
    let mut next_ping = started + Duration::from_secs(25);
    let mut ping_sent: Option<tokio::time::Instant> = None;
    let mut last_seq = 0u64;
    let mut subscribed = false;
    let mut resyncs = 0;
    while started.elapsed() < Duration::from_secs(600) {
        if ping_sent.is_none() && tokio::time::Instant::now() >= next_ping {
            phone
                .0
                .send(Message::Ping(Default::default()))
                .await
                .unwrap();
            ping_sent = Some(tokio::time::Instant::now());
        }
        let frame = match timeout(Duration::from_millis(500), phone.0.next()).await {
            Err(_) => None,
            Ok(Some(Ok(frame))) => Some(frame),
            Ok(other) => panic!(
                "daemon closed the connection after {:?}: {other:?}",
                started.elapsed()
            ),
        };
        if let Some(sent) = ping_sent {
            if frame.is_some() {
                // The app counts a pong or any later frame as proof of life.
                ping_sent = None;
                next_ping = tokio::time::Instant::now() + Duration::from_secs(25);
            } else {
                assert!(
                    sent.elapsed() < Duration::from_secs(6),
                    "no answer to the phone's ping for {:?} at {:?}",
                    sent.elapsed(),
                    started.elapsed()
                );
            }
        }
        match frame {
            Some(Message::Text(text)) => {
                // A slow phone decoding a big timeline.
                tokio::time::sleep(Duration::from_millis(30)).await;
                match serde_json::from_str::<ServerMsg>(text.as_str()).unwrap() {
                    ServerMsg::Events { events, .. } => {
                        for event in events {
                            assert_eq!(event.seq, last_seq + 1, "gap or repeat in history");
                            last_seq = event.seq;
                        }
                    }
                    ServerMsg::Event { event } if event.session == session => {
                        assert_eq!(event.seq, last_seq + 1, "gap or repeat in live events");
                        last_seq = event.seq;
                    }
                    ServerMsg::Sessions { .. } => resyncs += 1,
                    ServerMsg::Subscribed { last_seq: at, .. } => {
                        assert!(at >= head);
                        subscribed = true;
                    }
                    ServerMsg::Error { message, .. } => panic!("{message}"),
                    _ => {}
                }
            }
            Some(Message::Ping(bytes)) => phone.0.send(Message::Pong(bytes)).await.unwrap(),
            _ => {}
        }
    }
    assert!(subscribed, "history never finished");
    assert!(resyncs > 0, "the bursts never made the daemon catch up");
    assert!(server.daemon.is_device_live(DEVICE));
    assert!(last_seq > head + 1000, "live events stopped at {last_seq}");
    writer.abort();
    drop(phone);
    server.stop().await;
}

#[tokio::test]
async fn phone_run_now_audits_a_skipped_job_with_its_history_reason() {
    use styr_core::{
        audit::AuditKind,
        jobs::{CONFIG_PATH, JobOutcome, JobsRequest, JobsResponse},
    };

    let dir = tempfile::tempdir().unwrap();
    let server = Server::open(&dir.path().join("db"));
    let root = workload_repo(dir.path(), "job", "true");
    let repo = root.to_string_lossy().into_owned();
    std::fs::write(
        root.join(CONFIG_PATH),
        "[[job]]\nname = 'Index'\nagent = 'claude'\nschedule = 'daily 03:00'\nprompt = 'Index files'\n",
    ).unwrap();
    let d = &server.daemon;
    d.use_workload_test_runner(|_, _, _| panic!("the stale job launched"));
    d.before_job_launch_for_test(|_, repo, _| {
        std::fs::write(
            repo.join(CONFIG_PATH),
            "[[job]]\nname = 'Index'\nagent = 'claude'\nschedule = 'daily 03:00'\nprompt = 'Changed'\n",
        ).unwrap();
    });
    assert!(matches!(
        d.handle_as_test_owner(Request::Jobs {
            jobs: JobsRequest::Accept {
                repo: repo.clone(),
                sha256: None
            },
        })
        .await,
        Response::Jobs {
            jobs: JobsResponse::Accepted { .. }
        }
    ));

    let mut phone = server.connect().await;
    phone.hello().await;
    phone
        .send(json!({"type": "run_job_now", "repo": repo, "job": "Index"}))
        .await;
    let (run, audit) = timeout(Duration::from_secs(10), async {
        let run = loop {
            match phone.recv().await {
                ServerMsg::Jobs { runs, .. } => {
                    if let Some(run) = runs.into_iter().find(|r| r.outcome == JobOutcome::Skipped) {
                        break run;
                    }
                }
                ServerMsg::Error { message, .. } => panic!("{message}"),
                _ => {}
            }
        };
        loop {
            let Response::Audit { entries } = d
                .handle_as_test_owner(Request::Audit {
                    since_ms: 0,
                    limit: 50,
                    person: None,
                })
                .await
            else {
                panic!("expected audit log");
            };
            if let Some(entry) = entries.into_iter().find(|e| e.detail.contains("job Index")) {
                break (run, entry);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("skipped run history and audit");
    assert!(run.session.is_none());
    assert_eq!(audit.kind, AuditKind::Workload);
    assert_eq!(audit.device_id.as_deref(), Some(DEVICE));
    assert_eq!(
        audit.detail,
        format!(
            "skipped job Index in {}: {}",
            run.repo_name,
            run.reason.unwrap()
        )
    );
    assert!(audit.session.is_none());
    drop(phone);
    server.stop().await;
}

#[tokio::test]
async fn workload_orders_two_checks_and_a_job_and_accepts_owner_controls() {
    use styr_core::{
        checks::{ChecksAction, ChecksState},
        jobs::{JobOutcome, JobsRequest, JobsResponse},
        workload::{Workload, WorkloadAction, WorkloadKind, WorkloadState},
    };

    let dir = tempfile::tempdir().unwrap();
    let server = Server::open(&dir.path().join("db"));
    let first = workload_repo(
        dir.path(),
        "first",
        "touch began; while [ ! -e release ]; do sleep 0.05; done",
    );
    let second = workload_repo(dir.path(), "second", "touch began");
    let job_repo = workload_repo(dir.path(), "job", "true");
    std::fs::write(
        job_repo.join(".styrman/jobs.toml"),
        "[[job]]\nname = 'Index'\nagent = 'claude'\nschedule = 'daily 03:00'\nprompt = 'Index files'\n",
    ).unwrap();
    let fake = native("workload-job");
    let job_session = fake.clone();
    server.daemon.use_workload_test_runner(move |d, _, cwd| {
        let session = d.set_sharing(&job_session, true)?;
        d.ingest(
            &SessionUpdate {
                cwd: Some(cwd.to_owned()),
                ..SessionUpdate::for_native(job_session.clone())
            },
            EventSource::Hook,
            vec![],
        )?;
        Ok(session)
    });
    let cli = &server.daemon;
    let repo = job_repo.to_string_lossy().into_owned();
    assert!(matches!(
        cli.handle_as_test_owner(Request::Jobs {
            jobs: JobsRequest::Accept {
                repo: repo.clone(),
                sha256: None
            },
        })
        .await,
        Response::Jobs {
            jobs: JobsResponse::Accepted { .. }
        }
    ));

    let mut phone = server.connect().await;
    assert!(matches!(
        phone.recv().await,
        ServerMsg::Hello {
            workload_supported: true,
            ..
        }
    ));
    phone.send(json!({"type":"workload_subscribe"})).await;
    async fn snapshot(phone: &mut Phone, ready: impl Fn(&Workload) -> bool) -> Workload {
        timeout(Duration::from_secs(8), async {
            loop {
                if let ServerMsg::Workload { workload } = phone.recv().await
                    && ready(&workload)
                {
                    return workload;
                }
            }
        })
        .await
        .expect("workload snapshot")
    }
    snapshot(&mut phone, |w| w.items.is_empty()).await;
    phone
        .send(json!({"type":"workload_pause","paused":true}))
        .await;
    snapshot(&mut phone, |w| w.paused).await;

    let start_checks = |folder| {
        let daemon = server.daemon.clone();
        tokio::spawn(async move {
            daemon
                .handle_as_test_owner(Request::Checks {
                    folder,
                    action: ChecksAction::Run,
                    launch_id: None,
                })
                .await
        })
    };
    let a = start_checks(first.clone());
    let q = snapshot(&mut phone, |w| w.items.len() == 1).await;
    let first_id = q.items[0].id.clone();
    let b = start_checks(second.clone());
    let q = snapshot(&mut phone, |w| w.items.len() == 2).await;
    let second_id = q.items[1].id.clone();
    let Response::Jobs {
        jobs: JobsResponse::Run { run },
    } = cli
        .handle_as_test_owner(Request::Jobs {
            jobs: JobsRequest::Run {
                repo,
                name: "Index".into(),
            },
        })
        .await
    else {
        panic!("expected queued job")
    };
    assert_eq!(run.outcome, JobOutcome::Queued);

    let q = snapshot(&mut phone, |w| w.items.len() == 3).await;
    assert_eq!(
        q.items.iter().map(|item| item.kind).collect::<Vec<_>>(),
        [
            WorkloadKind::Checks,
            WorkloadKind::Checks,
            WorkloadKind::Job
        ]
    );
    assert!(
        q.items
            .iter()
            .all(|item| item.state == WorkloadState::Held && item.started_at.is_none())
    );
    assert!(!first.join("began").exists() && !second.join("began").exists());

    phone
        .send(json!({"type":"workload_pause","paused":false}))
        .await;
    snapshot(&mut phone, |w| {
        w.items.first().is_some_and(|item| {
            item.id == first_id && item.state == WorkloadState::Running && item.started_at.is_some()
        })
    })
    .await;
    phone
        .send(json!({"type":"workload_move_first","id":run.id}))
        .await;
    snapshot(&mut phone, |w| {
        w.items.get(1).is_some_and(|item| item.id == run.id)
    })
    .await;

    phone
        .send(json!({"type":"workload_cancel","id":first_id}))
        .await;
    loop {
        if let ServerMsg::Error { id, message } = phone.recv().await {
            assert_eq!(id.as_deref(), Some("workload"));
            assert!(message.contains("no longer waiting"));
            break;
        }
    }
    assert!(matches!(
        cli.handle_as_test_owner(Request::Workload { action: WorkloadAction::Pause { paused: true } }).await,
        Response::Workload { workload } if workload.paused && workload.items[0].state == WorkloadState::Running
    ));
    std::fs::write(first.join("release"), "").unwrap();
    let Response::Checks { report } = timeout(Duration::from_secs(6), a).await.unwrap().unwrap()
    else {
        panic!("expected finished checks")
    };
    assert_eq!(report.last.unwrap().brief.state, ChecksState::Passed);
    assert!(first.join("began").exists());
    snapshot(&mut phone, |w| {
        w.paused && w.items.len() == 2 && w.items[0].state == WorkloadState::Held
    })
    .await;

    phone
        .send(json!({"type":"workload_cancel","id":second_id}))
        .await;
    let Response::Error { message } = timeout(Duration::from_secs(6), b).await.unwrap().unwrap()
    else {
        panic!("expected a cancellation error")
    };
    assert!(message.contains("canceled"), "{message}");
    assert!(!second.join("began").exists());
    let b = start_checks(second.clone());
    snapshot(&mut phone, |w| {
        w.items.len() == 2 && w.items[0].id == run.id
    })
    .await;
    phone
        .send(json!({"type":"workload_pause","paused":false}))
        .await;
    snapshot(&mut phone, |w| {
        w.items.len() == 2
            && w.items[0].id == run.id
            && w.items[0].state == WorkloadState::Running
            && w.items[0].session.is_some()
    })
    .await;
    assert!(!second.join("began").exists());
    cli.ingest(
        &SessionUpdate::for_native(fake),
        EventSource::Hook,
        vec![EventKind::TurnEnded {
            turn: None,
            reason: TurnEndReason::EndTurn,
            last_message: Some("done".into()),
        }],
    )
    .unwrap();
    let Response::Checks { report } = timeout(Duration::from_secs(6), b).await.unwrap().unwrap()
    else {
        panic!("expected second checks to finish")
    };
    assert_eq!(report.last.unwrap().brief.state, ChecksState::Passed);
    assert!(second.join("began").exists());
    snapshot(&mut phone, |w| w.items.is_empty()).await;

    phone.send(json!({"type":"workload_unsubscribe"})).await;
    phone
        .send(json!({"type":"workload_pause","paused":true}))
        .await;
    assert!(
        timeout(Duration::from_millis(1200), async {
            loop {
                if matches!(phone.recv().await, ServerMsg::Workload { .. }) {
                    break;
                }
            }
        })
        .await
        .is_err()
    );
    let Response::Audit { entries } = cli
        .handle_as_test_owner(Request::Audit {
            since_ms: 0,
            limit: 50,
            person: None,
        })
        .await
    else {
        panic!("expected audit log")
    };
    assert!(
        entries
            .iter()
            .any(|entry| entry.kind == styr_core::audit::AuditKind::Workload
                && entry.detail == format!("run next {}", run.id)
                && entry.device_id.as_deref() == Some(DEVICE))
    );
    drop(phone);
    server.stop().await;
}

fn workload_repo(root: &Path, name: &str, check: &str) -> std::path::PathBuf {
    let path = root.join(name);
    std::fs::create_dir_all(path.join(".styrman")).unwrap();
    std::fs::write(
        path.join(".styrman/checks.toml"),
        format!("timeout = 30\n[[check]]\nname = 'marker'\nrun = {check:?}\n"),
    )
    .unwrap();
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["add", "-A"],
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.test",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "-m",
            "Fixture",
        ],
    ] {
        let result = std::process::Command::new("git")
            .current_dir(&path)
            .args(args)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
    path
}

#[tokio::test]
async fn workload_is_owner_only_in_team_mode() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("db");
    let server = Server::open(&db);
    let mut store = Store::open(&db).unwrap();
    store
        .add_person(
            "approver",
            "Approver",
            styrd::policy::Role::Approver,
            now_ms(),
        )
        .unwrap();
    store
        .link_device_to_person(DEVICE, Some("approver"))
        .unwrap();
    store.set_team_mode(styrd::policy::Mode::Team).unwrap();
    drop(store);
    let mut phone = server.connect().await;
    assert!(matches!(
        phone.recv().await,
        ServerMsg::Hello {
            workload_supported: false,
            ..
        }
    ));
    for msg in [
        json!({"type":"workload_subscribe"}),
        json!({"type":"workload_pause","paused":true}),
    ] {
        phone.send(msg).await;
        loop {
            if let ServerMsg::Error { id, message } = phone.recv().await {
                assert_eq!(id.as_deref(), Some("workload"));
                assert!(message.contains("only an owner"));
                break;
            }
        }
    }
    drop(phone);
    server.stop().await;
}

/// A Mac in trouble: 22 GB of swap, 6 GB free, and one simulator nobody uses.
struct StrainedMac {
    swap: std::sync::atomic::AtomicU64,
    down: std::sync::Mutex<Vec<String>>,
}

impl styrd::daemon::machine_watch::Sampler for StrainedMac {
    fn vitals(&self) -> styrd::daemon::machine_watch::Vitals {
        styrd::daemon::machine_watch::Vitals {
            pressure: styrd::workload::Pressure {
                memory: Some(2),
                ..Default::default()
            },
            swap_bytes: Some(self.swap.load(std::sync::atomic::Ordering::SeqCst)),
            ..Default::default()
        }
    }
    fn processes(&self) -> Option<Vec<styrd::daemon::machine_watch::Process>> {
        Some(vec![styrd::daemon::machine_watch::Process {
            pid: 7,
            parent: 1,
            age_secs: Some(3600),
            path: "launchd_sim".into(),
            args: "launchd_sim /x/Devices/U1/data".into(),
        }])
    }
    fn children(&self, _: u32) -> Option<Vec<u32>> {
        None
    }
    fn booted_simulators(&self) -> Option<Vec<(String, String)>> {
        Some(vec![("U1".into(), "iPhone 17".into())])
    }
    fn shut_down_simulator(&self, udid: &str) -> anyhow::Result<()> {
        self.down.lock().unwrap().push(udid.into());
        Ok(())
    }
    fn is_clean(&self, _: &Path) -> bool {
        true
    }
    fn build_folders(&self) -> Vec<styr_core::machine::BuildFolderSize> {
        vec![]
    }
}

#[tokio::test]
async fn the_owners_phone_hears_of_strain_and_can_shut_simulators_down() {
    use styr_core::machine::{MachineHealth, MachineLevel};
    let dir = tempfile::tempdir().unwrap();
    let server = Server::open(&dir.path().join("db"));
    let mac = Arc::new(StrainedMac {
        swap: 22_000_000_000.into(),
        down: Default::default(),
    });
    server.daemon.set_machine_sampler(mac.clone());
    let watch = async |at: i64| {
        let d = server.daemon.clone();
        tokio::task::spawn_blocking(move || d.watch_machine_at(at).unwrap())
            .await
            .unwrap();
    };
    async fn next(phone: &mut Phone) -> MachineHealth {
        loop {
            if let ServerMsg::Machine { machine } = phone.recv().await {
                return *machine;
            }
        }
    }
    // Watched for a while: the simulator is known to be idle.
    let now = now_ms();
    for ago in (1..=22).rev() {
        watch(now - ago * 30_000).await;
    }

    // Told as it connects, without asking.
    let mut phone = server.connect().await;
    let health = next(&mut phone).await;
    assert_eq!(health.level, MachineLevel::Critical);
    assert_eq!(health.summary, "swap 22 GB");
    // The same level again is only for a phone that shows the workload.
    mac.swap.store(23_000_000_000, std::sync::atomic::Ordering::SeqCst);
    watch(now).await;
    phone.send(json!({"type":"workload_subscribe"})).await;
    let health = next(&mut phone).await;
    assert_eq!(health.summary, "swap 23 GB");
    assert_eq!(health.simulators.len(), 1);

    phone
        .send(json!({"type":"machine_shutdown_simulators","simulators":["U1","unknown"]}))
        .await;
    let message = loop {
        if let ServerMsg::MachineDone { ok, message } = phone.recv().await {
            assert!(ok);
            break message;
        }
    };
    assert_eq!(message, "Shut down 1 simulator.");
    assert_eq!(*mac.down.lock().unwrap(), ["U1"]);
    drop(phone);
    server.stop().await;
}

/// A new level while the daemon's lock is taken (a slow query, a stalled disk) must
/// not keep a connection from answering or from sending its pings.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_machine_level_never_makes_a_connection_wait_for_the_daemon() {
    use styr_core::machine::MachineLevel;
    let dir = tempfile::tempdir().unwrap();
    let server = Server::open(&dir.path().join("db"));
    let mac = Arc::new(StrainedMac {
        swap: 12_000_000_000.into(),
        down: Default::default(),
    });
    let mut phone = server.connect().await;
    let answers = async |phone: &mut Phone| {
        phone.send(json!({"no": "type"})).await;
        loop {
            match phone.recv().await {
                ServerMsg::Error { message, .. } if message.starts_with("bad message") => break,
                ServerMsg::Machine { .. } => panic!("sent without asking whether it may"),
                _ => {}
            }
        }
    };
    answers(&mut phone).await;

    let (stalled, is_stalled) = std::sync::mpsc::channel();
    let (release, until) = std::sync::mpsc::channel::<()>();
    let daemon = server.daemon.clone();
    let holding = std::thread::spawn(move || daemon.stall_until(&stalled, &until));
    is_stalled.recv().unwrap();
    server.daemon.set_machine_sampler(mac);
    server.daemon.sample_machine_at(now_ms());
    tokio::time::sleep(Duration::from_millis(200)).await;
    answers(&mut phone).await;

    drop(release);
    holding.join().unwrap();
    loop {
        if let ServerMsg::Machine { machine } = phone.recv().await {
            assert_eq!(machine.level, MachineLevel::Strained);
            break;
        }
    }
    drop(phone);
    server.stop().await;
}

#[tokio::test]
async fn machine_strain_is_the_owners_only() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("db");
    let server = Server::open(&db);
    let mut store = Store::open(&db).unwrap();
    store
        .add_person("approver", "Approver", styrd::policy::Role::Approver, now_ms())
        .unwrap();
    store
        .link_device_to_person(DEVICE, Some("approver"))
        .unwrap();
    store.set_team_mode(styrd::policy::Mode::Team).unwrap();
    drop(store);
    let mac = Arc::new(StrainedMac {
        swap: 22_000_000_000.into(),
        down: Default::default(),
    });
    server.daemon.set_machine_sampler(mac.clone());
    let d = server.daemon.clone();
    tokio::task::spawn_blocking(move || {
        d.watch_machine_at(0).unwrap();
        d.watch_machine_at(15_000).unwrap();
    })
    .await
    .unwrap();
    let mut phone = server.connect().await;
    for msg in [
        json!({"type":"machine_shutdown_simulators","simulators":["U1"]}),
        json!({"type":"machine_end_idle_helpers","sessions":["S1"]}),
    ] {
        phone.send(msg).await;
        loop {
            match phone.recv().await {
                ServerMsg::Error { id, message } => {
                    assert_eq!(id.as_deref(), Some("workload"));
                    assert!(message.contains("only an owner"), "{message}");
                    break;
                }
                ServerMsg::Machine { .. } | ServerMsg::MachineDone { .. } => {
                    panic!("told someone who isn't the owner")
                }
                _ => {}
            }
        }
    }
    assert!(mac.down.lock().unwrap().is_empty());
    drop(phone);
    server.stop().await;
}

#[tokio::test]
async fn workload_cancels_a_night_before_creating_checkouts() {
    use styr_core::{
        night::NightState,
        workload::{WorkloadAction, WorkloadKind, WorkloadState},
    };

    let dir = tempfile::tempdir().unwrap();
    let server = Server::open(&dir.path().join("db"));
    let repo = workload_repo(dir.path(), "night", "true");
    let plans = repo.join(".styrman/nights");
    std::fs::create_dir(&plans).unwrap();
    std::fs::write(
        repo.join("tasks.jsonl"),
        "{\"id\":\"one\"}\n{\"id\":\"two\"}\n",
    )
    .unwrap();
    std::fs::write(
        plans.join("compare.yaml"),
        r#"
kind: confirm
title: Compare
goal: Compare the variants
baseline: main
variants:
  - { name: A, ref: main }
evaluation:
  command: sh task.sh {tasks} {out} {seed}
  tasks: tasks.jsonl
metrics:
  primary: { name: seconds, better: lower }
"#,
    )
    .unwrap();
    for args in [
        &["add", "-A"][..],
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.test",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "-m",
            "Plan",
        ],
    ] {
        let result = std::process::Command::new("git")
            .current_dir(&repo)
            .args(args)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }

    let daemon = &server.daemon;
    daemon.reload_push(Some(dir.path())).unwrap();
    daemon
        .handle_as_test_owner(Request::Workload {
            action: WorkloadAction::Pause { paused: true },
        })
        .await;
    let night = daemon.night_start(Some(&repo), "compare", None).unwrap();
    let id = night.summary.id;
    let item = timeout(Duration::from_secs(5), async {
        loop {
            let Response::Workload { workload } = daemon
                .handle_as_test_owner(Request::Workload {
                    action: WorkloadAction::Show,
                })
                .await
            else {
                panic!("expected workload")
            };
            if let Some(item) = workload.items.into_iter().next() {
                break item;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(item.kind, WorkloadKind::Night);
    assert_eq!(item.state, WorkloadState::Held);
    assert!(matches!(daemon.handle_as_test_owner(Request::Workload {
        action: WorkloadAction::Cancel { id: item.id },
    }).await, Response::Workload { workload } if workload.items.is_empty()));
    let stopped = timeout(Duration::from_secs(5), async {
        loop {
            let night = daemon.night_detail(&id).unwrap();
            if night.summary.state == NightState::Stopped {
                break night;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(stopped.summary.started_ms.is_none());
    assert!(
        !dir.path()
            .join("nights")
            .join(id)
            .join("checkouts")
            .exists()
    );
    server.stop().await;
}

#[tokio::test]
async fn events_failed_final_write_keeps_the_prefix_and_allows_the_stop_retry() {
    let home = tempfile::tempdir().unwrap();
    let db = Paths::in_dir(home.path()).db;
    let server = Server::open(&db);
    let (script, session) = share(&server, "final-retry", home.path()).await;
    let daemon = &server.daemon;
    let mut phone = server.connect().await;
    phone.hello().await;
    let cursor = daemon.summary(&session).unwrap().unwrap().last_seq;
    phone.subscribe(&session, cursor).await;
    phone.backfill(&session).await;

    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER reject_final BEFORE INSERT ON events
         WHEN NEW.kind = 'assistant_message'
         BEGIN SELECT RAISE(ABORT, 'final write failed'); END;",
    )
    .unwrap();
    let text = "Final answer from the transcript";
    let result = daemon.ingest(
        &SessionUpdate::for_native(native("final-retry")),
        EventSource::Transcript,
        vec![
            EventKind::Notice {
                level: Level::Info,
                text: "Committed prefix".into(),
            },
            EventKind::AssistantMessage {
                message: "transcript-final".into(),
                text: text.into(),
                mode: styr_core::event::TextMode::Final,
            },
        ],
    );
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("final write failed")
    );

    loop {
        if let ServerMsg::Event { event } = phone.recv().await {
            assert_eq!(event.session, session);
            assert_eq!(event.seq, cursor + 1);
            assert!(
                matches!(event.kind, EventKind::Notice { text, .. } if text == "Committed prefix")
            );
            break;
        }
    }
    assert!(
        daemon
            .summary(&session)
            .unwrap()
            .unwrap()
            .activity
            .is_none()
    );
    conn.execute_batch("DROP TRIGGER reject_final").unwrap();
    daemon.handle_hook(hook(script.stop(text))).await;
    let history = daemon.events(&session, cursor, 10).unwrap();
    assert_eq!(
        history
            .iter()
            .map(|event| event.kind.name())
            .collect::<Vec<_>>(),
        ["notice", "assistant_message", "turn_ended"],
    );
    assert!(
        matches!(&history[1].kind, EventKind::AssistantMessage { text: reply, .. } if reply == text)
    );
    drop(phone);
    server.stop().await;
}

#[tokio::test]
async fn events_policy_refusal_correlates_to_the_phone_prompt() {
    let home = tempfile::tempdir().unwrap();
    let db = Paths::in_dir(home.path()).db;
    let server = Server::open(&db);
    review_team_member(&server, &db, home.path()).await;
    let (_, session) = review_wrapped_session(&server, &db, home.path(), "refused-prompt").await;
    let conn = rusqlite::Connection::open(&db).unwrap();
    for receipts in [false, true] {
        let mut phone = server.connect_with_features(false, receipts).await;
        phone.hello().await;

        // Hold the fake socket open so the changed policy checks the in-flight
        // prompt before the workspace edit's normal reconnect reaches the phone.
        assert_eq!(
            conn.execute(
                "DELETE FROM workspace_people WHERE person_id = 'member'",
                []
            )
            .unwrap(),
            1
        );
        phone.send(json!({"type": "list_sessions"})).await;
        loop {
            if let ServerMsg::Sessions { sessions, .. } = phone.recv().await {
                assert!(sessions.iter().any(|row| row.id == session));
                break;
            }
        }
        send_identified(&mut phone, &session, "denied-prompt", "Do this once").await;
        loop {
            match phone.recv().await {
                ServerMsg::Error { message, id } => {
                    assert!(message.starts_with("Not allowed:"), "{message}");
                    assert_eq!(id.as_deref(), Some("denied-prompt"));
                    break;
                }
                ServerMsg::PromptQueued { .. } | ServerMsg::PromptDelivered { .. } => {
                    panic!("policy accepted the prompt after access was removed");
                }
                _ => {}
            }
        }
        phone.disconnect().await;
        assert_eq!(
            server
                .daemon
                .handle_as_test_owner(Request::SetWorkspacePerson {
                    workspace: "review".into(),
                    person: "member".into(),
                    approver: false,
                    remove: false,
                })
                .await,
            Response::Ok
        );
        let mut reconnected = server.connect_with_features(false, receipts).await;
        reconnected.hello().await;
        assert!(
            server
                .daemon
                .wait_for_prompt(&session, Duration::ZERO)
                .await
                .is_none()
        );
    }
    server.stop().await;
}

#[tokio::test]
async fn events_unshare_cancels_the_card_and_releases_the_hook_before_reshare() {
    let home = tempfile::tempdir().unwrap();
    let db = Paths::in_dir(home.path()).db;
    let server = Server::open(&db);
    let (script, session) = share(&server, "unshare-request", home.path()).await;
    let daemon = &server.daemon;
    let mut phone = server.connect().await;
    phone.hello().await;
    let since = daemon.summary(&session).unwrap().unwrap().last_seq;
    phone.subscribe(&session, since).await;
    phone.backfill(&session).await;

    let waiting = {
        let daemon = daemon.clone();
        tokio::spawn(async move {
            daemon
                .handle_hook(hook(script.permission("Bash", json!({"command": "pwd"}))))
                .await
        })
    };
    let request = loop {
        if let ServerMsg::Event { event } = phone.recv().await
            && let EventKind::PermissionRequested { request, .. } = event.kind
        {
            break request;
        }
    };
    assert!(!waiting.is_finished());
    let native = native("unshare-request");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER reject_unshare BEFORE INSERT ON events
         WHEN NEW.kind = 'sharing_changed'
         BEGIN SELECT RAISE(ABORT, 'sharing write failed'); END;",
    )
    .unwrap();
    assert!(daemon.set_sharing(&native, false).is_err());
    assert!(!waiting.is_finished());
    assert!(daemon.request_open(&session, &request));
    assert_eq!(daemon.events(&session, since, 10).unwrap().len(), 1);
    conn.execute_batch("DROP TRIGGER reject_unshare").unwrap();

    phone
        .send(json!({"type": "command", "session": session, "command": {
            "type": "set_sharing", "shared": false,
        }}))
        .await;
    let reply = timeout(Duration::from_secs(2), waiting)
        .await
        .unwrap()
        .unwrap();
    assert!(
        reply.stdout.is_none(),
        "Claude should continue in its terminal"
    );
    assert!(!daemon.request_open(&session, &request));

    daemon.set_sharing(&native, true).unwrap();
    drop(phone);
    let mut phone = server.connect().await;
    phone.hello().await;
    phone.subscribe(&session, since).await;
    let (history, _, pending) = phone.backfill(&session).await;
    assert!(pending.is_empty());
    assert_eq!(history.len(), 4);
    assert!(matches!(&history[1].kind, EventKind::PermissionResolved {
        request: resolved,
        outcome: PermissionOutcome::Cancelled,
        by: Resolver::Daemon,
        ..
    } if resolved == &request));
    assert!(matches!(
        history[2].kind,
        EventKind::SharingChanged { shared: false }
    ));
    assert!(matches!(
        history[3].kind,
        EventKind::SharingChanged { shared: true }
    ));
    drop(phone);
    server.stop().await;
}

#[tokio::test(start_paused = true)]
async fn events_peer_wait_recovers_the_requested_turn_after_lag() {
    let home = tempfile::tempdir().unwrap();
    let server = Server::open(&Paths::in_dir(home.path()).db);
    let daemon = &server.daemon;
    let (mut helper, session) = share(&server, "lagging-helper", home.path()).await;
    share(&server, "burst-source", home.path()).await;

    {
        let ask = daemon.handle_as_test_owner(Request::Ask {
            launch_id: None,
            to: session.to_string(),
            text: "Answer my question".into(),
            wait_secs: Some(5),
            cmux_workspace: None,
            size: None,
            model: None,
            effort: None,
        });
        tokio::pin!(ask);
        assert!(futures_util::poll!(&mut ask).is_pending());

        let mut wait = hook(helper.stop(""));
        wait.event = "StopWait".into();
        let exit = timeout(Duration::from_secs(2), daemon.handle_hook(wait))
            .await
            .unwrap()
            .exit
            .unwrap();
        let pickup = helper.prompt(&ClaudeScript::rewake_prompt(&exit.stderr));
        daemon.handle_hook(hook(pickup)).await;
        assert!(futures_util::poll!(&mut ask).is_pending());

        const ORIGINAL: &str = "The original answer";
        daemon.handle_hook(hook(helper.stop(ORIGINAL))).await;
        // The ask future is deliberately left unpolled through this burst.
        append(daemon, "burst-source", 1100);
        daemon
            .handle_hook(hook(helper.prompt("A different turn")))
            .await;
        daemon
            .handle_hook(hook(helper.stop("The unrelated answer")))
            .await;
        let response = ask.await;
        assert_eq!(
            response,
            Response::AskReply {
                timed_out: false,
                reply: Some(ORIGINAL.into())
            }
        );
    }
    server.stop().await;
}

#[tokio::test]
async fn events_review_automatic_permission_is_atomic_and_survives_notice_failure() {
    use styr_core::team::ApprovalLevel;
    let home = tempfile::tempdir().unwrap();
    let db = Paths::in_dir(home.path()).db;
    let server = Server::open(&db);
    review_team_member(&server, &db, home.path()).await;
    assert_eq!(
        server
            .daemon
            .handle_as_test_owner(Request::AddWorkspaceRule {
                workspace: "review".into(),
                tool_kind: "execute".into(),
                prefix: Some("pwd".into()),
                level: ApprovalLevel::Deny,
                allow_shell_chaining: false,
            })
            .await,
        Response::Ok,
    );
    let (script, session) = review_wrapped_session(&server, &db, home.path(), "auto-denial").await;
    let cursor = server.daemon.summary(&session).unwrap().unwrap().last_seq;
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER reject_resolution BEFORE INSERT ON events
         WHEN NEW.kind = 'permission_resolved'
         BEGIN SELECT RAISE(ABORT, 'resolution write failed'); END;",
    )
    .unwrap();
    let permission = || hook(script.permission("Bash", json!({"command": "pwd"})));
    let output = server.daemon.handle_hook(permission()).await;
    assert!(output.stdout.is_none());
    assert!(
        server
            .daemon
            .events(&session, cursor, 10)
            .unwrap()
            .is_empty()
    );

    conn.execute_batch(
        "DROP TRIGGER reject_resolution;
         CREATE TRIGGER reject_notice BEFORE INSERT ON events
         WHEN NEW.kind = 'notice'
         BEGIN SELECT RAISE(ABORT, 'notice write failed'); END;",
    )
    .unwrap();
    let output = server.daemon.handle_hook(permission()).await;
    assert_eq!(
        output.stdout.unwrap()["hookSpecificOutput"]["decision"]["behavior"],
        "deny"
    );
    let history = server.daemon.events(&session, cursor, 10).unwrap();
    let [requested, resolved] = history.as_slice() else {
        panic!("expected committed pair: {history:?}")
    };
    assert!(matches!((&requested.kind, &resolved.kind),
        (EventKind::PermissionRequested { request, .. },
         EventKind::PermissionResolved { request: answered, outcome: PermissionOutcome::Selected { kind: OptionKind::RejectOnce, .. }, by: Resolver::Daemon, decided_by: Some(_) })
            if request == answered && !server.daemon.request_open(&session, request)
    ));
    server.stop().await;
}

#[tokio::test(start_paused = true)]
async fn events_review_internal_turn_cannot_answer_a_peer_after_lag() {
    let home = tempfile::tempdir().unwrap();
    let server = Server::open(&Paths::in_dir(home.path()).db);
    let daemon = &server.daemon;
    let (mut helper, session) = share(&server, "interrupted-helper", home.path()).await;
    share(&server, "noise", home.path()).await;
    {
        let ask = daemon.handle_as_test_owner(Request::Ask {
            launch_id: None,
            to: session.to_string(),
            text: "My question".into(),
            wait_secs: Some(5),
            cmux_workspace: None,
            size: None,
            model: None,
            effort: None,
        });
        tokio::pin!(ask);
        assert!(futures_util::poll!(&mut ask).is_pending());
        let mut wait = hook(helper.stop(""));
        wait.event = "StopWait".into();
        let exit = daemon.handle_hook(wait).await.exit.unwrap();
        daemon
            .handle_hook(hook(
                helper.prompt(&ClaudeScript::rewake_prompt(&exit.stderr)),
            ))
            .await;
        assert!(futures_util::poll!(&mut ask).is_pending());

        // The helper was interrupted without a Stop. Claude's internal prompt
        // starts another turn without a user message or a prompt ID.
        let mut next = hook(helper.prompt(
            "<task-notification>\n<summary>Subagent finished</summary>\n</task-notification>",
        ));
        next.payload.as_object_mut().unwrap().remove("prompt_id");
        daemon.handle_hook(next).await;
        append(daemon, "noise", 1100);
        let mut ended = hook(helper.stop("The subagent's unrelated answer"));
        ended.payload.as_object_mut().unwrap().remove("prompt_id");
        daemon.handle_hook(ended).await;
        assert!(
            matches!(ask.await, Response::Error { message } if message.contains("Another turn started"))
        );
    }
    server.stop().await;
}

#[tokio::test]
async fn events_review_transcript_retries_only_the_unsaved_suffix_after_stop() {
    let home = tempfile::tempdir().unwrap();
    let db = Paths::in_dir(home.path()).db;
    let server = Server::open(&db);
    let (mut script, session) = share(&server, "transcript-retry", home.path()).await;
    let daemon = &server.daemon;
    let path = home.path().join("fake-transcript.jsonl");
    std::fs::write(&path, "").unwrap();
    let mut prompt = hook(script.prompt("do some work"));
    prompt.payload["transcript_path"] = json!(path);
    daemon.handle_hook(prompt).await;
    let follower = styrd::follow::Follower::default();
    let target = || {
        daemon
            .follow_targets()
            .unwrap()
            .into_iter()
            .find(|t| t.id == session)
            .unwrap()
    };
    follower.step(daemon, &target());

    let rows = [("one", "Already committed"), ("two", "Retry this final")].map(|(id, text)|
        json!({"type": "assistant", "uuid": id, "message": {"content": [{"type": "text", "text": text}]}})
    );
    std::fs::write(&path, format!("{}\n{}\n", rows[0], rows[1])).unwrap();
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER reject_second_final BEFORE INSERT ON events
         WHEN NEW.kind = 'assistant_message' AND json_extract(NEW.body, '$.text') = 'Retry this final'
         BEGIN SELECT RAISE(ABORT, 'final write failed'); END;",
    ).unwrap();
    follower.step(daemon, &target());
    let finals = || {
        daemon
            .events(&session, 0, 100)
            .unwrap()
            .into_iter()
            .filter_map(|ev| {
                if let EventKind::AssistantMessage { text, .. } = ev.kind {
                    Some(text)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(finals(), ["Already committed"]);
    daemon.handle_hook(hook(script.stop(""))).await;
    // Reset final-text deduplication before retrying. Replaying the saved
    // prefix would now create a duplicate in history.
    daemon
        .handle_hook(hook(script.prompt("another turn")))
        .await;
    daemon.handle_hook(hook(script.stop(""))).await;
    assert!(!target().active);
    conn.execute_batch("DROP TRIGGER reject_second_final")
        .unwrap();
    follower.step(daemon, &target());
    follower.step(daemon, &target());
    assert_eq!(finals(), ["Already committed", "Retry this final"]);
    server.stop().await;
}

async fn coverage_http(
    server: &Server,
    device: &str,
    method: &str,
    path: &str,
    body: Value,
) -> String {
    let (mut client, stream) = tokio::io::duplex(16 * 1024);
    server.connections.send(stream).await.unwrap();
    let token = auth::make_token(device, SECRET);
    let body = body.to_string();
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: styr.test\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    client.write_all(request.as_bytes()).await.unwrap();
    let mut response = String::new();
    timeout(Duration::from_secs(5), client.read_to_string(&mut response))
        .await
        .unwrap()
        .unwrap();
    response
}

#[tokio::test]
async fn claim_coverage_allows_the_cover_to_answer_and_audits_both_people() {
    use styrd::policy::{Mode, Role};

    let home = tempfile::tempdir().unwrap();
    let db = Paths::in_dir(home.path()).db;
    let server = Server::open(&db);
    {
        let mut store = Store::open(&db).unwrap();
        for (person, name, role, device) in [
            ("anna", "Anna", Role::Owner, DEVICE),
            ("bo", "Bo", Role::Member, "bo-phone"),
            ("pat", "Pat", Role::Owner, "pat-phone"),
            ("cy", "Cy", Role::Member, "cy-phone"),
        ] {
            store.add_person(person, name, role, now_ms()).unwrap();
            if device != DEVICE {
                store
                    .insert_device(device, name, &auth::hash_secret(SECRET), now_ms())
                    .unwrap();
            }
            store.link_device_to_person(device, Some(person)).unwrap();
        }
        store.set_team_mode(Mode::Team).unwrap();
    }
    for request in [
        Request::AddWorkspace {
            path: home.path().to_path_buf(),
            name: Some("coverage".into()),
        },
        Request::SetWorkspacePerson {
            workspace: "coverage".into(),
            person: "bo".into(),
            approver: false,
            remove: false,
        },
    ] {
        assert_eq!(server.daemon.handle_as_test_owner(request).await, Response::Ok);
    }
    let (script, session) = share(&server, "covered-approval", home.path()).await;
    let (mut phone, _) = ready_permission_phone(&server, DEVICE, &session).await;
    let daemon = server.daemon.clone();
    let request_hook = hook(script.permission("Bash", json!({"command": "pwd"})));
    let hook = tokio::spawn(async move { daemon.handle_hook(request_hook).await });
    let request = loop {
        if let ServerMsg::Event { event } = phone.recv().await
            && let EventKind::PermissionRequested { request, .. } = event.kind
        {
            break request;
        }
    };
    let answer_path = format!("/v1/permission/{session}/{request}");
    let answer = json!({"option":"allow"});
    let grant_path = "/v1/claims/coverage";
    let grant = json!({"claimer_id":"anna","cover_id":"bo","expires_ms":now_ms()+1_800_000});

    let response = coverage_http(
        &server,
        DEVICE,
        "POST",
        "/v1/claims",
        json!({"item_kind":"session","item_id":session}),
    )
    .await;
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    let response = coverage_http(&server, "bo-phone", "POST", &answer_path, answer.clone()).await;
    assert!(response.starts_with("HTTP/1.1 403"), "{response}");
    let response = coverage_http(&server, "bo-phone", "POST", grant_path, grant.clone()).await;
    assert!(response.starts_with("HTTP/1.1 403"), "{response}");

    let response = coverage_http(&server, DEVICE, "POST", grant_path, grant.clone()).await;
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    let response = coverage_http(&server, "cy-phone", "POST", &answer_path, answer.clone()).await;
    assert!(response.starts_with("HTTP/1.1 403"), "{response}");
    let response = coverage_http(&server, "bo-phone", "GET", "/v1/claims", Value::Null).await;
    assert!(response.contains(r#""cover_id":"bo""#), "{response}");

    let response = coverage_http(
        &server,
        DEVICE,
        "DELETE",
        "/v1/claims/coverage/anna",
        Value::Null,
    )
    .await;
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    let response = coverage_http(&server, "bo-phone", "POST", &answer_path, answer.clone()).await;
    assert!(response.starts_with("HTTP/1.1 403"), "{response}");
    let response = coverage_http(&server, DEVICE, "GET", "/v1/claims", Value::Null).await;
    assert!(response.contains(r#""claimed_by":"anna""#), "{response}");
    assert!(!response.contains("cover_id"), "{response}");

    let response = coverage_http(&server, "pat-phone", "POST", grant_path, grant).await;
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    let (response, hook) = timeout(Duration::from_secs(5), async {
        tokio::join!(
            coverage_http(&server, "bo-phone", "POST", &answer_path, answer),
            hook
        )
    })
    .await
    .unwrap();
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(hook.unwrap().stdout.is_some());
    let entries = Store::open(&db)
        .unwrap()
        .audit_entries(0, 100, Some("bo"))
        .unwrap();
    assert!(
        entries.iter().any(|entry| {
            entry.kind == styr_core::audit::AuditKind::Approve
                && entry.detail.contains("answered by Bo covering for Anna")
                && entry.covering_for.as_deref() == Some("anna")
                && entry.session.as_deref() == Some(session.as_str())
        }),
        "{entries:?}"
    );
    drop(phone);
    server.stop().await;
}

#[tokio::test]
async fn coverage_personal_deck_endpoint_keeps_reviewer_progress() {
    use styr_core::deck::DeckLabels;
    let home = tempfile::tempdir().unwrap();
    let server = Server::open(&Paths::in_dir(home.path()).db);
    server.daemon.reload_push(Some(home.path())).unwrap();
    let folder = home.path().join("deck");
    std::fs::create_dir(&folder).unwrap();
    std::fs::write(folder.join("card.png"), b"\x89PNG\r\n\x1a\n0000").unwrap();
    std::fs::write(
        folder.join("items.json"),
        r#"[{"id":"s1","image":"card.png"}]"#,
    )
    .unwrap();
    std::fs::write(folder.join("deck.json"), r#"{"reviewers":["Anna","Bo"]}"#).unwrap();
    server.daemon.set_my_name("Anna").unwrap();
    let deck = server
        .daemon
        .create_deck(
            &folder,
            DeckLabels::parse("right=real,left=false,up=skip").unwrap(),
        )
        .unwrap();

    let response = coverage_http(
        &server,
        DEVICE,
        "POST",
        &format!("/v1/decks/{}/answers", deck.id),
        json!({"id":"s1","label":"real"}),
    )
    .await;
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(response.contains(r#""answered":1"#), "{response}");
    assert!(response.contains(r#""state":"open""#), "{response}");
    let log = std::fs::read_to_string(folder.join("answers.jsonl")).unwrap();
    assert!(log.contains("Anna (link)"), "{log}");
    server.stop().await;
}

#[tokio::test]
async fn coverage_failed_reply_still_records_the_attempt() {
    use styrd::policy::{Mode, Role};
    let home = tempfile::tempdir().unwrap();
    let db = Paths::in_dir(home.path()).db;
    let server = Server::open(&db);
    {
        let mut store = Store::open(&db).unwrap();
        store
            .add_person("anna", "Anna", Role::Owner, now_ms())
            .unwrap();
        store
            .add_person("bo", "Bo", Role::Member, now_ms())
            .unwrap();
        store.link_device_to_person(DEVICE, Some("anna")).unwrap();
        store
            .insert_device("bo-phone", "Bo", &auth::hash_secret(SECRET), now_ms())
            .unwrap();
        store.link_device_to_person("bo-phone", Some("bo")).unwrap();
        store.set_team_mode(Mode::Team).unwrap();
    }
    let (script, session) = share(&server, "covered-reply", home.path()).await;
    server
        .daemon
        .handle_hook(hook(script.stop("Waiting for your input")))
        .await;
    let response = coverage_http(
        &server,
        DEVICE,
        "POST",
        "/v1/claims",
        json!({"item_kind":"session","item_id":session}),
    )
    .await;
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    let response = coverage_http(
        &server,
        DEVICE,
        "POST",
        "/v1/claims/coverage",
        json!({"claimer_id":"anna","cover_id":"bo","expires_ms":now_ms()+1_800_000}),
    )
    .await;
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");

    let response = coverage_http(
        &server,
        "bo-phone",
        "POST",
        &format!("/v1/prompt/{session}"),
        json!({"text":""}),
    )
    .await;
    assert!(response.starts_with("HTTP/1.1 409"), "{response}");
    assert!(response.contains("empty prompt"), "{response}");
    let entries = Store::open(db.as_path())
        .unwrap()
        .audit_entries(0, 100, Some("bo"))
        .unwrap();
    assert!(
        entries
            .iter()
            .any(|entry| entry.kind == styr_core::audit::AuditKind::Prompt
                && entry.covering_for.as_deref() == Some("anna")
                && entry.detail.contains("Bo covering for Anna")),
        "{entries:?}"
    );
    server.stop().await;
}

/// The Work strip: a subscribed phone gets the session's work items after each
/// change, and on subscribe when there are some (ahead of the history).
#[tokio::test]
async fn work_items_reach_a_subscribed_phone_and_follow_changes() {
    use styr_core::work::{WorkAction, WorkStage};
    let home = tempfile::tempdir().unwrap();
    let paths = Paths::in_dir(home.path());
    let server = Server::open(&paths.db);
    let (_script, session) = share(&server, "work-strip", home.path()).await;
    let mut phone = server.connect().await;
    phone.hello().await;
    phone.subscribe(&session, 0).await;
    async fn next_items(phone: &mut Phone, session: &SessionId) -> Vec<styr_core::work::WorkItem> {
        loop {
            if let ServerMsg::WorkItems { session: id, items, .. } = phone.recv().await {
                assert_eq!(&id, session);
                return items;
            }
        }
    }
    phone.backfill(&session).await;

    let work = |action| Request::Work {
        action,
        session: Some(session.clone()),
        launch_id: None,
    };
    let Response::WorkItems { items } = server
        .daemon
        .handle_as_test_owner(work(WorkAction::Add {
            title: "Work strip".into(),
            stage: None,
            note: None,
        }))
        .await
    else {
        panic!("expected the new item");
    };
    let shown = next_items(&mut phone, &session).await;
    assert_eq!(shown, items);
    assert_eq!(shown[0].stage, WorkStage::Writing);

    server
        .daemon
        .handle_as_test_owner(work(WorkAction::Set {
            item: "work strip".into(),
            stage: Some(WorkStage::Ready),
            note: Some("checks green".into()),
            outline: None,
            title: None,
            commit: None,
        }))
        .await;
    let shown = next_items(&mut phone, &session).await;
    assert_eq!(shown.len(), 1);
    assert_eq!(shown[0].stage, WorkStage::Ready);
    assert_eq!(shown[0].note.as_deref(), Some("checks green"));

    // A new connection: the items come before the subscription completes.
    let mut again = server.connect().await;
    again.hello().await;
    again.subscribe(&session, 0).await;
    loop {
        match again.recv().await {
            ServerMsg::WorkItems { items, .. } => {
                assert_eq!(items, shown);
                break;
            }
            ServerMsg::Subscribed { .. } => panic!("work items should come first"),
            _ => {}
        }
    }
}

/// A Lead's wait reaches its subscribed phone in the Work strip, also without any
/// items, and leaves it when it is over.
#[tokio::test]
async fn a_leads_wait_shows_in_its_strip_and_clears() {
    use styr_core::lead_wait::{LeadWait, LeadWaitAction, LeadWaitOutcome};
    let home = tempfile::tempdir().unwrap();
    let paths = Paths::in_dir(home.path());
    let server = Server::open(&paths.db);
    let (_lead_script, lead) = share(&server, "waiting-lead", home.path()).await;
    let (_script, helper) = share(&server, "awaited-helper", home.path()).await;
    rusqlite::Connection::open(&paths.db)
        .unwrap()
        .execute("UPDATE sessions SET role = 'lead' WHERE id = ?1", [lead.as_str()])
        .unwrap();
    let mut phone = server.connect().await;
    phone.hello().await;
    phone.subscribe(&lead, 0).await;
    phone.backfill(&lead).await;
    async fn next_wait(phone: &mut Phone) -> Option<LeadWait> {
        loop {
            if let ServerMsg::WorkItems { items, wait, .. } = phone.recv().await {
                assert!(items.is_empty());
                return wait;
            }
        }
    }
    let ask = |action| {
        server.daemon.handle_as_test_owner(Request::LeadWait {
            action,
            session: Some(lead.clone()),
            launch_id: None,
        })
    };
    let started = ask(LeadWaitAction::Start {
        helpers: vec![helper.to_string()],
        checks: vec![],
        timeout_secs: None,
        fail_fast: false,
    })
    .await;
    assert!(matches!(started, Response::LeadWait { wait: Some(_) }), "{started:?}");
    let shown = next_wait(&mut phone).await.expect("the wait");
    assert_eq!(shown.items.len(), 1);
    assert_eq!(shown.items[0].outcome, LeadWaitOutcome::Pending);
    ask(LeadWaitAction::Cancel).await;
    assert_eq!(next_wait(&mut phone).await, None);
}

/// The Work list feed: sent at once on subscribe (empty too, replacing what an
/// earlier connection showed), again when an item changes, and in full to a new
/// connection, where cleared items are gone.
#[tokio::test]
async fn work_overview_is_sent_on_subscribe_follows_changes_and_replaces_on_reconnect() {
    use styr_core::work::{WorkAction, WorkEntry, WorkGroup, WorkOverview, WorkStage};
    let home = tempfile::tempdir().unwrap();
    let paths = Paths::in_dir(home.path());
    let server = Server::open(&paths.db);
    let (_script, session) = share(&server, "work-list", home.path()).await;
    async fn overview(phone: &mut Phone) -> WorkOverview {
        loop {
            if let ServerMsg::WorkOverview { overview } = phone.recv().await {
                return overview;
            }
        }
    }
    let mut phone = server.connect().await;
    assert!(matches!(
        phone.recv().await,
        ServerMsg::Hello {
            work_overview_supported: true,
            ..
        }
    ));
    phone.send(json!({"type": "work_overview_subscribe"})).await;
    assert_eq!(overview(&mut phone).await, WorkOverview::default(), "empty, at once");

    let work = |action| Request::Work {
        action,
        session: Some(session.clone()),
        launch_id: None,
    };
    server
        .daemon
        .handle_as_test_owner(work(WorkAction::Add {
            title: "Work list".into(),
            stage: None,
            note: None,
        }))
        .await;
    let shown = overview(&mut phone).await;
    assert_eq!(shown.counts.active, 1);
    let [WorkEntry::Feature { group, item, .. }] = shown.entries.as_slice() else {
        panic!("one feature row: {shown:?}");
    };
    assert_eq!((*group, item.title.as_str()), (WorkGroup::Active, "Work list"));

    server
        .daemon
        .handle_as_test_owner(work(WorkAction::Set {
            item: "work list".into(),
            stage: Some(WorkStage::Ready),
            note: None,
            outline: Some("Save items; Show progress".into()),
            title: None,
            commit: None,
        }))
        .await;
    let shown = overview(&mut phone).await;
    assert_eq!((shown.counts.active, shown.counts.ready), (0, 1));
    assert_eq!(shown.entries[0].group(), WorkGroup::Recent);
    let WorkEntry::Feature { item, .. } = &shown.entries[0] else {
        panic!("expected the updated feature");
    };
    assert_eq!(item.outline, ["Save items", "Show progress"]);

    // Dropped while this phone is away: the new connection's list replaces the
    // old one, without the item.
    drop(phone);
    server
        .daemon
        .handle_as_test_owner(work(WorkAction::Set {
            item: "work list".into(),
            stage: Some(WorkStage::Dropped),
            note: None,
            outline: None,
            title: None,
            commit: None,
        }))
        .await;
    let mut again = server.connect().await;
    again.hello().await;
    again.send(json!({"type": "work_overview_subscribe"})).await;
    assert_eq!(overview(&mut again).await, WorkOverview::default());
}

#[tokio::test]
async fn phone_check_live_reports_heads_and_resends_only_the_asked_range() {
    let home = tempfile::tempdir().unwrap();
    let server = Server::open(&Paths::in_dir(home.path()).db);
    let id = server.daemon.set_sharing(&native("live"), true).unwrap();
    let other = server.daemon.set_sharing(&native("other"), true).unwrap();
    let head = append(&server.daemon, "live", 6);
    let mut phone = server.connect().await;
    phone.hello().await;
    phone.subscribe(&id, 0).await;
    let (events, last, _) = phone.backfill(&id).await;
    assert_eq!(last, head);
    assert_range(&events, 0, head);

    // Only subscribed sessions are compared.
    phone
        .send(json!({"type": "check_live", "sessions": [id, other, "nope"]}))
        .await;
    loop {
        match phone.recv().await {
            ServerMsg::LiveHeads { heads } => {
                assert_eq!(heads.len(), 1);
                assert_eq!((&heads[0].session, heads[0].last_seq), (&id, head));
                assert!(heads[0].open_requests.is_empty());
                break;
            }
            ServerMsg::Events { .. } | ServerMsg::Event { .. } => panic!("nothing was missing"),
            _ => {}
        }
    }

    // Losing the last two: the same connection resends just those.
    phone.subscribe(&id, head - 2).await;
    let (events, last, _) = phone.backfill(&id).await;
    assert_eq!(last, head);
    assert_range(&events, head - 2, head);
    drop(phone);
    server.stop().await;
}

#[tokio::test]
async fn phone_check_live_sends_at_most_a_page_of_what_it_is_behind() {
    let home = tempfile::tempdir().unwrap();
    let db = Paths::in_dir(home.path()).db;
    let server = Server::open(&db);
    let id = server.daemon.set_sharing(&native("behind"), true).unwrap();
    let head = append(&server.daemon, "behind", 2);
    let mut phone = server.connect().await;
    phone.hello().await;
    phone.subscribe(&id, 0).await;
    phone.backfill(&id).await;
    // Stored but never announced to the connection.
    let mut store = Store::open(&db).unwrap();
    for _ in 0..300 {
        store
            .append(
                &id,
                EventSource::Daemon,
                EventKind::Notice {
                    level: Level::Info,
                    text: "quiet".into(),
                },
                now_ms(),
            )
            .unwrap();
    }
    phone
        .send(json!({"type": "check_live", "sessions": [id]}))
        .await;
    let mut sent = 0;
    let through = loop {
        match phone.recv().await {
            ServerMsg::Events { events, .. } => sent += events.len() as u64,
            ServerMsg::LiveHeads { heads } => break heads[0].last_seq,
            _ => {}
        }
    };
    assert_eq!((through, sent), (head + 128, 128));
    drop(phone);
    server.stop().await;
}

impl Server {
    /// A socket that only tries this route (`ROUTE_PROBE_HEADER`), as the app opens
    /// while it races two routes.
    async fn try_route_probe(
        &self,
    ) -> Result<WebSocketStream<DuplexStream>, tokio_tungstenite::tungstenite::Error> {
        self.try_route_probe_mode("1").await
    }

    async fn try_route_probe_mode(
        &self,
        mode: &'static str,
    ) -> Result<WebSocketStream<DuplexStream>, tokio_tungstenite::tungstenite::Error> {
        let (phone, server) = tokio::io::duplex(16 * 1024);
        self.connections.send(server).await.unwrap();
        let mut request = "ws://styr.test/v1/ws".into_client_request().unwrap();
        request.headers_mut().insert(
            "authorization",
            format!("Bearer {}", auth::make_token(DEVICE, SECRET))
                .parse()
                .unwrap(),
        );
        if mode != "plain" {
            request
                .headers_mut()
                .insert(styr_core::phone::ROUTE_PROBE_HEADER, mode.parse().unwrap());
        }
        if mode != "1" {
            request
                .headers_mut()
                .insert(styr_core::phone::FAST_HELLO_HEADER, "1".parse().unwrap());
        }
        timeout(
            Duration::from_secs(5),
            tokio_tungstenite::client_async(request, phone),
        )
        .await
        .unwrap()
        .map(|(socket, _)| socket)
    }

    async fn route_probe(&self) -> Phone {
        let mut socket = self.try_route_probe().await.unwrap();
        let ready = next_text(&mut socket).await.expect("route_ready");
        assert_eq!(
            serde_json::from_str::<styr_core::phone::RouteProbeMsg>(&ready).unwrap(),
            styr_core::phone::RouteProbeMsg::RouteReady
        );
        Phone(socket)
    }
}

/// The next text frame, or `None` once the socket closes.
async fn next_text(socket: &mut WebSocketStream<DuplexStream>) -> Option<String> {
    timeout(Duration::from_secs(10), async {
        loop {
            match socket.next().await {
                Some(Ok(Message::Text(text))) => return Some(text.to_string()),
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return None,
                Some(Ok(_)) => {}
            }
        }
    })
    .await
    .expect("phone frame or close")
}

#[tokio::test]
async fn a_route_probe_is_not_present_until_the_app_claims_it() {
    let home = tempfile::tempdir().unwrap();
    let server = Server::open(&Paths::in_dir(home.path()).db);
    let mut first = server.route_probe().await;
    let mut second = server.route_probe().await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    // Two routes answered, neither claimed: the phone isn't counted as present,
    // so a push isn't held back for a socket the app may drop.
    assert!(!server.daemon.is_device_live(DEVICE));

    first.send(json!({"type": "claim_route"})).await;
    first.hello().await;
    assert!(server.daemon.is_device_live(DEVICE));

    // The loser goes away without ever having been the phone's connection.
    second.0.close(None).await.unwrap();
    assert_eq!(next_text(&mut second.0).await, None);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(server.daemon.is_device_live(DEVICE));

    first.disconnect().await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!server.daemon.is_device_live(DEVICE));
    server.stop().await;
}

#[tokio::test]
async fn a_route_probe_serves_nothing_before_its_claim() {
    let home = tempfile::tempdir().unwrap();
    let server = Server::open(&Paths::in_dir(home.path()).db);
    let mut probe = server.route_probe().await;
    // Anything but the claim ends the probe: no hello, no session list.
    probe.send(json!({"type": "list_sessions"})).await;
    assert_eq!(next_text(&mut probe.0).await, None);
    assert!(!server.daemon.is_device_live(DEVICE));
    server.stop().await;
}

#[tokio::test]
async fn a_revoked_phone_cannot_claim_a_route_probe() {
    let home = tempfile::tempdir().unwrap();
    let server = Server::open(&Paths::in_dir(home.path()).db);
    let mut probe = server.route_probe().await;
    assert!(matches!(
        server
            .daemon
            .handle_as_test_owner(Request::RevokeDevice { id: DEVICE.into() })
            .await,
        Response::Ok
    ));
    // Revoked while it waited: told so (the app stops as on a 401), then closed.
    let refused = next_text(&mut probe.0).await.expect("route_refused");
    assert_eq!(
        serde_json::from_str::<styr_core::phone::RouteProbeMsg>(&refused).unwrap(),
        styr_core::phone::RouteProbeMsg::RouteRefused
    );
    assert_eq!(next_text(&mut probe.0).await, None);
    assert!(!server.daemon.is_device_live(DEVICE));
    // And a new probe is refused at the door, which the app reads as "pair again".
    assert!(server.try_route_probe().await.is_err());
    server.stop().await;
}

/// Reads until the Mac closes the socket.
async fn closed_by_mac(socket: &mut WebSocketStream<DuplexStream>) {
    while next_text(socket).await.is_some() {}
}

async fn expect_pong(phone: &mut Phone, ping: &'static [u8]) {
    phone.0.send(Message::Ping(ping.into())).await.unwrap();
    timeout(Duration::from_secs(2), async {
        loop {
            match phone.0.next().await.expect("phone connected").unwrap() {
                Message::Pong(bytes) if bytes.as_ref() == ping => return,
                Message::Close(_) => panic!("phone closed while waiting for pong"),
                _ => {}
            }
        }
    })
    .await
    .expect("pong must not wait for application work");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_busy_phone_command_does_not_block_pong_or_a_handoff_hello() {
    let home = tempfile::tempdir().unwrap();
    let db = Paths::in_dir(home.path()).db;
    let server = Server::open(&db);
    let session = server
        .daemon
        .set_sharing(&native("busy-command"), true)
        .unwrap();
    let mut old = Phone(server.try_route_probe_mode("plain").await.unwrap());
    old.hello().await;

    let writer = rusqlite::Connection::open(&db).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    old.send(json!({"type":"set_notify_replies", "session": session, "on":true}))
        .await;
    // Let the command start its SQLite write before sending control traffic.
    tokio::time::sleep(Duration::from_millis(100)).await;
    expect_pong(&mut old, b"still connected").await;

    let mut next = Phone(server.try_route_probe_mode("handoff").await.unwrap());
    assert_eq!(
        next_text(&mut next.0).await.as_deref(),
        Some(r#"{"type":"route_ready"}"#)
    );
    next.send(json!({"type": "claim_route"})).await;
    assert!(matches!(
        timeout(Duration::from_secs(2), next.recv()).await.unwrap(),
        ServerMsg::Hello {
            route_handoff_supported: true,
            ..
        }
    ));
    expect_pong(&mut old, b"old route still serves").await;
    expect_pong(&mut next, b"new route greets while snapshot waits").await;
    next.send(json!({"type": "confirm_route"})).await;
    writer.execute_batch("ROLLBACK").unwrap();
    assert!(matches!(next.recv().await, ServerMsg::Sessions { .. }));
    closed_by_mac(&mut old.0).await;
    assert!(server.daemon.is_device_live(DEVICE));
    next.disconnect().await;
    assert!(!server.daemon.is_device_live(DEVICE));
    server.stop().await;
}

#[tokio::test]
async fn a_claimed_route_replaces_the_apps_earlier_claimed_route() {
    let home = tempfile::tempdir().unwrap();
    let server = Server::open(&Paths::in_dir(home.path()).db);
    let mut left = server.route_probe().await;
    left.send(json!({"type": "claim_route"})).await;
    left.hello().await;
    // The phone left that network, so its close never arrives; it claims another route.
    let mut joined = server.route_probe().await;
    joined.send(json!({"type": "claim_route"})).await;
    joined.hello().await;
    // The Mac closes the stale one itself.
    closed_by_mac(&mut left.0).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(server.daemon.is_device_live(DEVICE));
    // Once the app goes, nothing left behind counts as the phone being there
    // (that would hold back a finish push until the stale socket went idle).
    joined.disconnect().await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!server.daemon.is_device_live(DEVICE));
    server.stop().await;
}

#[tokio::test]
async fn a_claimed_route_leaves_connections_that_never_were_probes() {
    let home = tempfile::tempdir().unwrap();
    let server = Server::open(&Paths::in_dir(home.path()).db);
    // An older app, or the safe screen: a plain connection.
    let mut plain = server.connect().await;
    plain.hello().await;
    let mut probe = server.route_probe().await;
    probe.send(json!({"type": "claim_route"})).await;
    probe.hello().await;
    // A second claimed route doesn't close a losing probe still being tried either.
    let mut trying = server.route_probe().await;
    let mut other = server.route_probe().await;
    other.send(json!({"type": "claim_route"})).await;
    other.hello().await;
    plain.send(json!({"type": "list_sessions"})).await;
    loop {
        if matches!(plain.recv().await, ServerMsg::Sessions { .. }) {
            break;
        }
    }
    trying.send(json!({"type": "claim_route"})).await;
    trying.hello().await;
    plain.disconnect().await;
    trying.disconnect().await;
    closed_by_mac(&mut probe.0).await;
    closed_by_mac(&mut other.0).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!server.daemon.is_device_live(DEVICE));
    server.stop().await;
}

fn health_server(db: &Path) -> Server {
    use styr_core::phone::PushPlatform;
    use styrd::policy::{Mode, Role};

    let server = Server::open(db);
    let mut store = Store::open(db).unwrap();
    store
        .insert_device("viewer", "viewer", &auth::hash_secret(SECRET), now_ms())
        .unwrap();
    for (device, role) in [(DEVICE, Role::Owner), ("viewer", Role::Viewer)] {
        store.add_person(device, device, role, now_ms()).unwrap();
        store.link_device_to_person(device, Some(device)).unwrap();
        store
            .set_push_token(device, device, "sandbox", PushPlatform::Apns)
            .unwrap();
        store.set_notify(device, true, false).unwrap();
    }
    store.set_team_mode(Mode::Team).unwrap();
    drop(store);
    server
}

fn configure_health_relay(server: &Server, dir: &Path) {
    std::fs::write(
        dir.join(styrd::push::RELAY_FILE),
        json!({
            "url": "https://relay.invalid", "install_id": "test", "secret": "fake"
        })
        .to_string(),
    )
    .unwrap();
    assert!(server.daemon.reload_push(Some(dir)).unwrap());
}

async fn sample_health(daemon: &Arc<Daemon>, used: u64) -> styr_core::ipc::DaemonHealth {
    daemon.test_sample_health(used, 10);
    let Response::Health { health } = daemon.handle(Request::Health).await else {
        panic!("expected health");
    };
    health
}

fn assert_no_brief_health(daemon: &Daemon) {
    for device in [DEVICE, "viewer"] {
        let brief = daemon.morning_brief(None, Some(device)).unwrap();
        assert!(!brief.broke.iter().any(|item| {
            item.detail
                .as_deref()
                .is_some_and(|text| text.contains("open files"))
        }));
    }
}

#[tokio::test]
async fn daemon_health_warns_locally_then_shows_and_clears_an_owner_banner() {
    use styr_core::ipc::HealthLevel;

    let fixture = styr_testkit::TestDaemon::stopped();
    let server = health_server(&fixture.paths.db);
    let daemon = &server.daemon;
    daemon.test_sample_health(7, 10);
    assert_no_brief_health(daemon);
    let mut owner = server
        .connect_with_headers(DEVICE, false, false, false, true)
        .await;
    owner.hello().await; // No banner at 70%.
    daemon.test_sample_health(7, 10);
    let Response::Diagnostics { warnings, .. } = daemon.handle(Request::Diagnostics).await else {
        panic!("expected diagnostics");
    };
    assert_eq!(
        warnings
            .iter()
            .filter(|w| w.contains("open files 7/10"))
            .count(),
        1
    );
    let Response::Health { health } = daemon.handle(Request::Health).await else {
        panic!("expected health");
    };
    assert_eq!(health.level, HealthLevel::Near);
    assert_eq!(health.metrics.len(), 9);
    assert_eq!(health.metrics["open_files"].limit, Some(10));
    assert_eq!(health.metrics["websockets"].value, Some(1));
    assert!(health.metrics["db_bytes"].value.unwrap() > 0);
    assert!(health.metrics["wal_bytes"].value.is_some());
    assert_eq!(
        serde_json::to_value(health).unwrap()["metrics"]["open_files"]["level"],
        "near"
    );

    async fn banner(phone: &mut Phone) -> Vec<String> {
        loop {
            if let ServerMsg::DaemonHealth { warnings } = phone.recv().await {
                return warnings;
            }
        }
    }
    daemon.test_sample_health(9, 10);
    assert_no_brief_health(daemon);
    let warnings = banner(&mut owner).await;
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].contains("open files 9/10"));
    owner.disconnect().await;

    // Neither an old client nor a viewer gets the new message after hello.
    let mut old = server.connect().await;
    old.hello().await;
    old.disconnect().await;
    let mut viewer = server
        .connect_with_headers("viewer", false, false, false, true)
        .await;
    viewer.hello().await;
    viewer.disconnect().await;
    let mut owner = server
        .connect_with_headers(DEVICE, false, false, false, true)
        .await;
    assert!(matches!(owner.recv().await, ServerMsg::Hello { .. }));
    assert_eq!(banner(&mut owner).await, warnings);
    daemon.test_sample_health(6, 10);
    assert!(banner(&mut owner).await.is_empty());
    let Response::Diagnostics { warnings, .. } = daemon.handle(Request::Diagnostics).await else {
        panic!("expected diagnostics");
    };
    assert!(!warnings.iter().any(|w| w.contains("open files")));
    owner.disconnect().await;
    server.stop().await;
}

#[tokio::test]
async fn daemon_health_pushes_once_to_the_owner_even_across_recovery_and_restart() {
    let fixture = styr_testkit::TestDaemon::stopped();
    let server = health_server(&fixture.paths.db);
    let (tx, mut alerts) = mpsc::unbounded_channel();
    let dir = &fixture.paths.data_dir;
    configure_health_relay(&server, dir);
    server.daemon.pusher().unwrap().use_test_relay(tx.clone());
    server.daemon.test_sample_health(7, 10);
    server.daemon.test_sample_health(9, 10);
    let alert = timeout(Duration::from_secs(5), alerts.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(alert["token"], DEVICE);
    assert_eq!(alert["category"], "DAEMON_HEALTH");
    assert!(alert["body"].as_str().unwrap().contains("9/10"));
    server.daemon.test_sample_health(6, 10);
    server.daemon.test_sample_health(10, 10);
    server.stop().await;
    let server = Server::open(&fixture.paths.db);
    assert!(server.daemon.reload_push(Some(dir)).unwrap());
    server.daemon.pusher().unwrap().use_test_relay(tx.clone());
    server.daemon.test_sample_health(10, 10);
    assert!(
        timeout(Duration::from_millis(250), alerts.recv())
            .await
            .is_err()
    );
    server.stop().await;
}

#[tokio::test]
async fn daemon_health_does_not_page_for_a_stalled_phone_that_resyncs() {
    use styr_core::ipc::HealthLevel;
    let fixture = styr_testkit::TestDaemon::stopped();
    let server = Server::open(&fixture.paths.db);
    let daemon = &server.daemon;
    let session = daemon.set_sharing(&native("stall"), true).unwrap();
    append(daemon, "stall", 40);
    let mut phone = server
        .connect_with_headers(DEVICE, false, false, false, true)
        .await;
    phone.hello().await;
    phone.subscribe(&session, 0).await;
    // The initial history page exceeds the in-memory socket's 16 KiB buffer.
    timeout(Duration::from_secs(5), async {
        while sample_health(daemon, 1).await.metrics["phone_send_queue_depth"].value == Some(0) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("phone write should be pending");
    let head = append(daemon, "stall", 1100);
    let full = sample_health(daemon, 1).await;
    assert_eq!(full.metrics["event_bus_depth"].level, HealthLevel::Near);
    loop {
        match phone.recv().await {
            ServerMsg::Sessions { .. } => break, // Lagged, resyncing
            ServerMsg::DaemonHealth { warnings } => panic!("unexpected alert: {warnings:?}"),
            _ => {}
        }
    }
    // Sessions starts resync. The ring may still be full until the phone
    // consumes the history pages and the daemon resumes live delivery.
    assert_ne!(sample_health(daemon, 1).await.level, HealthLevel::Over);
    loop {
        match phone.recv().await {
            ServerMsg::Events { events, .. } if events.last().is_some_and(|e| e.seq == head) => {
                break;
            }
            ServerMsg::Event { event } if event.seq == head => break,
            ServerMsg::DaemonHealth { warnings } => panic!("unexpected alert: {warnings:?}"),
            _ => {}
        }
    }
    let live = append(daemon, "stall", 1);
    loop {
        match phone.recv().await {
            // After a resync the next event can come in a catch-up page.
            ServerMsg::Events { events, .. } if events.iter().any(|e| e.seq == live) => break,
            ServerMsg::Event { event } if event.seq == live => break,
            ServerMsg::DaemonHealth { warnings } => panic!("unexpected alert: {warnings:?}"),
            _ => {}
        }
    }
    // Any resync still in progress drains back to Ok without an alert.
    timeout(Duration::from_secs(10), async {
        while sample_health(daemon, 1).await.level != HealthLevel::Ok {
            if let Ok(msg) = timeout(Duration::from_millis(50), phone.recv()).await
                && let ServerMsg::DaemonHealth { warnings } = msg
            {
                panic!("unexpected alert: {warnings:?}");
            }
        }
    })
    .await
    .expect("health back to Ok");
    drop(phone);
    server.stop().await;
}

#[tokio::test]
async fn daemon_health_retries_after_failed_delivery_without_counting_its_own_alerts() {
    use styrd::push::SendResult;
    let fixture = styr_testkit::TestDaemon::stopped();
    let server = health_server(&fixture.paths.db);
    configure_health_relay(&server, &fixture.paths.data_dir);
    let daemon = &server.daemon;
    let (tx, mut alerts) = mpsc::unbounded_channel();
    daemon
        .pusher()
        .unwrap()
        .use_test_relay_result(tx.clone(), SendResult::Failed("offline".into()));
    daemon.test_sample_health(9, 10);
    timeout(Duration::from_secs(5), alerts.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(daemon.reload_push(None).unwrap());
    daemon.pusher().unwrap().use_test_relay(tx);
    let retry = sample_health(daemon, 10).await;
    assert_eq!(retry.metrics["push_failures_10m"].value, Some(0));
    let alert = timeout(Duration::from_secs(5), alerts.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(alert["body"].as_str().unwrap().contains("10/10"));
    daemon.test_sample_health(10, 10);
    assert!(
        timeout(Duration::from_millis(100), alerts.recv())
            .await
            .is_err()
    );
    server.stop().await;
}

#[tokio::test]
async fn daemon_health_ignores_bad_tokens_and_alerts_only_on_repeated_failures() {
    use styr_core::ipc::HealthLevel;
    use styrd::push::{Notification, SendResult};
    let fixture = styr_testkit::TestDaemon::stopped();
    let server = health_server(&fixture.paths.db);
    configure_health_relay(&server, &fixture.paths.data_dir);
    let daemon = &server.daemon;
    let note = Notification {
        title: "Test".into(),
        body: "Test".into(),
        session: None,
        category: Some("MAC_QUIET"),
        collapse_id: None,
        request: None,
    };
    let (tx, _rx) = mpsc::unbounded_channel();
    daemon
        .pusher()
        .unwrap()
        .use_test_relay_result(tx.clone(), SendResult::BadToken("expired".into()));
    let results = daemon.push_to_devices(&note, true).await;
    assert!(matches!(results.as_slice(), [(_, SendResult::BadToken(_))]));
    let sample = sample_health(daemon, 1).await;
    assert_eq!(sample.metrics["push_failures_10m"].value, Some(0));
    assert_eq!(sample.level, HealthLevel::Ok);
    daemon
        .set_push_token(
            DEVICE,
            "new",
            "sandbox",
            styr_core::phone::PushPlatform::Apns,
        )
        .unwrap();
    assert!(daemon.reload_push(None).unwrap());
    daemon
        .pusher()
        .unwrap()
        .use_test_relay_result(tx, SendResult::Failed("offline".into()));
    for (count, level) in [(1, HealthLevel::Ok), (2, HealthLevel::Over)] {
        daemon.push_to_devices(&note, true).await;
        let sample = sample_health(daemon, 1).await;
        assert_eq!(sample.metrics["push_failures_10m"].value, Some(count));
        assert_eq!(sample.level, level);
    }
    server.stop().await;
}

#[tokio::test]
async fn daemon_health_ignores_fcm_on_an_apns_only_daemon() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use styrd::push::{CONFIG_FILE, KEY_FILE, Notification, SendResult};
    let fixture = styr_testkit::TestDaemon::stopped();
    let dir = &fixture.paths.data_dir;
    let server = Server::open(&fixture.paths.db);
    let daemon = &server.daemon;
    daemon
        .set_push_token(
            DEVICE,
            "android",
            "production",
            styr_core::phone::PushPlatform::Fcm,
        )
        .unwrap();
    // Only the Android device is paired, so the throwaway APNs key is never used.
    let der = rcgen::KeyPair::generate().unwrap().serialize_der();
    let pem = format!(
        "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
        STANDARD.encode(der)
    );
    std::fs::write(dir.join(KEY_FILE), pem).unwrap();
    std::fs::write(
        dir.join(CONFIG_FILE),
        r#"{"key_id":"test","team_id":"test","topic":"test"}"#,
    )
    .unwrap();
    assert!(daemon.reload_push(Some(dir)).unwrap());
    let note = Notification {
        title: "Test".into(),
        body: "Test".into(),
        session: None,
        category: None,
        collapse_id: None,
        request: None,
    };
    for _ in 0..2 {
        let results = daemon.push_to_devices(&note, true).await;
        assert!(
            matches!(results.as_slice(), [(_, SendResult::Failed(reason))] if reason.contains("FCM is not configured"))
        );
    }
    let sample = sample_health(daemon, 1).await;
    assert_eq!(sample.metrics["push_failures_10m"].value, Some(0));
    server.stop().await;
}
