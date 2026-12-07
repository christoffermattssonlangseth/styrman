//! Result packages over HTTP, for the phone and the Mac app (device token):
//!
//! - `GET  /v1/results?folder=&session=`        → `ResultList`
//! - `GET  /v1/results/{id}`                     → `ResultDetail`
//! - `POST /v1/results/{id}/approve` `{version}` → `ResultDetail` (approver role in team mode)
//! - `GET  /v1/results/{id}/file?version=n`      → the version's bytes

use super::{AppState, Need, authed, error};
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use styr_core::ids::SessionId;
use styr_core::results::{ApproveResult, ResultList};

#[derive(serde::Deserialize, Default)]
pub(super) struct ListQuery {
    #[serde(default)]
    folder: Option<String>,
    #[serde(default)]
    session: Option<String>,
}

#[derive(serde::Deserialize, Default)]
pub(super) struct FileQuery {
    #[serde(default)]
    version: Option<u32>,
}

pub(super) async fn list(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<ListQuery>,
) -> Response {
    if let Err(r) = authed(&st, &headers, Need::Read, None) {
        return r;
    }
    let session = q.session.as_deref().map(SessionId::from);
    match st
        .daemon
        .list_results(q.folder.as_deref(), session.as_ref())
    {
        Ok(results) => Json(ResultList { results }).into_response(),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, &format!("{e:#}")),
    }
}

pub(super) async fn detail(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(r) = authed(&st, &headers, Need::Read, None) {
        return r;
    }
    match st.daemon.result_detail(&id) {
        Ok(d) => Json(d).into_response(),
        Err(e) => error(StatusCode::NOT_FOUND, &format!("{e:#}")),
    }
}

pub(super) async fn approve(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Option<Json<ApproveResult>>,
) -> Response {
    let version = body.and_then(|Json(b)| b.version);
    let session = match st.daemon.result_session(&id, version) {
        Ok((_, s)) => s,
        Err(e) => return error(StatusCode::NOT_FOUND, &format!("{e:#}")),
    };
    // Approving is the same right as approving on the session that made it.
    let (device, person) = match authed(&st, &headers, Need::Approve, Some(&session)) {
        Ok(auth) => auth,
        Err(r) => return r,
    };
    let (by, person_id) = match &person {
        Some(p) => (p.name.clone(), Some(p.id.clone())),
        None => (st.daemon.device_name(&device), None),
    };
    match st
        .daemon
        .approve_result(&id, version, &by, person_id.as_deref())
    {
        Ok(d) => {
            let shown = version.unwrap_or(d.versions[0].version);
            let mut entry = styr_core::audit::AuditEntry::new(
                styr_core::audit::AuditKind::Approve,
                format!("Approved result {} version {shown}", d.path),
            )
            .device(device.as_str())
            .session(session.to_string());
            if let Some(p) = &person_id {
                entry = entry.person(p.as_str());
            }
            st.daemon.audit(entry);
            Json(d).into_response()
        }
        Err(e) => error(StatusCode::BAD_REQUEST, &format!("{e:#}")),
    }
}

pub(super) async fn file(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<FileQuery>,
) -> Response {
    if let Err(r) = authed(&st, &headers, Need::Read, None) {
        return r;
    }
    let daemon = st.daemon.clone();
    match tokio::task::spawn_blocking(move || daemon.result_file(&id, q.version)).await {
        Ok(Ok((bytes, mime, name))) => (
            [
                (header::CONTENT_TYPE, mime),
                (
                    header::CONTENT_DISPOSITION,
                    format!("inline; filename=\"{}\"", name.replace('"', "")),
                ),
                (
                    header::CACHE_CONTROL,
                    // A version's bytes never change.
                    if q.version.is_some() {
                        "private, max-age=31536000, immutable".into()
                    } else {
                        "private, no-cache".into()
                    },
                ),
            ],
            bytes,
        )
            .into_response(),
        Ok(Err(e)) => error(StatusCode::NOT_FOUND, &format!("{e:#}")),
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "couldn't read it"),
    }
}
