//! Goal permits: the owner allows a goal's routine steps once, instead of request by
//! request. The lead proposes one (`styr goal permit --check "cargo test"`), it shows on
//! the goal's card, and while it's granted the goal's helpers edit and commit in their own
//! worktree and run the named checks without asking. Everything else asks as usual.
//!
//! The rules are a night's (`night::explore::decide` and `night::guard`), and so is the
//! start: reading a command's text isn't enough on its own, so only a helper that Styrman
//! started restricted, in a worktree of its own, works under the permit. On top of those
//! rules a permit covers only what its card lists (`covers`).
//!
//! Claude and Codex helpers. A Claude helper's requests are answered by the permit. Codex
//! asks in its own terminal menu, after its hook returned, and the menu doesn't say how far
//! outside its sandbox a yes reaches, so a permit never answers it: a Codex helper starts
//! in its `workspace-write` sandbox (no network) that can also write its git folders and
//! its build folders, so edits, commits and the checks run without asking, and what leaves
//! the sandbox still shows Codex's menu. agy can't be restricted: it starts as always and
//! asks for everything.
//!
//! A permit ends for good when it's revoked, the goal's text changes, the lead ends (a
//! fresh lead takes it along first) or the lead says the goal is done.

use super::night::explore::{
    AttemptGit, Restriction, action_text, restricted_command_in, restriction, write_night_plugin,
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
    lead: SessionId,
    checks: Vec<String>,
    restriction: Restriction,
    /// Styrman's hooks for a restricted Claude (none for Codex).
    plugin: Option<PathBuf>,
}

impl PermitStart {
    pub(crate) fn is_codex(&self) -> bool {
        matches!(self.restriction, Restriction::Codex)
    }

    /// Added to a Codex helper's first prompt.
    pub(crate) fn codex_prompt_note(&self) -> Option<String> {
        self.is_codex().then(|| {
            "Your sandbox has no network: a build or test that needs new crates or packages fails (cargo is offline). If that happens, say so and report it to the lead instead of working around it.".into()
        })
    }

    /// What a Codex helper under the permit is told (None for any other agent).
    pub(crate) fn codex_notice(&self) -> Option<String> {
        self.is_codex().then(|| {
            "Goal permit: this Codex helper runs in Codex's sandbox. It edits and commits in its worktree and builds in its own build folder without asking, with no network: a build that needs new crates or packages fails (cargo is set to offline), so say so and ask the lead rather than working around it. Anything outside the sandbox still shows Codex's menu and asks you.".into()
        })
    }
}

/// The value of `NAME=value` among the assignments a command starts with (as the launcher
/// quotes them, in single quotes or bare), or None. Read one word at a time from the
/// start, so a value that merely contains ` NAME=` doesn't count.
fn shell_assignment(command: &str, name: &str) -> Option<String> {
    let mut rest = command.trim_start();
    loop {
        let eq = rest.find('=')?;
        let key = &rest[..eq];
        if key.is_empty() || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return None;
        }
        let mut out = String::new();
        let mut chars = rest[eq + 1..].char_indices();
        let mut quoted = false;
        let mut end = rest.len();
        while let Some((at, c)) = chars.next() {
            match c {
                '\'' => quoted = !quoted,
                '\\' if !quoted => out.push(chars.next()?.1),
                c if c.is_whitespace() && !quoted => {
                    end = eq + 1 + at;
                    break;
                }
                c => out.push(c),
            }
        }
        if quoted {
            return None;
        }
        if key == name {
            return (!out.is_empty()).then_some(out);
        }
        rest = rest[end..].trim_start();
    }
}

/// The checks as they'll be matched, or why one can't be in a permit (a night's rules
/// for its allow list).
fn permit_checks(checks: &[String]) -> Result<Vec<String>> {
    let mut out: Vec<String> = vec![];
    for check in checks {
        // Spelled as requests are when they're compared: the whole command counts.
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
/// whose files can't be told. `cwd`: where the request runs.
fn writes_config(tool: &ToolInfo, worktree: &Path, cwd: &Path) -> bool {
    let Some(paths) = learn::tool_paths(tool) else {
        return true;
    };
    paths.iter().any(|path| {
        // The worktree itself lies inside a `.git` folder: judge what's below it.
        let (Some(tree), Some(at)) = (learn::resolve(worktree), learn::resolve(&cwd.join(path)))
        else {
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

/// Whether a request that runs in `cwd` works on the checkout `worktree`: a folder of it,
/// not of another checkout inside it.
fn in_checkout(worktree: &Path, cwd: &Path) -> bool {
    let (Some(tree), Some(at)) = (learn::resolve(worktree), learn::resolve(cwd)) else {
        return false;
    };
    at.is_dir()
        && at.starts_with(&tree)
        && at
            .ancestors()
            .take_while(|dir| *dir != tree)
            .all(|dir| dir.join(".git").symlink_metadata().is_err())
}

/// The words of a command in which the shell would act on nothing: no chaining,
/// expansion, redirection, globs or escapes outside the quotes that make them text.
fn literal_words(command: &str) -> Option<Vec<String>> {
    let mut quote = None;
    for c in command.chars() {
        let active = match quote {
            Some('\'') => false,
            Some(_) => matches!(c, '$' | '`' | '\\'),
            None => c.is_control() || ";|&<>()$`\\#*?[]{}~!".contains(c),
        };
        if active {
            return None;
        }
        match quote {
            Some(q) if q == c => quote = None,
            None if matches!(c, '\'' | '"') => quote = Some(c),
            _ => {}
        }
    }
    guard::words(command)
}

/// `git add <files>` or `git commit -m <message>`, with no option that does more than
/// stage files or make a new commit.
fn commits(command: &str) -> bool {
    let Some(words) = literal_words(command) else {
        return false;
    };
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    match words.as_slice() {
        ["git", "add", rest @ ..] => {
            let options = rest.iter().take_while(|w| **w != "--");
            !rest.is_empty()
                && options
                    .filter(|w| w.starts_with('-'))
                    .all(|w| matches!(*w, "-A" | "--all" | "-u" | "--update" | "-v" | "--verbose"))
        }
        ["git", "commit", rest @ ..] => {
            let mut message = false;
            let mut rest = rest.iter();
            while let Some(word) = rest.next() {
                match *word {
                    "--" => break,
                    "--all" | "--quiet" | "--signoff" | "--verbose" => {}
                    w if w.starts_with("--message=") => message = true,
                    // `-m`, `-am`, `-q`, …: the message is the next word.
                    w if w == "--message"
                        || (w.ends_with('m') && short_options(&w[..w.len() - 1])) =>
                    {
                        if rest.next().is_none() {
                            return false;
                        }
                        message = true;
                    }
                    w if w.len() > 1 && short_options(w) => {}
                    w if w.starts_with('-') => return false,
                    _ => {}
                }
            }
            message
        }
        _ => false,
    }
}

/// `-`, then only options of `git commit` that take no value and change nothing but the
/// new commit.
fn short_options(word: &str) -> bool {
    word.strip_prefix('-')
        .is_some_and(|flags| flags.chars().all(|c| "aqsv".contains(c)))
}

/// Whether a permit with these `checks` covers a request of its helper in `worktree`:
/// exactly what the goal's card lists, and nothing a night would refuse. `cwd` is the
/// folder the agent's hook says it runs in.
fn covers(checks: &[String], worktree: &Path, cwd: &Path, tool: &ToolInfo) -> bool {
    // Claude asking to leave its sandbox for a command is outside the permit, whatever
    // the command.
    if tool
        .input
        .get("dangerouslyDisableSandbox")
        .is_some_and(|v| v != &serde_json::Value::Bool(false) && !v.is_null())
        || !in_checkout(worktree, cwd)
    {
        return false;
    }
    let allow = match (tool.kind, tool.name.as_str()) {
        (ToolKind::Edit, "Edit" | "Write" | "MultiEdit" | "NotebookEdit")
            if !writes_config(tool, worktree, cwd) =>
        {
            vec![INSIDE_WORKTREE.to_owned()]
        }
        (ToolKind::Execute, "Bash") => {
            let Some(command) = crate::policy::extract_command(tool) else {
                return false;
            };
            if commits(command) {
                vec![]
            } else if learn::resolve(worktree) == learn::resolve(cwd)
                && let Some(check) = crate::policy::normalize_prefix(command)
                && checks.contains(&check)
            {
                // The whole command, where the owner would run it: in a subfolder the
                // same words can run something else.
                vec![check]
            } else {
                return false;
            }
        }
        _ => return false,
    };
    // The night's rules judge relative paths from where the request really runs.
    let mut tool = tool.clone();
    let Some(input) = tool.input.as_object_mut() else {
        return false;
    };
    for other in ["workdir", "working_directory", "dir"] {
        if input.contains_key(other) {
            return false;
        }
    }
    input.insert("cwd".into(), cwd.to_string_lossy().into());
    let rules = Unattended {
        allow,
        ..Default::default()
    };
    explore::decide(&rules, &tool, worktree, None).0
}

fn checks_text(checks: &[String]) -> String {
    checks
        .iter()
        .map(|c| format!("`{c}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// "edit and commit in their own worktree and run exactly `cargo test`"
fn scope_text(checks: &[String]) -> String {
    if checks.is_empty() {
        "edit and commit in their own worktree".into()
    } else {
        format!(
            "edit and commit in their own worktree and run exactly {}",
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
                "Asked for a goal permit: Claude helpers may {} without asking. Open the goal to allow it.",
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
                "I allowed the goal permit: Claude helpers you start from now on with `--worktree` may {scope} without asking. Codex helpers work in their own sandbox (edits, commits and builds in their folders, no network) and ask for anything outside it. Anything else still asks, and so do agy helpers. Carry on with the goal."
            ),
            GoalPermitState::Declined => {
                "I declined the goal permit, so helpers ask as usual. Carry on with the goal."
                    .to_owned()
            }
            _ => {
                self.record_notice(
                    &lead,
                    Level::Info,
                    "Goal permit revoked: its Claude helpers ask again from now on. A Codex helper already running keeps its sandbox until it ends.".into(),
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
    /// permit covers it. None: it asks as usual. `cwd` is the hook's own. Called with the
    /// store locked.
    pub(super) fn permit_decision(
        &self,
        store: &crate::store::Store,
        session: &SessionId,
        cwd: Option<&Path>,
        tool: &ToolInfo,
        options: &[PermissionOption],
    ) -> Result<Option<AutomaticDecision>> {
        // Without the folder it runs in, a request can't be judged.
        let (Some(cwd), Some(permit)) = (cwd, store.helper_permit(session)?) else {
            return Ok(None);
        };
        if !covers(&permit.checks, &permit.worktree, cwd, tool) {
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
    /// granted one, Err(why) for an agent that can't work under one.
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
        match agent {
            AgentKind::Claude | AgentKind::Codex => {}
            _ => {
                return Ok(Some(Err(format!(
                    "{} can't be limited to its worktree",
                    explore::agent_label(agent)
                ))));
            }
        }
        let restriction = match restriction(agent, self.explore.help(agent).as_deref()) {
            Ok(restriction) => restriction,
            Err(why) => return Ok(Some(Err(why))),
        };
        // `--restricted` leaves out the user's plugins, so Styrman's hooks come along.
        // Codex keeps its own hooks.
        let plugin = match restriction {
            Restriction::Claude { .. } => Some(write_night_plugin(
                &self
                    .data_dir_path()
                    .context("no data folder")?
                    .join("goal-permits/plugin"),
            )?),
            Restriction::Codex => None,
        };
        Ok(Some(Ok(PermitStart {
            permit: permit.id,
            lead,
            checks: permit.checks,
            restriction,
            plugin,
        })))
    }

    /// A Codex helper's object store (loose objects only), by its worktree's name.
    fn permit_store(&self, tree: &Path) -> Result<PathBuf> {
        let dir = self
            .data_dir_path()
            .context("no data folder")?
            .join("goal-permits/stores");
        std::fs::create_dir_all(&dir)?;
        Ok(dir
            .canonicalize()?
            .join(tree.file_name().context("a worktree without a name")?))
    }

    /// Before a Codex helper starts: its store, listed in the repository's alternates so
    /// the repository sees every commit it makes.
    fn prepare_permit_store(&self, tree: &Path) -> Result<AttemptGit> {
        let g = AttemptGit::of(tree, &self.permit_store(tree)?)?;
        std::fs::create_dir_all(g.objects())?;
        explore::add_alternate(&g.common, &g.objects())?;
        Ok(g)
    }

    /// Whether a Codex helper's store exists for `tree`.
    pub(crate) fn has_permit_store(&self, tree: &Path) -> bool {
        self.permit_store(tree)
            .is_ok_and(|s| std::fs::symlink_metadata(s).is_ok())
    }

    /// Once its agent has stopped, and before styrd trusts the worktree: the helper's
    /// objects go into the repository (checked, see `import_store`) and its worktree's
    /// git links are checked to be the ones git made.
    pub(crate) fn import_permit_store(&self, repo: &Path, tree: &Path, branch: &str) -> Result<()> {
        let store = self.permit_store(tree)?;
        let common = explore::common_dir(repo)?;
        let staging = self
            .data_dir_path()
            .context("no data folder")?
            .join("goal-permits/staging");
        explore::import_store(&common, &store, &staging, repo, branch)
            .map_err(|e| anyhow::anyhow!("the helper's objects were not imported: {e:#}"))?;
        explore::verify_night_tree(repo, tree)
    }

    /// A discarded helper's store: out of the alternates and deleted.
    pub(crate) fn drop_permit_store(&self, repo: &Path, tree: &Path) -> Result<()> {
        let Ok(store) = self.permit_store(tree) else {
            return Ok(());
        };
        if std::fs::symlink_metadata(&store).is_ok() {
            explore::remove_alternate(&explore::common_dir(repo)?, &store)?;
            std::fs::remove_dir_all(&store)?;
        }
        Ok(())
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
        // Revoked (or ended) since the start was read: it starts as limited, and asks.
        let still = self
            .lock()
            .store
            .goal_permit(&start.lead)?
            .is_some_and(|p| p.id == start.permit && p.state == GoalPermitState::Granted);
        if !still {
            for helper in self.terminals.sessions_of(launch) {
                self.record_notice(
                    &helper,
                    Level::Warning,
                    "The goal permit ended before this helper started, so it asks as usual.".into(),
                );
            }
            return open(title, cwd, command, launch, workspace);
        }
        // A Codex helper's commits go to a store of its own, which the repository sees
        // through its alternates; Claude's go to the repository's own.
        let git = if start.is_codex() {
            self.prepare_permit_store(cwd)?
        } else {
            AttemptGit::with_shared_store(cwd)?
        };
        // Codex's sandbox also writes the build folders the launch named.
        let builds: Vec<PathBuf> = ["CARGO_TARGET_DIR", "STYRMAN_SCRATCH_DIR"]
            .iter()
            .filter_map(|name| shell_assignment(command, name))
            .map(PathBuf::from)
            .collect();
        let command = restricted_command_in(
            command,
            &start.restriction,
            &git,
            start.plugin.as_deref(),
            true,
            &builds,
        );
        if start.is_codex() {
            // Nothing is answered for it: it runs in its sandbox and asks in its own menu.
            // Its notice comes with the launch (`PermitStart::codex_notice`).
            return open(title, cwd, &command, launch, workspace);
        }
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
