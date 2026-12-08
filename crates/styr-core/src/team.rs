//! Wire types for team sign-in and approval of phone administration.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;

/// Per-workspace approval level for matching agent permission requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalLevel {
    AutoAllow,
    Member,
    Approver,
    Deny,
}

impl ApprovalLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AutoAllow => "auto_allow",
            Self::Member => "member",
            Self::Approver => "approver",
            Self::Deny => "deny",
        }
    }
}

impl fmt::Display for ApprovalLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ApprovalLevel {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto_allow" | "auto-allow" | "allow" => Ok(Self::AutoAllow),
            "member" => Ok(Self::Member),
            "approver" | "approver_only" | "approver-only" => Ok(Self::Approver),
            "deny" => Ok(Self::Deny),
            other => Err(format!(
                "unknown approval level '{other}' (expected auto_allow, member, approver, or deny)"
            )),
        }
    }
}

/// One approval-level rule belonging to a workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceApprovalRule {
    pub id: String,
    pub tool_kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
    pub level: ApprovalLevel,
    #[serde(default)]
    pub allow_shell_chaining: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub added_by: Option<String>,
    pub added_ms: i64,
}

impl WorkspaceApprovalRule {
    pub fn pattern_label(&self) -> String {
        match &self.prefix {
            Some(p) if !p.is_empty() => p.clone(),
            _ => self.tool_kind.clone(),
        }
    }
}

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
    AddWorkspaceRule {
        workspace: String,
        tool_kind: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prefix: Option<String>,
        level: ApprovalLevel,
        #[serde(default)]
        allow_shell_chaining: bool,
    },
    RemoveWorkspaceRule {
        workspace: String,
        rule_id: String,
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
            Self::AddWorkspaceRule { .. } => "add_workspace_rule",
            Self::RemoveWorkspaceRule { .. } => "remove_workspace_rule",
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
    /// Not decided in time, or dropped when team mode was turned off.
    Expired,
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

// MARK: - Inbox claims & hand-offs (team mode)

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaimKind {
    Session,
    Deck,
    AdminRequest,
}

impl ClaimKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Session => "session",
            Self::Deck => "deck",
            Self::AdminRequest => "admin_request",
        }
    }
}

impl fmt::Display for ClaimKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ClaimKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "session" => Ok(Self::Session),
            "deck" => Ok(Self::Deck),
            "admin_request" | "admin" => Ok(Self::AdminRequest),
            other => Err(format!(
                "unknown claim kind '{other}' (expected session, deck, or admin_request)"
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimNote {
    pub id: String,
    pub author_id: String,
    pub author_name: String,
    pub text: String,
    pub created_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxClaim {
    pub item_kind: ClaimKind,
    pub item_id: String,
    pub claimed_by: String,
    pub claimed_by_name: String,
    pub claimed_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handed_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handed_by_name: Option<String>,
    #[serde(default)]
    pub notes: Vec<ClaimNote>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxClaims {
    pub claims: Vec<InboxClaim>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimItemRequest {
    pub item_kind: ClaimKind,
    pub item_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnclaimItemRequest {
    pub item_kind: ClaimKind,
    pub item_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddClaimNoteRequest {
    pub item_kind: ClaimKind,
    pub item_id: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandOffRequest {
    pub item_kind: ClaimKind,
    pub item_id: String,
    pub to_person_id: String,
    #[serde(default)]
    pub note: Option<String>,
}
