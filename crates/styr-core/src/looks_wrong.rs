//! "This looks wrong": a screen bug reported from the app in one press.
//!
//! The app sends what it saw to the paired Mac (`POST /v1/looks-wrong`), which
//! keeps it and can start a small helper to fix it
//! (`POST /v1/looks-wrong/{id}/fix`). Every field is optional on the wire, so
//! newer and older apps and daemons still understand each other.

use serde::{Deserialize, Serialize};

/// What the app saw when the owner said something looks wrong.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LooksWrongReport {
    /// The owner's words, typed or dictated.
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub app: ScreenApp,
    /// The sessions on screen, with the conversation items drawn for them.
    #[serde(default)]
    pub sessions: Vec<ScreenSession>,
    /// Recent connection events, oldest first.
    #[serde(default)]
    pub events: Vec<ConnectionEvent>,
    /// The screen as a base64 JPEG. Never kept inside the stored JSON.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screenshot: Option<String>,
}

/// Which build of the app, on what.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ScreenApp {
    #[serde(default)]
    pub version: String,
    /// When the running program was built (ISO 8601).
    #[serde(default)]
    pub built: String,
    /// "iPhone", "iPad" or "Mac".
    #[serde(default)]
    pub platform: String,
    #[serde(default)]
    pub system: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ScreenSession {
    #[serde(default)]
    pub session: String,
    /// The newest event the app had.
    #[serde(default)]
    pub last_seq: u64,
    #[serde(default)]
    pub items: Vec<ScreenRow>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ScreenRow {
    /// The item's id: the number of the event it came from, or "live-…" for a
    /// reply still arriving.
    #[serde(default)]
    pub id: String,
    /// "user", "assistant", "tool", …
    #[serde(default)]
    pub kind: String,
    /// In view when the report was made (else only recent).
    #[serde(default)]
    pub on_screen: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ConnectionEvent {
    #[serde(default)]
    pub at_ms: i64,
    #[serde(default)]
    pub what: String,
}

/// The report is on the Mac.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LooksWrongSaved {
    #[serde(default)]
    pub id: String,
}

/// Reports kept on the Mac, newest first.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LooksWrongList {
    #[serde(default)]
    pub reports: Vec<LooksWrongEntry>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LooksWrongEntry {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub created_ms: i64,
    #[serde(default)]
    pub note: String,
    /// The helper started for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix_session: Option<String>,
}

/// The body of "Fix it". Without it the screenshot stays on the Mac.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LooksWrongFixRequest {
    /// Let the helper see the screenshot, which sends it to the agent's provider.
    #[serde(default)]
    pub share_screenshot: bool,
}

/// What "Fix it" did: started a helper, or queued one (usage limit).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LooksWrongFix {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    #[serde(default)]
    pub queued: bool,
}
