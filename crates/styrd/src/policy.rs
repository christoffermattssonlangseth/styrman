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
    StartSession {
        cwd: &'a str,
    },
    SendPrompt {
        session_owner: Option<&'a str>,
    },
    Answer {
        session_owner: Option<&'a str>,
    },
    Approve {
        session_owner: Option<&'a str>,
    },
    /// Suggest a shared note for an owner or approver to add.
    ProposeNote,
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
            Action::Read | Action::StartSession { .. } | Action::ProposeNote => Ok(()),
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

/// What an app token (docs/apps.md) is bound to: one canonical folder and the
/// agents it may run.
#[derive(Debug, Clone, Copy)]
pub struct AppScope<'a> {
    pub dir: &'a std::path::Path,
    pub agents: &'a [styr_core::ids::AgentKind],
}

/// The session an app action concerns (its canonical folder and agent), or for a
/// start, the folder and agent asked for.
#[derive(Debug, Clone, Copy)]
pub struct AppTarget<'a> {
    pub cwd: Option<&'a std::path::Path>,
    pub agent: styr_core::ids::AgentKind,
}

/// Decide whether an app token may perform `action` on `target`.
///
/// The app's own scope first: only sessions (and starts) in its folder, with its
/// agents, and never `Manage` or notes. Then the same team rules as a phone, as the
/// person who allowed the pairing: in team mode a viewer's app only reads, and a
/// member's app only steers that member's sessions.
pub fn authorize_app(
    mode: Mode,
    person: Option<&Person>,
    scope: &AppScope<'_>,
    action: &Action<'_>,
    target: Option<AppTarget<'_>>,
) -> Result<(), Denied> {
    if matches!(action, Action::Manage | Action::ProposeNote) {
        return Err(Denied::new("apps can only use sessions in their own folder"));
    }
    let Some(target) = target else {
        return Err(Denied::new("that session isn't in this app's folder"));
    };
    if !scope.agents.contains(&target.agent) {
        return Err(Denied::new(format!(
            "this app may not use {}",
            target.agent.as_str()
        )));
    }
    let in_folder = match action {
        Action::StartSession { cwd } => std::path::Path::new(cwd) == scope.dir,
        _ => target.cwd == Some(scope.dir),
    };
    if !in_folder {
        return Err(Denied::new("that session isn't in this app's folder"));
    }
    authorize(mode, person, action)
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
            // The workspace flag counts only with the approver (or owner) role, so a
            // demotion takes it away at once.
            approver: membership.is_some_and(|p| p.approver) && person.role >= Role::Approver,
        }
    }
}

pub(crate) fn workspace_visible(
    workspace: &styr_core::ipc::WorkspaceInfo,
    person: &Person,
) -> bool {
    person.role == Role::Owner || WorkspaceAccess::for_person(Some(workspace), person).member
}

pub(crate) fn workspace_rule_decision(
    workspace: &styr_core::ipc::WorkspaceInfo,
    text: String,
) -> styr_core::event::PermissionDecision {
    use styr_core::event::{
        PermissionDecision, PermissionDecisionDestination, PermissionDecisionKind,
        PermissionDecisionScope,
    };
    PermissionDecision {
        kind: PermissionDecisionKind::WorkspaceRule,
        text,
        scope: PermissionDecisionScope::Workspace,
        scope_name: workspace.name.clone(),
        workspace_id: Some(workspace.id.clone()),
        change_at: "Settings › Notes & rules › Approval rules".into(),
        changed_by: "a team owner".into(),
        destination: Some(PermissionDecisionDestination::WorkspaceRules),
    }
}

/// The workspace rule that governs whether members may approve their own request.
pub(crate) enum WorkspaceMemberGate<'a> {
    Default,
    Rule(
        &'a styr_core::ipc::WorkspaceInfo,
        &'a styr_core::team::WorkspaceApprovalRule,
    ),
    AllowList(&'a styr_core::ipc::WorkspaceInfo, &'a str),
}

impl<'a> WorkspaceMemberGate<'a> {
    pub(crate) fn evaluate(
        workspaces: &'a [styr_core::ipc::WorkspaceInfo],
        tool: &styr_core::event::ToolInfo,
    ) -> Self {
        if matches!(tool.name.as_str(), "permission" | "terminal") {
            return Self::Default;
        }
        let mut grant = None;
        let mut restriction = None;
        for workspace in workspaces {
            let gate = if let Some(rule) = evaluate_workspace_rules(&workspace.rules, tool) {
                Self::Rule(workspace, rule)
            } else if let Some(prefix) = matching_permission_prefix(&workspace.allow, tool) {
                Self::AllowList(workspace, prefix)
            } else {
                // This workspace requires an approver by default. A match in a
                // different workspace cannot change that requirement.
                return Self::Default;
            };
            if gate.allows_member() {
                grant.get_or_insert(gate);
            } else {
                restriction.get_or_insert(gate);
            }
        }
        restriction.or(grant).unwrap_or(Self::Default)
    }

    pub(crate) fn allows_member(&self) -> bool {
        use styr_core::team::ApprovalLevel;
        match self {
            Self::Default => false,
            Self::Rule(_, rule) => {
                matches!(rule.level, ApprovalLevel::Member | ApprovalLevel::AutoAllow)
            }
            Self::AllowList(..) => true,
        }
    }

    pub(crate) fn explanation(self) -> Option<styr_core::event::PermissionDecision> {
        let required = if self.allows_member() {
            "Members can approve their own sessions"
        } else {
            "Requires an approver or team owner"
        };
        match self {
            Self::Default => None,
            Self::Rule(workspace, rule) => Some(workspace_rule_decision(
                workspace,
                format!("{required} under workspace rule ‘{}’", rule.pattern_label()),
            )),
            Self::AllowList(workspace, prefix) => {
                let mut explanation = workspace_rule_decision(
                    workspace,
                    format!("{required} under workspace allow list entry ‘{prefix}’"),
                );
                explanation.change_at =
                    format!("styr workspace disallow {} <prefix-or-tool>", workspace.id);
                explanation.destination = None;
                Some(explanation)
            }
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum WorkspaceAction {
    Start,
    Steer,
    ControlTerminal,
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
    // Owning a session counts only while you're still in its workspace.
    let own_session = own_session && workspace.member;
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
        WorkspaceAction::ControlTerminal | WorkspaceAction::Commit if workspace.approver => Ok(()),
        WorkspaceAction::Permission { .. }
        | WorkspaceAction::ControlTerminal
        | WorkspaceAction::Commit => Err(Denied::new(
            "this action requires a workspace approver or owner",
        )),
    }
}

pub(crate) use styr_core::team::{has_shell_chaining, normalize_prefix};

/// A shell prefix covers a single command and ends at an argument boundary.
/// Compound shell syntax requires a workspace approver.
pub(crate) fn permission_allowed(prefixes: &[String], tool: &styr_core::event::ToolInfo) -> bool {
    matching_permission_prefix(prefixes, tool).is_some()
}

pub(crate) fn matching_permission_prefix<'a>(
    prefixes: &'a [String],
    tool: &styr_core::event::ToolInfo,
) -> Option<&'a str> {
    use styr_core::event::ToolKind;
    if tool.kind != ToolKind::Execute {
        return prefixes
            .iter()
            .find(|prefix| *prefix == &tool.name)
            .map(String::as_str);
    }
    let command = extract_command(tool)?;
    if has_shell_chaining(command) || command.contains(['$', '\\', '(', ')', '#']) {
        return None;
    }
    let command = normalize_prefix(command)?;
    prefixes.iter().map(String::as_str).find(|prefix| {
        !prefix.is_empty()
            && command
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
    })
}

/// Extract the shell command string from an `Execute` tool's input payload.
pub(crate) fn extract_command(tool: &styr_core::event::ToolInfo) -> Option<&str> {
    ["command", "CommandLine", "Command"]
        .into_iter()
        .find_map(|key| tool.input.get(key).and_then(|value| value.as_str()))
}

/// Canonical string name for a `ToolKind`, used in workspace approval rules.
pub(crate) fn tool_kind_str(kind: styr_core::event::ToolKind) -> &'static str {
    use styr_core::event::ToolKind;
    match kind {
        ToolKind::Read => "read",
        ToolKind::Edit => "edit",
        ToolKind::Delete => "delete",
        ToolKind::Move => "move",
        ToolKind::Execute => "execute",
        ToolKind::Search => "search",
        ToolKind::Think => "think",
        ToolKind::Fetch => "fetch",
        ToolKind::Mcp => "mcp",
        ToolKind::Other => "other",
    }
}

/// Evaluate workspace approval rules against a tool request.
///
/// Precedence:
/// 1. Most specific rule wins: longest matched command/tool prefix (prefix beats tool-kind-only).
/// 2. Specific `tool_kind` beats `"any"`.
/// 3. At equal specificity: `Deny` > `Approver` > `Member` > `AutoAllow` (deny beats allow).
///
/// Shell commands with chaining require an approver unless a matching self-approval
/// rule explicitly allows chaining.
pub(crate) fn evaluate_workspace_rules<'a>(
    rules: &'a [styr_core::team::WorkspaceApprovalRule],
    tool: &styr_core::event::ToolInfo,
) -> Option<&'a styr_core::team::WorkspaceApprovalRule> {
    use styr_core::event::ToolKind;
    use styr_core::team::ApprovalLevel;

    let kind_name = tool_kind_str(tool.kind);
    let raw_cmd = if tool.kind == ToolKind::Execute {
        extract_command(tool)
    } else {
        None
    };
    let norm_cmd = raw_cmd.and_then(normalize_prefix);
    let chained = raw_cmd.is_some_and(has_shell_chaining);

    let level_rank = |level: ApprovalLevel| -> u8 {
        match level {
            ApprovalLevel::Deny => 4,
            ApprovalLevel::Approver => 3,
            ApprovalLevel::Member => 2,
            ApprovalLevel::AutoAllow => 1,
        }
    };

    let mut best: Option<((usize, u8, u8), &'a styr_core::team::WorkspaceApprovalRule)> = None;

    for rule in rules {
        let rule_kind = rule.tool_kind.to_ascii_lowercase();
        if rule_kind != "any" && rule_kind != kind_name {
            continue;
        }
        if tool.kind == ToolKind::Execute
            && matches!(rule.level, ApprovalLevel::AutoAllow | ApprovalLevel::Member)
            && (raw_cmd.is_none() || (chained && !rule.allow_shell_chaining))
        {
            continue;
        }
        let kind_spec: u8 = if rule_kind == "any" { 0 } else { 1 };

        let prefix_len: usize = match (&rule.prefix, tool.kind) {
            (Some(prefix), ToolKind::Execute) if !prefix.is_empty() => {
                let Some(norm_prefix) = normalize_prefix(prefix) else {
                    continue;
                };
                let Some(cmd) = norm_cmd.as_deref() else {
                    continue;
                };
                let Some(rest) = cmd.strip_prefix(&norm_prefix) else {
                    continue;
                };
                if !rest.is_empty() && !rest.starts_with(' ') {
                    continue;
                }
                norm_prefix.len()
            }
            (Some(prefix), _) if !prefix.is_empty() => {
                if !tool.name.eq_ignore_ascii_case(prefix) {
                    continue;
                }
                prefix.len()
            }
            (None, _) => 0,
            _ => 0,
        };

        let key = (prefix_len, kind_spec, level_rank(rule.level));
        if best.is_none_or(|(best_key, _)| key > best_key) {
            best = Some((key, rule));
        }
    }

    best.map(|(_, rule)| rule)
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
    fn app_scope_allows_only_its_folder_and_agents() {
        use std::path::Path;
        use styr_core::ids::AgentKind::{Antigravity, Claude, Codex};
        let dir = Path::new("/Users/me/Lunta Agent");
        let scope = AppScope { dir, agents: &[Claude, Codex] };
        let here = |agent| Some(AppTarget { cwd: Some(dir), agent });
        let there = Some(AppTarget { cwd: Some(Path::new("/Users/me/other")), agent: Claude });
        let sub = Some(AppTarget { cwd: Some(Path::new("/Users/me/Lunta Agent/sub")), agent: Claude });
        let mine = Action::SendPrompt { session_owner: None };
        let p = Mode::Personal;
        for action in [
            Action::Read,
            mine.clone(),
            Action::Answer { session_owner: None },
            Action::Approve { session_owner: None },
        ] {
            assert!(authorize_app(p, None, &scope, &action, here(Claude)).is_ok(), "{action:?}");
            assert!(authorize_app(p, None, &scope, &action, here(Codex)).is_ok(), "{action:?}");
            assert!(authorize_app(p, None, &scope, &action, here(Antigravity)).is_err(), "{action:?}");
            assert!(authorize_app(p, None, &scope, &action, there).is_err(), "{action:?}");
            assert!(authorize_app(p, None, &scope, &action, sub).is_err(), "{action:?}");
            assert!(authorize_app(p, None, &scope, &action, None).is_err(), "{action:?}");
            let nowhere = Some(AppTarget { cwd: None, agent: Claude });
            assert!(authorize_app(p, None, &scope, &action, nowhere).is_err(), "{action:?}");
        }
        let start = |cwd| Action::StartSession { cwd };
        let t = Some(AppTarget { cwd: None, agent: Claude });
        assert!(authorize_app(p, None, &scope, &start("/Users/me/Lunta Agent"), t).is_ok());
        assert!(authorize_app(p, None, &scope, &start("/Users/me/other"), t).is_err());
        assert!(authorize_app(p, None, &scope, &start("/Users/me/Lunta Agent/.."), t).is_err());
        let agy = Some(AppTarget { cwd: None, agent: Antigravity });
        assert!(authorize_app(p, None, &scope, &start("/Users/me/Lunta Agent"), agy).is_err());
        // Never settings or notes, even in personal mode and in its folder.
        assert!(authorize_app(p, None, &scope, &Action::Manage, here(Claude)).is_err());
        assert!(authorize_app(p, None, &scope, &Action::ProposeNote, here(Claude)).is_err());

        // Team mode: the team rules of whoever allowed it still apply.
        let t = Mode::Team;
        let viewer = person("v", Role::Viewer);
        let member = person("m", Role::Member);
        let owner = person("o", Role::Owner);
        assert!(authorize_app(t, None, &scope, &Action::Read, here(Claude)).is_err());
        assert!(authorize_app(t, Some(&viewer), &scope, &Action::Read, here(Claude)).is_ok());
        assert!(authorize_app(t, Some(&viewer), &scope, &mine, here(Claude)).is_err());
        let others = Action::SendPrompt { session_owner: Some("o") };
        let own = Action::SendPrompt { session_owner: Some("m") };
        assert!(authorize_app(t, Some(&member), &scope, &others, here(Claude)).is_err());
        assert!(authorize_app(t, Some(&member), &scope, &own, here(Claude)).is_ok());
        assert!(authorize_app(t, Some(&owner), &scope, &others, here(Claude)).is_ok());
        assert!(authorize_app(t, Some(&owner), &scope, &others, there).is_err());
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
    fn notes_are_added_by_approvers_and_proposed_by_members() {
        // Adding, editing, deleting and accepting a note is an `Approve` with no
        // session owner, as setting a rule was; proposing is `ProposeNote`.
        let decide = Action::Approve {
            session_owner: None,
        };
        let owner = person("o", Role::Owner);
        let approver = person("a", Role::Approver);
        let member = person("m", Role::Member);
        let viewer = person("v", Role::Viewer);
        for p in [&owner, &approver] {
            assert_eq!(authorize(Mode::Team, Some(p), &decide), Ok(()));
            assert_eq!(authorize(Mode::Team, Some(p), &Action::ProposeNote), Ok(()));
        }
        assert!(authorize(Mode::Team, Some(&member), &decide).is_err());
        assert_eq!(
            authorize(Mode::Team, Some(&member), &Action::ProposeNote),
            Ok(())
        );
        assert!(authorize(Mode::Team, Some(&viewer), &decide).is_err());
        assert!(authorize(Mode::Team, Some(&viewer), &Action::ProposeNote).is_err());
        assert!(authorize(Mode::Team, None, &Action::ProposeNote).is_err());
        assert_eq!(
            authorize(Mode::Personal, None, &Action::ProposeNote),
            Ok(())
        );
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

    #[test]
    fn workspace_rules_matching_precedence_and_chaining_safety() {
        use styr_core::event::{ToolInfo, ToolKind};
        use styr_core::team::{ApprovalLevel, WorkspaceApprovalRule};

        let rule =
            |id: &str, kind: &str, prefix: Option<&str>, level: ApprovalLevel, chain: bool| {
                WorkspaceApprovalRule {
                    id: id.into(),
                    tool_kind: kind.into(),
                    prefix: prefix.map(str::to_owned),
                    level,
                    allow_shell_chaining: chain,
                    added_by: Some("Alice".into()),
                    added_ms: 1,
                }
            };
        let bash = |cmd: &str| ToolInfo {
            name: "Bash".into(),
            kind: ToolKind::Execute,
            title: cmd.into(),
            input: serde_json::json!({"command": cmd}),
            locations: vec![],
        };
        let edit = ToolInfo {
            name: "Edit".into(),
            kind: ToolKind::Edit,
            title: "Edit file".into(),
            input: serde_json::json!({}),
            locations: vec![],
        };

        // Longest prefix wins: "git commit" (Approver) beats "git" (AutoAllow).
        let rules = vec![
            rule(
                "r1",
                "execute",
                Some("git"),
                ApprovalLevel::AutoAllow,
                false,
            ),
            rule(
                "r2",
                "execute",
                Some("git commit"),
                ApprovalLevel::Approver,
                false,
            ),
            rule("r3", "edit", None, ApprovalLevel::Member, false),
        ];
        assert_eq!(
            evaluate_workspace_rules(&rules, &bash("git status")).map(|r| r.level),
            Some(ApprovalLevel::AutoAllow)
        );
        assert_eq!(
            evaluate_workspace_rules(&rules, &bash("git commit -m hi")).map(|r| r.level),
            Some(ApprovalLevel::Approver)
        );
        assert_eq!(
            evaluate_workspace_rules(&rules, &edit).map(|r| r.level),
            Some(ApprovalLevel::Member)
        );

        // Deny beats allow at equal specificity.
        let tied = vec![
            rule(
                "a",
                "execute",
                Some("cargo test"),
                ApprovalLevel::AutoAllow,
                false,
            ),
            rule(
                "d",
                "execute",
                Some("cargo test"),
                ApprovalLevel::Deny,
                false,
            ),
        ];
        assert_eq!(
            evaluate_workspace_rules(&tied, &bash("cargo test --workspace")).map(|r| r.level),
            Some(ApprovalLevel::Deny)
        );

        for level in [ApprovalLevel::AutoAllow, ApprovalLevel::Member] {
            for prefix in [Some("cargo test"), None] {
                let safe_rules = [rule("ct", "execute", prefix, level, false)];
                for chained in [
                    "cargo test; echo done",
                    "cargo test && echo done",
                    "cargo test || echo done",
                    "cargo test | cat",
                    "cargo test `echo done`",
                    "cargo test $(echo done)",
                    "cargo test\necho done",
                    "cargo test & echo done",
                    "cargo test <(echo done)",
                    "cargo test >(cat)",
                    "cargo test > output",
                    "cargo test < input",
                ] {
                    assert_eq!(
                        evaluate_workspace_rules(&safe_rules, &bash(chained)),
                        None,
                        "{level:?} rule with prefix {prefix:?} matched {chained:?}"
                    );
                }
            }
        }

        // Explicit allow_shell_chaining = true permits it.
        let opt_in = vec![rule(
            "ct-chain",
            "execute",
            Some("cargo test"),
            ApprovalLevel::AutoAllow,
            true,
        )];
        assert_eq!(
            evaluate_workspace_rules(&opt_in, &bash("cargo test | head")).map(|r| r.level),
            Some(ApprovalLevel::AutoAllow)
        );

        // Deny still matches chained commands.
        let deny_rules = vec![rule(
            "d-rm",
            "execute",
            Some("rm"),
            ApprovalLevel::Deny,
            false,
        )];
        assert_eq!(
            evaluate_workspace_rules(&deny_rules, &bash("rm -rf / && echo done")).map(|r| r.level),
            Some(ApprovalLevel::Deny)
        );
    }
}
