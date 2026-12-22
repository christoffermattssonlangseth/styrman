//! Goal permits: the owner allows a goal's routine steps once, instead of request by
//! request. The lead proposes one (`styr goal permit --check "cargo test"`), it shows on
//! the goal's card, and while it's granted the goal's helpers edit and commit in their own
//! worktree and run the named checks without asking. Everything else asks as usual.
//!
//! The rules are a night's (`night::explore::decide` and `night::guard`), and so is the
//! start: reading a command's text isn't enough on its own, so only a helper that Styrman
//! started restricted, in a worktree of its own, works under the permit. An agent that
//! can't be restricted (agy) starts as always and asks for everything.
//!
//! A permit ends when it's revoked, the goal's text changes, the lead ends (a fresh lead
//! takes it along) or the lead says the goal is done.

use super::night::explore::{
    AttemptGit, Restriction, action_text, restricted_command, restriction, write_night_plugin,
};
use super::night::plan::{INSIDE_WORKTREE, Unattended};
use super::night::{explore, guard};
use super::{AutomaticDecision, BusMsg, Daemon, learn, now_ms};
use crate::daemon::audit::{AuditEntry, AuditKind};
use anyhow::{Context, Result, bail, ensure};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use styr_core::event::{
    Level, PermissionDecision, PermissionDecisionKind, PermissionDecisionScope, PermissionOption,
    ToolInfo, ToolKind,
};
use styr_core::ids::{AgentKind, DeviceId, SessionId};
use styr_core::phone::{GoalPermit, GoalPermitState};

const MAX_CHECKS: usize = 8;
const MAX_CHECK_LEN: usize = 200;
/// Phones hear about answered requests at most this often.
const PUBLISH_EVERY: Duration = Duration::from_secs(5);
/// Folders in a worktree that set up git, agents or Styrman itself: editing them asks.
const CONFIG_DIRS: &[&str] = &[".git", ".claude", ".codex", ".styrman"];

/// Whether an update of the briefs is already on its way.
#[derive(Default)]
pub(super) struct Publishing(Arc<AtomicBool>);

/// How a goal's next helper starts under its permit.
#[derive(Clone)]
pub(crate) struct PermitStart {
    permit: String,
    checks: Vec<String>,
    restriction: Restriction,
    plugin: Option<PathBuf>,
}

/// The checks as they'll be matched, or why one can't be in a permit (a night's rules
/// for its allow list).
fn permit_checks(checks: &[String]) -> Result<Vec<String>> {
    let mut out: Vec<String> = vec![];
    for check in checks {
        // Spelled as requests are when they're compared.
        let check = crate::policy::normalize_prefix(check)
            .context("a check is a command with balanced quotes")?;
        ensure!(
            check.chars().count() <= MAX_CHECK_LEN && !check.contains(char::is_control),
            "a check is one short command"
        );
        ensure!(
            !learn::risky_command(&check)
                && !crate::policy::has_shell_chaining(&check)
                && !check.contains(['$', '\\', '(', ')', '#']),
            "{check:?} can't be in a goal permit (it can push, delete or run anything)"
        );
        ensure!(
            !check.ends_with('/'),
            "{check:?} is a folder; name the command to run"
        );
        if let Some(why) = guard::allow_entry_problem(&check) {
            bail!("{why}");
        }
        if !out.contains(&check) {
            out.push(check);
        }
    }
    ensure!(
        out.len() <= MAX_CHECKS,
        "a goal permit names at most {MAX_CHECKS} checks"
    );
    Ok(out)
}

/// A write to a file that sets up git, an agent or Styrman (see `CONFIG_DIRS`), or one
/// whose files can't be told.
fn writes_config(tool: &ToolInfo, worktree: &Path) -> bool {
    if !matches!(
        tool.kind,
        ToolKind::Edit | ToolKind::Delete | ToolKind::Move
    ) {
        return false;
    }
    let Some(mut paths) = learn::tool_paths(tool) else {
        return true;
    };
    if let Some(patch) = ["patch", "input", "command"]
        .iter()
        .find_map(|k| tool.input.get(*k).and_then(|v| v.as_str()))
        .or(tool.input.as_str())
    {
        paths.extend(
            styr_adapter_codex::patch_paths(patch)
                .paths
                .iter()
                .map(PathBuf::from),
        );
    }
    paths.iter().any(|path| {
        // The worktree itself lies inside a `.git` folder: judge what's below it.
        let (Some(tree), Some(at)) = (
            learn::resolve(worktree),
            learn::resolve(&worktree.join(path)),
        ) else {
            return true;
        };
        let Ok(rel) = at.strip_prefix(&tree) else {
            return true;
        };
        rel.components().any(|c| match c {
            Component::Normal(name) => CONFIG_DIRS.iter().any(|dir| name.eq_ignore_ascii_case(dir)),
            _ => true,
        })
    })
}

/// Whether a permit with these `checks` covers a request of its helper in `worktree`.
fn covers(checks: &[String], worktree: &Path, tool: &ToolInfo) -> bool {
    // Claude asking to leave its sandbox for a command is outside the permit, whatever
    // the command.
    if tool
        .input
        .get("dangerouslyDisableSandbox")
        .is_some_and(|v| v != &serde_json::Value::Bool(false) && !v.is_null())
        || writes_config(tool, worktree)
    {
        return false;
    }
    let mut allow = vec![INSIDE_WORKTREE.to_owned()];
    if tool.kind == ToolKind::Execute {
        // A check is a command, never the name of a tool.
        allow.extend_from_slice(checks);
        // A night's agents may also show files on the phone; not part of a permit.
        if crate::policy::extract_command(tool).and_then(guard::builtin) == Some("styr show") {
            return false;
        }
    }
    let rules = Unattended {
        allow,
        ..Default::default()
    };
    explore::decide(&rules, tool, worktree, None).0
}

fn checks_text(checks: &[String]) -> String {
    checks
        .iter()
        .map(|c| format!("`{c}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// "edit and commit in their own worktree and run `cargo test`"
fn scope_text(checks: &[String]) -> String {
    if checks.is_empty() {
        "edit and commit in their own worktree".into()
    } else {
        format!(
            "edit and commit in their own worktree and run {}",
            checks_text(checks)
        )
    }
}

impl Daemon {
    /// The lead asks for its goal's permit. Asking again for the same one changes nothing.
    pub(super) fn propose_goal_permit(
        self: &Arc<Self>,
        lead: &SessionId,
        checks: &[String],
    ) -> Result<GoalPermit> {
        let checks = permit_checks(checks)?;
        let permit = {
            let mut g = self.lock();
            let (_, rev) = g
                .store
                .brief_revision(lead)?
                .context("this session leads no goal yet; run `styr goal adopt` first")?;
            ensure!(
                g.store.current_goal_lead(lead)? == *lead,
                "this goal has moved to another session"
            );
            if let Some(now) = g.store.goal_permit(lead)?
                && now.checks == checks
            {
                match now.state {
                    GoalPermitState::Proposed | GoalPermitState::Granted => return Ok(now),
                    GoalPermitState::Declined | GoalPermitState::Revoked => {
                        bail!("The owner said no to this permit. Carry on without it.")
                    }
                    GoalPermitState::Ended | GoalPermitState::Unknown => {}
                }
            }
            let id = ulid::Ulid::generate().to_string();
            g.store
                .propose_goal_permit(lead, &id, rev, &checks, now_ms())?;
            g.store.goal_permit(lead)?.context("saving the permit")?
        };
        self.record_notice(
            lead,
            Level::Info,
            format!(
                "Asked for a goal permit: helpers may {} without asking. Open the goal to allow it.",
                scope_text(&checks)
            ),
        );
        let _ = self.bus.send(BusMsg::BriefsChanged);
        if permit.state == GoalPermitState::Proposed
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            let note = crate::push::Notification {
                title: "Goal permit".into(),
                body: "Let this goal's helpers do their routine steps without asking each time? Open the goal to decide.".into(),
                session: Some(lead.clone()),
                category: Some("GOAL_PERMIT"),
                collapse_id: Some(format!("goal-permit-{lead}")),
                request: None,
            };
            let daemon = self.clone();
            runtime.spawn(async move {
                daemon.push_to_devices(&note, true).await;
            });
        }
        Ok(permit)
    }

    /// The lead finished the goal, or gave it up: its permit is over.
    pub(super) fn end_goal_permit(&self, lead: &SessionId) -> Result<Option<GoalPermit>> {
        let permit = {
            let g = self.lock();
            if let Some(permit) = g.store.goal_permit(lead)?
                && permit.state.is_open()
            {
                g.store
                    .set_goal_permit_state(&permit.id, GoalPermitState::Ended, now_ms())?;
            }
            g.store.goal_permit(lead)?
        };
        let _ = self.bus.send(BusMsg::BriefsChanged);
        Ok(permit)
    }

    /// The owner allows the permit they were shown, or declines or revokes it. From here
    /// on no request is answered by a permit that isn't granted.
    pub(crate) fn answer_goal_permit(
        &self,
        lead: &SessionId,
        permit: &str,
        allow: bool,
        device: DeviceId,
    ) -> Result<()> {
        let (lead, checks, state) = {
            let g = self.lock();
            let lead = g.store.current_goal_lead(lead)?;
            let now = g
                .store
                .goal_permit(&lead)?
                .context("this goal has no permit")?;
            ensure!(
                now.id == permit,
                "The permit changed. Check what it allows, then answer again."
            );
            let state = match (now.state, allow) {
                (GoalPermitState::Proposed, true) => GoalPermitState::Granted,
                (GoalPermitState::Proposed, false) => GoalPermitState::Declined,
                (GoalPermitState::Granted, false) => GoalPermitState::Revoked,
                (GoalPermitState::Granted, true) => return Ok(()),
                _ => bail!("This permit is no longer open."),
            };
            g.store.set_goal_permit_state(permit, state, now_ms())?;
            (lead, now.checks, state)
        };
        let _ = self.bus.send(BusMsg::BriefsChanged);
        let scope = scope_text(&checks);
        let message = match state {
            GoalPermitState::Granted => format!(
                "I allowed the goal permit: helpers you start from now on with `--worktree` may {scope} without asking. Anything else still asks. Carry on with the goal."
            ),
            GoalPermitState::Declined => {
                "I declined the goal permit, so helpers ask as usual. Carry on with the goal."
                    .to_owned()
            }
            _ => {
                self.record_notice(
                    &lead,
                    Level::Info,
                    "Goal permit revoked: its helpers ask again from now on.".into(),
                );
                return Ok(());
            }
        };
        if let Err(error) = self.send_prompt_from(&lead, &message, device, None, false) {
            tracing::warn!(%error, %lead, "couldn't tell the lead about its goal permit");
        }
        Ok(())
    }

    /// A request from a helper working under a granted permit, answered and logged if the
    /// permit covers it. None: it asks as usual. Called with the store locked.
    pub(super) fn permit_decision(
        &self,
        store: &crate::store::Store,
        session: &SessionId,
        tool: &ToolInfo,
        options: &[PermissionOption],
    ) -> Result<Option<AutomaticDecision>> {
        let Some(permit) = store.helper_permit(session)? else {
            return Ok(None);
        };
        if !covers(&permit.checks, &permit.worktree, tool) {
            return Ok(None);
        }
        let Some(outcome) = learn::allow_once(options) else {
            return Ok(None);
        };
        let action = action_text(tool);
        store.add_goal_permit_answer(&permit.id, session, &action, now_ms())?;
        store.insert_audit(
            &AuditEntry::new(
                AuditKind::Approve,
                format!("goal permit of {}: allowed `{action}`", permit.lead),
            )
            .session(session.as_str()),
        )?;
        self.publish_permits_soon();
        Ok(Some(AutomaticDecision {
            outcome,
            notice: format!("Goal permit: allowed `{action}`"),
            warning: false,
            decided_by: PermissionDecision {
                kind: PermissionDecisionKind::GoalPermit,
                text: "Allowed by the goal permit".into(),
                scope: PermissionDecisionScope::Repo,
                scope_name: learn::repo_name(&permit.worktree.to_string_lossy()),
                workspace_id: None,
                change_at: "the goal's card".into(),
                changed_by: "the owner".into(),
                destination: None,
            },
        }))
    }

    /// The card's count and list, a little later and once for a burst of answers.
    fn publish_permits_soon(&self) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let pending = self.permit_publishing.0.clone();
        if pending.swap(true, Ordering::SeqCst) {
            return;
        }
        let bus = self.bus.clone();
        runtime.spawn(async move {
            tokio::time::sleep(PUBLISH_EVERY).await;
            pending.store(false, Ordering::SeqCst);
            let _ = bus.send(BusMsg::BriefsChanged);
        });
    }

    /// How a helper `parent` starts would work under its goal's permit: None without a
    /// granted one, Err(why) for an agent that can't be restricted.
    pub(super) fn permit_start(
        &self,
        parent: &SessionId,
        agent: AgentKind,
    ) -> Result<Option<Result<PermitStart, String>>> {
        let Some(lead) = self.goal_lead_for(parent)? else {
            return Ok(None);
        };
        let Some(permit) = self
            .lock()
            .store
            .goal_permit(&lead)?
            .filter(|p| p.state == GoalPermitState::Granted)
        else {
            return Ok(None);
        };
        let help = match agent {
            AgentKind::Claude | AgentKind::Codex => self.explore.help(agent),
            _ => None,
        };
        let restriction = match restriction(agent, help.as_deref()) {
            Ok(restriction) => restriction,
            Err(why) => return Ok(Some(Err(why))),
        };
        // `--restricted` leaves out the user's plugins, so Styrman's hooks come along.
        let plugin = match agent {
            AgentKind::Claude => Some(write_night_plugin(
                &self
                    .data_dir_path()
                    .context("no data folder")?
                    .join("goal-permits/plugin"),
            )?),
            _ => None,
        };
        Ok(Some(Ok(PermitStart {
            permit: permit.id,
            checks: permit.checks,
            restriction,
            plugin,
        })))
    }

    /// Opens a helper's terminal in its new worktree `cwd`, restricted, and puts the
    /// helper under the permit before its agent can ask for anything.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn open_permitted<F>(
        &self,
        start: &PermitStart,
        title: &str,
        cwd: &Path,
        command: &str,
        launch: &str,
        workspace: Option<&str>,
        open: F,
    ) -> Result<&'static str>
    where
        F: FnOnce(&str, &Path, &str, &str, Option<&str>) -> Result<&'static str>,
    {
        let git = AttemptGit::with_shared_store(cwd)?;
        let command = restricted_command(
            command,
            &start.restriction,
            &git,
            start.plugin.as_deref(),
            true,
        );
        for helper in self.terminals.sessions_of(launch) {
            let added =
                self.lock()
                    .store
                    .add_goal_permit_helper(&start.permit, &helper, launch, &git.tree);
            match added {
                Ok(()) => self.record_notice(
                    &helper,
                    Level::Info,
                    format!(
                        "Goal permit: this helper may {} without asking. It runs in its agent's own sandbox, without network; anything else asks.",
                        scope_text(&start.checks).replace("their", "its")
                    ),
                ),
                // Replaced since: it starts as limited, and asks for everything.
                Err(error) => {
                    tracing::warn!(%error, %helper, "couldn't put a helper under its goal permit");
                }
            }
        }
        open(title, cwd, &command, launch, workspace)
    }
}

#[cfg(test)]
#[path = "goal_permit_tests.rs"]
mod tests;
