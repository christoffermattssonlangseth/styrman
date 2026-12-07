//! Transferable work checkpoints. Only the phone or CLI carries the file between daemons.

use crate::ids::{AgentKind, SessionId};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const MAX_RESUME_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_RESUME_JSON: usize = 7 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumeNotes {
    pub goal: String,
    pub findings: String,
    pub next_step: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumeFile {
    pub path: String,
    pub added: Option<u32>,
    pub removed: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumeManifest {
    pub id: String,
    pub session: SessionId,
    pub host: String,
    pub agent: AgentKind,
    pub repo: String,
    pub remotes: Vec<String>,
    pub branch: Option<String>,
    pub base: String,
    pub notes: ResumeNotes,
    pub files: Vec<ResumeFile>,
    pub unpushed: Vec<String>,
    pub bytes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumePayload {
    pub manifest: ResumeManifest,
    pub patch: String,
    pub bundle: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checkpoint {
    pub version: u32,
    pub sha256: String,
    pub payload: ResumePayload,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourcePreview {
    pub manifest: ResumeManifest,
    pub over_limit: bool,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewResume {
    pub manifest: ResumeManifest,
    pub path: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetPreview {
    pub path: Option<PathBuf>,
    pub branch: String,
    pub dirty: bool,
    pub base_missing: bool,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportResume {
    pub checkpoint: Checkpoint,
    pub path: Option<PathBuf>,
    pub agent: Option<AgentKind>,
    pub notes: Option<ResumeNotes>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resumed {
    pub session: SessionId,
    pub host: String,
    pub path: PathBuf,
    pub branch: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordContinuation {
    pub session: SessionId,
    pub remote_session: SessionId,
    pub host: String,
}
