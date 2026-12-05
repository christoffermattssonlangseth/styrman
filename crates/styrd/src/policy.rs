//! Team mode authorization policy: modes, roles, people, and actions.
//!
//! Pure logic with no I/O so every rule can be unit-tested exhaustively.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Personal,
    Team,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Personal => "personal",
            Mode::Team => "team",
        }
    }
}

impl fmt::Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Mode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "personal" | "off" => Ok(Mode::Personal),
            "team" | "on" => Ok(Mode::Team),
            other => Err(format!(
                "unknown mode '{other}' (expected personal or team)"
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Viewer,
    Member,
    Approver,
    Owner,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Viewer => "viewer",
            Role::Member => "member",
            Role::Approver => "approver",
            Role::Owner => "owner",
        }
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Role {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "viewer" => Ok(Role::Viewer),
            "member" => Ok(Role::Member),
            "approver" => Ok(Role::Approver),
            "owner" => Ok(Role::Owner),
            other => Err(format!(
                "unknown role '{other}' (expected viewer, member, approver, or owner)"
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Person {
    pub id: String,
    pub name: String,
    pub role: Role,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action<'a> {
    Read,
    StartSession { cwd: &'a str },
    SendPrompt { session_owner: Option<&'a str> },
    Answer { session_owner: Option<&'a str> },
    Approve { session_owner: Option<&'a str> },
    Manage,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Denied {
    pub reason: String,
    pub(crate) person_id: Option<String>,
}

impl Denied {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            person_id: None,
        }
    }
}

impl fmt::Display for Denied {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.reason)
    }
}

impl std::error::Error for Denied {}

/// Decide whether `person` may perform `action` in `mode`.
///
/// - Personal mode: always allowed.
/// - Team mode: fails closed when `person` is `None`.
pub fn authorize(mode: Mode, person: Option<&Person>, action: &Action<'_>) -> Result<(), Denied> {
    if mode == Mode::Personal {
        return Ok(());
    }

    let Some(person) = person else {
        return Err(Denied::new("this device isn't linked to a person"));
    };

    match person.role {
        Role::Owner => Ok(()),
        Role::Approver => match action {
            Action::Manage => Err(Denied::new("only an owner can manage team settings")),
            _ => Ok(()),
        },
        Role::Member => match action {
            Action::Read | Action::StartSession { .. } => Ok(()),
            Action::SendPrompt { session_owner } => {
                if *session_owner == Some(person.id.as_str()) {
                    Ok(())
                } else {
                    Err(Denied::new("members can only message their own sessions"))
                }
            }
            Action::Answer { session_owner } => {
                if *session_owner == Some(person.id.as_str()) {
                    Ok(())
                } else {
                    Err(Denied::new("members can only answer their own sessions"))
                }
            }
            Action::Approve { session_owner } => {
                if *session_owner == Some(person.id.as_str()) {
                    Ok(())
                } else {
                    Err(Denied::new(
                        "members can only approve on their own sessions",
                    ))
                }
            }
            Action::Manage => Err(Denied::new("only an owner can manage team settings")),
        },
        Role::Viewer => match action {
            Action::Read => Ok(()),
            _ => Err(Denied::new("viewers have read-only access")),
        },
    }
}

/// Workspace facts resolved from the target folder and the authenticated person.
#[derive(Clone, Copy, Default)]
pub(crate) struct WorkspaceAccess {
    pub exists: bool,
    pub member: bool,
    pub approver: bool,
}

impl WorkspaceAccess {
    pub(crate) fn for_person(
        workspace: Option<&styr_core::ipc::WorkspaceInfo>,
        person: &Person,
    ) -> Self {
        let membership = workspace.and_then(|w| w.people.iter().find(|p| p.id == person.id));
        Self {
            exists: workspace.is_some(),
            member: membership.is_some(),
            approver: membership.is_some_and(|p| p.approver) && person.role != Role::Viewer,
        }
    }
}

pub(crate) enum WorkspaceAction {
    Start,
    Steer,
    Permission { allow_listed: bool },
    Commit,
}

pub(crate) fn authorize_workspace(
    person: &Person,
    action: WorkspaceAction,
    workspace: WorkspaceAccess,
    own_session: bool,
) -> Result<(), Denied> {
    if person.role == Role::Owner {
        return Ok(());
    }
    if person.role == Role::Viewer {
        return Err(Denied::new("viewers have read-only access"));
    }
    match action {
        WorkspaceAction::Start if workspace.member => Ok(()),
        WorkspaceAction::Start => Err(Denied::new("starting work requires workspace membership")),
        WorkspaceAction::Steer
            if own_session
                || (person.role == Role::Approver && (workspace.approver || !workspace.exists)) =>
        {
            Ok(())
        }
        WorkspaceAction::Steer => Err(Denied::new(
            "steering requires owning the session or being its approver",
        )),
        WorkspaceAction::Permission { allow_listed }
            if workspace.approver || (own_session && allow_listed) =>
        {
            Ok(())
        }
        WorkspaceAction::Commit if workspace.approver => Ok(()),
        WorkspaceAction::Permission { .. } | WorkspaceAction::Commit => Err(Denied::new(
            "this action requires a workspace approver or owner",
        )),
    }
}

/// Normalize argument separators while preserving whitespace inside quotes.
pub(crate) fn normalize_prefix(prefix: &str) -> Option<String> {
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

/// A shell prefix covers a single command and ends at an argument boundary.
/// Compound shell syntax requires a workspace approver.
pub(crate) fn permission_allowed(prefixes: &[String], tool: &styr_core::event::ToolInfo) -> bool {
    use styr_core::event::ToolKind;
    if tool.kind != ToolKind::Execute {
        return prefixes.iter().any(|prefix| prefix == &tool.name);
    }
    let Some(command) = ["command", "CommandLine", "Command"]
        .into_iter()
        .find_map(|key| tool.input.get(key).and_then(|value| value.as_str()))
    else {
        return false;
    };
    if command.contains([';', '|', '&', '<', '>', '$', '`', '\\', '(', ')', '#'])
        || command.chars().any(|ch| ch.is_control() && ch != '\t')
    {
        return false;
    }
    let Some(command) = normalize_prefix(command) else {
        return false;
    };
    prefixes.iter().any(|prefix| {
        !prefix.is_empty()
            && command
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn person(id: &str, role: Role) -> Person {
        Person {
            id: id.into(),
            name: id.into(),
            role,
        }
    }

    #[test]
    fn workspace_policy_scopes_start_steering_approval_and_commit() {
        let member = person("member", Role::Member);
        let approver = person("approver", Role::Approver);
        let owner = person("owner", Role::Owner);
        let viewer = person("viewer", Role::Viewer);
        let no_workspace = WorkspaceAccess::default();
        let nearby = WorkspaceAccess {
            exists: true,
            member: true,
            approver: false,
        };
        let assigned = WorkspaceAccess {
            approver: true,
            ..nearby
        };
        let other = WorkspaceAccess {
            exists: true,
            ..no_workspace
        };
        let can = |person, action, workspace, own_session| {
            authorize_workspace(person, action, workspace, own_session).is_ok()
        };

        assert!(can(&owner, WorkspaceAction::Start, no_workspace, false));
        assert!(can(&member, WorkspaceAction::Start, nearby, false));
        assert!(!can(&member, WorkspaceAction::Start, no_workspace, false));
        assert!(!can(&approver, WorkspaceAction::Start, other, false));
        assert!(!can(&viewer, WorkspaceAction::Start, assigned, false));
        assert!(can(&member, WorkspaceAction::Steer, nearby, true));
        assert!(!can(&member, WorkspaceAction::Steer, nearby, false));
        assert!(!can(&approver, WorkspaceAction::Steer, other, false));
        assert!(can(&approver, WorkspaceAction::Steer, assigned, false));
        assert!(can(&approver, WorkspaceAction::Steer, no_workspace, false));

        assert!(can(
            &member,
            WorkspaceAction::Permission { allow_listed: true },
            nearby,
            true
        ));
        assert!(!can(
            &member,
            WorkspaceAction::Permission { allow_listed: true },
            nearby,
            false
        ));
        assert!(!can(
            &member,
            WorkspaceAction::Permission {
                allow_listed: false
            },
            nearby,
            true
        ));
        assert!(!can(
            &approver,
            WorkspaceAction::Permission {
                allow_listed: false
            },
            other,
            false
        ));
        assert!(can(
            &approver,
            WorkspaceAction::Permission {
                allow_listed: false
            },
            assigned,
            false
        ));
        assert!(!can(
            &approver,
            WorkspaceAction::Permission {
                allow_listed: false
            },
            no_workspace,
            false
        ));
        assert!(can(
            &owner,
            WorkspaceAction::Permission {
                allow_listed: false
            },
            no_workspace,
            false
        ));

        assert!(can(&approver, WorkspaceAction::Commit, assigned, false));
        assert!(!can(&approver, WorkspaceAction::Commit, other, true));
        assert!(!can(&member, WorkspaceAction::Commit, nearby, true));
        assert!(!can(&approver, WorkspaceAction::Commit, no_workspace, true));
        assert!(can(&owner, WorkspaceAction::Commit, no_workspace, false));
    }

    #[test]
    fn allow_list_matches_normalized_shell_prefixes_and_tool_names() {
        use styr_core::event::{ToolInfo, ToolKind};
        let prefixes = [normalize_prefix("  git   status  ").unwrap(), "Read".into()];
        let mut tool = ToolInfo {
            name: "Bash".into(),
            kind: ToolKind::Execute,
            title: "Run".into(),
            input: serde_json::Value::Null,
            locations: vec![],
        };
        for (command, allowed) in [
            ("  git   status --short  ", true),
            ("git status", true),
            ("git status -- \"a b\"", true),
            ("git status -- \"a b", false),
            ("git status-extra", false),
            ("git diff", false),
            ("git status && git diff", false),
            ("git status\ngit diff", false),
        ] {
            tool.input = serde_json::json!({"command": command});
            assert_eq!(permission_allowed(&prefixes, &tool), allowed, "{command}");
        }
        tool.kind = ToolKind::Read;
        tool.name = "Read".into();
        assert!(permission_allowed(&prefixes, &tool));
        tool.name = "ReadOther".into();
        assert!(!permission_allowed(&prefixes, &tool));
    }

    #[test]
    fn role_ordering_and_serde() {
        assert!(Role::Viewer < Role::Member);
        assert!(Role::Member < Role::Approver);
        assert!(Role::Approver < Role::Owner);

        for (role, expected) in [
            (Role::Viewer, "\"viewer\""),
            (Role::Member, "\"member\""),
            (Role::Approver, "\"approver\""),
            (Role::Owner, "\"owner\""),
        ] {
            assert_eq!(serde_json::to_string(&role).unwrap(), expected);
            assert_eq!(serde_json::from_str::<Role>(expected).unwrap(), role);
            assert_eq!(role.as_str().parse::<Role>().unwrap(), role);
        }
    }

    #[test]
    fn personal_mode_allows_everything_even_without_person() {
        let actions = [
            Action::Read,
            Action::StartSession { cwd: "/repo" },
            Action::SendPrompt {
                session_owner: None,
            },
            Action::Answer {
                session_owner: Some("other"),
            },
            Action::Approve {
                session_owner: Some("other"),
            },
            Action::Manage,
        ];
        for action in &actions {
            assert_eq!(authorize(Mode::Personal, None, action), Ok(()));
            let v = person("v", Role::Viewer);
            assert_eq!(authorize(Mode::Personal, Some(&v), action), Ok(()));
        }
    }

    #[test]
    fn team_mode_fails_closed_for_unlinked_device() {
        for action in [
            Action::Read,
            Action::StartSession { cwd: "/repo" },
            Action::SendPrompt {
                session_owner: None,
            },
            Action::Answer {
                session_owner: None,
            },
            Action::Approve {
                session_owner: None,
            },
            Action::Manage,
        ] {
            let err = authorize(Mode::Team, None, &action).unwrap_err();
            assert_eq!(err.reason, "this device isn't linked to a person");
        }
    }

    #[test]
    fn viewer_can_only_read() {
        let v = person("p1", Role::Viewer);
        assert_eq!(authorize(Mode::Team, Some(&v), &Action::Read), Ok(()));
        for action in [
            Action::StartSession { cwd: "/repo" },
            Action::SendPrompt {
                session_owner: Some("p1"),
            },
            Action::Answer {
                session_owner: Some("p1"),
            },
            Action::Approve {
                session_owner: Some("p1"),
            },
            Action::Manage,
        ] {
            assert!(authorize(Mode::Team, Some(&v), &action).is_err());
        }
    }

    #[test]
    fn member_can_use_own_sessions_but_not_others_or_manage() {
        let m = person("p1", Role::Member);
        assert_eq!(authorize(Mode::Team, Some(&m), &Action::Read), Ok(()));
        assert_eq!(
            authorize(Mode::Team, Some(&m), &Action::StartSession { cwd: "/repo" }),
            Ok(())
        );
        assert_eq!(
            authorize(
                Mode::Team,
                Some(&m),
                &Action::SendPrompt {
                    session_owner: Some("p1")
                }
            ),
            Ok(())
        );
        assert_eq!(
            authorize(
                Mode::Team,
                Some(&m),
                &Action::Answer {
                    session_owner: Some("p1")
                }
            ),
            Ok(())
        );
        assert_eq!(
            authorize(
                Mode::Team,
                Some(&m),
                &Action::Approve {
                    session_owner: Some("p1")
                }
            ),
            Ok(())
        );

        for owner in [None, Some("p2")] {
            assert!(
                authorize(
                    Mode::Team,
                    Some(&m),
                    &Action::SendPrompt {
                        session_owner: owner
                    }
                )
                .is_err()
            );
            assert!(
                authorize(
                    Mode::Team,
                    Some(&m),
                    &Action::Answer {
                        session_owner: owner
                    }
                )
                .is_err()
            );
            assert!(
                authorize(
                    Mode::Team,
                    Some(&m),
                    &Action::Approve {
                        session_owner: owner
                    }
                )
                .is_err()
            );
        }
        assert!(authorize(Mode::Team, Some(&m), &Action::Manage).is_err());
    }

    #[test]
    fn approver_can_do_everything_except_manage() {
        let a = person("p1", Role::Approver);
        for action in [
            Action::Read,
            Action::StartSession { cwd: "/repo" },
            Action::SendPrompt {
                session_owner: None,
            },
            Action::SendPrompt {
                session_owner: Some("p2"),
            },
            Action::Answer {
                session_owner: Some("p2"),
            },
            Action::Approve {
                session_owner: Some("p2"),
            },
        ] {
            assert_eq!(authorize(Mode::Team, Some(&a), &action), Ok(()));
        }
        assert!(authorize(Mode::Team, Some(&a), &Action::Manage).is_err());
    }

    #[test]
    fn owner_can_do_everything() {
        let o = person("p1", Role::Owner);
        for action in [
            Action::Read,
            Action::StartSession { cwd: "/repo" },
            Action::SendPrompt {
                session_owner: None,
            },
            Action::Answer {
                session_owner: Some("p2"),
            },
            Action::Approve {
                session_owner: Some("p2"),
            },
            Action::Manage,
        ] {
            assert_eq!(authorize(Mode::Team, Some(&o), &action), Ok(()));
        }
    }
}
