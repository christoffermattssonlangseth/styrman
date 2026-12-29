//! Phone API: `GET /v1/health`, `POST /v1/pair`, `GET /v1/ws`.
//!
//! Bound to loopback and Tailscale addresses (100.64.0.0/10 and
//! fd7a:115c:a1e0::/48 on a tunnel interface), never to 0.0.0.0. Interfaces are
//! rescanned periodically so Tailscale coming up later is picked up.
//! Tailscale encrypts and authenticates the transport; the bearer token
//! authenticates the device. As a fallback for when Tailscale is down, the same
//! API (without pairing) is served over TLS on private local-network addresses;
//! see `lan`. See `styr_core::phone` for the message protocol.

use crate::daemon::checkouts::CheckoutInput;
use crate::daemon::phone_presence::PhonePresence;
use crate::daemon::{BusMsg, Daemon, PhoneDisconnect};
use crate::policy::{Denied, Person};
use anyhow::Context;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{DefaultBodyLimit, FromRequest, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use futures_util::{SinkExt, StreamExt};
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use styr_core::audit::{AuditEntry, AuditKind};
use styr_core::event::{Event, EventKind, OptionKind, now_ms};
use styr_core::ids::{AgentKind, RequestId, SessionId};
use styr_core::ipc::{CheckoutActivity, Response as IpcResponse, SessionSummary};
use styr_core::phone::{
    ClientMsg, LiveHead, PHONE_PROTOCOL, PROMPT_RECEIPTS_HEADER, PairRequest,
    SESSION_ENRICHMENT_HEADER, ServerMsg, SessionEnrichment,
};
use styr_core::workload::{Workload, WorkloadAction};
use tokio::sync::{broadcast, mpsc, oneshot, watch};

const PAGE: u32 = 500;
const START_LEAD_ERROR: &str = "start-lead";
/// The most history one message carries: the phone's WebSocket drops a message
/// over 1 MiB (and with it the connection, again on every reconnect).
const PAGE_BYTES: usize = 256 * 1024;
/// The most sessions one `check_live` looks at.
const LIVE_CHECK_SESSIONS: usize = 64;
const HISTORY_PAGE: u32 = 128;

/// `events` in runs of at most about `limit` bytes of JSON (at least one event each).
fn by_size(events: Vec<Event>, limit: usize) -> Vec<Vec<Event>> {
    let mut out: Vec<Vec<Event>> = vec![];
    let mut size = 0;
    for e in events {
        let n = serde_json::to_string(&e).map_or(0, |j| j.len());
        match out.last_mut() {
            Some(run) if size + n <= limit => run.push(e),
            _ => {
                out.push(vec![e]);
                size = 0;
            }
        }
        size += n;
    }
    out
}

/// Keep one frame from the desired edge of a bounded read. A single event is
/// indivisible, as with legacy replay.
fn history_frame_len<'a>(events: impl Iterator<Item = &'a Event>) -> usize {
    let mut bytes = 0;
    events
        .take_while(|event| {
            let size = serde_json::to_string(event).map_or(0, |json| json.len()) + 1;
            let fits = bytes == 0 || bytes + size <= PAGE_BYTES;
            bytes += size;
            fits
        })
        .count()
}

/// Resolves once `stop` is true (the watch guard is dropped before returning, keeping futures `Send`).
async fn until_stopped(stop: &mut watch::Receiver<bool>) {
    let _ = stop.wait_for(|v| *v).await;
}
const HEARTBEAT: Duration = Duration::from_secs(20);
const PHONE_IDLE: Duration = Duration::from_secs(60);
const CATCH_UP_GAP: Duration = Duration::from_secs(120);
// A slow phone (a big history to decode, a weak network) can take a while to read a
// frame; a gone phone is caught by `PHONE_IDLE` on the reading side. 20 s cut off busy
// iPhones that then reconnected and asked for the same history again.
const PHONE_WRITE_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone)]
pub struct ApiConfig {
    /// 0 picks a free port per address (tests).
    pub port: u16,
    /// Loopback listener for public deck links, separate from the phone API.
    pub share_port: u16,
    pub localhost: bool,
    pub tailscale: bool,
    /// Also serve TLS on the local network (`lan_port`), for when Tailscale is down.
    pub lan: bool,
    pub lan_port: u16,
    /// Restart Tailscale when it claims to run but this machine has no Tailscale address.
    pub heal_tailscale: bool,
    pub rescan: Duration,
}

impl ApiConfig {
    /// `STYR_PORT` (default 4719), `STYR_TAILSCALE=0` to bind loopback only.
    pub fn from_env() -> Self {
        Self {
            port: std::env::var("STYR_PORT")
                .ok()
                .and_then(|p| p.parse().ok())
                .unwrap_or(styr_core::phone::DEFAULT_PORT),
            share_port: std::env::var("STYR_SHARE_PORT")
                .ok()
                .and_then(|p| p.parse().ok())
                .unwrap_or(styr_core::ipc::DEFAULT_DECK_SHARE_PORT),
            localhost: true,
            tailscale: std::env::var("STYR_TAILSCALE")
                .map(|v| v != "0")
                .unwrap_or(true),
            lan: std::env::var("STYR_LAN").map(|v| v != "0").unwrap_or(true),
            lan_port: std::env::var("STYR_LAN_PORT")
                .ok()
                .and_then(|p| p.parse().ok())
                .unwrap_or(styr_core::phone::LAN_PORT),
            // `tailscale down/up` needs root (or `--operator`) on Linux, so the
            // self-heal is a macOS default; STYR_TAILSCALE_HEAL=1 turns it on.
            heal_tailscale: std::env::var("STYR_TAILSCALE_HEAL")
                .map(|v| v != "0")
                .unwrap_or(cfg!(target_os = "macos")),
            rescan: Duration::from_secs(15),
        }
    }

    pub fn loopback_ephemeral() -> Self {
        Self {
            port: 0,
            share_port: 0,
            localhost: true,
            tailscale: false,
            lan: false,
            lan_port: 0,
            heal_tailscale: false,
            rescan: Duration::from_secs(3600),
        }
    }
}

/// Addresses Tailscale assigned to this machine.
pub fn tailscale_addrs() -> Vec<IpAddr> {
    let Ok(ifs) = if_addrs::get_if_addrs() else {
        return vec![];
    };
    let mut out: Vec<IpAddr> = ifs
        .into_iter()
        .filter(|i| i.name.starts_with("utun") || i.name.starts_with("tailscale"))
        .map(|i| i.ip())
        .filter(|ip| match ip {
            IpAddr::V4(v4) => {
                let o = v4.octets();
                o[0] == 100 && (o[1] & 0b1100_0000) == 64 // 100.64.0.0/10
            }
            IpAddr::V6(v6) => {
                let s = v6.segments();
                s[0] == 0xfd7a && s[1] == 0x115c && s[2] == 0xa1e0 // fd7a:115c:a1e0::/48
            }
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

/// This machine's MagicDNS name (`host.tailnet.ts.net`), from the Tailscale CLI.
/// The phone connects by this name: iOS App Transport Security can exempt `ts.net`
/// from TLS, but not raw 100.x addresses.
pub fn tailscale_dns_name() -> Option<String> {
    // Reverse DNS of our Tailscale IPv4 through the system resolver (the CLI
    // needs `TERM` set under launchd; see `styr_core::tailscale::command`).
    for ip in tailscale_addrs() {
        if let IpAddr::V4(v4) = ip
            && let Some(name) = reverse_dns(v4)
            && name.ends_with(".ts.net")
        {
            return Some(name);
        }
    }
    tailscale_dns_name_from_cli()
}

fn reverse_dns(ip: Ipv4Addr) -> Option<String> {
    // SAFETY: getnameinfo with a sockaddr_in we build and a buffer we own.
    unsafe {
        let mut sa: libc::sockaddr_in = std::mem::zeroed();
        sa.sin_family = libc::AF_INET as libc::sa_family_t;
        #[cfg(target_os = "macos")]
        {
            sa.sin_len = std::mem::size_of::<libc::sockaddr_in>() as u8;
        }
        sa.sin_addr = libc::in_addr {
            s_addr: u32::from_ne_bytes(ip.octets()),
        };
        let mut host = [0 as libc::c_char; 1025];
        let rc = libc::getnameinfo(
            &sa as *const libc::sockaddr_in as *const libc::sockaddr,
            std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
            host.as_mut_ptr(),
            host.len() as libc::socklen_t,
            std::ptr::null_mut(),
            0,
            libc::NI_NAMEREQD,
        );
        if rc != 0 {
            return None;
        }
        let name = std::ffi::CStr::from_ptr(host.as_ptr())
            .to_string_lossy()
            .trim_end_matches('.')
            .to_owned();
        (!name.is_empty() && !name.contains('/')).then_some(name)
    }
}

fn tailscale_dns_name_from_cli() -> Option<String> {
    for bin in styr_core::tailscale::CANDIDATES {
        let Ok(out) = styr_core::tailscale::command(bin)
            .args(["status", "--json"])
            .stderr(std::process::Stdio::null())
            .output()
        else {
            continue;
        };
        if !out.status.success() {
            continue;
        }
        let Ok(v) = serde_json::from_slice::<serde_json::Value>(&out.stdout) else {
            continue;
        };
        if let Some(name) = own_dns_name(&v, &tailscale_addrs()) {
            return Some(name);
        }
    }
    None
}

/// `Self.DNSName` from `tailscale status --json`, if that Tailscale is the one with
/// our addresses: a Mac can have two (the app, and a stale Homebrew daemon whose
/// CLI answers for another, older node), and the phone must get this one's name.
fn own_dns_name(status: &serde_json::Value, ours: &[IpAddr]) -> Option<String> {
    let me = &status["Self"];
    let ips: Vec<IpAddr> = me["TailscaleIPs"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|ip| ip.as_str()?.parse().ok())
                .collect()
        })
        .unwrap_or_default();
    if !ours.is_empty() && !ips.iter().any(|ip| ours.contains(ip)) {
        return None;
    }
    let name = me["DNSName"].as_str()?.trim_end_matches('.').to_owned();
    (name.ends_with(".ts.net") && !name.contains('/')).then_some(name)
}

/// Close listeners whose address is gone.
fn close_gone(
    bound: &mut HashMap<IpAddr, (SocketAddr, tokio::task::JoinHandle<()>)>,
    want: &[IpAddr],
) {
    bound.retain(|ip, (addr, task)| {
        let keep = want.contains(ip);
        if !keep {
            tracing::info!(%addr, "address gone; phone API listener closed");
            task.abort();
        }
        keep
    });
}

/// How long Tailscale may claim to run without giving this Mac an address
/// before it's restarted, and how often at most.
const HEAL_AFTER: Duration = Duration::from_secs(30);
const HEAL_EVERY: Duration = Duration::from_secs(10 * 60);

/// Restarts Tailscale when it says Running but this Mac has no Tailscale
/// address (seen on macOS: the tunnel goes, the app keeps saying Running).
#[derive(Default)]
struct Healer {
    missing_since: Option<std::time::Instant>,
    last_try: Option<std::time::Instant>,
}

impl Healer {
    /// `missing`: no Tailscale address now. `online`: the Mac has a network at all
    /// (with none, Tailscale can't work and a restart would not help).
    fn check(&mut self, missing: bool, online: bool) {
        if !missing {
            self.missing_since = None;
            return;
        }
        let now = std::time::Instant::now();
        let since = *self.missing_since.get_or_insert(now);
        if !should_heal(now, since, self.last_try, online) {
            return;
        }
        self.last_try = Some(now);
        tokio::task::spawn_blocking(heal_tailscale);
    }
}

fn should_heal(
    now: std::time::Instant,
    missing_since: std::time::Instant,
    last_try: Option<std::time::Instant>,
    online: bool,
) -> bool {
    online
        && now.duration_since(missing_since) >= HEAL_AFTER
        && last_try.is_none_or(|t| now.duration_since(t) >= HEAL_EVERY)
}

fn heal_tailscale() {
    use styr_core::tailscale;
    let Some(cli) = tailscale::cli() else { return };
    // Stopped or logged out on purpose: leave it alone.
    match tailscale::state(&cli) {
        Some(st) if st.backend == "Running" => {}
        _ => return,
    }
    tracing::warn!(
        "Tailscale says Running but this machine has no Tailscale address; restarting it"
    );
    match tailscale::restart(&cli) {
        Ok(()) => tracing::info!("Tailscale restarted"),
        Err(e) => tracing::warn!("could not restart Tailscale: {e}"),
    }
}

fn wss_url(addr: SocketAddr) -> String {
    format!("wss://{addr}/v1/ws")
}

/// The phone-API URLs whose host is a Tailscale IPv4 address (100.64.0.0/10).
fn tailscale_ip_urls(urls: &[String]) -> Vec<String> {
    urls.iter()
        .filter(|u| {
            u.strip_prefix("ws://")
                .and_then(|rest| rest.split(':').next())
                .and_then(|host| host.parse::<std::net::Ipv4Addr>().ok())
                .is_some_and(|ip| ip.octets()[0] == 100 && (ip.octets()[1] & 0xc0) == 64)
        })
        .cloned()
        .collect()
}

#[cfg(test)]
#[test]
fn tailscale_ip_urls_keep_only_tailscale_addresses() {
    let urls = [
        "ws://mac.tail.ts.net:4719/v1/ws",
        "ws://100.126.198.54:4719/v1/ws",
        "ws://[fd7a:115c:a1e0::1]:4719/v1/ws",
        "ws://127.0.0.1:4719/v1/ws",
        "ws://100.200.0.1:4719/v1/ws",
    ]
    .map(String::from);
    assert_eq!(
        tailscale_ip_urls(&urls),
        vec!["ws://100.126.198.54:4719/v1/ws"]
    );
}

fn ws_url(addr: SocketAddr) -> String {
    match addr {
        SocketAddr::V4(a) => format!("ws://{a}/v1/ws"),
        SocketAddr::V6(a) => format!("ws://[{}]:{}/v1/ws", a.ip(), a.port()),
    }
}

#[path = "night_api.rs"]
mod night_api;
#[path = "preview.rs"]
pub(crate) mod preview;
#[path = "results_api.rs"]
mod results_api;
#[path = "app_routes.rs"]
mod app_routes;

#[derive(Clone)]
struct AppState {
    daemon: Arc<Daemon>,
    stop: watch::Receiver<bool>,
}

pub fn router(daemon: Arc<Daemon>, stop: watch::Receiver<bool>) -> Router {
    router_with(daemon, stop, true)
}

/// `pairing`: offer `/v1/pair` (not on the local-network fallback, where the
/// phone has no pinned certificate yet).
pub fn router_with(daemon: Arc<Daemon>, stop: watch::Receiver<bool>, pairing: bool) -> Router {
    router_with_catch_up_gap(daemon, stop, pairing, CATCH_UP_GAP)
}

/// Allows connection tests to simulate an absence without a two-minute wait.
#[doc(hidden)]
pub fn router_with_catch_up_gap(
    daemon: Arc<Daemon>,
    stop: watch::Receiver<bool>,
    pairing: bool,
    catch_up_gap: Duration,
) -> Router {
    let mut r = Router::new().route("/v1/health", get(health));
    if pairing {
        r = r
            .route(
                "/v1/pair",
                post(pair).layer(axum::extract::DefaultBodyLimit::max(16 * 1024)),
            )
            .route(
                "/v1/pair/challenge",
                post(pair_challenge).layer(axum::extract::DefaultBodyLimit::max(1024)),
            )
            // Other apps (docs/apps.md).
            .route(
                "/v1/app/pair",
                post(app_routes::pair).layer(axum::extract::DefaultBodyLimit::max(4 * 1024)),
            );
    }
    r.route("/v1/ws", get(ws).layer(Extension(catch_up_gap)))
        .route("/v1/app/ws", get(app_routes::ws))
        .route("/v1/app/file/{session}/{file}", get(app_routes::file))
        .route("/v1/app/upload", post(app_routes::upload))
        .route(
            "/v1/mac-watch",
            post(mac_beat).layer(axum::extract::DefaultBodyLimit::max(1024)),
        )
        .route("/v1/reauth/challenge", post(reauth_challenge))
        .route(
            "/v1/reauth",
            post(reauth).layer(axum::extract::DefaultBodyLimit::max(16 * 1024)),
        )
        .route("/v1/people", get(team_people))
        .route("/v1/workspaces", get(team_workspaces))
        .route(
            "/v1/admin/requests",
            get(admin_pending)
                .post(admin_submit)
                .layer(axum::extract::DefaultBodyLimit::max(16 * 1024)),
        )
        .route(
            "/v1/admin/requests/{id}/decision",
            post(admin_decide).layer(axum::extract::DefaultBodyLimit::max(1024)),
        )
        .route(
            "/v1/claims",
            get(claims_list)
                .post(claims_claim)
                .layer(axum::extract::DefaultBodyLimit::max(4096)),
        )
        .route(
            "/v1/claims/coverage",
            get(claim_coverage_list)
                .post(claim_coverage_grant)
                .layer(axum::extract::DefaultBodyLimit::max(4096)),
        )
        .route(
            "/v1/claims/coverage/{claimer}",
            axum::routing::delete(claim_coverage_end),
        )
        .route(
            "/v1/claims/unclaim",
            post(claims_unclaim).layer(axum::extract::DefaultBodyLimit::max(4096)),
        )
        .route(
            "/v1/claims/notes",
            post(claims_add_note).layer(axum::extract::DefaultBodyLimit::max(16 * 1024)),
        )
        .route(
            "/v1/claims/handoff",
            post(claims_handoff).layer(axum::extract::DefaultBodyLimit::max(16 * 1024)),
        )
        .route("/v1/resume/source/{session}", post(resume_source))
        .route("/v1/resume/checkpoint/{id}", get(resume_checkpoint))
        .route(
            "/v1/resume/preview",
            post(resume_preview).layer(axum::extract::DefaultBodyLimit::max(
                styr_core::resume::MAX_RESUME_JSON,
            )),
        )
        .route(
            "/v1/resume/import",
            post(resume_import).layer(axum::extract::DefaultBodyLimit::max(
                styr_core::resume::MAX_RESUME_JSON,
            )),
        )
        .route(
            "/v1/resume/continued",
            post(resume_record).layer(axum::extract::DefaultBodyLimit::max(4096)),
        )
        .route(
            "/v1/usage/starts/{id}",
            get(usage_start_get)
                .post(usage_start_post)
                .layer(axum::extract::DefaultBodyLimit::max(1024)),
        )
        .route("/v1/live", get(live_snapshot))
        .route("/v1/safe", get(safe_snapshot))
        .route("/v1/status-line", get(status_line))
        .route("/v1/brief/{session}", get(session_brief))
        .route("/v1/upload/{session}", post(upload))
        .route("/v1/file/{session}/{file}", get(shown_file))
        .route("/v1/checks/{session}/run", post(checks_rerun))
        .route("/v1/checks/{session}/{run}", get(checks_output))
        .route("/v1/mentioned/{session}", get(mentioned_file))
        .route("/v1/files", get(files_list))
        .route("/v1/files/read", get(files_read))
        .route("/v1/preview", get(preview::preview).head(preview::preview))
        .route("/v1/results", get(results_api::list))
        .route("/v1/results/{id}", get(results_api::detail))
        .route(
            "/v1/results/{id}/approve",
            post(results_api::approve).layer(axum::extract::DefaultBodyLimit::max(1024)),
        )
        .route("/v1/results/{id}/file", get(results_api::file))
        .route("/v1/nights", get(night_api::list))
        .route("/v1/nights/{id}", get(night_api::detail))
        .route("/v1/nights/{id}/lock", post(night_api::lock))
        .route(
            "/v1/nights/{id}/start",
            post(night_api::start).layer(axum::extract::DefaultBodyLimit::max(1024)),
        )
        .route("/v1/nights/{id}/stop", post(night_api::stop))
        .route(
            "/v1/nights/{id}/apply",
            post(night_api::apply).layer(axum::extract::DefaultBodyLimit::max(1024)),
        )
        .route(
            "/v1/nights/{id}/confirm",
            post(night_api::confirm).layer(axum::extract::DefaultBodyLimit::max(1024)),
        )
        .route("/v1/nights/{id}/leads/{n}/{action}", post(night_api::lead))
        .route(
            "/v1/nights/{id}/dead_ends/{n}/{action}",
            post(night_api::dead_end),
        )
        .route(
            "/v1/tasks",
            post(task_api::post)
                .layer(axum::extract::DefaultBodyLimit::max(32 * 1024 * 1024))
                .get(task_api::list),
        )
        .route(
            "/v1/tasks/{id}",
            get(task_api::detail).delete(task_api::cancel_posted),
        )
        .route("/v1/tasks/{id}/items/{n}/image", get(task_api::asset))
        .route(
            "/v1/tasks/{id}/answers",
            post(task_api::answer).layer(axum::extract::DefaultBodyLimit::max(65536)),
        )
        .route("/v1/tasks/{id}/claim", post(task_api::claim))
        .route("/v1/tasks/{id}/unclaim", post(task_api::unclaim))
        .route("/v1/tasks/{id}/handoff", post(task_api::handoff))
        .route(
            "/v1/tasks/{id}/return",
            post(task_api::return_for_revision).layer(axum::extract::DefaultBodyLimit::max(65536)),
        )
        .route("/v1/decks", get(deck_api::list))
        .route("/v1/decks/{id}", get(deck_api::detail))
        .route("/v1/decks/{id}/items/{n}/image", get(deck_api::image))
        .route(
            "/v1/decks/{id}/answers",
            post(deck_api::answer).layer(axum::extract::DefaultBodyLimit::max(4096)),
        )
        .route("/v1/decks/{id}/cancel", post(deck_api::cancel))
        .route("/v1/decks/{id}/share", post(deck_api::share))
        .route("/v1/decks/{id}/unshare", post(deck_api::unshare))
        .route("/v1/decks/share/funnel", post(deck_api::funnel))
        .route(
            "/v1/speech",
            get(speech_status)
                .post(speech)
                .layer(axum::extract::DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/v1/diagnostics",
            post(diagnostics).layer(axum::extract::DefaultBodyLimit::max(
                crate::diagnostics::MAX_BYTES,
            )),
        )
        .route(
            "/v1/looks-wrong",
            get(looks_wrong_list).post(looks_wrong_save).layer(
                axum::extract::DefaultBodyLimit::max(crate::daemon::looks_wrong::MAX_BYTES),
            ),
        )
        .route("/v1/looks-wrong/{id}/fix", post(looks_wrong_fix))
        .route("/v1/crashes", get(crash_list))
        .route("/v1/crashes/{key}/fix", post(crash_fix))
        .route("/v1/crashes/{key}/done", post(crash_done))
        .route(
            "/v1/prompt/{session}",
            post(prompt_from_notification).layer(axum::extract::DefaultBodyLimit::max(
                4 * crate::prompts::MAX_PROMPT_CHARS + 1024,
            )),
        )
        .route(
            "/v1/permission/{session}/{request}",
            get(permission_get)
                .post(permission_answer)
                .layer(axum::extract::DefaultBodyLimit::max(4 * 1024)),
        )
        .layer(axum::middleware::from_fn(reject_browsers))
        .with_state(AppState { daemon, stop })
}

/// The phone app never sends `Origin`; browsers always do on cross-site requests
/// and WebSocket upgrades. Refusing them stops a web page open on this Mac (or a
/// DNS-rebinding page) from talking to the daemon at all.
async fn reject_browsers(req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    if req.headers().contains_key(header::ORIGIN) {
        return error(StatusCode::FORBIDDEN, "browsers are not allowed");
    }
    next.run(req).await
}

/// Global brake on bad tokens: after `MAX_AUTH_FAILURES` within a minute,
/// WebSocket auth is refused for the rest of that minute.
pub const MAX_AUTH_FAILURES: u32 = 20;

#[derive(Default)]
pub struct AuthThrottle {
    state: std::sync::Mutex<(Option<std::time::Instant>, u32)>,
}

impl AuthThrottle {
    pub fn blocked(&self) -> bool {
        let g = self.state.lock().unwrap_or_else(|p| p.into_inner());
        matches!(g.0, Some(start) if start.elapsed() < Duration::from_secs(60) && g.1 >= MAX_AUTH_FAILURES)
    }

    pub fn failed(&self) {
        let mut g = self.state.lock().unwrap_or_else(|p| p.into_inner());
        match g.0 {
            Some(start) if start.elapsed() < Duration::from_secs(60) => g.1 += 1,
            _ => *g = (Some(std::time::Instant::now()), 1),
        }
        if g.1 == MAX_AUTH_FAILURES {
            tracing::warn!(
                "{MAX_AUTH_FAILURES} failed phone logins in a minute; refusing logins for a minute"
            );
        }
    }
}

/// Reserve the configured phone sockets before loading the session database.
/// The first listener pass adopts these sockets, then handles address changes
/// and bind failures exactly as subsequent passes do.
#[derive(Default)]
pub(crate) struct InitialListeners {
    plain: HashMap<IpAddr, tokio::net::TcpListener>,
    lan: HashMap<IpAddr, tokio::net::TcpListener>,
}

pub(crate) async fn bind_initial(cfg: &ApiConfig) -> InitialListeners {
    let mut listeners = InitialListeners::default();
    let mut want = if cfg.tailscale {
        tailscale_addrs()
    } else {
        vec![]
    };
    if cfg.localhost {
        want.push(IpAddr::V4(Ipv4Addr::LOCALHOST));
    }
    for ip in want {
        if let Ok(listener) = tokio::net::TcpListener::bind((ip, cfg.port)).await {
            listeners.plain.insert(ip, listener);
        }
    }
    if cfg.lan {
        for ip in crate::lan::lan_addrs() {
            if let Ok(listener) = tokio::net::TcpListener::bind((ip, cfg.lan_port)).await {
                listeners.lan.insert(ip, listener);
            }
        }
    }
    listeners
}

/// Keep listeners in sync with the wanted addresses until `stop` flips.
pub async fn run_listeners(daemon: Arc<Daemon>, cfg: ApiConfig, stop: watch::Receiver<bool>) {
    run_listeners_ready(daemon, cfg, stop, InitialListeners::default(), None).await;
}

pub(crate) async fn run_listeners_ready(
    daemon: Arc<Daemon>,
    cfg: ApiConfig,
    mut stop: watch::Receiver<bool>,
    mut initial: InitialListeners,
    mut ready: Option<tokio::sync::oneshot::Sender<()>>,
) {
    let ports = &daemon.preview.ports;
    let _phone_port = (cfg.localhost || cfg.tailscale).then(|| ports.protect(cfg.port));
    let _lan_port = cfg.lan.then(|| ports.protect(cfg.lan_port));
    let _share_port = ports.protect(cfg.share_port);
    // Reserve all already-bound ports before any router can serve requests.
    let protect_initial = |listeners: &mut HashMap<IpAddr, tokio::net::TcpListener>| {
        std::mem::take(listeners)
            .into_iter()
            .map(|(ip, listener)| {
                let port = ports.protect(listener.local_addr().expect("local addr").port());
                (ip, (listener, port))
            })
            .collect::<HashMap<_, _>>()
    };
    let mut initial_plain = protect_initial(&mut initial.plain);
    let mut initial_lan = protect_initial(&mut initial.lan);
    let app = router(daemon.clone(), stop.clone());
    let lan_app = router_with(daemon.clone(), stop.clone(), false);
    let mut bound: HashMap<IpAddr, (SocketAddr, tokio::task::JoinHandle<()>)> = HashMap::new();
    let mut lan_bound: HashMap<IpAddr, (SocketAddr, tokio::task::JoinHandle<()>)> = HashMap::new();
    let mut warned: HashSet<IpAddr> = HashSet::new();
    let mut lan_id: Option<crate::lan::Identity> = None;
    let mut lan_failed = false;
    let mut heal = Healer::default();
    if cfg.tailscale && cfg.heal_tailscale {
        tokio::task::spawn_blocking(|| {
            match styr_core::tailscale::cli()
                .and_then(|c| styr_core::tailscale::state(&c).map(|s| (c, s)))
            {
                Some((cli, st)) => {
                    tracing::info!(cli = %cli.display(), state = %st.backend, "Tailscale CLI usable; will restart Tailscale if its tunnel goes")
                }
                None => tracing::info!(
                    "Tailscale CLI not usable here; Tailscale won't be restarted automatically"
                ),
            }
        });
    }
    let mut dns_name: Option<String> = None;
    let mut rounds: u32 = 0;
    loop {
        let mut want: Vec<IpAddr> = Vec::new();
        if cfg.localhost {
            want.push(IpAddr::V4(Ipv4Addr::LOCALHOST));
        }
        let ts = if cfg.tailscale {
            tailscale_addrs()
        } else {
            vec![]
        };
        want.extend(ts.iter().copied());
        for ip in &want {
            if bound.contains_key(ip) {
                continue;
            }
            let listener = match initial_plain.remove(ip) {
                Some(listener) => Ok(listener),
                None => ports.bind(SocketAddr::new(*ip, cfg.port)).await,
            };
            match listener {
                Ok((listener, port)) => {
                    let addr = listener.local_addr().expect("local addr");
                    let mut s = stop.clone();
                    let app = app.clone();
                    let task = tokio::spawn(async move {
                        let _port = port;
                        let serve = axum::serve(listener, app).with_graceful_shutdown(async move {
                            let _ = s.wait_for(|v| *v).await;
                        });
                        if let Err(e) = serve.await {
                            tracing::warn!(%addr, "phone API listener stopped: {e}");
                        }
                    });
                    tracing::info!(url = %ws_url(addr), "phone API listening");
                    warned.remove(ip);
                    bound.insert(*ip, (addr, task));
                }
                Err(e) => {
                    if warned.insert(*ip) {
                        tracing::warn!(%ip, port = cfg.port, "cannot bind phone API: {e}");
                    }
                }
            }
        }
        initial_plain.clear();
        close_gone(&mut bound, &want);

        // Local-network fallback (TLS).
        let lan_want = if cfg.lan && !lan_failed {
            crate::lan::lan_addrs()
        } else {
            vec![]
        };
        if lan_id.is_none() && !lan_want.is_empty() {
            match daemon.data_dir_path().map(|d| crate::lan::identity(&d)) {
                Some(Ok(id)) => lan_id = Some(id),
                Some(Err(e)) => {
                    tracing::warn!("local-network fallback off: {e:#}");
                    lan_failed = true;
                }
                None => {}
            }
        }
        if let Some(id) = &lan_id {
            for ip in &lan_want {
                if lan_bound.contains_key(ip) {
                    continue;
                }
                let listener = match initial_lan.remove(ip) {
                    Some(listener) => Ok(listener),
                    None => ports.bind(SocketAddr::new(*ip, cfg.lan_port)).await,
                };
                let (tcp, port) = match listener {
                    Ok(t) => t,
                    Err(e) => {
                        if warned.insert(*ip) {
                            tracing::warn!(%ip, port = cfg.lan_port, "cannot bind local-network API: {e}");
                        }
                        continue;
                    }
                };
                let Ok(listener) =
                    crate::lan::TlsListener::protected(tcp, id.acceptor.clone(), port)
                else {
                    continue;
                };
                let addr = axum::serve::Listener::local_addr(&listener).expect("local addr");
                let mut s = stop.clone();
                let app = lan_app.clone();
                let task = tokio::spawn(async move {
                    let serve = axum::serve(listener, app).with_graceful_shutdown(async move {
                        let _ = s.wait_for(|v| *v).await;
                    });
                    if let Err(e) = serve.await {
                        tracing::warn!(%addr, "local-network listener stopped: {e}");
                    }
                });
                tracing::info!(url = %wss_url(addr), "local-network fallback listening");
                warned.remove(ip);
                lan_bound.insert(*ip, (addr, task));
            }
        }
        initial_lan.clear();
        close_gone(&mut lan_bound, &lan_want);
        let mut lan_urls: Vec<String> = lan_bound.values().map(|(a, _)| wss_url(*a)).collect();
        lan_urls.sort();
        daemon.set_lan(lan_urls, lan_id.as_ref().map(|i| i.fingerprint.clone()));

        // Start background maintenance after the first bind pass, even when
        // no configured network interface is currently available.
        if let Some(ready) = ready.take() {
            let _ = ready.send(());
        }

        if cfg.tailscale && cfg.heal_tailscale {
            heal.check(ts.is_empty(), !crate::lan::lan_addrs().is_empty());
        }

        let mut addrs: Vec<SocketAddr> = bound.values().map(|(a, _)| *a).collect();
        addrs.sort_by_key(|a| (a.ip().is_loopback(), a.is_ipv6(), *a)); // Tailscale v4 first
        let ts_v4 = addrs
            .iter()
            .find(|a| a.is_ipv4() && !a.ip().is_loopback())
            .copied();
        if ts_v4.is_some() && (dns_name.is_none() || rounds.is_multiple_of(20)) {
            dns_name = tokio::task::spawn_blocking(tailscale_dns_name)
                .await
                .ok()
                .flatten();
        }
        rounds = rounds.wrapping_add(1);
        let mut urls: Vec<String> = Vec::new();
        if let (Some(name), Some(a)) = (&dns_name, ts_v4) {
            urls.push(format!("ws://{name}:{}/v1/ws", a.port()));
        }
        urls.extend(addrs.into_iter().map(ws_url));
        daemon.set_api_urls(urls);

        tokio::select! {
            _ = until_stopped(&mut stop) => break,
            _ = tokio::time::sleep(cfg.rescan) => {}
        }
    }
    bound.extend(lan_bound);
    for (_, (_, task)) in bound {
        if tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .is_err()
        {
            tracing::warn!("phone API listener did not stop in time");
        }
    }
}

async fn health() -> impl IntoResponse {
    Json(serde_json::json!({"ok": true, "service": "styrd", "protocol": PHONE_PROTOCOL}))
}

fn error(status: StatusCode, msg: &str) -> Response {
    (status, Json(serde_json::json!({"error": msg}))).into_response()
}

fn is_task_kind(kind: styr_core::team::ClaimKind) -> bool {
    matches!(
        kind,
        styr_core::team::ClaimKind::Task | styr_core::team::ClaimKind::Deck
    )
}

fn team_reply<T: serde::Serialize>(result: Result<T, crate::daemon::team::TeamError>) -> Response {
    match result {
        Ok(value) => Json(value).into_response(),
        Err(crate::daemon::team::TeamError(status, message)) => error(status, &message),
    }
}

async fn pair(State(st): State<AppState>, Json(req): Json<PairRequest>) -> Response {
    team_reply(st.daemon.pair_phone(req).await)
}

async fn pair_challenge(
    State(st): State<AppState>,
    Json(req): Json<styr_core::team::PairingChallengeRequest>,
) -> Response {
    team_reply(st.daemon.pairing_challenge(&req.code))
}

async fn reauth_challenge(State(st): State<AppState>, headers: HeaderMap) -> Response {
    let device = match authenticated_device(&st, &headers) {
        Ok(d) => d,
        Err(r) => return r,
    };
    team_reply(st.daemon.reauth_challenge(&device))
}

async fn reauth(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(proof): Json<styr_core::team::SignInProof>,
) -> Response {
    let device = match authenticated_device(&st, &headers) {
        Ok(d) => d,
        Err(r) => return r,
    };
    team_reply(st.daemon.reauth_phone(&device, proof).await)
}

async fn team_people(State(st): State<AppState>, headers: HeaderMap) -> Response {
    let device = match authenticated_device(&st, &headers) {
        Ok(d) => d,
        Err(r) => return r,
    };
    team_reply(st.daemon.list_team_people(&device))
}

async fn team_workspaces(State(st): State<AppState>, headers: HeaderMap) -> Response {
    let device = match authenticated_device(&st, &headers) {
        Ok(d) => d,
        Err(r) => return r,
    };
    team_reply(
        st.daemon
            .list_team_workspaces(&device)
            .map(|workspaces| serde_json::json!({ "workspaces": workspaces })),
    )
}

async fn admin_pending(State(st): State<AppState>, headers: HeaderMap) -> Response {
    let device = match authenticated_device(&st, &headers) {
        Ok(d) => d,
        Err(r) => return r,
    };
    team_reply(st.daemon.list_admin(&device))
}

async fn admin_submit(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(change): Json<styr_core::team::AdminChange>,
) -> Response {
    let device = match authenticated_device(&st, &headers) {
        Ok(d) => d,
        Err(r) => return r,
    };
    let request = match st.daemon.submit_admin(&device, change) {
        Ok(request) => request,
        Err(crate::daemon::team::TeamError(status, message)) => return error(status, &message),
    };
    let n = crate::push::Notification {
        title: "Styrman · Team administration".into(),
        body: "An admin change is waiting for approval.".into(),
        session: None,
        category: Some("ADMIN"),
        collapse_id: None,
        request: Some(request.id.clone()),
    };
    tokio::spawn(async move {
        st.daemon.push_to_devices(&n, true).await;
    });
    (StatusCode::ACCEPTED, Json(request)).into_response()
}

async fn usage_start_get(
    State(st): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    let device = match authenticated_device(&st, &headers) {
        Ok(d) => d,
        Err(r) => return r,
    };
    match st.daemon.usage_start(&id, Some(&device)) {
        Ok(start) => Json(start).into_response(),
        Err(e) => error(StatusCode::NOT_FOUND, &e.to_string()),
    }
}

async fn usage_start_post(
    State(st): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
    Json(choice): Json<styr_core::usage::StartChoice>,
) -> Response {
    let device = match authenticated_device(&st, &headers) {
        Ok(d) => d,
        Err(r) => return r,
    };
    match st
        .daemon
        .decide_start(&id, Some(&device), choice, styr_core::event::now_ms())
    {
        Ok(start) => Json(start).into_response(),
        Err(e) => error(StatusCode::CONFLICT, &e.to_string()),
    }
}

async fn admin_decide(
    State(st): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
    Json(body): Json<styr_core::team::DecideAdminRequest>,
) -> Response {
    let device = match authenticated_device(&st, &headers) {
        Ok(d) => d,
        Err(r) => return r,
    };
    team_reply(st.daemon.resolve_admin(&device, &id, body.decision))
}

async fn claim_coverage_list(State(st): State<AppState>, headers: HeaderMap) -> Response {
    let device = match authenticated_device(&st, &headers) {
        Ok(device) => device,
        Err(response) => return response,
    };
    team_reply(st.daemon.list_claim_coverage(&device))
}

async fn claim_coverage_grant(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<styr_core::team::SetClaimCoverage>,
) -> Response {
    let device = match authenticated_device(&st, &headers) {
        Ok(device) => device,
        Err(response) => return response,
    };
    let daemon = st.daemon.clone();
    match tokio::task::spawn_blocking(move || daemon.grant_claim_coverage(&device, request)).await {
        Ok(Ok(grant)) => {
            let coverage = grant.coverage.clone();
            tokio::spawn(async move {
                if let Some(previous) = grant.previous_cover {
                    st.daemon
                        .notify_replaced_cover(&previous, &grant.coverage)
                        .await;
                }
                for claim in grant.claims {
                    st.daemon
                        .push_claim_coverage(&claim, Some(&grant.coverage.cover_id))
                        .await;
                }
            });
            Json(coverage).into_response()
        }
        Ok(Err(crate::daemon::team::TeamError(status, message))) => error(status, &message),
        Err(_) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "could not grant coverage",
        ),
    }
}

async fn claim_coverage_end(
    State(st): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(claimer): axum::extract::Path<String>,
) -> Response {
    let device = match authenticated_device(&st, &headers) {
        Ok(device) => device,
        Err(response) => return response,
    };
    tokio::task::spawn_blocking(move || team_reply(st.daemon.end_claim_coverage(&device, &claimer)))
        .await
        .unwrap_or_else(|_| error(StatusCode::INTERNAL_SERVER_ERROR, "could not end coverage"))
}

#[derive(serde::Deserialize)]
struct ClaimListQuery {
    #[serde(default)]
    include_tasks: bool,
}

async fn claims_list(
    State(st): State<AppState>,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<ClaimListQuery>,
) -> Response {
    let device = match authenticated_device(&st, &headers) {
        Ok(d) => d,
        Err(r) => return r,
    };
    tokio::task::spawn_blocking(move || {
        team_reply(st.daemon.list_claims(&device, query.include_tasks))
    })
    .await
    .unwrap_or_else(|_| error(StatusCode::INTERNAL_SERVER_ERROR, "could not list claims"))
}

async fn claims_claim(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<styr_core::team::ClaimItemRequest>,
) -> Response {
    let device = match authenticated_device(&st, &headers) {
        Ok(d) => d,
        Err(r) => return r,
    };
    tokio::task::spawn_blocking(move || {
        let task = is_task_kind(req.item_kind);
        let r = st.daemon.claim_item(&device, req);
        if task && r.is_ok() {
            st.daemon.tasks_queue_changed();
        }
        team_reply(r)
    })
    .await
    .unwrap_or_else(|_| error(StatusCode::INTERNAL_SERVER_ERROR, "could not claim item"))
}

async fn claims_unclaim(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<styr_core::team::UnclaimItemRequest>,
) -> Response {
    let device = match authenticated_device(&st, &headers) {
        Ok(d) => d,
        Err(r) => return r,
    };
    tokio::task::spawn_blocking(move || {
        let task = is_task_kind(req.item_kind);
        let r = st.daemon.unclaim_item(&device, req);
        if task && matches!(r, Ok(true)) {
            st.daemon.tasks_queue_changed();
        }
        team_reply(r.map(|cleared| serde_json::json!({ "cleared": cleared })))
    })
    .await
    .unwrap_or_else(|_| error(StatusCode::INTERNAL_SERVER_ERROR, "could not unclaim item"))
}

async fn claims_add_note(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<styr_core::team::AddClaimNoteRequest>,
) -> Response {
    let device = match authenticated_device(&st, &headers) {
        Ok(d) => d,
        Err(r) => return r,
    };
    tokio::task::spawn_blocking(move || team_reply(st.daemon.add_claim_note(&device, req)))
        .await
        .unwrap_or_else(|_| error(StatusCode::INTERNAL_SERVER_ERROR, "could not add note"))
}

async fn claims_handoff(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<styr_core::team::HandOffRequest>,
) -> Response {
    let device = match authenticated_device(&st, &headers) {
        Ok(d) => d,
        Err(r) => return r,
    };
    let daemon = st.daemon.clone();
    let task_kind = is_task_kind(req.item_kind);
    let (claim, target_id, actor_id, actor_name) =
        match tokio::task::spawn_blocking(move || daemon.hand_off_item(&device, req)).await {
            Ok(Ok(res)) => res,
            Ok(Err(crate::daemon::team::TeamError(status, message))) => {
                return error(status, &message);
            }
            Err(_) => return error(StatusCode::INTERNAL_SERVER_ERROR, "could not hand off item"),
        };
    if task_kind {
        st.daemon.tasks_queue_changed();
    }
    if target_id != actor_id {
        let n = if claim.item_kind == styr_core::team::ClaimKind::Task {
            crate::daemon::task::task_handoff_notification(&claim.item_id)
        } else {
            crate::push::Notification {
                title: "Styrman".into(),
                body: format!("{actor_name} handed you an item"),
                session: None,
                category: Some("HANDOFF"),
                collapse_id: Some(format!("handoff-{}", claim.item_id)),
                request: None,
            }
        };
        tokio::spawn(async move {
            st.daemon.push_to_person(&target_id, &n).await;
        });
    }
    Json(claim).into_response()
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
        .map(str::trim)
}

/// The device behind the request's bearer token (with the same brake on bad tokens as the WebSocket).
#[allow(clippy::result_large_err)] // the Err is the ready response, used once
fn authed(
    st: &AppState,
    headers: &HeaderMap,
    need: Need<'_>,
    session: Option<&SessionId>,
) -> Result<(String, Option<Person>), Response> {
    let device = authenticated_device(st, headers)?;
    match st.daemon.check(&device, need, session) {
        Ok(person) => Ok((device, person)),
        Err(denied) => {
            audit_denial(&st.daemon, &device, need, session, &denied);
            Err(error(
                StatusCode::FORBIDDEN,
                &format!("Not allowed: {denied}."),
            ))
        }
    }
}

/// In personal mode every paired phone is the owner, and team mode requires
/// the authenticated person's owner role.
#[allow(clippy::result_large_err)]
fn authed_owner(
    st: &AppState,
    headers: &HeaderMap,
    message: &str,
) -> Result<(String, Option<Person>), Response> {
    let actor = authed(st, headers, Need::Read, None)?;
    if actor
        .1
        .as_ref()
        .is_some_and(|p| p.role != crate::policy::Role::Owner)
    {
        return Err(error(StatusCode::FORBIDDEN, message));
    }
    Ok(actor)
}

#[allow(clippy::result_large_err)]
fn authenticated_device(st: &AppState, headers: &HeaderMap) -> Result<String, Response> {
    if st.daemon.auth_throttle.blocked() {
        return Err(error(
            StatusCode::TOO_MANY_REQUESTS,
            "too many failed logins; try again in a minute",
        ));
    }
    match bearer(headers).and_then(|t| st.daemon.authenticate(t)) {
        Some(device) => Ok(device),
        // A posting token on a phone route is a misconfigured poster, not a
        // login attempt: refuse it without locking out the phones.
        None if bearer(headers)
            .is_some_and(|t| t.starts_with(crate::daemon::task::posting::TOKEN_PREFIX)) =>
        {
            Err(error(
                StatusCode::UNAUTHORIZED,
                "missing or invalid device token",
            ))
        }
        None => {
            st.daemon.auth_throttle.failed();
            Err(error(
                StatusCode::UNAUTHORIZED,
                "missing or invalid device token",
            ))
        }
    }
}

/// Refresh the widget over the paired connection. The push itself carries no snapshot.
async fn live_snapshot(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(response) = authed(&st, &headers, Need::Read, None) {
        return response;
    }
    match st.daemon.summaries(false) {
        Ok(sessions) => Json(crate::live::LiveState::of(&sessions, false)).into_response(),
        Err(e) => {
            tracing::warn!("widget snapshot failed: {e:#}");
            error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "could not load session status",
            )
        }
    }
}

/// The app's safe screen: sessions and what they ask (see `quick::SafeSnapshot`).
async fn safe_snapshot(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(response) = authed(&st, &headers, Need::Read, None) {
        return response;
    }
    match st.daemon.safe_snapshot() {
        Ok(snapshot) => Json(snapshot).into_response(),
        Err(e) => {
            tracing::warn!("safe screen snapshot failed: {e:#}");
            error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "could not load the sessions",
            )
        }
    }
}

/// What Siri and the Action button are told (see `status_line`).
async fn status_line(State(st): State<AppState>, headers: HeaderMap) -> Response {
    let (device, _) = match authed(&st, &headers, Need::Read, None) {
        Ok(auth) => auth,
        Err(r) => return r,
    };
    match st.daemon.status_line(&device) {
        Ok(line) => Json(line).into_response(),
        Err(e) => {
            tracing::warn!("status line failed: {e:#}");
            error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "could not load session status",
            )
        }
    }
}

#[derive(serde::Deserialize)]
struct BriefQuery {
    #[serde(default)]
    expanded: bool,
    turn: Option<u64>,
}

/// A session in a few words, for the phone's notification (see `quick::SessionBrief`).
async fn session_brief(
    State(st): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(session): axum::extract::Path<String>,
    axum::extract::Query(query): axum::extract::Query<BriefQuery>,
) -> Response {
    let session = SessionId::from(session.as_str());
    if let Err(r) = authed(&st, &headers, Need::Read, Some(&session)) {
        return r;
    }
    match st
        .daemon
        .session_brief(&session, query.expanded, query.turn)
    {
        Ok(Some(b)) => Json(b).into_response(),
        Ok(None) => error(StatusCode::NOT_FOUND, "no such session"),
        Err(e) => {
            tracing::error!("session brief: {e:#}");
            error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "couldn't read the session",
            )
        }
    }
}

/// What an approval asks, for the phone's notification (see `quick`).
async fn permission_get(
    State(st): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path((session, request)): axum::extract::Path<(String, String)>,
) -> Response {
    let session = SessionId::from(session.as_str());
    if let Err(r) = authed(&st, &headers, Need::Read, Some(&session)) {
        return r;
    }
    match st
        .daemon
        .permission_details(&session, &request.as_str().into())
    {
        Ok(Some(d)) => Json(d).into_response(),
        Ok(None) => error(StatusCode::NOT_FOUND, "no such request"),
        Err(e) => {
            tracing::error!("permission details: {e:#}");
            error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "couldn't read the request",
            )
        }
    }
}

#[derive(serde::Deserialize)]
struct UploadQuery {
    name: String,
}

/// An image or file for a message: saved on this Mac, its path returned.
async fn upload(
    State(st): State<AppState>,
    axum::extract::Path(session): axum::extract::Path<String>,
    axum::extract::Query(q): axum::extract::Query<UploadQuery>,
    mut request: Request,
) -> Response {
    let session = SessionId::from(session.as_str());
    let (device, _) = match authed(&st, request.headers(), Need::Prompt, Some(&session)) {
        Ok(auth) => auth,
        Err(r) => return r,
    };
    DefaultBodyLimit::max(crate::uploads::max_bytes(&q.name)).apply(&mut request);
    let body = match axum::body::Bytes::from_request(request, &st).await {
        Ok(body) => body,
        Err(r) => return r.into_response(),
    };
    match st.daemon.save_upload(&session, &q.name, &body) {
        Ok(path) => {
            tracing::info!(%device, bytes = body.len(), path = %path.display(), "upload saved");
            Json(serde_json::json!({"path": path})).into_response()
        }
        Err(e) => error(StatusCode::BAD_REQUEST, &format!("{e:#}")),
    }
}

/// A crash, hang or memory report from the app (iOS MetricKit).
async fn diagnostics(
    State(st): State<AppState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let (device, _) = match authed(&st, &headers, Need::Read, None) {
        Ok(auth) => auth,
        Err(r) => return r,
    };
    let Some(dir) = st.daemon.data_dir_path() else {
        return error(StatusCode::SERVICE_UNAVAILABLE, "no data folder");
    };
    match crate::diagnostics::save(&dir, device.as_str(), &body) {
        Ok(path) => {
            let lines = serde_json::from_slice(&body)
                .map(|v| crate::diagnostics::summary(&v).join("; "))
                .unwrap_or_default();
            tracing::warn!(%device, path = %path.display(), %lines, "diagnostics from the phone");
            Json(serde_json::json!({"ok": true})).into_response()
        }
        Err(e) => error(StatusCode::BAD_REQUEST, &format!("{e:#}")),
    }
}

/// Screen reports ("This looks wrong") show what was on the owner's screen, and
/// fixing one starts an agent: the owner only.
const LOOKS_WRONG_OWNER: &str = "Only the owner can report and fix screen problems.";

/// Crash cards: a stack can name file paths, and Fix it starts an agent.
const CRASHES_OWNER: &str = "Only the owner can see and fix the app's crashes.";

async fn crash_list(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(r) = authed_owner(&st, &headers, CRASHES_OWNER) {
        return r;
    }
    let daemon = st.daemon.clone();
    match tokio::task::spawn_blocking(move || daemon.crash_cards()).await {
        Ok(Ok(list)) => Json(list).into_response(),
        Ok(Err(e)) => error(StatusCode::BAD_REQUEST, &format!("{e:#}")),
        Err(e) => {
            tracing::error!("crash cards: {e}");
            error(StatusCode::INTERNAL_SERVER_ERROR, "couldn't read the crashes")
        }
    }
}

#[derive(serde::Deserialize)]
struct CrashDoneQuery {
    /// The newest crash time the card showed (ms); later crashes stay.
    #[serde(default)]
    seen: Option<i64>,
}

async fn crash_done(
    State(st): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(key): axum::extract::Path<String>,
    axum::extract::Query(query): axum::extract::Query<CrashDoneQuery>,
) -> Response {
    if let Err(r) = authed_owner(&st, &headers, CRASHES_OWNER) {
        return r;
    }
    let daemon = st.daemon.clone();
    match tokio::task::spawn_blocking(move || daemon.crash_done(&key, query.seen)).await {
        Ok(Ok(())) => Json(serde_json::json!({"ok": true})).into_response(),
        Ok(Err(e)) => error(StatusCode::BAD_REQUEST, &format!("{e:#}")),
        Err(e) => {
            tracing::error!("crash done: {e}");
            error(StatusCode::INTERNAL_SERVER_ERROR, "couldn't mark it done")
        }
    }
}

async fn crash_fix(
    State(st): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(key): axum::extract::Path<String>,
) -> Response {
    let (device, person) = match authed_owner(&st, &headers, CRASHES_OWNER) {
        Ok(auth) => auth,
        Err(r) => return r,
    };
    let daemon = st.daemon.clone();
    let (from, owner) = (device.clone(), person.as_ref().map(|p| p.id.clone()));
    let result =
        tokio::task::spawn_blocking(move || daemon.fix_crash(&key, &from, owner.as_deref())).await;
    match result {
        Ok(Ok(fix)) => {
            audit_as(
                &st.daemon,
                &device,
                person.as_ref(),
                AuditEntry::new(AuditKind::StartSession, "started a fix for an app crash"),
            );
            Json(fix).into_response()
        }
        Ok(Err(e)) => error(StatusCode::BAD_REQUEST, &format!("{e:#}")),
        Err(e) => {
            tracing::error!("crash fix: {e}");
            error(StatusCode::INTERNAL_SERVER_ERROR, "couldn't start the fix")
        }
    }
}

async fn looks_wrong_save(
    State(st): State<AppState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if let Err(r) = authed_owner(&st, &headers, LOOKS_WRONG_OWNER) {
        return r;
    }
    match st.daemon.save_looks_wrong(&body) {
        Ok(saved) => Json(saved).into_response(),
        Err(e) => error(StatusCode::BAD_REQUEST, &format!("{e:#}")),
    }
}

async fn looks_wrong_list(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(r) = authed_owner(&st, &headers, LOOKS_WRONG_OWNER) {
        return r;
    }
    match st.daemon.looks_wrong_reports() {
        Ok(list) => Json(list).into_response(),
        Err(e) => error(StatusCode::BAD_REQUEST, &format!("{e:#}")),
    }
}

async fn looks_wrong_fix(
    State(st): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
    body: axum::body::Bytes,
) -> Response {
    let (device, person) = match authed_owner(&st, &headers, LOOKS_WRONG_OWNER) {
        Ok(auth) => auth,
        Err(r) => return r,
    };
    // No body (or one this doesn't understand): the screenshot is not shared.
    let share = serde_json::from_slice::<styr_core::looks_wrong::LooksWrongFixRequest>(&body)
        .is_ok_and(|r| r.share_screenshot);
    let daemon = st.daemon.clone();
    let (from, owner) = (device.clone(), person.as_ref().map(|p| p.id.clone()));
    let result = tokio::task::spawn_blocking(move || {
        daemon.fix_looks_wrong(&id, share, &from, owner.as_deref())
    })
    .await;
    match result {
        Ok(Ok(fix)) => {
            audit_as(
                &st.daemon,
                &device,
                person.as_ref(),
                AuditEntry::new(AuditKind::StartSession, "started a fix for a screen report"),
            );
            Json(fix).into_response()
        }
        Ok(Err(e)) => error(StatusCode::BAD_REQUEST, &format!("{e:#}")),
        Err(e) => {
            tracing::error!("screen report fix: {e}");
            error(StatusCode::INTERNAL_SERVER_ERROR, "couldn't start the fix")
        }
    }
}

/// A file an agent showed (`styr show`).
async fn shown_file(
    State(st): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path((session, file)): axum::extract::Path<(String, String)>,
) -> Response {
    if session == crate::screen_glance::FILE_SESSION {
        return screen_picture(&st, &headers, &file);
    }
    let session = SessionId::from(session.as_str());
    if let Err(r) = authed(&st, &headers, Need::Read, Some(&session)) {
        return r;
    }
    match st.daemon.shown_file(&session, &file) {
        Ok((bytes, mime)) => (
            [
                (axum::http::header::CONTENT_TYPE, mime),
                (
                    axum::http::header::CACHE_CONTROL,
                    "private, max-age=31536000, immutable",
                ),
            ],
            bytes,
        )
            .into_response(),
        Err(_) => error(StatusCode::NOT_FOUND, "no such file"),
    }
}

/// A screen glance's picture: the allowed owner's device that asked, once.
fn screen_picture(st: &AppState, headers: &HeaderMap, token: &str) -> Response {
    let device = match authed(st, headers, Need::Manage, None) {
        Ok((device, _)) => device,
        Err(r) => return r,
    };
    if !st.daemon.screen_glance_allowed(device.as_str()) {
        return error(StatusCode::FORBIDDEN, "this device may not see the screen");
    }
    match st.daemon.screen_glance.fetch(device.as_str(), token) {
        Some(bytes) => (
            [
                (axum::http::header::CONTENT_TYPE, "image/jpeg"),
                (axum::http::header::CACHE_CONTROL, "no-store"),
            ],
            bytes,
        )
            .into_response(),
        None => error(StatusCode::NOT_FOUND, "no such file"),
    }
}

/// A checks run with its output ("Done, checked"), for the sheet behind its row.
async fn checks_output(
    State(st): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path((session, run)): axum::extract::Path<(String, String)>,
) -> Response {
    let session = SessionId::from(session.as_str());
    if let Err(r) = authed(&st, &headers, Need::Read, Some(&session)) {
        return r;
    }
    match st.daemon.checks_output(&session, &run).await {
        Ok(run) => ([(axum::http::header::CACHE_CONTROL, "no-store")], Json(run)).into_response(),
        Err(_) => error(StatusCode::NOT_FOUND, "no such run"),
    }
}

/// Run a session's checks again now ("Run again" on the sheet).
async fn checks_rerun(
    State(st): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(session): axum::extract::Path<String>,
) -> Response {
    let session = SessionId::from(session.as_str());
    if let Err(r) = authed(&st, &headers, Need::Prompt, Some(&session)) {
        return r;
    }
    let daemon = st.daemon.clone();
    let id = session.clone();
    match tokio::task::spawn_blocking(move || daemon.checks_rerun(&id)).await {
        Ok(Ok(())) => StatusCode::ACCEPTED.into_response(),
        Ok(Err(e)) => error(StatusCode::CONFLICT, &format!("{e:#}")),
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "couldn't run the checks"),
    }
}

#[derive(serde::Deserialize)]
struct MentionedQuery {
    path: String,
}

/// A PDF or image a session's reply names, for the phone to open (see `shown`).
async fn mentioned_file(
    State(st): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(session): axum::extract::Path<String>,
    axum::extract::Query(q): axum::extract::Query<MentionedQuery>,
) -> Response {
    let session = SessionId::from(session.as_str());
    let (device, person) = match authed(&st, &headers, Need::Read, Some(&session)) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let daemon = st.daemon.clone();
    let who = person.clone();
    let found = tokio::task::spawn_blocking(move || {
        daemon.mentioned_file_for(&session, &q.path, who.as_ref())
    })
    .await;
    let file = match found {
        Ok(Ok(file)) => file,
        Ok(Err(e)) => return error(StatusCode::NOT_FOUND, &format!("{e:#}")),
        Err(_) => return error(StatusCode::INTERNAL_SERVER_ERROR, "couldn't read it"),
    };
    audit_as(
        &st.daemon,
        &device,
        person.as_ref(),
        AuditEntry::new(AuditKind::FileOpen, format!("opened {}", file.path.display())),
    );
    let name = file
        .path
        .file_name()
        .map(|name| name.to_string_lossy())
        .unwrap_or_default();
    (
        [
            (axum::http::header::CONTENT_TYPE, file.mime.to_owned()),
            (
                axum::http::header::CONTENT_DISPOSITION,
                format!("inline; filename=\"{}\"", name.replace('"', "")),
            ),
        ],
        file.bytes,
    )
        .into_response()
}

#[derive(serde::Deserialize)]
struct FilesQuery {
    #[serde(default)]
    path: String,
    #[serde(default)]
    hidden: bool,
    #[serde(default)]
    offset: u64,
    limit: Option<u64>,
}

fn file_error(e: crate::files::FileError) -> Response {
    let status = StatusCode::from_u16(e.status).unwrap_or(StatusCode::BAD_REQUEST);
    error(status, &e.message)
}

/// A page of a folder for the file browser (home, or the person's workspaces).
async fn files_list(
    State(st): State<AppState>,
    headers: HeaderMap,
    axum::extract::Query(q): axum::extract::Query<FilesQuery>,
) -> Response {
    let (_, person) = match authed(&st, &headers, Need::Read, None) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let daemon = st.daemon.clone();
    let listed = tokio::task::spawn_blocking(move || {
        let scope = daemon.file_scope(person.as_ref())?;
        let opts = crate::files::ListOptions {
            hidden: q.hidden,
            offset: q.offset as usize,
            limit: q.limit.map_or(crate::files::PAGE, |l| l as usize),
        };
        Ok::<_, anyhow::Error>(crate::files::list(&scope, &q.path, &opts))
    })
    .await;
    match listed {
        Ok(Ok(Ok(listing))) => Json(listing).into_response(),
        Ok(Ok(Err(e))) => file_error(e),
        _ => error(StatusCode::INTERNAL_SERVER_ERROR, "couldn't list it"),
    }
}

/// A file for the file browser: text a chunk at a time (`offset`, `limit`), other
/// kinds whole. `X-Styr-Size` is the whole file's size, `X-Styr-Partial` says
/// more of it wasn't sent. Audited as opened.
async fn files_read(
    State(st): State<AppState>,
    headers: HeaderMap,
    axum::extract::Query(q): axum::extract::Query<FilesQuery>,
) -> Response {
    let (device, person) = match authed(&st, &headers, Need::Read, None) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let daemon = st.daemon.clone();
    let who = person.clone();
    let read = tokio::task::spawn_blocking(move || {
        let scope = daemon.file_scope(who.as_ref())?;
        Ok::<_, anyhow::Error>(crate::files::read(&scope, &q.path, q.offset, q.limit))
    })
    .await;
    let file = match read {
        Ok(Ok(Ok(file))) => file,
        Ok(Ok(Err(e))) => return file_error(e),
        _ => return error(StatusCode::INTERNAL_SERVER_ERROR, "couldn't read it"),
    };
    if file.offset == 0 {
        let detail = format!("opened {}", file.path.display());
        audit_as(
            &st.daemon,
            &device,
            person.as_ref(),
            AuditEntry::new(AuditKind::FileOpen, detail),
        );
    }
    let ascii: String = file
        .name
        .chars()
        .filter(|c| c.is_ascii_graphic() || *c == ' ')
        .filter(|c| *c != '"')
        .collect();
    let mut response = file.bytes.into_response();
    let h = response.headers_mut();
    let mut set = |k: &'static str, v: String| {
        if let Ok(v) = axum::http::HeaderValue::from_str(&v) {
            h.insert(k, v);
        }
    };
    set("content-type", file.mime.to_owned());
    set(
        "content-disposition",
        format!("inline; filename=\"{ascii}\""),
    );
    set("x-styr-size", file.size.to_string());
    set("x-styr-offset", file.offset.to_string());
    set(
        "x-styr-partial",
        if file.partial { "1" } else { "0" }.to_owned(),
    );
    response
}

/// Whether this Mac reads aloud, and with which voices. Asking also starts the
/// voice so the first reply doesn't wait for it.
async fn speech_status(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(r) = authed(&st, &headers, Need::Read, None) {
        return r;
    }
    let ready = st
        .daemon
        .data_dir_path()
        .is_some_and(|d| styr_core::voice::installed(&d));
    if ready {
        let daemon = st.daemon.clone();
        tokio::spawn(async move {
            if let Some(dir) = daemon.data_dir_path()
                && let Err(e) = daemon.speech.warm(&dir).await
            {
                tracing::warn!("voice: {e}");
            }
        });
    }
    Json(styr_core::voice::SpeechStatus {
        ready,
        voices: styr_core::voice::catalog(),
    })
    .into_response()
}

/// Text read aloud with Kokoro on this Mac, as WAV.
async fn speech(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<styr_core::voice::SpeechRequest>,
) -> Response {
    if let Err(r) = authed(&st, &headers, Need::Read, None) {
        return r;
    }
    let text = req.text.trim();
    if text.is_empty() {
        return error(StatusCode::BAD_REQUEST, "no text");
    }
    if text.len() > styr_core::voice::MAX_TEXT {
        return error(StatusCode::PAYLOAD_TOO_LARGE, "too much text at once");
    }
    let voice = req
        .voice
        .filter(|v| styr_core::voice::known_voice(v))
        .unwrap_or_else(|| "af_heart".into());
    let speed = req.speed.unwrap_or(1.0).clamp(0.5, 2.0);
    let Some(dir) = st.daemon.data_dir_path() else {
        return error(StatusCode::SERVICE_UNAVAILABLE, "no data folder");
    };
    let t = std::time::Instant::now();
    match st.daemon.speech.say(&dir, text, &voice, speed).await {
        Ok(audio) => {
            tracing::debug!(chars = text.len(), ms = t.elapsed().as_millis() as u64, %voice, "read aloud");
            ([(header::CONTENT_TYPE, "audio/wav")], audio).into_response()
        }
        Err(e @ crate::speech::SpeechError::NotSetUp) => {
            error(StatusCode::SERVICE_UNAVAILABLE, &e.to_string())
        }
        Err(e) => {
            tracing::warn!("read aloud: {e}");
            error(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string())
        }
    }
}

/// Answer an approval from the phone's notification.
async fn permission_answer(
    State(st): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path((session, request)): axum::extract::Path<(String, String)>,
    Json(body): Json<crate::quick::AnswerBody>,
) -> Response {
    let session = SessionId::from(session.as_str());
    let request = RequestId::from(request.as_str());
    let (device, person) = match authed(&st, &headers, Need::Permission(&request), Some(&session)) {
        Ok(auth) => auth,
        Err(r) => return r,
    };
    // Audit only an answer that took effect (not a lost race or a bad option).
    let audit = audit_actor(
        &device,
        person.as_ref(),
        permission_audit(&st.daemon, &session, &request, &body.option),
    );
    match st
        .daemon
        .answer_permission_with_audit(
            &session,
            &request,
            &body.option,
            device.as_str().into(),
            Some(audit),
        )
        .await
    {
        Ok(answer) => {
            tracing::info!(%device, %request, option = %body.option, "permission answered from a notification");
            Json(serde_json::json!({"ok": true, "confirmed": answer.confirmed, "suggestion": answer.suggestion})).into_response()
        }
        Err(message) => error(StatusCode::CONFLICT, &message),
    }
}

/// A reply typed into a notification: sent to the session like a prompt from the app.
async fn prompt_from_notification(
    State(st): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(session): axum::extract::Path<String>,
    Json(body): Json<crate::quick::PromptBody>,
) -> Response {
    let session = SessionId::from(session.as_str());
    let (device, person) = match authed(&st, &headers, Need::Reply, Some(&session)) {
        Ok(auth) => auth,
        Err(r) => return r,
    };
    match send_phone_reply(
        &st.daemon,
        &device,
        person.as_ref(),
        &session,
        &body.text,
        || match body.turn {
            // A next-step button: freshness is decided where the prompt is accepted.
            Some(turn) => {
                st.daemon
                    .send_next_step(&session, &body.text, device.as_str().into(), turn)
            }
            None => st
                .daemon
                .send_prompt(&session, &body.text, device.as_str().into(), None),
        },
    ) {
        Ok(delivery) => {
            tracing::info!(%device, %session, ?delivery, "reply from a notification");
            let queued = matches!(delivery, crate::prompts::Delivery::Queued(_));
            Json(serde_json::json!({"ok": true, "queued": queued})).into_response()
        }
        Err(e) => error(StatusCode::CONFLICT, &e.to_string()),
    }
}

/// Another Mac's heartbeat. Its token (from the owner's phone) does nothing else.
async fn mac_beat(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(beat): Json<styr_core::quiet::MacBeat>,
) -> Response {
    let reply = bearer(&headers)
        .and_then(|t| t.split_once('.'))
        .map(|(id, token)| st.daemon.receive_mac_beat(id, token, &beat, now_ms()));
    match reply {
        Some(Ok(Some(reply))) => Json(reply).into_response(),
        Some(Err(error)) => {
            tracing::warn!(%error, "recording a Mac's heartbeat");
            self::error(StatusCode::INTERNAL_SERVER_ERROR, "could not record the heartbeat")
        }
        _ => self::error(StatusCode::UNAUTHORIZED, "unknown watch token"),
    }
}

async fn ws(
    State(st): State<AppState>,
    Extension(catch_up_gap): Extension<Duration>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    if st.daemon.auth_throttle.blocked() {
        return error(
            StatusCode::TOO_MANY_REQUESTS,
            "too many failed logins; try again in a minute",
        );
    }
    // Listen for revocations before checking the token: a revoke during the
    // handshake must still close the connection.
    let disconnect = st.daemon.phone_disconnect.subscribe();
    let token = bearer(&headers).unwrap_or_default().to_owned();
    // This uses a short WAL read with its own connection. Waiting for the
    // shared blocking pool here would delay even the HTTP upgrade.
    let device = match st.daemon.authenticate_websocket(&token) {
        Ok(Some(device)) => device,
        Ok(None) => {
            st.daemon.auth_throttle.failed();
            return error(StatusCode::UNAUTHORIZED, "missing or invalid device token");
        }
        Err(e) => {
            tracing::debug!("WebSocket authentication unavailable: {e:#}");
            return error(StatusCode::SERVICE_UNAVAILABLE, "try connecting again");
        }
    };
    let session_enrichment = headers
        .get(SESSION_ENRICHMENT_HEADER)
        .is_some_and(|value| value == "1");
    let daemon_health = headers
        .get(styr_core::phone::DAEMON_HEALTH_HEADER)
        .is_some_and(|value| value == "1");
    let mac_watch = headers
        .get(styr_core::phone::MAC_WATCH_HEADER)
        .is_some_and(|value| value == "1");
    let prompt_receipts = headers
        .get(PROMPT_RECEIPTS_HEADER)
        .is_some_and(|value| value == "1");
    let terminal_fallback_keys = headers
        .get(styr_core::phone::TERMINAL_FALLBACK_KEYS_HEADER)
        .is_some_and(|value| value == "1");
    let reports_shown = headers
        .get(styr_core::phone::REQUEST_SHOWN_HEADER)
        .is_some_and(|value| value == "1");
    let probe = headers.get(styr_core::phone::ROUTE_PROBE_HEADER);
    let handoff = probe.is_some_and(|value| value == "handoff");
    let probe = handoff || probe.is_some_and(|value| value == "1");
    let fast_hello = headers
        .get(styr_core::phone::FAST_HELLO_HEADER)
        .is_some_and(|value| value == "1");
    upgrade
        .max_message_size(1 << 20)
        .on_upgrade(move |socket| async move {
            let _socket = st.daemon.health.websockets.enter();
            let mut disconnect = disconnect;
            // Counted before a claimed route replaces the one before it (after
            // hello, or once the app confirms a handoff), so the replaced one's
            // end is not taken for a drop.
            let count = |st: &AppState| {
                st.daemon
                    .data_dir_path()
                    .map(|dir| crate::daemon::build_health::connected(&dir, &device, now_ms()))
            };
            let socket = if probe {
                let mut stop = st.stop.clone();
                match hold_route_probe(&st.daemon, &device, &token, socket, &mut disconnect, &mut stop)
                    .await
                {
                    Some(socket) => socket,
                    None => {
                        tracing::debug!(%device, "route probe closed unclaimed");
                        return;
                    }
                }
            } else {
                socket
            };
            let health = count(&st);
            // Opted-in plain sockets can be handed off too. Leave older apps'
            // plain connections, including the safe screen, independent.
            let route_id = (probe || fast_hello)
                .then(|| PHONE_ROUTE_IDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
            tracing::info!(%device, "phone connected");
            crate::daemon::crashes::note_connection(&device, "phone connected");
            let (daemon, stopping) = (st.daemon.clone(), st.stop.clone());
            let mut connection = Connection::new(
                st,
                device.clone(),
                session_enrichment,
                mac_watch,
                daemon_health,
                prompt_receipts,
                terminal_fallback_keys,
                reports_shown,
                catch_up_gap,
            );
            connection.health = health;
            let minutes = health.map(|conn| {
                let daemon = daemon.clone();
                tokio::spawn(async move {
                    let mut every = tokio::time::interval(crate::daemon::build_health::TICK);
                    every.tick().await;
                    loop {
                        every.tick().await;
                        daemon.build_health_tick(conn).await;
                    }
                })
            });
            if let Err(e) = connection
                .run(
                    socket,
                    disconnect,
                    route_id,
                    probe && !handoff,
                    handoff,
                    fast_hello,
                )
                .await
            {
                tracing::debug!(%device, "phone connection ended: {e:#}");
            }
            tracing::info!(%device, "phone disconnected");
            crate::daemon::crashes::note_connection(&device, "phone disconnected");
            if let Some(minutes) = minutes {
                minutes.abort();
            }
            if let Some(conn) = health {
                let stopping = *stopping.borrow();
                daemon.build_health_disconnected(conn, stopping).await;
            }
        })
}

/// How long a route probe may wait for the app to claim it.
const ROUTE_PROBE_CLAIM: Duration = Duration::from_secs(10);

/// Orders the routes that can be retired by `PhoneDisconnect::Replaced`.
static PHONE_ROUTE_IDS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A socket the app opened only to try a route (`ROUTE_PROBE_HEADER`): say the
/// token was accepted, then wait for the app to claim it. Until then it is not
/// the phone's connection: it isn't counted as present (so it can't hold back a
/// push), gets no hello and can't subscribe or send anything. `None`: closed,
/// timed out, revoked or the daemon is stopping; the socket is dropped. A device
/// revoked while its probe waited is told so (`RouteRefused`) before the close.
async fn hold_route_probe(
    daemon: &Daemon,
    device: &str,
    token: &str,
    mut socket: WebSocket,
    disconnect: &mut broadcast::Receiver<PhoneDisconnect>,
    stop: &mut watch::Receiver<bool>,
) -> Option<WebSocket> {
    use styr_core::phone::RouteProbeMsg;
    enum Outcome {
        Claimed,
        Invalidated,
        Gone,
    }
    let ready = serde_json::to_string(&RouteProbeMsg::RouteReady).ok()?;
    tokio::time::timeout(ROUTE_PROBE_CLAIM, socket.send(Message::Text(ready.into())))
        .await
        .ok()?
        .ok()?;
    let revoked = async {
        loop {
            match disconnect.recv().await {
                Ok(PhoneDisconnect::Device(id)) if id != device => {}
                // Another claimed route closes connections, not routes still being tried.
                Ok(PhoneDisconnect::Replaced { .. }) => {}
                _ => return,
            }
        }
    };
    let outcome = {
        let claim = async {
            loop {
                match socket.recv().await? {
                    Ok(Message::Text(text)) => {
                        return Some(matches!(
                            serde_json::from_str::<RouteProbeMsg>(text.as_str()),
                            Ok(RouteProbeMsg::ClaimRoute)
                        ));
                    }
                    Ok(Message::Close(_)) | Err(_) => return None,
                    Ok(_) => {} // Ping and pong frames.
                }
            }
        };
        tokio::select! {
            biased;
            _ = until_stopped(stop) => Outcome::Gone,
            _ = revoked => Outcome::Invalidated,
            claimed = tokio::time::timeout(ROUTE_PROBE_CLAIM, claim) => {
                if matches!(claimed, Ok(Some(true))) { Outcome::Claimed } else { Outcome::Gone }
            }
        }
    };
    let close = |mut socket: WebSocket, refused: bool| async move {
        if refused
            && let Ok(text) = serde_json::to_string(&RouteProbeMsg::RouteRefused)
        {
            let _ = tokio::time::timeout(Duration::from_secs(1), socket.send(Message::Text(text.into())))
                .await;
        }
        let _ = tokio::time::timeout(Duration::from_secs(1), socket.send(Message::Close(None))).await;
    };
    // Closed, timed out or stopping: nothing to look up (losing routes end here).
    if matches!(outcome, Outcome::Gone) {
        close(socket, false).await;
        return None;
    }
    // Revoked between the upgrade and the claim: never serve it.
    match daemon.authenticate_websocket(token) {
        Ok(Some(id)) if id == device => {}
        Ok(_) => {
            close(socket, true).await;
            return None;
        }
        Err(error) => {
            tracing::debug!("route probe authentication unavailable: {error:#}");
            close(socket, false).await;
            return None;
        }
    }
    if matches!(outcome, Outcome::Invalidated) {
        close(socket, false).await;
        return None;
    }
    Some(socket)
}

/// The phone's new-session worker, using the same routed/queued path as the CLI.
pub(crate) fn submit_phone_start(
    daemon: &Arc<Daemon>,
    msg: ClientMsg,
    device: &str,
    actor: Option<&Person>,
) -> ServerMsg {
    let result = (|| {
        let ClientMsg::StartSession {
            agent,
            cwd,
            prompt,
            compare,
            goal,
            worktree,
            size,
            model,
            effort,
            allow_api_billing,
        } = msg
        else {
            anyhow::bail!("expected start_session");
        };
        // In a team, only the owner may choose to pay per token.
        let allow_api_billing =
            allow_api_billing && actor.is_none_or(|p| p.role == crate::policy::Role::Owner);
        let cwd = if worktree {
            daemon
                .job_repo_for(actor, &cwd, false)?
                .to_string_lossy()
                .into_owned()
        } else {
            cwd
        };
        daemon.submit_usage_session(
            crate::daemon::usage_queue::SessionLaunch {
                agent,
                cwd,
                prompt,
                device: device.into(),
                owner: actor.map(|p| p.id.clone()),
                worktree,
                parent: None,
                workspace: None,
                base: None,
                ladder_minutes: None,
                ladder_commit: None,
                size: crate::daemon::sizes::SizeRequest {
                    size,
                    model,
                    effort,
                    pin_agent: true,
                    ..Default::default()
                },
                goal,
                compare,
                size_prompt: None,
                routed: None,
                area: None,
                include_handoffs: true,
                background: None,
                pack_notice: None,
                detached: false,
                read_only: false,
                role: None,
                lead_name: None,
                agent_origin: false,
                allow_api_billing,
            },
            false,
            false,
        )
    })();
    match result {
        Ok(Ok(session)) => ServerMsg::SessionStarting { session },
        Ok(Err(start)) => ServerMsg::StartQueued { start },
        Err(e) => ServerMsg::Error {
            message: format!("{e:#}"),
            id: None,
        },
    }
}

struct KnownSession {
    project: Option<String>,
    last_seq: u64,
    status: styr_core::SessionStatus,
    needs_metadata: bool,
}

impl From<&SessionSummary> for KnownSession {
    fn from(summary: &SessionSummary) -> Self {
        Self {
            project: summary.project.clone(),
            last_seq: summary.last_seq,
            status: summary.status,
            needs_metadata: false,
        }
    }
}

struct InitialCheckout {
    inputs: HashMap<SessionId, CheckoutInput>,
    activity: HashMap<SessionId, CheckoutActivity>,
}

// Both async reply mailboxes feed the same socket writer. Count batches
// through dequeue, including when a blocked connection is dropped unread.
type Reply<T> = (T, crate::daemon::health::Counted);
struct ReplySender<T> {
    tx: mpsc::UnboundedSender<Reply<T>>,
    depth: crate::daemon::health::Gauge,
}

impl<T> ReplySender<T> {
    fn channel(daemon: &Daemon) -> (Arc<Self>, mpsc::UnboundedReceiver<Reply<T>>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let depth = daemon.health.replies.clone();
        (Arc::new(Self { tx, depth }), rx)
    }

    fn send(&self, value: T) -> Result<(), mpsc::error::SendError<Reply<T>>> {
        self.tx.send((value, self.depth.enter()))
    }
}

struct Connection {
    daemon: Arc<Daemon>,
    stop: watch::Receiver<bool>,
    device: String,
    catch_up_gap: Duration,
    session_enrichment: bool,
    mac_watch: bool,
    daemon_health: bool,
    prompt_receipts: bool,
    terminal_fallback_keys: bool,
    reports_shown: bool,
    /// This connection in the builds' health counts (`build_health.rs`).
    health: Option<u64>,
    last_rules: Option<Vec<styr_core::phone::Rule>>,
    last_brief_save: Option<oneshot::Receiver<()>>,
    workload_subscribed: bool,
    last_workload: Option<Workload>,
    /// The machine level this phone was last told.
    machine_level: styr_core::machine::MachineLevel,
    /// The machine's health is to be read and sent (a phone that doesn't show the
    /// workload only hears of a new level).
    machine_due: bool,
    next_workload: tokio::time::Instant,
    /// Subscribed sessions → last seq delivered.
    subs: HashMap<SessionId, u64>,
    /// Keep these across Unsubscribe so a later subscription can clear stale rows.
    shown_prompt_reviews: HashSet<SessionId>,
    /// The Work strip last sent per subscribed session (none: nothing shown).
    shown_work: HashMap<SessionId, Strip>,
    /// Strips to recompute: gathered, then read off the loop in one go.
    work_dirty: HashSet<SessionId>,
    work_busy: bool,
    work_next: tokio::time::Instant,
    /// When every shown strip is read again (a share or workspace that changed).
    work_full_at: tokio::time::Instant,
    /// The Work list feed, while the phone wants it (`work_overview_subscribe`).
    work_feed: Option<WorkFeed>,
    /// The ship cards, while the phone shows them (`ship_subscribe`).
    ship_feed: Option<ShipFeed>,
    /// Strips and Work lists read off the loop come back here.
    work_tx: Arc<ReplySender<WorkDone>>,
    work_rx: Option<mpsc::UnboundedReceiver<Reply<WorkDone>>>,
    paged: HashMap<SessionId, PagedHistory>,
    /// Sessions the client has been told about (so removals are only sent for those).
    known: HashMap<SessionId, KnownSession>,
    checkout_inputs: HashMap<SessionId, CheckoutInput>,
    checkout_activity: HashMap<SessionId, CheckoutActivity>,
    /// Terminals of your own shown on this connection (their frames come here).
    shells: HashMap<String, String>,
    /// Slow jobs (git, usage, models) run off the loop and send their replies here,
    /// so events and heartbeats keep flowing meanwhile.
    jobs: Arc<ReplySender<Vec<ServerMsg>>>,
    done: Option<mpsc::UnboundedReceiver<Reply<Vec<ServerMsg>>>>,
}

enum InitialHistory {
    Window {
        from: u64,
        older_requests: std::collections::VecDeque<Event>,
    },
    Resume(Vec<styr_core::phone::PendingRequest>),
}

/// The Work list feed of one connection: the last list sent, the sessions whose
/// changes redraw it, and when it is read next.
struct WorkFeed {
    last: Option<styr_core::work::WorkOverview>,
    related: HashSet<SessionId>,
    dirty: bool,
    busy: bool,
    next: tokio::time::Instant,
    full_at: tokio::time::Instant,
}

impl WorkFeed {
    fn new() -> Self {
        let now = tokio::time::Instant::now();
        Self {
            last: None,
            related: HashSet::new(),
            dirty: true,
            busy: false,
            next: now,
            full_at: now,
        }
    }

    /// When to read it again: soon after a change (at most every 2 s), else every
    /// 30 s (rows ageing out, shares and workspaces); never while a read runs.
    fn due(&self) -> Option<tokio::time::Instant> {
        (!self.busy).then_some(if self.dirty { self.next } else { self.full_at })
    }
}

/// The ship cards of one connection, read when something changed (at most every
/// second) and every 10 s, for what styrd isn't told about (a recipe edited, a
/// branch moved).
struct ShipFeed {
    last: Option<Vec<styr_core::ship::ShipRepo>>,
    dirty: bool,
    busy: bool,
    read: Option<tokio::time::Instant>,
}

impl ShipFeed {
    fn due(&self) -> Option<tokio::time::Instant> {
        let wait = Duration::from_secs(if self.dirty { 1 } else { 10 });
        (!self.busy).then(|| match self.read {
            Some(at) => at + wait,
            None => tokio::time::Instant::now(),
        })
    }
}

/// What a Work read off the loop found: strips by session (empty: nothing to
/// show this phone), or the Work list.
enum WorkDone {
    Strips(Vec<(SessionId, Strip)>),
    Overview(Option<(styr_core::work::WorkOverview, HashSet<SessionId>)>),
    /// `None`: not an owner's phone (anymore).
    Ship(Option<Vec<styr_core::ship::ShipRepo>>),
}

/// A session's Work strip as one phone may see it: its items, and what a Lead
/// waits for.
#[derive(Default, PartialEq)]
struct Strip {
    items: Vec<styr_core::work::WorkItem>,
    wait: Option<styr_core::lead_wait::LeadWait>,
}

impl Strip {
    fn read(daemon: &Daemon, device: &str, session: &SessionId) -> Self {
        Self {
            items: daemon.phone_work_items(device, session).unwrap_or_default(),
            wait: daemon.phone_lead_wait(device, session),
        }
    }

    fn is_empty(&self) -> bool {
        self.items.is_empty() && self.wait.is_none()
    }
}

struct PagedHistory {
    initial: Option<(u64, InitialHistory)>,
    through: u64,
    older: Option<(u64, u32)>,
    background: bool,
    served: tokio::time::Instant,
}

impl PagedHistory {
    fn priority(&self, last: u64) -> Option<u8> {
        if self.initial.is_some() {
            Some(if self.background { 2 } else { 0 })
        } else if last < self.through {
            Some(0)
        } else {
            self.older.map(|_| 3)
        }
    }
}

type Outgoing = (Message, tokio::sync::oneshot::Sender<()>);
struct Tx {
    out: mpsc::Sender<Outgoing>,
    pending: crate::daemon::health::Gauge,
}

impl Tx {
    async fn write(&mut self, frame: Message) -> anyhow::Result<()> {
        // Counted until the writer task has put the frame on the socket.
        let _writing = self.pending.enter();
        let (sent, wait) = tokio::sync::oneshot::channel();
        self.out
            .send((frame, sent))
            .await
            .context("phone writer ended")?;
        wait.await.context("phone writer ended")?;
        Ok(())
    }
}

/// Keep server pings on the transport, independent of application work.
async fn write_phone(
    sink: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    mut frames: mpsc::Receiver<Outgoing>,
) -> anyhow::Result<()> {
    let mut next_ping = tokio::time::Instant::now() + HEARTBEAT;
    loop {
        let (frame, sent) = tokio::select! {
            biased;
            _ = tokio::time::sleep_until(next_ping) => (Message::Ping(Default::default()), None),
            outgoing = frames.recv() => match outgoing {
                Some((frame, sent)) => (frame, Some(sent)),
                None => return Ok(()),
            }
        };
        tokio::time::timeout(PHONE_WRITE_TIMEOUT, sink.send(frame))
            .await
            .context("phone stopped reading")??;
        if let Some(sent) = sent {
            let _ = sent.send(());
        } else {
            next_ping = tokio::time::Instant::now() + HEARTBEAT;
        }
    }
}

async fn action_reply(tx: &mut Tx, result: anyhow::Result<()>) -> anyhow::Result<()> {
    match result {
        Ok(()) => Ok(()),
        Err(e) => {
            send(
                tx,
                &ServerMsg::Error {
                    message: format!("{e:#}"),
                    id: None,
                },
            )
            .await
        }
    }
}

async fn send(tx: &mut Tx, msg: &ServerMsg) -> anyhow::Result<()> {
    tx.write(Message::Text(serde_json::to_string(msg)?.into()))
        .await
}

/// Read control frames separately from session work. A bounded command inbox
/// limits memory when the client outpaces the application.
async fn read_phone(
    mut rx: futures_util::stream::SplitStream<WebSocket>,
    commands: mpsc::Sender<axum::extract::ws::Utf8Bytes>,
    daemon: &Daemon,
    device: &str,
    mut handoff: Option<(u64, tokio::sync::oneshot::Receiver<()>)>,
) -> anyhow::Result<()> {
    let mut next_seen = tokio::time::Instant::now() + HEARTBEAT;
    loop {
        let frame = tokio::time::timeout(PHONE_IDLE, rx.next())
            .await
            .context("phone went idle")?;
        if matches!(&frame, Some(Ok(_))) && tokio::time::Instant::now() >= next_seen {
            daemon.phone_presence.seen(device);
            next_seen = tokio::time::Instant::now() + HEARTBEAT;
        }
        match frame {
            Some(Ok(Message::Text(text))) => {
                if handoff.is_some()
                    && text.as_str().len() < 128
                    && matches!(
                        serde_json::from_str(text.as_str()),
                        Ok(styr_core::phone::RouteProbeMsg::ConfirmRoute)
                    )
                    && let Some((keep, hello_written)) = handoff.take()
                {
                    if hello_written.await.is_ok() {
                        replace_phone_route(daemon, device, keep);
                    }
                    continue;
                }
                tokio::time::timeout(PHONE_WRITE_TIMEOUT, commands.send(text))
                    .await
                    .context("phone command inbox stayed full")?
                    .context("phone command inbox closed")?;
            }
            Some(Ok(Message::Close(_))) | None => return Ok(()),
            Some(Ok(_)) => {} // Ping, pong, and binary frames also show the peer is alive.
            Some(Err(e)) => return Err(e.into()),
        }
    }
}

fn replace_phone_route(daemon: &Daemon, device: &str, keep: u64) {
    let _ = daemon.phone_disconnect.send(PhoneDisconnect::Replaced {
        device: device.to_owned(),
        keep,
    });
}

impl Connection {
    /// Whose terminals this phone sees: its person's in team mode, else yours ("",
    /// the same on all your devices).
    fn shell_owner(actor: Option<&Person>, mode: crate::policy::Mode) -> String {
        if mode == crate::policy::Mode::Team {
            actor.map_or_else(String::new, |p| p.id.clone())
        } else {
            String::new()
        }
    }

    fn can_view_shell(&self, owner: &str) -> bool {
        self.daemon
            .check_phone_targets(&self.device, [(Need::Shell, None)], "")
            .is_ok_and(|(actor, mode)| Self::shell_owner(actor.as_ref(), mode) == owner)
    }

    fn shell_actor(&self, actor: Option<&Person>) -> crate::shells::ShellActor {
        crate::shells::ShellActor {
            device: self.device.clone(),
            person: actor.map(|person| person.id.clone()),
        }
    }

    fn new(
        st: AppState,
        device: String,
        session_enrichment: bool,
        mac_watch: bool,
        daemon_health: bool,
        prompt_receipts: bool,
        terminal_fallback_keys: bool,
        reports_shown: bool,
        catch_up_gap: Duration,
    ) -> Self {
        let (jobs, done) = ReplySender::channel(&st.daemon);
        let (work_tx, work_rx) = ReplySender::channel(&st.daemon);
        Self {
            daemon: st.daemon,
            stop: st.stop,
            device,
            catch_up_gap,
            session_enrichment,
            mac_watch,
            daemon_health,
            prompt_receipts,
            terminal_fallback_keys,
            reports_shown,
            health: None,
            last_rules: None,
            last_brief_save: None,
            workload_subscribed: false,
            last_workload: None,
            machine_level: Default::default(),
            machine_due: false,
            next_workload: tokio::time::Instant::now(),
            subs: HashMap::new(),
            shown_prompt_reviews: HashSet::new(),
            shown_work: HashMap::new(),
            work_dirty: HashSet::new(),
            work_busy: false,
            work_next: tokio::time::Instant::now(),
            work_full_at: tokio::time::Instant::now() + Duration::from_secs(30),
            work_feed: None,
            ship_feed: None,
            work_tx,
            work_rx: Some(work_rx),
            paged: HashMap::new(),
            known: HashMap::new(),
            checkout_inputs: HashMap::new(),
            checkout_activity: HashMap::new(),
            shells: HashMap::new(),
            jobs,
            done: Some(done),
        }
    }

    /// Approve or discard a recurring job's run (answered with `JobRunReviewed`).
    fn review_job_run(&self, run: String, approve: bool, actor: Option<&Person>) {
        let (d, p, device) = (
            self.daemon.clone(),
            actor.cloned(),
            self.device.as_str().to_owned(),
        );
        self.spawn_job(move || {
            vec![or_error((|| {
                d.may_act_on_jobs(p.as_ref(), &d.job_run_repo(&run)?)?;
                let (row, message) = if approve {
                    d.approve_job_run(&run)?
                } else {
                    d.discard_job_run(&run)?
                };
                let mut entry = AuditEntry::new(
                    if approve {
                        AuditKind::Approve
                    } else {
                        AuditKind::Deny
                    },
                    format!("job {} run {}: {message}", row.run.job, row.run.id),
                );
                if let Some(s) = &row.run.session {
                    entry = entry.session(s.to_string());
                }
                audit_as(&d, &device, p.as_ref(), entry);
                Ok(ServerMsg::JobRunReviewed {
                    run: Box::new(row.run),
                    message,
                })
            })())]
        });
    }

    /// The apps paired with this Mac, or why they couldn't be read.
    fn paired_apps(&self) -> ServerMsg {
        match self.daemon.app_devices() {
            Ok(apps) => ServerMsg::Apps {
                apps: apps
                    .into_iter()
                    .filter(|a| !a.revoked)
                    .map(|a| styr_core::phone::PairedApp {
                        id: a.id,
                        name: a.name,
                        created_ms: a.created_ms,
                        last_seen_ms: a.last_seen_ms,
                    })
                    .collect(),
            },
            Err(e) => ServerMsg::Error {
                message: format!("{e:#}"),
                id: Some(APPS_ERROR.into()),
            },
        }
    }

    /// Run `job` on a blocking thread; its messages go out when it's done.
    fn spawn_job(&self, job: impl FnOnce() -> Vec<ServerMsg> + Send + 'static) {
        let jobs = self.jobs.clone();
        tokio::spawn(async move {
            let msgs = tokio::task::spawn_blocking(job).await.unwrap_or_else(|e| {
                vec![ServerMsg::Error {
                    message: format!("internal error: {e}"),
                    id: None,
                }]
            });
            // The connection may be gone by now: fine.
            let _ = jobs.send(msgs);
        });
    }

    /// A legacy claim supersedes older routes after hello. A handoff waits
    /// until the app confirms that hello reached it.
    async fn run(
        self,
        socket: WebSocket,
        mut disconnect: broadcast::Receiver<PhoneDisconnect>,
        route_id: Option<u64>,
        legacy_claim: bool,
        handoff: bool,
        fast_hello: bool,
    ) -> anyhow::Result<()> {
        let (mut sink, rx) = socket.split();
        let pending = self.daemon.health.replies.clone();
        let mut stop = self.stop.clone();
        let device = self.device.clone();
        let daemon = self.daemon.clone();
        let invalidated = async {
            loop {
                match disconnect.recv().await {
                    Ok(PhoneDisconnect::Device(id)) if id != device => {}
                    Ok(PhoneDisconnect::Replaced { device: id, keep })
                        if id != device || route_id.is_none_or(|mine| mine >= keep) => {}
                    _ => return,
                }
            }
        };
        let (commands, inbox) = mpsc::channel(128);
        let (out, frames) = mpsc::channel(1);
        let (greeted, hello_written) = tokio::sync::oneshot::channel();
        let mut application = tokio::task::JoinSet::new();
        application.spawn(async move {
            self.serve(
                &mut Tx { out, pending },
                inbox,
                route_id.filter(|_| legacy_claim),
                fast_hello,
                handoff.then_some(greeted),
            )
            .await
        });
        // The transport and application run in separate tasks. Tungstenite
        // handles client pings as the reader polls.
        let result = tokio::select! {
            biased;
            _ = until_stopped(&mut stop) => Ok(()),
            _ = invalidated => Ok(()),
            result = read_phone(rx, commands, &daemon, &device,
                route_id.filter(|_| handoff).map(|keep| (keep, hello_written))) => result,
            result = application.join_next() => result.expect("one application task")
                .context("phone application task ended").and_then(|result| result),
            result = write_phone(&mut sink, frames) => result,
        };
        application.abort_all();
        let _ = tokio::time::timeout(Duration::from_secs(1), async {
            // Release presence before confirming close, even during a backfill.
            let _ = application.join_next().await;
        })
        .await;
        let _ = tokio::time::timeout(Duration::from_secs(1), sink.send(Message::Close(None))).await;
        result
    }

    async fn serve(
        mut self,
        tx: &mut Tx,
        mut inbox: mpsc::Receiver<axum::extract::ws::Utf8Bytes>,
        replaces_older_routes: Option<u64>,
        fast_hello: bool,
        greeted: Option<tokio::sync::oneshot::Sender<()>>,
    ) -> anyhow::Result<()> {
        // Subscribe before reading any state so nothing falls between snapshot and stream.
        let mut bus = self.daemon.subscribe();
        let mut done = self.done.take().expect("run once");
        let mut work_rx = self.work_rx.take().expect("run once");
        let (shell_supported, manage_supported) =
            match self.daemon.websocket_hello_permissions(&self.device) {
                Ok(permissions) => permissions,
                Err(denied) => {
                    let reply = denial_message(&denied);
                    let daemon = self.daemon.clone();
                    let device = self.device.clone();
                    self.spawn_job(move || {
                        audit_denial(&daemon, &device, Need::Read, None, &denied);
                        vec![]
                    });
                    return send(tx, &reply).await;
                }
            };
        let connected_at = now_ms();
        let mut pending =
            self.daemon
                .phone_presence
                .connected(&self.device, connected_at, self.catch_up_gap);
        struct Live(Arc<Daemon>, String, bool);
        impl Drop for Live {
            fn drop(&mut self) {
                if self.2 {
                    self.0.phone_presence.reports_shown(&self.1, false);
                }
                self.0.phone_presence.disconnected(&self.1);
            }
        }
        if self.reports_shown {
            self.daemon.phone_presence.reports_shown(&self.device, true);
        }
        let _live = Live(self.daemon.clone(), self.device.clone(), self.reports_shown);
        let (initial_gap, mut waiting_for_presence) = if fast_hello {
            match pending.try_recv() {
                Ok(gap) => (gap, false),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty) => (None, true),
                Err(tokio::sync::oneshot::error::TryRecvError::Closed) => (None, false),
            }
        } else {
            let gap = PhonePresence::gap_from(&mut pending).await;
            let waiting = gap.is_err();
            (gap.unwrap_or_default(), waiting)
        };
        let catch_up_since_ms = initial_gap.map(|gap| gap.since_ms());
        let (lan_urls, lan_cert) = self.daemon.lan();
        // Legacy clients get pending requests in hello, from the same snapshot
        // as their initial list. The current app gets them with subscriptions.
        let full = !self.session_enrichment;
        let (legacy_sessions, pending_requests) = if fast_hello {
            (None, vec![])
        } else {
            let (sessions, pending_requests) = self.daemon.phone_snapshot(full)?;
            (Some(sessions), pending_requests)
        };
        send(
            tx,
            &ServerMsg::Hello {
                protocol: PHONE_PROTOCOL,
                daemon_version: styr_core::VERSION.into(),
                device_id: self.device.clone(),
                host: Daemon::host_name(),
                // Agent versions not yet checked with Styrman are for the Mac
                // (`styr status`, `styr doctor`), where they can be acted on; on
                // the phone they only crowded the session list.
                warnings: vec![],
                // Usage comes from Karv, a Mac app (crate::usage): elsewhere there's
                // none, so say so and the app explains rather than showing nothing.
                usage_supported: cfg!(target_os = "macos"),
                lan_urls,
                lan_cert,
                tailscale_urls: tailscale_ip_urls(&self.daemon.api_urls()),
                resume_supported: true,
                shell_supported,
                projects_supported: true,
                checkout_peers_supported: true,
                notify_replies_supported: true,
                history_windows_supported: true,
                prompt_recall_supported: true,
                type_now_supported: manage_supported,
                workload_supported: manage_supported,
                work_overview_supported: true,
                request_shown_supported: true,
                saved_answers_supported: self.daemon.check(&self.device, Need::Manage, None).is_ok(),
                live_check_supported: true,
                push_levels_supported: true,
                ship_supported: manage_supported,
                route_probes_supported: true,
                route_handoff_supported: true,
                build_health_supported: true,
                catch_up_since_ms,
                pending_requests,
            },
        )
        .await?;
        if let Some(keep) = replaces_older_routes {
            replace_phone_route(&self.daemon, &self.device, keep);
        }
        if let Some(greeted) = greeted {
            let _ = greeted.send(());
        }
        let sessions = match legacy_sessions {
            Some(sessions) => sessions,
            None => self.daemon.initial_phone_sessions(full).await?,
        };
        let mut health = self.daemon.health.banner.subscribe();
        if self.daemon_health && self.daemon.check(&self.device, Need::Manage, None).is_ok() {
            let warnings = health.borrow_and_update().clone();
            if !warnings.is_empty() {
                send(tx, &ServerMsg::DaemonHealth { warnings }).await?;
            }
        }
        if self.mac_watch && self.daemon.sees_quiet_report(&self.device) {
            send(tx, &self.daemon.mac_watch_message()?).await?;
        }
        // Only when there is one: the app forgets the card at every hello.
        if self.daemon.sees_quiet_report(&self.device)
            && let Some(report) = self.daemon.quiet_report()
        {
            send(tx, &ServerMsg::QuietReport { report: Some(report) }).await?;
        }
        if self.daemon.sees_recovery(&self.device)
            && let Some(report) = self.daemon.recovery_card()
        {
            send(tx, &ServerMsg::Recovery { report: Some(report) }).await?;
        }
        let with_projects = self.daemon.has_projects();
        let (mut metadata, mut checkout) = if self.session_enrichment {
            self.checkout_inputs = self.daemon.checkout_inputs(&sessions).unwrap_or_default();
            self.send_snapshot(tx, with_projects, sessions, true)
                .await?;
            let daemon = self.daemon.clone();
            (
                Some(tokio::task::spawn_blocking(move || daemon.summaries(false))),
                Some(self.start_initial_checkout()),
            )
        } else {
            self.send_session_list(tx, with_projects, sessions).await?;
            (None, None)
        };
        let start_catch_up = |connection: &Self| {
            Box::pin(connection.daemon.clone().phone_catch_up(
                connection.device.clone(),
                connection.known.keys().cloned().collect(),
            ))
        };
        let mut catch_up = catch_up_since_ms.map(|_| start_catch_up(&self));
        let mut retry_catch_up = true;
        let mut machine = self.daemon.machine.subscribe();
        machine.mark_changed(); // how it is now, unless that is OK
        let mut machine_read = None;
        loop {
            // One at a time, so an older answer never follows a newer one.
            if self.machine_due && machine_read.is_none() {
                self.machine_due = false;
                machine_read = Some(self.read_machine());
            }
            let history = self
                .paged
                .iter()
                .filter_map(|(id, work)| {
                    Some((work.priority(*self.subs.get(id)?)?, work.served, id))
                })
                .min()
                .map(|(_, _, id)| id.clone());
            let feed_due = self.work_feed.as_ref().and_then(WorkFeed::due);
            let strips_due = self.strips_due();
            let ship_due = self.ship_feed.as_ref().and_then(ShipFeed::due);
            tokio::select! {
                _ = health.changed(), if self.daemon_health => {
                    if self.daemon.check(&self.device, Need::Manage, None).is_ok() {
                        let warnings = health.borrow_and_update().clone();
                        send(tx, &ServerMsg::DaemonHealth { warnings }).await?;
                    }
                }
                Some(text) = inbox.recv() => {
                    match serde_json::from_str::<ClientMsg>(text.as_str()) {
                        Ok(m) => self.on_client(tx, m).await?,
                        Err(e) => send(tx, &ServerMsg::Error { message: format!("bad message: {e}"), id: None }).await?,
                    }
                }
                b = bus.recv() => match b {
                    Ok(BusMsg::Event(mut ev)) => {
                        if let Some(&last) = self.subs.get(&ev.session)
                            && ev.seq > last
                        {
                            let queued = self.paged.get_mut(&ev.session).filter(|work|
                                work.initial.is_some() || work.through > last || ev.seq != last + 1
                            );
                            if let Some(work) = queued {
                                work.through = work.through.max(ev.seq);
                            } else if ev.seq == last + 1 {
                                let session = ev.session.clone();
                                let seq = ev.seq;
                                self.phone_menu_options(std::slice::from_mut(&mut ev));
                                self.daemon.redact_permission_explanations(&self.device, std::slice::from_mut(&mut ev));
                                send(tx, &ServerMsg::Event { event: ev }).await?;
                                self.subs.insert(session, seq);
                            } else {
                                // The store assigns and commits seqs before writers
                                // broadcast. A later write can reach the bus first.
                                self.backfill(tx, &ev.session, ev.seq).await?;
                            }
                        }
                    }
                    Ok(BusMsg::PromptReviewsChanged(session)) => {
                        if self.subs.contains_key(&session) {
                            self.send_prompt_reviews(tx, &session, true).await?;
                        }
                    }
                    Ok(BusMsg::ShipChanged) => {
                        if let Some(feed) = &mut self.ship_feed {
                            feed.dirty = true;
                        }
                    }
                    Ok(BusMsg::WorkItemsChanged(session)) => {
                        if let Some(feed) = &mut self.ship_feed {
                            feed.dirty = true;
                        }
                        if let Some(feed) = &mut self.work_feed {
                            feed.dirty = true;
                        }
                        if self.subs.contains_key(&session) {
                            self.work_dirty.insert(session);
                        }
                    }
                    Ok(BusMsg::PromptHandedOff(session, device, id)) => {
                        if self.prompt_receipts && device.as_str() == self.device.as_str()
                            && self.daemon.check(&self.device, Need::Read, Some(&session)).is_ok()
                        {
                            self.send_app_prompt_status(tx, &session, &id).await?;
                        }
                    }
                    Ok(BusMsg::SessionChanged(change)) => {
                        if let Some(feed) = &mut self.work_feed
                            && feed.related.contains(&change.id)
                        {
                            feed.dirty = true;
                        }
                        self.work_of_session_changed(&change.id);
                        self.on_session_changed(tx, &change, checkout.is_some()).await?
                    }
                    Ok(BusMsg::ProjectsChanged) => self.send_sessions(tx, true).await?,
                    Ok(BusMsg::QuietChanged) => {
                        if self.daemon.sees_quiet_report(&self.device) {
                            send(tx, &ServerMsg::QuietReport { report: self.daemon.quiet_report() }).await?;
                        }
                    }
                    Ok(BusMsg::RecoveryChanged) => {
                        if self.daemon.sees_recovery(&self.device) {
                            send(tx, &ServerMsg::Recovery { report: self.daemon.recovery_card() }).await?;
                        }
                    }
                    Ok(BusMsg::LiveTokens | BusMsg::PipelineWake) => {}
                    Ok(BusMsg::TasksChanged) => send(tx, &self.daemon.tasks_message()?).await?,
                    // No ids: a phone must not learn ids of tasks it may not see.
                    Ok(BusMsg::ClaimsChanged) => send(tx, &ServerMsg::ClaimsChanged).await?,
                    Ok(BusMsg::HumanTasksChanged) => send(tx, &ServerMsg::TasksChanged { ids: vec![] }).await?,
                    Ok(BusMsg::IdeasChanged) => send(tx, &self.daemon.ideas_message()?).await?,
                    Ok(BusMsg::NotesChanged) => self.send_notes_refresh(tx).await?,
                    Ok(BusMsg::DoneChanged) => send(tx, &self.daemon.done_message_for(&self.device)?).await?,
                    Ok(BusMsg::UsageQueueChanged) => {
                        if let Ok(starts) = self.daemon.starts_for(Some(self.device.as_str())) {
                            send(tx, &ServerMsg::UsageQueue { starts }).await?;
                        }
                    }
                    Ok(BusMsg::JobsChanged) => {
                        if let Some(feed) = &mut self.work_feed {
                            feed.dirty = true;
                        }
                        let (d, device) = (self.daemon.clone(), self.device.as_str().to_owned());
                        self.spawn_job(move || match d.check(&device, Need::Read, None) {
                            Ok(person) => d.jobs_message(None, person.as_ref()).into_iter().collect(),
                            Err(_) => vec![],
                        });
                    }
                    Ok(BusMsg::BriefsChanged) => send(tx, &self.daemon.briefs_message()?).await?,
                    Ok(BusMsg::Screen(session, text, cols)) => {
                        if self.subs.contains_key(&session) {
                            send(tx, &ServerMsg::Screen { session, text, cols }).await?;
                        }
                    }
                    Ok(BusMsg::TerminalFrame(session, data, full, cols, rows)) => {
                        if self.subs.contains_key(&session) {
                            send(tx, &ServerMsg::TerminalFrame { session, data, full, cols, rows }).await?;
                        }
                    }
                    Ok(BusMsg::ShellFrame(shell, data, full, cols, rows)) => {
                        if let Some(owner) = self.shells.get(&shell) {
                            if self.can_view_shell(owner) {
                                send(tx, &ServerMsg::ShellFrame { shell, data, full, cols, rows }).await?;
                            } else {
                                self.shells.remove(&shell);
                            }
                        }
                    }
                    Ok(BusMsg::ShellClosed(shell, code)) => {
                        if let Some(owner) = self.shells.remove(&shell)
                            && self.can_view_shell(&owner)
                        {
                            send(tx, &ServerMsg::ShellClosed { shell, code }).await?;
                        }
                    }
                    Ok(BusMsg::Preview(session, text, status)) => {
                        if self.subs.contains_key(&session) {
                            send(tx, &ServerMsg::Preview { session, text, status }).await?;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        tracing::warn!(device = %self.device, "phone lagged {n} messages; resyncing");
                        self.send_sessions(tx, true).await?;
                        send(tx, &self.daemon.tasks_message()?).await?;
                        send(tx, &ServerMsg::TasksChanged { ids: vec![] }).await?;
                        send(tx, &self.daemon.ideas_message()?).await?;
                        self.send_notes_refresh(tx).await?;
                        send(tx, &self.daemon.done_message_for(&self.device)?).await?;
                        if self.daemon.sees_recovery(&self.device) {
                            send(tx, &ServerMsg::Recovery { report: self.daemon.recovery_card() }).await?;
                        }
                        for (shell, owner) in std::mem::take(&mut self.shells) {
                            if self.can_view_shell(&owner) {
                                if self.daemon.shells.attach(&shell, &owner).is_ok() {
                                    self.shells.insert(shell, owner);
                                } else {
                                    send(tx, &ServerMsg::ShellClosed { shell, code: None }).await?;
                                }
                            }
                        }
                        let subs: Vec<_> = self.subs.keys().cloned().collect();
                        for s in subs {
                            if let Some(head) = self.daemon.phone_head(&s)? {
                                self.send_prompt_reviews(tx, &s, false).await?;
                                if let Some(work) = self.paged.get_mut(&s) {
                                    work.through = work.through.max(head);
                                } else {
                                    self.backfill(tx, &s, head).await?;
                                }
                            } else {
                                self.subs.remove(&s);
                                self.paged.remove(&s);
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => return Ok(()),
                },
                result = async { metadata.as_mut().expect("pending metadata").await }, if metadata.is_some() => {
                    metadata = None;
                    self.send_initial_metadata(tx, result??).await?;
                }
                result = async { checkout.as_mut().expect("pending checkout").await }, if checkout.is_some() => {
                    let result = result?;
                    if result.inputs == self.checkout_inputs {
                        checkout = None;
                        self.send_initial_checkout(tx, result.activity).await?;
                    } else {
                        // A session changed checkout while roots were being resolved.
                        checkout = Some(self.start_initial_checkout());
                    }
                }
                result = &mut pending, if waiting_for_presence => {
                    waiting_for_presence = false;
                    if result.ok().flatten().is_some() {
                        catch_up = Some(start_catch_up(&self));
                    }
                }
                result = async { catch_up.as_mut().expect("pending catch-up").await }, if catch_up.is_some() => {
                    catch_up = None;
                    match result {
                        Ok(Some(delivery)) if self.daemon.catch_up_is_current(
                            &self.device, &delivery, |id| self.known.contains_key(id),
                        ) => {
                            if let Some(message) = &delivery.message {
                                send(tx, message).await?;
                            } else if catch_up_since_ms.is_none() {
                                // Hello could not announce this gap. An empty frame
                                // clears the client's previous catch-up card.
                                send(tx, &delivery.empty_message()).await?;
                            }
                            delivery.finish(&self.daemon, &self.device);
                        }
                        Ok(Some(delivery)) if retry_catch_up => {
                            drop(delivery);
                            retry_catch_up = false;
                            catch_up = Some(start_catch_up(&self));
                        }
                        Ok(_) => {}
                        Err(error) => tracing::warn!(device = %self.device, %error, "could not build phone catch-up"),
                    }
                }
                Some((msgs, _)) = done.recv() => {
                    for m in msgs {
                        send(tx, &m).await?;
                    }
                }
                Some((found, _)) = work_rx.recv() => self.on_work_done(tx, found).await?,
                _ = tokio::time::sleep_until(feed_due.unwrap_or_else(tokio::time::Instant::now)),
                    if feed_due.is_some() => self.read_work_feed(),
                _ = tokio::time::sleep_until(strips_due.unwrap_or_else(tokio::time::Instant::now)),
                    if strips_due.is_some() => self.read_work_strips(),
                _ = tokio::time::sleep_until(ship_due.unwrap_or_else(tokio::time::Instant::now)),
                    if ship_due.is_some() => self.read_ship_feed(),
                Ok(()) = machine.changed() => {
                    let level = machine.borrow_and_update().level;
                    self.machine_due |= self.workload_subscribed || level != self.machine_level;
                }
                found = async { machine_read.as_mut().expect("reading").await }, if machine_read.is_some() => {
                    machine_read = None;
                    if let Ok(Some(health)) = found
                        && (self.workload_subscribed || health.level != self.machine_level)
                    {
                        self.machine_level = health.level;
                        send(tx, &ServerMsg::Machine { machine: Box::new((*health).clone()) }).await?;
                    }
                }
                _ = tokio::time::sleep_until(self.next_workload), if self.workload_subscribed => {
                    self.next_workload = tokio::time::Instant::now() + Duration::from_secs(1);
                    if self.daemon.check(&self.device, Need::Manage, None).is_err() {
                        self.workload_subscribed = false;
                        self.last_workload = None;
                        send(tx, &workload_error("Workload access ended.")).await?;
                    } else {
                        let workload = self.daemon.workload_snapshot();
                        if self.last_workload.as_ref() != Some(&workload) {
                            self.last_workload = Some(workload.clone());
                            send(tx, &ServerMsg::Workload { workload }).await?;
                        }
                    }
                }
                _ = std::future::ready(()), if history.is_some() => {
                    // When a command is already queued, give it the next turn.
                    if let Ok(text) = inbox.try_recv() {
                        match serde_json::from_str::<ClientMsg>(text.as_str()) {
                            Ok(m) => self.on_client(tx, m).await?,
                            Err(e) => send(tx, &ServerMsg::Error { message: format!("bad message: {e}"), id: None }).await?,
                        }
                    } else if let Some(session) = history {
                        self.send_history_frame(tx, &session).await?;
                    }
                }
            }
        }
    }

    /// The machine's health, as the watchdog left it, if this phone may see it. Asking
    /// that waits for the daemon's lock, so it happens apart from the connection,
    /// which must keep answering and sending pings.
    fn read_machine(&self) -> tokio::task::JoinHandle<Option<Arc<styr_core::machine::MachineHealth>>> {
        let (d, device) = (self.daemon.clone(), self.device.clone());
        tokio::task::spawn_blocking(move || {
            d.check(&device, Need::Manage, None).ok()?;
            d.machine.health()
        })
    }

    async fn send_sessions(&mut self, tx: &mut Tx, with_projects: bool) -> anyhow::Result<()> {
        self.send_session_list(tx, with_projects, self.daemon.summaries(false)?)
            .await
    }

    async fn send_session_list(
        &mut self,
        tx: &mut Tx,
        with_projects: bool,
        mut sessions: Vec<SessionSummary>,
    ) -> anyhow::Result<()> {
        self.checkout_inputs = self.daemon.checkout_inputs(&sessions).unwrap_or_default();
        self.refresh_checkout_activity().await;
        let scope = self
            .daemon
            .jobs_scope(self.daemon.person_for_device(self.device.as_str()).as_ref())?;
        for summary in &mut sessions {
            hide_out_of_scope_branch(summary, &scope);
            self.add_checkout_activity(summary);
        }
        self.send_snapshot(tx, with_projects, sessions, false).await
    }

    async fn send_snapshot(
        &mut self,
        tx: &mut Tx,
        with_projects: bool,
        mut sessions: Vec<SessionSummary>,
        core_only: bool,
    ) -> anyhow::Result<()> {
        self.daemon.scope_phone_edit_overlaps(&self.device, &mut sessions);
        for summary in &mut sessions {
            self.set_session_access(summary);
        }
        self.known = sessions
            .iter()
            .map(|s| {
                let mut known = KnownSession::from(s);
                known.needs_metadata = core_only;
                (s.id.clone(), known)
            })
            .collect();
        let projects = (with_projects && self.daemon.check(&self.device, Need::Read, None).is_ok())
            .then(|| self.daemon.projects_for_sessions(&sessions));
        let snapshot = if core_only {
            ServerMsg::SessionsCore { sessions }
        } else {
            ServerMsg::Sessions { sessions }
        };
        send(tx, &snapshot).await?;
        if let Some(projects) = projects {
            send(tx, &ServerMsg::Projects { projects }).await?;
        }
        Ok(())
    }

    async fn send_initial_metadata(
        &self,
        tx: &mut Tx,
        sessions: Vec<SessionSummary>,
    ) -> anyhow::Result<()> {
        let shared = self.daemon.shared_session_ids();
        let scope = self
            .daemon
            .jobs_scope(self.daemon.person_for_device(self.device.as_str()).as_ref())?;
        let sessions: Vec<_> = sessions
            .into_iter()
            .filter(|s| {
                // A live update or replacement snapshot already carried complete metadata.
                self.known
                    .get(&s.id)
                    .is_some_and(|known| known.needs_metadata)
                    && shared.contains(&s.id)
            })
            .map(|mut summary| {
                hide_out_of_scope_branch(&mut summary, &scope);
                SessionEnrichment::from(summary)
            })
            .collect();
        if !sessions.is_empty() {
            send(
                tx,
                &ServerMsg::SessionsEnriched {
                    sessions,
                    checkout: None,
                },
            )
            .await?;
        }
        Ok(())
    }

    fn start_initial_checkout(&self) -> tokio::task::JoinHandle<InitialCheckout> {
        let daemon = self.daemon.clone();
        let device = self.device.clone();
        let inputs = self.checkout_inputs.clone();
        tokio::task::spawn_blocking(move || {
            let activity = daemon
                .phone_checkout_activity(&device, &inputs)
                .unwrap_or_default();
            InitialCheckout { inputs, activity }
        })
    }

    async fn send_initial_checkout(
        &mut self,
        tx: &mut Tx,
        mut activity: HashMap<SessionId, CheckoutActivity>,
    ) -> anyhow::Result<()> {
        let shared = self.daemon.shared_session_ids();
        activity.retain(|id, activity| {
            activity.peers.retain(|peer| shared.contains(&peer.id));
            !activity.peers.is_empty() && shared.contains(id) && self.known.contains_key(id)
        });
        let checkout = activity
            .iter()
            .map(|(id, activity)| (id.clone(), activity.clone()))
            .collect();
        self.checkout_activity = activity;
        send(
            tx,
            &ServerMsg::SessionsEnriched {
                sessions: vec![],
                checkout: Some(checkout),
            },
        )
        .await
    }

    async fn refresh_checkout_activity(&mut self) -> Vec<SessionId> {
        let daemon = self.daemon.clone();
        let device = self.device.clone();
        let inputs = self.checkout_inputs.clone();
        let next =
            tokio::task::spawn_blocking(move || daemon.phone_checkout_activity(&device, &inputs))
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default();
        let changed = self
            .checkout_activity
            .keys()
            .chain(
                next.keys()
                    .filter(|id| !self.checkout_activity.contains_key(*id)),
            )
            .filter(|id| self.checkout_activity.get(*id) != next.get(*id))
            .cloned()
            .collect();
        self.checkout_activity = next;
        changed
    }

    fn add_checkout_activity(&self, summary: &mut SessionSummary) {
        if summary.status == styr_core::SessionStatus::Waiting {
            summary.checkout_activity = self.checkout_activity.get(&summary.id).cloned();
        }
    }

    async fn send_projects(&self, tx: &mut Tx) -> anyhow::Result<()> {
        self.orchestration_reply(
            tx,
            self.daemon
                .projects(false)
                .map(|projects| ServerMsg::Projects { projects }),
        )
        .await
    }

    // Successful mutations are sent to the requester and other phones by the bus.
    async fn project_update(&self, tx: &mut Tx, result: anyhow::Result<()>) -> anyhow::Result<()> {
        match result {
            Ok(()) => Ok(()),
            Err(error) => {
                send(
                    tx,
                    &ServerMsg::Error {
                        message: format!("{error:#}"),
                        id: Some("projects".into()),
                    },
                )
                .await
            }
        }
    }

    async fn on_session_changed(
        &mut self,
        tx: &mut Tx,
        change: &crate::daemon::session_updates::SessionChange,
        initial_checkout_pending: bool,
    ) -> anyhow::Result<()> {
        let id = &change.id;
        if !change.is_valid() {
            return Ok(());
        }
        let base = if change.is_removal() {
            None
        } else {
            let Some(base) = change.summary(&self.daemon)? else {
                return Ok(());
            };
            if !change.is_valid() || !base.is_visible() {
                return Ok(());
            }
            if self
                .known
                .get(id)
                .is_some_and(|known| known.last_seq > base.summary.last_seq)
            {
                // A full list may already reflect a later transition.
                return Ok(());
            }
            Some(base)
        };
        if let Some(base) = base
            && self
                .known
                .get(id)
                .is_some_and(|known| known.project != base.summary.project)
        {
            // A lead can move folders while running. Its helpers may now
            // have a different project even if they sent no update.
            return self.send_sessions(tx, true).await;
        }
        let input = base.and_then(|base| base.checkout.as_ref());
        let mut affected = Vec::new();
        if self.checkout_inputs.get(id) != input {
            if let Some(input) = input {
                self.checkout_inputs.insert(id.clone(), input.clone());
            } else {
                self.checkout_inputs.remove(id);
            }
            if !initial_checkout_pending {
                affected = self.refresh_checkout_activity().await;
            }
        }
        match base {
            Some(base) => {
                if self.send_session_update(tx, base, Some(change)).await? {
                    self.known
                        .insert(id.clone(), KnownSession::from(&base.summary));
                }
            }
            None => {
                self.subs.remove(id);
                self.paged.remove(id);
                if let Some(known) = self.known.remove(id) {
                    send(tx, &ServerMsg::SessionRemoved { id: id.clone() }).await?;
                    if known.project.is_some() && change.forgotten {
                        return self.send_sessions(tx, true).await;
                    }
                }
            }
        }
        for affected_id in affected {
            if affected_id != *id
                && let Some(known) = self.known.get(&affected_id)
                && known.status == styr_core::SessionStatus::Waiting
                && let Some(s) = change.waiting_summary(&self.daemon, &affected_id)?
                && s.summary.last_seq >= known.last_seq
            {
                if self.send_session_update(tx, &s, None).await?
                    && let Some(known) = self.known.get_mut(&affected_id)
                {
                    known.needs_metadata = false;
                }
            }
        }
        Ok(())
    }

    async fn send_session_update(
        &self,
        tx: &mut Tx,
        base: &crate::daemon::session_updates::PhoneSummary,
        change: Option<&crate::daemon::session_updates::SessionChange>,
    ) -> anyhow::Result<bool> {
        let mut summary = base.summary.clone();
        if summary.own_branch.is_some() {
            let scope = self
                .daemon
                .jobs_scope(self.daemon.person_for_device(self.device.as_str()).as_ref())?;
            hide_out_of_scope_branch(&mut summary, &scope);
        }
        self.add_checkout_activity(&mut summary);
        self.daemon
            .scope_phone_edit_overlaps(&self.device, std::slice::from_mut(&mut summary));
        if !base.is_visible() || change.is_some_and(|change| !change.is_valid()) {
            return Ok(false);
        }
        self.set_session_access(&mut summary);
        send(tx, &ServerMsg::SessionUpdated { session: summary }).await?;
        Ok(true)
    }

    fn phone_menu_options(&self, events: &mut [Event]) {
        for event in events {
            let EventKind::PermissionRequested { tool, options, .. } = &mut event.kind else {
                continue;
            };
            if tool.name != "terminal" {
                continue;
            }
            // Older versions may have persisted the presentation-only options.
            options.retain(|option| !crate::terminals::is_fallback_key(&option.id));
            if self.terminal_fallback_keys && options.is_empty() {
                options.extend(crate::terminals::FALLBACK_KEYS.iter().map(|(key, label)| {
                    styr_core::event::PermissionOption {
                        id: format!("key-{key}"),
                        label: (*label).into(),
                        kind: styr_core::event::OptionKind::Other,
                    }
                }));
            }
        }
    }

    fn set_session_access(&self, summary: &mut SessionSummary) {
        if summary
            .checks
            .as_ref()
            .and_then(|brief| brief.failure.as_ref())
            .is_some()
        {
            summary.viewer_owns_session = self.daemon.phone_owns_session(&self.device, &summary.id);
        }
        if summary.can_type_now {
            summary.can_type_now = self
                .daemon
                .check_phone_targets(
                    &self.device,
                    [
                        (Need::Manage, None),
                        (Need::ControlTerminal, Some(&summary.id)),
                    ],
                    "",
                )
                .is_ok();
        }
    }

    /// Catch up through a fixed head. Later broadcasts resume after that cursor
    /// even if they arrived while we were sending these pages.
    async fn backfill(
        &mut self,
        tx: &mut Tx,
        session: &SessionId,
        through: u64,
    ) -> anyhow::Result<()> {
        let mut last = self.subs[session];
        while last < through {
            let Some(mut events) = self
                .daemon
                .phone_events(Some(&self.device), session, last, PAGE)?
            else {
                self.subs.remove(session);
                return Ok(());
            };
            events.truncate(events.partition_point(|event| event.seq <= through));
            let complete = events.len() < PAGE as usize;
            if let Some(event) = events.last() {
                last = event.seq;
            }
            self.phone_menu_options(&mut events);
            for events in by_size(events, PAGE_BYTES) {
                send(
                    tx,
                    &ServerMsg::Events {
                        session: session.clone(),
                        events,
                    },
                )
                .await?;
            }
            if complete {
                break;
            }
        }
        // Some historical rows may have been pruned or may no longer decode.
        self.subs.insert(session.clone(), last.max(through));
        Ok(())
    }

    /// Where the asked-for subscriptions stand, after sending (at most one page
    /// of) what the store has that this connection hasn't: a phone that's still
    /// behind the answer's `last_seq` lost something on the way.
    async fn check_live(&mut self, tx: &mut Tx, sessions: Vec<SessionId>) -> anyhow::Result<()> {
        let mut heads = Vec::new();
        for session in sessions.into_iter().take(LIVE_CHECK_SESSIONS) {
            let Some(&sent) = self.subs.get(&session) else {
                continue;
            };
            if self
                .daemon
                .check(&self.device, Need::Read, Some(&session))
                .is_err()
                || self
                    .paged
                    .get(&session)
                    .is_some_and(|work| work.initial.is_some() || work.through > sent)
            {
                continue;
            }
            let Some((last_seq, pending)) = self.daemon.phone_subscription(&session)? else {
                continue;
            };
            // Bounded: the socket loop has other work. The next check goes on.
            let last_seq = last_seq.min(sent.saturating_add(u64::from(HISTORY_PAGE)));
            if sent < last_seq {
                self.backfill(tx, &session, last_seq).await?;
                if !self.subs.contains_key(&session) {
                    continue;
                }
            }
            heads.push(LiveHead {
                session,
                last_seq,
                open_requests: pending,
            });
        }
        send(tx, &ServerMsg::LiveHeads { heads }).await
    }

    /// One bounded read and at most one frame per turn of the socket loop.
    async fn send_history_frame(&mut self, tx: &mut Tx, session: &SessionId) -> anyhow::Result<()> {
        let mut work = self.paged.remove(session).expect("scheduled history");
        let last = self.subs[session];
        if self
            .daemon
            .check(&self.device, Need::Read, Some(session))
            .is_err()
            || self.daemon.phone_head(session)?.is_none()
        {
            self.subs.remove(session);
            return Ok(());
        }
        work.served = tokio::time::Instant::now();
        let frontier = work
            .initial
            .as_ref()
            .map_or(work.through, |(head, _)| *head);
        let window = match work.initial.as_mut() {
            Some((
                _,
                InitialHistory::Window {
                    from,
                    older_requests,
                },
            )) => Some((*from, older_requests)),
            _ => None,
        };
        if last < frontier || window.is_some() {
            let through = frontier.min(last + u64::from(HISTORY_PAGE));
            let Some(events) = self
                .daemon
                .phone_events_between(&self.device, session, last + 1, through)?
            else {
                self.subs.remove(session);
                return Ok(());
            };
            let (mut events, next, window) = if let Some((from, requests)) = window {
                let sparse = requests.len().min(HISTORY_PAGE as usize);
                // Sparse requests were read at subscription time. Recheck
                // membership before sending a page buffered across ticks.
                self.daemon.redact_permission_explanations(
                    &self.device,
                    &mut requests.make_contiguous()[..sparse],
                );
                let len = history_frame_len(requests.iter().take(sparse).chain(events.iter()));
                let kept_sparse = len.min(sparse);
                let kept_tail = len - kept_sparse;
                let next = if kept_sparse < requests.len() {
                    last
                } else if kept_tail == events.len() {
                    through
                } else if kept_tail == 0 {
                    last
                } else {
                    events[kept_tail - 1].seq
                };
                let mut frame: Vec<Event> = requests.drain(..kept_sparse).collect();
                if requests.is_empty() {
                    frame.extend(events.into_iter().take(kept_tail));
                }
                (
                    frame,
                    next,
                    Some((from, next == frontier && requests.is_empty())),
                )
            } else {
                let mut events = events;
                let len = history_frame_len(events.iter());
                let next = if len == events.len() {
                    through
                } else {
                    events[len - 1].seq
                };
                events.truncate(len);
                (events, next, None)
            };
            self.phone_menu_options(&mut events);
            self.subs.insert(session.clone(), next);
            if let Some((window_from_seq, complete)) = window {
                send(
                    tx,
                    &ServerMsg::HistoryWindow {
                        session: session.clone(),
                        window_from_seq,
                        last_seq: frontier,
                        events,
                        complete,
                    },
                )
                .await?;
                if complete {
                    work.initial = None;
                }
            } else if !events.is_empty() {
                send(
                    tx,
                    &ServerMsg::Events {
                        session: session.clone(),
                        events,
                    },
                )
                .await?;
            }
        } else if let Some((last_seq, InitialHistory::Resume(pending_requests))) =
            work.initial.take()
        {
            send(
                tx,
                &ServerMsg::Subscribed {
                    session: session.clone(),
                    last_seq,
                    pending_requests,
                },
            )
            .await?;
        } else if let Some((before_seq, limit)) = work.older.take() {
            let from = before_seq.saturating_sub(u64::from(limit)).max(1);
            let Some(mut events) =
                self.daemon
                    .phone_events_between(&self.device, session, from, before_seq - 1)?
            else {
                self.subs.remove(session);
                return Ok(());
            };
            let len = history_frame_len(events.iter().rev());
            let next_before_seq = if len == events.len() {
                from
            } else {
                events[events.len() - len].seq
            };
            events.drain(..events.len() - len);
            self.phone_menu_options(&mut events);
            send(
                tx,
                &ServerMsg::HistoryPage {
                    session: session.clone(),
                    before_seq,
                    next_before_seq,
                    events,
                },
            )
            .await?;
        }
        self.paged.insert(session.clone(), work);
        Ok(())
    }

    /// When the dirty strips are read: soon after a change (gathered for half a
    /// second), and every shown one every 30 s; never while a read runs.
    fn strips_due(&self) -> Option<tokio::time::Instant> {
        if self.work_busy {
            None
        } else if !self.work_dirty.is_empty() {
            Some(self.work_next)
        } else if !self.shown_work.is_empty() {
            Some(self.work_full_at)
        } else {
            None
        }
    }

    /// A session changed: the strips it owns or helps on may show it differently
    /// (a helper finished or asks, or it is no longer shared).
    fn work_of_session_changed(&mut self, id: &SessionId) {
        for (owner, strip) in &self.shown_work {
            if owner == id || strip.items.iter().any(|i| i.helpers.contains(id)) {
                self.work_dirty.insert(owner.clone());
            }
        }
    }

    /// Read the dirty strips off the loop, all in one job.
    fn read_work_strips(&mut self) {
        let now = tokio::time::Instant::now();
        if now >= self.work_full_at {
            self.work_full_at = now + Duration::from_secs(30);
            self.work_dirty.extend(self.shown_work.keys().cloned());
        }
        let sessions: Vec<SessionId> = self
            .work_dirty
            .drain()
            .filter(|s| self.subs.contains_key(s))
            .collect();
        if sessions.is_empty() {
            return;
        }
        self.work_busy = true;
        self.work_next = now + Duration::from_millis(500);
        let (d, device, out) = (
            self.daemon.clone(),
            self.device.as_str().to_owned(),
            self.work_tx.clone(),
        );
        tokio::task::spawn_blocking(move || {
            let strips = sessions
                .into_iter()
                .map(|s| {
                    let strip = Strip::read(&d, &device, &s);
                    (s, strip)
                })
                .collect();
            let _ = out.send(WorkDone::Strips(strips));
        });
    }

    /// Read the Work list off the loop.
    fn read_work_feed(&mut self) {
        let Some(feed) = self.work_feed.as_mut() else {
            return;
        };
        let now = tokio::time::Instant::now();
        feed.busy = true;
        feed.dirty = false;
        feed.next = now + Duration::from_secs(2);
        feed.full_at = now + Duration::from_secs(30);
        let (d, device, out) = (
            self.daemon.clone(),
            self.device.as_str().to_owned(),
            self.work_tx.clone(),
        );
        tokio::task::spawn_blocking(move || {
            let _ = out.send(WorkDone::Overview(d.work_overview(&device)));
        });
    }

    /// Read the ship cards off the loop (git calls).
    fn read_ship_feed(&mut self) {
        let Some(feed) = self.ship_feed.as_mut() else {
            return;
        };
        feed.busy = true;
        feed.dirty = false;
        feed.read = Some(tokio::time::Instant::now());
        let (d, device, out) = (
            self.daemon.clone(),
            self.device.clone(),
            self.work_tx.clone(),
        );
        tokio::task::spawn_blocking(move || {
            let _ = out.send(WorkDone::Ship(d.ship_cards(&device)));
        });
    }

    async fn on_work_done(&mut self, tx: &mut Tx, found: WorkDone) -> anyhow::Result<()> {
        match found {
            WorkDone::Ship(found) => {
                let Some(feed) = self.ship_feed.as_mut() else {
                    return Ok(());
                };
                feed.busy = false;
                let ended = found.is_none();
                let repos = found.unwrap_or_default();
                if feed.last.as_ref() != Some(&repos) {
                    feed.last = Some(repos.clone());
                    send(tx, &ServerMsg::Ship { repos }).await?;
                }
                if ended {
                    self.ship_feed = None;
                }
            }
            WorkDone::Strips(strips) => {
                self.work_busy = false;
                for (session, strip) in strips {
                    // Unsubscribed meanwhile: its next subscription sends it afresh.
                    if self.subs.contains_key(&session) {
                        self.show_work_items(tx, &session, strip).await?;
                    }
                }
            }
            WorkDone::Overview(found) => {
                let Some(feed) = self.work_feed.as_mut() else {
                    return Ok(());
                };
                feed.busy = false;
                // May no longer read: an empty list replaces what it showed.
                let (overview, related) = found.unwrap_or_default();
                feed.related = related;
                if feed.last.as_ref() != Some(&overview) {
                    feed.last = Some(overview.clone());
                    send(tx, &ServerMsg::WorkOverview { overview }).await?;
                }
            }
        }
        Ok(())
    }

    /// A subscribed session's Work strip, if it differs from what the phone shows:
    /// sent when it shows something, or did before (an empty one clears it).
    async fn show_work_items(
        &mut self,
        tx: &mut Tx,
        session: &SessionId,
        strip: Strip,
    ) -> anyhow::Result<()> {
        let shown = self.shown_work.get(session);
        if shown.map_or(strip.is_empty(), |shown| *shown == strip) {
            return Ok(());
        }
        send(
            tx,
            &ServerMsg::WorkItems {
                session: session.clone(),
                items: strip.items.clone(),
                wait: strip.wait.clone(),
            },
        )
        .await?;
        if strip.is_empty() {
            self.shown_work.remove(session);
        } else {
            self.shown_work.insert(session.clone(), strip);
        }
        Ok(())
    }

    async fn send_prompt_reviews(
        &mut self,
        tx: &mut Tx,
        session: &SessionId,
        include_empty: bool,
    ) -> anyhow::Result<()> {
        let reviews = self.daemon.prompt_reviews(session)?;
        let has_reviews = !reviews.is_empty();
        if include_empty || has_reviews || self.shown_prompt_reviews.contains(session) {
            send(
                tx,
                &ServerMsg::PromptReviews {
                    session: session.clone(),
                    reviews,
                },
            )
            .await?;
            if has_reviews {
                self.shown_prompt_reviews.insert(session.clone());
            } else {
                self.shown_prompt_reviews.remove(session);
            }
        }
        Ok(())
    }

    async fn note_reply(
        &self,
        tx: &mut Tx,
        result: anyhow::Result<()>,
        revision: Option<i64>,
    ) -> anyhow::Result<()> {
        if result.is_err() && revision.is_some() {
            // Versioned editors can restore the server's note after a conflict.
            send(tx, &self.daemon.notes_message()?).await?;
        }
        action_reply(tx, result).await
    }

    async fn send_notes_refresh(&mut self, tx: &mut Tx) -> anyhow::Result<()> {
        send(tx, &self.daemon.notes_message()?).await?;
        if let Some(last) = &mut self.last_rules {
            let rules = self.daemon.rules_snapshot()?;
            if *last != rules {
                *last = rules.clone();
                send(tx, &ServerMsg::Rules { rules }).await?;
            }
        }
        Ok(())
    }

    async fn orchestration_reply(
        &self,
        tx: &mut Tx,
        result: anyhow::Result<ServerMsg>,
    ) -> anyhow::Result<()> {
        let reply = result.unwrap_or_else(|e| ServerMsg::Error {
            message: e.to_string(),
            id: None,
        });
        send(tx, &reply).await
    }

    fn lead_answers_msg(&self) -> ServerMsg {
        ServerMsg::LeadAnswers {
            enabled: self.daemon.lead_answers_enabled(),
            can_edit: self.daemon.check(&self.device, Need::Manage, None).is_ok(),
        }
    }

    fn auto_fresh_default_msg(&self) -> ServerMsg {
        ServerMsg::AutoFreshDefault {
            enabled: self.daemon.auto_fresh_default(),
            context_percent: self.daemon.long_context_percent(),
            can_edit: self.daemon.check(&self.device, Need::Manage, None).is_ok(),
        }
    }

    fn routing_msg(&self) -> ServerMsg {
        ServerMsg::Routing {
            routing: self.daemon.routing_table().view(&self.daemon.size_table()),
        }
    }

    async fn task_reply(&self, tx: &mut Tx, result: anyhow::Result<()>) -> anyhow::Result<()> {
        self.orchestration_reply(tx, result.and_then(|_| self.daemon.tasks_message()))
            .await
    }

    /// Every phone message passes here: in team mode it is checked against the
    /// device's person and role (refused, and logged, when not allowed), and what
    /// steers an agent is written to the audit log before it is carried out.
    async fn on_client(&mut self, tx: &mut Tx, msg: ClientMsg) -> anyhow::Result<()> {
        let device = self.device.as_str().to_owned();
        // A replay can retrieve its own completed recall after the session is
        // unshared or forgotten. This path can never change a queue.
        if let ClientMsg::RecallPrompt { session, id } = &msg {
            let result = self.daemon.recall_already_succeeded(session, id, &device);
            if !matches!(result, Ok(false)) {
                let retryable = result.is_err();
                return send(
                    tx,
                    &ServerMsg::PromptRecalled {
                        session: session.clone(),
                        id: id.clone(),
                        recalled: !retryable,
                        reason: retryable
                            .then(|| "Couldn't check the recall. Trying again.".into()),
                        retryable,
                    },
                )
                .await;
            }
        }
        if matches!(
            msg,
            ClientMsg::SetBrief { .. } | ClientMsg::ResendBrief { .. }
        ) {
            self.change_brief(msg, device);
            return Ok(());
        }
        let (need, session, cwd) = need(&msg);
        let checks = [(need, session)]
            .into_iter()
            .chain(
                // Keeping an answer for the repo is the owner's, on top of answering.
                matches!(
                    msg,
                    ClientMsg::TypePromptNow { .. } | ClientMsg::AnswerAlways { .. }
                )
                .then_some((Need::Manage, None)),
            );
        let (person, mode) = match self.daemon.check_phone_targets(&device, checks, cwd) {
            Ok(identity) => identity,
            Err((need, session, denied)) => {
                audit_denial(&self.daemon, &device, need, session, &denied);
                if let ClientMsg::RecallPrompt { session, id } = msg {
                    return send(
                        tx,
                        &ServerMsg::PromptRecalled {
                            session,
                            id,
                            recalled: false,
                            reason: Some(format!("Not allowed: {denied}.")),
                            retryable: false,
                        },
                    )
                    .await;
                }
                if matches!(
                    msg,
                    ClientMsg::WorkloadSubscribe
                        | ClientMsg::MachineEndIdleHelpers { .. }
                        | ClientMsg::MachineShutdownSimulators { .. }
                ) || workload_action(&msg).is_some()
                {
                    return send(tx, &workload_error(format!("Not allowed: {denied}."))).await;
                }
                if is_ship(&msg) {
                    return send(tx, &ship_error(format!("Not allowed: {denied}."))).await;
                }
                if let ClientMsg::RequestScreenGlance { request_id } = msg {
                    let refused = screen_glance_reply(request_id, Err(format!("Not allowed: {denied}.")));
                    return send(tx, &refused).await;
                }
                let mut reply = denial_message(&denied);
                if matches!(msg, ClientMsg::StartLead { .. })
                    && let ServerMsg::Error { id, .. } = &mut reply
                {
                    *id = Some(START_LEAD_ERROR.into());
                }
                if let ClientMsg::Command {
                    command: styr_core::Command::SendPrompt { id: prompt_id, .. },
                    ..
                } = &msg
                    && let ServerMsg::Error { id, .. } = &mut reply
                {
                    id.clone_from(prompt_id);
                }
                // A refused answer reaches the question/approval card's failure callback.
                if let ClientMsg::Command {
                    command: styr_core::Command::ResolvePermission { request, .. },
                    ..
                } = &msg
                    && let ServerMsg::Error { id, .. } = &mut reply
                {
                    *id = Some(format!("permission-{request}"));
                }
                if let ClientMsg::AnswerAlways { request, .. } = &msg
                    && let ServerMsg::Error { id, .. } = &mut reply
                {
                    *id = Some(format!("permission-{request}"));
                }
                if let ClientMsg::ReviewSessionBranch { session, .. } = &msg
                    && let ServerMsg::Error { id, .. } = &mut reply
                {
                    *id = Some(format!("branch-{session}"));
                }
                if matches!(
                    msg,
                    ClientMsg::ApproveAppPairing { .. } | ClientMsg::DenyAppPairing { .. }
                ) && let ServerMsg::Error { id, .. } = &mut reply
                {
                    *id = Some(APP_PAIRING_ERROR.into());
                }
                if matches!(msg, ClientMsg::ListApps | ClientMsg::RevokeApp { .. })
                    && let ServerMsg::Error { id, .. } = &mut reply
                {
                    *id = Some(APPS_ERROR.into());
                }
                if let ClientMsg::Forms { id: request, .. } = &msg
                    && let ServerMsg::Error { id, .. } = &mut reply
                {
                    *id = Some(request.clone());
                }
                if matches!(
                    msg,
                    ClientMsg::AddProject { .. }
                        | ClientMsg::RenameProject { .. }
                        | ClientMsg::RemoveProject { .. }
                        | ClientMsg::MoveProject { .. }
                ) && let ServerMsg::Error { id, .. } = &mut reply
                {
                    *id = Some("projects".into());
                }
                return send(tx, &reply).await;
            }
        };
        if let Some(entry) = audit_entry(&msg) {
            audit_as(&self.daemon, &device, person.as_ref(), entry);
        }
        self.handle_client(tx, msg, person.as_ref(), mode).await
    }

    /// Accept or start a ship off the loop (git calls). The cards say what came of
    /// it; only a refusal gets an answer.
    fn ship(&self, act: impl FnOnce(&Arc<Daemon>, &str) -> anyhow::Result<()> + Send + 'static) {
        let (d, device, jobs) = (self.daemon.clone(), self.device.clone(), self.jobs.clone());
        tokio::task::spawn_blocking(move || {
            if let Err(error) = act(&d, &device) {
                let _ = jobs.send(vec![ship_error(format!("{error:#}"))]);
                // Whatever it refused over, the phone's card is out of date.
                d.ship_changed();
            }
        });
    }

    fn machine_action(
        &self,
        act: impl FnOnce(&Arc<Daemon>, &dyn Fn() -> anyhow::Result<()>) -> anyhow::Result<String>
        + Send
        + 'static,
    ) {
        let (d, device) = (self.daemon.clone(), self.device.clone());
        self.spawn_job(move || {
            // Asked again before each target: it can wait behind another action, and
            // the phone may be revoked meanwhile.
            let allowed = || {
                d.check(&device, Need::Manage, None)
                    .map(drop)
                    .map_err(|denied| anyhow::anyhow!("not allowed: {denied}"))
            };
            let (ok, message) = match act(&d, &allowed) {
                Ok(message) => (true, message),
                Err(error) => (false, format!("{error:#}")),
            };
            vec![ServerMsg::MachineDone { ok, message }]
        });
    }

    fn change_brief(&mut self, msg: ClientMsg, device: String) {
        let daemon = self.daemon.clone();
        let jobs = self.jobs.clone();
        let previous = self.last_brief_save.take();
        let (done, next) = oneshot::channel();
        self.last_brief_save = Some(next);
        tokio::spawn(async move {
            if let Some(previous) = previous {
                let _ = previous.await;
            }
            let reply = tokio::task::spawn_blocking(move || {
                let (need, Some(session), _) = need(&msg) else {
                    unreachable!("goal changes have a lead session");
                };
                let authorize = |targets: &[SessionId]| {
                    let checks = std::iter::once((need, Some(session)))
                        .chain(targets.iter().map(|member| (Need::Prompt, Some(member))));
                    let (person, _) = daemon.check_phone_targets(&device, checks, "")
                        .map_err(|(need, target, denied)| {
                            audit_denial(&daemon, &device, need, target, &denied);
                            anyhow::anyhow!("Not allowed: {denied}.")
                        })?;
                    if let Some(entry) = audit_entry(&msg) {
                        audit_as(&daemon, &device, person.as_ref(), entry);
                    }
                    Ok(())
                };
                let result = match &msg {
                    ClientMsg::SetBrief { text, send_to, revision, .. } => authorize(send_to)
                        .and_then(|()| daemon.set_brief(session, text, send_to, device.as_str().into(), *revision))
                        .and_then(|failed| match failed.first() {
                            None => Ok(()),
                            Some((member, error)) => Err(anyhow::anyhow!(
                                "The goal is saved, but it couldn't be sent to {} of the agents ({member}: {error})",
                                failed.len()
                            )),
                        }).map(|()| Vec::new()),
                    ClientMsg::ResendBrief { .. } => authorize(&[]).and_then(|()| {
                        daemon.resend_brief(session, device.as_str().into(), |member| {
                            daemon.check_phone_targets(&device, [(Need::Prompt, Some(member))], "")
                                .map(|_| ())
                                .map_err(|(need, target, denied)| {
                                    audit_denial(&daemon, &device, need, target, &denied);
                                    anyhow::anyhow!("Not allowed: {denied}.")
                                })
                        }).map(|result| vec![ServerMsg::BriefResent { session: session.clone(), result }])
                    }),
                    _ => unreachable!("only goal changes use this worker"),
                };
                match result {
                    Ok(messages) => messages,
                    Err(error) => vec![or_error(Err(error))],
                }
            }).await.unwrap_or_else(|error| vec![or_error(Err(error.into()))]);
            let _ = jobs.send(reply);
            let _ = done.send(());
        });
    }

    fn review_device(
        &self,
        actor: Option<&Person>,
        mode: crate::policy::Mode,
        requested: bool,
    ) -> Option<String> {
        (requested
            && (mode == crate::policy::Mode::Personal
                || actor.is_some_and(|p| p.role == crate::policy::Role::Owner)))
        .then(|| self.device.clone())
    }

    async fn handle_client(
        &mut self,
        tx: &mut Tx,
        msg: ClientMsg,
        actor: Option<&Person>,
        mode: crate::policy::Mode,
    ) -> anyhow::Result<()> {
        let person = actor.map(|p| p.id.as_str());
        if let Some(action) = workload_action(&msg) {
            return match self.daemon.workload.apply(action) {
                Ok(()) => Ok(()),
                Err(error) => send(tx, &workload_error(error.to_string())).await,
            };
        }
        match msg {
            ClientMsg::RequestShown { session, id } => {
                self.daemon.request_shown(&self.device, &session, &id);
                Ok(())
            }
            ClientMsg::AppHealth {
                build,
                foreground,
                launch,
                reconnect_ms,
                heartbeat_misses,
                launch_failures,
            } => {
                if let Some(conn) = self.health {
                    let said = crate::daemon::build_health::Report {
                        build,
                        foreground,
                        launch,
                        reconnect_ms,
                        heartbeat_misses,
                        launch_failures,
                    };
                    self.daemon.app_health(conn, said).await;
                }
                Ok(())
            }
            ClientMsg::WorkOverviewSubscribe => {
                // Sent at once, empty too: it replaces what an earlier connection showed.
                self.work_feed = Some(WorkFeed::new());
                Ok(())
            }
            ClientMsg::WorkConfirm {
                session,
                item,
                condition,
                undo,
                commit,
            } => {
                action_reply(
                    tx,
                    self.daemon.phone_work_confirm(
                        self.device.as_str(),
                        &session,
                        &item,
                        condition,
                        undo,
                        commit,
                    ),
                )
                .await
            }
            ClientMsg::WorkOverviewUnsubscribe => {
                self.work_feed = None;
                Ok(())
            }
            ClientMsg::ShipSubscribe => {
                self.ship_feed = Some(ShipFeed {
                    last: None,
                    dirty: true,
                    busy: false,
                    read: None,
                });
                Ok(())
            }
            ClientMsg::ShipUnsubscribe => {
                self.ship_feed = None;
                Ok(())
            }
            ClientMsg::AcceptShip { repo, sha256 } => {
                self.ship(move |d, device| d.accept_ship(device, &repo, &sha256));
                Ok(())
            }
            ClientMsg::ClearShip { repo, run } => {
                self.ship(move |d, device| d.clear_ship(device, &repo, &run));
                Ok(())
            }
            ClientMsg::StartShip {
                repo,
                sha256,
                base_commit,
                items,
            } => {
                self.ship(move |d, device| {
                    d.start_ship(device, &repo, &sha256, &base_commit, &items)
                        .map(|_| ())
                });
                Ok(())
            }
            ClientMsg::WorkloadSubscribe => {
                self.workload_subscribed = true;
                self.last_workload = None;
                self.machine_due = true;
                Ok(())
            }
            ClientMsg::WorkloadUnsubscribe => {
                self.workload_subscribed = false;
                self.last_workload = None;
                Ok(())
            }
            ClientMsg::WorkloadMoveFirst { .. }
            | ClientMsg::WorkloadCancel { .. }
            | ClientMsg::WorkloadRunNow { .. }
            | ClientMsg::WorkloadPause { .. }
            | ClientMsg::WorkloadStop { .. }
            | ClientMsg::WorkloadKeepWaiting { .. } => unreachable!("handled as a workload action"),
            // Both take a while (git, simctl): apart from this connection.
            ClientMsg::MachineEndIdleHelpers { sessions } => {
                self.machine_action(move |d, allowed| {
                    d.end_idle_helpers(&sessions, now_ms(), allowed)
                });
                Ok(())
            }
            ClientMsg::MachineShutdownSimulators { simulators } => {
                self.machine_action(move |d, allowed| {
                    d.shut_down_simulators(&simulators, now_ms(), allowed)
                });
                Ok(())
            }
            ClientMsg::GetRules => {
                let reply = self.daemon.rules_snapshot().map(|rules| {
                    self.last_rules = Some(rules.clone());
                    ServerMsg::Rules { rules }
                });
                self.orchestration_reply(tx, reply).await
            }
            ClientMsg::GetSizes => {
                let table = self.daemon.size_table();
                send(tx, &ServerMsg::Sizes { table }).await
            }
            ClientMsg::GetUsageReport { tz_offset_minutes } => {
                let (d, person) = (self.daemon.clone(), actor.cloned());
                let reply =
                    match tokio::task::spawn_blocking(move || {
                        d.usage_report_for(tz_offset_minutes, person.as_ref())
                    })
                        .await
                    {
                        Ok(r) => r.map(|report| ServerMsg::UsageReport { report }),
                        Err(e) => Err(e.into()),
                    };
                self.orchestration_reply(tx, reply).await
            }
            ClientMsg::GetRouting => {
                let reply = Ok(self.routing_msg());
                self.orchestration_reply(tx, reply).await
            }
            ClientMsg::SetRoutingRule {
                kind,
                agent,
                model,
                effort,
            } => {
                let reply = self
                    .daemon
                    .configure_routing(Some((kind, agent, model, effort)), false, None)
                    .map(|_| self.routing_msg());
                self.orchestration_reply(tx, reply).await
            }
            ClientMsg::SetRoutingBias { bias } => {
                let reply = self
                    .daemon
                    .configure_routing(None, false, Some(bias))
                    .map(|_| self.routing_msg());
                self.orchestration_reply(tx, reply).await
            }
            ClientMsg::ResetRouting => {
                let reply = self
                    .daemon
                    .configure_routing(None, true, None)
                    .map(|_| self.routing_msg());
                self.orchestration_reply(tx, reply).await
            }
            ClientMsg::SetSize {
                agent,
                size,
                model,
                effort,
            } => {
                let reply = self
                    .daemon
                    .set_size_entry(agent, size, &model, effort.as_deref())
                    .map(|table| ServerMsg::Sizes { table });
                self.orchestration_reply(tx, reply).await
            }
            ClientMsg::ResetSizes { agent } => {
                let reply = self
                    .daemon
                    .reset_size_table(agent)
                    .map(|table| ServerMsg::Sizes { table });
                self.orchestration_reply(tx, reply).await
            }
            ClientMsg::SetRule {
                scope,
                text,
                revision,
            } => {
                let reply = self
                    .daemon
                    .replace_rule(&scope, &text, revision, true)
                    .and_then(|_| self.daemon.rules_snapshot())
                    .map(|rules| {
                        if self.last_rules.is_some() {
                            self.last_rules = Some(rules.clone());
                        }
                        ServerMsg::Rules { rules }
                    });
                self.orchestration_reply(tx, reply).await
            }
            // Changes reach every device (this one too) as `DoneMarks`.
            ClientMsg::GetDone => send(tx, &self.daemon.done_message_for(&self.device)?).await,
            ClientMsg::MarkDone { session, turn_ms, failed_run } => {
                action_reply(tx, self.daemon.mark_done(&session, turn_ms, failed_run.as_deref())).await
            }
            ClientMsg::UndoDone { session, turn_ms } => {
                action_reply(tx, self.daemon.undo_done(&session, turn_ms)).await
            }
            // Changes reach every phone (this one too) as `Notes`.
            ClientMsg::GetNotes => {
                self.orchestration_reply(tx, self.daemon.notes_message())
                    .await
            }
            ClientMsg::AddNote {
                scope,
                text,
                pinned,
            } => {
                let added = self.daemon.add_note(&scope, &text, pinned, actor);
                action_reply(tx, added.map(drop)).await
            }
            ClientMsg::EditNote {
                id,
                text,
                pinned,
                revision,
            } => {
                let result = self.daemon.edit_note(id, text.as_deref(), pinned, revision);
                self.note_reply(tx, result, revision).await
            }
            ClientMsg::DeleteNote { id, revision } => {
                self.note_reply(tx, self.daemon.delete_note(id, revision), revision)
                    .await
            }
            ClientMsg::AcceptNote { id, text, revision } => {
                let result = self.daemon.accept_note(id, text.as_deref(), revision);
                self.note_reply(tx, result, revision).await
            }
            ClientMsg::DismissNote { id, revision } => {
                self.note_reply(tx, self.daemon.dismiss_note(id, revision), revision)
                    .await
            }
            ClientMsg::ProposeNote { scope, text } => {
                action_reply(tx, self.daemon.propose_note_as(&scope, &text, actor)).await
            }
            // The board answers only the asking phone; its workspace is the session's.
            ClientMsg::GetSailBoard { session } => {
                self.orchestration_reply(tx, self.daemon.sail_board(&session, actor))
                    .await
            }
            ClientMsg::PostSailRun {
                session,
                miles,
                coins,
            } => {
                let board = self.daemon.post_sail_run(&session, actor, miles, coins);
                self.orchestration_reply(tx, board).await
            }
            // Recurring jobs (docs/jobs.md): git work, so off the connection's task.
            ClientMsg::GetSessionBranches => {
                let (d, p) = (self.daemon.clone(), actor.cloned());
                self.spawn_job(move || {
                    vec![or_error(
                        d.session_branches(p.as_ref())
                            .map(|branches| ServerMsg::SessionBranches { branches }),
                    )]
                });
                Ok(())
            }
            ClientMsg::ReviewSessionBranch { session, action } => {
                use styr_core::branches::BranchAction;
                let (d, p, device) = (
                    self.daemon.clone(),
                    actor.cloned(),
                    self.device.as_str().to_owned(),
                );
                let jobs = self.jobs.clone();
                tokio::spawn(async move {
                    let message = match d
                        .review_session_branch_tiered(&session, action, Some(p.as_ref()), &[])
                        .await
                    {
                        Ok(result) => {
                            let kind = match action {
                                BranchAction::Apply => Some(AuditKind::Approve),
                                BranchAction::Discard => Some(AuditKind::Deny),
                                _ => None,
                            };
                            if let Some(kind) = kind {
                                audit_as(
                                    &d,
                                    &device,
                                    p.as_ref(),
                                    AuditEntry::new(kind, &result.message)
                                        .session(session.to_string()),
                                );
                            }
                            ServerMsg::SessionBranchReviewed { result }
                        }
                        Err(e) => ServerMsg::Error {
                            message: format!("{e:#}"),
                            id: Some(format!("branch-{session}")),
                        },
                    };
                    let _ = jobs.send(vec![message]);
                });
                Ok(())
            }
            ClientMsg::Forms { id, request } => {
                let daemon = self.daemon.clone();
                let device = self.device.as_str().to_owned();
                self.spawn_job(move || {
                    vec![match daemon.phone_forms(&device, request) {
                        Ok(reply) => ServerMsg::Forms { id, reply },
                        Err(error) => ServerMsg::Error {
                            id: Some(id),
                            message: format!("{error:#}"),
                        },
                    }]
                });
                Ok(())
            }
            ClientMsg::GetJobs { repo } => {
                let (d, p) = (self.daemon.clone(), actor.cloned());
                self.spawn_job(move || vec![or_error(d.jobs_message(repo.as_deref(), p.as_ref()))]);
                Ok(())
            }
            ClientMsg::RunJobNow { repo, job } => {
                let (d, p, device) = (
                    self.daemon.clone(),
                    actor.cloned(),
                    self.device.as_str().to_owned(),
                );
                self.spawn_job(move || {
                    vec![or_error((|| {
                        // Who may act, checked before the path is looked at.
                        let top = d.job_repo_for(p.as_ref(), &repo, true)?;
                        let row = d.run_job_now(&top, &job, p.as_ref().map(|p| p.id.as_str()))?;
                        let entry = if row.run.outcome == styr_core::jobs::JobOutcome::Skipped {
                            let reason = row.run.reason.as_deref().unwrap_or("no reason recorded");
                            AuditEntry::new(
                                AuditKind::Workload,
                                format!("skipped job {job} in {}: {reason}", row.run.repo_name),
                            )
                        } else {
                            AuditEntry::new(
                                AuditKind::StartSession,
                                format!("ran job {job} in {}", row.run.repo_name),
                            )
                        };
                        audit_as(&d, &device, p.as_ref(), entry);
                        d.jobs_message(None, p.as_ref())
                    })())]
                });
                Ok(())
            }
            ClientMsg::PauseJob { repo, job, paused } => {
                let (d, p) = (self.daemon.clone(), actor.cloned());
                self.spawn_job(move || {
                    vec![or_error((|| {
                        let top = d.job_repo_for(p.as_ref(), &repo, true)?;
                        d.pause_job(&top, &job, paused)?;
                        d.jobs_message(None, p.as_ref())
                    })())]
                });
                Ok(())
            }
            ClientMsg::AcceptJobsFile { repo, sha256 } => {
                let (d, p, device) = (
                    self.daemon.clone(),
                    actor.cloned(),
                    self.device.as_str().to_owned(),
                );
                self.spawn_job(move || {
                    vec![or_error((|| {
                        let top = d.job_repo_for(p.as_ref(), &repo, true)?;
                        let message = d.accept_jobs_file(
                            &top,
                            Some(&sha256),
                            p.as_ref().map(|p| p.id.as_str()),
                        )?;
                        audit_as(
                            &d,
                            &device,
                            p.as_ref(),
                            AuditEntry::new(
                                AuditKind::Approve,
                                format!("accepted the jobs file of {}: {message}", top.display()),
                            ),
                        );
                        d.jobs_message(None, p.as_ref())
                    })())]
                });
                Ok(())
            }
            ClientMsg::RecheckJobRun { run } => {
                let (d, p) = (self.daemon.clone(), actor.cloned());
                self.spawn_job(move || {
                    vec![or_error((|| {
                        d.may_act_on_jobs(p.as_ref(), &d.job_run_repo(&run)?)?;
                        let (row, message) = d.recheck_job_run(&run)?;
                        Ok(ServerMsg::JobRunRechecked {
                            run: Box::new(row.run),
                            message,
                        })
                    })())]
                });
                Ok(())
            }
            ClientMsg::ApproveJobRun { run } => {
                self.review_job_run(run, true, actor);
                Ok(())
            }
            ClientMsg::DiscardJobRun { run } => {
                self.review_job_run(run, false, actor);
                Ok(())
            }
            ClientMsg::GetJobRunDiff { run } => {
                let (d, p) = (self.daemon.clone(), actor.cloned());
                self.spawn_job(move || {
                    vec![or_error((|| {
                        let repo = d.job_run_repo(&run)?;
                        anyhow::ensure!(
                            d.jobs_scope(p.as_ref())?.is_none_or(|roots| roots
                                .iter()
                                .any(|r| std::path::Path::new(&repo).starts_with(r))),
                            "Not allowed: that repository isn't in one of your workspaces."
                        );
                        let (row, stat, diff, truncated) = d.job_run_diff(&run)?;
                        Ok(ServerMsg::JobRunDiff {
                            run: row.run.id,
                            branch: row.run.branch.unwrap_or_default(),
                            base: row.run.base.unwrap_or_default(),
                            stat,
                            diff,
                            truncated,
                        })
                    })())]
                });
                Ok(())
            }
            ClientMsg::GetIdeas => {
                self.orchestration_reply(tx, self.daemon.ideas_message())
                    .await
            }
            ClientMsg::GetAllowRules => {
                self.orchestration_reply(tx, self.daemon.allow_rules_message())
                    .await
            }
            ClientMsg::AddAllowRule {
                repo,
                kind,
                key,
                worktrees,
            } => {
                let reply = self
                    .daemon
                    .add_allow_rule(&repo, &kind, &key, worktrees)
                    .and_then(|()| self.daemon.allow_rules_message());
                self.orchestration_reply(tx, reply).await
            }
            ClientMsg::DeleteAllowRule { id } => {
                let reply = self
                    .daemon
                    .delete_allow_rule(id)
                    .and_then(|()| self.daemon.allow_rules_message());
                self.orchestration_reply(tx, reply).await
            }
            ClientMsg::SetAllowRuleWorktrees { id, on } => {
                let reply = self
                    .daemon
                    .set_allow_rule_worktrees(id, on)
                    .and_then(|()| self.daemon.allow_rules_message());
                self.orchestration_reply(tx, reply).await
            }
            ClientMsg::SnoozeAllowSuggestion { repo, kind, key } => {
                action_reply(tx, self.daemon.snooze_allow_suggestion(&repo, &kind, &key)).await
            }
            ClientMsg::GetAlwaysOffer { session, request } => {
                self.orchestration_reply(tx, self.daemon.always_offer(&session, &request))
                    .await
            }
            ClientMsg::GetSavedAnswers { before } => {
                self.orchestration_reply(tx, self.daemon.saved_answers_message(before))
                    .await
            }
            ClientMsg::AnswerAlways {
                session,
                request,
                option,
                picked,
            } => {
                let audit = audit_actor(
                    &self.device,
                    actor,
                    permission_audit(&self.daemon, &session, &request, &option),
                );
                let (daemon, device, jobs) =
                    (self.daemon.clone(), self.device.clone(), self.jobs.clone());
                tokio::spawn(async move {
                    let result = daemon
                        .answer_permission_with_audit(
                            &session,
                            &request,
                            &option,
                            device.into(),
                            Some(audit),
                        )
                        .await;
                    let message = match result {
                        // Kept only for an answer the agent got: a refused or
                        // unconfirmed one keeps nothing.
                        Ok(answer) if answer.confirmed => {
                            let daemon = daemon.clone();
                            let kept = tokio::task::spawn_blocking(move || {
                                daemon.keep_always(&session, &request, &option, &picked)
                            })
                            .await;
                            match kept {
                                Ok(Ok(())) => return,
                                Ok(Err(error)) => ServerMsg::Error {
                                    message: format!(
                                        "Answered, but not kept for the repo: {error}"
                                    ),
                                    id: None,
                                },
                                Err(_) => return,
                            }
                        }
                        Ok(_) => ServerMsg::Error {
                            message: "Answered, but not kept for the repo: the Mac couldn't confirm the answer in time.".into(),
                            id: None,
                        },
                        Err(message) => ServerMsg::Error {
                            message,
                            id: Some(format!("permission-{request}")),
                        },
                    };
                    let _ = jobs.send(vec![message]);
                });
                Ok(())
            }
            ClientMsg::ForgetSavedAnswer { id } => {
                let reply = self.daemon.forget_saved_answer(id).map(|()| {
                    ServerMsg::SavedAnswersForgotten {
                        ids: vec![id],
                        request: None,
                    }
                });
                self.orchestration_reply(tx, reply).await
            }
            ClientMsg::UndoSavedAnswer { session, request } => {
                let reply = self
                    .daemon
                    .undo_saved_answer(&session, &request)
                    .map(|ids| ServerMsg::SavedAnswersForgotten {
                        ids,
                        request: Some(request),
                    });
                self.orchestration_reply(tx, reply).await
            }
            ClientMsg::SetLearnApprovals { on } => {
                let reply = self
                    .daemon
                    .set_learn_approvals(on)
                    .and_then(|()| self.daemon.allow_rules_message());
                self.orchestration_reply(tx, reply).await
            }
            ClientMsg::SaveIdea { idea } => action_reply(tx, self.daemon.save_idea(idea)).await,
            ClientMsg::DeleteIdea { id } => action_reply(tx, self.daemon.delete_idea(&id)).await,
            ClientMsg::GetBriefs => {
                self.orchestration_reply(tx, self.daemon.briefs_message())
                    .await
            }
            ClientMsg::SetGoalBudget {
                session,
                limit_cents,
                reserve_percent,
            } => {
                action_reply(
                    tx,
                    self.daemon
                        .set_goal_budget(&session, limit_cents, reserve_percent),
                )
                .await
            }
            ClientMsg::SetGoalPermit {
                session,
                permit,
                allow,
            } => {
                action_reply(
                    tx,
                    self.daemon.answer_goal_permit(
                        &session,
                        &permit,
                        allow,
                        self.device.as_str().into(),
                    ),
                )
                .await
            }
            ClientMsg::GetDigest { since_ms } => {
                let d = self.daemon.clone();
                let device = self.device.to_string();
                let result =
                    tokio::task::spawn_blocking(move || d.digest_message(since_ms, &device))
                        .await
                        .map_err(anyhow::Error::from)
                        .and_then(|r| r);
                self.orchestration_reply(tx, result).await
            }
            ClientMsg::GetMorningBrief { since_ms } => {
                let d = self.daemon.clone();
                let device = self.device.to_string();
                let brief = d
                    .morning_brief_with_mail(since_ms, Some(device), true)
                    .await
                    .map(|brief| ServerMsg::MorningBrief { brief });
                self.orchestration_reply(tx, brief).await
            }
            ClientMsg::MarkBriefSeen { shift } => {
                action_reply(
                    tx,
                    self.daemon
                        .mark_brief_seen(Some(self.device.as_str()), &shift),
                )
                .await
            }
            ClientMsg::SetBrief { .. } | ClientMsg::ResendBrief { .. } => {
                unreachable!("goal changes run on a worker")
            }
            ClientMsg::ListTasks => self.task_reply(tx, Ok(())).await,
            ClientMsg::AddTask { folder, text } => {
                let result = self
                    .daemon
                    .add_task(
                        &folder,
                        &text,
                        &format!("phone:{}", self.device),
                        person.as_deref(),
                    )
                    .map(|_| ());
                self.task_reply(tx, result).await
            }
            ClientMsg::UpdateTask { id, text, position } => {
                self.task_reply(
                    tx,
                    self.daemon
                        .update_task(&id, text.as_deref(), position, actor),
                )
                .await
            }
            ClientMsg::CancelTask { id } => {
                self.task_reply(
                    tx,
                    self.daemon.finish_pipeline_task(
                        &id,
                        styr_core::phone::TaskState::Cancelled,
                        None,
                        None,
                        actor,
                    ),
                )
                .await
            }
            ClientMsg::RequeueTask { id } => {
                self.task_reply(tx, self.daemon.requeue_task(&id, actor))
                    .await
            }
            ClientMsg::SetPipelinePaused { paused } => {
                self.task_reply(tx, self.daemon.set_pipeline_paused(paused))
                    .await
            }
            ClientMsg::SetNotifyReplies { session, on } => {
                // The session refresh sends SessionUpdated to every phone that can see it.
                action_reply(
                    tx,
                    self.daemon
                        .notify_replies(&session, Some(on), true)
                        .map(|_| ()),
                )
                .await
            }
            ClientMsg::SetWorker { session, on } => {
                self.task_reply(tx, self.daemon.set_worker(&session, on))
                    .await
            }
            ClientMsg::ListSessions => self.send_sessions(tx, false).await,
            ClientMsg::Projects => self.send_projects(tx).await,
            ClientMsg::DismissQuietReport { id } => {
                if self.daemon.sees_quiet_report(&self.device) {
                    self.daemon.dismiss_quiet_report(&id)?;
                }
                Ok(())
            }
            ClientMsg::DismissRecovery { id } => {
                if self.daemon.sees_recovery(&self.device)
                    && let Err(e) = self.daemon.dismiss_recovery(&id)
                {
                    return send(tx, &ServerMsg::Error {
                        message: format!("Couldn't put the Recovery card away: {e:#}"),
                        id: None,
                    })
                    .await;
                }
                Ok(())
            }
            ClientMsg::ResumeRecovered { session } => {
                if !self.daemon.sees_recovery(&self.device) {
                    return send(tx, &ServerMsg::Error {
                        message: "Only the owner can resume sessions after a crash.".into(),
                        id: None,
                    })
                    .await;
                }
                let (daemon, jobs) = (self.daemon.clone(), self.jobs.clone());
                tokio::spawn(async move {
                    let reply = match daemon.resume_recovered(&session).await {
                        Ok(session) => ServerMsg::SessionStarting { session },
                        Err(e) => ServerMsg::Error {
                            message: format!("{e:#}"),
                            id: None,
                        },
                    };
                    let _ = jobs.send(vec![reply]);
                });
                Ok(())
            }
            ClientMsg::CreateMacWatch { id, host } => {
                if self.daemon.sees_quiet_report(&self.device) {
                    let grant = self.daemon.create_mac_watch(&id, &host)?;
                    send(tx, &ServerMsg::MacWatchGrant { grant }).await?;
                }
                Ok(())
            }
            ClientMsg::AddMacWatcher { grant } => {
                if self.daemon.sees_quiet_report(&self.device) {
                    self.daemon.add_mac_watcher(grant)?;
                    send(tx, &self.daemon.mac_watch_message()?).await?;
                }
                Ok(())
            }
            ClientMsg::ForgetMacWatch { id } => {
                if self.daemon.sees_quiet_report(&self.device) {
                    self.daemon.forget_mac_watch(&id)?;
                }
                Ok(())
            }
            ClientMsg::AddProject { path, name } => {
                self.project_update(tx, self.daemon.add_project(&path, name.as_deref()))
                    .await
            }
            ClientMsg::RenameProject { id, name } => {
                self.project_update(tx, self.daemon.rename_project(&id, &name))
                    .await
            }
            ClientMsg::RemoveProject { id } => {
                self.project_update(tx, self.daemon.remove_project(&id))
                    .await
            }
            ClientMsg::MoveProject { id, to } => {
                self.project_update(tx, self.daemon.move_project(&id, to))
                    .await
            }
            ClientMsg::SetNotifications {
                on,
                finished,
                reminder_minutes,
                checks,
            } => {
                self.daemon.set_notify(&self.device, on, finished)?;
                if let Some(checks) = checks {
                    self.daemon.set_notify_checks(&self.device, checks)?;
                }
                if let Some(minutes) = reminder_minutes {
                    self.daemon
                        .set_reminder_minutes(&self.device, minutes.clamp(1, 30))?;
                }
                tracing::info!(device = %self.device, on, finished, "notification settings");
                Ok(())
            }
            ClientMsg::GetPushPlan => {
                self.orchestration_reply(tx, self.daemon.push_plan_msg(&self.device))
                    .await
            }
            ClientMsg::SetPushLevels { levels, times } => {
                let result = self
                    .daemon
                    .set_push_levels(&self.device, levels, times)
                    .and_then(|()| self.daemon.push_plan_msg(&self.device));
                self.orchestration_reply(tx, result).await
            }
            ClientMsg::BundleFinishes { minutes } => {
                let result = self
                    .daemon
                    .bundle_finishes(&self.device, minutes)
                    .and_then(|()| self.daemon.push_plan_msg(&self.device));
                self.orchestration_reply(tx, result).await
            }
            ClientMsg::RegisterActivityToken { kind, token } => {
                let valid = token.as_deref().is_none_or(|t| {
                    (32..=400).contains(&t.len()) && t.chars().all(|c| c.is_ascii_hexdigit())
                });
                if !valid || (kind != "update" && kind != "start") {
                    return send(
                        tx,
                        &ServerMsg::Error {
                            message: "invalid Live Activity token".into(),
                            id: None,
                        },
                    )
                    .await;
                }
                let token = token.map(|t| t.to_ascii_lowercase());
                self.daemon
                    .set_activity_token(&self.device, kind == "start", token.as_deref())?;
                tracing::info!(device = %self.device, %kind, set = token.is_some(), "Live Activity token");
                Ok(())
            }
            ClientMsg::GetUsageQueue => {
                self.orchestration_reply(
                    tx,
                    self.daemon
                        .starts_for(Some(self.device.as_str()))
                        .map(|starts| ServerMsg::UsageQueue { starts }),
                )
                .await
            }
            ClientMsg::DecideStart { id, choice } => {
                let result = self
                    .daemon
                    .decide_start(
                        &id,
                        Some(self.device.as_str()),
                        choice,
                        styr_core::event::now_ms(),
                    )
                    .map(|_| ());
                action_reply(tx, result).await
            }
            ClientMsg::GetUsage => {
                let daemon = self.daemon.clone();
                self.spawn_job(move || {
                    let budget = daemon.budget();
                    let pace = daemon.usage_settings().pace_view(&budget);
                    vec![ServerMsg::Usage {
                        providers: crate::usage::read(daemon.data_dir_path().as_deref()),
                        budget: Some(budget),
                        pace: Some(pace),
                    }]
                });
                Ok(())
            }

            ClientMsg::CheckLive { sessions } => self.check_live(tx, sessions).await,
            ClientMsg::Subscribe {
                session,
                prompt_ids,
                since_seq,
                tail,
                background,
            } => {
                self.paged.remove(&session);
                if self.prompt_receipts {
                    for id in prompt_ids {
                        self.send_app_prompt_status(tx, &session, &id).await?;
                    }
                }
                self.send_prompt_reviews(tx, &session, false).await?;
                // Only when there are some, ahead of the history: the app clears
                // rows an earlier connection left when the subscription completes
                // without them.
                self.shown_work.remove(&session);
                // One session's bounded strip, read here so it arrives ahead of the
                // history (and doesn't wait behind busy blocking work); later
                // changes are read off the loop.
                let strip = Strip::read(&self.daemon, self.device.as_str(), &session);
                self.show_work_items(tx, &session, strip).await?;
                if let Some(tail) = tail.filter(|tail| *tail > 0 && since_seq == 0)
                    && let Some((head, from, older_requests)) =
                        self.daemon.phone_window(&self.device, &session, tail.min(HISTORY_PAGE))?
                {
                    self.subs.insert(session.clone(), from - 1);
                    self.paged.insert(
                        session,
                        PagedHistory {
                            initial: Some((
                                head,
                                InitialHistory::Window {
                                    from,
                                    older_requests: older_requests.into(),
                                },
                            )),
                            through: head,
                            older: None,
                            background,
                            served: tokio::time::Instant::now(),
                        },
                    );
                    return Ok(());
                }
                let Some((head, pending_requests)) = self.daemon.phone_subscription(&session)?
                else {
                    return send(
                        tx,
                        &ServerMsg::Error {
                            message: format!("unknown session {session}"),
                            id: None,
                        },
                    )
                    .await;
                };
                if since_seq > head {
                    // A client retained history beyond this database's head.
                    // Report the real head before sending any events for this session.
                    self.subs.remove(&session);
                    return send(
                        tx,
                        &ServerMsg::Subscribed {
                            session,
                            last_seq: head,
                            pending_requests,
                        },
                    )
                    .await;
                }
                self.subs.insert(session.clone(), since_seq);
                if tail.is_some() {
                    self.paged.insert(
                        session,
                        PagedHistory {
                            initial: Some((head, InitialHistory::Resume(pending_requests))),
                            through: head,
                            older: None,
                            background,
                            served: tokio::time::Instant::now(),
                        },
                    );
                    return Ok(());
                }
                self.backfill(tx, &session, head).await?;
                if !self.subs.contains_key(&session) {
                    return Ok(());
                }
                send(
                    tx,
                    &ServerMsg::Subscribed {
                        session,
                        last_seq: head,
                        pending_requests,
                    },
                )
                .await
            }
            ClientMsg::GetHistoryPage {
                session,
                before_seq,
                limit,
            } => {
                if let Some(work) = self.paged.get_mut(&session)
                    && work.initial.is_none()
                    && before_seq > 1
                    && self.subs.get(&session).is_some_and(|last| before_seq - 1 <= *last)
                {
                    work.older = Some((before_seq, limit.clamp(1, HISTORY_PAGE)));
                }
                Ok(())
            }
            ClientMsg::RegisterPush {
                token,
                env,
                platform,
            } => {
                use styr_core::phone::PushPlatform;
                let valid = match platform {
                    PushPlatform::Apns => {
                        (32..=200).contains(&token.len())
                            && token.bytes().all(|c| c.is_ascii_hexdigit())
                            && (env == "sandbox" || env == "production")
                    }
                    PushPlatform::Fcm => PushPlatform::valid_fcm_token(&token),
                };
                if !valid {
                    return send(
                        tx,
                        &ServerMsg::Error {
                            message: "invalid push token".into(),
                            id: None,
                        },
                    )
                    .await;
                }
                let (token, env) = match platform {
                    PushPlatform::Apns => (token.to_ascii_lowercase(), env.as_str()),
                    PushPlatform::Fcm => (token, "production"),
                };
                self.daemon
                    .set_push_token(&self.device, &token, env, platform)?;
                tracing::info!(device = %self.device, platform = platform.as_str(), %env, "push token registered");
                Ok(())
            }
            ClientMsg::ListFolders { path } => match self.daemon.list_folders(path.as_deref()) {
                Ok(listing) => send(tx, &ServerMsg::Folders { listing }).await,
                Err(e) => {
                    send(
                        tx,
                        &ServerMsg::Error {
                            message: format!("{e:#}"),
                            id: None,
                        },
                    )
                    .await
                }
            },
            ClientMsg::CreateFolder { parent, name } => {
                match self.daemon.create_folder(&parent, &name) {
                    Ok(listing) => send(tx, &ServerMsg::Folders { listing }).await,
                    Err(e) => {
                        send(
                            tx,
                            &ServerMsg::Error {
                                message: format!("{e:#}"),
                                id: None,
                            },
                        )
                        .await
                    }
                }
            }
            ClientMsg::SetAutoFresh {
                session,
                enabled,
                state_folder,
            } => match self.daemon.set_auto_fresh(&session, enabled, state_folder) {
                Ok(()) => Ok(()),
                Err(e) => {
                    send(
                        tx,
                        &ServerMsg::Error {
                            message: format!("{e:#}"),
                            id: None,
                        },
                    )
                    .await
                }
            },
            ClientMsg::SetAutoFreshDefault { enabled } => {
                let reply = self
                    .daemon
                    .set_auto_fresh_default(enabled)
                    .map(|()| self.auto_fresh_default_msg());
                self.orchestration_reply(tx, reply).await
            }
            ClientMsg::RequestScreenGlance { request_id } => {
                // Off the connection's loop: a capture takes a moment.
                let (daemon, jobs) = (self.daemon.clone(), self.jobs.clone());
                let device = self.device.as_str().to_owned();
                tokio::spawn(async move {
                    let taken = match daemon.data_dir_path() {
                        _ if !daemon.screen_glance_allowed(&device) => {
                            let short = &device[device.len().saturating_sub(8)..];
                            Err(format!(
                                "Allow this phone on the Mac: styr config screen-glance {short} on"
                            ))
                        }
                        Some(dir) => daemon.screen_glance.take(&device, &dir).await,
                        None => Err("The Mac is still starting.".into()),
                    };
                    let _ = jobs.send(vec![screen_glance_reply(request_id, taken)]);
                });
                Ok(())
            }
            ClientMsg::GetAutoFreshDefault => {
                self.orchestration_reply(tx, Ok(self.auto_fresh_default_msg()))
                    .await
            }
            ClientMsg::SetLeadAnswers { enabled } => {
                let reply = self
                    .daemon
                    .set_lead_answers_enabled(enabled)
                    .map(|()| self.lead_answers_msg());
                self.orchestration_reply(tx, reply).await
            }
            ClientMsg::GetLeadAnswers => {
                self.orchestration_reply(tx, Ok(self.lead_answers_msg())).await
            }
            ClientMsg::UndoLeadAnswer { session, id } => {
                match self.daemon.undo_lead_answer(&session, &id) {
                    Ok(()) => Ok(()),
                    Err(e) => {
                        send(
                            tx,
                            &ServerMsg::Error {
                                message: e.to_string(),
                                id: Some(format!("lead-answer-{id}")),
                            },
                        )
                        .await
                    }
                }
            }
            ClientMsg::FreshSession { session } => {
                let (daemon, jobs) = (self.daemon.clone(), self.jobs.clone());
                tokio::spawn(async move {
                    if let Err(e) = daemon.fresh_session(&session).await {
                        let _ = jobs.send(vec![ServerMsg::Error {
                            message: format!("{e:#}"),
                            id: None,
                        }]);
                    }
                });
                Ok(())
            }
            ClientMsg::DismissLongSession { session } => {
                match self.daemon.dismiss_long_session(&session) {
                    Ok(()) => Ok(()),
                    Err(e) => {
                        send(
                            tx,
                            &ServerMsg::Error {
                                message: format!("{e:#}"),
                                id: None,
                            },
                        )
                        .await
                    }
                }
            }
            ClientMsg::ConfirmFresh {
                session,
                replacement,
            } => match self.daemon.confirm_fresh(&session, &replacement) {
                Ok(()) => Ok(()),
                Err(e) => {
                    send(
                        tx,
                        &ServerMsg::Error {
                            message: format!("{e:#}"),
                            id: None,
                        },
                    )
                    .await
                }
            },
            ClientMsg::DecideCache {
                session,
                offer,
                fresh,
            } => {
                let (daemon, jobs) = (self.daemon.clone(), self.jobs.clone());
                tokio::spawn(async move {
                    if let Err(e) = daemon.decide_cache(&session, &offer, fresh).await {
                        let _ = jobs.send(vec![ServerMsg::Error {
                            message: format!("{e:#}"),
                            id: None,
                        }]);
                    }
                });
                Ok(())
            }
            ClientMsg::Handoff { session, to } => {
                let (daemon, jobs) = (self.daemon.clone(), self.jobs.clone());
                let device: styr_core::ids::DeviceId = self.device.as_str().into();
                tokio::task::spawn_blocking(move || {
                    let reply = match daemon.handoff(&session, to, device) {
                        Ok((session, _, _)) => ServerMsg::SessionStarting { session },
                        Err(e) => ServerMsg::Error {
                            message: format!("{e:#}"),
                            id: None,
                        },
                    };
                    let _ = jobs.send(vec![reply]);
                });
                Ok(())
            }
            ClientMsg::ReopenSession { session } => {
                let (daemon, jobs) = (self.daemon.clone(), self.jobs.clone());
                tokio::spawn(async move {
                    let reply = match daemon.reopen_session(&session).await {
                        Ok(session) => ServerMsg::SessionStarting { session },
                        Err(e) => ServerMsg::Error {
                            message: format!("{e:#}"),
                            id: None,
                        },
                    };
                    let _ = jobs.send(vec![reply]);
                });
                Ok(())
            }
            msg @ ClientMsg::StartSession { .. } => {
                let daemon = self.daemon.clone();
                let device = self.device.clone();
                let actor = actor.cloned();
                self.spawn_job(move || {
                    vec![submit_phone_start(&daemon, msg, &device, actor.as_ref())]
                });
                Ok(())
            }
            ClientMsg::StartLead { agent, name, replace, replaces } => {
                let (daemon, jobs, device) =
                    (self.daemon.clone(), self.jobs.clone(), self.device.clone());
                tokio::spawn(async move {
                    let result = async {
                        let agent = match agent.as_deref().unwrap_or("claude") {
                            "claude" => AgentKind::Claude,
                            "codex" => AgentKind::Codex,
                            "agy" => AgentKind::Antigravity,
                            _ => anyhow::bail!("Lead supports claude, codex or agy"),
                        };
                        let cwd = crate::launcher::home()?;
                        match daemon
                            .start_lead(agent, cwd, None, false, replace.then(|| replaces.map(SessionId::from)), device.into(), name)
                            .await?
                        {
                            IpcResponse::SessionStarting { session, .. }
                            | IpcResponse::LeadAlreadyLive { session } => {
                                Ok(ServerMsg::SessionStarting { session })
                            }
                            IpcResponse::QueuedStart { start } => Ok(ServerMsg::StartQueued { start }),
                            reply => anyhow::bail!("unexpected Lead launch reply: {reply:?}"),
                        }
                    }
                    .await;
                    let reply = result.unwrap_or_else(|error| ServerMsg::Error {
                        message: format!("{error:#}"),
                        id: Some(START_LEAD_ERROR.into()),
                    });
                    let _ = jobs.send(vec![reply]);
                });
                Ok(())
            }
            ClientMsg::GetCheckoutPeers { id, cwd } => {
                let daemon = self.daemon.clone();
                let device = self.device.clone();
                self.spawn_job(move || {
                    let peers = daemon
                        .launch_checkout_peers(&device, &cwd)
                        .unwrap_or_default();
                    vec![ServerMsg::CheckoutPeers { id, peers }]
                });
                Ok(())
            }
            ClientMsg::Unsubscribe { session } => {
                self.subs.remove(&session);
                self.shown_work.remove(&session);
                self.paged.remove(&session);
                Ok(())
            }
            ClientMsg::Command {
                session,
                command: styr_core::Command::ResolvePermission { request, option },
            } => {
                let audit = audit_actor(
                    &self.device,
                    actor,
                    permission_audit(&self.daemon, &session, &request, &option),
                );
                let (daemon, device, jobs) =
                    (self.daemon.clone(), self.device.clone(), self.jobs.clone());
                tokio::spawn(async move {
                    let result = daemon
                        .answer_permission_with_audit(
                            &session,
                            &request,
                            &option,
                            device.into(),
                            Some(audit),
                        )
                        .await;
                    let message = match result {
                        Ok(answer) => {
                            let Some(suggestion) = answer.suggestion else {
                                return;
                            };
                            ServerMsg::AllowSuggestion {
                                session,
                                request,
                                suggestion,
                            }
                        }
                        Err(message) => ServerMsg::Error {
                            message,
                            id: Some(format!("permission-{request}")),
                        },
                    };
                    let _ = jobs.send(vec![message]);
                });
                Ok(())
            }
            ClientMsg::Command {
                session,
                command: styr_core::Command::SendPrompt { text, id },
            } => match send_phone_reply(&self.daemon, &self.device, actor, &session, &text, || {
                if id
                    .as_deref()
                    .is_some_and(|id| id.starts_with(crate::daemon::BRIEF_DELIVERY_PREFIX))
                {
                    Err(anyhow::anyhow!(
                        "This prompt ID is reserved for goal deliveries."
                    ))
                } else if self.prompt_receipts {
                    self.daemon.send_app_prompt(
                        &session,
                        &text,
                        self.device.as_str().into(),
                        id.clone(),
                    )
                } else {
                    // Legacy acknowledgements allow the same id to be sent again
                    // after the client dismisses an unconfirmed offer.
                    self.daemon
                        .send_prompt(&session, &text, self.device.as_str().into(), id.clone())
                }
            }) {
                Ok(_) if self.prompt_receipts && id.is_some() => {
                    self.send_app_prompt_status(tx, &session, id.as_deref().expect("checked above"))
                        .await
                }
                Ok(crate::prompts::Delivery::Delivered)
                    if id
                        .as_deref()
                        .is_some_and(|id| self.daemon.prompt_confirmed(&session, id)) =>
                {
                    send(
                        tx,
                        &ServerMsg::PromptDelivered {
                            session,
                            text: text.trim().to_owned(),
                            id,
                            at_ms: None,
                        },
                    )
                    .await
                }
                Ok(delivery) => {
                    let position = match delivery {
                        crate::prompts::Delivery::Queued(position) => position,
                        crate::prompts::Delivery::Delivered => 1,
                    };
                    send(
                        tx,
                        &ServerMsg::PromptQueued {
                            session,
                            text: text.trim().to_owned(),
                            position: position as u32,
                            id,
                            at_ms: None,
                        },
                    )
                    .await
                }
                Err(e) => {
                    send(
                        tx,
                        &ServerMsg::Error {
                            message: format!("{e:#}"),
                            id,
                        },
                    )
                    .await
                }
            },
            ClientMsg::AnswerGoalReport {
                session,
                report_id,
                choice,
            } => match self.daemon.answer_goal_report(
                &session,
                &report_id,
                &choice,
                self.device.as_str().into(),
            ) {
                Ok(()) => Ok(()),
                Err(e) => {
                    send(
                        tx,
                        &ServerMsg::Error {
                            message: format!("{e:#}"),
                            id: Some(format!("goal-report-{report_id}")),
                        },
                    )
                    .await
                }
            },
            ClientMsg::RecallPrompt { session, id } => {
                use crate::store::RecallResult;
                let (recalled, reason, retryable) =
                    match self.daemon.recall_prompt(&session, &id, &self.device) {
                        Ok(RecallResult::Recalled) => (true, None, false),
                        Ok(RecallResult::Handed) => {
                            (false, Some("Already handed to the agent".into()), false)
                        }
                        Ok(RecallResult::WrongDevice) => (
                            false,
                            Some("Only the sending device can recall this prompt".into()),
                            false,
                        ),
                        Ok(RecallResult::Unavailable) => (
                            false,
                            Some("This prompt can't be recalled from the app".into()),
                            false,
                        ),
                        Err(error) => {
                            tracing::warn!(%session, %error, "could not recall prompt");
                            (
                                false,
                                Some("Couldn't recall the prompt. Trying again.".into()),
                                true,
                            )
                        }
                    };
                send(
                    tx,
                    &ServerMsg::PromptRecalled {
                        session,
                        id,
                        recalled,
                        reason,
                        retryable,
                    },
                )
                .await
            }
            ClientMsg::Command {
                session,
                command: styr_core::Command::ReviewPrompt { batch, retry },
            } => {
                if let Err(error) = self.daemon.review_prompt(&session, &batch, retry) {
                    send(
                        tx,
                        &ServerMsg::Error {
                            message: format!("{error:#}"),
                            id: None,
                        },
                    )
                    .await?;
                }
                self.send_prompt_reviews(tx, &session, true).await
            }
            ClientMsg::Command {
                session,
                command: styr_core::Command::SetSharing { shared: false },
            } => {
                // "Remove" on the phone: stop sharing; the session itself keeps running.
                match self.daemon.summary(&session)? {
                    Some(s) if s.shared => {
                        let native = styr_core::ids::NativeSessionRef::new(s.agent, s.native_id);
                        self.daemon.set_sharing(&native, false)?;
                        Ok(())
                    }
                    _ => {
                        send(
                            tx,
                            &ServerMsg::Error {
                                message: format!("unknown session {session}"),
                                id: None,
                            },
                        )
                        .await
                    }
                }
            }
            ClientMsg::GetChanges {
                session,
                review,
                mark_reviewed,
            } => {
                let device = self.review_device(actor, mode, review || mark_reviewed.is_some());
                if mark_reviewed.is_some() && device.is_none() {
                    return self
                        .orchestration_reply(
                            tx,
                            Err(anyhow::anyhow!("Only the owner can mark changes reviewed.")),
                        )
                        .await;
                }
                let cwd = self
                    .daemon
                    .summary(&session)?
                    .filter(|s| s.shared)
                    .and_then(|s| s.cwd);
                let Some(cwd) = cwd else {
                    return send(
                        tx,
                        &ServerMsg::Error {
                            message: "This session has no folder to look at.".into(),
                            id: None,
                        },
                    )
                    .await;
                };
                let daemon = self.daemon.clone();
                self.spawn_job(move || {
                    vec![or_error(changes_msg(
                        &daemon,
                        session,
                        &cwd,
                        device.as_deref(),
                        mark_reviewed.as_deref(),
                    ))]
                });
                Ok(())
            }
            ClientMsg::GetCheckpoints { session } => {
                let daemon = self.daemon.clone();
                self.spawn_job(move || {
                    vec![match daemon.checkpoints(&session) {
                        Ok(checkpoints) => ServerMsg::Checkpoints {
                            session,
                            checkpoints,
                        },
                        Err(e) => ServerMsg::Error {
                            message: format!("{e:#}"),
                            id: None,
                        },
                    }]
                });
                Ok(())
            }
            ClientMsg::PreviewRevert { session, seq } => {
                let daemon = self.daemon.clone();
                self.spawn_job(move || {
                    vec![match daemon.preview_revert(&session, seq) {
                        Ok(preview) => ServerMsg::RevertPreview(preview),
                        Err(e) => ServerMsg::Error {
                            message: format!("{e:#}"),
                            id: None,
                        },
                    }]
                });
                Ok(())
            }
            ClientMsg::ApproveAppPairing {
                app,
                dir,
                challenge,
                callback,
            } => {
                // Audited by `create_app_pairing`.
                let reply = match self.daemon.create_app_pairing(
                    &app,
                    &dir,
                    Some(&challenge),
                    callback.as_deref(),
                    actor.map(|p| p.id.clone()),
                ) {
                    Ok(issued) => ServerMsg::AppPairingCode {
                        app: issued.app.name.into(),
                        callback_url: styr_core::app_api::callback_url(
                            issued.app.callback,
                            &issued.code,
                            &issued.mac_url,
                            issued.pin.as_deref(),
                            &issued.dir.to_string_lossy(),
                        ),
                        code: issued.code,
                        mac_url: issued.mac_url,
                        pin: issued.pin,
                        dir: issued.dir.to_string_lossy().into_owned(),
                        dir_display: issued.dir_display,
                        expires_ms: issued.expires_ms,
                        host: issued.host,
                    },
                    Err(e) => ServerMsg::Error {
                        message: format!("{e:#}"),
                        id: Some(APP_PAIRING_ERROR.into()),
                    },
                };
                send(tx, &reply).await
            }
            ClientMsg::DenyAppPairing {
                app,
                dir,
                challenge,
                callback,
            } => {
                // Audited by `refuse_app_pairing`. Nothing is made: the app gets the
                // callback with `error=refused` and stops waiting.
                let reply = match self.daemon.refuse_app_pairing(
                    &app,
                    &dir,
                    &challenge,
                    callback.as_deref(),
                    actor.map(|p| p.id.clone()),
                ) {
                    Ok(known) => ServerMsg::AppPairingRefused {
                        app: known.name.into(),
                        callback_url: styr_core::app_api::refusal_url(known.callback),
                    },
                    Err(e) => ServerMsg::Error {
                        message: format!("{e:#}"),
                        id: Some(APP_PAIRING_ERROR.into()),
                    },
                };
                send(tx, &reply).await
            }
            ClientMsg::ListApps => send(tx, &self.paired_apps()).await,
            // Audited by `revoke_app`.
            ClientMsg::RevokeApp { id } => {
                let revoked = self.daemon.revoke_app(&id, actor.map(|p| p.id.clone()));
                let reply = match revoked {
                    Ok(true) => self.paired_apps(),
                    Ok(false) => ServerMsg::Error {
                        message: "That app isn't paired any more.".into(),
                        id: Some(APPS_ERROR.into()),
                    },
                    Err(e) => ServerMsg::Error {
                        message: format!("{e:#}"),
                        id: Some(APPS_ERROR.into()),
                    },
                };
                send(tx, &reply).await
            }
            ClientMsg::RevertTurn {
                session,
                seq,
                review,
            } => {
                let daemon = self.daemon.clone();
                let device = self.review_device(actor, mode, review);
                self.spawn_job(move || match daemon.revert_turn(&session, seq) {
                    Ok(res) => {
                        let mut msgs = vec![ServerMsg::Reverted {
                            session: session.clone(),
                            seq: res.reverted_to_seq,
                            undo_seq: res.undo_seq,
                        }];
                        if let Ok(checkpoints) = daemon.checkpoints(&session) {
                            msgs.push(ServerMsg::Checkpoints {
                                session: session.clone(),
                                checkpoints,
                            });
                        }
                        if let Ok(Some(cwd)) =
                            daemon.summary(&session).map(|s| s.and_then(|s| s.cwd))
                            && let Ok(c) =
                                changes_msg(&daemon, session, &cwd, device.as_deref(), None)
                        {
                            msgs.push(c);
                        }
                        msgs
                    }
                    Err(e) => vec![ServerMsg::Error {
                        message: format!("{e:#}"),
                        id: None,
                    }],
                });
                Ok(())
            }
            ClientMsg::GetModels { session } => {
                let Some(agent) = self
                    .daemon
                    .summary(&session)?
                    .filter(|s| s.shared)
                    .map(|s| s.agent)
                else {
                    return Ok(());
                };
                self.spawn_job(move || {
                    vec![ServerMsg::Models {
                        session,
                        models: crate::models::choices(agent),
                    }]
                });
                Ok(())
            }
            ClientMsg::Commit {
                session,
                message,
                push,
                review,
            } => {
                let summary = self.daemon.summary(&session)?.filter(|s| s.shared);
                let fail = |message: String| ServerMsg::Error { message, id: None };
                let Some(cwd) = summary.as_ref().and_then(|s| s.cwd.clone()) else {
                    return send(tx, &fail("This session has no folder to commit in.".into()))
                        .await;
                };
                if summary.is_some_and(|s| s.status == styr_core::SessionStatus::Working) {
                    // It may be halfway through an edit.
                    return send(
                        tx,
                        &fail("It's still working: commit once it's done.".into()),
                    )
                    .await;
                }
                tracing::info!(%session, push, "commit from the phone");
                let daemon = self.daemon.clone();
                let device = self.review_device(actor, mode, review);
                self.spawn_job(move || {
                    let mut out = vec![match crate::changes::commit(&cwd, &message, push) {
                        Ok(c) => ServerMsg::Committed {
                            session: session.clone(),
                            commit: c.commit,
                            pushed: c.pushed,
                        },
                        Err(e) => fail(format!("{e:#}")),
                    }];
                    // What's left (or the error's state) either way.
                    if let Ok(c) = changes_msg(&daemon, session, &cwd, device.as_deref(), None) {
                        out.push(c);
                    }
                    out
                });
                Ok(())
            }
            ClientMsg::TypePromptNow {
                session,
                id,
                confirmed_menu,
            } => {
                match self.daemon.type_queued_prompt_now(
                    &session,
                    &id,
                    &self.device,
                    confirmed_menu,
                ) {
                    Ok(()) => self.send_app_prompt_status(tx, &session, &id).await,
                    Err(error) => {
                        send(
                            tx,
                            &ServerMsg::Error {
                                message: format!("{error:#}"),
                                id: Some(format!("type-now-{id}")),
                            },
                        )
                        .await
                    }
                }
            }
            ClientMsg::TerminalInput { session, data } => {
                action_reply(tx, self.daemon.terminal_input(&session, data)).await
            }
            ClientMsg::OpenShell {
                session,
                cwd,
                cols,
                rows,
                reuse_except,
            } => {
                let owner = Self::shell_owner(actor, mode);
                match self.daemon.open_shell(
                    &owner,
                    session.as_ref(),
                    cwd.as_deref(),
                    cols,
                    rows,
                    reuse_except.as_deref(),
                    self.shell_actor(actor),
                ) {
                    Ok(shell) => {
                        tracing::info!(device = %self.device, shell = %shell.id, cwd = %shell.cwd, "terminal opened or reused");
                        self.shells.insert(shell.id.clone(), owner);
                        send(tx, &ServerMsg::ShellOpened { shell }).await
                    }
                    Err(e) => action_reply(tx, Err(e)).await,
                }
            }
            ClientMsg::ListShells => {
                let shells = self.daemon.shells.list(&Self::shell_owner(actor, mode));
                send(tx, &ServerMsg::Shells { shells }).await
            }
            ClientMsg::AttachShell { shell } => {
                let owner = Self::shell_owner(actor, mode);
                match self.daemon.shells.attach(&shell, &owner) {
                    Ok(_) => {
                        self.shells.insert(shell, owner);
                        Ok(())
                    }
                    Err(e) => {
                        // Gone meanwhile (exited, or styrd restarted): say so.
                        send(tx, &ServerMsg::ShellClosed { shell, code: None }).await?;
                        action_reply(tx, Err(e)).await
                    }
                }
            }
            ClientMsg::ShellInput { shell, data } => {
                use base64::{Engine, engine::general_purpose::STANDARD};
                let owner = Self::shell_owner(actor, mode);
                let result = STANDARD
                    .decode(&data)
                    .map_err(|_| anyhow::anyhow!("invalid base64 terminal input"))
                    .and_then(|bytes| self.daemon.shells.input(&shell, &owner, bytes));
                action_reply(tx, result).await
            }
            ClientMsg::ShellResize { shell, cols, rows } => {
                let result =
                    self.daemon
                        .shells
                        .resize(&shell, &Self::shell_owner(actor, mode), cols, rows);
                action_reply(tx, result).await
            }
            ClientMsg::CloseShell { shell } => {
                let result = self.daemon.shells.close(
                    &shell,
                    &Self::shell_owner(actor, mode),
                    self.shell_actor(actor),
                );
                action_reply(tx, result).await
            }
            ClientMsg::TerminalResize {
                session,
                cols,
                rows,
            } => action_reply(tx, self.daemon.terminal_resize(&session, cols, rows)).await,
            ClientMsg::WatchScreen { session } => {
                action_reply(tx, self.daemon.watch_screen(&session)).await
            }
            ClientMsg::Command {
                session,
                command: styr_core::Command::PressKeys { keys },
            } => action_reply(tx, self.daemon.press_keys(&session, &keys)).await,
            ClientMsg::Command {
                session,
                command: styr_core::Command::Interrupt,
            } => match self.daemon.interrupt(&session) {
                Ok(()) => Ok(()),
                Err(e) => {
                    send(
                        tx,
                        &ServerMsg::Error {
                            message: format!("{e:#}"),
                            id: None,
                        },
                    )
                    .await
                }
            },
            ClientMsg::Command {
                session,
                command: styr_core::Command::Rename { name },
            } => match self.daemon.rename_session(&session, &name, true) {
                Ok(name) => {
                    if let Some(name) = name
                        && actor.map_or(mode == crate::policy::Mode::Personal, |actor| {
                            actor.role == crate::policy::Role::Owner
                        })
                    {
                        self.daemon.notify_lead_of_rename(
                            &session,
                            &name,
                            self.device.as_str().into(),
                            actor,
                        );
                    }
                    Ok(())
                }
                Err(e) => {
                    send(
                        tx,
                        &ServerMsg::Error {
                            message: format!("{e:#}"),
                            id: None,
                        },
                    )
                    .await
                }
            },
            ClientMsg::Command {
                session,
                command: styr_core::Command::EndSession,
            } => match self.daemon.end_session(&session) {
                Ok(()) => Ok(()),
                Err(e) => {
                    send(
                        tx,
                        &ServerMsg::Error {
                            message: format!("{e:#}"),
                            id: None,
                        },
                    )
                    .await
                }
            },
            ClientMsg::Command {
                session,
                command: styr_core::Command::SetMode { mode },
            } => match self.daemon.set_mode(&session, &mode) {
                Ok(()) => Ok(()),
                Err(e) => {
                    send(
                        tx,
                        &ServerMsg::Error {
                            message: format!("{e:#}"),
                            id: None,
                        },
                    )
                    .await
                }
            },
            ClientMsg::Command {
                session,
                command: styr_core::Command::SetModel { model, effort },
            } => match self.daemon.set_model(&session, model, effort) {
                Ok(()) => Ok(()),
                Err(e) => {
                    send(
                        tx,
                        &ServerMsg::Error {
                            message: format!("{e:#}"),
                            id: None,
                        },
                    )
                    .await
                }
            },
            ClientMsg::Command { .. } => {
                send(
                    tx,
                    &ServerMsg::Error {
                        message: "commands from the phone arrive in a later version".into(),
                        id: None,
                    },
                )
                .await
            }
        }
    }

    async fn send_app_prompt_status(
        &self,
        tx: &mut Tx,
        session: &SessionId,
        id: &str,
    ) -> anyhow::Result<()> {
        let status = self.daemon.app_prompt_status(session, id, &self.device)?;
        send(
            tx,
            &ServerMsg::PromptStatus {
                session: session.clone(),
                id: id.into(),
                status,
            },
        )
        .await
    }
}

fn hide_out_of_scope_branch(
    summary: &mut styr_core::ipc::SessionSummary,
    scope: &Option<Vec<std::path::PathBuf>>,
) {
    if summary
        .own_branch_repo
        .as_ref()
        .is_some_and(|repo| !crate::daemon::jobs::in_scope(scope, repo))
    {
        summary.own_branch = None;
        summary.own_branch_repo = None;
    }
}

fn workload_action(msg: &ClientMsg) -> Option<WorkloadAction> {
    Some(match msg {
        ClientMsg::WorkloadMoveFirst { id } => WorkloadAction::MoveFirst { id: id.clone() },
        ClientMsg::WorkloadCancel { id } => WorkloadAction::Cancel { id: id.clone() },
        ClientMsg::WorkloadPause { paused } => WorkloadAction::Pause { paused: *paused },
        ClientMsg::WorkloadRunNow { id } => WorkloadAction::RunNow { id: id.clone() },
        ClientMsg::WorkloadStop { id } => WorkloadAction::Stop { id: id.clone() },
        ClientMsg::WorkloadKeepWaiting { id } => {
            WorkloadAction::KeepWaiting { id: id.clone() }
        }
        _ => return None,
    })
}

fn workload_error(message: impl Into<String>) -> ServerMsg {
    ServerMsg::Error {
        message: message.into(),
        id: Some("workload".into()),
    }
}

fn is_ship(msg: &ClientMsg) -> bool {
    matches!(
        msg,
        ClientMsg::ShipSubscribe
            | ClientMsg::AcceptShip { .. }
            | ClientMsg::StartShip { .. }
            | ClientMsg::ClearShip { .. }
    )
}

fn ship_error(message: String) -> ServerMsg {
    ServerMsg::Error {
        message,
        id: Some("ship".into()),
    }
}

fn screen_glance_reply(request_id: String, taken: Result<String, String>) -> ServerMsg {
    let ok = taken.is_ok();
    let (image, error) = match taken {
        Ok(image) => (Some(image), None),
        Err(error) => (None, Some(error)),
    };
    ServerMsg::ScreenGlance {
        request_id,
        ok,
        image,
        error,
    }
}

/// The message, or an `error` with what went wrong.
fn or_error(r: anyhow::Result<ServerMsg>) -> ServerMsg {
    r.unwrap_or_else(|e| ServerMsg::Error {
        message: format!("{e:#}"),
        id: None,
    })
}

fn changes_msg(
    daemon: &Daemon,
    session: SessionId,
    cwd: &std::path::Path,
    device: Option<&str>,
    mark_reviewed: Option<&str>,
) -> anyhow::Result<ServerMsg> {
    let (c, review) = match device {
        Some(device) => daemon.changes_with_review(cwd, &session, device, mark_reviewed)?,
        None => (crate::changes::read(cwd)?, None),
    };
    Ok(ServerMsg::Changes {
        session,
        branch: c.branch,
        diff: c.diff,
        truncated: c.truncated,
        ahead: c.ahead,
        review,
    })
}

/// The `error` id of a refused or failed `approve_app_pairing` or `deny_app_pairing`.
pub const APP_PAIRING_ERROR: &str = "app-pairing";
/// The `error` id of a refused or failed `list_apps` or `revoke_app`.
pub const APPS_ERROR: &str = "apps";

/// What a phone message asks of the policy: read, start work, steer a session
/// (message it), answer its question, or approve on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Need<'a> {
    Read,
    /// A terminal of your own (see `Daemon::check_phone_targets`).
    Shell,
    /// Change machine-wide settings as the owner.
    Manage,
    Start,
    TaskEdit,
    Prompt,
    Reply,
    /// Send unrestricted input to an agent terminal or change its permission mode.
    ControlTerminal,
    Approve,
    Permission(&'a RequestId),
    Commit,
    /// Suggest a shared note: members may, an owner or approver decides.
    Propose,
}

/// The policy need of a message, the session whose owner it concerns, and the
/// folder work would start in.
pub(crate) fn need(msg: &ClientMsg) -> (Need<'_>, Option<&SessionId>, &str) {
    use styr_core::Command as C;
    match msg {
        ClientMsg::Forms { request: styr_core::forms::PhoneFormRequest::Run { form, .. }, .. } => (Need::Start, None, &form.repo),
        ClientMsg::Forms { .. } => (Need::Read, None, ""),
        ClientMsg::WorkConfirm { session, .. } => (Need::Manage, Some(session), ""),
        ClientMsg::WorkloadSubscribe | ClientMsg::WorkloadMoveFirst { .. }
        | ClientMsg::WorkloadCancel { .. } | ClientMsg::WorkloadPause { .. }
        | ClientMsg::WorkloadRunNow { .. }
        | ClientMsg::WorkloadStop { .. } | ClientMsg::WorkloadKeepWaiting { .. }
        | ClientMsg::MachineEndIdleHelpers { .. } | ClientMsg::MachineShutdownSimulators { .. }
        | ClientMsg::DismissQuietReport { .. } | ClientMsg::CreateMacWatch { .. }
        | ClientMsg::AddMacWatcher { .. } | ClientMsg::ForgetMacWatch { .. } => (Need::Manage, None, ""),
        // And the owner only, checked again where they are handled.
        ClientMsg::DismissRecovery { .. } => (Need::Manage, None, ""),
        ClientMsg::ResumeRecovered { session } => (Need::Manage, Some(session), ""),
        // Shipping installs on this Mac and the owner's devices: owner only.
        ClientMsg::ShipSubscribe
        | ClientMsg::AcceptShip { .. }
        | ClientMsg::StartShip { .. }
        | ClientMsg::ClearShip { .. } => (Need::Manage, None, ""),
        ClientMsg::WorkloadUnsubscribe | ClientMsg::ListSessions | ClientMsg::ShipUnsubscribe
        | ClientMsg::WorkOverviewSubscribe | ClientMsg::WorkOverviewUnsubscribe
        // Each asked-for session is checked again in `check_live`.
        | ClientMsg::CheckLive { .. }
        | ClientMsg::Projects
        | ClientMsg::GetUsage
        | ClientMsg::GetUsageQueue
        | ClientMsg::DecideStart { .. }
        | ClientMsg::GetRules
        | ClientMsg::GetNotes
        | ClientMsg::GetDone
        | ClientMsg::GetAllowRules
        | ClientMsg::GetIdeas
        | ClientMsg::GetBriefs
        | ClientMsg::GetAutoFreshDefault
        | ClientMsg::GetLeadAnswers
        | ClientMsg::GetDigest { .. }
        | ClientMsg::GetMorningBrief { .. }
        | ClientMsg::MarkBriefSeen { .. }
        | ClientMsg::ListTasks
        | ClientMsg::RegisterPush { .. }
        | ClientMsg::SetNotifications { .. }
        | ClientMsg::GetPushPlan
        | ClientMsg::SetPushLevels { .. }
        | ClientMsg::BundleFinishes { .. }
        | ClientMsg::RegisterActivityToken { .. }
        | ClientMsg::ListFolders { .. }
        | ClientMsg::GetCheckoutPeers { .. }
        // Which repos a person sees is narrowed in the handler.
        | ClientMsg::GetSessionBranches
        | ClientMsg::GetJobs { .. }
        | ClientMsg::GetSizes
        | ClientMsg::GetUsageReport { .. }
        | ClientMsg::GetRouting
        // The app's own build and connection counts.
        | ClientMsg::AppHealth { .. }
        | ClientMsg::GetJobRunDiff { .. } => (Need::Read, None, ""),
        ClientMsg::ReviewSessionBranch { action, .. } => (
            if *action == styr_core::branches::BranchAction::Show { Need::Read } else { Need::Approve },
            None,
            "",
        ),
        // Owners and approvers (of the repo's workspace, checked in the handler).
        ClientMsg::RunJobNow { .. }
        | ClientMsg::PauseJob { .. }
        | ClientMsg::ApproveJobRun { .. }
        | ClientMsg::DiscardJobRun { .. }
        | ClientMsg::AcceptJobsFile { .. }
        | ClientMsg::RecheckJobRun { .. } => (Need::Approve, None, ""),
        ClientMsg::Subscribe { session, .. }
        | ClientMsg::RequestShown { session, .. }
        | ClientMsg::GetHistoryPage { session, .. }
        | ClientMsg::Unsubscribe { session }
        | ClientMsg::GetChanges { session, .. }
        | ClientMsg::GetCheckpoints { session }
        | ClientMsg::PreviewRevert { session, .. }
        | ClientMsg::GetModels { session }
        | ClientMsg::WatchScreen { session } => (Need::Read, Some(session), ""),
        // The sailing game: viewers post their own runs too (see sail.rs for who
        // sees which board).
        ClientMsg::GetSailBoard { session } | ClientMsg::PostSailRun { session, .. } => {
            (Need::Read, Some(session), "")
        }
        ClientMsg::StartSession { cwd, .. } => (Need::Start, None, cwd),
        // The home launch has no workspace scope.
        // Replacing or starting the Lead is the owner's: a member linked before the
        // machine went personal doesn't get it from `Start`.
        ClientMsg::StartLead { .. } => (Need::Manage, None, ""),
        ClientMsg::OpenShell { .. }
        | ClientMsg::ListShells
        | ClientMsg::AttachShell { .. }
        | ClientMsg::ShellInput { .. }
        | ClientMsg::ShellResize { .. }
        | ClientMsg::CloseShell { .. } => (Need::Shell, None, ""),
        ClientMsg::CreateFolder { parent, .. } => (Need::Start, None, parent),
        ClientMsg::AddProject { .. }
        | ClientMsg::RenameProject { .. }
        | ClientMsg::RemoveProject { .. }
        | ClientMsg::MoveProject { .. } => (Need::Manage, None, ""),
        ClientMsg::AddTask { folder, .. } => (Need::Start, None, folder),
        ClientMsg::UpdateTask { .. }
        | ClientMsg::CancelTask { .. }
        | ClientMsg::RequeueTask { .. } => (Need::TaskEdit, None, ""),
        // Rules and ideas reach every agent in a folder, and the pause stops everyone's pipeline.
        // Always-allow rules answer the owner's approvals.
        ClientMsg::AddAllowRule { .. }
        | ClientMsg::DeleteAllowRule { .. }
        | ClientMsg::SetAllowRuleWorktrees { .. }
        | ClientMsg::SnoozeAllowSuggestion { .. }
        | ClientMsg::SetLearnApprovals { .. } => (Need::Approve, None, ""),
        // Saved answers answer the owner's questions in every later session: owner only.
        ClientMsg::GetAlwaysOffer { .. }
        | ClientMsg::GetSavedAnswers { .. }
        | ClientMsg::ForgetSavedAnswer { .. }
        | ClientMsg::UndoSavedAnswer { .. } => (Need::Manage, None, ""),
        // An answer as any other; keeping it for the repo also needs Manage
        // (`handle_client`).
        ClientMsg::AnswerAlways {
            session, request, ..
        } => (Need::Permission(request), Some(session), ""),
        // Applies to every session started afterwards: owner only (team: Manage; a
        // personal-mode device is the owner's own).
        ClientMsg::SetAutoFreshDefault { .. } => (Need::Manage, None, ""),
        // Lets Leads answer helpers' questions: owner only.
        ClientMsg::SetLeadAnswers { .. } => (Need::Manage, None, ""),
        // The question waits for whoever may answer its session's questions.
        // The owner's call, like the setting: a team approver outside the helper's
        // workspace must not take a question back.
        ClientMsg::UndoLeadAnswer { session, .. } => (Need::Manage, Some(session), ""),
        // The screen shows everything on the Mac: owner only.
        ClientMsg::RequestScreenGlance { .. } => (Need::Manage, None, ""),
        // Lets another app run agents in a folder: owner only.
        ClientMsg::ApproveAppPairing { .. }
        | ClientMsg::DenyAppPairing { .. }
        | ClientMsg::ListApps
        | ClientMsg::RevokeApp { .. } => (Need::Manage, None, ""),
        // Notes too (they are rules now); members may only propose one.
        ClientMsg::SaveIdea { .. }
        | ClientMsg::DeleteIdea { .. }
        | ClientMsg::SetRule { .. }
        // The size table picks every agent's model.
        | ClientMsg::SetSize { .. }
        | ClientMsg::ResetSizes { .. }
        // So do the routing rules and bias.
        | ClientMsg::SetRoutingRule { .. }
        | ClientMsg::SetRoutingBias { .. }
        | ClientMsg::ResetRouting
        | ClientMsg::AddNote { .. }
        | ClientMsg::EditNote { .. }
        | ClientMsg::DeleteNote { .. }
        | ClientMsg::AcceptNote { .. }
        | ClientMsg::DismissNote { .. }
        | ClientMsg::SetPipelinePaused { .. } => (Need::Approve, None, ""),
        ClientMsg::ProposeNote { .. } => (Need::Propose, None, ""),
        ClientMsg::ResendBrief { session } => (Need::Read, Some(session), ""),
        // Changes what the session's owner sees: steering rights, not reading.
        ClientMsg::MarkDone { session, .. } | ClientMsg::UndoDone { session, .. } => {
            (Need::Reply, Some(session), "")
        }
        ClientMsg::SetGoalBudget { session, .. }
        | ClientMsg::SetGoalPermit { session, .. } => (Need::Manage, Some(session), ""),
        // The report asks the owner: replying to a session isn't enough.
        ClientMsg::AnswerGoalReport { session, .. } => (Need::Manage, Some(session), ""),
        ClientMsg::SetBrief { session, .. }
        | ClientMsg::SetWorker { session, .. }
        | ClientMsg::SetNotifyReplies { session, .. }
        | ClientMsg::ReopenSession { session }
        | ClientMsg::SetAutoFresh { session, .. }
        | ClientMsg::FreshSession { session }
        | ClientMsg::DismissLongSession { session }
        | ClientMsg::ConfirmFresh { session, .. }
        | ClientMsg::DecideCache { session, .. }
        | ClientMsg::Handoff { session, .. }
        | ClientMsg::RecallPrompt { session, .. }
        | ClientMsg::TerminalResize { session, .. } => (Need::Prompt, Some(session), ""),
        ClientMsg::TerminalInput { session, .. } | ClientMsg::TypePromptNow { session, .. } => {
            (Need::ControlTerminal, Some(session), "")
        }
        ClientMsg::Commit { session, .. } | ClientMsg::RevertTurn { session, .. } => {
            (Need::Commit, Some(session), "")
        }
        ClientMsg::Command { session, command } => match command {
            C::ResolvePermission { request, .. } => (Need::Permission(request), Some(session), ""),
            C::SendPrompt { .. } => (Need::Reply, Some(session), ""),
            C::PressKeys { .. } | C::SetMode { .. } => (Need::ControlTerminal, Some(session), ""),
            _ => (Need::Prompt, Some(session), ""),
        },
    }
}

fn denial_message(denied: &Denied) -> ServerMsg {
    ServerMsg::Error {
        message: format!("Not allowed: {denied}."),
        id: None,
    }
}

fn audit_denial(
    daemon: &Daemon,
    device: &str,
    need: Need<'_>,
    session: Option<&SessionId>,
    denied: &Denied,
) {
    let detail = match need {
        Need::Permission(_) => format!("Approve: {denied}"),
        Need::Reply => format!("Prompt: {denied}"),
        _ => format!("{need:?}: {denied}"),
    };
    let mut entry = AuditEntry::new(AuditKind::Denied, detail).device(device);
    if let Some(person) = &denied.person_id {
        entry = entry.person(person.as_str());
    }
    if let Some(session) = session {
        entry = entry.session(session.to_string());
    }
    daemon.audit(entry);
    tracing::info!(%device, %denied, "refused by team policy");
}

fn audit_as(daemon: &Daemon, device: &str, person: Option<&Person>, entry: AuditEntry) {
    daemon.audit(audit_actor(device, person, entry));
}

fn audit_actor(device: &str, person: Option<&Person>, entry: AuditEntry) -> AuditEntry {
    let mut entry = entry.device(device);
    if let Some(person) = person {
        entry = entry.person(person.id.as_str());
    }
    entry
}

fn send_phone_reply(
    daemon: &Daemon,
    device: &str,
    actor: Option<&Person>,
    session: &SessionId,
    text: &str,
    send: impl FnOnce() -> anyhow::Result<crate::prompts::Delivery>,
) -> anyhow::Result<crate::prompts::Delivery> {
    let mut entry = AuditEntry::new(AuditKind::Prompt, text).session(session.to_string());
    let authorization = daemon.decision_coverage_audit(device, session, &mut entry);
    audit_as(daemon, device, actor, entry);
    authorization?;
    send()
}

fn permission_audit(
    daemon: &Daemon,
    session: &SessionId,
    request: &RequestId,
    option: &str,
) -> AuditEntry {
    let kind = daemon
        .permission_details(session, request)
        .ok()
        .flatten()
        .and_then(|details| details.options.into_iter().find(|o| o.id == option))
        .map(|option| option.kind);
    permission_audit_entry(session, request, option, kind)
}

pub(crate) fn permission_audit_entry(
    session: &SessionId,
    request: &RequestId,
    option: &str,
    kind: Option<OptionKind>,
) -> AuditEntry {
    let kind = match kind {
        _ if styr_core::event::answers_of(option).is_some() => AuditKind::Answer,
        Some(OptionKind::RejectOnce | OptionKind::RejectAlways) => AuditKind::Deny,
        Some(OptionKind::AllowOnce | OptionKind::AllowAlways) => AuditKind::Approve,
        Some(OptionKind::Other) => AuditKind::Answer,
        None => {
            let option = option.to_ascii_lowercase();
            if option.contains("deny") || option.contains("reject") || option.starts_with("no") {
                AuditKind::Deny
            } else {
                AuditKind::Approve
            }
        }
    };
    AuditEntry::new(kind, format!("{option} ({request})")).session(session.to_string())
}

/// The audit entry for a message that steers an agent, without device or person
/// (the caller adds them); None for reads and housekeeping.
fn audit_entry(msg: &ClientMsg) -> Option<AuditEntry> {
    use styr_core::Command as C;
    if let ClientMsg::AnswerGoalReport {
        session, choice, ..
    } = msg
    {
        return Some(AuditEntry::new(AuditKind::Prompt, choice).session(session.to_string()));
    }
    if let Some(detail) = workload_action(msg).and_then(|action| action.audit_detail()) {
        return Some(AuditEntry::new(AuditKind::Workload, detail));
    }
    if let ClientMsg::MachineEndIdleHelpers { sessions } = msg {
        let ids: Vec<&str> = sessions.iter().map(|s| s.as_str()).collect();
        return Some(AuditEntry::new(
            AuditKind::Workload,
            format!("end idle helpers: {}", ids.join(", ")),
        ));
    }
    if let ClientMsg::MachineShutdownSimulators { simulators } = msg {
        return Some(AuditEntry::new(
            AuditKind::Workload,
            format!("shut down simulators: {}", simulators.join(", ")),
        ));
    }
    let (kind, detail, session) = match msg {
        ClientMsg::WorkConfirm {
            session,
            condition,
            undo,
            ..
        } => (
            AuditKind::Approve,
            format!(
                "{} work condition: {condition}",
                if *undo { "took back" } else { "confirmed" }
            ),
            Some(session),
        ),
        ClientMsg::TypePromptNow { session, id, .. } => (
            AuditKind::Prompt,
            format!("type queued prompt {id} now"),
            Some(session),
        ),
        ClientMsg::RecallPrompt { session, id } => (
            AuditKind::Prompt,
            format!("recall prompt {id}"),
            Some(session),
        ),
        ClientMsg::StartSession {
            agent,
            cwd,
            prompt,
            compare,
            ..
        } => {
            let mut d = format!("{agent} in {cwd}");
            if let Some(other) = compare {
                d.push_str(&format!(" (also {other})"));
            }
            if let Some(p) = prompt.as_deref().filter(|p| !p.trim().is_empty()) {
                d.push_str(&format!(": {}", p.trim()));
            }
            (AuditKind::StartSession, d, None)
        }
        ClientMsg::RequestScreenGlance { .. } => (
            AuditKind::ScreenGlance,
            "asked for a picture of the Mac's screen".into(),
            None,
        ),
        ClientMsg::AcceptShip { repo, sha256 } => (
            AuditKind::Ship,
            format!(
                "accept ship.toml of {repo} ({})",
                sha256.get(..8).unwrap_or(sha256)
            ),
            None,
        ),
        ClientMsg::ClearShip { repo, .. } => (
            AuditKind::Ship,
            format!("put right after a failed undo in {repo}"),
            None,
        ),
        ClientMsg::StartShip { repo, items, .. } => (
            AuditKind::Ship,
            format!("ship {} changes in {repo}", items.len()),
            None,
        ),
        ClientMsg::ReopenSession { session } => {
            (AuditKind::StartSession, "reopened".into(), Some(session))
        }
        ClientMsg::ResumeRecovered { session } => (
            AuditKind::StartSession,
            "resumed after a crash".into(),
            Some(session),
        ),
        ClientMsg::StartLead { agent, .. } => (
            AuditKind::StartSession,
            format!("Lead ({})", agent.as_deref().unwrap_or("claude")),
            None,
        ),
        ClientMsg::SetNotifyReplies { session, on } => (
            AuditKind::Prompt,
            format!("notify replies: {on}"),
            Some(session),
        ),
        ClientMsg::SetAutoFresh {
            session, enabled, ..
        } => (
            AuditKind::Prompt,
            format!("auto fresh: {enabled}"),
            Some(session),
        ),
        ClientMsg::SetAutoFreshDefault { enabled } => (
            AuditKind::Prompt,
            format!("auto fresh default: {enabled}"),
            None,
        ),
        ClientMsg::SetLeadAnswers { enabled } => (
            AuditKind::Prompt,
            format!("Kapten answers helper questions: {enabled}"),
            None,
        ),
        ClientMsg::UndoLeadAnswer { session, .. } => (
            AuditKind::Prompt,
            "undid the Lead's answer".into(),
            Some(session),
        ),
        ClientMsg::FreshSession { session } => (
            AuditKind::StartSession,
            "fresh with handoff".into(),
            Some(session),
        ),
        ClientMsg::DismissLongSession { session } => (
            AuditKind::Prompt,
            "dismissed long-session warning".into(),
            Some(session),
        ),
        ClientMsg::ConfirmFresh {
            session,
            replacement,
        } => (
            AuditKind::EndSession,
            format!("replaced by {replacement}"),
            Some(session),
        ),
        ClientMsg::DecideCache { session, fresh, .. } => (
            AuditKind::Prompt,
            format!(
                "cache decision: {}",
                if *fresh { "fresh" } else { "resume" }
            ),
            Some(session),
        ),
        ClientMsg::Handoff { session, to } => (
            AuditKind::StartSession,
            format!(
                "handed off to {}",
                to.map(|a| a.to_string())
                    .unwrap_or_else(|| "the agent with most room".into())
            ),
            Some(session),
        ),
        ClientMsg::SetBrief { session, text, .. } => {
            (AuditKind::Prompt, format!("goal: {text}"), Some(session))
        }
        ClientMsg::ResendBrief { session } => (
            AuditKind::Prompt,
            "resent goal to lagging agents".into(),
            Some(session),
        ),
        ClientMsg::SetGoalPermit { session, allow, .. } => (
            AuditKind::AllowRule,
            if *allow {
                "goal permit allowed".into()
            } else {
                "goal permit declined or revoked".into()
            },
            Some(session),
        ),
        ClientMsg::Commit {
            session,
            message,
            push,
            ..
        } => {
            let d = if *push {
                format!("{message} (and push)")
            } else {
                message.clone()
            };
            (AuditKind::Commit, d, Some(session))
        }
        ClientMsg::RevertTurn { session, seq, .. } => (
            AuditKind::Commit,
            format!("revert to before turn {seq}"),
            Some(session),
        ),
        ClientMsg::Command { session, command } => match command {
            C::SendPrompt { .. } => return None,
            C::ReviewPrompt { retry: true, .. } => (
                AuditKind::Prompt,
                "retry possibly delivered prompt".into(),
                Some(session),
            ),
            // Audited once it resolves, in `handle_client`.
            C::ResolvePermission { .. } => return None,
            C::PressKeys { keys } => (AuditKind::Answer, keys.join(" "), Some(session)),
            C::Interrupt => (AuditKind::Prompt, "interrupt".into(), Some(session)),
            C::EndSession => (AuditKind::EndSession, String::new(), Some(session)),
            _ => return None,
        },
        _ => return None,
    };
    let mut entry = AuditEntry::new(kind, detail);
    if let Some(s) = session {
        entry = entry.session(s.to_string());
    }
    Some(entry)
}

#[path = "deck_api.rs"]
mod deck_api;
#[path = "task_api.rs"]
mod task_api;

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn health_samples_phone_replies_every_thirty_seconds_and_releases_dropped_batches() {
    use styr_core::ipc::Request;
    let daemon = Daemon::open(crate::store::Store::open_in_memory().unwrap(), vec![]).unwrap();
    let (stop, stopped) = watch::channel(false);
    let monitor = crate::daemon::health::start(daemon.clone(), stopped);
    let (tx, mut rx) = ReplySender::channel(&daemon);
    async fn depth(daemon: &Arc<Daemon>) -> u64 {
        let IpcResponse::Health { health } = daemon.handle(Request::Health).await else {
            panic!("expected a sample");
        };
        health.metrics["phone_send_queue_depth"].value.unwrap()
    }
    assert!(tx.send(1).is_ok() && tx.send(2).is_ok());
    tokio::time::sleep(Duration::from_secs(29)).await;
    assert_eq!(depth(&daemon).await, 0);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(depth(&daemon).await, 2);
    drop(rx.recv().await);
    drop(rx);
    assert!(tx.send(3).is_err());
    tokio::time::sleep(Duration::from_secs(30)).await;
    assert_eq!(depth(&daemon).await, 0);
    stop.send(true).unwrap();
    monitor.await.unwrap();
}

#[cfg(test)]
mod page_tests {
    use super::*;

    #[test]
    fn a_long_history_goes_in_messages_the_phone_can_take() {
        let events: Vec<Event> = (1..=500)
            .map(|seq| {
                serde_json::from_value(serde_json::json!({
                    "session": "01M8C3A705H249464MDSQVZGTA",
                    "seq": seq,
                    "at_ms": 0,
                    "source": "daemon",
                    "kind": {"type": "error", "message": "x".repeat(3000), "fatal": false},
                }))
                .unwrap()
            })
            .collect();
        let runs = by_size(events, PAGE_BYTES);
        assert!(runs.len() > 1);
        assert_eq!(runs.iter().map(Vec::len).sum::<usize>(), 500);
        for run in &runs {
            assert!(serde_json::to_string(run).unwrap().len() < 1024 * 1024);
        }
        assert_eq!(runs[0][0].seq, 1);
        // Still in order, and a lone event bigger than the limit still goes.
        assert_eq!(runs.last().unwrap().last().unwrap().seq, 500);
        assert_eq!(by_size(runs[0].clone(), 10).len(), runs[0].len());
    }
}

#[cfg(test)]
mod heal_tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn restarts_tailscale_only_after_a_while_and_not_too_often() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        assert!(!should_heal(at(10), t0, None, true), "a blip");
        assert!(should_heal(at(30), t0, None, true));
        assert!(!should_heal(at(30), t0, None, false), "no network at all");
        assert!(
            !should_heal(at(300), t0, Some(at(30)), true),
            "tried recently"
        );
        assert!(should_heal(at(631), t0, Some(at(30)), true));
    }
}

#[cfg(test)]
mod name_tests {
    use super::*;

    #[test]
    fn another_tailscales_name_is_not_ours() {
        let status = |ip: &str| serde_json::json!({"Self": {"DNSName": "mac-1.tailnet.ts.net.", "TailscaleIPs": [ip]}});
        let ours: Vec<IpAddr> = vec!["100.115.223.38".parse().unwrap()];
        assert_eq!(own_dns_name(&status("100.103.80.11"), &ours), None);
        assert_eq!(
            own_dns_name(&status("100.115.223.38"), &ours).as_deref(),
            Some("mac-1.tailnet.ts.net")
        );
        assert_eq!(
            own_dns_name(&status("100.103.80.11"), &[]).as_deref(),
            Some("mac-1.tailnet.ts.net"),
            "no addresses to check against: take its word"
        );
    }
}

async fn resume_job<T: serde::Serialize + Send + 'static>(
    work: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> Response {
    match tokio::task::spawn_blocking(work).await {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(err)) if err.downcast_ref::<Denied>().is_some() => {
            error(StatusCode::FORBIDDEN, &format!("Not allowed: {err}"))
        }
        Ok(Err(err)) => error(StatusCode::CONFLICT, &format!("{err:#}")),
        Err(err) => {
            tracing::warn!(%err, "resume job failed");
            error(StatusCode::INTERNAL_SERVER_ERROR, "resume job failed")
        }
    }
}

async fn resume_source(
    State(st): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(session): axum::extract::Path<String>,
) -> Response {
    let session = SessionId::from(session.as_str());
    let (device, _) = match authed(&st, &headers, Need::Prompt, Some(&session)) {
        Ok(d) => d,
        Err(r) => return r,
    };
    resume_job(move || st.daemon.stage_checkpoint(&session, &device)).await
}

async fn resume_checkpoint(
    State(st): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    let (device, _) = match authed(&st, &headers, Need::Read, None) {
        Ok(d) => d,
        Err(r) => return r,
    };
    match st.daemon.fetch_checkpoint(&id, &device) {
        Ok(Some(file)) => Json(file).into_response(),
        Ok(None) => error(
            StatusCode::NOT_FOUND,
            "checkpoint preview expired; open a new preview",
        ),
        Err(err) => error(StatusCode::FORBIDDEN, &format!("{err:#}")),
    }
}

async fn resume_preview(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<styr_core::resume::PreviewResume>,
) -> Response {
    let (device, _) = match authed(&st, &headers, Need::Read, None) {
        Ok(d) => d,
        Err(r) => return r,
    };
    resume_job(move || st.daemon.preview_resume(request, &device)).await
}

async fn resume_import(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<styr_core::resume::ImportResume>,
) -> Response {
    let (device, _) = match authed(&st, &headers, Need::Read, None) {
        Ok(d) => d,
        Err(r) => return r,
    };
    resume_job(move || st.daemon.import_checkpoint(request, Some(&device))).await
}

async fn resume_record(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<styr_core::resume::RecordContinuation>,
) -> Response {
    let (device, _) = match authed(&st, &headers, Need::Prompt, Some(&request.session)) {
        Ok(d) => d,
        Err(r) => return r,
    };
    resume_job(move || {
        st.daemon
            .record_continuation(&request, &device)
            .map(|_| serde_json::json!({"ok":true}))
    })
    .await
}
