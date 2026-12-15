use super::{Http, string};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::time::Duration;
use styr_core::mail::Provider;
use subtle::ConstantTimeEq;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::oneshot,
    time::{Instant, sleep, timeout, timeout_at},
};

pub(super) const GMAIL_SCOPE: &str = "https://www.googleapis.com/auth/gmail.readonly";
pub(super) const GRAPH_SCOPE: &str = "Mail.Read offline_access";
const GMAIL_SIGN_IN: Duration = Duration::from_secs(300);

#[derive(Serialize, Deserialize)]
pub(super) struct Credentials {
    pub client_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant: Option<String>,
    pub refresh_token: String,
}

#[derive(Deserialize)]
pub(super) struct Tokens {
    pub access_token: String,
    pub refresh_token: Option<String>,
}

pub(super) struct Flow {
    pub expires: Instant,
    method: Method,
}

enum Method {
    Gmail {
        credentials: Credentials,
        code: oneshot::Receiver<Result<String>>,
        redirect: String,
        verifier: String,
    },
    Outlook {
        credentials: Credentials,
        address: String,
        device_code: String,
        interval: Duration,
    },
}

#[derive(Deserialize)]
struct DeviceCode {
    device_code: String,
    user_code: String,
    verification_uri: String,
    expires_in: u64,
    #[serde(default = "poll_seconds")]
    interval: u64,
}

fn poll_seconds() -> u64 {
    5
}

pub(super) fn nonce() -> String {
    URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>())
}

impl Flow {
    pub async fn gmail(
        http: &Http,
        client_id: String,
        secret: String,
        ports: &crate::api::preview::Ports,
    ) -> Result<(Self, String)> {
        ensure!(
            !client_id.trim().is_empty() && !secret.trim().is_empty(),
            "Gmail needs a desktop OAuth client ID and secret"
        );
        let (listener, port) = ports
            .bind((std::net::Ipv4Addr::LOCALHOST, 0).into())
            .await
            .context("opening Gmail's loopback callback")?;
        let redirect = format!("http://127.0.0.1:{}/", listener.local_addr()?.port());
        let verifier = nonce();
        let state = nonce();
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let mut url = http.gmail_auth_url()?;
        url.query_pairs_mut().extend_pairs([
            ("client_id", client_id.as_str()),
            ("redirect_uri", &redirect),
            ("response_type", "code"),
            ("scope", GMAIL_SCOPE),
            ("access_type", "offline"),
            ("prompt", "consent"),
            ("state", &state),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
        ]);
        let credentials = Credentials {
            client_id,
            client_secret: Some(secret),
            tenant: None,
            refresh_token: String::new(),
        };
        let expires = Instant::now() + GMAIL_SIGN_IN;
        let code = spawn_callback(listener, port, state, expires);
        Ok((
            Self {
                expires,
                method: Method::Gmail {
                    credentials,
                    code,
                    redirect,
                    verifier,
                },
            },
            url.into(),
        ))
    }

    pub async fn outlook(
        http: &Http,
        client_id: String,
        tenant: String,
        address: String,
    ) -> Result<(Self, String, String)> {
        ensure!(
            !client_id.trim().is_empty(),
            "Outlook needs an Entra application client ID"
        );
        ensure!(
            !tenant.is_empty()
                && tenant.len() <= 255
                && tenant
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.'))
                && tenant != "."
                && tenant != "..",
            "invalid Entra tenant"
        );
        let address = super::account_address(&address)?;
        let url = http.graph_device_url(&tenant)?;
        let response = http
            .client
            .post(url)
            .form(&[("client_id", &*client_id), ("scope", GRAPH_SCOPE)])
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("could not reach Microsoft sign-in"))?;
        ensure!(
            response.status().is_success(),
            "Microsoft device sign-in returned HTTP {}",
            response.status().as_u16()
        );
        let challenge: DeviceCode = response
            .json()
            .await
            .map_err(|_| anyhow::anyhow!("invalid Microsoft device sign-in reply"))?;
        let url = super::https_or_loopback(&challenge.verification_uri)?;
        let credentials = Credentials {
            client_id,
            client_secret: None,
            tenant: Some(tenant),
            refresh_token: String::new(),
        };
        Ok((
            Self {
                expires: Instant::now() + Duration::from_secs(challenge.expires_in.min(900)),
                method: Method::Outlook {
                    credentials,
                    address,
                    device_code: challenge.device_code,
                    interval: Duration::from_secs(challenge.interval.clamp(1, 900)),
                },
            },
            url.into(),
            super::line(&challenge.user_code, 64),
        ))
    }

    pub async fn complete(
        self,
        http: &Http,
    ) -> Result<(Provider, Option<String>, Credentials, String)> {
        timeout_at(self.expires, async {
            let (provider, address, mut credentials, tokens) = match self.method {
                Method::Gmail {
                    credentials,
                    code,
                    redirect,
                    verifier,
                } => {
                    let code = code.await.context("Gmail callback closed")??;
                    let tokens = exchange(
                        http,
                        Provider::Gmail,
                        &credentials,
                        &[
                            ("grant_type", "authorization_code"),
                            ("code", &code),
                            ("code_verifier", &verifier),
                            ("redirect_uri", &redirect),
                        ],
                    )
                    .await?
                    .tokens()?;
                    (Provider::Gmail, None, credentials, tokens)
                }
                Method::Outlook {
                    credentials,
                    address,
                    device_code,
                    mut interval,
                } => {
                    let tokens = loop {
                        sleep(interval).await;
                        let reply = exchange(
                            http,
                            Provider::Outlook,
                            &credentials,
                            &[
                                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                                ("device_code", &device_code),
                            ],
                        )
                        .await?;
                        match string(&reply.value["error"]) {
                            "authorization_pending" => continue,
                            "slow_down" => interval += Duration::from_secs(5),
                            _ => break reply.tokens()?,
                        }
                    };
                    (Provider::Outlook, Some(address), credentials, tokens)
                }
            };
            credentials.refresh_token = tokens
                .refresh_token
                .filter(|s| !s.is_empty())
                .context("mail sign-in did not grant offline access")?;
            Ok((provider, address, credentials, tokens.access_token))
        })
        .await
        .context("mail sign-in expired")?
    }
}

pub(super) fn spawn_callback(
    listener: TcpListener,
    port: crate::api::preview::PortGuard,
    state: String,
    expires: Instant,
) -> oneshot::Receiver<Result<String>> {
    let (mut send, receive) = oneshot::channel();
    tokio::spawn(async move {
        let _port = port;
        tokio::select! {
            _ = send.closed() => {}
            result = timeout_at(expires, callback(listener, &state)) => {
                let _ = send.send(result.context("Gmail sign-in expired").and_then(|code| code));
            }
        }
    });
    receive
}

async fn callback(listener: TcpListener, state: &str) -> Result<String> {
    loop {
        let (mut stream, _) = listener.accept().await?;
        let reply = timeout(Duration::from_secs(2), callback_path(&mut stream)).await;
        let params = reply
            .ok()
            .flatten()
            .and_then(|path| Url::parse(&format!("http://127.0.0.1{path}")).ok());
        let mut code = None;
        let mut denied = false;
        let matched = params.filter(|url| url.path() == "/").is_some_and(|url| {
            let mut matching_state = false;
            for (key, value) in url.query_pairs() {
                match &*key {
                    "state" => {
                        matching_state = bool::from(value.as_bytes().ct_eq(state.as_bytes()))
                    }
                    "code" if !value.is_empty() => code = Some(value.into_owned()),
                    "error" => denied = true,
                    _ => {}
                }
            }
            matching_state
        });
        let (status, page) = if matched && code.is_some() && !denied {
            ("200 OK", "Gmail sign-in received. You can close this tab.")
        } else {
            ("400 Bad Request", "Gmail sign-in could not be completed.")
        };
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{page}",
            page.len()
        );
        let _ = timeout(
            Duration::from_secs(2),
            stream.write_all(response.as_bytes()),
        )
        .await;
        if matched {
            ensure!(!denied, "Gmail sign-in was declined");
            return code.context("Gmail sign-in returned no authorization code");
        }
    }
}

async fn callback_path(stream: &mut TcpStream) -> Option<String> {
    let mut buffer = [0; 8192];
    let mut used = 0;
    while used < buffer.len() {
        let read = stream.read(&mut buffer[used..]).await.ok()?;
        if read == 0 {
            return None;
        }
        used += read;
        if buffer[..used].windows(4).any(|w| w == b"\r\n\r\n") {
            let request = std::str::from_utf8(&buffer[..used]).ok()?;
            let first = request.lines().next()?;
            let target = first
                .strip_prefix("GET ")?
                .split_ascii_whitespace()
                .next()?;
            return target.starts_with('/').then(|| target.to_owned());
        }
    }
    None
}

struct TokenReply {
    status: reqwest::StatusCode,
    value: serde_json::Value,
}

impl TokenReply {
    fn tokens(self) -> Result<Tokens> {
        if !self.status.is_success() {
            match string(&self.value["error"]) {
                "invalid_grant" | "expired_token" => {
                    bail!("mail authorization expired; add the account again")
                }
                "access_denied" | "authorization_declined" => bail!("mail sign-in was declined"),
                _ => bail!("mail authorization returned HTTP {}", self.status.as_u16()),
            }
        }
        let tokens: Tokens = serde_json::from_value(self.value)
            .map_err(|_| anyhow::anyhow!("invalid mail authorization reply"))?;
        ensure!(
            !tokens.access_token.is_empty(),
            "mail authorization returned an empty access token"
        );
        Ok(tokens)
    }
}

async fn exchange(
    http: &Http,
    provider: Provider,
    creds: &Credentials,
    params: &[(&str, &str)],
) -> Result<TokenReply> {
    let url = http.token_url(provider, creds.tenant.as_deref().unwrap_or("common"))?;
    let mut form = params.to_vec();
    form.push(("client_id", &creds.client_id));
    if let Some(secret) = creds.client_secret.as_deref() {
        form.push(("client_secret", secret));
    }
    let response = http
        .client
        .post(url)
        .form(&form)
        .send()
        .await
        .map_err(|_| anyhow::anyhow!("could not reach mail authorization server"))?;
    let status = response.status();
    let value = response.json().await.map_err(|_| {
        anyhow::anyhow!(
            "invalid mail authorization reply (HTTP {})",
            status.as_u16()
        )
    })?;
    Ok(TokenReply { status, value })
}

pub(super) async fn refresh(
    http: &Http,
    provider: Provider,
    creds: &Credentials,
) -> Result<Tokens> {
    let mut params = vec![
        ("grant_type", "refresh_token"),
        ("refresh_token", creds.refresh_token.as_str()),
    ];
    if provider == Provider::Outlook {
        params.push(("scope", GRAPH_SCOPE));
    }
    exchange(http, provider, creds, &params).await?.tokens()
}
