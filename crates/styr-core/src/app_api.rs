//! Styrman for other apps (`/v1/app/…`, docs/apps.md): the wire types of the app
//! API, separate from the phone protocol.
//!
//! An app (first: Lunta) pairs once for one folder and the agents Claude and Codex.
//! Its token can list, read, start, steer and answer only sessions in that folder.
//! The messages here are a translation of the daemon's own events, kept small and
//! stable: additive only, unknown `type`s and `kind`s are for clients to ignore.

use crate::event::TimestampMs;
use crate::ids::{AgentKind, RequestId, SessionId};
use crate::status::SessionStatus;
use serde::{Deserialize, Serialize};

/// The app API's version, in `hello` and the pairing reply.
pub const APP_API: u32 = 1;

/// What this daemon's app API offers, in the server `hello`.
pub const APP_FEATURES: &[&str] = &[
    "list",
    "start",
    "send",
    "answer",
    "stop",
    "subscribe",
    "attachments",
    "files",
];

/// Prefix of app tokens: `sa1.<id>.<secret>`. Phone tokens are `sd1.`, so no
/// phone route accepts an app token and the other way round.
pub const APP_TOKEN_PREFIX: &str = "sa1";

/// How long a one-time app pairing code lives.
pub const APP_CODE_TTL_MS: i64 = 2 * 60 * 1000;

/// An app that may pair, with the one callback it may be sent back to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KnownApp {
    /// The `app=` name in the pairing link.
    pub name: &'static str,
    /// How Styrman names it ("Lunta").
    pub label: &'static str,
    /// The only callback allowed for it.
    pub callback: &'static str,
    /// The agents its token may run.
    pub agents: &'static [AgentKind],
}

/// The allowlist (lunta only for now).
pub const KNOWN_APPS: &[KnownApp] = &[KnownApp {
    name: "lunta",
    label: "Lunta",
    callback: "lunta://styrman-paired",
    agents: &[AgentKind::Claude, AgentKind::Codex],
}];

pub fn known_app(name: &str) -> Option<&'static KnownApp> {
    KNOWN_APPS.iter().find(|a| a.name == name)
}

/// The callback URL the Styrman app opens once the owner allows the pairing:
/// `<callback>?code=…&mac=…&pin=…&dir=…`, every value percent-encoded.
pub fn callback_url(
    callback: &str,
    code: &str,
    mac: &str,
    pin: Option<&str>,
    dir: &str,
) -> String {
    use crate::phone::pct;
    let mut url = format!("{callback}?code={}&mac={}", pct(code), pct(mac));
    if let Some(pin) = pin {
        url.push_str(&format!("&pin={}", pct(pin)));
    }
    url.push_str(&format!("&dir={}", pct(dir)));
    url
}

/// The callback the Styrman app opens when the owner refuses the pairing:
/// `<callback>?error=refused`. No code is in it.
pub fn refusal_url(callback: &str) -> String {
    format!("{callback}?error=refused")
}

/// `POST /v1/app/pair`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppPairRequest {
    pub code: String,
    /// The PKCE verifier whose base64url(SHA-256) was the pairing link's
    /// `challenge`. A code printed by `styr pair --app` without `--challenge`
    /// needs none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verifier: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppPairResponse {
    /// `sa1.<id>.<secret>`: send it as `Authorization: Bearer …`.
    pub token: String,
    pub api: u32,
    pub app: String,
    /// The canonical folder the token is bound to.
    pub dir: String,
    pub agents: Vec<AgentKind>,
    /// The token's id, as `styr devices` lists it.
    pub id: String,
}

/// A file sent with `start` or `send`: inline (`name` + base64 `data`) or one
/// sent before with `POST /v1/app/upload` (`upload`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct AppAttachment {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upload: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppDecision {
    Allow,
    Deny,
}

/// App → daemon.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AppClientMsg {
    Hello {
        api: u32,
    },
    List,
    /// Start an agent in the token's folder (the only folder it may start in).
    Start {
        agent: AgentKind,
        prompt: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<AppAttachment>,
        /// Echoed in the reply.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    Send {
        session: SessionId,
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<AppAttachment>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    /// Answer an approval (`decision`) or a question (`answers`: question → chosen
    /// label(s)). `note` with a deny is sent to the agent as the next message.
    Answer {
        request: RequestId,
        decision: AppDecision,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        answers: Option<serde_json::Map<String, serde_json::Value>>,
        /// Optional: the request's session (found by the daemon otherwise).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<SessionId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    /// Stop the current turn.
    Stop {
        session: SessionId,
    },
    /// Stream a session's events after `after_seq` (0 or absent: from the start).
    Subscribe {
        session: SessionId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after_seq: Option<u64>,
    },
    Unsubscribe {
        session: SessionId,
    },
}

/// A session as the app sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppSession {
    pub id: SessionId,
    pub agent: AgentKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub status: SessionStatus,
    /// Last change, ms since the epoch.
    pub updated: TimestampMs,
    /// The last event's seq (subscribe with `after_seq` from here to skip history).
    #[serde(default)]
    pub last_seq: u64,
}

/// One choice of an approval: answer it with `answer {decision}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppChoice {
    pub decision: AppDecision,
    pub label: String,
}

/// What happened in a session, by `kind`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AppEventKind {
    /// More text of the assistant's message `message`.
    TextDelta { message: String, text: String },
    /// A whole message: `role` is `user` or `assistant`.
    Message {
        role: String,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
    /// A tool call's summary (never its input or output).
    Tool {
        call: String,
        title: String,
        /// `pending`, `running`, `completed`, `failed`.
        status: String,
    },
    Approval {
        request: RequestId,
        title: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
        choices: Vec<AppChoice>,
    },
    /// The agent asks something (Claude's AskUserQuestion): `questions` as the
    /// agent gave them; answer with `answer {request, decision: allow, answers}`.
    Question {
        request: RequestId,
        title: String,
        questions: serde_json::Value,
    },
    /// An approval or question was answered or withdrawn (anywhere).
    Resolved {
        request: RequestId,
        /// `allow`, `deny`, `answered` or `cancelled`.
        outcome: String,
    },
    TurnEnd {
        /// `end_turn`, `interrupted`, `failed`, …
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last_message: Option<String>,
    },
    /// `working`, `started` or `ended`.
    Status { status: String },
    /// An image or PDF the agent showed (`styr show`): fetch `url` with the token.
    File {
        file: String,
        name: String,
        mime: String,
        url: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppEvent {
    pub session: SessionId,
    pub seq: u64,
    pub at_ms: TimestampMs,
    #[serde(flatten)]
    pub kind: AppEventKind,
}

/// Daemon → app.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AppServerMsg {
    Hello {
        api: u32,
        features: Vec<String>,
        app: String,
        dir: String,
        agents: Vec<AgentKind>,
        host: String,
    },
    Sessions {
        sessions: Vec<AppSession>,
    },
    /// A session's status or title changed.
    Session {
        session: AppSession,
    },
    Event {
        #[serde(flatten)]
        event: AppEvent,
    },
    /// A `subscribe`'s history has been sent; live events follow.
    Subscribed {
        session: SessionId,
        last_seq: u64,
    },
    /// A subscription ended: the session left the app's folder (its agent may have
    /// moved to a subfolder), stopped being shared, or the app may no longer read it.
    /// Subscribe again from the last seq once `list` shows it.
    Unsubscribed {
        session: SessionId,
        message: String,
    },
    /// `start` was accepted: the session opens when the agent runs.
    Started {
        session: SessionId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    /// `start` waits for usage (the Mac's usage queue); it starts later.
    Queued {
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    /// `send` reached the agent (`queued`: it waits for the agent's next stop).
    Sent {
        session: SessionId,
        queued: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    Answered {
        request: RequestId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    Stopped {
        session: SessionId,
    },
    Error {
        /// `denied`, `not_found`, `bad_request`, `rate_limited`, `storage_full`, `failed`,
        /// `unsupported_api`.
        code: String,
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
}

impl AppServerMsg {
    pub fn error(code: &str, message: impl Into<String>, id: Option<String>) -> Self {
        Self::Error {
            code: code.into(),
            message: message.into(),
            id,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn callback_url_encodes_every_value() {
        let url = callback_url(
            "lunta://styrman-paired",
            "ABCDE23456",
            "http://mac.tail.ts.net:4719",
            Some("ab:cd"),
            "/Users/me/Lunta Agent",
        );
        assert_eq!(
            url,
            "lunta://styrman-paired?code=ABCDE23456&mac=http%3A%2F%2Fmac.tail.ts.net%3A4719&pin=ab%3Acd&dir=%2FUsers%2Fme%2FLunta%20Agent"
        );
    }

    #[test]
    fn unknown_fields_are_ignored() {
        let m: AppClientMsg =
            serde_json::from_str(r#"{"type":"send","session":"S","text":"hi","later":1}"#)
                .unwrap();
        assert!(matches!(m, AppClientMsg::Send { .. }));
    }
}
