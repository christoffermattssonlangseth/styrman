//! Preview over the real phone HTTP routes, with temporary daemon state.

mod common;

use axum::body::{Body, Bytes};
use axum::extract::{Request as HttpRequest, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response as HttpResponse};
use reqwest::{Client, Method, RequestBuilder};
use std::net::Ipv6Addr;
use std::sync::{Arc, Mutex};
use styr_core::audit::AuditKind;
use styr_core::ipc::{Request, Response};
use styr_core::phone::PairResponse;
use tokio::net::TcpListener;

type Requests = Arc<Mutex<Vec<(Method, String, HeaderMap)>>>;

async fn upstream(State(seen): State<Requests>, request: HttpRequest) -> HttpResponse {
    let path = request.uri().path();
    seen.lock().unwrap().push((
        request.method().clone(),
        request.uri().to_string(),
        request.headers().clone(),
    ));
    match path {
        "/dir/relative" => (StatusCode::FOUND, [("location", "../landing?v=1")]).into_response(),
        "/absolute" => {
            let port = request.headers()["host"]
                .to_str()
                .unwrap()
                .split(':')
                .next_back()
                .unwrap();
            (
                StatusCode::TEMPORARY_REDIRECT,
                [("location", format!("http://127.0.0.1:{port}/landing"))],
            )
                .into_response()
        }
        "/new-port" => (
            StatusCode::MOVED_PERMANENTLY,
            [("location", "http://localhost:3010/landing")],
        )
            .into_response(),
        "/external" => (
            StatusCode::FOUND,
            [("location", "https://example.test/landing")],
        )
            .into_response(),
        "/large" => {
            let chunk = Bytes::from(vec![b'x'; 1024 * 1024]);
            let stream = futures_util::stream::iter(
                (0..26).map(move |_| Ok::<_, std::io::Error>(chunk.clone())),
            );
            HttpResponse::new(Body::from_stream(stream))
        }
        _ => (
            [
                ("content-type", "text/plain"),
                ("content-length", "7"),
                ("content-encoding", "identity"),
                ("cache-control", "no-cache"),
                ("etag", "\"dev\""),
                ("set-cookie", "secret=server"),
                ("x-upstream-private", "secret"),
            ],
            "preview",
        )
            .into_response(),
    }
}

fn request(client: &Client, method: Method, base: &str, port: u16, path: &str) -> RequestBuilder {
    let mut url = reqwest::Url::parse(&format!("{base}/v1/preview")).unwrap();
    url.query_pairs_mut()
        .append_pair("port", &port.to_string())
        .append_pair("path", path);
    client.request(method, url)
}

#[tokio::test]
async fn proxies_http_without_credentials_or_redirect_following() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Requests::default();
    let app = axum::Router::new()
        .fallback(upstream)
        .with_state(seen.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let daemon = common::Daemon::start_with_adapters(vec![]).await;
    let (url, token) = common::paired_phone(&daemon).await;
    let base = common::http_base(&url);
    let client = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let send = |method, path| request(&client, method, &base, port, path).bearer_auth(&token);
    let headers = [
        ("accept", "text/plain"),
        ("accept-language", "sv"),
        ("range", "bytes=0-6"),
        ("if-none-match", "\"earlier\""),
        ("if-modified-since", "Tue, 01 Dec 2026 10:00:00 GMT"),
    ];
    let mut get = send(Method::GET, "/hello?one=two&three=%26")
        .header("cookie", "secret=phone")
        .header("accept-encoding", "gzip")
        .header("x-private", "secret");
    for (name, value) in headers {
        get = get.header(name, value);
    }
    let result = get.send().await.unwrap();
    assert_eq!(result.status(), 200);
    assert_eq!(result.headers()["content-type"], "text/plain");
    assert_eq!(result.headers()["content-length"], "7");
    assert_eq!(result.headers()["cache-control"], "no-cache");
    assert_eq!(result.headers()["etag"], "\"dev\"");
    assert_eq!(result.headers()["x-content-type-options"], "nosniff");
    assert!(!result.headers().contains_key("set-cookie"));
    assert!(!result.headers().contains_key("content-encoding"));
    assert!(!result.headers().contains_key("x-upstream-private"));
    assert_eq!(result.text().await.unwrap(), "preview");

    let result = send(Method::HEAD, "/hello").send().await.unwrap();
    assert_eq!(result.status(), 200);
    assert_eq!(result.headers()["content-length"], "7");
    assert!(result.bytes().await.unwrap().is_empty());
    assert_eq!(
        send(Method::POST, "/hello").send().await.unwrap().status(),
        405
    );

    for (path, status, location, new_port) in [
        ("/dir/relative", 302, "/landing?v=1", None),
        ("/absolute", 307, "/landing", None),
        ("/new-port", 301, "/landing", Some("3010")),
        ("/external", 302, "https://example.test/landing", None),
    ] {
        let result = send(Method::GET, path).send().await.unwrap();
        assert_eq!(result.status(), status);
        assert_eq!(result.headers()["location"], location);
        assert_eq!(
            result
                .headers()
                .get("x-styr-preview-port")
                .map(|v| v.to_str().unwrap()),
            new_port,
        );
    }
    {
        let seen = seen.lock().unwrap();
        assert_eq!(
            seen.len(),
            6,
            "only the GET, HEAD and four redirects reached the server"
        );
        let (method, uri, forwarded) = &seen[0];
        assert_eq!(*method, Method::GET);
        assert_eq!(uri, "/hello?one=two&three=%26");
        assert_eq!(forwarded["host"], format!("localhost:{port}"));
        assert_eq!(forwarded["accept-encoding"], "identity");
        for (name, value) in headers {
            assert_eq!(forwarded[name], value);
        }
        for name in ["authorization", "cookie", "x-private"] {
            assert!(!forwarded.contains_key(name), "{name}");
        }
        assert_eq!(seen[1].0, Method::HEAD);
    }

    let result = send(Method::GET, "/large").send().await.unwrap();
    assert_eq!(result.status(), 502);
    assert!(result.text().await.unwrap().contains("exceeds 25 MiB"));

    let Response::Audit { entries } = daemon
        .call(Request::Audit {
            since_ms: 0,
            limit: 50,
            person: None,
        })
        .await
    else {
        panic!("missing audit log");
    };
    let previews: Vec<_> = entries
        .iter()
        .filter(|e| e.kind == AuditKind::Preview)
        .collect();
    assert_eq!(previews.len(), 1);
    assert_eq!(previews[0].detail, format!("previewed port {port}"));
    assert!(previews[0].device_id.is_some());
    daemon.stop().await;
    server.abort();
}

async fn team_token(daemon: &common::Daemon, role: &str) -> String {
    let Response::PersonAdded { person } = daemon
        .call(Request::AddPerson {
            name: role.into(),
            role: role.into(),
        })
        .await
    else {
        panic!("could not add {role}");
    };
    let Response::Pairing { code, urls, .. } = daemon
        .call(Request::CreatePairingFor { person: person.id })
        .await
    else {
        panic!("could not pair {role}");
    };
    let paired: PairResponse = common::pair(daemon, &common::http_base(&urls[0]), &code)
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    paired.token
}

#[tokio::test]
async fn enforces_owner_and_target_restrictions() {
    let canary = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let lan_port = canary.local_addr().unwrap().port();
    let config = styrd::api::ApiConfig {
        lan: true,
        lan_port,
        ..styrd::api::ApiConfig::loopback_ephemeral()
    };
    let daemon = common::Daemon::start_with_config(config, vec![]).await;
    let (url, _) = common::paired_phone(&daemon).await;
    let base = common::http_base(&url);
    let phone_port = reqwest::Url::parse(&base).unwrap().port().unwrap();
    let Response::DeckShares {
        port: Some(share_port),
        ..
    } = daemon.call(Request::DeckShares).await
    else {
        panic!("missing deck share port");
    };
    let owner = team_token(&daemon, "owner").await;
    assert!(matches!(
        daemon
            .call(Request::SetTeamMode {
                mode: "team".into()
            })
            .await,
        Response::TeamMode { .. }
    ));
    let member = team_token(&daemon, "member").await;
    let viewer = team_token(&daemon, "viewer").await;
    let unused = TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let client = Client::builder().no_proxy().build().unwrap();
    let get = |port, path| request(&client, Method::GET, &base, port, path);
    assert_eq!(get(unused, "/").send().await.unwrap().status(), 401);
    assert_eq!(
        get(unused, "/")
            .bearer_auth("invalid")
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    for token in [&member, &viewer] {
        assert_eq!(
            get(unused, "/")
                .bearer_auth(token)
                .send()
                .await
                .unwrap()
                .status(),
            403
        );
    }
    for port in [phone_port, lan_port, share_port] {
        assert_eq!(
            get(port, "/")
                .bearer_auth(&owner)
                .send()
                .await
                .unwrap()
                .status(),
            403,
            "port {port}"
        );
    }
    assert_eq!(
        get(1023, "/")
            .bearer_auth(&owner)
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
    let long_path = format!("/{}", "x".repeat(4096));
    for path in [
        "http://x",
        "//evil",
        "/bad\r\nheader",
        "/\\evil",
        "/#fragment",
        &long_path,
    ] {
        assert_eq!(
            get(unused, path)
                .bearer_auth(&owner)
                .send()
                .await
                .unwrap()
                .status(),
            400,
            "{path}"
        );
    }
    let result = get(unused, "/").bearer_auth(&owner).send().await.unwrap();
    assert_eq!(result.status(), 502);
    assert_eq!(
        result.text().await.unwrap(),
        format!("nothing is listening on port {unused}")
    );
    daemon.stop().await;
}

#[tokio::test]
async fn tries_ipv6_when_ipv4_refuses_the_connection() {
    let listener = TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = axum::Router::new().fallback(|| async { "only on IPv6" });
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let daemon = common::Daemon::start_with_adapters(vec![]).await;
    let (url, token) = common::paired_phone(&daemon).await;
    let client = Client::builder().no_proxy().build().unwrap();
    let result = request(&client, Method::GET, &common::http_base(&url), port, "/")
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    assert_eq!(result.status(), 200);
    assert_eq!(result.text().await.unwrap(), "only on IPv6");
    daemon.stop().await;
    server.abort();
}
