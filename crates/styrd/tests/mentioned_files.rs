//! Exercise the mentioned-document route without binding a network socket.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::sync::Arc;

use axum::http::StatusCode;
use axum::serve::Listener;
use styr_core::audit::{AuditEntry, AuditKind};
use styr_core::event::{EventSource, now_ms};
use styr_core::ids::{AgentKind, NativeSessionRef, SessionId};
use styr_core::ipc::{Request, Response, SessionUpdate};
use styrd::policy::{Mode, Role};
use styrd::{Daemon, auth, store::Store};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::sync::{mpsc, watch};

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

    fn local_addr(&self) -> std::io::Result<()> {
        Ok(())
    }
}

fn share(daemon: &Daemon, name: &str, cwd: &Path) -> SessionId {
    let native = NativeSessionRef::new(AgentKind::Claude, name);
    let mut update = SessionUpdate::for_native(native.clone());
    update.cwd = Some(cwd.into());
    daemon.ingest(&update, EventSource::Daemon, vec![]).unwrap();
    daemon.set_sharing(&native, true).unwrap()
}

async fn file_opens(daemon: &Arc<Daemon>) -> Vec<AuditEntry> {
    let response = daemon
        .handle(Request::Audit {
            since_ms: 0,
            limit: 50,
            person: None,
        })
        .await;
    let Response::Audit { entries } = response else {
        panic!("expected audit entries, got {response:?}");
    };
    entries
        .into_iter()
        .filter(|entry| entry.kind == AuditKind::FileOpen)
        .collect()
}

async fn get(
    connections: &mpsc::Sender<DuplexStream>,
    token: &str,
    session: &SessionId,
    path: &str,
) -> (StatusCode, String, String) {
    let (mut client, server) = tokio::io::duplex(8192);
    connections.send(server).await.unwrap();
    let mut url = reqwest::Url::parse(&format!("http://styr.test/v1/mentioned/{session}")).unwrap();
    url.query_pairs_mut().append_pair("path", path);
    let query = url.query().unwrap();
    let request = format!(
        "GET {}?{query} HTTP/1.1\r\nHost: styr.test\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n",
        url.path(),
    );
    client.write_all(request.as_bytes()).await.unwrap();
    let mut response = String::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        client.read_to_string(&mut response),
    )
    .await
    .unwrap()
    .unwrap();
    let (headers, body) = response.split_once("\r\n\r\n").unwrap();
    let code = headers.split_whitespace().nth(1).unwrap();
    (
        StatusCode::from_bytes(code.as_bytes()).unwrap(),
        headers.to_owned(),
        body.to_owned(),
    )
}

#[test]
fn mentioned_documents_follow_file_browser_scope() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().canonicalize().unwrap();
    // SAFETY: this is the only test in this binary and the runtime starts below.
    unsafe { std::env::set_var("HOME", &home) };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(check_mentioned_documents(&home));
}

async fn check_mentioned_documents(home: &Path) {
    let workspace = home.join("projects");
    let repo = workspace.join("repo");
    let restricted = home.join("restricted");
    fs::create_dir_all(repo.join("output/overflow")).unwrap();
    fs::create_dir_all(&restricted).unwrap();
    fs::write(repo.join("README.md"), "# Shared\n").unwrap();
    fs::write(repo.join("output/report.pdf"), "%PDF-1.7").unwrap();
    fs::write(repo.join("output/duplicate.pdf"), "%PDF-archive").unwrap();
    fs::write(repo.join("output/credentials.json"), "{}").unwrap();
    fs::write(repo.join("source.rs"), "fn main() {}").unwrap();
    fs::write(workspace.join("outside.pdf"), "%PDF-1.7").unwrap();
    fs::write(restricted.join("private.md"), "# Restricted\n").unwrap();
    symlink("report.pdf", repo.join("output/report.txt")).unwrap();
    symlink("../outside.pdf", repo.join("duplicate.pdf")).unwrap();
    symlink("../source.rs", repo.join("output/source.pdf")).unwrap();
    symlink("credentials.json", repo.join("output/data.json")).unwrap();
    symlink("../README.md", repo.join("output/credentials.md")).unwrap();
    symlink("../../outside.pdf", repo.join("output/link.pdf")).unwrap();
    // The matches in output are visited before the traversal enters overflow.
    for i in 0..5000 {
        fs::write(repo.join(format!("output/overflow/{i}")), "").unwrap();
    }

    let mut store = Store::open_in_memory().unwrap();
    store
        .insert_device(
            "phone",
            "Test phone",
            &auth::hash_secret("secret"),
            now_ms(),
        )
        .unwrap();
    store
        .add_person("viewer", "Viewer", Role::Viewer, now_ms())
        .unwrap();
    store
        .add_person("owner", "Owner", Role::Owner, now_ms())
        .unwrap();
    store
        .link_device_to_person("phone", Some("viewer"))
        .unwrap();
    store.set_team_mode(Mode::Team).unwrap();
    let daemon = Daemon::open(store, vec![]).unwrap();
    for path in [workspace, restricted.clone()] {
        let response = daemon
            .handle_as_test_owner(Request::AddWorkspace { path, name: None })
            .await;
        assert!(matches!(response, Response::Ok), "{response:?}");
    }
    let response = daemon
        .handle_as_test_owner(Request::SetWorkspacePerson {
            workspace: "projects".into(),
            person: "viewer".into(),
            approver: false,
            remove: false,
        })
        .await;
    assert!(matches!(response, Response::Ok), "{response:?}");
    let session = share(&daemon, "shared", &repo);
    let peer = share(&daemon, "restricted", &restricted);
    let (_stop, stopped) = watch::channel(false);
    let router = styrd::api::router(daemon.clone(), stopped);
    let (connections, streams) = mpsc::channel(1);
    let server = tokio::spawn(async move {
        axum::serve(MemoryListener(streams), router).await.unwrap();
    });
    let token = auth::make_token("phone", "secret");

    let (status, headers, body) = get(&connections, &token, &session, "report.pdf").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(headers.contains("content-type: application/pdf"));
    assert_eq!(body, "%PDF-1.7");
    let opens = file_opens(&daemon).await;
    let [entry] = opens.as_slice() else {
        panic!("expected one audit entry for the recursive open: {opens:?}");
    };
    assert_eq!(entry.device_id.as_deref(), Some("phone"));
    assert_eq!(entry.person_id.as_deref(), Some("viewer"));
    assert_eq!(
        entry.detail,
        format!("opened {}", repo.join("output/report.pdf").display())
    );

    let (status, _, body) = get(&connections, &token, &session, "./duplicate.pdf").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(file_opens(&daemon).await, opens);

    for (path, mime, body) in [
        ("README.md", "text/markdown", "# Shared\n"),
        ("output/duplicate.pdf", "application/pdf", "%PDF-archive"),
        ("report.txt", "application/pdf", "%PDF-1.7"),
        ("~/projects/outside.pdf", "application/pdf", "%PDF-1.7"),
    ] {
        let (status, headers, actual) = get(&connections, &token, &session, path).await;
        assert_eq!(status, StatusCode::OK, "{path}: {actual}");
        assert!(headers.contains(&format!("content-type: {mime}")));
        assert_eq!(actual, body);
    }

    let opens = file_opens(&daemon).await;
    let absolute_link = repo.join("output/link.pdf");
    for (session, path) in [
        (&session, "output/credentials.json"),
        (&session, "credentials.json"),
        (&session, "data.json"),
        (&session, "credentials.md"),
        (&session, "source.pdf"),
        (&session, "link.pdf"),
        (&session, absolute_link.to_str().unwrap()),
        (&session, "private.md"),
        (&peer, "private.md"),
        (&session, "~/restricted/private.md"),
    ] {
        let (status, _, body) = get(&connections, &token, session, path).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {body}");
    }
    assert_eq!(file_opens(&daemon).await, opens);
    server.abort();
}
