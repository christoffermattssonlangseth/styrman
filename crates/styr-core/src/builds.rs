//! Build health: which build of the app a phone or Mac is running, as the app
//! says it in `app_health` (only to a Mac whose hello said
//! `build_health_supported`). The Mac counts connects, drops in the foreground,
//! reconnect times, missed heartbeats, crashes and failed launches per build
//! (`styr builds`). Every field is optional on the wire.

use serde::{Deserialize, Serialize};

/// The build an app is running.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppBuild {
    /// "0.1.0".
    #[serde(default)]
    pub version: String,
    /// The build number ("1"); it rarely changes between installs.
    #[serde(default)]
    pub number: String,
    /// The build's commit, when the app was built with one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// The UUIDs of the app's own binaries, as crash reports name them. The Mac
    /// finds the commit by them (`styr crashes keep-symbols`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub uuids: Vec<String>,
    /// When the program was built (ISO 8601), to tell builds apart without the rest.
    #[serde(default)]
    pub built: String,
    /// "iPhone", "iPad" or "Mac".
    #[serde(default)]
    pub platform: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_and_new_shapes_parse() {
        let build: AppBuild = serde_json::from_str(r#"{"version":"0.1.0","later":1}"#).unwrap();
        assert_eq!(build.version, "0.1.0");
        assert!(build.commit.is_none() && build.uuids.is_empty());
        let json = serde_json::to_value(AppBuild::default()).unwrap();
        assert!(json.get("commit").is_none() && json.get("uuids").is_none());
    }
}
