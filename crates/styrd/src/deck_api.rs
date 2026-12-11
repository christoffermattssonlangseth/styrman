//! Card decks over HTTP for the phone and the Mac app (docs/card-deck.md):
//!
//! - `GET  /v1/decks`                          → `{"decks": [DeckSummary]}`
//! - `GET  /v1/decks/{id}`                     → `DeckDetail`
//! - `GET  /v1/decks/{id}/items/{n}/image`     → the image (`?context=1`: its context image)
//! - `POST /v1/decks/{id}/answers` `{id,label}` → `DeckProgress`
//! - `POST /v1/decks/{id}/cancel`              → `DeckSummary`

use super::{AppState, Need, authed, error};
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use styr_core::deck::DeckAnswer;

#[derive(serde::Deserialize, Default)]
pub(super) struct ImageQuery {
    #[serde(default)]
    context: Option<u8>,
}

pub(super) async fn list(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(r) = authed(&st, &headers, Need::Read, None) {
        return r;
    }
    match tokio::task::spawn_blocking(move || st.daemon.list_decks()).await {
        Ok(Ok(decks)) => Json(serde_json::json!({ "decks": decks })).into_response(),
        Ok(Err(e)) => error(StatusCode::INTERNAL_SERVER_ERROR, &format!("{e:#}")),
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "could not read decks"),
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
    match tokio::task::spawn_blocking(move || st.daemon.deck_detail(&id)).await {
        Ok(Ok(d)) => Json(d).into_response(),
        _ => error(StatusCode::NOT_FOUND, "deck not found"),
    }
}

pub(super) async fn image(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((id, n)): Path<(String, usize)>,
    Query(q): Query<ImageQuery>,
) -> Response {
    if let Err(r) = authed(&st, &headers, Need::Read, None) {
        return r;
    }
    let daemon = st.daemon.clone();
    let context = q.context.unwrap_or(0) != 0;
    match tokio::task::spawn_blocking(move || daemon.deck_image(&id, n, context)).await {
        Ok(Ok((bytes, mime))) => (
            [
                (header::CONTENT_TYPE, mime.to_string()),
                // Client data: never kept in a cache on the phone.
                (header::CACHE_CONTROL, "no-store".to_string()),
            ],
            bytes,
        )
            .into_response(),
        Ok(Err(e)) => error(StatusCode::NOT_FOUND, &format!("{e:#}")),
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "couldn't read it"),
    }
}

pub(super) async fn answer(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(a): Json<DeckAnswer>,
) -> Response {
    let (device, person) = match authed(&st, &headers, Need::Read, None) {
        Ok(auth) => auth,
        Err(r) => return r,
    };
    let by = match &person {
        Some(p) => p.name.clone(),
        None => st.daemon.deck_device_name(&device),
    };
    tokio::task::spawn_blocking(move || {
        if person
            .as_ref()
            .is_some_and(|p| p.role < crate::policy::Role::Member)
        {
            match st.daemon.deck_is_human_task(&id) {
                Ok(true) => return error(StatusCode::FORBIDDEN, "viewers cannot answer"),
                Ok(false) => {}
                Err(e) => return error(StatusCode::BAD_REQUEST, &format!("{e:#}")),
            }
        }
        match st.daemon.answer_deck(&id, &a.id, &a.label, &by) {
            Ok(p) => {
                st.daemon.tasks_queue_changed();
                Json(p).into_response()
            }
            Err(e) => error(StatusCode::BAD_REQUEST, &format!("{e:#}")),
        }
    })
    .await
    .unwrap_or_else(|_| error(StatusCode::INTERNAL_SERVER_ERROR, "could not answer deck"))
}

pub(super) async fn cancel(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let (_, person) = match authed(&st, &headers, Need::Read, None) {
        Ok(a) => a,
        Err(r) => return r,
    };
    tokio::task::spawn_blocking(move || match st.daemon.deck_is_human_task(&id) {
        Ok(true)
            if person
                .as_ref()
                .is_some_and(|p| p.role != crate::policy::Role::Owner) =>
        {
            error(StatusCode::FORBIDDEN, "only the owner can cancel this task")
        }
        Ok(_) => match st.daemon.cancel_deck(&id) {
            Ok(d) => {
                st.daemon.tasks_queue_changed();
                Json(d).into_response()
            }
            Err(e) => error(StatusCode::NOT_FOUND, &format!("{e:#}")),
        },
        Err(e) => error(StatusCode::NOT_FOUND, &format!("{e:#}")),
    })
    .await
    .unwrap_or_else(|_| error(StatusCode::INTERNAL_SERVER_ERROR, "could not cancel deck"))
}
