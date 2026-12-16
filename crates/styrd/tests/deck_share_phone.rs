//! Sharing a deck by link from the app (`POST /v1/decks/{id}/share`).
mod common;
use common::*;
use serde_json::Value;
use styr_core::{
    deck::DeckLabels,
    ipc::{Request, Response},
};

#[tokio::test]
async fn the_owner_shares_and_stops_sharing_a_deck_from_the_phone() {
    let d = Daemon::start().await;
    let (ws, token) = paired_phone(&d).await;
    let base = http_base(&ws);
    let http = reqwest::Client::new();
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(folder.path().join("a.png"), b"\x89PNG\r\n\x1a\n").unwrap();
    std::fs::write(
        folder.path().join("items.json"),
        r#"[{"id":"a","image":"a.png"}]"#,
    )
    .unwrap();
    let Response::Deck { deck } = d
        .call(Request::DeckCreate {
            folder: folder.path().into(),
            labels: DeckLabels::parse("right=yes,left=no").unwrap(),
        })
        .await
    else {
        panic!("expected a deck");
    };
    let share_url = format!("{base}/v1/decks/{}/share", deck.id);

    assert_eq!(http.post(&share_url).send().await.unwrap().status(), 401);
    for bad in [r#"{"expires_days":0}"#, r#"{"expires_days":31}"#, "{"] {
        let res = http
            .post(&share_url)
            .bearer_auth(&token)
            .header("content-type", "application/json")
            .body(bad)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 400, "{bad}");
    }
    let shared: Value = http
        .post(&share_url)
        .bearer_auth(&token)
        .json(&serde_json::json!({"expires_days": 2}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    // No Tailscale in tests: a loopback link, Funnel state unknown.
    let url = shared["url"].as_str().unwrap();
    assert!(url.starts_with("http://127.0.0.1:"), "{url}");
    assert_eq!(shared["funnel"], "unknown");
    let days = (shared["expires_ms"].as_i64().unwrap() - styr_core::event::now_ms()) / 3_600_000;
    assert!((47..=48).contains(&days));

    // The link works, and the CLI lists it.
    let page = http.get(format!("{url}/deck")).send().await.unwrap();
    assert_eq!(page.status(), 200);
    let Response::DeckShares { shares, .. } = d.call(Request::DeckShares).await else {
        panic!("expected shares");
    };
    assert_eq!(shares.len(), 1);

    // Without Tailscale, Funnel can't be turned on; the app gets a message.
    let funnel = http
        .post(format!("{base}/v1/decks/share/funnel"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(funnel.status(), 409);
    assert!(funnel.json::<Value>().await.unwrap()["error"].is_string());

    let revoked: Value = http
        .post(format!("{base}/v1/decks/{}/unshare", deck.id))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(revoked["revoked"], true);
    assert_eq!(
        http.get(format!("{url}/deck"))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
}
