//! Audit records shared by the daemon and the local IPC client.

use serde::{Deserialize, Serialize};
use std::borrow::Cow;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditKind {
    Prompt,
    Answer,
    Approve,
    Deny,
    StartSession,
    EndSession,
    Commit,
    PeopleChange,
    ModeChange,
    Denied,
    /// A terminal of your own was opened or closed (never what was typed in it).
    Terminal,
    /// A file opened in the app's file browser (never listings).
    FileOpen,
    /// A phone preview of a local HTTP port (one entry per device and port per window).
    Preview,
    /// An agent (Claude Code, Codex, agy) changed version, and how its check went.
    AgentUpdate,
    /// A personal always-allow rule was added or removed.
    AllowRule,
    Workload,
    /// The owner asked for a picture of the Mac's screen (never the picture).
    ScreenGlance,
    /// A ship recipe was accepted, or ready work was shipped.
    Ship,
    /// Another app (docs/apps.md) listed or read sessions, or sent a file for one.
    AppRead,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditEntry {
    pub at_ms: i64,
    pub kind: AuditKind,
    pub device_id: Option<String>,
    pub person_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub covering_for: Option<String>,
    pub session: Option<String>,
    pub detail: String,
}

impl AuditEntry {
    pub fn new(kind: AuditKind, detail: impl AsRef<str>) -> Self {
        Self {
            at_ms: crate::event::now_ms(),
            kind,
            device_id: None,
            person_id: None,
            covering_for: None,
            session: None,
            detail: cap_detail(detail.as_ref()).into_owned(),
        }
    }

    pub fn device(mut self, id: impl Into<String>) -> Self {
        self.device_id = Some(id.into());
        self
    }

    pub fn person(mut self, id: impl Into<String>) -> Self {
        self.person_id = Some(id.into());
        self
    }

    pub fn session(mut self, id: impl Into<String>) -> Self {
        self.session = Some(id.into());
        self
    }
}

/// Keep the ellipsis within the 500-character limit.
pub fn cap_detail(detail: &str) -> Cow<'_, str> {
    let mut chars = detail.char_indices();
    if let Some((end, _)) = chars.nth(499)
        && chars.next().is_some()
    {
        return Cow::Owned(format!("{}…", &detail[..end]));
    }
    Cow::Borrowed(detail)
}
