//! Phone and posting-token HTTP API for human tasks.
use super::{AppState, Need, authed, bearer, error, team_reply};
use crate::daemon::task::{
    ClosedTaskPage,
    posting::{PostTask, PostingToken, TOKEN_PREFIX},
};
use axum::{
    Json,
    extract::{FromRequest, Path, Query, Request, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use styr_core::{
    task::TaskAnswer,
    team::{ClaimItemRequest, HandOffRequest, UnclaimItemRequest},
};

async fn posting_auth(st: &AppState, headers: &HeaderMap) -> Result<PostingToken, Response> {
    let unauthorized = || error(StatusCode::UNAUTHORIZED, "missing or invalid posting token");
    let raw = bearer(headers)
        .filter(|t| t.starts_with(TOKEN_PREFIX))
        .ok_or_else(unauthorized)?
        .to_owned();
    let daemon = st.daemon.clone();
    match tokio::task::spawn_blocking(move || daemon.authenticate_task_token(&raw)).await {
        Ok(Ok(Some(token))) => Ok(token),
        Ok(Ok(None)) => Err(unauthorized()),
        _ => Err(error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "could not authenticate posting token",
        )),
    }
}

pub(super) async fn post(State(st): State<AppState>, request: Request) -> Response {
    let token = match posting_auth(&st, request.headers()).await {
        Ok(token) => token,
        Err(response) => return response,
    };
    let Json(task) = match Json::<PostTask>::from_request(request, &st).await {
        Ok(task) => task,
        Err(rejection) => return rejection.into_response(),
    };
    let daemon = st.daemon.clone();
    match tokio::task::spawn_blocking(move || daemon.post_task(token, task)).await {
        Ok(Ok(summary)) => {
            let push = summary.clone();
            tokio::spawn(async move { st.daemon.push_task(&push).await });
            (
                StatusCode::CREATED,
                [(header::CACHE_CONTROL, "no-store")],
                Json(summary),
            )
                .into_response()
        }
        Ok(Err(err)) => error(StatusCode::BAD_REQUEST, &format!("{err:#}")),
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "could not post task"),
    }
}

async fn posted_detail(st: AppState, headers: HeaderMap, id: String, cancel: bool) -> Response {
    let token = match posting_auth(&st, &headers).await {
        Ok(token) => token,
        Err(response) => return response,
    };
    match tokio::task::spawn_blocking(move || st.daemon.posted_task(&token, &id, cancel)).await {
        Ok(Ok(Some(task))) => ([(header::CACHE_CONTROL, "no-store")], Json(task)).into_response(),
        Ok(Ok(None)) => error(StatusCode::NOT_FOUND, "task not found"),
        _ => error(StatusCode::INTERNAL_SERVER_ERROR, "could not access posted task"),
    }
}

pub(super) async fn cancel_posted(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    posted_detail(st, headers, id, true).await
}

#[derive(serde::Deserialize)]
pub(super) struct ListQuery {
    closed_limit: Option<usize>,
    closed_before: Option<String>,
}

pub(super) async fn list(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<ListQuery>,
) -> Response {
    let (_, person) = match authed(&st, &headers, Need::Read, None) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let page = if q.closed_limit.is_some() || q.closed_before.is_some() {
        let limit = q.closed_limit.unwrap_or(20);
        if limit > 100 {
            return error(
                StatusCode::BAD_REQUEST,
                "closed_limit must be between 0 and 100",
            );
        }
        let before = if let Some(cursor) = q.closed_before {
            let Some((ms, id)) = cursor.split_once(':') else {
                return error(StatusCode::BAD_REQUEST, "invalid closed_before cursor");
            };
            let Ok(ms) = ms.parse() else {
                return error(StatusCode::BAD_REQUEST, "invalid closed_before cursor");
            };
            if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
                return error(StatusCode::BAD_REQUEST, "invalid closed_before cursor");
            }
            Some((ms, id.to_owned()))
        } else {
            None
        };
        Some(ClosedTaskPage { limit, before })
    } else {
        None
    };
    match tokio::task::spawn_blocking(move || {
        st.daemon.task_queue_page(person.as_ref(), false, page)
    })
    .await
    {
        Ok(Ok((tasks, Some(next)))) => {
            Json(serde_json::json!({"tasks":tasks,"next_closed_before":next})).into_response()
        }
        Ok(Ok((tasks, None))) => Json(serde_json::json!({"tasks":tasks})).into_response(),
        _ => error(StatusCode::INTERNAL_SERVER_ERROR, "could not read tasks"),
    }
}
pub(super) async fn detail(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if bearer(&headers).is_some_and(|t| t.starts_with(TOKEN_PREFIX)) {
        return posted_detail(st, headers, id, false).await;
    }
    let (_, person) = match authed(&st, &headers, Need::Read, None) {
        Ok(a) => a,
        Err(r) => return r,
    };
    match tokio::task::spawn_blocking(move || st.daemon.task_detail(&id, person.as_ref())).await {
        Ok(Ok(d)) => Json(d).into_response(),
        _ => error(StatusCode::NOT_FOUND, "task not found"),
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
    match tokio::task::spawn_blocking(move || {
        st.daemon.task_answer(&id, a, &device, person.as_ref())
    })
    .await
    {
        Ok(Ok(p)) => Json(p).into_response(),
        Ok(Err(e)) => error(StatusCode::BAD_REQUEST, &e.to_string()),
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "could not answer task"),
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
    tokio::task::spawn_blocking(move || {
        let Ok(kind) = st.daemon.task_claim_kind(&id) else {
            return error(StatusCode::NOT_FOUND, "task not found");
        };
        let r = st.daemon.claim_item(
            &device,
            ClaimItemRequest {
                item_kind: kind,
                item_id: id,
            },
        );
        if r.is_ok() {
            st.daemon.tasks_queue_changed();
        }
        team_reply(r)
    })
    .await
    .unwrap_or_else(|_| error(StatusCode::INTERNAL_SERVER_ERROR, "could not update claim"))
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
    tokio::task::spawn_blocking(move || {
        let Ok(kind) = st.daemon.task_claim_kind(&id) else {
            return error(StatusCode::NOT_FOUND, "task not found");
        };
        let r = st.daemon.unclaim_item(
            &device,
            UnclaimItemRequest {
                item_kind: kind,
                item_id: id,
            },
        );
        if matches!(r, Ok(true)) {
            st.daemon.tasks_queue_changed();
        }
        team_reply(r.map(|cleared| serde_json::json!({"cleared":cleared})))
    })
    .await
    .unwrap_or_else(|_| error(StatusCode::INTERNAL_SERVER_ERROR, "could not update claim"))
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
    let d = st.daemon.clone();
    let task_id = id.clone();
    let (claim, target, actor, _) = match tokio::task::spawn_blocking(move || {
        let kind = d.task_claim_kind(&task_id).map_err(|_| {
            crate::daemon::team::TeamError(StatusCode::NOT_FOUND, "task not found".into())
        })?;
        d.hand_off_item(
            &device,
            HandOffRequest {
                item_kind: kind,
                item_id: task_id,
                to_person_id: h.to_person_id,
                note: h.note,
            },
        )
    })
    .await
    {
        Ok(Ok(c)) => c,
        Ok(Err(crate::daemon::team::TeamError(status, message))) => return error(status, &message),
        Err(_) => return error(StatusCode::INTERNAL_SERVER_ERROR, "could not hand off task"),
    };
    st.daemon.tasks_queue_changed();
    if target != actor {
        let n = crate::daemon::task::task_handoff_notification(&id);
        tokio::spawn(async move {
            st.daemon.push_to_person(&target, &n).await;
        });
    }
    Json(claim).into_response()
}
