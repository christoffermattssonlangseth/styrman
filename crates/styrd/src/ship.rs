//! "Ship it": work items marked ready are merged, checked, installed and watched
//! by the steps the repository describes in `.styrman/ship.toml`, after one tap
//! by the owner (docs/guide.md). The merge happens here, in a worktree of its
//! own; everything after it runs in a process that outlives styrd (`runner`).

use super::worktrees::{
    branch_tip, commit_count, create, delete_branch, git, git_as_committer, remove,
};
use super::{BusMsg, Daemon};
use crate::api::Need;
use crate::push::Notification;
use crate::workload::{Permit, Ticket, WaitError};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use styr_core::audit::{AuditEntry, AuditKind};
use styr_core::checks::CheckCommand;
use styr_core::event::now_ms;
use styr_core::ship::*;
use styr_core::work::WorkItem;
use styr_core::workload::WorkloadKind;

#[path = "ship/config.rs"]
mod config;
#[path = "ship/iphone.rs"]
mod iphone;
#[path = "ship/runner.rs"]
pub(crate) mod runner;

const POLL: Duration = Duration::from_millis(300);
/// A runner gone this long without having finished is started again.
const RUNNER_GONE: Duration = Duration::from_secs(5);
const RUNNER_STARTS: u32 = 3;
/// How long a finished ship stays on the card.
const SHOW_INSTALLED_MS: i64 = 60 * 60 * 1000;
const SHOW_OTHER_MS: i64 = 24 * 60 * 60 * 1000;
/// Run folders (they hold the backups) and rows kept.
const FOLDERS_KEPT: usize = 5;
const RUNS_KEPT: usize = 50;
const ITEMS_MAX: usize = 30;

#[derive(Default)]
pub(crate) struct Ship {
    /// Held while a tap is checked and recorded, so two can't both start.
    starting: Mutex<()>,
    launch: Mutex<runner::Launch>,
}

/// A shipped work item, as it was when it was tapped.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Shipped {
    id: String,
    title: String,
    /// The full commit id.
    commit: String,
    /// The commit as the work item had it.
    recorded: String,
}

/// A ship as stored.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ShipRecord {
    pub run: ShipRun,
    pub repo: String,
    sha256: String,
    base: String,
    base_commit: String,
    items: Vec<Shipped>,
    /// Whose tap it was: it must still be an owner's when the ship begins.
    #[serde(default)]
    device: String,
    #[serde(default)]
    tree: Option<PathBuf>,
    #[serde(default)]
    branch: Option<String>,
    /// The runner has its plan: from here on the run's folder says how far it is.
    #[serde(default)]
    launched: bool,
    /// The base branch holds the work now, so its own branch can go.
    #[serde(default)]
    landed: bool,
}

impl ShipRecord {
    fn workload_id(&self) -> String {
        format!("ship-{}", self.run.id)
    }

    fn label(&self) -> String {
        let n = self.items.len();
        let s = if n == 1 { "" } else { "s" };
        format!("Ship {} ({n} change{s})", name_of(&self.repo))
    }

    fn step(&mut self, kind: ShipStepKind, state: ShipStepState, summary: Option<String>) {
        if let Some(step) = self.run.steps.iter_mut().find(|s| s.kind == kind) {
            let now = now_ms();
            if state == ShipStepState::Running {
                step.started_ms = Some(now);
            } else {
                step.finished_ms = Some(now);
            }
            step.state = state;
            step.summary = summary;
        }
    }
}

fn name_of(repo: &str) -> String {
    Path::new(repo)
        .file_name()
        .map_or_else(|| repo.to_owned(), |n| n.to_string_lossy().into_owned())
}

fn short(commit: &str) -> &str {
    commit.get(..8).unwrap_or(commit)
}

/// The recipe file as it is in the owner's checkout. Never the one in the work
/// being shipped: that one counts once it has landed and been accepted.
fn read_recipe(repo: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(repo.join(CONFIG_PATH)) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => bail!("{CONFIG_PATH}: {e}"),
    }
}

fn digest(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))
}

/// The commit `name` means in `repo`, in full.
fn resolve(repo: &Path, name: &str) -> Option<String> {
    let commit = format!("{}^{{commit}}", name.trim());
    git(
        repo,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &commit,
        ],
    )
    .ok()
    .filter(|c| !c.is_empty())
}

/// The checks of a recipe without its own: the project's, as the owner's checkout
/// has them and not as the shipped work does. A ship is never unchecked.
fn project_checks(repo: &Path) -> Result<runner::PlanStep> {
    let plan = super::checks::plan_for(repo);
    if let Some(problem) = plan.config_verdict() {
        bail!("{}", problem.summary);
    }
    ensure!(
        !plan.config_off && !plan.commands.is_empty(),
        "This project has no checks to run. Add [checks] to {CONFIG_PATH}."
    );
    Ok(runner::PlanStep {
        commands: plan.commands,
        timeout_secs: plan.timeout_secs,
    })
}

/// Commands as the check runner takes them, named after what they run.
fn plan_step(commands: &config::Commands) -> runner::PlanStep {
    runner::PlanStep {
        commands: commands
            .run
            .iter()
            .map(|run| CheckCommand {
                name: run
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .chars()
                    .take(60)
                    .collect(),
                run: run.clone(),
            })
            .collect(),
        timeout_secs: commands.timeout_secs,
    }
}

impl Daemon {
    pub(crate) fn ship_changed(&self) {
        let _ = self.bus.send(BusMsg::ShipChanged);
    }

    /// The cards for `device`, one per repository with ready work and a recipe;
    /// `None` unless it is an owner's.
    pub(crate) fn ship_cards(&self, device: &str) -> Option<Vec<ShipRepo>> {
        self.check(device, Need::Manage, None).ok()?;
        let mut roots = HashMap::new();
        let mut by_folder: HashMap<PathBuf, Option<PathBuf>> = HashMap::new();
        let mut ready: BTreeMap<PathBuf, Vec<WorkItem>> = BTreeMap::new();
        for (item, cwd) in self.ready_work_items(device)? {
            let root = by_folder
                .entry(cwd)
                .or_insert_with_key(|cwd| super::repos::main_checkout(cwd, &mut roots));
            if let Some(root) = root {
                ready.entry(root.clone()).or_default().push(item);
            }
        }
        // The newest run of each repository, while it's under way or fresh.
        let mut runs: HashMap<PathBuf, ShipRun> = HashMap::new();
        let mut seen = std::collections::HashSet::new();
        let now = now_ms();
        let rows = self.lock().store.ship_runs(RUNS_KEPT).unwrap_or_default();
        for row in rows {
            if !seen.insert(row.repo.clone()) {
                continue;
            }
            let shown = match row.run.outcome {
                ShipOutcome::Queued | ShipOutcome::Running => i64::MAX,
                ShipOutcome::Installed => SHOW_INSTALLED_MS,
                _ if row.run.kept.is_some() => i64::MAX,
                _ => SHOW_OTHER_MS,
            };
            if now - row.run.finished_ms.unwrap_or(now) < shown {
                ready.entry(row.repo.clone().into()).or_default();
                runs.insert(row.repo.into(), row.run);
            }
        }
        Some(
            ready
                .into_iter()
                .filter_map(|(root, items)| {
                    let run = runs.remove(&root);
                    self.ship_card(&root, items, run)
                })
                .collect(),
        )
    }

    fn ship_card(
        &self,
        root: &Path,
        items: Vec<WorkItem>,
        run: Option<ShipRun>,
    ) -> Option<ShipRepo> {
        let repo = root.to_string_lossy().into_owned();
        let mut card = ShipRepo {
            repo_name: name_of(&repo),
            base: String::new(),
            base_commit: String::new(),
            sha256: String::new(),
            recipe: vec![],
            needs_accept: false,
            blocked: None,
            items: vec![],
            left_out: vec![],
            run,
            repo,
        };
        let text = match read_recipe(root) {
            Ok(Some(text)) => text,
            // No recipe: this repository isn't shipped from the app.
            Ok(None) => return card.run.is_some().then_some(card),
            Err(error) => {
                card.blocked = Some(format!("{error:#}"));
                return Some(card);
            }
        };
        card.sha256 = digest(&text);
        let recipe = match config::parse(&text) {
            Ok(recipe) => recipe,
            Err(error) => {
                card.blocked = Some(error);
                return Some(card);
            }
        };
        card.recipe = recipe.shown();
        card.blocked = iphone::problem(root, root, &recipe);
        if recipe.checks.is_none()
            && let Err(why) = project_checks(root)
        {
            card.blocked = Some(format!("{why:#}"));
        }
        card.base = recipe.into;
        let accepted = self
            .lock()
            .store
            .accepted_ship_file(&card.repo)
            .ok()
            .flatten();
        card.needs_accept = accepted.as_deref() != Some(&card.sha256);
        match branch_tip(root, &card.base) {
            Ok(tip) => card.base_commit = tip,
            Err(_) => {
                card.blocked = Some(format!("There is no branch {} here.", card.base));
                return Some(card);
            }
        }
        if let Err(why) = runner::ready_to_land(root, &card.base, None) {
            card.blocked = Some(format!("{why:#}"));
        }
        if card.run.as_ref().is_some_and(|run| run.kept.is_some()) {
            card.blocked =
                Some("The last undo failed. Put things right on the Mac, then say so here.".into());
        }
        for item in items {
            let found = match item.commit.as_deref() {
                None => Err("No commit recorded (`styr work set … --commit`)".to_owned()),
                Some(name) => resolve(root, name)
                    .ok_or_else(|| format!("Commit {name} isn't in this repository")),
            };
            let found = found.and_then(|commit| {
                if card.items.len() == ITEMS_MAX {
                    return Err("Too many at once; ship the others first".into());
                }
                Ok(commit)
            });
            match found {
                Err(reason) => card.left_out.push(ShipLeftOut {
                    title: item.title,
                    reason,
                }),
                Ok(commit) => {
                    let range = format!("{}...{commit}", card.base_commit);
                    let changes = git(root, &["diff", "--shortstat", &range]).ok().map(|s| {
                        if s.is_empty() {
                            format!("Already on {}", card.base)
                        } else {
                            s
                        }
                    });
                    card.items.push(ShipItem {
                        id: item.id,
                        title: item.title,
                        commit,
                        note: item.note,
                        checks: item.derived.checks,
                        changes,
                    });
                }
            }
        }
        Some(card)
    }

    /// The card of `repo` as `device` sees it. A phone's path is only ever looked
    /// up among the cards, never on disk.
    fn ship_card_for(&self, device: &str, repo: &str) -> Result<ShipRepo> {
        self.ship_cards(device)
            .context("Not allowed: only an owner can ship.")?
            .into_iter()
            .find(|card| card.repo == repo)
            .context("Nothing is ready to ship there anymore.")
    }

    pub(crate) fn accept_ship(&self, device: &str, repo: &str, sha256: &str) -> Result<()> {
        let card = self.ship_card_for(device, repo)?;
        ensure!(
            card.sha256 == sha256 && !card.recipe.is_empty(),
            "{CONFIG_PATH} changed again since it was shown. Look at it again before accepting."
        );
        self.lock()
            .store
            .accept_ship_file(repo, sha256, device, now_ms())?;
        self.ship_changed();
        Ok(())
    }

    /// Ship `picks`, exactly as the card showed them. Returns once the run is
    /// queued; it goes on by itself.
    pub(crate) fn start_ship(
        self: &Arc<Self>,
        device: &str,
        repo: &str,
        sha256: &str,
        base_commit: &str,
        picks: &[ShipPick],
    ) -> Result<String> {
        let _one = self.ship.starting.lock().unwrap_or_else(|p| p.into_inner());
        let dirs = self.ship_dir().context("Styrman is still starting.")?;
        let card = self.ship_card_for(device, repo)?;
        ensure!(
            card.run.as_ref().is_none_or(|r| r.outcome.is_done()),
            "A ship is already under way there."
        );
        if let Some(why) = card.blocked {
            bail!("{why}");
        }
        ensure!(!card.needs_accept, "Accept {CONFIG_PATH} first.");
        let changed = "This changed since the card was shown. Look at it again.";
        ensure!(!picks.is_empty(), "Nothing was picked.");
        ensure!(
            card.sha256 == sha256 && card.base_commit == base_commit,
            "{changed}"
        );
        let mut items: Vec<Shipped> = vec![];
        // In the card's order, whatever the phone sent.
        for item in card.items {
            if picks
                .iter()
                .any(|p| p.id == item.id && p.commit == item.commit)
            {
                let recorded = self
                    .lock()
                    .store
                    .work_item(&item.id)?
                    .and_then(|i| i.commit)
                    .filter(|c| resolve(Path::new(repo), c).as_ref() == Some(&item.commit))
                    .context(changed)?;
                items.push(Shipped {
                    id: item.id,
                    title: item.title,
                    commit: item.commit,
                    recorded,
                });
            }
        }
        ensure!(items.len() == picks.len(), "{changed}");
        let row = ShipRecord {
            run: ShipRun {
                id: ulid::Ulid::generate().to_string().to_lowercase(),
                outcome: ShipOutcome::Queued,
                started_ms: now_ms(),
                finished_ms: None,
                titles: items.iter().map(|i| i.title.clone()).collect(),
                steps: card.recipe.iter().map(|s| ShipStep::new(s.kind)).collect(),
                message: None,
                kept: None,
            },
            device: device.to_owned(),
            repo: repo.to_owned(),
            sha256: sha256.to_owned(),
            base: card.base,
            base_commit: base_commit.to_owned(),
            items,
            tree: None,
            branch: None,
            launched: false,
            landed: false,
        };
        self.lock().store.save_ship_run(&row)?;
        let id = row.run.id.clone();
        // It has a heavy build in it, so it takes its turn. Old apps know no
        // kind of its own and would drop the whole queue over one.
        let ticket =
            self.workload
                .enqueue(row.workload_id(), WorkloadKind::Checks, row.label(), None);
        self.ship_changed();
        let (d, runtime) = (self.clone(), tokio::runtime::Handle::try_current().ok());
        std::thread::spawn(move || d.drive_ship(row, ticket, &dirs, runtime));
        Ok(id)
    }

    fn ship_dir(&self) -> Option<PathBuf> {
        Some(self.data_dir_path()?.join("ship"))
    }

    fn save_ship(&self, row: &ShipRecord) {
        if let Err(error) = self.lock().store.save_ship_run(row) {
            tracing::warn!(ship = %row.run.id, "couldn't save a ship: {error:#}");
        }
        self.ship_changed();
    }

    fn drive_ship(
        self: &Arc<Self>,
        mut row: ShipRecord,
        ticket: Ticket,
        dirs: &Path,
        runtime: Option<tokio::runtime::Handle>,
    ) {
        let permit = match ticket.blocking_wait() {
            Ok(permit) => permit,
            // The next styrd says what became of it (`resume_ships`).
            Err(e) if e.downcast_ref() == Some(&WaitError::Shutdown) => return,
            Err(_) => {
                let why = "Taken out of the queue. Nothing was changed.".into();
                return self.finish_ship(row, ShipOutcome::Canceled, why, runtime);
            }
        };
        row.run.outcome = ShipOutcome::Running;
        row.step(ShipStepKind::Merge, ShipStepState::Running, None);
        self.save_ship(&row);
        let dir = dirs.join(&row.run.id);
        if let Err(error) = self.prepare_ship(&mut row, &dir) {
            let why = format!("{error:#}");
            row.step(
                ShipStepKind::Merge,
                ShipStepState::Failed,
                Some(why.clone()),
            );
            let message = format!("{} Nothing was installed.", sentence(&why));
            return self.finish_ship(row, ShipOutcome::Failed, message, runtime);
        }
        self.watch_ship(row, &dir, permit, runtime);
    }

    /// The tap still holds after waiting its turn: it was an owner's, and every
    /// item is still ready at the commit the card showed.
    fn still_ready(&self, row: &ShipRecord) -> Result<()> {
        self.check(&row.device, Need::Manage, None)
            .map_err(|_| anyhow::anyhow!("the phone that shipped it may no longer do so"))?;
        let ready = self.ready_work_items(&row.device).unwrap_or_default();
        for item in &row.items {
            let commit = ready
                .iter()
                .find(|(now, _)| now.id == item.id)
                .and_then(|(now, _)| now.commit.as_deref())
                .filter(|commit| *commit == item.recorded)
                .and_then(|commit| resolve(Path::new(&row.repo), commit));
            ensure!(
                commit.as_ref() == Some(&item.commit),
                "“{}” is no longer ready at {}",
                item.title,
                short(&item.commit)
            );
        }
        Ok(())
    }

    /// Merge the work in a worktree of its own and write the runner's plan.
    fn prepare_ship(&self, row: &mut ShipRecord, dir: &Path) -> Result<()> {
        let repo = PathBuf::from(&row.repo);
        // It may have waited for hours: what was accepted must still hold.
        let text = read_recipe(&repo)?.with_context(|| format!("{CONFIG_PATH} is gone"))?;
        let accepted = self.lock().store.accepted_ship_file(&row.repo)?;
        ensure!(
            digest(&text) == row.sha256 && accepted.as_ref() == Some(&row.sha256),
            "{CONFIG_PATH} changed while this waited"
        );
        let recipe = config::parse(&text).map_err(anyhow::Error::msg)?;
        runner::ready_to_land(&repo, &row.base, Some(&row.base_commit))?;
        self.still_ready(row)?;
        let checks = match &recipe.checks {
            Some(commands) => plan_step(commands),
            None => project_checks(&repo)?,
        };
        let stem = format!(
            "styrman/ship-{}",
            super::jobs::stamp(&super::jobs::config::LocalZone, row.run.started_ms)
        );
        let (branch, tree) = create(&repo, "styrman-ship", &row.run.id, &stem, &row.base_commit)?;
        row.branch = Some(branch.clone());
        row.tree = Some(tree.clone());
        self.save_ship(row);
        for item in &row.items {
            let message = format!("Merge {}", item.title);
            let merge = [
                "merge",
                "--quiet",
                "--ff",
                "--no-edit",
                "-m",
                &message,
                &item.commit,
            ];
            if let Err(error) = git_as_committer(&tree, &merge) {
                let files = git(&tree, &["diff", "--name-only", "--diff-filter=U"])
                    .unwrap_or_default()
                    .lines()
                    .take(5)
                    .collect::<Vec<_>>()
                    .join(", ");
                ensure!(
                    !files.is_empty(),
                    "couldn't merge “{}”: {error:#}",
                    item.title
                );
                bail!(
                    "“{}” conflicts with {} or the other changes in {files}",
                    item.title,
                    row.base
                );
            }
        }
        let commit = git(&tree, &["rev-parse", "HEAD"])?;
        let summary = format!("{} at {}", row.base, short(&commit));
        row.step(ShipStepKind::Merge, ShipStepState::Passed, Some(summary));
        // Read again with the scripts the shipped work brings.
        if let Some(why) = iphone::problem(&repo, &tree, &recipe) {
            bail!("{why}");
        }
        self.still_ready(row)?;
        let shell = self.checks.shell();
        let plan = runner::Plan {
            id: row.run.id.clone(),
            commits: commit_count(&repo, &row.base_commit, &commit)?,
            repo,
            tree,
            branch,
            base: row.base.clone(),
            base_commit: row.base_commit.clone(),
            commit,
            changes: row.items.len(),
            checks: Some(checks),
            backup: recipe.backup.as_ref().map(plan_step),
            install: plan_step(&recipe.install),
            health: plan_step(&recipe.health),
            undo: plan_step(&recipe.undo),
            program: shell.program,
            login: shell.login,
            nice: shell.nice,
        };
        let state = runner::State {
            steps: row.run.steps.clone(),
            outcome: ShipOutcome::Running,
            message: None,
            landed: false,
        };
        runner::write(dir, &plan, &state)?;
        // Stored before anything runs: a recipe that puts back a copy of
        // Styrman's own database then still finds its run in it.
        row.launched = true;
        self.lock().store.save_ship_run(row)?;
        self.ship_changed();
        Ok(())
    }

    /// Follow the runner until it is done, starting it when nobody runs it. When
    /// styrd stops, the runner goes on and the next styrd follows it.
    fn watch_ship(
        self: &Arc<Self>,
        mut row: ShipRecord,
        dir: &Path,
        _permit: Permit,
        runtime: Option<tokio::runtime::Handle>,
    ) {
        let mut starts = 0;
        let mut alive = Instant::now().checked_sub(RUNNER_GONE);
        loop {
            if self.workload.is_stopped() {
                return;
            }
            let state = runner::read_state(dir).ok();
            if let Some(state) = &state {
                if state.outcome.is_done() {
                    row.run.steps.clone_from(&state.steps);
                    row.landed = state.landed;
                    let message = state.message.clone().unwrap_or_default();
                    return self.finish_ship(row, state.outcome, message, runtime);
                }
                if state.steps != row.run.steps {
                    row.run.steps.clone_from(&state.steps);
                    self.save_ship(&row);
                }
            }
            // The step running now is what the stuck-run watchdog samples.
            if let Some(step) = row
                .run
                .steps
                .iter()
                .find(|s| s.state == ShipStepState::Running)
                && let Some(pid) = runner::running_process(dir, step.kind)
            {
                self.workload
                    .track_process(&row.workload_id(), pid, Some(step.kind.as_str()));
            }
            if runner::is_running(dir) {
                alive = Some(Instant::now());
            } else if alive.is_none_or(|at| at.elapsed() >= RUNNER_GONE) {
                let how = self
                    .ship
                    .launch
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone();
                let started = if starts < RUNNER_STARTS {
                    runner::launch(dir, &how)
                } else {
                    Err(anyhow::anyhow!("its process keeps ending"))
                };
                if let Err(error) = started {
                    let began = row.run.steps.iter().any(|s| {
                        s.kind == ShipStepKind::Install
                            && !matches!(s.state, ShipStepState::Waiting | ShipStepState::Skipped)
                    });
                    let (outcome, rest) = if began {
                        (
                            ShipOutcome::UndoFailed,
                            "The install had begun: look at your Mac.",
                        )
                    } else {
                        (ShipOutcome::Failed, "Nothing was installed.")
                    };
                    let message = format!("{} {rest}", sentence(&format!("{error:#}")));
                    return self.finish_ship(row, outcome, message, runtime);
                }
                starts += 1;
                alive = Some(Instant::now());
            }
            std::thread::sleep(POLL);
        }
    }

    /// Runs a previous styrd left: the runner's go on being followed, the ones
    /// that hadn't got that far end here.
    pub(crate) fn resume_ships(self: &Arc<Self>) {
        let rows = match self.lock().store.unfinished_ship_runs() {
            Ok(rows) => rows,
            Err(error) => {
                tracing::warn!("couldn't read unfinished ships: {error:#}");
                return;
            }
        };
        let Some(dirs) = self.ship_dir() else { return };
        let runtime = tokio::runtime::Handle::try_current().ok();
        for row in rows {
            tracing::info!(ship = %row.run.id, "picking up a ship");
            if row.launched {
                let permit = self.workload.restore(
                    row.workload_id(),
                    WorkloadKind::Checks,
                    row.label(),
                    None,
                    row.run.started_ms,
                );
                let (d, runtime) = (self.clone(), runtime.clone());
                let dir = dirs.join(&row.run.id);
                std::thread::spawn(move || d.watch_ship(row, &dir, permit, runtime));
            } else {
                let outcome = match row.run.outcome {
                    ShipOutcome::Queued => ShipOutcome::Canceled,
                    _ => ShipOutcome::Failed,
                };
                let why = "Styrman restarted before the install. Nothing was changed.".into();
                self.finish_ship(row, outcome, why, runtime.clone());
            }
        }
    }

    fn finish_ship(
        self: &Arc<Self>,
        mut row: ShipRecord,
        outcome: ShipOutcome,
        message: String,
        runtime: Option<tokio::runtime::Handle>,
    ) {
        if outcome == ShipOutcome::Installed {
            for item in &row.items {
                if let Err(error) = self.mark_work_installed(&item.id, &item.recorded) {
                    tracing::warn!(item = %item.id, "couldn't mark shipped work installed: {error:#}");
                }
            }
        }
        // Installed work that couldn't land lives only on its branch.
        let keep_branch = outcome == ShipOutcome::Installed && !row.landed;
        if outcome == ShipOutcome::UndoFailed && row.tree.is_some() {
            // What the undo left there may be all there is to recover from.
            row.run.kept = row.tree.as_ref().map(|t| t.to_string_lossy().into_owned());
        } else if let Err(error) = clean_up(&mut row, keep_branch) {
            tracing::warn!(ship = %row.run.id, "couldn't remove a ship's worktree: {error:#}");
        }
        for step in &mut row.run.steps {
            if matches!(step.state, ShipStepState::Waiting | ShipStepState::Running) {
                step.state = ShipStepState::Skipped;
            }
        }
        row.run.outcome = outcome;
        row.run.message = Some(message.clone());
        row.run.finished_ms = Some(now_ms());
        self.save_ship(&row);
        self.prune_ships();
        let repo_name = name_of(&row.repo);
        self.audit(AuditEntry::new(
            AuditKind::Ship,
            format!("{repo_name}: {message}"),
        ));
        let title = match outcome {
            ShipOutcome::Installed => format!("Shipped {repo_name}"),
            ShipOutcome::Undone => format!("Undone: {repo_name}"),
            ShipOutcome::UndoFailed => format!("Undo failed: {repo_name}"),
            ShipOutcome::Failed => format!("Not shipped: {repo_name}"),
            ShipOutcome::Queued | ShipOutcome::Running | ShipOutcome::Canceled => return,
        };
        let note = Notification {
            title,
            body: message,
            session: None,
            category: Some("SHIP"),
            collapse_id: Some(row.workload_id()),
            request: None,
        };
        if let Some(runtime) = runtime {
            let d = self.clone();
            runtime.spawn(async move { d.push_to_devices(&note, false).await });
        }
    }

    /// The owner put things right after a failed undo: what was kept for it goes,
    /// and the repository can ship again. The backup in the run's folder stays.
    pub(crate) fn clear_ship(&self, device: &str, repo: &str, run: &str) -> Result<()> {
        ensure!(
            self.check(device, Need::Manage, None).is_ok(),
            "Not allowed: only an owner can do this."
        );
        let _one = self.ship.starting.lock().unwrap_or_else(|p| p.into_inner());
        let rows = self.lock().store.ship_runs(RUNS_KEPT)?;
        let mut row = rows
            .into_iter()
            .find(|row| row.repo == repo && row.run.id == run && row.run.kept.is_some())
            .context("Nothing is waiting to be put right there.")?;
        clean_up(&mut row, false)?;
        row.run.kept = None;
        self.lock().store.save_ship_run(&row)?;
        self.ship_changed();
        Ok(())
    }

    /// Old run folders go, except where an undo failed: its backup may be needed.
    fn prune_ships(&self) {
        let Some(dirs) = self.ship_dir() else { return };
        let rows = self
            .lock()
            .store
            .ship_runs(RUNS_KEPT * 2)
            .unwrap_or_default();
        for (i, row) in rows.iter().enumerate() {
            if !row.run.outcome.is_done() {
                continue;
            }
            let dir = dirs.join(&row.run.id);
            let _ = std::fs::remove_file(dir.join("runner"));
            if i >= FOLDERS_KEPT && row.run.outcome != ShipOutcome::UndoFailed && dir.exists() {
                let _ = std::fs::remove_dir_all(&dir);
            }
            if i >= RUNS_KEPT && !dir.exists() {
                let _ = self.lock().store.delete_ship_run(&row.run.id);
            }
        }
    }

    /// Integration tests aren't styrd, so they name one to run the steps.
    #[cfg(feature = "testkit")]
    #[doc(hidden)]
    pub fn use_ship_runner(&self, program: PathBuf) {
        self.checks.use_shell(super::checks::Shell {
            program: "/bin/sh".into(),
            ..Default::default()
        });
        *self.ship.launch.lock().unwrap_or_else(|p| p.into_inner()) =
            runner::Launch::Program(program);
    }
}

/// Remove a ship's worktree, and its branch unless the work lives only there.
fn clean_up(row: &mut ShipRecord, keep_branch: bool) -> Result<()> {
    let repo = PathBuf::from(&row.repo);
    if let Some(tree) = row.tree.as_ref().filter(|t| t.exists()) {
        remove(&repo, tree)?;
    }
    row.tree = None;
    if let Some(branch) = &row.branch
        && !keep_branch
        && let Err(error) = delete_branch(&repo, branch)
    {
        tracing::debug!(%branch, "couldn't delete a ship's branch: {error:#}");
    }
    Ok(())
}

/// A reason as a sentence of its own.
fn sentence(text: &str) -> String {
    let mut chars = text.trim().chars();
    let mut out: String = chars
        .next()
        .map(|c| c.to_uppercase().collect())
        .unwrap_or_default();
    out.extend(chars);
    if !out.ends_with(['.', '!', '?']) {
        out.push('.');
    }
    out
}

#[cfg(test)]
#[path = "ship/tests.rs"]
mod tests;
