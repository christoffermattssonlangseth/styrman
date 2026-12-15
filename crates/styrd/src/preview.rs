//! Read-only phone access to an HTTP server on the Mac's loopback interface.

use super::{AppState, audit_as, authed_owner};
use axum::body::Body;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use std::collections::HashMap;
use std::error::Error;
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use styr_core::audit::{AuditEntry, AuditKind};
use tokio::net::TcpListener;
use tokio::sync::{OwnedSemaphorePermit, RwLock, Semaphore};

const MAX_PATH: usize = 4096;
const MAX_BODY: usize = 25 * 1024 * 1024;
const TOTAL_TIMEOUT: Duration = Duration::from_secs(20);
const RATE_WINDOW: Duration = Duration::from_secs(60);
const MAX_REQUESTS: u16 = 240;
const MAX_IN_FLIGHT: usize = 8;
const AUDIT_WINDOW: Duration = Duration::from_secs(300);
const PREVIEW_PORT: &str = "x-styr-preview-port";

type BoundPorts = Arc<Mutex<HashMap<u16, usize>>>;

#[derive(Default)]
pub(crate) struct Ports {
    bound: BoundPorts,
    // Keep an ephemeral bind from taking a port between the preview's check
    // and its connection attempt.
    binding: RwLock<()>,
}

pub(crate) struct PortGuard {
    port: u16,
    bound: BoundPorts,
}

impl Drop for PortGuard {
    fn drop(&mut self) {
        let mut bound = self.bound.lock().unwrap();
        let count = bound.get_mut(&self.port).unwrap();
        *count -= 1;
        if *count == 0 {
            bound.remove(&self.port);
        }
    }
}

impl Ports {
    pub(crate) fn protect(&self, port: u16) -> PortGuard {
        *self.bound.lock().unwrap().entry(port).or_default() += 1;
        PortGuard {
            port,
            bound: self.bound.clone(),
        }
    }

    fn contains(&self, port: u16) -> bool {
        self.bound.lock().unwrap().contains_key(&port)
    }

    pub(crate) async fn bind(&self, addr: SocketAddr) -> io::Result<(TcpListener, PortGuard)> {
        let _binding = self.binding.write().await;
        let listener = TcpListener::bind(addr).await?;
        let port = self.protect(listener.local_addr()?.port());
        Ok((listener, port))
    }
}

struct DeviceLimit {
    began: Instant,
    requests: u16,
    in_flight: Arc<Semaphore>,
    audited: HashMap<u16, Instant>,
}

#[derive(Default)]
pub(crate) struct Preview {
    pub(crate) ports: Ports,
    devices: Mutex<HashMap<String, DeviceLimit>>,
    client: OnceLock<reqwest::Result<reqwest::Client>>,
}

impl Preview {
    fn admit(&self, device: &str, port: u16) -> Option<(OwnedSemaphorePermit, bool)> {
        let mut devices = self.devices.lock().unwrap();
        let now = Instant::now();
        devices.retain(|_, d| {
            d.audited
                .retain(|_, last| now.duration_since(*last) < AUDIT_WINDOW);
            now.duration_since(d.began) < RATE_WINDOW
                || !d.audited.is_empty()
                || d.in_flight.available_permits() != MAX_IN_FLIGHT
        });
        let d = devices.entry(device.into()).or_insert_with(|| DeviceLimit {
            began: now,
            requests: 0,
            in_flight: Arc::new(Semaphore::new(MAX_IN_FLIGHT)),
            audited: HashMap::new(),
        });
        if now.duration_since(d.began) >= RATE_WINDOW {
            d.began = now;
            d.requests = 0;
        }
        if d.requests >= MAX_REQUESTS {
            return None;
        }
        let permit = d.in_flight.clone().try_acquire_owned().ok()?;
        d.requests += 1;
        let audit = match d.audited.entry(port) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(now);
                true
            }
            std::collections::hash_map::Entry::Occupied(_) => false,
        };
        Some((permit, audit))
    }

    fn client(&self) -> Result<&reqwest::Client, &reqwest::Error> {
        self.client
            .get_or_init(|| {
                reqwest::Client::builder()
                    .no_proxy()
                    .redirect(reqwest::redirect::Policy::none())
                    .http1_only()
                    .pool_max_idle_per_host(0)
                    .no_gzip()
                    .no_brotli()
                    .no_deflate()
                    .no_zstd()
                    .connect_timeout(Duration::from_secs(3))
                    .build()
            })
            .as_ref()
    }
}

#[derive(Deserialize)]
pub(super) struct Target {
    port: u16,
    path: String,
}

pub(super) async fn preview(
    State(st): State<AppState>,
    method: Method,
    headers: HeaderMap,
    target: Result<Query<Target>, QueryRejection>,
) -> Response {
    let (device, person) = match authed_owner(&st, &headers, "only the owner can preview ports") {
        Ok(actor) => actor,
        Err(response) => return response,
    };
    let target = match target {
        Ok(Query(target)) => target,
        Err(error) => return error.into_response(),
    };
    if target.port < 1024 {
        return (
            StatusCode::BAD_REQUEST,
            "preview requires a port of 1024 or higher",
        )
            .into_response();
    }
    if !valid_path(&target.path) {
        return (StatusCode::BAD_REQUEST, "invalid preview path").into_response();
    }

    let preview = &st.daemon.preview;
    if preview.ports.contains(target.port) {
        return blocked_port();
    }
    let Some((_permit, audit)) = preview.admit(&device, target.port) else {
        return (StatusCode::TOO_MANY_REQUESTS, "too many preview requests").into_response();
    };
    if audit {
        audit_as(
            &st.daemon,
            &device,
            person.as_ref(),
            AuditEntry::new(
                AuditKind::Preview,
                format!("previewed port {}", target.port),
            ),
        );
    }
    match tokio::time::timeout(TOTAL_TIMEOUT, fetch(preview, method, headers, &target)).await {
        Ok(response) => response,
        Err(_) => bad_gateway("preview request timed out"),
    }
}

fn valid_path(path: &str) -> bool {
    path.len() <= MAX_PATH
        && path.starts_with('/')
        && !path.starts_with("//")
        && !path
            .bytes()
            .any(|b| b.is_ascii_control() || matches!(b, b'\\' | b'#'))
}

fn blocked_port() -> Response {
    (StatusCode::FORBIDDEN, "preview cannot use a styrd listener").into_response()
}

fn bad_gateway(reason: impl Into<String>) -> Response {
    (StatusCode::BAD_GATEWAY, reason.into()).into_response()
}

fn connection_refused(err: &reqwest::Error) -> bool {
    let mut source = err.source();
    while let Some(cause) = source {
        if cause
            .downcast_ref::<io::Error>()
            .is_some_and(|e| e.kind() == io::ErrorKind::ConnectionRefused)
        {
            return err.is_connect();
        }
        source = cause.source();
    }
    false
}

async fn fetch(preview: &Preview, method: Method, headers: HeaderMap, target: &Target) -> Response {
    let Ok(client) = preview.client() else {
        return bad_gateway("could not initialize the preview client");
    };
    let Target { port, path } = target;
    let send = |host: &str| {
        let mut request = client
            .request(method.clone(), format!("http://{host}:{port}{path}"))
            .header(header::HOST, format!("localhost:{port}"))
            .header(header::ACCEPT_ENCODING, "identity");
        for name in [
            header::ACCEPT,
            header::ACCEPT_LANGUAGE,
            header::RANGE,
            header::IF_NONE_MATCH,
            header::IF_MODIFIED_SINCE,
        ] {
            for value in headers.get_all(&name) {
                request = request.header(&name, value);
            }
        }
        request.send()
    };
    let mut upstream = {
        let _binding = preview.ports.binding.read().await;
        if preview.ports.contains(*port) {
            return blocked_port();
        }
        let response = match send("127.0.0.1").await {
            Err(error) if connection_refused(&error) => send("[::1]").await,
            response => response,
        };
        match response {
            Ok(response) => response,
            Err(error) if connection_refused(&error) => {
                return bad_gateway(format!("nothing is listening on port {port}"));
            }
            Err(_) => return bad_gateway(format!("could not reach HTTP server on port {port}")),
        }
    };

    let mut response_headers = HeaderMap::new();
    for name in [
        header::CONTENT_TYPE,
        header::CONTENT_LENGTH,
        header::CACHE_CONTROL,
        header::ETAG,
        header::LAST_MODIFIED,
        header::CONTENT_RANGE,
        header::ACCEPT_RANGES,
    ] {
        for value in upstream.headers().get_all(&name) {
            response_headers.append(name.clone(), value.clone());
        }
    }
    let status = upstream.status();
    response_headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    if let Some(location) = upstream.headers().get(header::LOCATION) {
        let rewritten = status
            .is_redirection()
            .then(|| rewrite_location(upstream.url(), location, *port))
            .flatten();
        let value = match rewritten {
            Some((location, new_port)) => {
                if let Some(new_port) = new_port {
                    response_headers.insert(PREVIEW_PORT, new_port.into());
                }
                location
            }
            None => location.clone(),
        };
        response_headers.insert(header::LOCATION, value);
    }

    // Read incrementally and hold back the status until the full bounded body
    // is available, so crossing the limit can still return a 502.
    let mut body = Vec::new();
    if method != Method::HEAD {
        if upstream
            .content_length()
            .is_some_and(|n| n > MAX_BODY as u64)
        {
            return bad_gateway("preview response exceeds 25 MiB");
        }
        loop {
            match upstream.chunk().await {
                Ok(Some(chunk)) if chunk.len() <= MAX_BODY - body.len() => {
                    body.extend_from_slice(&chunk);
                }
                Ok(Some(_)) => return bad_gateway("preview response exceeds 25 MiB"),
                Ok(None) => break,
                Err(_) => return bad_gateway("could not read preview response"),
            }
        }
    }
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status;
    *response.headers_mut() = response_headers;
    response
}

fn rewrite_location(
    base: &reqwest::Url,
    value: &HeaderValue,
    port: u16,
) -> Option<(HeaderValue, Option<u16>)> {
    let url = base.join(value.to_str().ok()?).ok()?;
    if url.scheme() != "http"
        || !matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    let new_port = url.port_or_known_default()?;
    let mut path = String::new();
    if url.path().starts_with("//") {
        path.push_str("/.");
    }
    path.push_str(url.path());
    if let Some(query) = url.query() {
        path.push('?');
        path.push_str(query);
    }
    Some((path.parse().ok()?, (new_port != port).then_some(new_port)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_only_http_loopback_locations() {
        let base = reqwest::Url::parse("http://127.0.0.1:3000/dir/page").unwrap();
        for (original, path, port) in [
            ("../home?mode=1", "/home?mode=1", None),
            ("http://localhost:3000/home", "/home", None),
            ("http://127.0.0.1:3001/home", "/home", Some(3001)),
            ("http://[::1]:3000/home", "/home", None),
        ] {
            let (location, new_port) = rewrite_location(&base, &original.parse().unwrap(), 3000)
                .expect("loopback redirect");
            assert_eq!(location, path);
            assert_eq!(new_port, port);
            assert!(valid_path(path));
        }
        for external in ["//example.test/home", "https://localhost:3000/home"] {
            assert!(rewrite_location(&base, &external.parse().unwrap(), 3000).is_none());
        }
    }

    #[test]
    fn limits_each_device_and_audits_each_port_once_per_window() {
        let preview = Preview::default();
        let (first, audit) = preview.admit("phone", 3000).unwrap();
        assert!(audit);
        let mut active = vec![first];
        for _ in 1..MAX_IN_FLIGHT {
            let (permit, audit) = preview.admit("phone", 3000).unwrap();
            assert!(!audit);
            active.push(permit);
        }
        assert!(preview.admit("phone", 3000).is_none());
        assert!(preview.admit("other-phone", 3000).unwrap().1);
        drop(active);
        for _ in MAX_IN_FLIGHT as u16..MAX_REQUESTS {
            assert!(!preview.admit("phone", 3000).unwrap().1);
        }
        assert!(preview.admit("phone", 3001).is_none());
        let earlier = Instant::now() - AUDIT_WINDOW;
        {
            let mut devices = preview.devices.lock().unwrap();
            let phone = devices.get_mut("phone").unwrap();
            phone.began = earlier;
            *phone.audited.get_mut(&3000).unwrap() = earlier;
        }
        assert!(preview.admit("phone", 3000).unwrap().1);
        assert!(preview.admit("phone", 3001).unwrap().1);
    }
}
