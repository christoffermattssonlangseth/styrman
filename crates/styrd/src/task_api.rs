//! Additive phone HTTP API for human tasks.
use super::{AppState, Need, authed, error, team_reply};
use axum::{
    Json,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use styr_core::{
    task::TaskAnswer,
    team::{ClaimItemRequest, HandOffRequest, UnclaimItemRequest},
};

pub(super) async fn list(State(st): State<AppState>, headers: HeaderMap) -> Response {
    let (_, person) = match authed(&st, &headers, Need::Read, None) {
        Ok(a) => a,
        Err(r) => return r,
    };
    match st.daemon.task_queue(person.as_ref(), false) {
        Ok(tasks) => Json(serde_json::json!({"tasks":tasks})).into_response(),
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "could not read tasks"),
    }
}
pub(super) async fn detail(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let (_, person) = match authed(&st, &headers, Need::Read, None) {
        Ok(a) => a,
        Err(r) => return r,
    };
    match st.daemon.task_detail(&id, person.as_ref()) {
        Ok(d) => Json(d).into_response(),
        Err(_) => error(StatusCode::NOT_FOUND, "task not found"),
    }
}
#[derive(serde::Deserialize)]
pub(super) struct AssetQuery {
    #[serde(default)]
    slot: usize,
}
pub(super) async fn asset(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((id, n)): Path<(String, usize)>,
    Query(q): Query<AssetQuery>,
) -> Response {
    let (_, person) = match authed(&st, &headers, Need::Read, None) {
        Ok(a) => a,
        Err(r) => return r,
    };
    match tokio::task::spawn_blocking(move || st.daemon.task_asset(&id, n, q.slot, person.as_ref()))
        .await
    {
        Ok(Ok((bytes, mime))) => (
            [
                (header::CONTENT_TYPE, mime),
                (header::CACHE_CONTROL, "no-store".into()),
                (header::CONTENT_DISPOSITION, "attachment".into()),
            ],
            bytes,
        )
            .into_response(),
        _ => error(StatusCode::NOT_FOUND, "asset not found"),
    }
}
pub(super) async fn answer(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(a): Json<TaskAnswer>,
) -> Response {
    let (device, person) = match authed(&st, &headers, Need::Read, None) {
        Ok(a) => a,
        Err(r) => return r,
    };
    match st.daemon.task_answer(&id, a, &device, person.as_ref()) {
        Ok(p) => Json(p).into_response(),
        Err(_) => error(
            StatusCode::BAD_REQUEST,
            "task unavailable or invalid answer",
        ),
    }
}
pub(super) async fn claim(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let (device, _) = match authed(&st, &headers, Need::Read, None) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let Ok(kind) = st.daemon.task_claim_kind(&id) else {
        return error(StatusCode::NOT_FOUND, "task not found");
    };
    team_reply(st.daemon.claim_item(
        &device,
        ClaimItemRequest {
            item_kind: kind,
            item_id: id,
        },
    ))
}
pub(super) async fn unclaim(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let (device, _) = match authed(&st, &headers, Need::Read, None) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let Ok(kind) = st.daemon.task_claim_kind(&id) else {
        return error(StatusCode::NOT_FOUND, "task not found");
    };
    team_reply(
        st.daemon
            .unclaim_item(
                &device,
                UnclaimItemRequest {
                    item_kind: kind,
                    item_id: id,
                },
            )
            .map(|cleared| serde_json::json!({"cleared":cleared})),
    )
}
#[derive(serde::Deserialize)]
pub(super) struct Handoff {
    to_person_id: String,
    note: Option<String>,
}
pub(super) async fn handoff(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(h): Json<Handoff>,
) -> Response {
    let (device, _) = match authed(&st, &headers, Need::Read, None) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let Ok(kind) = st.daemon.task_claim_kind(&id) else {
        return error(StatusCode::NOT_FOUND, "task not found");
    };
    let (claim, target, actor, _) = match st.daemon.hand_off_item(
        &device,
        HandOffRequest {
            item_kind: kind,
            item_id: id.clone(),
            to_person_id: h.to_person_id,
            note: h.note,
        },
    ) {
        Ok(c) => c,
        Err(crate::daemon::team::TeamError(status, message)) => return error(status, &message),
    };
    if target != actor {
        let n = crate::push::Notification {
            title: "Styrman".into(),
            body: "A task was handed to you".into(),
            session: None,
            category: Some("TASK"),
            collapse_id: None,
            request: Some(id),
        };
        tokio::spawn(async move {
            st.daemon.push_to_person(&target, &n).await;
        });
    }
    Json(claim).into_response()
}
