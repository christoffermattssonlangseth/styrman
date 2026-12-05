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
