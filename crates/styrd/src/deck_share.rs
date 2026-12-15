//! Public deck links on a loopback listener dedicated to browser access.

use super::Daemon;
use anyhow::{Context, Result, ensure};
use axum::extract::{DefaultBodyLimit, Path, Query, Request, State, rejection::JsonRejection};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{ErrorKind, Write};
use std::net::Ipv4Addr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path as FsPath, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use styr_core::deck::{DeckDetail, DeckProgress, DeckState};
use styr_core::event::now_ms;
use styr_core::ipc::{
    DeckShare, MAX_DECK_SHARE_MS, Request as IpcRequest, Response as IpcResponse,
};
use subtle::ConstantTimeEq;
use tokio::{net::TcpListener, sync::watch, task::JoinHandle};

const MAX_REQUESTS: u16 = 600;
const MAX_MISSES: u16 = 30;
const MINUTE: Duration = Duration::from_secs(60);
const RETENTION_MS: i64 = 30 * 24 * 60 * 60 * 1000;

#[derive(Clone, Serialize, Deserialize)]
struct Entry {
    deck_id: String,
    token_sha256: String,
    created_ms: i64,
    expires_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    revoked_ms: Option<i64>,
}

impl Entry {
    fn summary(&self, token: Option<String>) -> DeckShare {
        DeckShare {
            token,
            deck_id: self.deck_id.clone(),
            created_ms: self.created_ms,
            expires_ms: self.expires_ms,
            revoked: self.revoked_ms.is_some(),
        }
    }

    fn active(&self, now: i64) -> bool {
        self.revoked_ms.is_none() && self.expires_ms > now
    }
}

struct Limits {
    began: Instant,
    misses: u16,
    requests: HashMap<String, u16>,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            began: Instant::now(),
            misses: 0,
            requests: HashMap::new(),
        }
    }
}

pub(super) struct ShareStore {
    path: PathBuf,
    port: Option<u16>,
    /// The daemon uses Tailscale (off in tests): links get the sharing device's
    /// DNS name and Funnel state.
    tailscale: bool,
    /// The sharing device's folder; it runs once this folder exists.
    node_dir: PathBuf,
    entries: Mutex<Vec<Entry>>,
    limits: Mutex<Limits>,
}

impl ShareStore {
    fn load(dir: &FsPath, port: Option<u16>) -> Result<Self> {
        let path = dir.join("deck-shares.json");
        let mut entries: Vec<Entry> = match std::fs::read(&path) {
            Ok(raw) => serde_json::from_slice(&raw).context("invalid deck share store")?,
            Err(e) if e.kind() == ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e.into()),
        };
        let before = entries.len();
        let cutoff = now_ms() - RETENTION_MS;
        entries.retain(|entry| {
            entry.expires_ms >= cutoff && entry.revoked_ms.is_none_or(|revoked| revoked >= cutoff)
        });
        let store = Self {
            path,
            port,
            tailscale: false,
            node_dir: PathBuf::new(),
            entries: Mutex::new(entries),
            limits: Mutex::new(Limits::default()),
        };
        let entries = store.entries.lock().unwrap();
        if entries.len() != before {
            store.save(&entries)?;
        }
        drop(entries);
        Ok(store)
    }

    fn save(&self, entries: &[Entry]) -> Result<()> {
        let mut file = tempfile::NamedTempFile::new_in(self.path.parent().unwrap())?;
        file.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))?;
        serde_json::to_writer_pretty(&mut file, entries)?;
        file.write_all(b"\n")?;
        file.as_file().sync_all()?;
        file.persist(&self.path)?;
        Ok(())
    }

    fn create(&self, id: String, expires_ms: i64) -> Result<DeckShare> {
        let created_ms = now_ms();
        ensure!(
            expires_ms > created_ms && expires_ms <= created_ms + MAX_DECK_SHARE_MS,
            "link expiry must be in the future and at most 30 days away"
        );
        let token = crate::auth::new_secret();
        let entry = Entry {
            deck_id: id,
            token_sha256: token_hash(&token),
            created_ms,
            expires_ms,
            revoked_ms: None,
        };
        let share = entry.summary(Some(token));
        let mut entries = self.entries.lock().unwrap();
        let mut updated = entries.clone();
        updated.push(entry);
        self.save(&updated)?;
        *entries = updated;
        Ok(share)
    }

    fn revoke(&self, id: &str) -> Result<()> {
        let mut entries = self.entries.lock().unwrap();
        let mut updated = entries.clone();
        let now = now_ms();
        let mut changed = false;
        for entry in &mut updated {
            if entry.deck_id == id && entry.revoked_ms.is_none() {
                entry.revoked_ms = Some(now);
                changed = true;
            }
        }
        if changed {
            self.save(&updated)?;
            *entries = updated;
        }
        Ok(())
    }

    fn list(&self) -> Vec<DeckShare> {
        self.entries
            .lock()
            .unwrap()
            .iter()
            .map(|entry| entry.summary(None))
            .collect()
    }

    fn active_deck(&self, hash: &str) -> Option<String> {
        let now = now_ms();
        self.entries
            .lock()
            .unwrap()
            .iter()
            .find(|entry| {
                bool::from(entry.token_sha256.as_bytes().ct_eq(hash.as_bytes()))
                    && entry.active(now)
            })
            .map(|entry| entry.deck_id.clone())
    }

    fn current_limits(&self) -> std::sync::MutexGuard<'_, Limits> {
        let mut limits = self.limits.lock().unwrap();
        if limits.began.elapsed() >= MINUTE {
            *limits = Limits::default();
        }
        limits
    }

    fn charge(&self, hash: &str) -> bool {
        let mut limits = self.current_limits();
        let count = limits.requests.entry(hash.to_owned()).or_default();
        if *count >= MAX_REQUESTS {
            return false;
        }
        *count += 1;
        true
    }

    fn miss(&self) -> Response {
        let mut limits = self.current_limits();
        if limits.misses >= MAX_MISSES {
            return StatusCode::TOO_MANY_REQUESTS.into_response();
        }
        limits.misses += 1;
        not_found()
    }
}

fn token_hash(token: &str) -> String {
    hex::encode(crate::auth::hash_secret(token))
}

/// The public HTTPS port Funnel serves deck links on.
pub(crate) const FUNNEL_PORT: u16 = 8443;

/// The sharing device's folder in the data dir (`styr deck share-node` makes it).
pub(crate) const NODE_DIR: &str = "share-node";

fn share_node(dir: &FsPath) -> Option<styr_core::tailscale::Node> {
    if !dir.is_dir() {
        return None;
    }
    let (_, cli) = styr_core::tailscale::daemon_binaries()?;
    Some(styr_core::tailscale::Node {
        cli,
        socket: dir.join("tailscaled.sock"),
    })
}

/// Keep the sharing device's own `tailscaled` running while its folder exists.
/// It uses userspace networking, so it adds no network interface to the Mac.
async fn run_share_node(dir: PathBuf, mut stop: watch::Receiver<bool>) {
    loop {
        let wait = match share_node(&dir).zip(styr_core::tailscale::daemon_binaries()) {
            None => Duration::from_secs(10),
            Some((node, (tailscaled, _))) => {
                let probe = node.clone();
                let running = tokio::task::spawn_blocking(move || probe.state().is_some())
                    .await
                    .unwrap_or(false);
                if running {
                    // Left over from an earlier daemon; keep using it.
                    Duration::from_secs(30)
                } else {
                    let log = std::fs::File::create(dir.join("tailscaled.log")).ok();
                    let mut cmd = tokio::process::Command::new(tailscaled);
                    cmd.arg("--tun=userspace-networking")
                        .arg(format!("--statedir={}", dir.join("state").display()))
                        .arg(format!("--socket={}", node.socket.display()))
                        .arg("--port=0")
                        .stdin(std::process::Stdio::null())
                        .kill_on_drop(true);
                    if let Some(log) = log
                        && let Ok(err) = log.try_clone()
                    {
                        cmd.stdout(log).stderr(err);
                    }
                    match cmd.spawn() {
                        Ok(mut child) => {
                            tracing::info!("sharing device started");
                            tokio::select! {
                                _ = stop.wait_for(|s| *s) => return,
                                status = child.wait() => {
                                    tracing::warn!(?status, "sharing device stopped");
                                }
                            }
                        }
                        Err(error) => tracing::warn!(%error, "could not start the sharing device"),
                    }
                    Duration::from_secs(5)
                }
            }
        };
        tokio::select! {
            _ = stop.wait_for(|s| *s) => return,
            _ = tokio::time::sleep(wait) => {}
        }
    }
}

impl Daemon {
    /// A new link for deck `id` (the caller has checked it's the owner).
    pub(crate) fn create_deck_link(&self, id: String, expires_ms: i64) -> Result<(DeckShare, u16)> {
        let store = self.deck_shares.get().context("deck share store unavailable")?;
        let port = store.port.context("deck share listener unavailable")?;
        let _operation = self.tasks.operation.lock().unwrap();
        ensure!(usable(self.deck_summary(&id)?.state), "deck is closed");
        let share = store.create(id, expires_ms)?;
        tracing::info!(deck = %share.deck_id, "deck link created");
        Ok((share, port))
    }

    pub(crate) fn revoke_deck_links(&self, id: &str) -> Result<()> {
        self.deck_shares
            .get()
            .context("deck share store unavailable")?
            .revoke(id)
    }

    /// The sharing device ("styrman-share"), once it's set up. Deck links never use
    /// the Mac's own Tailscale device: Funnel on it made its name public.
    pub(crate) fn deck_share_node(&self) -> Option<styr_core::tailscale::Node> {
        let store = self.deck_shares.get().filter(|s| s.tailscale)?;
        share_node(&store.node_dir)
    }

    /// A link's base URL and Funnel state ("on", "off" or "unknown").
    pub(crate) fn deck_link_base(&self, port: u16) -> (String, &'static str) {
        let local = format!("http://127.0.0.1:{port}");
        if !self.deck_shares.get().is_some_and(|s| s.tailscale) {
            return (local, "unknown");
        }
        // Not set up yet: the app offers to turn it on and gets the setup step.
        let Some(node) = self.deck_share_node() else {
            return (local, "off");
        };
        let Some(dns) = node.state().and_then(|s| s.dns_name) else {
            return (local, "unknown");
        };
        let funnel = match styr_core::tailscale::funnel_on(&node, FUNNEL_PORT) {
            Some(true) => "on",
            Some(false) => "off",
            None => "unknown",
        };
        (format!("https://{dns}:{FUNNEL_PORT}"), funnel)
    }

    /// The share listener's local port, when it runs.
    pub(crate) fn deck_share_port(&self) -> Option<u16> {
        self.deck_shares.get().and_then(|s| s.port)
    }

    pub(super) fn handle_deck_share(
        &self,
        req: IpcRequest,
        peer_pid: Option<u32>,
    ) -> Result<IpcResponse> {
        if matches!(req, IpcRequest::DeckShare { .. }) {
            ensure!(
                self.caller_is_owner(peer_pid),
                "only the machine owner may share decks (run it from your own shell, outside an agent session)"
            );
        }
        let store = self
            .deck_shares
            .get()
            .context("deck share store unavailable")?;
        match req {
            IpcRequest::DeckShare { id, expires_ms } => {
                let (share, port) = self.create_deck_link(id, expires_ms)?;
                let (base, _) = self.deck_link_base(port);
                let url = share.token.as_ref().map(|token| format!("{base}/s/{token}"));
                Ok(IpcResponse::DeckShared { share, port, url })
            }
            IpcRequest::DeckUnshare { id } => {
                self.revoke_deck_links(&id)?;
                Ok(IpcResponse::Ok)
            }
            IpcRequest::DeckShares => Ok(IpcResponse::DeckShares {
                shares: store.list(),
                port: store.port,
            }),
            _ => unreachable!("not a deck share request"),
        }
    }
}

pub(crate) async fn start(
    daemon: Arc<Daemon>,
    dir: &FsPath,
    port: u16,
    tailscale: bool,
    mut stop: watch::Receiver<bool>,
) -> Option<JoinHandle<()>> {
    let listener = match TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await {
        Ok(listener) => Some(listener),
        Err(error) => {
            tracing::warn!(port, %error, "could not bind deck share listener");
            None
        }
    };
    let port = listener
        .as_ref()
        .and_then(|l| l.local_addr().ok())
        .map(|a| a.port());
    let store = match ShareStore::load(dir, port) {
        Ok(store) => ShareStore {
            tailscale,
            node_dir: dir.join(NODE_DIR),
            ..store
        },
        Err(error) => {
            tracing::warn!(%error, "could not load deck share store");
            return None;
        }
    };
    let _ = daemon.deck_shares.set(store);
    if tailscale {
        tokio::spawn(run_share_node(dir.join(NODE_DIR), stop.clone()));
    }
    let listener = listener?;
    let app = router(daemon);
    Some(tokio::spawn(async move {
        if let Err(error) = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = stop.wait_for(|stopped| *stopped).await;
            })
            .await
        {
            tracing::warn!(%error, "deck share listener stopped");
        }
    }))
}

fn router(daemon: Arc<Daemon>) -> Router {
    Router::new()
        .route("/s/{token}", get(page))
        .route("/s/{token}/deck", get(detail))
        .route("/s/{token}/items/{n}/image", get(image))
        .route("/s/{token}/answers", post(answer))
        .route_layer(middleware::from_fn_with_state(daemon.clone(), authorize))
        .route(
            "/s/_/app.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript")],
                    include_str!("../assets/deck_share/app.js"),
                )
            }),
        )
        .route(
            "/s/_/app.css",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/css")],
                    include_str!("../assets/deck_share/app.css"),
                )
            }),
        )
        .fallback(|| async { not_found() })
        .layer(DefaultBodyLimit::max(4 * 1024))
        .layer(middleware::from_fn(response_headers))
        .with_state(daemon)
}

/// Links work while the deck is open, and also once it counts as done: with
/// several annotators each labels every card, and "done" only means every card
/// has someone's answer. A cancelled or expired deck ends its links.
fn usable(state: DeckState) -> bool {
    matches!(state, DeckState::Open | DeckState::Done)
}

/// The `by` written for a link answer, which also selects that person's labels.
fn link_by(name: &str) -> String {
    styr_core::deck::link_by(name)
}

/// A typed name, checked: with a reviewer list it must be on it (ignoring case)
/// and comes back spelled as listed.
fn annotator(reviewers: &[String], raw: &str) -> Result<String, Response> {
    let Some(name) = sanitize_name(raw) else {
        return Err((StatusCode::BAD_REQUEST, "name must be 1–40 characters").into_response());
    };
    if reviewers.is_empty() {
        return Ok(name);
    }
    reviewers
        .iter()
        .find(|r| r.to_lowercase() == name.to_lowercase())
        .cloned()
        .ok_or_else(|| (StatusCode::BAD_REQUEST, "that name isn't on this deck's list").into_response())
}

fn not_found() -> Response {
    (StatusCode::NOT_FOUND, "not found").into_response()
}

async fn response_headers(req: Request, next: Next) -> Response {
    let mut res = next.run(req).await;
    let headers = res.headers_mut();
    for (name, value) in [
        (header::CACHE_CONTROL, "no-store"),
        (header::REFERRER_POLICY, "no-referrer"),
        (
            header::HeaderName::from_static("x-robots-tag"),
            "noindex, nofollow",
        ),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::X_FRAME_OPTIONS, "DENY"),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    res
}

struct AuthorizedDeck {
    hash: String,
    detail: DeckDetail,
}

// Authorize before parsing query parameters or reading an answer body, so
// malformed requests cannot distinguish an invalid link from a closed deck.
async fn authorize(State(daemon): State<Arc<Daemon>>, mut req: Request, next: Next) -> Response {
    let token = req.uri().path().split('/').nth(2).unwrap_or_default();
    let hash = token_hash(token);
    let Some(store) = daemon.deck_shares.get() else {
        return not_found();
    };
    // Wrong links share one budget (then 429). A valid link has its own and is
    // never blocked by others' guessing: internet scanners would otherwise lock
    // real annotators out, and a 256-bit token can't be guessed anyway.
    let Some(id) = store.active_deck(&hash) else {
        return store.miss();
    };
    if !store.charge(&hash) {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    }
    let reader = daemon.clone();
    let detail = match tokio::task::spawn_blocking(move || reader.deck_detail(&id)).await {
        Ok(Ok(detail)) if usable(detail.summary.state) => detail,
        Ok(_) => return store.miss(),
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    // A folder read can outlast an expiry or a concurrent revocation.
    if store.active_deck(&hash).is_none() {
        return store.miss();
    }
    req.extensions_mut()
        .insert(Arc::new(AuthorizedDeck { hash, detail }));
    next.run(req).await
}

async fn page() -> impl IntoResponse {
    (
        [(
            header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' blob:; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
        )],
        Html(include_str!("../assets/deck_share/index.html")),
    )
}

#[derive(Deserialize)]
struct DetailQuery {
    name: Option<String>,
}

/// Without `name`: the deck's title and labels, every item unlabelled. With a
/// name: that annotator's own labels and progress (each person labels every card).
async fn detail(
    State(daemon): State<Arc<Daemon>>,
    Extension(deck): Extension<Arc<AuthorizedDeck>>,
    Query(query): Query<DetailQuery>,
) -> Response {
    let reviewers = deck.detail.summary.reviewers.clone();
    let mine = match query.name.as_deref().map(|raw| annotator(&reviewers, raw)) {
        None => Default::default(),
        Some(Err(res)) => return res,
        Some(Ok(name)) => {
            let id = deck.detail.summary.id.clone();
            match tokio::task::spawn_blocking(move || daemon.deck_labels_by(&id, &link_by(&name))).await {
                Ok(Ok(labels)) => labels,
                Ok(Err(_)) => return (StatusCode::SERVICE_UNAVAILABLE, "the deck's folder can't be read right now").into_response(),
                Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
            }
        }
    };
    let summary = &deck.detail.summary;
    let items: Vec<_> = deck
        .detail
        .items
        .iter()
        .map(|item| {
            let mut item = item.clone();
            item.label = mine.get(&item.id).cloned();
            item
        })
        .collect();
    Json(serde_json::json!({
        "title": summary.title,
        "source": summary.source,
        "labels": summary.labels,
        "reviewers": summary.reviewers,
        "state": summary.state,
        "answered": mine.len(),
        "total": summary.total,
        "items": items,
    }))
    .into_response()
}

#[derive(Deserialize)]
struct ImageQuery {
    context: Option<u8>,
}

async fn image(
    State(daemon): State<Arc<Daemon>>,
    Extension(deck): Extension<Arc<AuthorizedDeck>>,
    Path((_token, n)): Path<(String, String)>,
    Query(query): Query<ImageQuery>,
) -> Response {
    let Ok(n) = n.parse() else {
        return not_found();
    };
    tokio::task::spawn_blocking(move || {
        match daemon.deck_image(&deck.detail.summary.id, n, query.context == Some(1)) {
            Ok((bytes, mime)) => ([(header::CONTENT_TYPE, mime)], bytes).into_response(),
            Err(_) => not_found(),
        }
    })
    .await
    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

#[derive(Deserialize)]
struct Answer {
    id: String,
    label: String,
    name: String,
}

fn sanitize_name(name: &str) -> Option<String> {
    styr_core::deck::annotator_name(name)
}

async fn answer(
    State(daemon): State<Arc<Daemon>>,
    Extension(deck): Extension<Arc<AuthorizedDeck>>,
    body: Result<Json<Answer>, JsonRejection>,
) -> Response {
    let Json(answer) = match body {
        Ok(body) => body,
        Err(e) if e.status() == StatusCode::PAYLOAD_TOO_LARGE => {
            return StatusCode::PAYLOAD_TOO_LARGE.into_response();
        }
        Err(_) => return (StatusCode::BAD_REQUEST, "expected id, label and name").into_response(),
    };
    let name = match annotator(&deck.detail.summary.reviewers, &answer.name) {
        Ok(name) => name,
        Err(res) => return res,
    };
    tokio::task::spawn_blocking(move || {
        let store = daemon.deck_shares.get().unwrap();
        let _operation = daemon.tasks.operation.lock().unwrap();
        let id = &deck.detail.summary.id;
        // The body may take time to arrive. Recheck under the same lock used
        // by deck cancellation and answers from paired phones.
        if !daemon
            .deck_summary(id)
            .is_ok_and(|d| usable(d.state))
            || store.active_deck(&deck.hash).is_none()
        {
            return store.miss();
        }
        let by = link_by(&name);
        match daemon.answer_deck_locked(id, &answer.id, &answer.label, &by) {
            Ok(progress) => {
                daemon.tasks_queue_changed();
                // The page shows the annotator's own progress, not the deck's.
                let answered = daemon
                    .deck_labels_by(id, &by)
                    .map(|mine| mine.len())
                    .unwrap_or(progress.answered);
                Json(DeckProgress { answered, ..progress }).into_response()
            }
            Err(_) => (StatusCode::BAD_REQUEST, "could not record answer").into_response(),
        }
    })
    .await
    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_trimmed_and_stripped_of_controls() {
        assert_eq!(sanitize_name(" \tP\u{7f}at\n "), Some("Pat".into()));
        assert_eq!(sanitize_name(" \n\t "), None);
        assert!(sanitize_name(&"é".repeat(40)).is_some());
        assert_eq!(sanitize_name(&"é".repeat(41)), None);
    }

    #[test]
    fn creation_persists_only_the_hash_and_load_prunes_old_entries() {
        let dir = tempfile::tempdir().unwrap();
        let now = now_ms();
        let store = ShareStore::load(dir.path(), Some(4722)).unwrap();
        assert!(store.create("deck".into(), now).is_err());
        assert!(
            store
                .create("deck".into(), now + MAX_DECK_SHARE_MS + 60_000)
                .is_err()
        );
        let share = store.create("deck".into(), now + 60_000).unwrap();
        assert_eq!(
            std::fs::metadata(&store.path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let token = share.token.unwrap();
        use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
        assert_eq!(URL_SAFE_NO_PAD.decode(&token).unwrap().len(), 32);
        let mut entries: Vec<Entry> =
            serde_json::from_slice(&std::fs::read(&store.path).unwrap()).unwrap();
        let hash = token_hash(&token);
        assert_eq!(entries[0].token_sha256, hash);
        assert!(
            !std::fs::read_to_string(&store.path)
                .unwrap()
                .contains(&token)
        );
        assert_eq!(store.active_deck(&hash).as_deref(), Some("deck"));
        assert!(store.list()[0].token.is_none());

        entries.push(Entry {
            expires_ms: now - RETENTION_MS - 1,
            ..entries[0].clone()
        });
        entries.push(Entry {
            revoked_ms: Some(now - RETENTION_MS - 1),
            ..entries[0].clone()
        });
        store.save(&entries).unwrap();
        let reloaded = ShareStore::load(dir.path(), Some(4722)).unwrap();
        assert_eq!(reloaded.list().len(), 1);
        assert_eq!(reloaded.active_deck(&hash).as_deref(), Some("deck"));
        reloaded.revoke("deck").unwrap();
        let reloaded = ShareStore::load(dir.path(), Some(4722)).unwrap();
        assert!(reloaded.list()[0].revoked);
        assert_eq!(reloaded.active_deck(&hash), None);
    }

    #[test]
    fn request_budgets_reset_after_a_minute() {
        let dir = tempfile::tempdir().unwrap();
        let store = ShareStore::load(dir.path(), Some(4722)).unwrap();
        for _ in 0..MAX_REQUESTS {
            assert!(store.charge("first"));
        }
        assert!(!store.charge("first"));
        assert!(store.charge("second"));
        for _ in 0..MAX_MISSES {
            assert_eq!(store.miss().status(), StatusCode::NOT_FOUND);
        }
        assert_eq!(store.miss().status(), StatusCode::TOO_MANY_REQUESTS);
        // Guessing doesn't use up a valid link's budget.
        assert!(store.charge("second"));
        store.limits.lock().unwrap().began -= MINUTE;
        assert!(store.charge("first"));
        assert_eq!(store.miss().status(), StatusCode::NOT_FOUND);
    }
}
