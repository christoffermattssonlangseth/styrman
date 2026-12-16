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
    BoardGroup, DeckShare, MAX_DECK_SHARE_MS, Request as IpcRequest, Response as IpcResponse,
};
use subtle::ConstantTimeEq;
use tokio::{sync::watch, task::JoinHandle};

const MAX_REQUESTS: u16 = 600;
const MAX_TEAM_REQUESTS: u16 = 6000;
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
    /// A team page (`deck_id` "board"): every deck from these sources.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    board: Option<Board>,
    /// Not a link: "Stop sharing" on this deck, which also keeps it off team
    /// pages until it's shared again. Never matches a token.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    withdrawn: bool,
}

const SHARE_URL_KEY: &str = "deck_share_url";

/// The id a team page's link is listed and revoked under.
pub(crate) const BOARD_ID: &str = "board";

#[derive(Clone, Serialize, Deserialize)]
struct Board {
    title: String,
    groups: Vec<BoardGroup>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    theme: Option<String>,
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
        self.create_entry(id, None, expires_ms)
    }

    fn create_entry(&self, id: String, board: Option<Board>, expires_ms: i64) -> Result<DeckShare> {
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
            board,
            withdrawn: false,
        };
        let share = entry.summary(Some(token));
        let mut entries = self.entries.lock().unwrap();
        let mut updated = entries.clone();
        // Sharing a deck again puts it back on team pages.
        let deck = entry.deck_id.clone();
        updated.retain(|e| !(e.withdrawn && e.deck_id == deck));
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
        if id != BOARD_ID && !updated.iter().any(|e| e.withdrawn && e.deck_id == id) {
            updated.push(Entry {
                deck_id: id.to_owned(),
                token_sha256: String::new(),
                created_ms: now,
                expires_ms: i64::MAX,
                revoked_ms: Some(now),
                board: None,
                withdrawn: true,
            });
            changed = true;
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
            .filter(|entry| !entry.withdrawn)
            .map(|entry| entry.summary(None))
            .collect()
    }

    /// A live link reaches deck `id`: its own, or a team page for `source`.
    fn reaches(&self, id: &str, source: &str) -> bool {
        let now = now_ms();
        let entries = self.entries.lock().unwrap();
        if entries.iter().any(|e| e.withdrawn && e.deck_id == id) {
            return false;
        }
        entries.iter().any(|e| {
            e.active(now)
                && !e.withdrawn
                && match &e.board {
                    None => e.deck_id == id,
                    Some(b) => b.groups.iter().any(|g| g.source == source),
                }
        })
    }

    fn withdrawn(&self, id: &str) -> bool {
        self.entries
            .lock()
            .unwrap()
            .iter()
            .any(|e| e.withdrawn && e.deck_id == id)
    }

    fn active_deck(&self, hash: &str) -> Option<String> {
        self.active_entry(hash).map(|entry| entry.deck_id)
    }

    fn active_entry(&self, hash: &str) -> Option<Entry> {
        let now = now_ms();
        self.entries
            .lock()
            .unwrap()
            .iter()
            .find(|entry| {
                !entry.withdrawn
                    && bool::from(entry.token_sha256.as_bytes().ct_eq(hash.as_bytes()))
                    && entry.active(now)
            })
            .cloned()
    }

    fn current_limits(&self) -> std::sync::MutexGuard<'_, Limits> {
        let mut limits = self.limits.lock().unwrap();
        if limits.began.elapsed() >= MINUTE {
            *limits = Limits::default();
        }
        limits
    }

    fn charge(&self, hash: &str, team: bool) -> bool {
        let mut limits = self.current_limits();
        let count = limits.requests.entry(hash.to_owned()).or_default();
        // A team page link is used by many people at once.
        let max = if team {
            MAX_TEAM_REQUESTS
        } else {
            MAX_REQUESTS
        };
        if *count >= max {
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
        let store = self
            .deck_shares
            .get()
            .context("deck share store unavailable")?;
        let port = store.port.context("deck share listener unavailable")?;
        let _operation = self.tasks.operation.lock().unwrap();
        ensure!(usable(self.deck_summary(&id)?.state), "deck is closed");
        let share = store.create(id, expires_ms)?;
        tracing::info!(deck = %share.deck_id, "deck link created");
        // The app's menu shows whether a deck is shared.
        self.tasks_queue_changed();
        Ok((share, port))
    }

    /// A new team page link (the caller has checked it's the owner).
    pub(crate) fn create_board_link(
        &self,
        title: String,
        groups: Vec<BoardGroup>,
        theme: Option<String>,
        expires_ms: i64,
    ) -> Result<(DeckShare, u16)> {
        ensure!(
            theme.as_deref().is_none_or(|t| t == "haga"),
            "unknown theme (known: haga)"
        );
        let store = self
            .deck_shares
            .get()
            .context("deck share store unavailable")?;
        let port = store.port.context("deck share listener unavailable")?;
        let title = sanitize_name(&title).unwrap_or_else(|| "Decks".into());
        ensure!(!groups.is_empty(), "a team page needs at least one source");
        let groups = groups
            .into_iter()
            .map(|g| {
                let source = g.source.trim().to_owned();
                ensure!(!source.is_empty(), "a source can't be empty");
                let label = sanitize_name(&g.label).unwrap_or_else(|| source.clone());
                Ok(BoardGroup { source, label })
            })
            .collect::<Result<Vec<_>>>()?;
        let share = store.create_entry(
            BOARD_ID.into(),
            Some(Board {
                title,
                groups,
                theme,
            }),
            expires_ms,
        )?;
        tracing::info!("team page link created");
        self.tasks_queue_changed();
        Ok((share, port))
    }

    /// The decks a team page lists, per group (oldest first): every deck from
    /// its sources that isn't cancelled, expired or withdrawn, with `name`'s own
    /// count (`None`: its folder can't be read right now).
    #[allow(clippy::type_complexity)]
    fn board_decks(
        &self,
        groups: &[BoardGroup],
        name: Option<&str>,
    ) -> Result<Vec<(String, Vec<(styr_core::deck::DeckSummary, Option<usize>)>)>> {
        let store = self.deck_shares.get();
        let sources: Vec<&str> = groups.iter().map(|g| g.source.as_str()).collect();
        let all = self.source_decks(&sources, name)?;
        Ok(groups
            .iter()
            .map(|g| {
                let mut decks: Vec<_> = all
                    .iter()
                    .filter(|(d, _)| {
                        d.source == g.source
                            && usable(d.state)
                            && !store.is_some_and(|s| s.withdrawn(&d.id))
                    })
                    .cloned()
                    .collect();
                decks.sort_by_key(|(d, _)| d.created_ms);
                (g.label.clone(), decks)
            })
            .collect())
    }

    /// Whether a browser link reaches this deck now (for the app's menu).
    pub(crate) fn deck_is_shared(&self, id: &str, source: &str) -> bool {
        self.deck_shares
            .get()
            .is_some_and(|s| s.reaches(id, source))
    }

    pub(crate) fn revoke_deck_links(&self, id: &str) -> Result<()> {
        self.deck_shares
            .get()
            .context("deck share store unavailable")?
            .revoke(id)?;
        self.tasks_queue_changed();
        Ok(())
    }

    /// The sharing device ("styrman-share"), once it's set up. Deck links never use
    /// the Mac's own Tailscale device: Funnel on it made its name public.
    pub(crate) fn deck_share_node(&self) -> Option<styr_core::tailscale::Node> {
        let store = self.deck_shares.get().filter(|s| s.tailscale)?;
        share_node(&store.node_dir)
    }

    /// `styr config share-url`: the public address links use instead of the
    /// sharing device's (e.g. a Cloudflare Tunnel on the owner's domain).
    pub fn deck_share_url(&self) -> Result<Option<String>> {
        self.lock().store.meta(SHARE_URL_KEY)
    }

    /// An `https://host[:port]` address (no path), or `"off"` to clear it.
    pub fn set_deck_share_url(&self, url: &str) -> Result<()> {
        let mut g = self.lock();
        let url = url.trim().trim_end_matches('/');
        if matches!(url, "off" | "") {
            return g.store.delete_meta(SHARE_URL_KEY);
        }
        let host = url
            .strip_prefix("https://")
            .context("the address must start with https://")?;
        ensure!(
            !host.is_empty()
                && host
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':')),
            "give just the address, like https://decks.example.com (no path)"
        );
        g.store.set_meta(SHARE_URL_KEY, url)
    }

    /// A link's base URL and Funnel state ("on", "off" or "unknown").
    pub(crate) fn deck_link_base(&self, port: u16) -> (String, &'static str) {
        let local = format!("http://127.0.0.1:{port}");
        // The owner's own public address wins (its tunnel is theirs to run).
        if let Ok(Some(url)) = self.deck_share_url() {
            return (url, "on");
        }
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
        if matches!(
            req,
            IpcRequest::DeckShare { .. }
                | IpcRequest::DeckBoardShare { .. }
                | IpcRequest::DeckUnshare { .. }
        ) {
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
                let url = share
                    .token
                    .as_ref()
                    .map(|token| format!("{base}/s/{token}"));
                Ok(IpcResponse::DeckShared { share, port, url })
            }
            IpcRequest::DeckBoardShare {
                title,
                groups,
                expires_ms,
                theme,
            } => {
                let (share, port) = self.create_board_link(title, groups, theme, expires_ms)?;
                let (base, _) = self.deck_link_base(port);
                let url = share
                    .token
                    .as_ref()
                    .map(|token| format!("{base}/s/{token}"));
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
    let listener = match daemon
        .preview
        .ports
        .bind((Ipv4Addr::LOCALHOST, port).into())
        .await
    {
        Ok(listener) => Some(listener),
        Err(error) => {
            tracing::warn!(port, %error, "could not bind deck share listener");
            None
        }
    };
    let port = listener
        .as_ref()
        .and_then(|(l, _)| l.local_addr().ok())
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
    let (listener, port) = listener?;
    let app = router(daemon);
    Some(tokio::spawn(async move {
        let _port = port;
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
        // A team page and the decks on it.
        .route("/s/{token}/board", get(board))
        .route("/s/{token}/d/{deck}", get(page))
        .route("/s/{token}/d/{deck}/deck", get(detail))
        .route("/s/{token}/d/{deck}/items/{n}/image", get(image))
        .route("/s/{token}/d/{deck}/answers", post(answer))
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
            "/s/_/board.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript")],
                    include_str!("../assets/deck_share/board.js"),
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

/// A typed name, checked. A name on the reviewer list (ignoring case) comes back
/// spelled as listed; anyone else may add their own name and label too. Only the
/// listed reviewers decide when the deck is done.
fn annotator(reviewers: &[String], raw: &str) -> Result<String, Response> {
    let Some(name) = sanitize_name(raw) else {
        return Err((StatusCode::BAD_REQUEST, "name must be 1–40 characters").into_response());
    };
    Ok(reviewers
        .iter()
        .find(|r| r.to_lowercase() == name.to_lowercase())
        .cloned()
        .unwrap_or(name))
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

struct AuthorizedBoard {
    board: Board,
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
    let Some(entry) = store.active_entry(&hash) else {
        return store.miss();
    };
    if !store.charge(&hash, entry.board.is_some()) {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    }
    // `/s/{token}/…`: a deck link's own routes, or a team page's `board` and
    // `d/{deck}/…` (only decks from the page's sources).
    let rest: Vec<String> = req
        .uri()
        .path()
        .split('/')
        .skip(3)
        .map(str::to_owned)
        .collect();
    let id = match (&entry.board, rest.first().map(String::as_str)) {
        (None, Some("board" | "d")) => return store.miss(),
        (None, _) => entry.deck_id.clone(),
        (Some(board), None | Some("") | Some("board")) => {
            req.extensions_mut().insert(Arc::new(AuthorizedBoard {
                board: board.clone(),
            }));
            return next.run(req).await;
        }
        (Some(board), Some("d")) => match rest.get(1) {
            Some(id) if !id.is_empty() => {
                // Source first, from the record alone: a deck from elsewhere
                // never gets its folder read through this link.
                let on_page = daemon
                    .deck_source(id)
                    .is_ok_and(|source| board.groups.iter().any(|g| g.source == source));
                if !on_page || store.withdrawn(id) {
                    return store.miss();
                }
                id.clone()
            }
            _ => return store.miss(),
        },
        (Some(_), _) => return store.miss(),
    };
    let reader = daemon.clone();
    let detail = match tokio::task::spawn_blocking(move || reader.deck_detail(&id)).await {
        Ok(Ok(detail)) if usable(detail.summary.state) => detail,
        Ok(_) => return store.miss(),
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    if let Some(board) = &entry.board {
        let source = &detail.summary.source;
        if !board.groups.iter().any(|g| &g.source == source) {
            return store.miss();
        }
    }
    // A folder read can outlast an expiry or a concurrent revocation.
    if store.active_deck(&hash).is_none() {
        return store.miss();
    }
    req.extensions_mut()
        .insert(Arc::new(AuthorizedDeck { hash, detail }));
    next.run(req).await
}

async fn page(board: Option<Extension<Arc<AuthorizedBoard>>>) -> impl IntoResponse {
    (
        [(
            header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' blob:; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
        )],
        Html(if board.is_some() {
            include_str!("../assets/deck_share/board.html")
        } else {
            include_str!("../assets/deck_share/index.html")
        }),
    )
}

/// A team page: its groups of decks, with `name`'s own progress on each.
async fn board(
    State(daemon): State<Arc<Daemon>>,
    Extension(page): Extension<Arc<AuthorizedBoard>>,
    Query(query): Query<DetailQuery>,
) -> Response {
    let name = match query.name.as_deref().map(|raw| annotator(&[], raw)) {
        None => None,
        Some(Err(res)) => return res,
        Some(Ok(name)) => Some(name),
    };
    tokio::task::spawn_blocking(move || {
        let Ok(groups) = daemon.board_decks(&page.board.groups, name.as_deref()) else {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                "the decks can't be read right now",
            )
                .into_response();
        };
        let mut reviewers: Vec<String> = vec![];
        let groups: Vec<_> = groups
            .into_iter()
            .map(|(label, decks)| {
                let decks: Vec<_> = decks
                    .into_iter()
                    .map(|(d, mine)| {
                        for r in &d.reviewers {
                            if !reviewers
                                .iter()
                                .any(|x| x.to_lowercase() == r.to_lowercase())
                            {
                                reviewers.push(r.clone());
                            }
                        }
                        serde_json::json!({
                            "id": d.id,
                            "title": d.title,
                            "total": d.total,
                            "answered": mine.unwrap_or(0),
                            // Its folder can't be read right now.
                            "unavailable": mine.is_none() && name.is_some(),
                        })
                    })
                    .collect();
                serde_json::json!({ "label": label, "decks": decks })
            })
            .collect();
        Json(serde_json::json!({
            "title": page.board.title,
            "theme": page.board.theme,
            "reviewers": reviewers,
            "groups": groups,
        }))
        .into_response()
    })
    .await
    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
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
            match tokio::task::spawn_blocking(move || daemon.deck_labels_by(&id, &link_by(&name)))
                .await
            {
                Ok(Ok(labels)) => labels,
                Ok(Err(_)) => {
                    return (
                        StatusCode::SERVICE_UNAVAILABLE,
                        "the deck's folder can't be read right now",
                    )
                        .into_response();
                }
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
    Path(params): Path<HashMap<String, String>>,
    Query(query): Query<ImageQuery>,
) -> Response {
    let Some(Ok(n)) = params.get("n").map(|n| n.parse()) else {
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
        if !daemon.deck_summary(id).is_ok_and(|d| usable(d.state))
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
                Json(DeckProgress {
                    answered,
                    ..progress
                })
                .into_response()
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
    fn stopping_a_deck_keeps_it_off_team_pages_until_shared_again() {
        let dir = tempfile::tempdir().unwrap();
        let store = ShareStore::load(dir.path(), Some(4722)).unwrap();
        let later = now_ms() + 60_000;
        let link = store.create("deck".into(), later).unwrap();
        store.revoke("deck").unwrap();
        assert!(store.withdrawn("deck"));
        assert!(store.list().iter().all(|s| s.revoked));
        assert_eq!(store.list().len(), 1);
        // The marker never matches a token, even an empty one.
        assert!(store.active_entry(&token_hash("")).is_none());
        assert!(store.active_entry("").is_none());
        assert!(
            store
                .active_entry(&token_hash(link.token.as_deref().unwrap()))
                .is_none()
        );
        // It survives a restart, and sharing again lifts it.
        let store = ShareStore::load(dir.path(), Some(4722)).unwrap();
        assert!(store.withdrawn("deck"));
        store.create("deck".into(), later).unwrap();
        assert!(!store.withdrawn("deck"));
        // Turning team pages off withdraws no deck.
        store.revoke(BOARD_ID).unwrap();
        assert!(!store.withdrawn(BOARD_ID));
    }

    #[test]
    fn request_budgets_reset_after_a_minute() {
        let dir = tempfile::tempdir().unwrap();
        let store = ShareStore::load(dir.path(), Some(4722)).unwrap();
        for _ in 0..MAX_REQUESTS {
            assert!(store.charge("first", false));
        }
        assert!(!store.charge("first", false));
        assert!(store.charge("second", false));
        for _ in 0..MAX_MISSES {
            assert_eq!(store.miss().status(), StatusCode::NOT_FOUND);
        }
        assert_eq!(store.miss().status(), StatusCode::TOO_MANY_REQUESTS);
        // Guessing doesn't use up a valid link's budget.
        assert!(store.charge("second", false));
        store.limits.lock().unwrap().began -= MINUTE;
        assert!(store.charge("first", false));
        assert_eq!(store.miss().status(), StatusCode::NOT_FOUND);
    }
}
