//! The app API's routes (docs/apps.md): `POST /v1/app/pair`, `GET /v1/app/ws`,
//! `GET /v1/app/file/{session}/{file}`, `POST /v1/app/upload`. App tokens only:
//! phone tokens are refused here, and app tokens everywhere else.

use super::{AppState, bearer, error};
use crate::daemon::apps::{AppAction, AppPairError, AppToken, app_launch, app_session_of, translate};
use crate::daemon::{BusMsg, Daemon, PhoneDisconnect};
use crate::uploads::AppUploadsFull;
use axum::Json;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{DefaultBodyLimit, FromRequest, Query, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use styr_core::app_api::{
    APP_API, APP_FEATURES, AppAttachment, AppClientMsg, AppDecision, AppPairRequest, AppServerMsg,
};
use styr_core::audit::AuditKind;
use styr_core::ids::{RequestId, SessionId};
use tokio::sync::broadcast;

/// Attachments per message.
const MAX_ATTACHMENTS: usize = 10;
/// History sent per page while subscribing.
const PAGE: u32 = 200;

pub(super) async fn pair(State(st): State<AppState>, Json(req): Json<AppPairRequest>) -> Response {
    let brake = &st.daemon.app_limits.pairings;
    if brake.blocked() {
        return error(
            StatusCode::TOO_MANY_REQUESTS,
            "too many failed pairings; try again in a minute",
        );
    }
    let daemon = st.daemon.clone();
    let paired = blocking(move || daemon.pair_app(&req)).await;
    match paired.unwrap_or_else(|e| Err(AppPairError::Internal(e))) {
        Ok(paired) => Json(paired).into_response(),
        Err(AppPairError::Code) => {
            brake.failed();
            error(StatusCode::FORBIDDEN, "that code is wrong, used or expired")
        }
        Err(AppPairError::Verifier) => {
            brake.failed();
            error(
                StatusCode::FORBIDDEN,
                "the verifier doesn't match; start pairing again",
            )
        }
        Err(AppPairError::Dir(message)) => error(StatusCode::BAD_REQUEST, &message),
        Err(AppPairError::Internal(message)) => {
            error(StatusCode::INTERNAL_SERVER_ERROR, &message)
        }
    }
}

/// Run `work` (database, files, git) off the async workers.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| format!("internal error: {e}"))
}

/// The app behind the request's token, within its request budget. A valid token is
/// never refused for someone else's wrong ones.
#[allow(clippy::result_large_err)] // the Err is the ready response, used once
fn authed_app(st: &AppState, headers: &HeaderMap) -> Result<AppToken, Response> {
    let limits = &st.daemon.app_limits;
    let Some(token) = bearer(headers).and_then(|t| st.daemon.authenticate_app(t)) else {
        if limits.logins.blocked() {
            return Err(error(
                StatusCode::TOO_MANY_REQUESTS,
                "too many failed logins; try again in a minute",
            ));
        }
        limits.logins.failed();
        return Err(error(StatusCode::UNAUTHORIZED, "missing or invalid app token"));
    };
    if !limits.allow_request(&token.id) {
        return Err(error(
            StatusCode::TOO_MANY_REQUESTS,
            "too many requests; slow down",
        ));
    }
    Ok(token)
}

fn forbidden(denied: &crate::policy::Denied) -> Response {
    error(StatusCode::FORBIDDEN, &format!("Not allowed: {denied}."))
}

/// Returns once app token `id` may have lost its access: revoked, or everyone's
/// rights changed (then the app connects again under the new ones).
async fn cut_off(disconnect: &mut broadcast::Receiver<PhoneDisconnect>, id: &str) {
    while matches!(disconnect.recv().await, Ok(PhoneDisconnect::Device(other)) if other != id) {}
}

/// An image or PDF an agent showed in a session the app may read.
pub(super) async fn file(
    State(st): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path((session, file)): axum::extract::Path<(String, String)>,
) -> Response {
    let token = match authed_app(&st, &headers) {
        Ok(t) => t,
        Err(r) => return r,
    };
    let _place = st.daemon.app_limits.transfer(&token.id).await;
    let d = st.daemon.clone();
    let read = blocking(move || {
        let session = SessionId::from(session.as_str());
        // After the wait for a place: the token may be gone by now.
        d.authorize_app(&token, AppAction::Read, Some(&session))?;
        let found = d.shown_picture(&session, &file).ok();
        if found.is_some() {
            d.audit(
                token
                    .audit(AuditKind::AppRead, &format!("fetched {file}"))
                    .session(session.to_string()),
            );
        }
        Ok::<_, crate::policy::Denied>(found)
    })
    .await;
    match read {
        Ok(Ok(Some((bytes, mime)))) => (
            [
                (header::CONTENT_TYPE, mime),
                (header::CACHE_CONTROL, "private, max-age=31536000, immutable"),
            ],
            bytes,
        )
            .into_response(),
        Ok(Ok(None)) => error(StatusCode::NOT_FOUND, "no such file"),
        Ok(Err(denied)) => forbidden(&denied),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, &e),
    }
}

#[derive(serde::Deserialize)]
pub(super) struct UploadQuery {
    name: String,
}

/// A file for a later `start` or `send` (`attachments: [{upload}]`): saved under
/// Styrman's data folder, never in the repository.
pub(super) async fn upload(
    State(st): State<AppState>,
    Query(q): Query<UploadQuery>,
    mut request: Request,
) -> Response {
    // Listen for revocations before checking the token.
    let mut disconnect = st.daemon.phone_disconnect.subscribe();
    let token = match authed_app(&st, request.headers()) {
        Ok(t) => t,
        Err(r) => return r,
    };
    if let Err(denied) = st.daemon.authorize_app(&token, AppAction::Upload, None) {
        return forbidden(&denied);
    }
    DefaultBodyLimit::max(crate::uploads::max_bytes(&q.name)).apply(&mut request);
    let received = async {
        let place = st.daemon.app_limits.transfer(&token.id).await;
        let body = axum::body::Bytes::from_request(request, &st).await;
        body.map(|body| (place, body))
    };
    let (_place, body) = tokio::select! {
        biased;
        _ = cut_off(&mut disconnect, &token.id) => {
            return error(StatusCode::FORBIDDEN, "this app's access changed");
        }
        received = received => match received {
            Ok(received) => received,
            Err(r) => return r.into_response(),
        },
    };
    let d = st.daemon.clone();
    let saved = blocking(move || {
        // The body may have taken a while: check again before anything is written.
        if let Err(denied) = d.authorize_app(&token, AppAction::Upload, None) {
            return Err(forbidden(&denied));
        }
        let path = d.save_app_upload(&token.id, &q.name, &body).map_err(|e| {
            let status = if e.is::<AppUploadsFull>() {
                StatusCode::INSUFFICIENT_STORAGE
            } else {
                StatusCode::BAD_REQUEST
            };
            error(status, &format!("{e:#}"))
        })?;
        let upload = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        d.audit(token.audit(
            AuditKind::AppRead,
            &format!("uploaded {upload} ({} bytes)", body.len()),
        ));
        Ok(upload)
    })
    .await;
    match saved {
        Ok(Ok(upload)) => Json(serde_json::json!({"upload": upload})).into_response(),
        Ok(Err(response)) => response,
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, &e),
    }
}

pub(super) async fn ws(
    State(st): State<AppState>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    // Listen for revocations before checking the token.
    let disconnect = st.daemon.phone_disconnect.subscribe();
    let token = match authed_app(&st, &headers) {
        Ok(t) => t,
        Err(r) => return r,
    };
    upgrade
        .max_message_size(16 << 20)
        .on_upgrade(move |socket| async move {
            let _socket = st.daemon.health.websockets.enter();
            tracing::info!(app = token.app.name, id = %token.id, "app connected");
            AppConn::new(st.daemon.clone(), token.clone())
                .run(socket, disconnect)
                .await;
            tracing::info!(app = token.app.name, id = %token.id, "app disconnected");
        })
}

/// The socket failed: the connection is over.
struct Gone;

struct AppConn {
    daemon: Arc<Daemon>,
    token: AppToken,
    /// Subscribed sessions → the last seq sent.
    subs: HashMap<SessionId, u64>,
    /// `list` is audited once per connection: apps ask again and again.
    listed: bool,
}

impl AppConn {
    fn new(daemon: Arc<Daemon>, token: AppToken) -> Self {
        Self {
            daemon,
            token,
            subs: HashMap::new(),
            listed: false,
        }
    }

    async fn run(
        self,
        mut socket: WebSocket,
        mut disconnect: broadcast::Receiver<PhoneDisconnect>,
    ) {
        let id = self.token.id.clone();
        // A revocation interrupts anything: a replay to a slow reader, a send that
        // waits, a handler that hasn't answered.
        tokio::select! {
            biased;
            _ = cut_off(&mut disconnect, &id) => {}
            _ = self.serve(&mut socket) => {}
        }
        let _ = tokio::time::timeout(Duration::from_secs(1), socket.send(Message::Close(None))).await;
    }

    async fn serve(mut self, socket: &mut WebSocket) -> Result<(), Gone> {
        // Subscribe before reading any state so nothing falls between history and stream.
        let mut bus = self.daemon.subscribe();
        loop {
            tokio::select! {
                m = socket.recv() => match m {
                    Some(Ok(Message::Text(text))) => self.on_text(socket, text.as_str()).await?,
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return Ok(()),
                    Some(Ok(_)) => {}
                },
                b = bus.recv() => match b {
                    Ok(BusMsg::Event(ev)) => self.on_event(socket, &ev).await?,
                    Ok(BusMsg::SessionChanged(change)) if self.subs.contains_key(&change.id) => {
                        if self.still_reads(socket, &change.id).await?
                            && let Ok(Some(s)) = self.daemon.summary(&change.id)
                        {
                            let session = app_session_of(&s);
                            send(socket, &AppServerMsg::Session { session }).await?;
                        }
                    }
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        self.daemon.health.bus_lagged();
                        let subs: Vec<_> = self.subs.iter().map(|(s, n)| (s.clone(), *n)).collect();
                        for (session, last) in subs {
                            self.replay(socket, &session, last).await?;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => return Ok(()),
                },
            }
        }
    }

    /// Whether the app may still read subscribed `session`. If not (it moved out of the
    /// folder, stopped being shared, …) the subscription ends and the app is told.
    async fn still_reads(
        &mut self,
        socket: &mut WebSocket,
        session: &SessionId,
    ) -> Result<bool, Gone> {
        match self
            .daemon
            .app_allowed(&self.token, AppAction::Read, Some(session))
        {
            Ok(()) => Ok(true),
            Err(denied) => {
                self.unsubscribe(socket, session, &denied).await?;
                Ok(false)
            }
        }
    }

    async fn unsubscribe(
        &mut self,
        socket: &mut WebSocket,
        session: &SessionId,
        denied: &crate::policy::Denied,
    ) -> Result<(), Gone> {
        self.subs.remove(session);
        let ended = AppServerMsg::Unsubscribed {
            session: session.clone(),
            message: format!("Not allowed: {denied}."),
        };
        send(socket, &ended).await
    }

    async fn on_event(
        &mut self,
        socket: &mut WebSocket,
        ev: &styr_core::Event,
    ) -> Result<(), Gone> {
        let Some(&last) = self.subs.get(&ev.session) else {
            return Ok(());
        };
        if ev.seq <= last {
            return Ok(());
        }
        if ev.seq != last + 1 {
            // The store commits seqs before writers broadcast: fill the gap.
            self.replay(socket, &ev.session, last).await?;
            return Ok(());
        }
        if !self.still_reads(socket, &ev.session).await? {
            return Ok(());
        }
        self.subs.insert(ev.session.clone(), ev.seq);
        match translate(ev) {
            Some(event) => send(socket, &AppServerMsg::Event { event }).await,
            None => Ok(()),
        }
    }

    /// Send the events of `session` after `after`, a page at a time, with the right to
    /// read it checked for each page. Returns whether it is subscribed afterwards.
    async fn replay(
        &mut self,
        socket: &mut WebSocket,
        session: &SessionId,
        mut after: u64,
    ) -> Result<bool, Gone> {
        self.subs.insert(session.clone(), after);
        loop {
            let (d, t, s) = (self.daemon.clone(), self.token.clone(), session.clone());
            let page = blocking(move || {
                d.app_allowed(&t, AppAction::Read, Some(&s))?;
                let events = d.events(&s, after, PAGE).unwrap_or_default();
                let last = events.iter().map(|ev| ev.seq).max().unwrap_or(after);
                let more = events.len() == PAGE as usize;
                let events: Vec<_> = events.iter().filter_map(translate).collect();
                Ok::<_, crate::policy::Denied>((events, last.max(after), more))
            })
            .await
            .unwrap_or_else(|e| Err(crate::policy::Denied::new(e)));
            let (events, last, more) = match page {
                Ok(page) => page,
                Err(denied) => {
                    self.unsubscribe(socket, session, &denied).await?;
                    return Ok(false);
                }
            };
            for event in events {
                send(socket, &AppServerMsg::Event { event }).await?;
            }
            after = last;
            self.subs.insert(session.clone(), after);
            if !more {
                return Ok(true);
            }
        }
    }

    async fn on_text(&mut self, socket: &mut WebSocket, text: &str) -> Result<(), Gone> {
        if !self.daemon.app_limits.allow_message(&self.token.id) {
            let slow = AppServerMsg::error("rate_limited", "too many messages; slow down", None);
            return send(socket, &slow).await;
        }
        let msg = match serde_json::from_str::<AppClientMsg>(text) {
            Ok(msg) => msg,
            Err(e) => {
                let bad = AppServerMsg::error("bad_request", format!("bad message: {e}"), None);
                return send(socket, &bad).await;
            }
        };
        match msg {
            AppClientMsg::Hello { api } => {
                let t = &self.token;
                let hello = if api < 1 {
                    AppServerMsg::error(
                        "unsupported_api",
                        format!("this Mac speaks app API {APP_API}"),
                        None,
                    )
                } else {
                    AppServerMsg::Hello {
                        api: APP_API,
                        features: APP_FEATURES.iter().map(|f| f.to_string()).collect(),
                        app: t.app.name.into(),
                        dir: t.dir.to_string_lossy().into_owned(),
                        agents: t.agents.clone(),
                        host: Daemon::host_name(),
                    }
                };
                send(socket, &hello).await
            }
            AppClientMsg::Subscribe { session, after_seq } => {
                let (d, t, s) = (self.daemon.clone(), self.token.clone(), session.clone());
                let allowed = blocking(move || {
                    d.authorize_app(&t, AppAction::Read, Some(&s))?;
                    d.audit(
                        t.audit(AuditKind::AppRead, "subscribed")
                            .session(s.to_string()),
                    );
                    Ok::<_, crate::policy::Denied>(())
                })
                .await
                .unwrap_or_else(|e| Err(crate::policy::Denied::new(e)));
                if let Err(denied) = allowed {
                    return send(socket, &refused(&denied, None)).await;
                }
                if self.replay(socket, &session, after_seq.unwrap_or(0)).await? {
                    let last_seq = self.subs.get(&session).copied().unwrap_or_default();
                    send(socket, &AppServerMsg::Subscribed { session, last_seq }).await?;
                }
                Ok(())
            }
            AppClientMsg::Unsubscribe { session } => {
                self.subs.remove(&session);
                Ok(())
            }
            msg => {
                if matches!(msg, AppClientMsg::List) && !std::mem::replace(&mut self.listed, true) {
                    self.daemon
                        .audit(self.token.audit(AuditKind::AppRead, "listed sessions"));
                }
                // A task of its own: once it acts it also finishes (and its audit entry
                // with it), even if the socket is cut meanwhile.
                let done = tokio::spawn(act(self.daemon.clone(), self.token.clone(), msg));
                let replies = done
                    .await
                    .unwrap_or_else(|e| vec![AppServerMsg::error("failed", e.to_string(), None)]);
                for reply in &replies {
                    send(socket, reply).await?;
                }
                Ok(())
            }
        }
    }
}

async fn send(socket: &mut WebSocket, msg: &AppServerMsg) -> Result<(), Gone> {
    let Ok(text) = serde_json::to_string(msg) else {
        return Ok(());
    };
    socket
        .send(Message::Text(text.into()))
        .await
        .map_err(|_| Gone)
}

fn refused(denied: &crate::policy::Denied, id: Option<String>) -> AppServerMsg {
    AppServerMsg::error("denied", format!("Not allowed: {denied}."), id)
}

/// An `attach` or upload that failed, as the app sees it.
fn attach_error(e: &anyhow::Error, id: Option<String>) -> AppServerMsg {
    let code = if e.is::<AppUploadsFull>() {
        "storage_full"
    } else {
        "bad_request"
    };
    AppServerMsg::error(code, format!("{e:#}"), id)
}

/// Do what `msg` asks and return the replies.
async fn act(d: Arc<Daemon>, t: AppToken, msg: AppClientMsg) -> Vec<AppServerMsg> {
    if let AppClientMsg::Answer {
        request,
        decision,
        note,
        answers,
        session,
        id,
    } = msg
    {
        return answer(d, t, request, decision, note, answers, session, id).await;
    }
    match blocking(move || act_now(&d, &t, msg)).await {
        Ok(reply) => reply.into_iter().collect(),
        Err(e) => vec![AppServerMsg::error("failed", e, None)],
    }
}

/// `list`, `start`, `send` and `stop`, on a blocking thread.
fn act_now(d: &Arc<Daemon>, t: &AppToken, msg: AppClientMsg) -> Option<AppServerMsg> {
    Some(match msg {
        AppClientMsg::List => AppServerMsg::Sessions {
            sessions: d.app_sessions(t),
        },
        AppClientMsg::Start {
            agent,
            prompt,
            attachments,
            id,
        } => {
            if let Err(denied) = d.authorize_app(t, AppAction::Start(agent), None) {
                return Some(refused(&denied, id));
            }
            if !d.app_limits.allow_start(&t.id) {
                return Some(AppServerMsg::error(
                    "rate_limited",
                    "too many new sessions; try again in a few minutes",
                    id,
                ));
            }
            let prompt = match attach(d, t, prompt, attachments) {
                Ok(p) => p,
                Err(e) => return Some(attach_error(&e, id)),
            };
            d.audit(t.audit(
                AuditKind::StartSession,
                &format!("{} in {}", agent.as_str(), t.dir.display()),
            ));
            match d.submit_usage_session(app_launch(t, agent, prompt), false, false) {
                Ok(Ok(session)) => AppServerMsg::Started { session, id },
                Ok(Err(queued)) => AppServerMsg::Queued {
                    message: queued.reason,
                    id,
                },
                Err(e) => AppServerMsg::error("failed", format!("{e:#}"), id),
            }
        }
        AppClientMsg::Send {
            session,
            text,
            attachments,
            id,
        } => {
            if let Err(denied) = d.authorize_app(t, AppAction::Send, Some(&session)) {
                return Some(refused(&denied, id));
            }
            let text = match attach(d, t, text, attachments).and_then(|text| shorten(d, t, text)) {
                Ok(p) => p,
                Err(e) => return Some(attach_error(&e, id)),
            };
            d.audit(
                t.audit(AuditKind::Prompt, &text)
                    .session(session.to_string()),
            );
            match d.send_prompt(&session, &text, t.device().into(), None) {
                Ok(delivery) => AppServerMsg::Sent {
                    session,
                    queued: !matches!(delivery, crate::prompts::Delivery::Delivered),
                    id,
                },
                Err(e) => AppServerMsg::error("failed", format!("{e:#}"), id),
            }
        }
        AppClientMsg::Stop { session } => {
            if let Err(denied) = d.authorize_app(t, AppAction::Stop, Some(&session)) {
                return Some(refused(&denied, None));
            }
            d.audit(
                t.audit(AuditKind::Prompt, "interrupt")
                    .session(session.to_string()),
            );
            match d.interrupt(&session) {
                Ok(()) => AppServerMsg::Stopped { session },
                Err(e) => AppServerMsg::error("failed", format!("{e:#}"), None),
            }
        }
        // Handled by the connection (or `answer`).
        AppClientMsg::Hello { .. }
        | AppClientMsg::Subscribe { .. }
        | AppClientMsg::Unsubscribe { .. }
        | AppClientMsg::Answer { .. } => return None,
    })
}

#[allow(clippy::too_many_arguments)] // the fields of one message
async fn answer(
    d: Arc<Daemon>,
    t: AppToken,
    request: RequestId,
    decision: AppDecision,
    note: Option<String>,
    answers: Option<serde_json::Map<String, serde_json::Value>>,
    session: Option<SessionId>,
    id: Option<String>,
) -> Vec<AppServerMsg> {
    let checked = {
        let (d, t, request, id) = (d.clone(), t.clone(), request.clone(), id.clone());
        blocking(move || {
            let Some(session) = session.or_else(|| d.app_request_session(&t, &request)) else {
                return Err(AppServerMsg::error(
                    "not_found",
                    "no such open request in this app's folder",
                    id,
                ));
            };
            d.authorize_app(&t, AppAction::Read, Some(&session))
                .map_err(|denied| refused(&denied, id.clone()))?;
            let (option, question) = d
                .app_answer_option(&session, &request, decision, answers.as_ref())
                .map_err(|e| AppServerMsg::error("bad_request", format!("{e:#}"), id.clone()))?;
            // The request's own rules: its tool, its workspace, who may approve there.
            d.authorize_app(&t, AppAction::Answer(&request), Some(&session))
                .map_err(|denied| refused(&denied, id))?;
            Ok((session, option, question))
        })
        .await
    };
    let (session, option, question) = match checked {
        Ok(Ok(checked)) => checked,
        Ok(Err(reply)) => return vec![reply],
        Err(e) => return vec![AppServerMsg::error("failed", e, id)],
    };
    let kind = match (question, decision) {
        (true, _) => AuditKind::Answer,
        (false, AppDecision::Allow) => AuditKind::Approve,
        (false, AppDecision::Deny) => AuditKind::Deny,
    };
    let audit = t
        .audit(kind, &format!("{option} ({request})"))
        .session(session.to_string());
    let result = d
        .answer_permission_with_audit(&session, &request, &option, t.device().into(), Some(audit))
        .await;
    if let Err(message) = result {
        return vec![AppServerMsg::error("failed", message, id)];
    }
    let mut out = vec![AppServerMsg::Answered {
        request,
        id: id.clone(),
    }];
    // A deny's note goes to the agent as the next message.
    if decision == AppDecision::Deny
        && let Some(note) = note.filter(|n| !n.trim().is_empty())
    {
        let send = AppClientMsg::Send {
            session,
            text: note,
            attachments: vec![],
            id: id.clone(),
        };
        match blocking(move || act_now(&d, &t, send)).await {
            Ok(reply) => out.extend(reply.filter(|r| matches!(r, AppServerMsg::Error { .. }))),
            Err(e) => out.push(AppServerMsg::error("failed", e, id)),
        }
    }
    out
}

/// A message too long to type goes as a file the agent reads, like the phone's, but
/// saved among the app's own uploads so it counts toward its quota.
fn shorten(d: &Daemon, t: &AppToken, text: String) -> anyhow::Result<String> {
    if text.chars().count() <= crate::prompts::MAX_PROMPT_CHARS {
        return Ok(text);
    }
    let path = d.save_app_upload(&t.id, "message.md", text.as_bytes())?;
    Ok(crate::prompts::long_prompt_pointer(&path))
}

/// `text` with the paths of its attachments (saved under Styrman's data folder)
/// listed after it, as the phone does.
fn attach(
    d: &Daemon,
    t: &AppToken,
    text: String,
    attachments: Vec<AppAttachment>,
) -> anyhow::Result<String> {
    anyhow::ensure!(
        attachments.len() <= MAX_ATTACHMENTS,
        "at most {MAX_ATTACHMENTS} attachments"
    );
    let mut paths = vec![];
    for a in attachments {
        let path = match (a.upload, a.data) {
            (Some(upload), None) => d.app_upload(&t.id, &upload)?,
            (None, Some(data)) => {
                let name = a.name.unwrap_or_else(|| "file".into());
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(data.trim())
                    .map_err(|e| anyhow::anyhow!("an attachment isn't base64: {e}"))?;
                anyhow::ensure!(
                    bytes.len() <= crate::uploads::max_bytes(&name),
                    "{name} is too large"
                );
                d.save_app_upload(&t.id, &name, &bytes)?
            }
            _ => anyhow::bail!("an attachment needs either upload or name and data"),
        };
        paths.push(path);
    }
    if paths.is_empty() {
        return Ok(text);
    }
    let mut text = text;
    text.push_str("\n\nAttached files:");
    for p in paths {
        text.push_str(&format!("\n- {}", p.display()));
    }
    Ok(text)
}
