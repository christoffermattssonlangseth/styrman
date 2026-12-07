//! Night runs over HTTP, for the phone and the Mac app (docs/night-runs.md):
//!
//! - `GET  /v1/nights?folder=`            → `{"nights": [NightSummary]}`
//! - `GET  /v1/nights/{id}`               → `NightDetail`
//! - `POST /v1/nights/{id}/lock`          → `NightDetail`
//! - `POST /v1/nights/{id}/start` `{at_ms}` (optional) → `NightDetail`
//! - `POST /v1/nights/{id}/stop`          → `NightDetail`
//! - `POST /v1/nights/{id}/apply` `{variant}` → `{"branch": "…"}`
//! - `POST /v1/nights/{id}/confirm` `{lead}` → not yet (explore nights come later)

use super::{AppState, Need, authed, error};
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use styr_core::night::{AppliedNight, ApplyNight, NightList, StartNight};

#[derive(serde::Deserialize, Default)]
pub(super) struct ListQuery {
    #[serde(default)]
    folder: Option<String>,
}

fn not_found_or(e: anyhow::Error) -> Response {
    let msg = format!("{e:#}");
    let status = if msg.starts_with("no night run") {
        StatusCode::NOT_FOUND
    } else {
        StatusCode::BAD_REQUEST
    };
    error(status, &msg)
}

pub(super) async fn list(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<ListQuery>,
) -> Response {
    if let Err(r) = authed(&st, &headers, Need::Read, None) {
        return r;
    }
    let folder = q.folder.map(std::path::PathBuf::from);
    match st.daemon.night_list(folder.as_deref()) {
        Ok(nights) => Json(NightList { nights }).into_response(),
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
    match st.daemon.night_detail(&id) {
        Ok(d) => Json(d).into_response(),
        Err(e) => not_found_or(e),
    }
}

pub(super) async fn lock(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(r) = authed(&st, &headers, Need::Start, None) {
        return r;
    }
    match st.daemon.night_lock(None, &id) {
        Ok(d) => Json(d).into_response(),
        Err(e) => not_found_or(e),
    }
}

pub(super) async fn start(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Option<Json<StartNight>>,
) -> Response {
    if let Err(r) = authed(&st, &headers, Need::Start, None) {
        return r;
    }
    let at_ms = body.and_then(|Json(b)| b.at_ms);
    match st.daemon.night_start(None, &id, at_ms) {
        Ok(d) => Json(d).into_response(),
        Err(e) => not_found_or(e),
    }
}

pub(super) async fn stop(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(r) = authed(&st, &headers, Need::Start, None) {
        return r;
    }
    match st.daemon.night_stop(&id).await {
        Ok(d) => Json(d).into_response(),
        Err(e) => not_found_or(e),
    }
}

pub(super) async fn apply(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<ApplyNight>,
) -> Response {
    if let Err(r) = authed(&st, &headers, Need::Commit, None) {
        return r;
    }
    match st.daemon.night_apply(&id, &body.variant) {
        Ok(branch) => Json(AppliedNight { branch }).into_response(),
        Err(e) => not_found_or(e),
    }
}

pub(super) async fn confirm(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(_id): Path<String>,
) -> Response {
    if let Err(r) = authed(&st, &headers, Need::Read, None) {
        return r;
    }
    error(
        StatusCode::NOT_IMPLEMENTED,
        "explore nights aren't built yet, so there are no leads to confirm",
    )
}
