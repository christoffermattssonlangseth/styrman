//! The app API's routes (docs/apps.md): `POST /v1/app/pair`, `GET /v1/app/ws`,
//! `GET /v1/app/file/{session}/{file}`, `POST /v1/app/upload`. App tokens only:
//! phone tokens are refused here, and app tokens everywhere else.

use super::{AppState, bearer, error};
use crate::daemon::apps::{AppAction, AppPairError, AppToken, Bucket, app_launch, app_session_of, translate};
use crate::daemon::{BusMsg, Daemon, PhoneDisconnect};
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
use styr_core::ids::SessionId;
use tokio::sync::broadcast;

/// Attachments per message.
const MAX_ATTACHMENTS: usize = 10;
/// History sent per page while subscribing.
const PAGE: u32 = 500;

pub(super) async fn pair(State(st): State<AppState>, Json(req): Json<AppPairRequest>) -> Response {
    if st.daemon.auth_throttle.blocked() {
        return error(
            StatusCode::TOO_MANY_REQUESTS,
            "too many failed logins; try again in a minute",
        );
    }
    match st.daemon.pair_app(&req) {
        Ok(paired) => Json(paired).into_response(),
        Err(AppPairError::Code) => {
            st.daemon.auth_throttle.failed();
            error(StatusCode::FORBIDDEN, "that code is wrong, used or expired")
        }
        Err(AppPairError::Verifier) => {
            st.daemon.auth_throttle.failed();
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

#[allow(clippy::result_large_err)] // the Err is the ready response, used once
fn authed_app(st: &AppState, headers: &HeaderMap) -> Result<AppToken, Response> {
    if st.daemon.auth_throttle.blocked() {
        return Err(error(
            StatusCode::TOO_MANY_REQUESTS,
            "too many failed logins; try again in a minute",
        ));
    }
    match bearer(headers).and_then(|t| st.daemon.authenticate_app(t)) {
        Some(token) => Ok(token),
        None => {
            st.daemon.auth_throttle.failed();
            Err(error(StatusCode::UNAUTHORIZED, "missing or invalid app token"))
        }
    }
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
    let session = SessionId::from(session.as_str());
    if let Err(denied) = st
        .daemon
        .authorize_app(&token, AppAction::Read, Some(&session), None)
    {
        return error(StatusCode::FORBIDDEN, &format!("Not allowed: {denied}."));
    }
    match st.daemon.shown_file(&session, &file) {
        Ok((bytes, mime)) if mime.starts_with("image/") || mime == "application/pdf" => (
            [
                (header::CONTENT_TYPE, mime),
                (header::CACHE_CONTROL, "private, max-age=31536000, immutable"),
            ],
            bytes,
        )
            .into_response(),
        _ => error(StatusCode::NOT_FOUND, "no such file"),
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
    let token = match authed_app(&st, request.headers()) {
        Ok(t) => t,
        Err(r) => return r,
    };
    DefaultBodyLimit::max(crate::uploads::max_bytes(&q.name)).apply(&mut request);
    let body = match axum::body::Bytes::from_request(request, &st).await {
        Ok(body) => body,
        Err(r) => return r.into_response(),
    };
    match st.daemon.save_app_upload(&token.id, &q.name, &body) {
        Ok(path) => {
            let upload = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            Json(serde_json::json!({"upload": upload})).into_response()
        }
        Err(e) => error(StatusCode::BAD_REQUEST, &format!("{e:#}")),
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
            tracing::info!(app = token.app.name, id = %token.id, "app connected");
            AppConn::new(st.daemon.clone(), token.clone())
                .run(socket, disconnect)
                .await;
            tracing::info!(app = token.app.name, id = %token.id, "app disconnected");
        })
}

struct AppConn {
    daemon: Arc<Daemon>,
    token: AppToken,
    /// Subscribed sessions → the last seq sent.
    subs: HashMap<SessionId, u64>,
    bucket: Bucket,
}

impl AppConn {
    fn new(daemon: Arc<Daemon>, token: AppToken) -> Self {
        Self {
            daemon,
            token,
            subs: HashMap::new(),
            bucket: Bucket::new(),
        }
    }

    async fn run(
        mut self,
        mut socket: WebSocket,
        mut disconnect: broadcast::Receiver<PhoneDisconnect>,
    ) {
        // Subscribe before reading any state so nothing falls between history and stream.
        let mut bus = self.daemon.subscribe();
        loop {
            let out = tokio::select! {
                m = socket.recv() => match m {
                    Some(Ok(Message::Text(text))) => self.on_text(text.as_str()).await,
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    Some(Ok(_)) => vec![],
                },
                b = bus.recv() => match b {
                    Ok(BusMsg::Event(ev)) => self.on_event(&ev),
                    Ok(BusMsg::SessionChanged(change)) if self.subs.contains_key(&change.id) => {
                        match self.daemon.summary(&change.id) {
                            Ok(Some(s)) => vec![AppServerMsg::Session { session: app_session_of(&s) }],
                            _ => vec![],
                        }
                    }
                    Ok(_) => vec![],
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        let sessions: Vec<_> = self.subs.keys().cloned().collect();
                        sessions.iter().flat_map(|s| self.backfill(s)).collect()
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                },
                d = disconnect.recv() => match d {
                    Ok(PhoneDisconnect::Device(id)) if id == self.token.id => break,
                    Ok(PhoneDisconnect::All) => break,
                    Ok(PhoneDisconnect::Device(_)) => vec![],
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        if self.daemon.app_token_active(&self.token.id).is_none() {
                            break;
                        }
                        vec![]
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                },
            };
            for msg in out {
                let Ok(text) = serde_json::to_string(&msg) else {
                    continue;
                };
                if socket.send(Message::Text(text.into())).await.is_err() {
                    return;
                }
            }
        }
        let _ = tokio::time::timeout(Duration::from_secs(1), socket.send(Message::Close(None))).await;
    }

    fn on_event(&mut self, ev: &styr_core::Event) -> Vec<AppServerMsg> {
        let Some(&last) = self.subs.get(&ev.session) else {
            return vec![];
        };
        if ev.seq <= last {
            return vec![];
        }
        if ev.seq != last + 1 {
            // The store commits seqs before writers broadcast: fill the gap.
            return self.backfill(&ev.session);
        }
        self.subs.insert(ev.session.clone(), ev.seq);
        translate(ev)
            .map(|event| AppServerMsg::Event { event })
            .into_iter()
            .collect()
    }

    /// Events after the last one sent, from the store.
    fn backfill(&mut self, session: &SessionId) -> Vec<AppServerMsg> {
        let Some(&from) = self.subs.get(session) else {
            return vec![];
        };
        let (out, last) = self.history(session, from);
        self.subs.insert(session.clone(), last);
        out
    }

    fn history(&self, session: &SessionId, mut after: u64) -> (Vec<AppServerMsg>, u64) {
        let mut out = vec![];
        loop {
            let Ok(events) = self.daemon.events(session, after, PAGE) else {
                break;
            };
            let n = events.len();
            for ev in &events {
                after = after.max(ev.seq);
                if let Some(event) = translate(ev) {
                    out.push(AppServerMsg::Event { event });
                }
            }
            if n < PAGE as usize {
                break;
            }
        }
        (out, after)
    }

    async fn on_text(&mut self, text: &str) -> Vec<AppServerMsg> {
        if !self.bucket.take() {
            return vec![AppServerMsg::error(
                "rate_limited",
                "too many messages; slow down",
                None,
            )];
        }
        match serde_json::from_str::<AppClientMsg>(text) {
            Ok(msg) => self.on_msg(msg).await,
            Err(e) => vec![AppServerMsg::error(
                "bad_request",
                format!("bad message: {e}"),
                None,
            )],
        }
    }

    fn denied(denied: &crate::policy::Denied, id: Option<String>) -> Vec<AppServerMsg> {
        vec![AppServerMsg::error(
            "denied",
            format!("Not allowed: {denied}."),
            id,
        )]
    }

    async fn on_msg(&mut self, msg: AppClientMsg) -> Vec<AppServerMsg> {
        let t = self.token.clone();
        let d = self.daemon.clone();
        match msg {
            AppClientMsg::Hello { api } => {
                if api < 1 {
                    return vec![AppServerMsg::error(
                        "unsupported_api",
                        format!("this Mac speaks app API {APP_API}"),
                        None,
                    )];
                }
                vec![AppServerMsg::Hello {
                    api: APP_API,
                    features: APP_FEATURES.iter().map(|f| f.to_string()).collect(),
                    app: t.app.name.into(),
                    dir: t.dir.to_string_lossy().into_owned(),
                    agents: t.agents.clone(),
                    host: Daemon::host_name(),
                }]
            }
            AppClientMsg::List => vec![AppServerMsg::Sessions {
                sessions: d.app_sessions(&t),
            }],
            AppClientMsg::Subscribe { session, after_seq } => {
                if let Err(denied) = d.authorize_app(&t, AppAction::Read, Some(&session), None) {
                    return Self::denied(&denied, None);
                }
                let (mut out, last) = self.history(&session, after_seq.unwrap_or(0));
                self.subs.insert(session.clone(), last);
                out.push(AppServerMsg::Subscribed {
                    session,
                    last_seq: last,
                });
                out
            }
            AppClientMsg::Unsubscribe { session } => {
                self.subs.remove(&session);
                vec![]
            }
            AppClientMsg::Start {
                agent,
                prompt,
                attachments,
                id,
            } => {
                if let Err(denied) = d.authorize_app(&t, AppAction::Start, None, Some(agent)) {
                    return Self::denied(&denied, id);
                }
                if !d.app_limits.allow_start(&t.id) {
                    return vec![AppServerMsg::error(
                        "rate_limited",
                        "too many new sessions; try again in a few minutes",
                        id,
                    )];
                }
                let prompt = match attach(&d, &t, prompt, attachments) {
                    Ok(p) => p,
                    Err(e) => return vec![AppServerMsg::error("bad_request", format!("{e:#}"), id)],
                };
                d.audit(t.audit(
                    AuditKind::StartSession,
                    &format!("{} in {}", agent.as_str(), t.dir.display()),
                ));
                let launch = app_launch(&t, agent, prompt);
                let started = {
                    let d = d.clone();
                    tokio::task::spawn_blocking(move || d.submit_usage_session(launch, false, false))
                        .await
                };
                match started {
                    Ok(Ok(Ok(session))) => vec![AppServerMsg::Started { session, id }],
                    Ok(Ok(Err(queued))) => vec![AppServerMsg::Queued {
                        message: queued.reason,
                        id,
                    }],
                    Ok(Err(e)) => vec![AppServerMsg::error("failed", format!("{e:#}"), id)],
                    Err(e) => vec![AppServerMsg::error("failed", e.to_string(), id)],
                }
            }
            AppClientMsg::Send {
                session,
                text,
                attachments,
                id,
            } => {
                if let Err(denied) = d.authorize_app(&t, AppAction::Prompt, Some(&session), None) {
                    return Self::denied(&denied, id);
                }
                let text = match attach(&d, &t, text, attachments) {
                    Ok(p) => p,
                    Err(e) => return vec![AppServerMsg::error("bad_request", format!("{e:#}"), id)],
                };
                d.audit(
                    t.audit(AuditKind::Prompt, &text)
                        .session(session.to_string()),
                );
                match d.send_prompt(&session, &text, t.device().into(), None) {
                    Ok(delivery) => vec![AppServerMsg::Sent {
                        session,
                        queued: !matches!(delivery, crate::prompts::Delivery::Delivered),
                        id,
                    }],
                    Err(e) => vec![AppServerMsg::error("failed", format!("{e:#}"), id)],
                }
            }
            AppClientMsg::Answer {
                request,
                decision,
                note,
                answers,
                session,
                id,
            } => {
                let session = match session.or_else(|| d.app_request_session(&t, &request)) {
                    Some(s) => s,
                    None => {
                        return vec![AppServerMsg::error(
                            "not_found",
                            "no such open request in this app's folder",
                            id,
                        )];
                    }
                };
                if let Err(denied) = d.authorize_app(&t, AppAction::Read, Some(&session), None) {
                    return Self::denied(&denied, id);
                }
                let (option, question) =
                    match d.app_answer_option(&session, &request, decision, answers.as_ref()) {
                        Ok(o) => o,
                        Err(e) => {
                            return vec![AppServerMsg::error("bad_request", format!("{e:#}"), id)];
                        }
                    };
                let need = if question {
                    AppAction::Answer
                } else {
                    AppAction::Approve
                };
                if let Err(denied) = d.authorize_app(&t, need, Some(&session), None) {
                    return Self::denied(&denied, id);
                }
                let kind = match (question, decision) {
                    (true, _) => AuditKind::Answer,
                    (false, AppDecision::Allow) => AuditKind::Approve,
                    (false, AppDecision::Deny) => AuditKind::Deny,
                };
                let audit = t
                    .audit(kind, &format!("{option} ({request})"))
                    .session(session.to_string());
                let result = d
                    .answer_permission_with_audit(
                        &session,
                        &request,
                        &option,
                        t.device().into(),
                        Some(audit),
                    )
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
                    if let Err(denied) = d.authorize_app(&t, AppAction::Prompt, Some(&session), None)
                    {
                        out.extend(Self::denied(&denied, id));
                    } else {
                        d.audit(
                            t.audit(AuditKind::Prompt, &note)
                                .session(session.to_string()),
                        );
                        if let Err(e) = d.send_prompt(&session, &note, t.device().into(), None) {
                            out.push(AppServerMsg::error("failed", format!("{e:#}"), id));
                        }
                    }
                }
                out
            }
            AppClientMsg::Stop { session } => {
                if let Err(denied) = d.authorize_app(&t, AppAction::Prompt, Some(&session), None) {
                    return Self::denied(&denied, None);
                }
                d.audit(
                    t.audit(AuditKind::Prompt, "interrupt")
                        .session(session.to_string()),
                );
                match d.interrupt(&session) {
                    Ok(()) => vec![AppServerMsg::Stopped { session }],
                    Err(e) => vec![AppServerMsg::error("failed", format!("{e:#}"), None)],
                }
            }
        }
    }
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
