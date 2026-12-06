//! Wire types for team sign-in and approval of phone administration.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SignInConfig {
    pub google_client_id: Option<String>,
    pub microsoft_client_id: Option<String>,
    pub microsoft_allow_personal: bool,
    pub microsoft_trusted_tenants: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignInProvider {
    pub provider: String,
    pub client_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub authority: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignInChallenge {
    pub nonce: String,
    pub expires_ms: i64,
    pub providers: Vec<SignInProvider>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct PairingChallengeRequest {
    pub code: String,
}

#[derive(Deserialize, Serialize)]
pub struct SignInProof {
    pub provider: String,
    pub id_token: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamPerson {
    pub id: String,
    pub name: String,
    pub role: String,
    pub email: Option<String>,
    pub devices: Vec<TeamDevice>,
    pub workspaces: Vec<TeamMembership>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamDevice {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamMembership {
    pub id: String,
    pub name: String,
    pub approver: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamPeople {
    pub people: Vec<TeamPerson>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum AdminChange {
    AddPerson {
        name: String,
        role: String,
        email: Option<String>,
    },
    SetPersonRole {
        person: String,
        role: String,
    },
    RemovePerson {
        person: String,
    },
    LinkDevice {
        device: String,
        person: String,
    },
    AddWorkspace {
        path: PathBuf,
        name: Option<String>,
    },
    RemoveWorkspace {
        workspace: String,
    },
    SetWorkspacePerson {
        workspace: String,
        person: String,
        approver: bool,
        remove: bool,
    },
    SetWorkspaceAllow {
        workspace: String,
        prefix: String,
        remove: bool,
    },
    SetTeamMode {
        mode: String,
    },
}

impl AdminChange {
    pub fn operation(&self) -> &'static str {
        match self {
            Self::AddPerson { .. } => "add_person",
            Self::SetPersonRole { .. } => "set_person_role",
            Self::RemovePerson { .. } => "remove_person",
            Self::LinkDevice { .. } => "link_device",
            Self::AddWorkspace { .. } => "add_workspace",
            Self::RemoveWorkspace { .. } => "remove_workspace",
            Self::SetWorkspacePerson { .. } => "set_workspace_person",
            Self::SetWorkspaceAllow { .. } => "set_workspace_allow",
            Self::SetTeamMode { .. } => "set_team_mode",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdminDecision {
    Approve,
    Deny,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdminStatus {
    Pending,
    Approved,
    Denied,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdminRequest {
    pub id: String,
    pub change: AdminChange,
    pub status: AdminStatus,
    pub requested_by: String,
    pub requested_device: String,
    pub created_ms: i64,
    pub decided_by: Option<String>,
    pub decided_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingAdminRequests {
    pub requests: Vec<AdminRequest>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecideAdminRequest {
    pub decision: AdminDecision,
}
