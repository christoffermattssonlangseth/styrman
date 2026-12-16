use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::{Client, Response as HttpResponse, StatusCode};
use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;
use styr_core::deck::{AnswerLine, DeckLabels, DeckState};
use styr_core::event::now_ms;
use styr_core::ipc::{Request, Response};
use styr_testkit::TestDaemon;

fn create_deck(daemon: &TestDaemon, folder: &Path) -> String {
    fs::create_dir(folder).unwrap();
    fs::write(folder.join("front.png"), b"front image bytes").unwrap();
    fs::write(folder.join("context.jpg"), b"context image bytes").unwrap();
    fs::write(
        folder.join("deck.json"),
        r#"{"title":"Batch","source":"Pictor"}"#,
    )
    .unwrap();
    fs::write(
        folder.join("items.json"),
        r#"[
            {"id":"a","image":"front.png","context":"context.jpg","channel":"At488"},
            {"id":"b","image":"front.png"}
        ]"#,
    )
    .unwrap();
    let Response::Deck { deck } = daemon
        .client()
        .call(&Request::DeckCreate {
            folder: folder.to_owned(),
            labels: DeckLabels::parse("right=real,left=false,up=skip").unwrap(),
        })
        .unwrap()
    else {
        panic!("expected a deck");
    };
    deck.id
}

fn assert_headers(response: &HttpResponse) {
    for (name, value) in [
        ("cache-control", "no-store"),
        ("referrer-policy", "no-referrer"),
        ("x-robots-tag", "noindex, nofollow"),
        ("x-content-type-options", "nosniff"),
        ("x-frame-options", "DENY"),
    ] {
        assert_eq!(response.headers().get(name).unwrap(), value, "{name}");
    }
}

async fn assert_not_found(response: HttpResponse) {
    assert_headers(&response);
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(response.text().await.unwrap(), "not found");
}

#[tokio::test]
async fn deck_links_are_isolated_scoped_and_revocable() {
    let mut daemon = TestDaemon::start();
    let client = daemon.client();
    let folder = daemon.paths.data_dir.join("open");
    let id = create_deck(&daemon, &folder);
    let cancel_id = create_deck(&daemon, &daemon.paths.data_dir.join("cancelled"));
    let unshare_id = create_deck(&daemon, &daemon.paths.data_dir.join("unshared"));
    let limited_id = create_deck(&daemon, &daemon.paths.data_dir.join("rate-limited"));
    let now = now_ms();

    // The test shares the daemon's PID. The owner check treats calls from
    // this process as agent calls. Seed hashed links to exercise browser access
    // independently of the test runner's process ancestry.
    let error = client
        .call(&Request::DeckShare {
            id: id.clone(),
            expires_ms: now + 60_000,
        })
        .unwrap_err();
    assert!(error.to_string().contains("outside an agent session"));

    let tokens: Vec<_> = (1..=8)
        .map(|byte| URL_SAFE_NO_PAD.encode([byte; 32]))
        .collect();
    let entry = |index: usize, deck_id: &str, expires_ms: i64, revoked_ms: Option<i64>| {
        json!({
            "deck_id": deck_id,
            "token_sha256": hex::encode(styrd::auth::hash_secret(&tokens[index])),
            "created_ms": now - 60_000,
            "expires_ms": expires_ms,
            "revoked_ms": revoked_ms,
        })
    };
    let entries = [
        entry(0, &id, now + 600_000, None),
        entry(1, &id, now - 1, None),
        entry(2, &id, now + 600_000, Some(now)),
        entry(3, &cancel_id, now + 600_000, None),
        entry(4, &unshare_id, now + 600_000, None),
        entry(5, &unshare_id, now + 600_000, None),
        entry(6, "missing", now + 600_000, None),
        entry(7, &limited_id, now + 600_000, None),
    ];
    let store = daemon.paths.data_dir.join("deck-shares.json");
    daemon.shutdown();
    fs::write(&store, serde_json::to_vec(&entries).unwrap()).unwrap();
    daemon.restart();

    let Response::DeckShares {
        shares,
        port: Some(port),
    } = client.call(&Request::DeckShares).unwrap()
    else {
        panic!("expected an ephemeral deck share listener");
    };
    assert_eq!(shares.len(), entries.len());
    assert!(shares.iter().all(|share| share.token.is_none()));
    let base = format!("http://127.0.0.1:{port}");
    let link = |index: usize| format!("{base}/s/{}", tokens[index]);
    let http = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();

    let page = http.get(link(0)).send().await.unwrap();
    assert_eq!(page.status(), StatusCode::OK);
    assert_headers(&page);
    assert_eq!(
        page.headers()["content-security-policy"],
        "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' blob:; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'"
    );
    let html = page.text().await.unwrap();
    for asset in ["app.js", "app.css"] {
        let path = format!("/s/_/{asset}");
        assert!(html.contains(&path));
        let res = http.get(format!("{base}{path}")).send().await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_headers(&res);
    }

    let response = http.get(format!("{}/deck", link(0))).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_headers(&response);
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({
            "title":"Batch", "source":"Pictor", "labels":{"right":"real","left":"false","up":"skip"},
            "reviewers":[], "state":"open", "answered":0, "total":2, "items":[
                {"n":0,"id":"a","caption":"At488","has_context":true,"label":null},
                {"n":1,"id":"b","caption":"","has_context":false,"label":null},
            ]
        })
    );
    for (query, mime, bytes) in [
        ("", "image/png", "front image bytes"),
        ("?context=1", "image/jpeg", "context image bytes"),
    ] {
        let res = http
            .get(format!("{}/items/0/image{query}", link(0)))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_headers(&res);
        assert_eq!(res.headers()["content-type"], mime);
        assert_eq!(res.text().await.unwrap(), bytes);
    }
    for path in ["/v1/health", "/v1/decks"] {
        assert_not_found(http.get(format!("{base}{path}")).send().await.unwrap()).await;
    }

    let answer_url = format!("{}/answers", link(0));
    for body in [
        json!({"id":"a", "label":"bogus", "name":"Pat"}),
        json!({"id":"a", "label":"real"}),
        json!({"id":"a", "label":"real", "name":"\t "}),
    ] {
        let res = http.post(&answer_url).json(&body).send().await.unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        assert_headers(&res);
    }
    let huge = http
        .post(&answer_url)
        .json(&json!({
            "id":"a", "label":"real", "name":"x".repeat(4096),
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(huge.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_headers(&huge);
    assert!(!folder.join("answers.jsonl").exists());

    let res = http
        .post(&answer_url)
        .json(&json!({
            "id":"a", "label":"real", "name":" \tPa\u{7f}t\n ",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_headers(&res);
    assert_eq!(
        res.json::<Value>().await.unwrap(),
        json!({"answered":1,"total":2,"state":"open"})
    );
    let log = fs::read_to_string(folder.join("answers.jsonl")).unwrap();
    let answer: AnswerLine = serde_json::from_str(log.lines().next().unwrap()).unwrap();
    assert_eq!(log.lines().count(), 1);
    assert_eq!(answer.by, "Pat (link)");

    client
        .call(&Request::DeckCancel {
            id: cancel_id,
            launch_id: None,
        })
        .unwrap();
    // Only the owner revokes links (this test process counts as an agent; the
    // phone test covers the owner's "Stop sharing"). A refused call changes nothing.
    let refused = client
        .call(&Request::DeckUnshare { id: unshare_id })
        .unwrap_err();
    assert!(refused.to_string().contains("only the machine owner"));
    for still in [link(4), link(5)] {
        assert_eq!(
            http.get(format!("{still}/deck"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
    }
    for unavailable in [
        format!("{base}/s/wrong"),
        link(1),
        link(2),
        link(3),
        link(6),
    ] {
        assert_not_found(
            http.get(format!("{unavailable}/deck"))
                .send()
                .await
                .unwrap(),
        )
        .await;
        assert_not_found(
            http.post(format!("{unavailable}/answers"))
                .body("{")
                .send()
                .await
                .unwrap(),
        )
        .await;
    }
    let res = http
        .post(answer_url)
        .json(&json!({
            "id":"b", "label":"false", "name":"Pat",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        res.json::<Value>().await.unwrap(),
        json!({"answered":2,"total":2,"state":"done"})
    );
    // Several annotators: the deck counts as done, yet the link keeps working,
    // and each name sees and counts only its own answers.
    let mine = |who: &str| {
        let http = http.clone();
        let url = format!("{}/deck?name={who}", link(0));
        async move {
            http.get(url)
                .send()
                .await
                .unwrap()
                .json::<Value>()
                .await
                .unwrap()
        }
    };
    let labels = |deck: &Value| -> Vec<Value> {
        deck["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["label"].clone())
            .collect()
    };
    let pat = mine("Pat").await;
    assert_eq!(
        (pat["answered"].clone(), labels(&pat)),
        (json!(2), vec![json!("real"), json!("false")])
    );
    let sam = mine("Sam").await;
    assert_eq!(
        (sam["answered"].clone(), labels(&sam)),
        (json!(0), vec![Value::Null, Value::Null])
    );
    let res = http
        .post(format!("{}/answers", link(0)))
        .json(&json!({"id":"a", "label":"false", "name":"Sam"}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        res.json::<Value>().await.unwrap(),
        json!({"answered":1,"total":2,"state":"done"})
    );
    let pat = mine("Pat").await;
    assert_eq!(labels(&pat), vec![json!("real"), json!("false")]);
    let sam = mine("Sam").await;
    assert_eq!(
        (sam["answered"].clone(), labels(&sam)),
        (json!(1), vec![json!("false"), Value::Null])
    );
    let blank = http
        .get(format!("{}/deck?name=%20", link(0)))
        .send()
        .await
        .unwrap();
    assert_eq!(blank.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        fs::metadata(&store).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let saved = fs::read_to_string(&store).unwrap();
    assert!(tokens.iter().all(|token| !saved.contains(token)));

    // There have been 10 failed lookups. The 30th still returns the common
    // 404, later wrong links get 429, and a valid link still works.
    for _ in 10..30 {
        assert_not_found(http.get(format!("{base}/s/nope")).send().await.unwrap()).await;
    }
    let limited = http.get(format!("{base}/s/nope")).send().await.unwrap();
    assert_eq!(limited.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_headers(&limited);
    assert_eq!(
        http.get(link(7)).send().await.unwrap().status(),
        StatusCode::OK
    );
    let js = http.get(format!("{base}/s/_/app.js")).send().await.unwrap();
    assert_eq!(js.status(), StatusCode::OK);
}

#[tokio::test]
async fn reviewer_lists_limit_names_and_status_reports_each_annotator() {
    let mut daemon = TestDaemon::start();
    let client = daemon.client();
    let folder = daemon.paths.data_dir.join("reviewed");
    fs::create_dir(&folder).unwrap();
    fs::write(folder.join("front.png"), b"front image bytes").unwrap();
    fs::write(
        folder.join("deck.json"),
        r#"{"title":"Spots","source":"Pictor","reviewers":["Anna","Sam"]}"#,
    )
    .unwrap();
    fs::write(
        folder.join("items.json"),
        r#"[{"id":"a","image":"front.png"},{"id":"b","image":"front.png"}]"#,
    )
    .unwrap();
    let Response::Deck { deck } = client
        .call(&Request::DeckCreate {
            folder: folder.clone(),
            labels: DeckLabels::parse("right=real,left=false,up=skip").unwrap(),
        })
        .unwrap()
    else {
        panic!("expected a deck");
    };
    assert_eq!(deck.reviewers, ["Anna", "Sam"]);

    // A duplicate reviewer is refused when the deck is opened.
    let bad = daemon.paths.data_dir.join("bad");
    fs::create_dir(&bad).unwrap();
    fs::copy(folder.join("front.png"), bad.join("front.png")).unwrap();
    fs::copy(folder.join("items.json"), bad.join("items.json")).unwrap();
    fs::write(bad.join("deck.json"), r#"{"reviewers":["Anna","anna"]}"#).unwrap();
    assert!(
        client
            .call(&Request::DeckCreate {
                folder: bad,
                labels: DeckLabels::parse("right=real,left=false").unwrap(),
            })
            .is_err()
    );

    let token = URL_SAFE_NO_PAD.encode([9u8; 32]);
    let now = now_ms();
    let store = daemon.paths.data_dir.join("deck-shares.json");
    daemon.shutdown();
    fs::write(
        &store,
        serde_json::to_vec(&json!([{
            "deck_id": deck.id,
            "token_sha256": hex::encode(styrd::auth::hash_secret(&token)),
            "created_ms": now,
            "expires_ms": now + 600_000,
        }]))
        .unwrap(),
    )
    .unwrap();
    daemon.restart();
    let Response::DeckShares {
        port: Some(port), ..
    } = client.call(&Request::DeckShares).unwrap()
    else {
        panic!("expected the share listener");
    };
    let link = format!("http://127.0.0.1:{port}/s/{token}");
    let http = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();

    let d: Value = http
        .get(format!("{link}/deck"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(d["reviewers"], json!(["Anna", "Sam"]));
    // Someone not on the list can add their own name and label too.
    let outsider = http
        .get(format!("{link}/deck?name=Eve"))
        .send()
        .await
        .unwrap();
    assert_eq!(outsider.status(), StatusCode::OK);
    let post = |name: &str, id: &str, label: &str| {
        http.post(format!("{link}/answers"))
            .json(&json!({"id": id, "label": label, "name": name}))
            .send()
    };
    // Names match the list ignoring case and are written as listed.
    for (name, id, label) in [
        ("Eve", "a", "real"),
        ("anna", "a", "real"),
        ("ANNA", "b", "skip"),
        ("Sam", "a", "false"),
    ] {
        assert_eq!(
            post(name, id, label).await.unwrap().status(),
            StatusCode::OK
        );
    }
    let log = fs::read_to_string(folder.join("answers.jsonl")).unwrap();
    let bys: Vec<String> = log
        .lines()
        .map(|l| serde_json::from_str::<AnswerLine>(l).unwrap().by)
        .collect();
    assert_eq!(
        bys,
        ["Eve (link)", "Anna (link)", "Anna (link)", "Sam (link)"]
    );

    let Response::Deck { deck: status } = client
        .call(&Request::DeckStatus {
            id: deck.id.clone(),
        })
        .unwrap()
    else {
        panic!("expected a deck");
    };
    let progress: Vec<_> = status
        .annotators
        .iter()
        .map(|a| (a.by.as_str(), a.answered, a.total, a.done))
        .collect();
    // Eve shows in the progress but only the listed reviewers keep the deck open.
    assert_eq!(
        progress,
        [
            ("Anna (link)", 2, 2, true),
            ("Eve (link)", 1, 2, false),
            ("Sam (link)", 1, 2, false)
        ]
    );
    assert_eq!(status.pending, Some(vec!["Sam".to_string()]));
    // Anna has labelled every card, but the deck waits for Sam: it stays open,
    // and its count is the reviewers' average (Anna 2, Sam 1: 1 of 2).
    assert_eq!(status.state, DeckState::Open);
    assert_eq!(status.answered, 1);
    assert_eq!(
        post("Sam", "b", "real").await.unwrap().status(),
        StatusCode::OK
    );
    let Response::Deck { deck: status } = client
        .call(&Request::DeckStatus {
            id: deck.id.clone(),
        })
        .unwrap()
    else {
        panic!("expected a deck");
    };
    assert_eq!(status.state, DeckState::Done);
    assert_eq!(status.answered, 2);
    assert_eq!(status.pending, Some(vec![]));
    // The plain deck list stays cheap: no per-annotator fields.
    let Response::Decks { decks } = client.call(&Request::DeckList).unwrap() else {
        panic!("expected decks");
    };
    let listed = decks.iter().find(|d| d.id == deck.id).unwrap();
    assert!(listed.annotators.is_empty() && listed.pending.is_none());
}

#[tokio::test]
async fn a_team_page_lists_decks_by_source_and_opens_only_those() {
    let mut daemon = TestDaemon::start();
    let client = daemon.client();
    let make = |name: &str, source: &str| {
        let folder = daemon.paths.data_dir.join(name);
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("front.png"), b"front image bytes").unwrap();
        fs::write(
            folder.join("deck.json"),
            json!({"title": name, "source": source}).to_string(),
        )
        .unwrap();
        fs::write(
            folder.join("items.json"),
            r#"[{"id":"a","image":"front.png"},{"id":"b","image":"front.png"}]"#,
        )
        .unwrap();
        let Response::Deck { deck } = client
            .call(&Request::DeckCreate {
                folder,
                labels: DeckLabels::parse("right=real,left=false").unwrap(),
            })
            .unwrap()
        else {
            panic!("expected a deck");
        };
        deck.id
    };
    let point = make("point", "Pictor");
    let panorama = make("panorama", "Pictor 2");
    let other = make("other", "Elsewhere");

    let now = now_ms();
    let board_token = URL_SAFE_NO_PAD.encode([21u8; 32]);
    let deck_token = URL_SAFE_NO_PAD.encode([22u8; 32]);
    let hash = |t: &str| hex::encode(styrd::auth::hash_secret(t));
    let entries = json!([
        {
            "deck_id": "board",
            "token_sha256": hash(&board_token),
            "created_ms": now - 60_000,
            "expires_ms": now + 600_000,
            "board": {
                "title": "Pictor decks",
                "theme": "haga",
                "groups": [
                    {"source": "Pictor", "label": "Point"},
                    {"source": "Pictor 2", "label": "Panorama"}
                ]
            }
        },
        {
            "deck_id": point,
            "token_sha256": hash(&deck_token),
            "created_ms": now - 60_000,
            "expires_ms": now + 600_000
        }
    ]);
    let store = daemon.paths.data_dir.join("deck-shares.json");
    daemon.shutdown();
    fs::write(&store, serde_json::to_vec(&entries).unwrap()).unwrap();
    daemon.restart();
    let Response::DeckShares {
        port: Some(port), ..
    } = client.call(&Request::DeckShares).unwrap()
    else {
        panic!("expected the deck share listener");
    };
    let base = format!("http://127.0.0.1:{port}/s/{board_token}");
    let http = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();

    let page = http.get(&base).send().await.unwrap();
    assert_eq!(page.status(), StatusCode::OK);
    assert!(page.text().await.unwrap().contains("/s/_/board.js"));
    let js = http
        .get(format!("http://127.0.0.1:{port}/s/_/board.js"))
        .send()
        .await
        .unwrap();
    assert_eq!(js.status(), StatusCode::OK);

    let board = |name: &'static str| {
        let http = http.clone();
        let url = format!("{base}/board?name={name}");
        async move {
            http.get(url)
                .send()
                .await
                .unwrap()
                .json::<Value>()
                .await
                .unwrap()
        }
    };
    let b = board("Marco").await;
    assert_eq!(b["title"], "Pictor decks");
    assert_eq!(b["theme"], "haga");
    assert_eq!(b["groups"][0]["label"], "Point");
    assert_eq!(b["groups"][0]["decks"][0]["id"], point.as_str());
    assert_eq!(b["groups"][1]["label"], "Panorama");
    assert_eq!(b["groups"][1]["decks"][0]["id"], panorama.as_str());
    assert_eq!(b["groups"][1]["decks"].as_array().unwrap().len(), 1);
    assert_eq!(b["groups"][0]["decks"][0]["answered"], 0);

    // A deck on the page opens, takes answers and shows them on the page.
    let deck = http.get(format!("{base}/d/{point}")).send().await.unwrap();
    assert!(deck.text().await.unwrap().contains("/s/_/app.js"));
    let image = http
        .get(format!("{base}/d/{point}/items/0/image"))
        .send()
        .await
        .unwrap();
    assert_eq!(image.status(), StatusCode::OK);
    let res = http
        .post(format!("{base}/d/{point}/answers"))
        .json(&json!({"id": "a", "label": "real", "name": "Marco"}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(board("Marco").await["groups"][0]["decks"][0]["answered"], 1);
    assert_eq!(board("Eve").await["groups"][0]["decks"][0]["answered"], 0);
    let d: Value = http
        .get(format!("{base}/d/{point}/deck?name=Marco"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(d["answered"], 1);

    // Decks from other sources, and the page's own deck routes, are not reachable.
    assert_not_found(
        http.get(format!("{base}/d/{other}/deck"))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_not_found(http.get(format!("{base}/deck")).send().await.unwrap()).await;
    // A single deck's link doesn't open a team page or other decks.
    let single = format!("http://127.0.0.1:{port}/s/{deck_token}");
    assert_eq!(
        http.get(format!("{single}/deck"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_not_found(http.get(format!("{single}/board")).send().await.unwrap()).await;
    assert_not_found(
        http.get(format!("{single}/d/{panorama}/deck"))
            .send()
            .await
            .unwrap(),
    )
    .await;

    // Only the owner turns team pages off; a refused call leaves the page up.
    assert!(
        client
            .call(&Request::DeckUnshare { id: "board".into() })
            .is_err()
    );
    assert_eq!(
        http.get(format!("{base}/board"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
}
