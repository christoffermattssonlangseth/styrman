//! Result packages ("lab notebook"): every file an agent shows (`styr show`) is
//! kept with what produced it, so colleagues can browse, compare and approve a
//! specific version. The same file path in the same folder is one result; each
//! time different bytes are shown it gets a new version.
//!
//! Wire types shared by styrd (store, HTTP API, IPC) and the `styr results` CLI;
//! the phone decodes the same JSON (`ios/Styrman/Model/ResultsProtocol.swift`).

use serde::{Deserialize, Serialize};

/// An input file a result was made from, with the hash of its bytes when shown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResultInput {
    /// As given (relative to the result's folder when inside it).
    pub path: String,
    /// SHA-256 of the file's bytes, hex. None: it couldn't be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
}

/// The code a version was made with: the folder's git repo when shown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeVersion {
    /// `git rev-parse HEAD`.
    pub commit: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// Uncommitted changes to tracked or new files.
    pub dirty: bool,
    /// SHA-256 of `git diff HEAD` when dirty: two versions with the same commit and
    /// the same diff hash were made from the same code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_sha256: Option<String>,
}

/// Who approved which version, and when.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResultApproval {
    pub version: u32,
    /// The approver's name (a team member, or the phone's name on a one-person Mac).
    pub by: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub person_id: Option<String>,
    pub at_ms: i64,
}

/// One saved version of a result, with its provenance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResultVersion {
    /// 1, 2, … in the order shown.
    pub version: u32,
    /// SHA-256 of the file's bytes (its name in the daemon's store).
    pub sha256: String,
    pub bytes: u64,
    pub mime: String,
    pub session: String,
    /// `claude`, `codex`, `agy`, …
    pub agent: String,
    /// The session's title when shown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_title: Option<String>,
    /// The Mac it was made on.
    pub machine: String,
    pub created_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caption: Option<String>,
    /// The command that made it, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// True when the command (and the inputs) were read off the session's recent
    /// shell commands rather than given with `styr show --command/--input`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub guessed: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inputs: Vec<ResultInput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<CodeVersion>,
}

/// A result as listed: the latest version and the approved one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResultSummary {
    pub id: String,
    /// The repo (or folder) the result belongs to.
    pub folder: String,
    /// The file's path, relative to `folder` when inside it.
    pub path: String,
    /// The file's name.
    pub name: String,
    pub versions: u32,
    pub latest: ResultVersion,
    /// The newest approval, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved: Option<ResultApproval>,
    pub updated_ms: i64,
}

/// A result with every version (newest first) and every approval (newest first).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResultDetail {
    pub id: String,
    pub folder: String,
    pub path: String,
    pub name: String,
    pub versions: Vec<ResultVersion>,
    #[serde(default)]
    pub approvals: Vec<ResultApproval>,
}

/// `GET /v1/results` reply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResultList {
    pub results: Vec<ResultSummary>,
}

/// `POST /v1/results/{id}/approve` body. No version: the latest.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApproveResult {
    #[serde(default)]
    pub version: Option<u32>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn optional_provenance_is_left_out_and_decodes_when_missing() {
        let v = ResultVersion {
            version: 1,
            sha256: "ab".into(),
            bytes: 3,
            mime: "image/png".into(),
            session: "s1".into(),
            agent: "claude".into(),
            session_title: None,
            machine: "mac".into(),
            created_ms: 5,
            caption: None,
            command: None,
            guessed: false,
            inputs: vec![],
            code: None,
        };
        let json = serde_json::to_value(&v).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"version":1,"sha256":"ab","bytes":3,"mime":"image/png",
                "session":"s1","agent":"claude","machine":"mac","created_ms":5})
        );
        assert_eq!(serde_json::from_value::<ResultVersion>(json).unwrap(), v);
        assert_eq!(
            serde_json::from_str::<ApproveResult>("{}").unwrap(),
            ApproveResult::default()
        );
    }
}
