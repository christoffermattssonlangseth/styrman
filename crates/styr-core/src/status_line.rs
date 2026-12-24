//! `GET /v1/status-line`: what Siri and the Action button are told. Everything in
//! it may be read aloud near other people, so it never holds code or commands.

use crate::event::TimestampMs;
use crate::ids::{RequestId, SessionId};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusLine {
    /// Two spoken sentences: what needs you, then what is moving and ready.
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub needs_you: u32,
    #[serde(default)]
    pub moving: u32,
    #[serde(default)]
    pub ready: u32,
    /// The live Lead, if this device may send it a message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lead: Option<SessionId>,
    /// The request that has waited longest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oldest: Option<OldestRequest>,
    /// When the Mac wrote this.
    #[serde(default)]
    pub at_ms: TimestampMs,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OldestRequest {
    pub session: SessionId,
    pub request: RequestId,
    /// What it asks, in words that are safe to read aloud.
    pub spoken: String,
    pub since_ms: TimestampMs,
}
