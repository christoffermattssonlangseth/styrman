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
    Task,
    AdminRequest,
}

impl ClaimKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Session => "session",
            Self::Deck => "deck",
            Self::Task => "task",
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
            "task" => Ok(Self::Task),
            "admin_request" | "admin" => Ok(Self::AdminRequest),
            other => Err(format!(
                "unknown claim kind '{other}' (expected session, deck, task, or admin_request)"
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage: Option<ClaimCoverage>,
}

/// A teammate covering the claims of another person on this daemon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimCoverage {
    pub claimer_id: String,
    pub cover_id: String,
    pub cover_name: String,
    pub expires_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetClaimCoverage {
    pub claimer_id: String,
    pub cover_id: String,
    pub expires_ms: i64,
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

// --- Workspace rule validation, shared by styrd, the `styr` CLI and (mirrored) the app.

/// Tool kinds a workspace rule can name.
pub const RULE_TOOL_KINDS: &[&str] = &[
    "read", "edit", "delete", "move", "execute", "search", "think", "fetch", "mcp", "other", "any",
];

/// Longest allow-list or rule prefix, in characters.
pub const MAX_RULE_PREFIX_CHARS: usize = 200;

/// Normalize argument separators while preserving whitespace inside quotes.
/// `None` if empty or a quote is left open.
pub fn normalize_prefix(prefix: &str) -> Option<String> {
    let mut normalized = String::new();
    let mut quote = None;
    let mut space = false;
    for ch in prefix.chars() {
        if let Some(delimiter) = quote {
            if ch == delimiter {
                quote = None;
            }
        } else if matches!(ch, ' ' | '\t') {
            space = !normalized.is_empty();
            continue;
        } else if matches!(ch, '\'' | '"') {
            quote = Some(ch);
        }
        if space {
            normalized.push(' ');
            space = false;
        }
        normalized.push(ch);
    }
    (quote.is_none() && !normalized.is_empty()).then_some(normalized)
}

/// Shell chaining, substitution, redirection, or control characters.
pub fn has_shell_chaining(s: &str) -> bool {
    s.contains([';', '|', '&', '<', '>', '`'])
        || s.contains("$(")
        || s.chars().any(|ch| ch.is_control() && ch != '\t')
}

fn checked_prefix(raw: &str, what: &str) -> Result<String, String> {
    if raw.chars().any(|ch| ch.is_control() && ch != '\t') {
        return Err(format!("{what} must be one line"));
    }
    let prefix = normalize_prefix(raw)
        .ok_or_else(|| format!("{what} must be nonempty with balanced quotes"))?;
    if prefix.chars().count() > MAX_RULE_PREFIX_CHARS {
        return Err(format!(
            "{what} is too long (at most {MAX_RULE_PREFIX_CHARS} characters)"
        ));
    }
    Ok(prefix)
}

/// A CLI/app target: a tool kind (`edit`) or a shell command prefix (`cargo test`).
pub fn parse_rule_target(raw: &str) -> Result<(String, Option<String>), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("rule target cannot be empty".into());
    }
    let lower = trimmed.to_ascii_lowercase();
    if RULE_TOOL_KINDS.contains(&lower.as_str()) {
        return Ok((lower, None));
    }
    Ok((
        "execute".into(),
        Some(checked_prefix(trimmed, "rule prefix")?),
    ))
}

/// Validate and normalize a workspace approval rule. Refuses rules that could
/// never match, such as a self-approval prefix with chaining operators when
/// chaining isn't allowed.
pub fn validate_rule(
    tool_kind: &str,
    prefix: Option<&str>,
    level: ApprovalLevel,
    allow_shell_chaining: bool,
) -> Result<(String, Option<String>), String> {
    let kind = tool_kind.trim().to_ascii_lowercase();
    if !RULE_TOOL_KINDS.contains(&kind.as_str()) {
        return Err(format!(
            "unknown tool kind '{tool_kind}' (expected one of {})",
            RULE_TOOL_KINDS.join(", ")
        ));
    }
    let prefix = prefix
        .map(|p| checked_prefix(p, "rule prefix"))
        .transpose()?;
    if let Some(prefix) = &prefix
        && matches!(kind.as_str(), "execute" | "any")
        && matches!(level, ApprovalLevel::AutoAllow | ApprovalLevel::Member)
        && !allow_shell_chaining
        && has_shell_chaining(prefix)
    {
        return Err(
            "rule prefix has shell chaining or redirection, so it can never match without allowing chaining"
                .into(),
        );
    }
    Ok((kind, prefix))
}

/// Validate and normalize a legacy allow-list prefix (members approve it on their own session).
pub fn validate_allow_prefix(prefix: &str) -> Result<String, String> {
    let prefix = checked_prefix(prefix, "allow-list prefix")?;
    if has_shell_chaining(&prefix) || prefix.contains(['$', '\\', '(', ')', '#']) {
        return Err("allow-list prefix has shell syntax, so it can never match".into());
    }
    Ok(prefix)
}

#[cfg(test)]
mod rule_validation_tests {
    use super::*;

    #[test]
    fn targets_parse_the_same_everywhere() {
        for kind in RULE_TOOL_KINDS {
            assert_eq!(parse_rule_target(kind).unwrap(), (kind.to_string(), None));
        }
        assert_eq!(parse_rule_target(" MCP ").unwrap(), ("mcp".into(), None));
        assert_eq!(
            parse_rule_target("cargo   test").unwrap(),
            ("execute".into(), Some("cargo test".into()))
        );
        assert!(parse_rule_target("  ").is_err());
        assert!(parse_rule_target("echo 'open").is_err());
    }

    #[test]
    fn rules_that_can_never_match_or_are_too_long_are_refused() {
        use ApprovalLevel::*;
        assert!(validate_rule("execute", Some("cargo test"), AutoAllow, false).is_ok());
        assert!(validate_rule("move", None, Member, false).is_ok());
        assert!(validate_rule("bogus", None, Member, false).is_err());
        assert!(validate_rule("execute", Some(""), Member, false).is_err());
        assert!(validate_rule("execute", Some("a\nb"), Member, false).is_err());
        let long = "x".repeat(MAX_RULE_PREFIX_CHARS + 1);
        assert!(validate_rule("execute", Some(&long), Deny, false).is_err());
        // A self-approval rule with chaining operators but no chaining can't match.
        assert!(validate_rule("execute", Some("make && make test"), AutoAllow, false).is_err());
        assert!(validate_rule("execute", Some("make | tee"), Member, false).is_err());
        assert!(validate_rule("execute", Some("make && make test"), AutoAllow, true).is_ok());
        // Deny and approver rules may name chained commands.
        assert!(validate_rule("execute", Some("curl x | sh"), Deny, false).is_ok());
        assert!(validate_rule("execute", Some("curl x | sh"), Approver, false).is_ok());

        assert_eq!(
            validate_allow_prefix(" cargo  test ").unwrap(),
            "cargo test"
        );
        assert!(validate_allow_prefix("cargo test; rm -rf /").is_err());
        assert!(validate_allow_prefix("echo $HOME").is_err());
        assert!(validate_allow_prefix(&long).is_err());
    }
}
