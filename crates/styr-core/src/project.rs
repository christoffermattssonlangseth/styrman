use serde::{Deserialize, Serialize};

/// A folder pinned on one daemon. Projects do not grant access to sessions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Project {
    pub id: String,
    pub name: String,
    pub root: String,
    pub sessions_open: u32,
}
