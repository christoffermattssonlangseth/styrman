//! Crash cards: the app's crashes, one Inbox card per place it crashed.
//!
//! The Mac reads the phone's MetricKit reports (`diagnostics/`) and the Mac app's
//! crash reports, groups them by their top frames and serves the cards to the
//! owner (`GET /v1/crashes`). **Fix it** starts a small helper with the stack
//! (`POST /v1/crashes/{key}/fix`); **Done** hides a card until that place crashes
//! again (`POST /v1/crashes/{key}/done`). Every field is optional on the wire, so
//! newer and older apps and daemons still understand each other.

use serde::{Deserialize, Serialize};

/// One place the app crashed, with every crash there.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CrashCard {
    /// The group: the same top frames make the same key.
    #[serde(default)]
    pub key: String,
    /// "iPhone", "iPad" or "Mac".
    #[serde(default)]
    pub app: String,
    /// The first frame in the app's own code, short: "SessionListView.apply".
    #[serde(default)]
    pub place: String,
    /// What the system said, with Swift's own message when there is one.
    #[serde(default)]
    pub reason: String,
    /// The commit of the build that crashed, when its symbols were kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<String>,
    /// When each crash happened (not when its report arrived), newest first.
    #[serde(default)]
    pub crashed_ms: Vec<i64>,
    /// All crashes in the group (`crashed_ms` holds the newest 20).
    #[serde(default)]
    pub count: u32,
    /// When the newest report reached the Mac (MetricKit's arrive late).
    #[serde(default)]
    pub arrived_ms: i64,
    /// The crashed thread's top frames, innermost first.
    #[serde(default)]
    pub frames: Vec<CrashFrame>,
    /// Why some frames are raw addresses, if they are.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unsymbolicated: Option<String>,
    /// What the install watchdog did after the crash: "put build 1a2b3c4d back".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rolled_back: Option<String>,
    /// The helper started on it with Fix it, while it is around.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix_session: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrashFrame {
    /// The binary: "Styrman", "SwiftUI", "libswiftCore.dylib".
    #[serde(default)]
    pub binary: String,
    /// The function, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    /// "SessionListView.swift:812", when the symbols say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    /// "Styrman + 0x1a2b3c": how to find it without symbols.
    #[serde(default)]
    pub address: String,
    /// In the app's own code (not the system's).
    #[serde(default)]
    pub own: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CrashList {
    #[serde(default)]
    pub cards: Vec<CrashCard>,
}

/// The helper Fix it started (or the one already on it).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CrashFix {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_and_new_shapes_parse() {
        let card: CrashCard = serde_json::from_str(r#"{"key":"k","later_field":1}"#).unwrap();
        assert_eq!(card.key, "k");
        assert!(card.frames.is_empty() && card.build.is_none());
        let json = serde_json::to_value(CrashCard::default()).unwrap();
        assert!(json.get("build").is_none(), "absent options stay off the wire");
        let list: CrashList = serde_json::from_str("{}").unwrap();
        assert!(list.cards.is_empty());
    }
}
