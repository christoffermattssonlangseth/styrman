//! The process that runs a ship's steps. It is detached from styrd (its own
//! session, its own copy of the program), because the install step may restart
//! styrd or leave it unable to start: checks, install, health check and undo go
//! on either way. It talks through files in the run's folder: `plan.json` (what
//! to do), `state.json` (how far it is, replaced after every step) and `lock`
//! (held while it lives). styrd only reads the state.

use crate::daemon::checks::{self, Shell};
use crate::daemon::worktrees::{branch_tip, fast_forward, git};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use styr_core::checks::{CheckCommand, ChecksState};
use styr_core::event::now_ms;
use styr_core::jobs::JobReview;
use styr_core::ship::{ShipOutcome, ShipStep, ShipStepKind, ShipStepState};

/// Between two tries of the health check.
const HEALTH_AGAIN: Duration = Duration::from_secs(2);
/// Of a failed step's output, kept for the card.
const OUTPUT_LINES: usize = 40;
const OUTPUT_CHARS: usize = 4_000;
const NOTHING: &str = "Nothing was installed.";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct PlanStep {
    pub commands: Vec<CheckCommand>,
    pub timeout_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Plan {
    pub id: String,
    /// The owner's checkout.
    pub repo: PathBuf,
    /// The worktree holding the merged work, where every step runs.
    pub tree: PathBuf,
    /// The branch checked out in `tree`.
    pub branch: String,
    pub base: String,
    pub base_commit: String,
    /// What is installed: `base` with the ready work merged in.
    pub commit: String,
    pub commits: u32,
    /// Work items, for the closing sentence.
    pub changes: usize,
    pub checks: Option<PlanStep>,
    pub backup: Option<PlanStep>,
    pub install: PlanStep,
    pub health: PlanStep,
    pub undo: PlanStep,
    /// The shell the project's checks use.
    pub program: String,
    pub login: bool,
    pub nice: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct State {
    pub steps: Vec<ShipStep>,
    pub outcome: ShipOutcome,
    #[serde(default)]
    pub message: Option<String>,
    /// The base branch holds the shipped work, so `branch` isn't needed.
    #[serde(default)]
    pub landed: bool,
}

fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    let new = path.with_extension("new");
    std::fs::write(&new, serde_json::to_vec_pretty(value)?)?;
    std::fs::rename(&new, path)?;
    Ok(())
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T> {
    let bytes = std::fs::read(path).with_context(|| path.display().to_string())?;
    Ok(serde_json::from_slice(&bytes)?)
}

pub(super) fn read_state(dir: &Path) -> Result<State> {
    read_json(&dir.join("state.json"))
}

/// Lay out the run's folder, before the runner starts. `state` goes last: with
/// it there, the run can be picked up.
pub(super) fn write(dir: &Path, plan: &Plan, state: &State) -> Result<()> {
    std::fs::create_dir_all(files(dir))?;
    write_json(&dir.join("plan.json"), plan)?;
    write_json(&dir.join("state.json"), state)
}

/// Where the recipe's steps keep their backup (`$SHIP_DIR`).
fn files(dir: &Path) -> PathBuf {
    dir.join("files")
}

/// The lock of a run, if nobody holds it.
fn try_lock(dir: &Path) -> Result<Option<File>> {
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("lock"))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(e.into()),
    }
}

pub(super) fn is_running(dir: &Path) -> bool {
    matches!(try_lock(dir), Ok(None))
}

/// How the runner is started.
#[derive(Clone, Default)]
pub(super) enum Launch {
    /// This very program, as `styrd ship-run <dir>`.
    #[default]
    Own,
    /// Another styrd (integration tests, which aren't one themselves).
    #[cfg_attr(not(feature = "testkit"), allow(dead_code))]
    Program(PathBuf),
    /// Inside this process.
    #[cfg(test)]
    Thread,
}

pub(super) const COMMAND: &str = "ship-run";

pub(super) fn launch(dir: &Path, how: &Launch) -> Result<()> {
    let program = match how {
        Launch::Own => std::env::current_exe()?,
        Launch::Program(program) => program.clone(),
        #[cfg(test)]
        Launch::Thread => {
            let dir = dir.to_owned();
            std::thread::spawn(move || run(&dir).unwrap());
            return Ok(());
        }
    };
    // A copy: the install step may replace or remove the program itself.
    let copy = dir.join("runner");
    let _ = std::fs::remove_file(&copy);
    std::fs::copy(&program, &copy).context("couldn't copy styrd for the ship runner")?;
    let log = File::options()
        .create(true)
        .append(true)
        .open(dir.join("runner.log"))?;
    let mut command = Command::new(&copy);
    command
        .arg(COMMAND)
        .arg(dir)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    // Its own session, so stopping styrd's process group leaves it alone.
    // SAFETY: setsid is async-signal-safe and touches no memory.
    unsafe {
        use std::os::unix::process::CommandExt;
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = spawn(&mut command).context("couldn't start the ship runner")?;
    std::thread::spawn(move || child.wait());
    Ok(())
}

/// Another thread forking while the copy was being written makes it look busy
/// for a moment on Linux.
fn spawn(command: &mut Command) -> std::io::Result<std::process::Child> {
    for _ in 0..20 {
        match command.spawn() {
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                std::thread::sleep(Duration::from_millis(50));
            }
            result => return result,
        }
    }
    command.spawn()
}

/// Whether the shipped work can land on `base`: the owner's checkout is on it
/// with nothing uncommitted, and (when given) it is still at `commit`.
pub(super) fn ready_to_land(repo: &Path, base: &str, commit: Option<&str>) -> Result<()> {
    let current = git(repo, &["symbolic-ref", "--quiet", "--short", "HEAD"]).ok();
    ensure!(
        current.as_deref() == Some(base),
        "Your checkout is on {}. Switch it to {base} to ship.",
        current.as_deref().unwrap_or("no branch")
    );
    let status = [
        "--no-optional-locks",
        "status",
        "--porcelain",
        "--untracked-files=no",
    ];
    ensure!(
        git(repo, &status)?.is_empty(),
        "Your checkout has uncommitted changes. Commit them to ship."
    );
    if let Some(commit) = commit {
        ensure!(branch_tip(repo, base)? == commit, "{base} has moved on.");
    }
    Ok(())
}

/// Run (or, after a crash or a reboot, go on with) the ship in `dir`.
pub(super) fn run(dir: &Path) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(3);
    let _lock = loop {
        // styrd looking whether we live holds it for an instant.
        if let Some(lock) = try_lock(dir)? {
            break lock;
        }
        if Instant::now() > deadline {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let plan: Plan = read_json(&dir.join("plan.json"))?;
    let state = read_state(dir)?;
    if !state.outcome.is_done() {
        Runner { dir, plan, state }.go();
    }
    Ok(())
}

struct Runner<'a> {
    dir: &'a Path,
    plan: Plan,
    state: State,
}

/// How a step ended.
type Verdict = std::result::Result<String, (String, String)>;

impl Runner<'_> {
    fn go(&mut self) {
        self.state.outcome = ShipOutcome::Running;
        self.after_interruption();
        for kind in [
            ShipStepKind::Checks,
            ShipStepKind::Backup,
            ShipStepKind::Install,
            ShipStepKind::Health,
        ] {
            let Some(before) = self.step_state(kind) else {
                continue;
            };
            let passed = match before {
                ShipStepState::Passed | ShipStepState::Skipped => true,
                // From before an interruption.
                ShipStepState::Failed => false,
                ShipStepState::Waiting | ShipStepState::Running => {
                    if matches!(kind, ShipStepKind::Backup | ShipStepKind::Install)
                        && let Err(why) = ready_to_land(
                            &self.plan.repo,
                            &self.plan.base,
                            Some(&self.plan.base_commit),
                        )
                    {
                        self.finish(kind, Err((format!("{why:#}"), String::new())));
                        return self.end(ShipOutcome::Failed, format!("{why:#} {NOTHING}"));
                    }
                    self.step(kind)
                }
            };
            if !passed {
                let what = match kind {
                    ShipStepKind::Checks => "The checks failed.",
                    ShipStepKind::Backup => "The backup failed.",
                    ShipStepKind::Install => return self.undo("The install failed."),
                    _ => return self.undo("The health check failed."),
                };
                return self.end(ShipOutcome::Failed, format!("{what} {NOTHING}"));
            }
        }
        let message = self.land();
        self.end(ShipOutcome::Installed, message);
    }

    /// A step that was running when the last runner died. Checks for health can
    /// be repeated and an undo must be; anything else counts as failed.
    fn after_interruption(&mut self) {
        let running = self
            .state
            .steps
            .iter()
            .find(|s| s.state == ShipStepState::Running)
            .map(|s| s.kind);
        match running {
            None | Some(ShipStepKind::Health | ShipStepKind::Undo) => {}
            Some(kind) => {
                self.finish(kind, Err(("interrupted".into(), String::new())));
            }
        }
    }

    fn undo(&mut self, why: &str) {
        if self.step(ShipStepKind::Undo) {
            self.end(
                ShipOutcome::Undone,
                format!("{why} The undo steps ran and passed."),
            );
        } else {
            self.end(
                ShipOutcome::UndoFailed,
                format!("{why} The undo failed too: look at your Mac."),
            );
        }
    }

    /// Move the base branch to what is now installed.
    fn land(&mut self) -> String {
        let p = &self.plan;
        let n = p.changes;
        let installed = format!("{n} change{} installed", if n == 1 { "" } else { "s" });
        let landed = fast_forward(
            &p.repo,
            &p.base,
            &p.branch,
            &p.commit,
            p.commits,
            false,
            &[],
        );
        match landed {
            Ok((JobReview::Merged, _)) => {
                self.state.landed = true;
                format!("{installed}. {} is up to date.", p.base)
            }
            result => {
                let why = match result {
                    Ok((_, why)) => why,
                    Err(error) => format!("{error:#}"),
                };
                format!(
                    "{installed}, but {} couldn't be moved: {why}. Merge branch {} into it.",
                    p.base, p.branch
                )
            }
        }
    }

    fn step_state(&self, kind: ShipStepKind) -> Option<ShipStepState> {
        let step = self.state.steps.iter().find(|s| s.kind == kind)?;
        Some(step.state)
    }

    fn change(&mut self, kind: ShipStepKind, change: impl FnOnce(&mut ShipStep)) {
        if let Some(step) = self.state.steps.iter_mut().find(|s| s.kind == kind) {
            change(step);
        }
        self.save();
    }

    /// A full disk must not stop an undo, so a failed write is only logged.
    fn save(&self) {
        if let Err(error) = write_json(&self.dir.join("state.json"), &self.state) {
            tracing::error!("couldn't save how far the ship is: {error:#}");
        }
    }

    fn step(&mut self, kind: ShipStepKind) -> bool {
        self.change(kind, |s| {
            s.state = ShipStepState::Running;
            s.started_ms = Some(now_ms());
        });
        let step = match kind {
            ShipStepKind::Merge => None,
            ShipStepKind::Checks => self.plan.checks.clone(),
            ShipStepKind::Backup => self.plan.backup.clone(),
            ShipStepKind::Install => Some(self.plan.install.clone()),
            ShipStepKind::Health => Some(self.plan.health.clone()),
            ShipStepKind::Undo => Some(self.plan.undo.clone()),
        };
        let verdict = match step {
            None => Ok("nothing to do".into()),
            Some(step) => self.execute(kind, &step),
        };
        let passed = verdict.is_ok();
        self.finish(kind, verdict);
        passed
    }

    fn finish(&mut self, kind: ShipStepKind, verdict: Verdict) {
        self.change(kind, |s| {
            s.finished_ms = Some(now_ms());
            match verdict {
                Ok(summary) => {
                    s.state = ShipStepState::Passed;
                    s.summary = Some(summary);
                }
                Err((summary, output)) => {
                    s.state = ShipStepState::Failed;
                    s.summary = Some(summary);
                    s.output = Some(output).filter(|o| !o.is_empty());
                }
            }
        });
    }

    fn end(&mut self, outcome: ShipOutcome, message: String) {
        for step in &mut self.state.steps {
            if step.state == ShipStepState::Waiting {
                step.state = ShipStepState::Skipped;
            }
        }
        self.state.outcome = outcome;
        self.state.message = Some(message);
        self.save();
    }

    fn execute(&self, kind: ShipStepKind, step: &PlanStep) -> Verdict {
        let p = &self.plan;
        let var = |name: &str, value: &str| (name.to_owned(), value.to_owned());
        let shell = Shell {
            program: p.program.clone(),
            login: p.login,
            nice: p.nice,
            env: vec![
                var("SHIP_ID", &p.id),
                var("SHIP_DIR", &files(self.dir).to_string_lossy()),
                var("SHIP_REPO", &p.repo.to_string_lossy()),
                var("SHIP_BRANCH", &p.base),
                var("SHIP_COMMIT", &p.commit),
                var("SHIP_PREVIOUS", &p.base_commit),
            ],
            ..Default::default()
        };
        let deadline = Instant::now() + Duration::from_secs(step.timeout_secs);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let out = checks::execute(&p.tree, &step.commands, left, &shell);
            let (passed, failed) = out.tally.counts();
            let summary = if out.state == ChecksState::Passed && kind != ShipStepKind::Checks {
                "done".into()
            } else {
                checks::summarize(
                    out.state,
                    passed,
                    failed,
                    out.failing.as_ref(),
                    step.timeout_secs,
                )
            };
            if out.state == ChecksState::Passed {
                return Ok(summary);
            }
            // What was just installed may need a moment to come up.
            if kind == ShipStepKind::Health && Instant::now() + HEALTH_AGAIN < deadline {
                std::thread::sleep(HEALTH_AGAIN);
                continue;
            }
            return Err((summary, output_end(&out.tail.text())));
        }
    }
}

fn output_end(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let text = lines[lines.len().saturating_sub(OUTPUT_LINES)..].join("\n");
    let extra = text.chars().count().saturating_sub(OUTPUT_CHARS);
    text.chars().skip(extra).collect()
}

/// `styrd ship-run <dir>`.
pub(crate) fn main(dir: Option<&str>) -> Result<()> {
    let Some(dir) = dir else {
        bail!("{COMMAND} is started by styrd, with a run's folder");
    };
    run(Path::new(dir))
}
