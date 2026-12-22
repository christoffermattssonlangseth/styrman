//! Phone and posting-token HTTP API for human tasks.
use super::{AppState, Need, authed, bearer, error, team_reply};
use crate::daemon::task::{
    ClosedTaskPage,
    posting::{PostKey, PostOutcome, PostTask, PostingToken, TOKEN_PREFIX},
};
use crate::daemon::team::ClaimActor;
use axum::{
    Json,
    body::{Body, Bytes},
    extract::{FromRequest, Path, Query, Request, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use sha2::{Digest, Sha256};
use styr_core::task::TaskAnswer;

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
    let (request, key) = if request.headers().contains_key("idempotency-key") {
        let mut keys = request.headers().get_all("idempotency-key").iter();
        let key = keys
            .next()
            .and_then(|value| value.to_str().ok())
            .filter(|key| !key.trim().is_empty() && key.len() <= 255 && keys.next().is_none());
        let Some(key) = key.map(str::to_owned) else {
            return error(
                StatusCode::BAD_REQUEST,
                "send one Idempotency-Key of 1–255 visible ASCII bytes",
            );
        };
        let (parts, body) = request.into_parts();
        let bytes = match Bytes::from_request(Request::from_parts(parts.clone(), body), &st).await {
            Ok(bytes) => bytes,
            Err(rejection) => return rejection.into_response(),
        };
        let body_hash = Sha256::digest(&bytes).into();
        (
            Request::from_parts(parts, Body::from(bytes)),
            Some(PostKey { key, body_hash }),
        )
    } else {
        (request, None)
    };
    let Json(task) = match Json::<PostTask>::from_request(request, &st).await {
        Ok(task) => task,
        Err(rejection) => return rejection.into_response(),
    };
    let daemon = st.daemon.clone();
    let summary =
        match tokio::task::spawn_blocking(move || daemon.post_task(token, task, key)).await {
            Ok(Ok(PostOutcome::Created(summary))) => {
                let push = summary.clone();
                tokio::spawn(async move { st.daemon.push_task(&push).await });
                summary
            }
            Ok(Ok(PostOutcome::Replayed(summary))) => summary,
            Ok(Ok(PostOutcome::Conflict)) => {
                return error(
                    StatusCode::CONFLICT,
                    "Idempotency-Key was already used with a different request body",
                );
            }
            Ok(Err(err)) => return error(StatusCode::BAD_REQUEST, &format!("{err:#}")),
            Err(_) => return error(StatusCode::INTERNAL_SERVER_ERROR, "could not post task"),
        };
    (
        StatusCode::CREATED,
        [(header::CACHE_CONTROL, "no-store")],
        Json(summary),
    )
        .into_response()
}

async fn posted_detail(st: AppState, headers: HeaderMap, id: String, cancel: bool) -> Response {
    let token = match posting_auth(&st, &headers).await {
        Ok(token) => token,
        Err(response) => return response,
    };
    match tokio::task::spawn_blocking(move || st.daemon.posted_task(&token, &id, cancel)).await {
        Ok(Ok(Some(task))) => ([(header::CACHE_CONTROL, "no-store")], Json(task)).into_response(),
        Ok(Ok(None)) => error(StatusCode::NOT_FOUND, "task not found"),
        _ => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "could not access posted task",
        ),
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
        team_reply(st.daemon.claim_task(ClaimActor::Device(&device), id))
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
        team_reply(
            st.daemon
                .unclaim_task(ClaimActor::Device(&device), id)
                .map(|cleared| serde_json::json!({"cleared":cleared})),
        )
    })
    .await
    .unwrap_or_else(|_| error(StatusCode::INTERNAL_SERVER_ERROR, "could not update claim"))
}
#[derive(serde::Deserialize)]
pub(super) struct ReturnTask {
    reason: String,
}
/// Send an agent's task back to it with a reason.
pub(super) async fn return_for_revision(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<ReturnTask>,
) -> Response {
    let (device, _) = match authed(&st, &headers, Need::Read, None) {
        Ok(a) => a,
        Err(r) => return r,
    };
    match tokio::task::spawn_blocking(move || {
        st.daemon
            .return_task(&id, &body.reason, ClaimActor::Device(&device))
    })
    .await
    {
        Ok(Ok(task)) => Json(task).into_response(),
        Ok(Err(e)) => error(StatusCode::BAD_REQUEST, &e.to_string()),
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "could not return task"),
    }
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
    tokio::task::spawn_blocking(move || {
        team_reply(
            st.daemon
                .hand_off_task(ClaimActor::Device(&device), id, h.to_person_id, h.note),
        )
    })
    .await
    .unwrap_or_else(|_| error(StatusCode::INTERNAL_SERVER_ERROR, "could not hand off task"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{daemon::Daemon, store::Store};
    use styr_core::ipc::{Request as IpcRequest, Response as IpcResponse};

    #[tokio::test]
    async fn keyed_post_replays_the_original_response_from_disk() {
        let dir = tempfile::tempdir().unwrap();
        let open = || {
            let daemon =
                Daemon::open(Store::open(&dir.path().join("store.db")).unwrap(), vec![]).unwrap();
            daemon.reload_push(Some(dir.path())).unwrap();
            let (_, stop) = tokio::sync::watch::channel(false);
            AppState { daemon, stop }
        };
        let st = open();
        let IpcResponse::TaskTokenCreated { token, .. } = st
            .daemon
            .handle_as_test_owner(IpcRequest::TaskTokenCreate {
                name: "test".into(),
                launch_id: None,
            })
            .await
        else {
            panic!("expected posting credentials")
        };
        let request = |body: &str| {
            Request::builder()
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .header("Idempotency-Key", "post-retry")
                .body(Body::from(body.to_owned()))
                .unwrap()
        };
        let payload = r#"{"type":"pick","title":"Review","source":"Poster","items":[{"id":"one","options":[{"id":"a","text":"A"},{"id":"b","text":"B"}]}]}"#;
        let (first, retry) = tokio::join!(
            post(State(st.clone()), request(payload)),
            post(State(st.clone()), request(payload)),
        );
        assert_eq!(first.status(), StatusCode::CREATED);
        assert_eq!(retry.status(), StatusCode::CREATED);
        let first = axum::body::to_bytes(first.into_body(), 4096).await.unwrap();
        let retry = axum::body::to_bytes(retry.into_body(), 4096).await.unwrap();
        assert_eq!(first, retry);
        let summary: styr_core::task::TaskSummary = serde_json::from_slice(&first).unwrap();
        let credentials = st.daemon.authenticate_task_token(&token).unwrap().unwrap();
        assert!(
            st.daemon
                .posted_task(&credentials, &summary.id, true)
                .unwrap()
                .is_some()
        );
        drop(st);

        let st = open();
        let replay = post(State(st.clone()), request(payload)).await;
        assert_eq!(replay.status(), StatusCode::CREATED);
        assert_eq!(
            axum::body::to_bytes(replay.into_body(), 4096)
                .await
                .unwrap(),
            first
        );
        let conflict = post(State(st), request(&format!("{payload} "))).await;
        assert_eq!(conflict.status(), StatusCode::CONFLICT);
        assert_eq!(
            std::fs::read_dir(dir.path().join("posted-tasks"))
                .unwrap()
                .count(),
            1
        );
    }
}
