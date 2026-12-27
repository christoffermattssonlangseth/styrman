//! A fake app client for the app API (docs/apps.md): pairs with a code and a
//! PKCE verifier over HTTP, then talks `/v1/app/ws` with its token.

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::time::Duration;
use styr_core::app_api::{AppPairResponse, AppServerMsg};
use tokio_tungstenite::tungstenite::{self, Message, client::IntoClientRequest};

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// A PKCE verifier (43+ characters) and its S256 challenge.
pub fn pkce(seed: &str) -> (String, String) {
    let verifier = format!("{seed:-<48}");
    let challenge = styrd::auth::pkce_challenge(&verifier);
    (verifier, challenge)
}

/// `POST {base}/v1/app/pair` → (HTTP status, body).
pub async fn pair(base: &str, code: &str, verifier: Option<&str>) -> (u16, Value) {
    let mut body = json!({"code": code});
    if let Some(v) = verifier {
        body["verifier"] = v.into();
    }
    let r = reqwest::Client::new()
        .post(format!("{base}/v1/app/pair"))
        .json(&body)
        .send()
        .await
        .expect("pair request");
    let status = r.status().as_u16();
    (status, r.json().await.unwrap_or(Value::Null))
}

pub struct FakeApp {
    ws: Ws,
    pub token: String,
}

impl FakeApp {
    /// Pair and connect: `base` is `http://host:port`.
    pub async fn paired(base: &str, code: &str, verifier: Option<&str>) -> (Self, AppPairResponse) {
        let (status, body) = pair(base, code, verifier).await;
        assert_eq!(status, 200, "pairing failed: {body}");
        let paired: AppPairResponse = serde_json::from_value(body).unwrap();
        let app = Self::connect(base, &paired.token).await.expect("connect");
        (app, paired)
    }

    pub async fn connect(base: &str, token: &str) -> Result<Self, tungstenite::Error> {
        let url = format!("{}/v1/app/ws", base.replacen("http", "ws", 1));
        let mut req = url.into_client_request()?;
        req.headers_mut()
            .insert("authorization", format!("Bearer {token}").parse().unwrap());
        let (ws, _) = tokio_tungstenite::connect_async(req).await?;
        Ok(Self {
            ws,
            token: token.into(),
        })
    }

    pub async fn send(&mut self, v: Value) {
        self.ws
            .send(Message::Text(v.to_string().into()))
            .await
            .expect("send");
    }

    /// The next message (5 s), or None once the socket is closed. Types and kinds it
    /// doesn't know are skipped, as docs/apps.md asks of every client.
    pub async fn next(&mut self) -> Option<AppServerMsg> {
        loop {
            let msg = tokio::time::timeout(Duration::from_secs(5), self.ws.next())
                .await
                .expect("timed out waiting for the daemon");
            match msg {
                None | Some(Err(_)) | Some(Ok(Message::Close(_))) => return None,
                Some(Ok(Message::Text(t))) => match serde_json::from_str(t.as_str()) {
                    Ok(msg) => return Some(msg),
                    Err(e) if e.to_string().contains("unknown variant") => {}
                    Err(e) => panic!("{e}: {t}"),
                },
                Some(Ok(_)) => {}
            }
        }
    }

    /// The raw JSON of the next text message.
    pub async fn next_json(&mut self) -> Value {
        loop {
            let msg = tokio::time::timeout(Duration::from_secs(5), self.ws.next())
                .await
                .expect("timed out waiting for the daemon")
                .expect("closed")
                .expect("socket error");
            if let Message::Text(t) = msg {
                return serde_json::from_str(t.as_str()).unwrap();
            }
        }
    }

    /// Messages until one matches `pick`.
    pub async fn until(&mut self, mut pick: impl FnMut(&AppServerMsg) -> bool) -> AppServerMsg {
        loop {
            let m = self.next().await.expect("closed while waiting");
            if pick(&m) {
                return m;
            }
        }
    }

    /// True once the daemon closes the socket (within 5 s).
    pub async fn closed(&mut self) -> bool {
        loop {
            match tokio::time::timeout(Duration::from_secs(5), self.ws.next()).await {
                Err(_) => return false,
                Ok(None | Some(Err(_)) | Some(Ok(Message::Close(_)))) => return true,
                Ok(Some(Ok(_))) => {}
            }
        }
    }
}
