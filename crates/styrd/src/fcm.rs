use crate::push::{Notification, RELAY_MAX_BODY, RELAY_MAX_TITLE, SendResult, shorten};
use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::Path;
use std::time::{Duration, Instant};
use styr_core::event::now_ms;
use styr_core::paths::FCM_KEY_FILE;

const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const SCOPE: &str = "https://www.googleapis.com/auth/firebase.messaging";

#[derive(Deserialize)]
struct ServiceAccount {
    project_id: String,
    client_email: String,
    private_key: String,
}

#[derive(Deserialize)]
struct AccessToken {
    access_token: String,
    expires_in: u64,
}

pub(crate) struct Fcm {
    project: String,
    email: String,
    key: jsonwebtoken::EncodingKey,
    access: tokio::sync::Mutex<Option<(String, Instant)>>,
}

impl Fcm {
    pub(crate) fn load(dir: &Path) -> Result<Option<Self>> {
        let path = dir.join(FCM_KEY_FILE);
        if !path.exists() {
            return Ok(None);
        }
        let account: ServiceAccount =
            serde_json::from_slice(&std::fs::read(path)?).context("reading FCM service account")?;
        anyhow::ensure!(
            !account.project_id.is_empty()
                && account
                    .project_id
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-'),
            "invalid Firebase project_id"
        );
        let key = jsonwebtoken::EncodingKey::from_rsa_pem(account.private_key.as_bytes())
            .context("invalid FCM service account RSA key")?;
        Ok(Some(Self {
            project: account.project_id,
            email: account.client_email,
            key,
            access: Default::default(),
        }))
    }

    async fn access_token(&self, client: &reqwest::Client) -> Result<String> {
        let mut cache = self.access.lock().await;
        if let Some((token, expires)) = cache.as_ref()
            && Instant::now() < *expires
        {
            return Ok(token.clone());
        }
        let now = now_ms() / 1000;
        let assertion = jsonwebtoken::encode(
            &jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256),
            &json!({"iss": self.email, "aud": TOKEN_URL, "scope": SCOPE, "iat": now, "exp": now + 3600}),
            &self.key,
        )
        .context("signing service account JWT")?;
        let token: AccessToken = client
            .post(TOKEN_URL)
            .form(&[
                ("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"),
                ("assertion", assertion.as_str()),
            ])
            .send()
            .await
            .context("requesting OAuth token")?
            .error_for_status()
            .context("Google rejected the service account")?
            .json()
            .await
            .context("reading OAuth token")?;
        *cache = Some((
            token.access_token.clone(),
            Instant::now() + Duration::from_secs(token.expires_in.min(3600).saturating_sub(60)),
        ));
        Ok(token.access_token)
    }

    pub(crate) async fn send(
        &self,
        client: &reqwest::Client,
        token: &str,
        n: &Notification,
        machine: &str,
    ) -> Result<SendResult> {
        let access = self.access_token(client).await?;
        let response = client
            .post(format!(
                "https://fcm.googleapis.com/v1/projects/{}/messages:send",
                self.project
            ))
            .bearer_auth(access)
            .json(&message(token, n, machine))
            .send()
            .await?;
        let status = response.status();
        if status.is_success() {
            return Ok(SendResult::Sent);
        }
        let body: Value = response.json().await.unwrap_or_default();
        Ok(failure(status.as_u16(), &body))
    }
}

fn message(token: &str, n: &Notification, machine: &str) -> Value {
    let mut android = json!({"priority": "high", "ttl": "3600s"});
    if let Some(collapse) = &n.collapse_id {
        android["collapse_key"] = collapse.as_str().into();
    }
    json!({"message": {"token": token, "data": data(n, machine, false), "android": android}})
}

fn failure(status: u16, body: &Value) -> SendResult {
    let unregistered = body["error"]["details"].as_array().is_some_and(|details| {
        details
            .iter()
            .any(|detail| detail["errorCode"] == "UNREGISTERED")
    });
    if status == 404 || unregistered {
        SendResult::BadToken("UNREGISTERED".into())
    } else {
        SendResult::Failed(format!("FCM: HTTP {status}"))
    }
}

pub(crate) fn data(n: &Notification, machine: &str, relay: bool) -> Value {
    let (title, body) = if relay {
        let body = if n.category == Some("NIGHT") {
            "Open Styrman for the result."
        } else {
            &n.body
        };
        (
            shorten(&n.title, RELAY_MAX_TITLE),
            shorten(body, RELAY_MAX_BODY),
        )
    } else {
        (n.title.clone(), n.body.clone())
    };
    let mut data = json!({
        "title": title,
        "body": body,
        "category": n.category.unwrap_or(""),
        "session": n.session.as_ref().map_or("", |s| s.as_str()),
        "machine": machine,
    });
    if let Some(request) = &n.request {
        data["request"] = request.as_str().into();
    }
    data
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_only_message_preserves_navigation_and_delivery_options() {
        let n = Notification {
            title: "Codex · styrman".into(),
            body: "Needs your approval".into(),
            category: Some("PERMISSION"),
            session: Some("S".into()),
            request: Some("r1".into()),
            collapse_id: Some("perm-S".into()),
        };
        assert_eq!(
            message("Token:ABC", &n, "Mac"),
            json!({"message": {
                "token": "Token:ABC",
                "data": {
                    "title": "Codex · styrman", "body": "Needs your approval", "category": "PERMISSION",
                    "session": "S", "request": "r1", "machine": "Mac"
                },
                "android": {"priority": "high", "ttl": "3600s", "collapse_key": "perm-S"}
            }})
        );
    }

    #[test]
    fn only_unregistered_or_not_found_invalidates_registration() {
        let body = json!({"error": {"details": [{"errorCode": "UNREGISTERED"}]}});
        assert!(matches!(failure(400, &body), SendResult::BadToken(_)));
        assert!(matches!(
            failure(404, &Value::Null),
            SendResult::BadToken(_)
        ));
        assert!(matches!(failure(403, &Value::Null), SendResult::Failed(_)));
    }
}
