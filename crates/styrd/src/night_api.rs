//! Night runs over HTTP, for the phone and the Mac app (docs/night-runs.md):
//!
//! - `GET  /v1/nights?folder=`            → `{"nights": [NightSummary]}`
//! - `GET  /v1/nights/{id}`               → `NightDetail`
//! - `POST /v1/nights/{id}/lock`          → `NightDetail`
//! - `POST /v1/nights/{id}/start` `{at_ms}` (optional) → `NightDetail`
//! - `POST /v1/nights/{id}/stop`          → `NightDetail`
//! - `POST /v1/nights/{id}/apply` `{variant}` → `{"branch": "…"}` (confirm nights)
//! - `POST /v1/nights/{id}/confirm` `{lead}` → `ConfirmDraft`: a draft confirm plan
//!   for an explore night's lead (0-based), written next to its plan; not locked
//! - `POST /v1/nights/{id}/leads/{n}/{apply|discard}` → `LeadResult` (explore)
//! - `POST /v1/nights/{id}/dead_ends/{n}/discard` → `LeadResult` (explore)

use super::{AppState, Need, authed, error};
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use styr_core::night::{AppliedNight, ApplyNight, ConfirmLead, LeadAction, NightList, StartNight};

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
    Path(id): Path<String>,
    Json(body): Json<ConfirmLead>,
) -> Response {
    if let Err(r) = authed(&st, &headers, Need::Start, None) {
        return r;
    }
    match st.daemon.night_confirm(&id, body.lead) {
        Ok(d) => Json(d).into_response(),
        Err(e) => not_found_or(e),
    }
}

fn lead_action(action: &str) -> Option<LeadAction> {
    match action {
        "apply" => Some(LeadAction::Apply),
        "discard" => Some(LeadAction::Discard),
        _ => None,
    }
}

async fn act(
    st: AppState,
    headers: HeaderMap,
    id: String,
    n: u32,
    action: &str,
    dead_end: bool,
) -> Response {
    let Some(action) = lead_action(action).filter(|a| !dead_end || *a == LeadAction::Discard)
    else {
        return error(StatusCode::NOT_FOUND, "no such action");
    };
    let person = match authed(&st, &headers, Need::Commit, None) {
        Ok((_, p)) => p,
        Err(r) => return r,
    };
    let d = st.daemon.clone();
    // Applying runs the project's checks: off the async threads.
    let res = tokio::task::spawn_blocking(move || {
        d.night_lead_tiered(&id, n, action, dead_end, Some(person.as_ref()))
    })
    .await;
    match res {
        Ok(Ok(r)) => Json(r).into_response(),
        Ok(Err(e)) => not_found_or(e),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, &format!("{e}")),
    }
}

pub(super) async fn lead(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((id, n, action)): Path<(String, u32, String)>,
) -> Response {
    act(st, headers, id, n, &action, false).await
}

pub(super) async fn dead_end(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((id, n, action)): Path<(String, u32, String)>,
) -> Response {
    act(st, headers, id, n, &action, true).await
}
