//! Card decks over HTTP for the phone and the Mac app (docs/card-deck.md):
//!
//! - `GET  /v1/decks`                          → `{"decks": [DeckSummary]}`
//! - `GET  /v1/decks/{id}`                     → `DeckDetail`
//! - `GET  /v1/decks/{id}/items/{n}/image`     → the image (`?context=1`: its context image)
//! - `POST /v1/decks/{id}/answers` `{id,label}` → `DeckProgress`
//! - `POST /v1/decks/{id}/cancel`              → `DeckSummary`
//! - `POST /v1/decks/{id}/share` `{expires_days?}` → `{url, expires_ms, funnel}` (owner)
//! - `POST /v1/decks/{id}/unshare`             → `{revoked: true}` (owner)
//! - `POST /v1/decks/share/funnel`             → `{funnel: "on"}`, or 409 `{error, url?}` (owner)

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
    let (_, person) = match authed(&st, &headers, Need::Read, None) {
        Ok(auth) => auth,
        Err(r) => return r,
    };
    match tokio::task::spawn_blocking(move || {
        let by = st.daemon.app_deck_by(&id, person.as_ref());
        st.daemon.deck_detail_for(&id, by.as_deref())
    })
    .await
    {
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
    tokio::task::spawn_blocking(move || {
        let reviewer_by = st.daemon.app_deck_by(&id, person.as_ref());
        let by = reviewer_by.clone().unwrap_or_else(|| match &person {
            Some(p) => p.name.clone(),
            None => st.daemon.deck_device_name(&device),
        });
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
            Ok(mut p) => {
                st.daemon.tasks_queue_changed();
                // A reviewer sees their own progress (the deck's waits for everyone).
                if reviewer_by.is_some()
                    && let Ok(mine) = st.daemon.deck_labels_by(&id, &by)
                {
                    p.answered = mine.len();
                }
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

/// Sharing a deck publishes it on the internet: the machine's owner only (any
/// paired phone in personal mode, an owner in team mode).
fn owner_only(st: &AppState, headers: &HeaderMap) -> Result<(), Response> {
    let (_, person) = authed(st, headers, Need::Read, None)?;
    if person
        .as_ref()
        .is_some_and(|p| p.role != crate::policy::Role::Owner)
    {
        return Err(error(StatusCode::FORBIDDEN, "only the owner can share decks"));
    }
    Ok(())
}

#[derive(serde::Deserialize, Default)]
struct ShareBody {
    #[serde(default)]
    expires_days: Option<i64>,
}

pub(super) async fn share(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> Response {
    if let Err(r) = owner_only(&st, &headers) {
        return r;
    }
    let body: ShareBody = if body.is_empty() {
        ShareBody::default()
    } else {
        match serde_json::from_slice(&body) {
            Ok(b) => b,
            Err(_) => return error(StatusCode::BAD_REQUEST, "expected {\"expires_days\": 1–30}"),
        }
    };
    let days = body.expires_days.unwrap_or(7);
    if !(1..=30).contains(&days) {
        return error(StatusCode::BAD_REQUEST, "a link can last 1 to 30 days");
    }
    tokio::task::spawn_blocking(move || {
        let expires_ms = styr_core::event::now_ms() + days * 86_400_000;
        let (share, port) = match st.daemon.create_deck_link(id, expires_ms) {
            Ok(created) => created,
            Err(e) => return error(StatusCode::BAD_REQUEST, &format!("{e:#}")),
        };
        let token = share.token.clone().unwrap_or_default();
        let (base, funnel) = st.daemon.deck_link_base(port);
        Json(serde_json::json!({
            "url": format!("{base}/s/{token}"),
            "expires_ms": share.expires_ms,
            "funnel": funnel,
        }))
        .into_response()
    })
    .await
    .unwrap_or_else(|_| error(StatusCode::INTERNAL_SERVER_ERROR, "could not share deck"))
}

pub(super) async fn unshare(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(r) = owner_only(&st, &headers) {
        return r;
    }
    match tokio::task::spawn_blocking(move || st.daemon.revoke_deck_links(&id)).await {
        Ok(Ok(())) => Json(serde_json::json!({"revoked": true})).into_response(),
        Ok(Err(e)) => error(StatusCode::INTERNAL_SERVER_ERROR, &format!("{e:#}")),
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "could not stop sharing"),
    }
}

/// Turn on Tailscale Funnel for the share listener, so links work from the internet.
pub(super) async fn funnel(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(r) = owner_only(&st, &headers) {
        return r;
    }
    let Some(port) = st.daemon.deck_share_port() else {
        return error(StatusCode::SERVICE_UNAVAILABLE, "the deck share listener isn't running");
    };
    let node = st.daemon.deck_share_node();
    tokio::task::spawn_blocking(move || {
        // Only ever the sharing device: Funnel on the Mac's own device made its
        // name public and cut phones off.
        let Some(node) = node else {
            return error(
                StatusCode::CONFLICT,
                "Links from outside need Styrman's sharing device. On the Mac, run `styr deck share-node` once.",
            );
        };
        let target = format!("http://127.0.0.1:{port}");
        match styr_core::tailscale::enable_funnel(&node, crate::daemon::deck_share::FUNNEL_PORT, &target) {
            Ok(()) => {
                tracing::info!("funnel turned on for deck links on the sharing device");
                Json(serde_json::json!({"funnel": "on"})).into_response()
            }
            Err((message, url)) => (
                StatusCode::CONFLICT,
                Json(serde_json::json!({"error": message, "url": url})),
            )
                .into_response(),
        }
    })
    .await
    .unwrap_or_else(|_| error(StatusCode::INTERNAL_SERVER_ERROR, "could not turn on Funnel"))
}
