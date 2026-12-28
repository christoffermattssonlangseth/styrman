//! Recurring jobs (docs/jobs.md): standing orders for an agent in
//! `.styrman/jobs.toml`, run by styrd on a schedule or when files land in a
//! folder.
//!
//! A run gets a branch and a git worktree of its own inside the repository's git
//! folder (`.git/styrman-jobs/<run>`, like a continued session's), so the user's
//! checkout is never touched, the folder trust the agent gave the repo holds, and
//! the session is in the repo's team workspace. The agent starts there as a
//! normal shared session. When its turn ends (or its budget runs out, or its
//! session ends), styrd commits what it left, runs the project's checks if it
//! committed anything, and records the outcome: `no_change` (cleaned up),
//! `ready` or `failed` (waiting for the user to approve or discard). Approving
//! fast-forwards the base branch in the user's checkout only when that's
//! checked out and clean; otherwise the branch is kept. Nothing is ever pushed.

use super::checks::Fingerprint;
use super::worktrees::{
    GIT_TIMEOUT, branch_exists, branch_tip, commit_count, commit_left_over, create, delete_branch,
    fast_forward, git, on_branch, remove, remove_clean, repo_top,
};
use super::{BusMsg, Daemon};
use crate::policy::{Mode, Person, Role};
use crate::push::Notification;
use crate::store::jobs_store::{AcceptedFile, JobState, RunRow};
use crate::workload::{Permit, Ticket};
use anyhow::{Context, Result, bail, ensure};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use styr_core::SessionStatus;
use styr_core::checks::ChecksState;
use styr_core::event::{EventKind, TurnEndReason, now_ms};
use styr_core::ids::{AgentKind, SessionId};
use styr_core::jobs::{
    CONFIG_PATH, HISTORY, JobChangeKind, JobCheck, JobFileChange, JobInfo, JobOutcome, JobReview,
    JobRun, JobsFileError, JobsFilePending, JobsRequest, JobsResponse, RunTrigger, TriggerKind,
};
use styr_core::phone::ServerMsg;
use styr_core::workload::WorkloadKind;

#[path = "jobs_config.rs"]
pub(crate) mod config;
#[path = "jobs_watch.rs"]
pub(crate) mod watch;

use config::{JobDef, LocalZone, Schedule, Trigger, Zone};

/// The device prompts of job runs come from.
pub(crate) const DEVICE: &str = "jobs";
/// How often styrd looks at schedules and watch folders.
const TICK: Duration = Duration::from_secs(15);
/// How often the repositories of shared sessions are searched for jobs files.
const DISCOVER_MS: i64 = 5 * 60_000;
/// A scheduled time missed by more than this (the Mac slept) is skipped.
const LATE_MS: i64 = 6 * 3_600_000;
/// Later than this, a scheduled run counts as run on wake.
const WAKE_MS: i64 = 2 * 60_000;
/// Maximum automatic job starts across all repositories in a rolling 24 hours.
const GLOBAL_MAX_RUNS_PER_DAY: u32 = 150;
const WAITING_FOR_WORKLOAD: &str = "Waiting in the Mac workload queue";
const PREVIOUS_IN_WORKLOAD: &str = "the previous run is waiting in the workload queue";
const LIMIT_REASON: &str = "skipped: daily limit reached";
/// An agent whose window is used past this is near its limit.
const NEAR_LIMIT: f64 = 0.90;
const SUMMARY_CHARS: usize = 2_000;
const MAX_DIFF: usize = 400 * 1024;
/// How often a waiting run looks at its session besides the events.
const RECHECK: Duration = Duration::from_secs(30);
/// After a restart, how long a run's agent has to reconnect before it counts as gone.
pub(crate) const PICKUP_GRACE: Duration = Duration::from_secs(90);

/// Starts an agent: the agent, the worktree, the prompt, the person it's for,
/// the model and effort its size gave.
pub(crate) type Launch = Arc<
    dyn Fn(
            &Arc<Daemon>,
            AgentKind,
            &Path,
            String,
            Option<&str>,
            Option<styr_core::size::SizeChoice>,
        ) -> Result<SessionId>
        + Send
        + Sync,
>;

#[cfg(any(test, feature = "testkit"))]
type BeforeLaunch = Arc<dyn Fn(&Daemon, &Path, &Path) + Send + Sync>;

/// Whether a session's agent is still there.
type Alive = Arc<dyn Fn(&SessionId) -> bool + Send + Sync>;

/// The daemon's part (a field of [`Daemon`]).
#[derive(Default)]
pub struct Jobs {
    /// Watch jobs' debounce, by (repo, job).
    watches: Mutex<HashMap<(String, String), watch::Watch>>,
    /// Runs with a waiter in this process.
    waiting: Mutex<HashSet<String>>,
    /// When session folders were last searched for jobs files.
    discovered_ms: Mutex<i64>,
    /// Watch jobs held back (a run waiting for review…) already recorded as skipped.
    held: Mutex<HashSet<(String, String)>>,
    /// A capped watch can keep observing changes without retrying its start.
    watch_limit_retry: Mutex<HashMap<(String, String), (u32, i64)>>,
    #[cfg(test)]
    limit_push: OnceLock<Arc<dyn Fn(Notification) + Send + Sync>>,
    /// Tests: start agents with this instead of a terminal.
    launcher: OnceLock<Launch>,
    #[cfg(any(test, feature = "testkit"))]
    before_launch: OnceLock<BeforeLaunch>,
    /// Tests: an agent near its limit, without reading the usage sources.
    near_limit: OnceLock<Arc<dyn Fn(AgentKind) -> Option<String> + Send + Sync>>,
    /// Tests: whether a session's agent is still there (else its terminal),
    /// and how long a picked-up run's agent has to reconnect.
    alive: OnceLock<Alive>,
    pickup_grace: OnceLock<Duration>,
    /// Held while deciding whether a run may start and recording it, so two
    /// starts of one job (a tick and a manual run) can't both pass.
    starting: Mutex<()>,
    /// Held while a run is approved, discarded or rechecked.
    reviewing: Mutex<()>,
    /// The previous tick's time: a job its tick didn't see is new at the next.
    prev_tick_ms: Mutex<Option<i64>>,
}

impl Jobs {
    #[cfg(any(test, feature = "testkit"))]
    pub(crate) fn use_launcher(&self, l: Launch) {
        let _ = self.launcher.set(l);
    }

    #[cfg(any(test, feature = "testkit"))]
    pub(crate) fn use_near_limit(&self, f: Arc<dyn Fn(AgentKind) -> Option<String> + Send + Sync>) {
        let _ = self.near_limit.set(f);
    }

    #[cfg(test)]
    pub(crate) fn use_alive(&self, f: Alive, grace: Duration) {
        let _ = self.alive.set(f);
        let _ = self.pickup_grace.set(grace);
    }
}

/// The agent's name as people read it.
fn agent_label(a: AgentKind) -> &'static str {
    match a {
        AgentKind::Claude => "Claude",
        AgentKind::Codex => "Codex",
        AgentKind::Antigravity => "agy",
        AgentKind::Pty => "The agent",
    }
}

fn locked<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

// ------------------------------------------------------------------- git

/// Inside a `.git` folder (a run's worktree, say): never a jobs repository.
fn in_git_folder(path: &Path) -> bool {
    path.components().any(|c| c.as_os_str() == ".git")
}

fn sha256(text: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A line diff of two prompts: each line starts with "  ", "- " or "+ ".
pub(crate) fn line_diff(old: &str, new: &str) -> String {
    let (a, b): (Vec<&str>, Vec<&str>) = (old.lines().collect(), new.lines().collect());
    // Longest common subsequence; prompts are short.
    let mut lcs = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    for i in (0..a.len()).rev() {
        for j in (0..b.len()).rev() {
            lcs[i][j] = if a[i] == b[j] {
                lcs[i + 1][j + 1] + 1
            } else {
                lcs[i + 1][j].max(lcs[i][j + 1])
            };
        }
    }
    let (mut i, mut j, mut out) = (0, 0, vec![]);
    while i < a.len() || j < b.len() {
        if i < a.len() && j < b.len() && a[i] == b[j] {
            out.push(format!("  {}", a[i]));
            (i, j) = (i + 1, j + 1);
        } else if i < a.len() && (j == b.len() || lcs[i + 1][j] >= lcs[i][j + 1]) {
            out.push(format!("- {}", a[i]));
            i += 1;
        } else {
            out.push(format!("+ {}", b[j]));
            j += 1;
        }
    }
    out.join("\n")
}

/// A job's settings in words, by name (for what changed in a jobs file).
fn settings(def: &JobDef) -> Vec<(&'static str, String)> {
    let mut out = vec![("agent", def.agent.to_string())];
    match &def.trigger {
        Trigger::Schedule(_) => {
            out.push(("schedule", def.schedule_text.clone().unwrap_or_default()))
        }
        Trigger::Watch { folder, min_gap } => {
            out.push(("watch", format!("{folder} (at most every {min_gap} min)")))
        }
    }
    out.push((
        "base",
        def.base
            .clone()
            .unwrap_or_else(|| "the checkout's branch".into()),
    ));
    out.push(("budget", format!("{} min", def.budget)));
    out.push(("max_runs_per_day", def.max_runs_per_day.to_string()));
    out.push(("enabled", if def.enabled { "yes" } else { "no" }.into()));
    out.push(("ladder", if def.ladder { "yes" } else { "no" }.into()));
    out.push(("ladder_stuck_minutes", def.ladder_stuck_minutes.to_string()));
    // Last, and always there, so settings line up when compared.
    out.push((
        "size",
        def.size
            .map(|s| s.as_str().to_owned())
            .unwrap_or_else(|| "not set".into()),
    ));
    out
}

/// What changed from the accepted jobs to the file's (all of them, with none accepted).
pub(crate) fn file_changes(old: Option<&[JobDef]>, new: &[JobDef]) -> Vec<JobFileChange> {
    let old = old.unwrap_or_default();
    let mut out = vec![];
    for n in new {
        match old.iter().find(|o| o.name == n.name) {
            None => out.push(JobFileChange {
                job: n.name.clone(),
                kind: JobChangeKind::Added,
                details: settings(n)
                    .into_iter()
                    .filter(|(k, _)| match *k {
                        "size" => n.size.is_some(),
                        "ladder" => n.ladder,
                        "ladder_stuck_minutes" => {
                            n.ladder_stuck_minutes != super::ladder::DEFAULT_STUCK_MINUTES
                        }
                        _ => true,
                    })
                    .map(|(k, v)| format!("{k}: {v}"))
                    .collect(),
                prompt_diff: Some(line_diff("", &n.prompt)),
            }),
            Some(o) => {
                let details: Vec<String> = settings(o)
                    .into_iter()
                    .zip(settings(n))
                    .filter(|(a, b)| a != b)
                    .map(|((k, a), (k2, b))| {
                        if k == k2 {
                            format!("{k}: {a} → {b}")
                        } else {
                            format!("{k}: {a} → {k2}: {b}")
                        }
                    })
                    .collect();
                let prompt_diff = (o.prompt != n.prompt).then(|| line_diff(&o.prompt, &n.prompt));
                if !details.is_empty() || prompt_diff.is_some() {
                    out.push(JobFileChange {
                        job: n.name.clone(),
                        kind: JobChangeKind::Changed,
                        details,
                        prompt_diff,
                    });
                }
            }
        }
    }
    for o in old.iter().filter(|o| !new.iter().any(|n| n.name == o.name)) {
        out.push(JobFileChange {
            job: o.name.clone(),
            kind: JobChangeKind::Removed,
            details: vec![],
            prompt_diff: None,
        });
    }
    out
}

/// A repository's jobs file as it is now, against the accepted one.
pub(crate) struct FileStatus {
    /// None without a file.
    pub text: Option<String>,
    pub sha256: String,
    pub accepted: Option<AcceptedFile>,
}

impl FileStatus {
    /// Its jobs may run: the file is the accepted one (or there's none).
    pub(crate) fn is_accepted(&self) -> bool {
        self.text.is_none()
            || self
                .accepted
                .as_ref()
                .is_some_and(|a| a.sha256 == self.sha256)
    }

    fn jobs(&self) -> Result<Vec<JobDef>> {
        self.text.as_deref().map_or_else(
            || Ok(vec![]),
            |text| config::parse(text).map_err(anyhow::Error::msg),
        )
    }

    fn job_def(&self, repo: &Path, name: &str) -> Result<JobDef> {
        find_job(self.jobs()?, repo, name)
    }
}

fn find_job(jobs: Vec<JobDef>, repo: &Path, name: &str) -> Result<JobDef> {
    jobs.into_iter()
        .find(|j| j.name == name)
        .with_context(|| format!("no job {name:?} in {}", repo.join(CONFIG_PATH).display()))
}

/// A definition and the digest of the exact text it came from.
#[derive(Clone, Copy)]
struct JobSnapshot<'a> {
    def: &'a JobDef,
    sha256: &'a str,
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(super) struct JobConfigChanged(String);

fn repo_name(repo: &str) -> String {
    Path::new(repo)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| repo.to_owned())
}

/// `yyyymmdd-hhmm` in local time.
pub(super) fn stamp(zone: &dyn Zone, ms: i64) -> String {
    let (day, minute) = zone.local(ms);
    let (y, m, d) = styr_core::budget::civil_from_days(day);
    format!("{y:04}{m:02}{d:02}-{:02}{:02}", minute / 60, minute % 60)
}

fn short(text: &str, max: usize) -> String {
    let t = text.trim();
    if t.chars().count() <= max {
        return t.to_owned();
    }
    let mut s: String = t.chars().take(max.saturating_sub(1)).collect();
    s.push('…');
    s
}

fn first_line(text: &str) -> String {
    short(
        text.lines().find(|l| !l.trim().is_empty()).unwrap_or(""),
        140,
    )
}

/// "3 files changed, 120 insertions(+), 87 deletions(-)" → (3, 120, 87).
fn shortstat(s: &str) -> (u32, u32, u32) {
    let num = |word: &str| -> u32 {
        s.split(',')
            .find(|p| p.contains(word))
            .and_then(|p| p.split_whitespace().next())
            .and_then(|n| n.parse().ok())
            .unwrap_or(0)
    };
    (num("changed"), num("insertion"), num("deletion"))
}

/// The prompt a run starts with.
pub(crate) fn prompt(
    def: &JobDef,
    repo: &Path,
    branch: &str,
    base: &str,
    files: &[String],
) -> String {
    let mut p = def.prompt.trim().to_owned();
    if !files.is_empty() {
        let folder = match &def.trigger {
            Trigger::Watch { folder, .. } => folder.as_str(),
            _ => "",
        };
        p.push_str(&format!(
            "\n\nNew or changed files in {folder} (they're in the user's checkout at {}; read them from there and don't change them there):\n",
            repo.display()
        ));
        for f in files.iter().take(watch::MAX_LISTED) {
            p.push_str(&format!("- {}\n", repo.join(f).display()));
        }
        if files.len() > watch::MAX_LISTED {
            p.push_str(&format!(
                "- … and {} more\n",
                files.len() - watch::MAX_LISTED
            ));
        }
    }
    p.push_str(&format!(
        "\n\n---\nThis is an unattended recurring job (\"{name}\") that Styrman started; nobody is watching right now.\n\
         - You're in a git worktree of the repository on branch {branch}, made from {base}. Work only in this folder.\n\
         - Commit your work on this branch with clear messages. Don't push, merge or switch branches.\n\
         - If nothing needs doing, say so and change nothing.\n\
         - End with a short, clear summary of what you did and anything the user should check.",
        name = def.name
    ));
    p
}

/// Why `agent` shouldn't start now: a window over 90% used, or it said it's out.
#[cfg(test)]
fn near_limit(b: &styr_core::budget::AgentBudget, now: i64) -> Option<String> {
    near_limit_at(b, now, NEAR_LIMIT)
}

/// Why `agent` shouldn't start (or go on) now: a window used past `share`, or
/// it said it's out.
pub(crate) fn near_limit_at(
    b: &styr_core::budget::AgentBudget,
    now: i64,
    share: f64,
) -> Option<String> {
    if b.out.as_ref().is_some_and(|o| o.active(now)) {
        return Some(format!("{} said it's out of usage", b.agent));
    }
    b.windows
        .iter()
        .filter(|w| w.kind == "5h" || w.kind == "weekly")
        .filter(|w| {
            w.resets_at_ms
                .is_none_or(|r| r > now || w.observed_at_ms >= r)
        })
        .find(|w| w.used_fraction > share && !b.probe_confirms_availability(w, now))
        .map(|w| {
            format!(
                "{} near its limit ({} {:.0}%)",
                b.agent,
                w.kind,
                w.used_fraction * 100.0
            )
        })
}

/// What to do about a scheduled job at `now`.
#[derive(Debug, PartialEq)]
pub(crate) enum Due {
    /// Not yet; `next_due_ms` stays (or becomes) this.
    Wait(i64),
    /// Run now (`late` ms after its time), then wait for the next.
    Run {
        slot: i64,
        trigger: RunTrigger,
        next: i64,
    },
    /// Missed by too much while the Mac slept.
    Missed { slot: i64, next: i64 },
}

/// `state` is the job's next due time as computed for `text`; a new or changed
/// schedule starts from now (no catching up on the past).
pub(crate) fn due(
    schedule: &Schedule,
    text: &str,
    state: &JobState,
    zone: &dyn Zone,
    now: i64,
) -> Due {
    let next_due = match state.next_due_ms {
        Some(t) if state.schedule.as_deref() == Some(text) => t,
        _ => return Due::Wait(schedule.next_after(zone, now)),
    };
    if now < next_due {
        return Due::Wait(next_due);
    }
    // The latest time that has passed (several missed ones make one run).
    let mut slot = next_due;
    for _ in 0..10_000 {
        let n = schedule.next_after(zone, slot);
        if n > now {
            break;
        }
        slot = n;
    }
    let next = schedule.next_after(zone, now);
    let late = now - slot;
    if late > LATE_MS {
        Due::Missed { slot, next }
    } else {
        Due::Run {
            slot,
            trigger: if late > WAKE_MS {
                RunTrigger::Wake
            } else {
                RunTrigger::Schedule
            },
            next,
        }
    }
}

/// How a run's agent stopped.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum End {
    /// Its turn ended normally, with its last answer if known.
    Idle(Option<String>),
    TurnFailed(String),
    Stuck(String),
    SessionEnded,
    Budget,
    /// Gone while styrd was down.
    Lost,
    /// Its agent wasn't there any more when styrd picked the run up.
    Gone,
    /// Couldn't start (no session).
    NotStarted(String),
}

/// Commit what an agent left uncommitted in `tree`: never signed (no one is
/// there to unlock a key), and as Styrman when git has no identity.
/// What `jobs_list` finds.
#[derive(Default)]
pub(crate) struct JobsListing {
    pub jobs: Vec<JobInfo>,
    pub runs: Vec<JobRun>,
    pub errors: Vec<JobsFileError>,
    pub pending: Vec<JobsFilePending>,
}

/// Where `need` is checked against people: the repos a person sees.
pub(crate) fn in_scope(scope: &Option<Vec<PathBuf>>, repo: &str) -> bool {
    match scope {
        None => true,
        Some(roots) => roots.iter().any(|r| Path::new(repo).starts_with(r)),
    }
}

impl Daemon {
    #[cfg(any(test, feature = "testkit"))]
    #[doc(hidden)]
    pub fn before_job_launch_for_test(
        &self,
        before: impl Fn(&Daemon, &Path, &Path) + Send + Sync + 'static,
    ) {
        assert!(self.jobs.before_launch.set(Arc::new(before)).is_ok());
    }

    fn jobs_changed(&self) {
        let _ = self.bus.send(BusMsg::JobsChanged);
    }

    fn launcher(&self) -> Launch {
        if let Some(l) = self.jobs.launcher.get() {
            return l.clone();
        }
        Arc::new(|d, agent, cwd, prompt, owner, size| {
            if !crate::launcher::launchable_agents().contains(&agent) {
                bail!("{agent} isn't set up on the machine (run `styr setup`)");
            }
            d.launch_at(
                agent,
                cwd.to_path_buf(),
                Some(prompt),
                styr_core::ids::DeviceId::from(DEVICE),
                None,
                owner,
                size,
                crate::launcher::open_terminal,
            )
        })
    }

    /// The repos `person` may see jobs of: `None` for all (personal mode, owners).
    pub(crate) fn jobs_scope(&self, person: Option<&Person>) -> Result<Option<Vec<PathBuf>>> {
        Self::jobs_scope_in(&self.lock(), person)
    }

    /// `jobs_scope` under a lock the caller holds.
    pub(super) fn jobs_scope_in(
        g: &super::Inner,
        person: Option<&Person>,
    ) -> Result<Option<Vec<PathBuf>>> {
        if g.store.team_mode()? == Mode::Personal || person.is_some_and(|p| p.role == Role::Owner) {
            return Ok(None);
        }
        let Some(person) = person else {
            return Ok(Some(vec![]));
        };
        Ok(Some(
            g.store
                .workspaces()?
                .into_iter()
                .filter(|w| w.people.iter().any(|p| p.id == person.id))
                .map(|w| w.path.canonicalize().unwrap_or(w.path))
                .collect(),
        ))
    }

    /// Owners and approvers act on jobs; approvers only in their workspaces.
    pub(crate) fn may_act_on_jobs(&self, person: Option<&Person>, repo: &str) -> Result<()> {
        if self.lock().store.team_mode()? == Mode::Personal {
            return Ok(());
        }
        let p = person.context("Not allowed: this device isn't linked to a person.")?;
        ensure!(
            matches!(p.role, Role::Owner | Role::Approver),
            "Not allowed: only owners and approvers can run, pause, approve or discard jobs."
        );
        ensure!(
            in_scope(&self.jobs_scope(Some(p))?, repo),
            "Not allowed: that repository isn't in one of your workspaces."
        );
        Ok(())
    }

    /// The repository at `raw` (a path from a phone or the CLI) for `person`:
    /// owners and approvers only when `act`, and only in their scope, checked
    /// before the path is looked at on disk and again after.
    pub(crate) fn job_repo_for(
        &self,
        person: Option<&Person>,
        raw: &str,
        act: bool,
    ) -> Result<PathBuf> {
        let personal = self.lock().store.team_mode()? == Mode::Personal;
        if act && !personal {
            let p = person.context("Not allowed: this device isn't linked to a person.")?;
            ensure!(
                matches!(p.role, Role::Owner | Role::Approver),
                "Not allowed: only owners and approvers can run, pause, accept, approve or discard jobs."
            );
        }
        let scope = self.jobs_scope(person)?;
        let outside = "Not allowed: that repository isn't in one of your workspaces.";
        ensure!(in_scope(&scope, raw), outside);
        let top = repo_top(Path::new(raw))?;
        ensure!(in_scope(&scope, &top.to_string_lossy()), outside);
        Ok(top)
    }

    /// Whether `device`'s phone gets the push about run `request` ("job-<id>"):
    /// in team mode only a person who sees the run's repository.
    pub(crate) fn can_receive_job_push(&self, device: &str, request: Option<&str>) -> Result<bool> {
        let person = {
            let g = self.lock();
            let Some(person) = g.store.active_phone_person(device)? else {
                return Ok(false);
            };
            if g.store.team_mode()? == Mode::Personal {
                return Ok(true);
            }
            if g.store.reauth_required(device)? {
                return Ok(false);
            }
            let Some(person) = person else {
                return Ok(false);
            };
            person
        };
        self.person_can_receive_job_push(&person, request)
    }

    pub(super) fn person_can_receive_job_push(
        &self,
        person: &Person,
        request: Option<&str>,
    ) -> Result<bool> {
        let Some(id) = request.and_then(|r| r.strip_prefix("job-")) else {
            return Ok(false);
        };
        let row = self.job_run_row(id)?;
        if row
            .run
            .reason
            .as_deref()
            .is_some_and(|r| r.starts_with(LIMIT_REASON))
        {
            return Ok(person.role == Role::Owner);
        }
        Ok(in_scope(&self.jobs_scope(Some(person))?, &row.run.repo))
    }

    /// Who a run's session belongs to: `actor`, else in team mode the owner.
    pub(crate) fn job_owner(&self, actor: Option<&str>) -> Result<Option<String>> {
        if let Some(a) = actor {
            return Ok(Some(a.to_owned()));
        }
        let g = self.lock();
        if g.store.team_mode()? == Mode::Personal {
            return Ok(None);
        }
        Ok(g.store
            .people()?
            .into_iter()
            .find(|p| p.role == Role::Owner)
            .map(|p| p.id))
    }

    pub(crate) fn register_job_repo(&self, repo: &Path) -> Result<()> {
        ensure!(
            !in_git_folder(repo),
            "{} is inside a git folder (a job run's worktree?), not a repository",
            repo.display()
        );
        let added = self
            .lock()
            .store
            .add_job_repo(&repo.to_string_lossy(), now_ms())?;
        if added {
            self.jobs_changed();
        }
        Ok(())
    }

    /// Every repository with a jobs file: those registered, and (looked up every
    /// few minutes) those of shared sessions.
    fn job_repos(&self, now: i64) -> Vec<PathBuf> {
        let discover = {
            let mut last = self
                .jobs
                .discovered_ms
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let due = now - *last >= DISCOVER_MS;
            if due {
                *last = now;
            }
            due
        };
        // Discovery only needs shared session folders, including historical
        // ones. Don't build (and enrich) every session's full summary.
        let sessions = if discover {
            self.lock().store.sessions().unwrap_or_default()
        } else {
            vec![]
        };
        if discover {
            let mut tops: HashSet<PathBuf> = HashSet::new();
            for cwd in sessions
                .into_iter()
                .filter(|s| s.shared)
                .filter_map(|s| s.cwd)
            {
                // The nearest folder up with `.git`: no git call per session.
                let Some(top) = cwd.ancestors().find(|a| a.join(".git").exists()) else {
                    continue;
                };
                // A job's own worktree (in .git) isn't a repository of its own.
                if in_git_folder(top) {
                    continue;
                }
                if tops.insert(top.to_path_buf()) && top.join(CONFIG_PATH).is_file() {
                    let _ =
                        self.register_job_repo(&top.canonicalize().unwrap_or(top.to_path_buf()));
                }
            }
        }
        self.lock()
            .store
            .job_repos()
            .unwrap_or_default()
            .into_iter()
            .map(PathBuf::from)
            .filter(|r| !in_git_folder(r) && r.join(CONFIG_PATH).is_file())
            .collect()
    }

    /// `repo`'s jobs file now, and the version someone accepted.
    pub(crate) fn file_status(&self, repo: &Path) -> Result<FileStatus> {
        let text = match std::fs::read_to_string(repo.join(CONFIG_PATH)) {
            Ok(t) => Some(t),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => bail!("{CONFIG_PATH}: {e}"),
        };
        let accepted = self
            .lock()
            .store
            .accepted_jobs_file(&repo.to_string_lossy())?;
        Ok(FileStatus {
            sha256: text.as_deref().map(sha256).unwrap_or_default(),
            text,
            accepted,
        })
    }

    /// The file waiting to be accepted, if `repo`'s is new or changed (and reads).
    fn pending_file(&self, repo: &Path) -> Result<Option<JobsFilePending>> {
        let st = self.file_status(repo)?;
        if st.is_accepted() {
            return Ok(None);
        }
        let Some(text) = &st.text else {
            return Ok(None);
        };
        let Ok(new) = config::parse(text) else {
            return Ok(None);
        };
        let old = st
            .accepted
            .as_ref()
            .and_then(|a| config::parse(&a.text).ok());
        let key = repo.to_string_lossy().into_owned();
        Ok(Some(JobsFilePending {
            repo_name: repo_name(&key),
            repo: key,
            sha256: st.sha256.clone(),
            first: st.accepted.is_none(),
            changes: file_changes(old.as_deref(), &new),
        }))
    }

    /// Accept `repo`'s jobs file as it is (only the version `sha` when given).
    pub(crate) fn accept_jobs_file(
        &self,
        repo: &Path,
        sha: Option<&str>,
        by: Option<&str>,
    ) -> Result<String> {
        let st = self.file_status(repo)?;
        let text = st
            .text
            .with_context(|| format!("no {CONFIG_PATH} in {}", repo.display()))?;
        if let Some(sha) = sha {
            ensure!(
                sha == st.sha256,
                "{CONFIG_PATH} changed again since it was shown; look at it again before accepting"
            );
        }
        let jobs = config::parse(&text).map_err(|e| {
            anyhow::anyhow!("{CONFIG_PATH} has a mistake, so it can't be accepted: {e}")
        })?;
        let key = repo.to_string_lossy().into_owned();
        self.register_job_repo(repo)?;
        self.lock()
            .store
            .accept_jobs_file(&key, &st.sha256, &text, by, now_ms())?;
        tracing::info!(repo = %key, by, "jobs file accepted");
        self.jobs_changed();
        let n = jobs.len();
        Ok(format!(
            "accepted {CONFIG_PATH} ({n} job{}); its jobs run from now on",
            if n == 1 { "" } else { "s" }
        ))
    }

    /// The jobs in `repo`'s file (none without one), or what's wrong with it.
    fn read_jobs(repo: &Path) -> std::result::Result<Vec<JobDef>, String> {
        match std::fs::read_to_string(repo.join(CONFIG_PATH)) {
            Ok(text) => config::parse(&text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
            Err(e) => Err(format!("{CONFIG_PATH}: {e}")),
        }
    }

    pub(crate) fn job_def(repo: &Path, name: &str) -> Result<JobDef> {
        find_job(
            Self::read_jobs(repo).map_err(anyhow::Error::msg)?,
            repo,
            name,
        )
    }

    /// Recheck a start at launch. A different accepted file still requires a
    /// new start so routing and the job definition come from the same version.
    fn job_launch_file(&self, repo: &Path, sha256: &str) -> Result<FileStatus> {
        let status = self.file_status(repo).map_err(|error| {
            JobConfigChanged(format!(
                "Couldn't verify {CONFIG_PATH} before launch: {error:#}"
            ))
        })?;
        if !status.is_accepted() {
            return Err(JobConfigChanged(format!(
                "{CONFIG_PATH} is new or changed and nobody has accepted it yet. Accept it (`styr jobs accept`) before starting another run."
            )).into());
        }
        if status.sha256 != sha256 {
            return Err(JobConfigChanged(format!(
                "{CONFIG_PATH} changed since this run was requested. Start a new run to use the current configuration."
            )).into());
        }
        Ok(status)
    }

    fn job_info(&self, repo: &str, def: &JobDef, now: i64, accepted: bool) -> Result<JobInfo> {
        let (state, last) = {
            let g = self.lock();
            (
                g.store.job_state(repo, &def.name)?,
                g.store
                    .job_runs(Some(repo), Some(&def.name))?
                    .into_iter()
                    .next(),
            )
        };
        let (trigger, watch, min_gap) = match &def.trigger {
            Trigger::Schedule(_) => (TriggerKind::Schedule, None, None),
            Trigger::Watch { folder, min_gap } => {
                (TriggerKind::Watch, Some(folder.clone()), Some(*min_gap))
            }
        };
        let next_run_ms = match &def.trigger {
            Trigger::Schedule(s) if def.enabled && !state.paused && accepted => Some(
                state
                    .next_due_ms
                    .filter(|_| state.schedule == def.schedule_text)
                    .unwrap_or_else(|| s.next_after(&LocalZone, now)),
            ),
            _ => None,
        };
        Ok(JobInfo {
            repo: repo.to_owned(),
            repo_name: repo_name(repo),
            name: def.name.clone(),
            agent: def.agent,
            prompt: def.prompt.clone(),
            trigger,
            schedule: def.schedule_text.clone(),
            watch,
            min_gap_minutes: min_gap,
            base: def.base.clone(),
            budget_minutes: def.budget,
            enabled: def.enabled,
            paused: state.paused,
            next_run_ms,
            last_outcome: last.as_ref().map(|r| r.run.outcome),
            last_run_ms: last.as_ref().map(|r| r.run.started_ms),
            waiting_acceptance: !accepted,
            size: def.size,
        })
    }

    /// Jobs, runs, broken files and files waiting to be accepted of `repo`
    /// (or of every repo in `scope`).
    pub(crate) fn jobs_list(
        &self,
        repo: Option<&Path>,
        scope: &Option<Vec<PathBuf>>,
    ) -> Result<JobsListing> {
        let now = now_ms();
        let repos: Vec<PathBuf> = match repo {
            Some(r) => vec![r.to_path_buf()],
            None => self.job_repos(now),
        };
        let mut out = JobsListing::default();
        let JobsListing {
            jobs,
            runs,
            errors,
            pending,
        } = &mut out;
        for r in repos {
            let key = r.to_string_lossy().into_owned();
            if !in_scope(scope, &key) {
                continue;
            }
            let waiting = self.pending_file(&r)?;
            let accepted = waiting.is_none();
            pending.extend(waiting);
            match Self::read_jobs(&r) {
                Ok(defs) => {
                    for d in &defs {
                        jobs.push(self.job_info(&key, d, now, accepted)?);
                    }
                }
                Err(message) => errors.push(JobsFileError {
                    repo: key.clone(),
                    message,
                }),
            }
            runs.extend(
                self.lock()
                    .store
                    .job_history(&key, None)?
                    .into_iter()
                    .map(|r| r.run),
            );
        }
        runs.sort_by(|a, b| b.started_ms.cmp(&a.started_ms).then(b.id.cmp(&a.id)));
        Ok(out)
    }

    pub(crate) fn jobs_message(
        &self,
        repo: Option<&str>,
        person: Option<&Person>,
    ) -> Result<ServerMsg> {
        let scope = self.jobs_scope(person)?;
        let repo = match repo.map(str::trim).filter(|r| !r.is_empty()) {
            // In scope before it's looked at, and registered only then.
            Some(r) => Some(self.job_repo_for(person, r, false)?),
            None => None,
        };
        if let Some(r) = &repo {
            let _ = self.register_job_repo(r);
        }
        let l = self.jobs_list(repo.as_deref(), &scope)?;
        Ok(ServerMsg::Jobs {
            jobs: l.jobs,
            runs: l.runs,
            errors: l.errors,
            pending: l.pending,
        })
    }

    // ---------------------------------------------------------------- runs

    fn job_run_row(&self, id: &str) -> Result<RunRow> {
        let g = self.lock();
        if let Some(r) = g.store.job_run(id)? {
            return Ok(r);
        }
        if id.len() >= 4 {
            let mut found = g.store.job_runs_by_prefix(id)?;
            if found.len() == 1 {
                return Ok(found.remove(0));
            }
            ensure!(
                found.is_empty(),
                "{id} could be several runs; give more of its id"
            );
        }
        bail!("no job run {id}")
    }

    fn save_run(&self, r: &RunRow) -> Result<()> {
        self.lock().store.save_job_run(r)?;
        self.jobs_changed();
        Ok(())
    }

    fn update_run(&self, id: &str, f: impl FnOnce(&mut RunRow)) -> Result<RunRow> {
        let mut r = self.job_run_row(id)?;
        f(&mut r);
        self.save_run(&r)?;
        Ok(r)
    }

    fn new_run(repo: &str, def: &JobDef, trigger: RunTrigger, now: i64) -> RunRow {
        RunRow {
            run: JobRun {
                id: ulid::Ulid::generate().to_string(),
                repo: repo.to_owned(),
                repo_name: repo_name(repo),
                job: def.name.clone(),
                agent: def.agent,
                trigger,
                outcome: JobOutcome::Running,
                review: None,
                needs_review: false,
                reason: None,
                started_ms: now,
                finished_ms: None,
                session: None,
                branch: None,
                base: None,
                base_commit: None,
                commits: 0,
                files_changed: 0,
                insertions: 0,
                deletions: 0,
                summary: None,
                checks: None,
                new_files: vec![],
                waiting: None,
            },
            worktree: None,
            budget_min: def.budget,
            tip: None,
        }
    }

    /// Why a run of `def` can't start now, if it can't.
    fn job_blocked(
        &self,
        repo: &str,
        def: &JobDef,
        picked: AgentKind,
        check_usage: bool,
        except: Option<&str>,
    ) -> Result<Option<String>> {
        let runs = self.lock().store.job_runs(Some(repo), Some(&def.name))?;
        if runs.iter().any(|r| r.run.outcome == JobOutcome::Running) {
            return Ok(Some("the previous run is still running".into()));
        }
        if runs.iter().any(|r| {
            r.run.outcome == JobOutcome::Queued
                && r.run.reason.as_deref() == Some(WAITING_FOR_WORKLOAD)
                && Some(r.run.id.as_str()) != except
        }) {
            return Ok(Some(PREVIOUS_IN_WORKLOAD.into()));
        }
        if runs.iter().any(|r| r.run.waiting()) {
            return Ok(Some("the previous run is waiting for review".into()));
        }
        if self.lock().store.unreadable_job_runs(repo, &def.name)? > 0 {
            return Ok(Some(
                "a previous run's record doesn't read (see styrd's log); it may still be going"
                    .into(),
            ));
        }
        if check_usage && let Some(why) = self.job_usage_block(picked) {
            return Ok(Some(why));
        }
        Ok(None)
    }

    /// Why `agent` shouldn't take new work now (near or out of its limit), if so.
    fn job_usage_block(&self, agent: AgentKind) -> Option<String> {
        match self.jobs.near_limit.get() {
            Some(f) => f(agent),
            None => {
                let name = crate::budget::agent_name(agent);
                let b = self.budget_for_start(agent, self.jobs.launcher.get().is_none());
                self.reserve_reason(agent, &b)
                    .or_else(|| {
                        b.agents
                            .iter()
                            .find(|a| a.agent == name)
                            .and_then(|a| near_limit_at(a, b.at_ms, NEAR_LIMIT))
                    })
                    .or_else(|| self.usage_limit_reason(agent, &b))
            }
        }
    }

    fn record_skip(
        &self,
        repo: &str,
        def: &JobDef,
        trigger: RunTrigger,
        why: &str,
    ) -> Result<RunRow> {
        let now = now_ms();
        let mut r = Self::new_run(repo, def, trigger, now);
        r.run.outcome = JobOutcome::Skipped;
        r.run.reason = Some(format!("skipped: {why}"));
        r.run.finished_ms = Some(now);
        self.save_run(&r)?;
        tracing::info!(repo, job = %def.name, "job run skipped: {why}");
        let _ = self
            .lock()
            .store
            .prune_job_runs(repo, &def.name, HISTORY, now);
        Ok(r)
    }

    /// Check both caps under the same start lock used to admit automatic runs.
    /// If either cap is full, record the skip before releasing that lock.
    fn check_job_run_limit(
        self: &Arc<Self>,
        repo: &str,
        def: &JobDef,
        trigger: RunTrigger,
        now: i64,
    ) -> Result<Option<RunRow>> {
        if trigger == RunTrigger::Manual {
            return Ok(None);
        }
        let (row, first, until) = {
            let g = self.lock();
            let local =
                g.store
                    .job_limit_until(now, def.max_runs_per_day, Some((repo, &def.name)))?;
            let global = g
                .store
                .job_limit_until(now, GLOBAL_MAX_RUNS_PER_DAY, None)?;
            let (until, limit) = match (local, global) {
                (Some(local), Some(global)) if local >= global => (local, def.max_runs_per_day),
                (_, Some(global)) => (global, GLOBAL_MAX_RUNS_PER_DAY),
                (Some(local), None) => (local, def.max_runs_per_day),
                (None, None) => return Ok(None),
            };
            let scope = if global == Some(until) && local != Some(until) {
                "global: "
            } else {
                ""
            };
            let (_, minute) = LocalZone.local((until + 59_999).div_euclid(60_000) * 60_000);
            let reason = format!(
                "{LIMIT_REASON} ({scope}{limit} runs in 24 h); next run allowed at {:02}:{:02}",
                minute / 60,
                minute % 60
            );
            let mut row = Self::new_run(repo, def, trigger, now);
            row.run.outcome = JobOutcome::Skipped;
            row.run.reason = Some(reason);
            row.run.finished_ms = Some(now);
            let first = g.store.save_job_limit_skip(&mut row)?;
            let _ = g.store.prune_job_runs(repo, &def.name, HISTORY, now);
            (row, first, until)
        };
        if trigger == RunTrigger::Watch {
            locked(&self.jobs.watch_limit_retry).insert(
                (repo.to_owned(), def.name.clone()),
                (def.max_runs_per_day, until),
            );
        }
        self.jobs_changed();
        if first {
            let request = format!("job-{}", row.run.id);
            let note = Notification {
                title: format!("Job daily limit: {}", def.name),
                body: format!(
                    "{} · {}",
                    row.run.repo_name,
                    row.run.reason.as_deref().unwrap_or_default()
                ),
                session: None,
                category: Some("JOB"),
                collapse_id: Some(request.clone()),
                request: Some(request),
            };
            #[cfg(test)]
            if let Some(push) = self.jobs.limit_push.get() {
                push(note);
                return Ok(Some(row));
            }
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                let d = self.clone();
                rt.spawn(async move {
                    d.push_to_devices(&note, true).await;
                });
            }
        }
        Ok(Some(row))
    }

    fn job_route(&self, def: &JobDef) -> Result<(AgentKind, styr_core::size::SizeChoice)> {
        self.route_start(
            def.agent,
            &super::sizes::SizeRequest::sized(def.size),
            (def.routing || def.ladder || def.size.is_some()).then_some(def.prompt.as_str()),
        )
    }

    fn maybe_queue_job(
        self: &Arc<Self>,
        repo: &Path,
        job: JobSnapshot<'_>,
        trigger: RunTrigger,
        files: &[String],
        actor: Option<&str>,
        routed: &(AgentKind, styr_core::size::SizeChoice),
    ) -> Result<Option<RunRow>> {
        let def = job.def;
        if self.jobs.launcher.get().is_some() {
            return Ok(None);
        }
        let repo_key = repo.to_string_lossy();
        if self
            .job_blocked(&repo_key, def, routed.0, false, None)?
            .is_some()
        {
            return Ok(None);
        }
        let (picked, choice) = routed.clone();
        let budget = self.budget_for_start(picked, true);
        let target = super::usage_queue::Target::Job {
            repo: repo_key.to_string(),
            name: def.name.clone(),
            trigger,
            files: files.to_vec(),
            actor: actor.map(str::to_owned),
            config: job.sha256.to_owned(),
            routed: Some((picked, choice)),
        };
        let Some(start) = self.defer_start(
            ulid::Ulid::generate().to_string(),
            format!("job {}", def.name),
            picked,
            target,
            trigger != RunTrigger::Manual,
            true,
            false,
            &budget,
        )?
        else {
            return Ok(None);
        };
        {
            let g = self.lock();
            if g.store.job_run(&start.id)?.is_none() {
                let mut row = Self::new_run(&repo_key, def, trigger, budget.at_ms);
                row.run.id = start.id.clone();
                row.run.agent = picked;
                row.run.new_files = files.to_vec();
                row.run.outcome = JobOutcome::Queued;
                row.run.reason = Some(format!("Queued start {}", start.id));
                g.store.save_job_run(&row)?;
            }
        }
        // The queue worker or a phone may have decided the start during insertion.
        let current = self.usage_start(&start.id, None)?;
        self.sync_queued_job_history(&current, now_ms())?;
        self.jobs_changed();
        Ok(Some(self.job_run_row(&start.id)?))
    }

    pub(crate) fn sync_queued_job_history(
        &self,
        start: &styr_core::usage::QueuedStart,
        now: i64,
    ) -> Result<()> {
        use styr_core::usage::StartState;
        let g = self.lock();
        if let Some(mut row) = g.store.job_run(&start.id)?
            && row.run.outcome == JobOutcome::Queued
        {
            row.run.reason = start.note.clone().or_else(|| Some(start.reason.clone()));
            match start.state {
                StartState::Canceled => {
                    row.run.outcome = JobOutcome::Skipped;
                    row.run.finished_ms = Some(now);
                }
                StartState::Failed => {
                    row.run.outcome = JobOutcome::Failed;
                    row.run.finished_ms = Some(now);
                }
                _ => {}
            }
            g.store.save_job_run(&row)?;
            drop(g);
            if row.run.trigger == RunTrigger::Watch && row.run.finished_ms.is_some() {
                // Preserve the usual handling of canceled or failed queued starts.
                // A daily-limit refusal already wrote its own skip and bypasses this.
                self.watch_saw(&row.run.repo, &row.run.job, &row.run.new_files);
            }
            self.jobs_changed();
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn launch_deferred_job(
        self: &Arc<Self>,
        id: &str,
        repo: &str,
        name: &str,
        trigger: RunTrigger,
        files: Vec<String>,
        actor: Option<&str>,
        config: &str,
        actual: AgentKind,
        reason: &str,
        routed: Option<&(AgentKind, styr_core::size::SizeChoice)>,
        permit: Permit,
    ) -> Result<SessionId> {
        let path = Path::new(repo);
        let status = self.job_launch_file(path, config)?;
        if let Some(actor) = actor {
            let person = self
                .lock()
                .store
                .people()?
                .into_iter()
                .find(|p| p.id == actor);
            self.may_act_on_jobs(person.as_ref(), repo)?;
        }
        let def = status.job_def(path, name)?;
        if trigger != RunTrigger::Manual {
            ensure!(
                def.enabled && !self.lock().store.job_state(repo, name)?.paused,
                "The job is paused or disabled."
            );
        }
        let route = Some((actual, reason, routed));
        let look = match (&def.trigger, trigger) {
            (Trigger::Watch { folder, .. }, RunTrigger::Watch) => {
                Some(watch::snapshot(path, folder))
            }
            _ => None,
        };
        let row = self.start_job_run_with(
            path,
            JobSnapshot {
                def: &def,
                sha256: config,
            },
            trigger,
            files,
            actor,
            route,
            Some((id, permit)),
            now_ms(),
        )?;
        if let Some(look) = look {
            if row.run.outcome == JobOutcome::Skipped {
                self.update_watch_seen(repo, name, None, |w| w.keep_pending(&row.run.new_files))?;
            } else {
                self.update_watch_seen(repo, name, Some(row.run.started_ms), |w| {
                    w.seen_as(&look, &row.run.new_files);
                })?;
            }
        }
        row.run.session.context(
            row.run
                .reason
                .unwrap_or_else(|| "The job couldn't start.".into()),
        )
    }

    /// Start a run of `def` now: its branch, worktree and agent session. Fails
    /// (recording nothing) when it can't start for a reason the caller reports.
    #[cfg(test)]
    pub(crate) fn start_job_run(
        self: &Arc<Self>,
        repo: &Path,
        def: &JobDef,
        trigger: RunTrigger,
        files: Vec<String>,
        actor: Option<&str>,
    ) -> Result<RunRow> {
        // Every real entry point (run now, the scheduler, watches) needs the jobs
        // file accepted first, and a run that waits for the workload slot checks
        // it again before it starts; tests get there the same way.
        let status = self.file_status(repo)?;
        if status.text.is_some() && !status.is_accepted() {
            self.accept_jobs_file(repo, None, None)?;
        }
        let job = JobSnapshot {
            def,
            sha256: &status.sha256,
        };
        self.start_job_run_with(repo, job, trigger, files, actor, None, None, now_ms())
    }

    #[allow(clippy::too_many_arguments)]
    fn start_job_run_with(
        self: &Arc<Self>,
        repo: &Path,
        job: JobSnapshot<'_>,
        trigger: RunTrigger,
        files: Vec<String>,
        actor: Option<&str>,
        route: Option<(
            AgentKind,
            &str,
            Option<&(AgentKind, styr_core::size::SizeChoice)>,
        )>,
        admission: Option<(&str, Permit)>,
        now: i64,
    ) -> Result<RunRow> {
        let def = job.def;
        let queued_id = admission.as_ref().map(|(id, _)| *id);
        let (picked, choice) = match route.and_then(|(_, _, r)| r).cloned() {
            Some(r) => r,
            None => self.job_route(def)?,
        };
        let actual = route.map_or(picked, |(actual, _, _)| actual);
        let size = super::sizes::launch_choice(super::sizes::substitute_choice(
            &self.size_table(),
            picked,
            actual,
            choice.clone(),
            route.map_or("", |(_, why, _)| why),
        ));
        let key = repo.to_string_lossy().into_owned();
        if trigger != RunTrigger::Manual && queued_id.is_none() {
            let b = self.budget_for_start(actual, self.jobs.launcher.get().is_none());
            if let Some(why) = self.reserve_reason(actual, &b) {
                bail!("{} can't run now: {why}", def.name);
            }
        }
        let (mut row, permit) = {
            // Checked and recorded under one lock: no second run slips in between.
            let _one = locked(&self.jobs.starting);
            if let Some(skip) = self.check_job_run_limit(&key, def, trigger, now)? {
                if let Some(id) = queued_id {
                    // The queue can dispatch before its history row is saved.
                    let mut row = Self::new_run(&key, def, trigger, now);
                    row.run.id = id.to_owned();
                    row.run.agent = actual;
                    row.run.new_files = files;
                    row.run.outcome = JobOutcome::Skipped;
                    row.run.finished_ms = Some(now);
                    row.run.reason = skip.run.reason;
                    self.save_run(&row)?;
                    return Ok(row);
                }
                return Ok(skip);
            }
            if let Some(why) = self.job_blocked(&key, def, actual, false, queued_id)? {
                bail!("{} can't run now: {why}", def.name);
            }
            // The cap check above uses the scheduler's `now`; the run itself is
            // stamped with the real time, which its waiter compares event times to.
            let mut row = Self::new_run(&key, def, trigger, now_ms());
            if let Some(id) = queued_id {
                row.run.id = id.to_owned();
            }
            row.run.agent = actual;
            row.run.new_files = files.clone();
            let permit = match admission {
                Some((_, permit)) => permit,
                None => {
                    let ticket = self.queue_job(&row.run.id, &def.name);
                    if let Some(permit) = ticket.try_start()? {
                        permit
                    } else {
                        row.run.outcome = JobOutcome::Queued;
                        row.run.reason = Some(WAITING_FOR_WORKLOAD.into());
                        self.save_run(&row)?;
                        self.wait_for_job_workload(
                            ticket,
                            &row,
                            actor,
                            job.sha256.to_owned(),
                            (picked, choice),
                            actual,
                            route.map_or("", |(_, why, _)| why),
                        );
                        return Ok(row);
                    }
                }
            };
            if let Err(error) = self.job_launch_file(repo, job.sha256) {
                if queued_id.is_some() {
                    return Err(error);
                }
                row.run.outcome = JobOutcome::Skipped;
                row.run.reason = Some(error.to_string());
                row.run.finished_ms = Some(now_ms());
                self.save_run(&row)?;
                return Ok(row);
            }
            if trigger != RunTrigger::Manual
                && let Some(why) = self.job_usage_block(actual)
            {
                row.run.outcome = JobOutcome::Skipped;
                row.run.reason = Some(format!("skipped: {why}"));
                row.run.finished_ms = Some(now_ms());
                self.save_run(&row)?;
                return Ok(row);
            }
            if trigger == RunTrigger::Manual {
                self.save_run(&row)?;
            } else {
                self.lock().store.admit_automatic_job_run(&row)?;
                self.jobs_changed();
            }
            (row, permit)
        };
        match self.prepare_and_launch(repo, job, &mut row, &files, actor, size) {
            Ok(()) => {
                self.save_run(&row)?;
                self.spawn_job_waiter(&row.run.id, false, permit);
                Ok(row)
            }
            Err(error) if error.is::<JobConfigChanged>() => {
                self.skip_prepared_job(repo, &mut row, &error)?;
                if queued_id.is_some() {
                    Err(error)
                } else {
                    Ok(row)
                }
            }
            Err(e) => {
                tracing::warn!(repo = %key, job = %def.name, "job run couldn't start: {e:#}");
                let id = row.run.id.clone();
                self.save_run(&row)?;
                let me = self.clone();
                let why = format!("{e:#}");
                // Clean up and record it like any other ending.
                me.finish_job_run(&id, End::NotStarted(why));
                self.job_run_row(&id)
            }
        }
    }

    pub(crate) fn queue_job(&self, id: &str, name: &str) -> Ticket {
        self.workload
            .enqueue(id.to_owned(), WorkloadKind::Job, name.to_owned(), None)
    }

    pub(crate) fn cancel_waiting_job(&self, id: &str, reason: &str) -> Result<()> {
        let mut row = self.job_run_row(id)?;
        if row.run.outcome == JobOutcome::Queued {
            row.run.outcome = JobOutcome::Skipped;
            row.run.reason = Some(reason.into());
            row.run.finished_ms = Some(now_ms());
            self.save_run(&row)?;
            if row.run.trigger == RunTrigger::Watch {
                self.watch_saw(&row.run.repo, &row.run.job, &row.run.new_files);
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn wait_for_job_workload(
        self: &Arc<Self>,
        ticket: Ticket,
        row: &RunRow,
        actor: Option<&str>,
        config: String,
        routed: (AgentKind, styr_core::size::SizeChoice),
        actual: AgentKind,
        reason: &str,
    ) {
        let d = self.clone();
        let run = row.run.clone();
        let actor = actor.map(str::to_owned);
        let reason = reason.to_owned();
        tokio::spawn(async move {
            let admission = ticket.wait().await;
            let result = tokio::task::spawn_blocking(move || {
                let result = admission.and_then(|permit| {
                    d.launch_deferred_job(
                        &run.id,
                        &run.repo,
                        &run.job,
                        run.trigger,
                        run.new_files,
                        actor.as_deref(),
                        &config,
                        actual,
                        &reason,
                        Some(&routed),
                        permit,
                    )
                });
                if let Err(error) = result {
                    d.cancel_waiting_job(&run.id, &format!("{error:#}"))?;
                }
                Ok::<_, anyhow::Error>(())
            })
            .await;
            if let Err(error) = result.map_err(anyhow::Error::from).and_then(|r| r) {
                tracing::warn!(%error, "finishing a queued workload job");
            }
        });
    }

    fn prepare_and_launch(
        self: &Arc<Self>,
        repo: &Path,
        job: JobSnapshot<'_>,
        row: &mut RunRow,
        files: &[String],
        actor: Option<&str>,
        size: Option<styr_core::size::SizeChoice>,
    ) -> Result<()> {
        let def = job.def;
        let base = match &def.base {
            Some(b) => b.clone(),
            None => git(repo, &["symbolic-ref", "--quiet", "--short", "HEAD"]).context(
                "the repo's checkout isn't on a branch; set base = \"main\" (or another branch) for the job",
            )?,
        };
        let base_commit = git(
            repo,
            &["rev-parse", "--verify", &format!("{base}^{{commit}}")],
        )
        .with_context(|| format!("no branch {base} to start from"))?;
        row.run.base = Some(base.clone());
        row.run.base_commit = Some(base_commit.clone());
        let stem = format!(
            "styrman/job-{}-{}",
            def.name,
            stamp(&LocalZone, row.run.started_ms)
        );
        let (branch, tree) = create(repo, "styrman-jobs", &row.run.id, &stem, &base_commit)?;
        row.run.branch = Some(branch.clone());
        row.worktree = Some(tree.to_string_lossy().into_owned());
        self.save_run(row)?;
        self.workload.track_job_tree(&row.run.id, &tree);
        let text = prompt(def, repo, &branch, &base, files);
        // The ladder needs a routed size; a named agent or an unsure
        // classifier runs the job without it rather than failing after launch.
        let ladder = def.ladder && size.is_some();
        if def.ladder && !ladder {
            tracing::info!(job = %def.name, "ladder skipped: no routed size for this run");
        }
        if ladder {
            self.lock()
                .store
                .set_meta(&format!("ladder.job.{}", row.run.id), &text)?;
        }
        let text = if ladder {
            super::ladder::instructed(&text)
        } else {
            text
        };
        let owner = self.job_owner(actor)?;
        let actual = row.run.agent;
        let launch = self.launcher();
        #[cfg(any(test, feature = "testkit"))]
        if let Some(before) = self.jobs.before_launch.get() {
            before(self, repo, &tree);
        }
        self.job_launch_file(repo, job.sha256)?;
        let session = launch(self, actual, &tree, text, owner.as_deref(), size.clone())?;
        if let Some(size) = size.as_ref().filter(|_| ladder) {
            self.record_ladder_step(&session, size, def.ladder_stuck_minutes, None)?;
            self.record_ladder_location(&session, &branch, Some(&tree))?;
        }
        row.run.session = Some(session.clone());
        self.workload.track_agent(&row.run.id, &session);
        // Kept before anything else: a crash now still finds the live agent.
        self.save_run(row)?;
        let _ = self.rename_shared(&session, &format!("job · {}", def.name));
        tracing::info!(repo = %repo.display(), job = %def.name, %branch, %session, "job run started");
        Ok(())
    }

    fn skip_prepared_job(
        &self,
        repo: &Path,
        row: &mut RunRow,
        error: &anyhow::Error,
    ) -> Result<()> {
        let cleanup = (|| {
            if let Some(tree) = &row.worktree {
                remove_clean(repo, Path::new(tree))?;
                row.worktree = None;
            }
            if let Some(branch) = &row.run.branch {
                ensure!(
                    Some(branch_tip(repo, branch)?).as_ref() == row.run.base_commit.as_ref(),
                    "the unused job branch moved"
                );
                delete_branch(repo, branch)?;
                row.run.branch = None;
            }
            Ok::<_, anyhow::Error>(())
        })();
        let mut reason = error.to_string();
        if let Err(cleanup) = cleanup {
            reason.push_str(&format!(" Cleanup stopped: {cleanup:#}"));
        }
        row.run.outcome = JobOutcome::Skipped;
        row.run.reason = Some(reason);
        row.run.finished_ms = Some(now_ms());
        self.lock().store.save_job_launch_skip(row)?;
        self.jobs_changed();
        Ok(())
    }

    /// `resumed`: picked up after a restart (its agent must reconnect).
    fn spawn_job_waiter(self: &Arc<Self>, id: &str, resumed: bool, permit: Permit) {
        {
            let mut w = self.jobs.waiting.lock().unwrap_or_else(|p| p.into_inner());
            if !w.insert(id.to_owned()) {
                return;
            }
        }
        let d = self.clone();
        let id = id.to_owned();
        tokio::spawn(async move {
            let _permit = permit;
            let mut resumed = resumed;
            loop {
                let pending = if resumed {
                    d.job_run_row(&id)
                        .ok()
                        .and_then(|r| r.run.session)
                        .and_then(|s| d.pending_ladder_retry(&s))
                } else {
                    None
                };
                let retry = if pending.is_some() {
                    pending
                } else {
                    let end = d.wait_job_run(&id, resumed).await;
                    if matches!(end, End::Stuck(_))
                        && let Ok(row) = d.job_run_row(&id)
                        && let Some(session) = row.run.session
                        && let Err(error) = d.wait_ladder_stopped(&session).await
                    {
                        let reason =
                            format!("stuck; the first attempt could not be stopped: {error:#}");
                        let _ = d.ladder_abandon(&session, &reason);
                        let _ = d.update_run(&id, |r| {
                            r.run.outcome = JobOutcome::Failed;
                            r.run.reason = Some(reason);
                            r.run.finished_ms = Some(now_ms());
                            r.run.waiting = None;
                        });
                        if let Ok(row) = d.job_run_row(&id) {
                            d.after_run(&row);
                        }
                        break;
                    }
                    let d2 = d.clone();
                    let id2 = id.clone();
                    tokio::task::spawn_blocking(move || d2.finish_job_run(&id2, end))
                        .await
                        .ok()
                        .flatten()
                };
                let Some(retry) = retry else { break };
                if let Err(error) = d.retry_job(&id, retry).await {
                    tracing::warn!(run = %id, "ladder retry: {error:#}");
                    let _ = d.update_run(&id, |r| {
                        r.run.outcome = JobOutcome::Failed;
                        r.run.reason = Some(format!("ladder retry not started: {error:#}"));
                        r.run.waiting = None;
                        r.run.finished_ms = Some(now_ms());
                    });
                    if let Ok(row) = d.job_run_row(&id) {
                        d.after_run(&row);
                    }
                    break;
                }
                resumed = false;
            }
            d.jobs
                .waiting
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&id);
        });
    }

    /// Wait for the run's agent to stop: its turn ends, its session ends, or the
    /// budget runs out (then its turn is stopped).
    async fn wait_job_run(self: &Arc<Self>, id: &str, resumed: bool) -> End {
        let Ok(row) = self.job_run_row(id) else {
            return End::Lost;
        };
        let Some(session) = row.run.session.clone() else {
            return End::NotStarted("no session".into());
        };
        let deadline = tokio::time::Instant::now()
            + Duration::from_millis(
                (row.run.started_ms + row.budget_min as i64 * 60_000 - now_ms()).max(0) as u64,
            );
        let ladder_minutes = self.ladder_history(&session).map(|h| h.stuck_minutes);
        let since = if ladder_minutes.is_some() {
            self.summary(&session)
                .ok()
                .flatten()
                .map_or(row.run.started_ms, |s| s.created_ms.max(row.run.started_ms))
        } else {
            row.run.started_ms
        };
        let mut bus = self.subscribe();
        // An end that happened while nobody listened (styrd restarted).
        if let Some(end) = self.job_end_so_far(&session, since) {
            return end;
        }
        // Picked up after a restart: its agent reconnects within the grace, or
        // it ended while styrd was down (else this would wait out the budget).
        let mut grace = resumed.then(|| {
            tokio::time::Instant::now() + *self.jobs.pickup_grace.get().unwrap_or(&PICKUP_GRACE)
        });
        let mut watch = super::ladder::Watch::new();
        let mut recheck = tokio::time::interval(if ladder_minutes.is_some() {
            Duration::from_secs(5)
        } else {
            RECHECK
        });
        loop {
            let check_alive = async {
                match grace {
                    Some(t) => tokio::time::sleep_until(t).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                _ = tokio::time::sleep_until(deadline) => {
                    self.stop_job_agent(&session);
                    return End::Budget;
                }
                _ = check_alive => {
                    grace = None;
                    if !self.job_agent_alive(&session) {
                        return self.job_end_so_far(&session, since).unwrap_or(End::Gone);
                    }
                }
                _ = async {
                    if ladder_minutes.is_some() { recheck.tick().await; }
                    else { tokio::time::sleep(RECHECK).await; }
                } => {
                    if let Some(minutes) = ladder_minutes {
                        let (s, mut w) = (session.clone(), std::mem::replace(&mut watch, super::ladder::Watch::new()));
                        let found = self
                            .blocking(move |d| {
                                let found = d.ladder_problem_watch(&s, &mut w, since, now_ms(), minutes);
                                (w, found)
                            })
                            .await;
                        let Ok((w, found)) = found else { return End::Lost };
                        watch = w;
                        if let Some(reason) = found {
                            let _ = self.stop_ladder_session(&session);
                            return End::Stuck(reason);
                        }
                    }
                    if let Some(end) = self.job_end_so_far(&session, since) {
                        return end;
                    }
                }
                msg = bus.recv() => match msg {
                    Ok(BusMsg::Event(ev)) if ev.session == session => match ev.kind {
                        EventKind::TurnEnded { reason: TurnEndReason::EndTurn, last_message, .. } => {
                            return End::Idle(last_message);
                        }
                        EventKind::TurnEnded { reason: TurnEndReason::Failed, last_message, .. } => {
                            return End::TurnFailed(last_message.unwrap_or_else(|| "the turn failed".into()));
                        }
                        EventKind::TurnEnded { .. } => {
                            return End::TurnFailed("the turn was stopped".into());
                        }
                        EventKind::SessionEnded { .. } => return End::SessionEnded,
                        EventKind::PermissionRequested { tool, .. }
                            if tool.name == crate::terminals::TRUST_FOLDER =>
                        {
                            let agent = agent_label(row.run.agent);
                            self.job_waiting(id, Some(format!("{agent} asks to trust the folder")));
                        }
                        EventKind::PermissionResolved { .. }
                        | EventKind::TurnStarted { .. }
                        | EventKind::AssistantMessage { .. }
                        | EventKind::ToolCall { .. } => self.job_waiting(id, None),
                        _ => {}
                    },
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        if let Some(end) = self.job_end_so_far(&session, since) {
                            return end;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return End::Lost,
                },
            }
        }
    }

    /// What a running run's agent waits for in its terminal (None: nothing).
    fn job_waiting(&self, id: &str, what: Option<String>) {
        let Ok(row) = self.job_run_row(id) else {
            return;
        };
        if row.run.waiting != what && row.run.outcome == JobOutcome::Running {
            let _ = self.update_run(id, |r| r.run.waiting = what);
        }
    }

    fn job_agent_alive(&self, session: &SessionId) -> bool {
        match self.jobs.alive.get() {
            Some(f) => f(session),
            None => self.terminals.is_live(session),
        }
    }

    /// Past its budget: stop the agent's turn, and if that can't be done, end
    /// its session (so it doesn't go on committing to the branch).
    pub(crate) fn stop_job_agent(&self, session: &SessionId) {
        if let Err(e) = self.interrupt(session) {
            tracing::info!(%session, "couldn't stop a job's turn ({e:#}); ending its session");
            let _ = self.end_session(session);
        }
    }

    /// Whether the run's agent asked to trust its folder, and whether it got as
    /// far as working on its prompt.
    fn job_agent_progress(&self, row: &RunRow) -> (bool, bool) {
        let Some(session) = &row.run.session else {
            return (false, false);
        };
        let events = self
            .lock()
            .store
            .events_since(session, 0, 100_000)
            .unwrap_or_default();
        let asked = events.iter().any(|e| {
            matches!(&e.kind, EventKind::PermissionRequested { tool, .. }
                if tool.name == crate::terminals::TRUST_FOLDER)
        });
        let started = events.iter().any(|e| {
            matches!(
                e.kind,
                EventKind::TurnStarted { .. }
                    | EventKind::AssistantMessage { .. }
                    | EventKind::ToolCall { .. }
            )
        });
        (asked, started)
    }

    /// From the store: a turn of `session` that ended, or the session gone.
    pub(crate) fn job_end_so_far(&self, session: &SessionId, since_ms: i64) -> Option<End> {
        let summary = self.summary(session).ok()?;
        let Some(summary) = summary else {
            return Some(End::Lost);
        };
        let events = self
            .lock()
            .store
            .events_since(session, 0, 100_000)
            .unwrap_or_default();
        // A managed ladder evaluates its first completed turn even if the
        // terminal subsequently exited. Otherwise a final answer followed by
        // SessionEnded would lose the check/inability verdict on restart.
        if self.ladder_history(session).is_some() {
            for ev in events.iter().filter(|e| e.at_ms >= since_ms) {
                if let EventKind::TurnEnded {
                    reason,
                    last_message,
                    ..
                } = &ev.kind
                {
                    return Some(match reason {
                        TurnEndReason::EndTurn => End::Idle(last_message.clone()),
                        TurnEndReason::Failed => End::TurnFailed(
                            last_message
                                .clone()
                                .unwrap_or_else(|| "the turn failed".into()),
                        ),
                        _ => End::TurnFailed("the turn was stopped".into()),
                    });
                }
            }
        }
        for ev in events.iter().rev().filter(|e| e.at_ms >= since_ms) {
            match &ev.kind {
                EventKind::TurnEnded {
                    reason: TurnEndReason::EndTurn,
                    last_message,
                    ..
                } => return Some(End::Idle(last_message.clone())),
                EventKind::TurnEnded {
                    reason: TurnEndReason::Failed,
                    last_message,
                    ..
                } => {
                    return Some(End::TurnFailed(
                        last_message
                            .clone()
                            .unwrap_or_else(|| "the turn failed".into()),
                    ));
                }
                EventKind::TurnEnded { .. } => {
                    return Some(End::TurnFailed("the turn was stopped".into()));
                }
                EventKind::SessionEnded { .. } => return Some(End::SessionEnded),
                _ => {}
            }
        }
        (summary.status == SessionStatus::Done).then_some(End::SessionEnded)
    }

    /// The agent's last answer in `session`, from its events.
    pub(crate) fn last_answer(&self, session: &SessionId) -> Option<String> {
        let events = self.lock().store.events_since(session, 0, 100_000).ok()?;
        let mut text = String::new();
        let mut current: Option<String> = None;
        for ev in events {
            if let EventKind::AssistantMessage {
                message,
                text: t,
                mode,
            } = ev.kind
            {
                if mode == styr_core::event::TextMode::Delta
                    && current.as_deref() == Some(message.as_str())
                {
                    text.push_str(&t);
                } else {
                    text = t;
                    current = Some(message.as_str().to_owned());
                }
            }
        }
        (!text.trim().is_empty()).then_some(text)
    }

    /// The run's end: commit what's left, measure the branch, run the checks,
    /// record the outcome, clean up when there's nothing to review, and push.
    pub(crate) fn finish_job_run(
        self: &Arc<Self>,
        id: &str,
        end: End,
    ) -> Option<super::ladder::Retry> {
        match self.finish_job_run_inner(id, end) {
            Ok(retry) => retry,
            Err(e) => {
                tracing::warn!(run = %id, "finishing a job run: {e:#}");
                let _ = self.update_run(id, |r| {
                    r.run.outcome = JobOutcome::Failed;
                    r.run.finished_ms = Some(now_ms());
                    r.run.reason.get_or_insert_with(|| format!("{e:#}"));
                });
                None
            }
        }
    }

    fn finish_job_run_inner(
        self: &Arc<Self>,
        id: &str,
        end: End,
    ) -> Result<Option<super::ladder::Retry>> {
        let mut row = self.job_run_row(id)?;
        if row.run.outcome != JobOutcome::Running {
            return Ok(None);
        }
        let repo = PathBuf::from(&row.run.repo);
        let ladder = row
            .run
            .session
            .as_ref()
            .and_then(|s| self.ladder_history(s));
        let mut ladder_failure = match &end {
            End::Stuck(why) => Some(why.clone()),
            _ => row
                .run
                .session
                .as_ref()
                .zip(ladder.as_ref())
                .and_then(|(s, h)| {
                    let since = self
                        .summary(s)
                        .ok()
                        .flatten()
                        .map_or(row.run.started_ms, |s| s.created_ms);
                    self.ladder_problem(s, since, now_ms(), h.stuck_minutes)
                }),
        };
        let mut reason = match &end {
            End::Idle(_) => ladder_failure.clone(),
            End::Stuck(m) => Some(m.clone()),
            End::TurnFailed(m) => Some(format!("the agent's turn failed: {}", first_line(m))),
            End::SessionEnded => Some(match self.job_agent_progress(&row) {
                (_, true) => "the agent exited before its turn ended".to_owned(),
                (true, false) => format!(
                    "the agent quit at its folder-trust question ({} asked to trust the folder; was it told no?)",
                    agent_label(row.run.agent)
                ),
                (false, false) => "the agent exited before it started".to_owned(),
            }),
            End::Budget => Some(format!("ran past its budget of {} min", row.budget_min)),
            End::Lost => Some("the session was lost while Styrman restarted".to_owned()),
            End::Gone => Some(
                "the agent was gone when Styrman restarted (it ended while Styrman was down)"
                    .to_owned(),
            ),
            End::NotStarted(m) => Some(format!("couldn't start: {}", first_line(m))),
        };
        let summary = match &end {
            End::Idle(Some(m)) if !m.trim().is_empty() => Some(m.clone()),
            _ => row.run.session.as_ref().and_then(|s| self.last_answer(s)),
        };
        row.run.summary = summary.map(|s| short(&s, SUMMARY_CHARS));
        row.run.waiting = None;
        let tree = row
            .worktree
            .clone()
            .map(PathBuf::from)
            .filter(|t| t.exists());
        let (Some(branch), Some(base_commit)) =
            (row.run.branch.clone(), row.run.base_commit.clone())
        else {
            // Never got a branch: nothing to clean up but the record.
            row.run.outcome = JobOutcome::Failed;
            row.run.reason = reason.or(Some("couldn't start".into()));
            row.run.branch = None;
            row.run.finished_ms = Some(now_ms());
            self.save_run(&row)?;
            self.after_run(&row);
            return Ok(None);
        };
        // Anything that leaves work only in the worktree keeps it (and the branch).
        let mut keep = false;
        // The worktree must still be on the run's branch: an agent that switched
        // it (to the base, say) has work on another branch, which styrd leaves be.
        let on_branch = match &tree {
            Some(t) => {
                let head = git(t, &["symbolic-ref", "--quiet", "HEAD"]).unwrap_or_default();
                if head == format!("refs/heads/{branch}") {
                    true
                } else {
                    let now_on = head
                        .strip_prefix("refs/heads/")
                        .unwrap_or("a detached HEAD");
                    reason = Some(format!(
                        "the agent left its branch {branch} (its worktree is on {now_on}); nothing was committed or cleaned up"
                    ));
                    keep = true;
                    false
                }
            }
            None => true,
        };
        if on_branch
            && let Some(tree) = &tree
            && !git(tree, &["status", "--porcelain"])?.is_empty()
            && let Err(e) = commit_left_over(
                tree,
                &format!("Uncommitted work left by job {}", row.run.job),
            )
        {
            reason.get_or_insert_with(|| format!("couldn't commit the work it left: {e:#}"));
            keep = true;
        }
        let range = format!("{base_commit}..refs/heads/{branch}");
        row.run.commits = git(&repo, &["rev-list", "--count", &range])
            .ok()
            .and_then(|n| n.parse().ok())
            .unwrap_or(0);
        let (files, ins, del) = shortstat(
            &git(
                &repo,
                &[
                    "diff",
                    "--shortstat",
                    &base_commit,
                    &format!("refs/heads/{branch}"),
                ],
            )
            .unwrap_or_default(),
        );
        (row.run.files_changed, row.run.insertions, row.run.deletions) = (files, ins, del);
        row.tip = git(
            &repo,
            &["rev-parse", "--verify", &format!("refs/heads/{branch}")],
        )
        .ok();
        if (row.run.commits > 0 || (ladder.is_some() && matches!(end, End::Idle(_))))
            && on_branch
            && let Some(tree) = &tree
        {
            row.run.checks = if ladder.is_some() {
                self.ladder_checks(tree, &repo)
            } else {
                self.worktree_checks(tree)
            };
            if let Some(c) = &row.run.checks
                && c.state != ChecksState::Passed
            {
                let why = format!("checks failed: {}", c.summary);
                if matches!(end, End::Idle(_))
                    && matches!(c.state, ChecksState::Failed | ChecksState::TimedOut)
                {
                    ladder_failure.get_or_insert(why.clone());
                }
                reason.get_or_insert(why);
            }
        }
        if let (Some(session), Some(_)) = (row.run.session.as_ref(), ladder.as_ref()) {
            self.record_ladder_location(session, &branch, tree.as_deref())?;
            if on_branch
                && (matches!(end, End::Idle(_) | End::Stuck(_))
                    || (matches!(end, End::TurnFailed(_) | End::SessionEnded)
                        && ladder_failure.is_some()))
            {
                if ladder_failure.is_none() && reason.is_some() {
                    self.ladder_abandon(session, reason.as_deref().unwrap())?;
                } else if let Some(retry) =
                    self.ladder_finish(session, ladder_failure.as_deref())?
                {
                    self.stop_ladder_session(session)?;
                    row.run.reason = ladder_failure;
                    row.run.waiting = Some("escalation ladder · waiting for usage".into());
                    self.save_run(&row)?;
                    return Ok(Some(retry));
                }
            } else {
                self.ladder_abandon(session, reason.as_deref().unwrap_or("stopped"))?;
            }
        }
        row.run.outcome = match (row.run.commits > 0 || keep, reason.is_some()) {
            (false, false) => JobOutcome::NoChange,
            (true, false) => JobOutcome::Ready,
            (_, true) => JobOutcome::Failed,
        };
        row.run.reason = reason;
        row.run.finished_ms = Some(now_ms());
        if row.run.commits == 0 && !keep {
            // Nothing to review: the agent, the worktree and the branch go.
            self.end_job_session(&row);
            self.remove_worktree(&row);
            let _ = git(&repo, &["branch", "-D", &branch]);
            row.run.branch = None;
            row.worktree = None;
        }
        self.save_run(&row)?;
        tracing::info!(run = %row.run.id, job = %row.run.job, outcome = row.run.outcome.as_str(), "job run ended");
        self.after_run(&row);
        Ok(None)
    }

    async fn retry_job(self: &Arc<Self>, id: &str, retry: super::ladder::Retry) -> Result<()> {
        self.stop_ladder_session(&retry.previous)?;
        self.wait_ladder_stopped(&retry.previous).await?;
        let row = self.job_run_row(id)?;
        let deadline = row.run.started_ms + i64::from(row.budget_min) * 60_000;
        let agent = row.run.agent;
        let queue = loop {
            if now_ms() >= deadline {
                let _ = self.decide_start(
                    &format!("ladder-{}", retry.previous),
                    None,
                    styr_core::usage::StartChoice::Cancel,
                    now_ms(),
                );
                bail!("job budget exhausted before escalation");
            }
            if let Some(q) = self.claim_ladder_start(
                &retry.previous,
                agent,
                row.run.trigger != RunTrigger::Manual,
                self.jobs.launcher.get().is_some(),
                0.90,
            )? {
                break q;
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        };
        let d = self.clone();
        let id = id.to_owned();
        let result = tokio::task::spawn_blocking(move || -> Result<SessionId> {
            let mut row = d.job_run_row(&id)?;
            let repo = PathBuf::from(&row.run.repo);
            let old_branch = row
                .run
                .branch
                .as_deref()
                .context("missing first job branch")?;
            let base = row.run.base.as_deref().context("missing job base")?;
            let commit = row
                .run
                .base_commit
                .as_deref()
                .context("missing original base commit")?;
            let original = d
                .lock()
                .store
                .meta(&format!("ladder.job.{id}"))?
                .context("missing original job prompt")?;
            let stem = format!("{old_branch}-retry");
            let (branch, tree) =
                create(&repo, "styrman-jobs", &format!("{id}-retry"), &stem, commit)?;
            d.workload.track_job_tree(&id, &tree);
            let prompt = original.replace(
                &format!("on branch {old_branch}, made from {base}"),
                &format!("on branch {branch}, made from {base}"),
            );
            let owner = d.session_owner(&retry.previous);
            let session = match (d.launcher())(
                &d,
                agent,
                &tree,
                retry.prompt(&super::ladder::instructed(&prompt)),
                owner.as_deref(),
                Some(retry.choice.clone()),
            ) {
                Ok(session) => session,
                Err(error) => {
                    if remove_clean(&repo, &tree).is_ok() {
                        let _ = delete_branch(&repo, &branch);
                    }
                    return Err(error);
                }
            };
            let minutes = d
                .ladder_history(&retry.previous)
                .context("missing ladder history")?
                .stuck_minutes;
            // The original job row now points to the second attempt. Keep
            // the first branch inspectable/discardable as its own session.
            if let Some(old_tree) = row.worktree.as_deref() {
                let record = super::session_branches::BranchRecord {
                    info: styr_core::branches::SessionBranch {
                        session: retry.previous.clone(),
                        agent,
                        repo: row.run.repo.clone(),
                        branch: old_branch.to_owned(),
                        base: base.to_owned(),
                        commits: row.run.commits,
                        ready: false,
                        checked: row.run.checks.is_some(),
                        checks: row.run.checks.clone(),
                        review: None,
                    },
                    tree: PathBuf::from(old_tree),
                    base_commit: commit.to_owned(),
                    checked_tip: row.tip.clone(),
                    blocked_review: None,
                };
                d.lock().store.save_session_branch(&record)?;
            }
            d.record_ladder_step(&session, &retry.choice, minutes, Some(&retry))?;
            d.record_ladder_location(&session, &branch, Some(&tree))?;
            row.run.session = Some(session.clone());
            d.workload.track_agent(&id, &session);
            row.run.branch = Some(branch);
            row.worktree = Some(tree.to_string_lossy().into_owned());
            row.run.waiting = None;
            row.run.reason = None;
            row.run.checks = None;
            row.run.summary = None;
            row.run.commits = 0;
            row.run.files_changed = 0;
            row.run.insertions = 0;
            row.run.deletions = 0;
            row.tip = None;
            d.save_run(&row)?;
            let _ = d.rename_shared(&session, &format!("job · {} · retry", row.run.job));
            Ok(session)
        })
        .await?;
        self.complete_usage_start(
            &queue,
            now_ms(),
            result
                .as_ref()
                .map(Clone::clone)
                .map_err(|e| anyhow::anyhow!("{e:#}")),
        )?;
        result.map(|_| ())
    }

    /// History kept short, and one push for a run that needs the user.
    fn after_run(self: &Arc<Self>, row: &RunRow) {
        let _ = self
            .lock()
            .store
            .prune_job_runs(&row.run.repo, &row.run.job, HISTORY, now_ms());
        let title = match row.run.outcome {
            JobOutcome::Ready => format!("Job ready: {}", row.run.job),
            JobOutcome::Failed => format!("Job failed: {}", row.run.job),
            _ => return,
        };
        let body = match (row.run.outcome, &row.run.summary, &row.run.reason) {
            (JobOutcome::Failed, _, Some(r)) => {
                format!("{} · {}", row.run.repo_name, first_line(r))
            }
            (_, Some(s), _) => format!("{} · {}", row.run.repo_name, first_line(s)),
            _ => format!(
                "{} · {} commits to review",
                row.run.repo_name, row.run.commits
            ),
        };
        let note = Notification {
            title,
            body,
            session: row.run.session.clone(),
            category: Some("JOB"),
            collapse_id: Some(format!("job-{}", row.run.id)),
            request: Some(format!("job-{}", row.run.id)),
        };
        let d = self.clone();
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                d.push_to_devices(&note, false).await;
            });
        }
    }

    fn end_job_session(&self, row: &RunRow) {
        let Some(s) = &row.run.session else { return };
        if self.terminals.is_live(s) {
            let _ = self.end_session(s);
        }
    }

    fn remove_worktree(&self, row: &RunRow) {
        let Some(tree) = &row.worktree else { return };
        let repo = Path::new(&row.run.repo);
        // The worktree's own entry in the repo's git folder, read before it goes:
        // if `git worktree remove` fails, that entry (only) is removed by hand.
        // Never `git worktree prune`: it would drop the user's other worktrees
        // whose folders are missing (e.g. on an unplugged disk).
        let admin = std::fs::read_to_string(Path::new(tree).join(".git"))
            .ok()
            .and_then(|s| s.strip_prefix("gitdir:").map(|p| PathBuf::from(p.trim())));
        let _ = remove(repo, Path::new(tree));
        let _ = std::fs::remove_dir_all(tree);
        if let Some(admin) = admin
            && admin.exists()
            && admin.parent().and_then(Path::file_name) == Some(std::ffi::OsStr::new("worktrees"))
            && std::fs::read_to_string(admin.join("gitdir"))
                .is_ok_and(|g| Path::new(g.trim()).parent() == Some(Path::new(tree)))
        {
            let _ = std::fs::remove_dir_all(&admin);
        }
    }

    /// Approve a run: fast-forward its base in the user's checkout when that's
    /// on the base and clean (deleting the run's branch), else keep the branch.
    pub(crate) fn approve_job_run(&self, id: &str) -> Result<(RunRow, String)> {
        let _one = locked(&self.jobs.reviewing);
        let mut row = self.job_run_row(id)?;
        ensure!(
            row.run.waiting(),
            "run {} has nothing to approve ({}{})",
            short(&row.run.id, 10),
            row.run.outcome.as_str(),
            row.run
                .review
                .map(|r| format!(", {}", r.as_str()))
                .unwrap_or_default()
        );
        let repo = PathBuf::from(&row.run.repo);
        let branch = row.run.branch.clone().context("the run has no branch")?;
        let base = row.run.base.clone().context("the run has no base")?;
        ensure!(branch_exists(&repo, &branch), "branch {branch} is gone");
        // Only what was checked: a branch that moved since (the agent went on
        // after its budget, say) is looked at again first.
        let tip = branch_tip(&repo, &branch)?;
        if let Some(checked) = &row.tip {
            ensure!(
                *checked == tip,
                "branch {branch} moved since the run ended ({} → {}); recheck the run (`styr jobs recheck {}`) and look at it again",
                short(checked, 8).trim_end_matches('…'),
                short(&tip, 8).trim_end_matches('…'),
                short(&row.run.id, 10).trim_end_matches('…'),
            );
        }
        self.end_job_session(&row);
        self.remove_worktree(&row);
        row.worktree = None;
        let (review, message) =
            fast_forward(&repo, &base, &branch, &tip, row.run.commits, false, &[])?;
        if review == JobReview::Merged {
            let _ = delete_branch(&repo, &branch);
            // What the run changed: once merged, not new files for a watch job.
            let paths: Vec<String> = row
                .run
                .base_commit
                .as_deref()
                .and_then(|b| git(&repo, &["diff", "--name-only", "--no-renames", b, &tip]).ok())
                .map(|out| out.lines().map(str::to_owned).collect())
                .unwrap_or_default();
            self.watch_saw(&row.run.repo, &row.run.job, &paths);
        }
        row.run.review = Some(review);
        row.run.needs_review = false;
        self.save_run(&row)?;
        Ok((row, message))
    }

    /// Discard a run: its session ends, its worktree and branch go.
    pub(crate) fn discard_job_run(&self, id: &str) -> Result<(RunRow, String)> {
        let _one = locked(&self.jobs.reviewing);
        let mut row = self.job_run_row(id)?;
        ensure!(
            row.run.waiting(),
            "run {} has nothing to discard ({}{})",
            short(&row.run.id, 10),
            row.run.outcome.as_str(),
            row.run
                .review
                .map(|r| format!(", {}", r.as_str()))
                .unwrap_or_default()
        );
        self.end_job_session(&row);
        self.remove_worktree(&row);
        row.worktree = None;
        if let Some(b) = &row.run.branch {
            let _ = delete_branch(Path::new(&row.run.repo), b);
        }
        row.run.review = Some(JobReview::Discarded);
        row.run.needs_review = false;
        self.save_run(&row)?;
        Ok((row, "discarded: worktree and branch removed".into()))
    }

    /// Measure a waiting run's branch again and rerun its checks (after it
    /// moved): its agent is stopped first, and the outcome follows the branch.
    pub(crate) fn recheck_job_run(&self, id: &str) -> Result<(RunRow, String)> {
        let mut review = locked(&self.jobs.reviewing);
        let mut row = self.job_run_row(id)?;
        ensure!(
            row.run.waiting(),
            "run {} has nothing to recheck ({})",
            short(&row.run.id, 10),
            row.run.outcome.as_str()
        );
        let repo = PathBuf::from(&row.run.repo);
        let branch = row.run.branch.clone().context("the run has no branch")?;
        let base_commit = row.run.base_commit.clone().context("the run has no base")?;
        ensure!(branch_exists(&repo, &branch), "branch {branch} is gone");
        self.end_job_session(&row);
        let tree = row
            .worktree
            .clone()
            .map(PathBuf::from)
            .filter(|t| t.exists());
        let mut reason = None;
        if let Some(t) = &tree {
            if !on_branch(t, &branch) {
                reason = Some(format!("the run's worktree isn't on {branch} any more"));
            }
        }
        let tip = branch_tip(&repo, &branch)?;
        let mut checks = None;
        if reason.is_none()
            && let Some(t) = &tree
        {
            let plan = super::checks::plan_for(t);
            if let Some(verdict) = plan.config_verdict() {
                checks = Some(verdict);
            } else if !plan.config_off && !plan.commands.is_empty() {
                let fingerprint = match super::checks::fingerprint(t) {
                    Some(Fingerprint::Complete(digest)) => digest,
                    Some(Fingerprint::Incomplete) => {
                        bail!("too many untracked files to verify the worktree before checks")
                    }
                    None => bail!("couldn't read the worktree before checks"),
                };
                let ticket = self.queue_checks(&repo, row.run.session.clone());
                drop(review);
                let _permit = ticket.blocking_wait()?;
                review = locked(&self.jobs.reviewing);
                ensure!(
                    self.job_run_row(&row.run.id)? == row
                        && branch_tip(&repo, &branch)? == tip
                        && on_branch(t, &branch)
                        && super::checks::fingerprint(t)
                            .and_then(Fingerprint::complete)
                            .as_deref()
                            == Some(fingerprint.as_str()),
                    "job branch or worktree moved while waiting for checks; recheck first"
                );
                checks = self.worktree_checks(t);
                ensure!(
                    branch_tip(&repo, &branch)? == tip && on_branch(t, &branch),
                    "job branch moved during checks; recheck first"
                );
            }
            if let Some(c) = &checks
                && c.state != ChecksState::Passed
            {
                reason = Some(format!("checks failed: {}", c.summary));
            }
        }
        let _review = review;
        row.run.commits = commit_count(&repo, &base_commit, &tip)?;
        let (files, ins, del) = shortstat(
            &git(&repo, &["diff", "--shortstat", &base_commit, &tip]).unwrap_or_default(),
        );
        (row.run.files_changed, row.run.insertions, row.run.deletions) = (files, ins, del);
        row.tip = Some(tip);
        row.run.checks = checks;
        if row.run.commits == 0 {
            reason.get_or_insert_with(|| "the branch has no commits".into());
        }
        row.run.outcome = if reason.is_some() {
            JobOutcome::Failed
        } else {
            JobOutcome::Ready
        };
        row.run.reason = reason;
        self.save_run(&row)?;
        let message = match (&row.run.reason, &row.run.checks) {
            (Some(r), _) => format!("rechecked: failed, {r}"),
            (None, Some(c)) => format!("rechecked: ready, {}", c.summary),
            (None, None) => format!(
                "rechecked: ready ({} commits, no checks to run)",
                row.run.commits
            ),
        };
        Ok((row, message))
    }

    /// A watch job's files that its own run changed count as seen, once that
    /// run is merged into the checkout it watches (else it would fire on them).
    fn watch_saw(&self, repo: &str, job: &str, paths: &[String]) {
        let Ok(def) = Self::job_def(Path::new(repo), job) else {
            return;
        };
        let Trigger::Watch { folder, .. } = &def.trigger else {
            return;
        };
        let look = watch::snapshot(Path::new(repo), folder);
        let _ = self.update_watch_seen(repo, job, None, |w| w.seen_as(&look, paths));
    }

    fn update_watch_seen(
        &self,
        repo: &str,
        job: &str,
        fired: Option<i64>,
        update: impl FnOnce(&mut watch::Watch),
    ) -> Result<()> {
        let id = (repo.to_owned(), job.to_owned());
        let mut ws = locked(&self.jobs.watches);
        let g = self.lock();
        let mut st = g.store.job_state(repo, job)?;
        let w = ws.entry(id).or_insert_with(|| {
            watch::Watch::new(
                st.watch_seen
                    .as_deref()
                    .and_then(|s| serde_json::from_str(s).ok()),
            )
        });
        update(w);
        st.watch_seen = w.seen.as_ref().and_then(|s| serde_json::to_string(s).ok());
        if let Some(fired) = fired {
            st.last_fire_ms = Some(fired);
        }
        g.store.save_job_state(&st)
    }

    /// A run's branch against its base: (stat, diff, truncated).
    pub(crate) fn job_run_diff(&self, id: &str) -> Result<(RunRow, String, String, bool)> {
        let row = self.job_run_row(id)?;
        let repo = Path::new(&row.run.repo);
        let branch = row.run.branch.clone().context("the run has no branch")?;
        let base = row.run.base_commit.clone().context("the run has no base")?;
        ensure!(
            branch_exists(repo, &branch),
            "branch {branch} is gone (the run was {})",
            row.run.review.map(|r| r.as_str()).unwrap_or("cleaned up")
        );
        let head = format!("refs/heads/{branch}");
        let stat = git(repo, &["diff", "--stat", &base, &head])?;
        let mut diff = crate::changes::git_for(
            repo,
            &["diff", "--no-color", "--no-ext-diff", &base, &head],
            GIT_TIMEOUT,
        )?;
        let truncated = diff.len() > MAX_DIFF;
        if truncated {
            let mut cut = MAX_DIFF;
            while !diff.is_char_boundary(cut) {
                cut -= 1;
            }
            diff.truncate(cut);
        }
        Ok((row, stat, diff, truncated))
    }

    /// Run `name` now (by hand), for `actor`.
    pub(crate) fn run_job_now(
        self: &Arc<Self>,
        repo: &Path,
        name: &str,
        actor: Option<&str>,
    ) -> Result<RunRow> {
        self.register_job_repo(repo)?;
        let status = self.file_status(repo)?;
        ensure!(
            status.is_accepted(),
            "{CONFIG_PATH} is new or changed and nobody has accepted it yet; look at it (`styr jobs`) and accept it (`styr jobs accept`) first"
        );
        let def = status.job_def(repo, name)?;
        let job = JobSnapshot {
            def: &def,
            sha256: &status.sha256,
        };
        let routed = self.job_route(&def)?;
        if let Some(row) =
            self.maybe_queue_job(repo, job, RunTrigger::Manual, &[], actor, &routed)?
        {
            return Ok(row);
        }
        ensure!(
            !self.job_start_pending(&repo.to_string_lossy(), name)?,
            "This job already has a queued start."
        );
        self.start_job_run_with(
            repo,
            job,
            RunTrigger::Manual,
            vec![],
            actor,
            Some((routed.0, "", Some(&routed))),
            None,
            now_ms(),
        )
    }

    pub(crate) fn pause_job(&self, repo: &Path, name: &str, paused: bool) -> Result<()> {
        Self::job_def(repo, name)?;
        let key = repo.to_string_lossy();
        let g = self.lock();
        let mut st = g.store.job_state(&key, name)?;
        st.paused = paused;
        g.store.save_job_state(&st)?;
        drop(g);
        self.jobs_changed();
        Ok(())
    }

    /// Pick up runs a previous styrd left running.
    pub(crate) fn resume_job_runs(self: &Arc<Self>) {
        let waiting = self.lock().store.queued_job_runs().unwrap_or_default();
        for row in waiting {
            if row.run.reason.as_deref() == Some(WAITING_FOR_WORKLOAD)
                && let Err(error) = self.cancel_waiting_job(
                    &row.run.id,
                    "Daemon restarted while the job was waiting in the workload queue.",
                )
            {
                tracing::warn!(%error, "recovering queued workload job");
            }
        }
        let runs = self.lock().store.running_job_runs().unwrap_or_default();
        for r in runs {
            tracing::info!(run = %r.run.id, job = %r.run.job, "picking up a job run");
            if r.run.session.is_some() {
                let permit = self.workload.restore(
                    r.run.id.clone(),
                    WorkloadKind::Job,
                    r.run.job,
                    r.run.session,
                    r.run.started_ms,
                );
                if let Some(tree) = &r.worktree {
                    self.workload.track_job_tree(&r.run.id, Path::new(tree));
                }
                self.spawn_job_waiter(&r.run.id, true, permit);
            } else {
                let d = self.clone();
                let id = r.run.id.clone();
                tokio::task::spawn_blocking(move || {
                    d.finish_job_run(
                        &id,
                        End::NotStarted("Styrman restarted while it started".into()),
                    )
                });
            }
        }
    }

    /// One look at every job: due schedules and settled watch folders start runs.
    /// Only accepted files: a new or changed one waits for someone to accept it.
    pub(crate) fn jobs_tick(self: &Arc<Self>, now: i64, zone: &dyn Zone) {
        let prev = {
            let mut p = locked(&self.jobs.prev_tick_ms);
            // After a restart: the last tick the previous styrd made.
            let prev = p.or_else(|| self.lock().store.last_job_tick_ms().ok().flatten());
            *p = Some(now);
            prev
        };
        for repo in self.job_repos(now) {
            let key = repo.to_string_lossy().into_owned();
            let Ok(status) = self.file_status(&repo) else {
                continue;
            };
            if !status.is_accepted() {
                continue;
            }
            let Ok(defs) = status.jobs() else {
                continue;
            };
            for def in defs {
                let job = JobSnapshot {
                    def: &def,
                    sha256: &status.sha256,
                };
                if let Err(e) = self.tick_job(&repo, &key, job, now, prev, zone) {
                    tracing::warn!(repo = %key, job = %def.name, "job: {e:#}");
                }
            }
        }
    }

    fn tick_job(
        self: &Arc<Self>,
        repo: &Path,
        key: &str,
        job: JobSnapshot<'_>,
        now: i64,
        prev: Option<i64>,
        zone: &dyn Zone,
    ) -> Result<()> {
        let def = job.def;
        let id = (key.to_owned(), def.name.clone());
        // Not seen at the previous tick (just added, back after being removed,
        // its file broken or not accepted meanwhile): it starts from now, with
        // no stale next time to run on wake or report as missed.
        let mut st = {
            let mut watches = locked(&self.jobs.watches);
            let g = self.lock();
            let mut st = g.store.job_state(key, &def.name)?;
            let new = match (st.last_seen_ms, prev) {
                (None, _) => true,
                (Some(seen), Some(p)) => seen < p,
                (Some(_), None) => false,
            };
            if new {
                st.schedule = None;
                st.next_due_ms = None;
                st.watch_seen = None;
                watches.remove(&id);
            }
            st.last_seen_ms = Some(now);
            g.store.save_job_state(&st)?;
            st
        };
        match &def.trigger {
            Trigger::Schedule(s) => {
                let text = def.schedule_text.clone().unwrap_or_default();
                let decision = due(s, &text, &st, zone, now);
                let (next, run) = match decision {
                    Due::Wait(next) => (next, None),
                    Due::Run { trigger, next, .. } => (next, Some(Ok(trigger))),
                    Due::Missed { slot, next } => (next, Some(Err(slot))),
                };
                st.schedule = Some(text);
                st.next_due_ms = Some(next);
                // Paused or disabled: the time passes without a run.
                if let Some(what) = run.filter(|_| def.enabled && !st.paused) {
                    st.last_fire_ms = Some(now);
                    self.lock().store.save_job_state(&st)?;
                    match what {
                        Ok(trigger) => {
                            self.fire(repo, key, job, trigger, vec![], now)?;
                        }
                        Err(slot) => {
                            let (_, minute) = zone.local(slot);
                            self.record_skip(
                                key,
                                def,
                                RunTrigger::Schedule,
                                &format!(
                                    "missed while the Mac was asleep ({:02}:{:02})",
                                    minute / 60,
                                    minute % 60
                                ),
                            )?;
                        }
                    }
                    return Ok(());
                }
                self.lock().store.save_job_state(&st)?;
            }
            Trigger::Watch { folder, min_gap } => {
                let look = watch::snapshot(repo, folder);
                let files = {
                    let mut ws = self.jobs.watches.lock().unwrap_or_else(|p| p.into_inner());
                    st = self.lock().store.job_state(key, &def.name)?;
                    let w = ws.entry(id.clone()).or_insert_with(|| {
                        watch::Watch::new(
                            st.watch_seen
                                .as_deref()
                                .and_then(|s| serde_json::from_str(s).ok()),
                        )
                    });
                    let first = w.seen.is_none();
                    let files = w.observe(look, now, st.last_fire_ms, *min_gap as i64 * 60_000);
                    if first {
                        let seen = w.seen.as_ref().and_then(|s| serde_json::to_string(s).ok());
                        let g = self.lock();
                        let mut state = g.store.job_state(key, &def.name)?;
                        state.watch_seen = seen;
                        g.store.save_job_state(&state)?;
                    }
                    files
                };
                let Some(files) = files else { return Ok(()) };
                if !def.enabled || st.paused {
                    // Files that land while it's off don't pile up for later.
                    self.update_watch_seen(key, &def.name, None, watch::Watch::consumed)?;
                    return Ok(());
                }
                let retry = locked(&self.jobs.watch_limit_retry).get(&id).copied();
                if retry.is_some_and(|(limit, until)| def.max_runs_per_day == limit && now < until)
                {
                    return Ok(());
                }
                if self.fire(repo, key, job, RunTrigger::Watch, files, now)? {
                    locked(&self.jobs.held).remove(&id);
                    locked(&self.jobs.watch_limit_retry).remove(&id);
                    self.update_watch_seen(key, &def.name, Some(now), watch::Watch::consumed)?;
                }
            }
        }
        Ok(())
    }

    /// A trigger fired. Return whether it was admitted so a watcher knows
    /// whether to consume the changes. A queued watch consumes them at launch.
    fn fire(
        self: &Arc<Self>,
        repo: &Path,
        key: &str,
        job: JobSnapshot<'_>,
        trigger: RunTrigger,
        files: Vec<String>,
        now: i64,
    ) -> Result<bool> {
        let def = job.def;
        if self.job_start_pending(key, &def.name)? {
            return Ok(false);
        }
        {
            let _one = locked(&self.jobs.starting);
            if self.check_job_run_limit(key, def, trigger, now)?.is_some() {
                return Ok(false);
            }
        }
        let skip = |why: &str| -> Result<bool> {
            if trigger != RunTrigger::Watch
                || locked(&self.jobs.held).insert((key.to_owned(), def.name.clone()))
            {
                self.record_skip(key, def, trigger, why)?;
            }
            Ok(false)
        };
        let routed = match self.job_route(def) {
            Ok(routed) => routed,
            Err(error) => return skip(&format!("routing: {error:#}")),
        };
        if self
            .maybe_queue_job(repo, job, trigger, &files, None, &routed)?
            .is_some()
        {
            return Ok(false);
        }
        if let Some(why) = self.job_blocked(key, def, routed.0, true, None)? {
            return if why == PREVIOUS_IN_WORKLOAD {
                Ok(false)
            } else {
                skip(&why)
            };
        }
        let row = self.start_job_run_with(
            repo,
            job,
            trigger,
            files,
            None,
            Some((routed.0, "", Some(&routed))),
            None,
            now,
        )?;
        Ok(!matches!(
            row.run.outcome,
            JobOutcome::Skipped | JobOutcome::Queued
        ))
    }

    /// `styr jobs …`.
    pub async fn jobs_ipc(self: &Arc<Self>, req: JobsRequest) -> Result<JobsResponse> {
        let d = self.clone();
        tokio::task::spawn_blocking(move || d.jobs_ipc_blocking(req)).await?
    }

    fn jobs_ipc_blocking(self: &Arc<Self>, req: JobsRequest) -> Result<JobsResponse> {
        let top = |r: &str| -> Result<PathBuf> {
            let t = repo_top(Path::new(r))?;
            self.register_job_repo(&t)?;
            Ok(t)
        };
        Ok(match req {
            JobsRequest::List { repo } => {
                let repo = top(&repo)?;
                self.listing(&repo)?
            }
            JobsRequest::Check { repo } => {
                let repo = top(&repo)?;
                let text = std::fs::read_to_string(repo.join(CONFIG_PATH)).with_context(|| {
                    format!("no {CONFIG_PATH} here (write an example with `styr jobs new`)")
                })?;
                let now = now_ms();
                let jobs = config::parse(&text)
                    .map_err(anyhow::Error::msg)?
                    .into_iter()
                    .map(|d| JobCheck {
                        trigger: match &d.trigger {
                            Trigger::Schedule(_) => d.schedule_text.clone().unwrap_or_default(),
                            Trigger::Watch { folder, min_gap } => {
                                format!("watch {folder} (at most every {min_gap} min)")
                            }
                        },
                        next: match &d.trigger {
                            Trigger::Schedule(s) => s.upcoming(&LocalZone, now, 3),
                            Trigger::Watch { .. } => vec![],
                        },
                        name: d.name,
                        agent: d.agent,
                        enabled: d.enabled,
                    })
                    .collect();
                JobsResponse::Check { jobs }
            }
            JobsRequest::Run { repo, name } => {
                let repo = top(&repo)?;
                let row = self.run_job_now(&repo, &name, None)?;
                JobsResponse::Run {
                    run: Box::new(row.run),
                }
            }
            JobsRequest::Pause { repo, name, paused } => {
                let repo = top(&repo)?;
                self.pause_job(&repo, &name, paused)?;
                self.listing(&repo)?
            }
            JobsRequest::Accept { repo, sha256 } => {
                let repo = top(&repo)?;
                let message = self.accept_jobs_file(&repo, sha256.as_deref(), None)?;
                JobsResponse::Accepted { message }
            }
            JobsRequest::Recheck { run } => {
                let (row, message) = self.recheck_job_run(&run)?;
                JobsResponse::Reviewed {
                    run: Box::new(row.run),
                    message,
                }
            }
            JobsRequest::History { repo, name } => {
                let repo = top(&repo)?;
                let runs = self
                    .lock()
                    .store
                    .job_history(&repo.to_string_lossy(), name.as_deref())?
                    .into_iter()
                    .map(|r| r.run)
                    .collect();
                JobsResponse::List {
                    jobs: vec![],
                    runs,
                    errors: vec![],
                    pending: vec![],
                }
            }
            JobsRequest::Show { run } => {
                let row = self.job_run_row(&run)?;
                let stat = match (&row.run.branch, &row.run.base_commit) {
                    (Some(b), Some(base)) if branch_exists(Path::new(&row.run.repo), b) => git(
                        Path::new(&row.run.repo),
                        &["diff", "--stat", base, &format!("refs/heads/{b}")],
                    )
                    .ok(),
                    _ => None,
                };
                JobsResponse::Show {
                    run: Box::new(row.run),
                    stat,
                }
            }
            JobsRequest::Approve { run } => {
                let (row, message) = self.approve_job_run(&run)?;
                JobsResponse::Reviewed {
                    run: Box::new(row.run),
                    message,
                }
            }
            JobsRequest::Discard { run } => {
                let (row, message) = self.discard_job_run(&run)?;
                JobsResponse::Reviewed {
                    run: Box::new(row.run),
                    message,
                }
            }
        })
    }

    fn listing(&self, repo: &Path) -> Result<JobsResponse> {
        let l = self.jobs_list(Some(repo), &None)?;
        Ok(JobsResponse::List {
            jobs: l.jobs,
            runs: l.runs,
            errors: l.errors,
            pending: l.pending,
        })
    }

    /// The job and repository name of a job run's session, for its pushes.
    pub(crate) fn job_of_session(&self, session: &SessionId) -> Option<(String, String)> {
        let row = self
            .lock()
            .store
            .job_run_for_session(session.as_str())
            .ok()??;
        Some((row.run.job, row.run.repo_name))
    }

    /// The repo of a run (for permission checks).
    pub(crate) fn job_run_repo(&self, id: &str) -> Result<String> {
        Ok(self.job_run_row(id)?.run.repo)
    }
}

/// Look at schedules and watch folders until `stop`.
pub(crate) async fn run(daemon: Arc<Daemon>, mut stop: tokio::sync::watch::Receiver<bool>) {
    loop {
        let d = daemon.clone();
        let _ = tokio::task::spawn_blocking(move || d.jobs_tick(now_ms(), &LocalZone)).await;
        tokio::select! {
            _ = stop.wait_for(|v| *v) => return,
            _ = tokio::time::sleep(TICK) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;
    use config::tests::cet;
    use styr_core::event::EventSource;
    use styr_core::ids::NativeSessionRef;
    use styr_core::ipc::SessionUpdate;

    fn sh(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn repo(dir: &Path) -> PathBuf {
        let r = dir.join("repo");
        std::fs::create_dir_all(r.join(".styrman")).unwrap();
        sh(&r, &["init", "-q", "-b", "main"]);
        sh(&r, &["config", "user.name", "t"]);
        sh(&r, &["config", "user.email", "t@t"]);
        sh(&r, &["config", "commit.gpgsign", "false"]);
        std::fs::write(r.join("a.txt"), "one\n").unwrap();
        sh(&r, &["add", "-A"]);
        sh(&r, &["commit", "-q", "-m", "first"]);
        r.canonicalize().unwrap()
    }

    fn write_jobs(repo: &Path, extra: &str) {
        std::fs::write(
            repo.join(CONFIG_PATH),
            format!(
                "[[job]]\nname = \"deps\"\nagent = \"claude\"\nschedule = \"daily 03:00\"\nprompt = \"Update deps.\"\n{extra}"
            ),
        )
        .unwrap();
    }

    /// What the fake agent does in its worktree when it "runs".
    type Work = Arc<dyn Fn(&Path) + Send + Sync>;

    /// A daemon whose agents are fake: a session is made, `work` runs in the
    /// worktree, and the turn ends with `reply` (or not, when `reply` is None).
    fn daemon(work: Work, reply: Option<&'static str>) -> Arc<Daemon> {
        daemon_with_store(Store::open_in_memory().unwrap(), work, reply)
    }

    fn daemon_with_store(store: Store, work: Work, reply: Option<&'static str>) -> Arc<Daemon> {
        let d = Daemon::open(store, vec![]).unwrap();
        d.checks.use_shell(super::super::checks::Shell {
            program: "/bin/sh".into(),
            login: false,
            nice: false,
            ..Default::default()
        });
        let prompts: Arc<Mutex<Vec<String>>> = Default::default();
        d.jobs
            .use_launcher(Arc::new(move |d, agent, cwd, prompt, _owner, size| {
                let native =
                    NativeSessionRef::new(agent, format!("fake-{}", ulid::Ulid::generate()));
                let sid = d.set_sharing(&native, true)?;
                let update = SessionUpdate {
                    cwd: Some(cwd.to_path_buf()),
                    ..SessionUpdate::for_native(native.clone())
                };
                d.ingest(&update, EventSource::Hook, vec![])?;
                if let Some(choice) = size {
                    d.record_size(&sid, agent, &choice, cwd, None);
                }
                prompts.lock().unwrap().push(prompt);
                work(cwd);
                if let Some(reply) = reply {
                    d.ingest(
                        &update,
                        EventSource::Hook,
                        vec![EventKind::TurnEnded {
                            turn: None,
                            reason: TurnEndReason::EndTurn,
                            last_message: Some(reply.into()),
                        }],
                    )?;
                }
                Ok(sid)
            }));
        d.jobs.use_near_limit(Arc::new(|_| None));
        d
    }

    #[tokio::test]
    async fn named_job_keeps_agent_and_requires_opt_in_to_routing() {
        use styr_core::routing::WorkKind;
        let dir = tempfile::tempdir().unwrap();
        let r = repo(dir.path());
        write_jobs(&r, "");
        let d = daemon(Arc::new(|_| {}), Some("done"));
        let def = Daemon::job_def(&r, "deps").unwrap();
        assert_eq!(def.size, None);
        d.configure_routing(
            Some((
                WorkKind::DocsTestsSmallFix,
                AgentKind::Codex,
                "gpt-6.2-sol".into(),
                "low".into(),
            )),
            false,
            None,
        )
        .unwrap();
        let (agent, choice) = d.job_route(&def).unwrap();
        assert_eq!(agent, AgentKind::Claude);
        assert!(crate::daemon::sizes::launch_choice(choice).is_none());
        let mut sized = def.clone();
        sized.size = Some(styr_core::size::SizeAsk::Small);
        let (agent, choice) = d.job_route(&sized).unwrap();
        assert_eq!(agent, AgentKind::Claude);
        assert_eq!(choice.model.as_deref(), Some("haiku"));
        write_jobs(&r, "routing = true");
        let config = std::fs::read_to_string(r.join(CONFIG_PATH)).unwrap();
        std::fs::write(
            r.join(CONFIG_PATH),
            config.replace("Update deps.", "Bump dependency version."),
        )
        .unwrap();
        d.accept_jobs_file(&r, None, None).unwrap();
        let def = Daemon::job_def(&r, "deps").unwrap();
        assert!(def.routing);
        let routed = d.job_route(&def).unwrap();
        assert_eq!(routed.0, AgentKind::Claude);
        assert_eq!(routed.1.model.as_deref(), Some("haiku"));
        // A later rule edit cannot change the already checked choice.
        d.configure_routing(
            Some((
                WorkKind::DocsTestsSmallFix,
                AgentKind::Claude,
                "opus".into(),
                "high".into(),
            )),
            false,
            None,
        )
        .unwrap();
        let status = d.file_status(&r).unwrap();
        let row = d
            .start_job_run_with(
                &r,
                JobSnapshot {
                    def: &def,
                    sha256: &status.sha256,
                },
                RunTrigger::Manual,
                vec![],
                None,
                Some((routed.0, "", Some(&routed))),
                None,
                now_ms(),
            )
            .unwrap();
        assert_eq!(row.run.agent, AgentKind::Claude);
        let choice = d.size_of(row.run.session.as_ref().unwrap()).unwrap();
        assert_eq!(choice, routed.1);
        settle(&d, &row.run.id).await;
    }

    #[tokio::test]
    async fn workload_job_recheck_allows_discard_and_rejects_stale_run() {
        let tmp = tempfile::tempdir().unwrap();
        let r = repo(tmp.path());
        write_jobs(&r, "");
        std::fs::write(
            r.join(".styrman/checks.toml"),
            "[[check]]
run = 'true'
",
        )
        .unwrap();
        commit_in(
            &r,
            "a.txt",
            "with checks
",
        );
        let d = daemon(
            Arc::new(|tree| {
                commit_in(
                    tree,
                    "a.txt",
                    "job change
",
                )
            }),
            Some("Done."),
        );
        let def = Daemon::job_def(&r, "deps").unwrap();
        let id = d
            .start_job_run(&r, &def, RunTrigger::Manual, vec![], None)
            .unwrap()
            .run
            .id;
        assert_eq!(settle(&d, &id).await.outcome, JobOutcome::Ready);
        let permit = d
            .workload
            .enqueue("night".into(), WorkloadKind::Night, "Night".into(), None)
            .wait()
            .await
            .unwrap();

        let d2 = d.clone();
        let recheck_id = id.clone();
        let recheck = tokio::task::spawn_blocking(move || d2.recheck_job_run(&recheck_id));
        d.workload.wait_for_waiting(WorkloadKind::Checks).await;
        let d2 = d.clone();
        let discard = tokio::task::spawn_blocking(move || d2.discard_job_run(&id));
        let discarded = tokio::time::timeout(Duration::from_secs(5), discard).await;
        drop(permit);
        assert_eq!(
            discarded
                .expect("discard blocked by queued recheck")
                .unwrap()
                .unwrap()
                .0
                .run
                .review,
            Some(JobReview::Discarded)
        );
        let error = recheck.await.unwrap().unwrap_err().to_string();
        assert!(error.contains("moved while waiting"), "{error}");
    }

    #[tokio::test]
    async fn workload_job_agent_checks_run_fails_fast_even_during_launch() {
        let tmp = tempfile::tempdir().unwrap();
        let r = repo(tmp.path());
        write_jobs(&r, "");
        std::fs::write(
            r.join(".styrman/checks.toml"),
            "[[check]]
run = 'touch ran-check'
",
        )
        .unwrap();
        commit_in(
            &r,
            "a.txt",
            "with checks
",
        );
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        d.jobs
            .use_launcher(Arc::new(|daemon, agent, tree, _, _, _| {
                let launch = "job-agent-launch";
                daemon.share_launch(launch, true, Some(agent), Some(tree.to_owned()), None)?;
                // This is before prepare_and_launch has saved the job's session id.
                let error = daemon
                    .checks_command(tree, styr_core::checks::ChecksAction::Run, Some(launch))
                    .unwrap_err()
                    .to_string();
                assert!(error.contains("already holds the workload slot"), "{error}");
                assert!(!tree.join("ran-check").exists());
                let session = daemon.session_of_launch(launch).unwrap();
                let native = NativeSessionRef::new(agent, session.native_id);
                daemon.ingest(
                    &SessionUpdate::for_native(native),
                    EventSource::Hook,
                    vec![EventKind::SessionEnded { reason: None }],
                )?;
                Ok(session.id)
            }));
        let def = Daemon::job_def(&r, "deps").unwrap();
        let d2 = d.clone();
        let job = tokio::task::spawn_blocking(move || {
            d2.start_job_run(&r, &def, RunTrigger::Manual, vec![], None)
        });
        let result = tokio::time::timeout(Duration::from_secs(6), job).await;
        if result.is_err() {
            d.workload.stop();
        }
        let row = result
            .expect("job agent waited for its own permit")
            .unwrap()
            .unwrap();
        assert!(row.run.session.is_some());
    }

    #[tokio::test]
    async fn workload_queued_watch_rechecks_usage_and_leaves_files_pending() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use styr_core::workload::WorkloadAction;
        let tmp = tempfile::tempdir().unwrap();
        let r = repo(tmp.path());
        std::fs::write(
            r.join(CONFIG_PATH),
            "[[job]]
name = 'deps'
agent = 'claude'
watch = 'in'
prompt = 'Read files'
",
        )
        .unwrap();
        std::fs::create_dir(r.join("in")).unwrap();
        std::fs::write(r.join("in/file"), "watch input").unwrap();
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        d.jobs.use_launcher(Arc::new(|_, _, _, _, _, _| {
            panic!("job must not launch over usage limit")
        }));
        let at_limit = Arc::new(AtomicBool::new(false));
        let fixture = at_limit.clone();
        d.jobs.use_near_limit(Arc::new(move |_| {
            fixture
                .load(Ordering::SeqCst)
                .then(|| "Claude near its limit (5h 95%)".into())
        }));
        d.accept_jobs_file(&r, None, None).unwrap();
        let def = Daemon::job_def(&r, "deps").unwrap();
        let key = r.to_string_lossy().into_owned();
        let files = vec!["in/file".into()];
        // Older queued watches may have saved their inputs as seen.
        let look = watch::snapshot(&r, "in");
        d.update_watch_seen(&key, "deps", None, |watch| watch.seen = Some(look.clone()))
            .unwrap();

        d.workload
            .apply(WorkloadAction::Pause { paused: true })
            .unwrap();
        let row = d
            .start_job_run(&r, &def, RunTrigger::Watch, files.clone(), None)
            .unwrap();
        assert_eq!(row.run.outcome, JobOutcome::Queued);
        at_limit.store(true, Ordering::SeqCst);
        d.workload
            .apply(WorkloadAction::Pause { paused: false })
            .unwrap();
        let settled = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let current = d.job_run_row(&row.run.id).unwrap().run;
                if current.outcome != JobOutcome::Queued {
                    break current;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("usage-blocked job stayed queued");
        assert_eq!(settled.outcome, JobOutcome::Skipped);
        assert!(settled.reason.unwrap().contains("95%"));
        let seen = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let state = d.lock().store.job_state(&key, "deps").unwrap();
                let seen: watch::Snapshot =
                    serde_json::from_str(state.watch_seen.as_deref().unwrap()).unwrap();
                if watch::changed(&seen, &look) == files {
                    break seen;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("usage-blocked watch took its input as seen");
        assert!(!seen.contains_key("in/file"));
    }

    #[tokio::test]
    async fn manual_job_crosses_reserve_and_scheduled_job_does_not() {
        use styr_core::budget::{AgentBudget, Budget, BudgetWindow};
        let dir = tempfile::tempdir().unwrap();
        let r = repo(dir.path());
        write_jobs(&r, "");
        let d = daemon(Arc::new(|_| {}), Some("done"));
        let mut claude = AgentBudget::new("claude");
        claude.add(BudgetWindow {
            kind: "weekly".into(),
            used_fraction: 0.8,
            resets_at_ms: None,
            source: "fixture".into(),
            observed_at_ms: now_ms(),
            confidence: Default::default(),
        });
        d.budget.lock().unwrap().fixture = Some(Budget {
            at_ms: now_ms(),
            agents: vec![claude],
        });
        let def = Daemon::job_def(&r, "deps").unwrap();
        assert_eq!(def.agent, AgentKind::Claude);
        assert!(
            d.start_job_run(&r, &def, RunTrigger::Schedule, vec![], None)
                .is_err()
        );
        let run = d
            .start_job_run(&r, &def, RunTrigger::Manual, vec![], None)
            .unwrap();
        assert!(run.run.session.is_some());
        settle(&d, &run.run.id).await;
    }

    #[tokio::test]
    async fn queued_job_appears_in_history_and_cancellation_updates_it() {
        use styr_core::budget::{AgentBudget, Budget, BudgetOut};
        use styr_core::usage::StartChoice;
        let dir = tempfile::tempdir().unwrap();
        let r = repo(dir.path());
        write_jobs(&r, "");
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let now = now_ms();
        d.configure_routing(
            Some((
                styr_core::routing::WorkKind::DocsTestsSmallFix,
                AgentKind::Codex,
                "gpt-6.2-sol".into(),
                "low".into(),
            )),
            false,
            None,
        )
        .unwrap();
        let mut claude = AgentBudget::new("claude");
        claude.out = Some(BudgetOut {
            until_ms: Some(now + 60_000),
            seen_at_ms: now,
            source: "fixture".into(),
            message: "quota reached".into(),
        });
        d.budget.lock().unwrap().fixture = Some(Budget {
            at_ms: now,
            agents: vec![claude],
        });
        d.accept_jobs_file(&r, None, None).unwrap();
        let status = d.file_status(&r).unwrap();
        let def = status.job_def(&r, "deps").unwrap();
        let job = JobSnapshot {
            def: &def,
            sha256: &status.sha256,
        };
        let routed = d.job_route(&def).unwrap();
        let row = d
            .maybe_queue_job(&r, job, RunTrigger::Manual, &[], None, &routed)
            .unwrap()
            .unwrap();
        assert_eq!(row.run.agent, AgentKind::Claude);
        let id = row.run.id;
        assert_eq!(d.usage_start(&id, None).unwrap().agent, AgentKind::Claude);
        assert_eq!(d.job_run_row(&id).unwrap().run.outcome, JobOutcome::Queued);
        assert_eq!(
            d.maybe_queue_job(&r, job, RunTrigger::Manual, &[], None, &routed)
                .unwrap()
                .unwrap()
                .run
                .id,
            id
        );
        d.decide_start(&id, None, StartChoice::Cancel, now + 1)
            .unwrap();
        assert_eq!(d.job_run_row(&id).unwrap().run.outcome, JobOutcome::Skipped);
    }

    #[tokio::test]
    async fn job_usage_deferral_keeps_the_digest_from_routing() {
        use styr_core::budget::{AgentBudget, Budget, BudgetOut};
        use styr_core::usage::StartState;

        let tmp = tempfile::tempdir().unwrap();
        let root = repo(tmp.path());
        write_jobs(&root, "");
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        d.accept_jobs_file(&root, None, None).unwrap();
        let status = d.file_status(&root).unwrap();
        let def = status.job_def(&root, "deps").unwrap();
        let job = JobSnapshot {
            def: &def,
            sha256: &status.sha256,
        };
        let routed = d.job_route(&def).unwrap();
        write_jobs(&root, "routing = true\n");
        d.accept_jobs_file(&root, None, None).unwrap();

        let now = now_ms();
        let mut claude = AgentBudget::new("claude");
        claude.out = Some(BudgetOut {
            until_ms: Some(now - 1_000),
            seen_at_ms: now - 2_000,
            source: "fixture".into(),
            message: "quota reached".into(),
        });
        d.budget.lock().unwrap().fixture = Some(Budget {
            at_ms: now - 2_000,
            agents: vec![claude],
        });
        let row = d
            .maybe_queue_job(&root, job, RunTrigger::Manual, &[], None, &routed)
            .unwrap()
            .unwrap();
        d.budget.lock().unwrap().fixture = Some(Budget {
            at_ms: now,
            agents: vec![],
        });
        d.jobs.use_launcher(Arc::new(|_, _, _, _, _, _| {
            panic!("the stale job launched")
        }));

        let (stop, signal) = tokio::sync::watch::channel(false);
        let worker = tokio::spawn(super::super::usage_queue::run(d.clone(), signal));
        let run = settle(&d, &row.run.id).await;
        stop.send(true).unwrap();
        worker.await.unwrap();
        assert_eq!(run.outcome, JobOutcome::Skipped);
        assert!(
            run.reason
                .unwrap()
                .contains("changed since this run was requested")
        );
        assert_eq!(
            d.usage_start(&run.id, None).unwrap().state,
            StartState::Canceled
        );
    }

    async fn settle(d: &Arc<Daemon>, id: &str) -> JobRun {
        for _ in 0..200 {
            let r = d.job_run_row(id).unwrap();
            // Queued: waiting for this Mac's workload slot, still to run.
            if !matches!(r.run.outcome, JobOutcome::Running | JobOutcome::Queued) {
                return r.run;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("the run never ended");
    }

    fn commit_in(tree: &Path, file: &str, text: &str) {
        std::fs::write(tree.join(file), text).unwrap();
        sh(tree, &["add", "-A"]);
        sh(tree, &["commit", "-q", "-m", &format!("change {file}")]);
    }

    /// Fakes run wholly in a temporary repository and ingest only fixture events.
    /// The saved transcript is the same fixture used by token accounting.
    #[tokio::test]
    async fn ladder_job_checks_stuck_success_and_two_step_cap() {
        for scenario in ["checks", "success", "stuck", "both_fail"] {
            let tmp = tempfile::tempdir().unwrap();
            let r = repo(tmp.path());
            write_jobs(&r, "ladder = true\nsize = \"small\"\n");
            std::fs::write(
                r.join(".styrman/checks.toml"),
                "[[check]]\nname = \"tests\"\nrun = \"grep -q two a.txt\"\n",
            )
            .unwrap();
            sh(&r, &["add", "-A"]);
            sh(&r, &["commit", "-q", "-m", "ladder test"]);
            let base = git(&r, &["rev-parse", "HEAD"]).unwrap();
            let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
            d.checks.use_shell(super::super::checks::Shell {
                program: "/bin/sh".into(),
                login: false,
                nice: false,
                ..Default::default()
            });
            d.jobs.use_near_limit(Arc::new(|_| None));
            let calls = Arc::new(Mutex::new(
                Vec::<(SessionId, PathBuf, String, String)>::new(),
            ));
            let seen = calls.clone();
            let transcript_dir = tmp.path().to_path_buf();
            let expected = base.clone();
            d.jobs
                .use_launcher(Arc::new(move |d, agent, tree, prompt, _owner, size| {
                    let n = seen.lock().unwrap().len();
                    assert_eq!(git(tree, &["rev-parse", "HEAD"])?, expected);
                    assert_eq!(std::fs::read_to_string(tree.join("a.txt"))?, "one\n");
                    let native = NativeSessionRef::new(agent, format!("fake-ladder-{n}"));
                    let sid = d.set_sharing(&native, true)?;
                    let path = transcript_dir.join(format!("tokens-{n}.jsonl"));
                    std::fs::write(
                        &path,
                        include_bytes!("../tests/fixtures/claude-token-usage.jsonl"),
                    )?;
                    let update = SessionUpdate {
                        cwd: Some(tree.to_path_buf()),
                        transcript_path: Some(path),
                        ..SessionUpdate::for_native(native.clone())
                    };
                    let size = size.unwrap();
                    d.record_size(&sid, agent, &size, tree, None);
                    seen.lock().unwrap().push((
                        sid.clone(),
                        tree.to_path_buf(),
                        prompt,
                        size.model.unwrap(),
                    ));
                    if scenario == "stuck" && n == 0 {
                        d.ingest(
                            &update,
                            EventSource::Hook,
                            super::super::ladder::fake_claude_events(&sid, &native, tree, None)?,
                        )?;
                    } else {
                        let passes = scenario == "success" || (n == 1 && scenario != "both_fail");
                        commit_in(tree, "a.txt", if passes { "two\n" } else { "wrong\n" });
                        d.ingest(
                            &update,
                            EventSource::Hook,
                            super::super::ladder::fake_claude_events(
                                &sid,
                                &native,
                                tree,
                                Some("Tried editing a.txt."),
                            )?,
                        )?;
                    }
                    Ok(sid)
                }));
            let def = Daemon::job_def(&r, "deps").unwrap();
            let run = d
                .start_job_run(&r, &def, RunTrigger::Manual, vec![], None)
                .unwrap();
            let run = settle(&d, &run.run.id).await;
            let seen = calls.lock().unwrap();
            assert_eq!(
                seen.len(),
                if scenario == "success" { 1 } else { 2 },
                "{scenario}: {run:?}"
            );
            assert_eq!(seen[0].3, "haiku");
            if seen.len() == 2 {
                assert_eq!(seen[1].3, "sonnet");
                assert_ne!(seen[0].1, seen[1].1);
                assert!(seen[1].2.contains("Previous attempt"));
                let reason = if scenario == "stuck" {
                    "same error 3 times"
                } else {
                    "checks failed"
                };
                assert!(seen[1].2.contains(reason), "{}", seen[1].2);
                if scenario != "stuck" {
                    assert!(seen[1].2.contains("Tried editing a.txt."));
                }
            }
            let h = d.summary(&seen[0].0).unwrap().unwrap().ladder.unwrap();
            assert_eq!(h.steps.len(), seen.len());
            assert!(h.steps.iter().all(|s| s.outcome.is_some()));
            for step in &h.steps {
                let usage = step.token_usage.as_ref().expect("fixture tokens");
                assert_eq!(usage.tokens.input, 300);
                assert!(usage.estimated_usd.is_some());
            }
            assert_eq!(git(&r, &["rev-parse", "HEAD"]).unwrap(), base);
            assert_eq!(
                run.outcome,
                if scenario == "both_fail" {
                    JobOutcome::Failed
                } else {
                    JobOutcome::Ready
                },
                "{scenario}: {run:?}"
            );
        }
    }

    /// A ladder job with no routed size (named agent, nothing to classify)
    /// runs once without the ladder instead of failing after the launch.
    #[tokio::test]
    async fn ladder_job_without_a_routed_size_runs_without_the_ladder() {
        let tmp = tempfile::tempdir().unwrap();
        let r = repo(tmp.path());
        write_jobs(&r, "ladder = true\n");
        sh(&r, &["add", "-A"]);
        sh(&r, &["commit", "-q", "-m", "ladder test"]);
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        d.jobs.use_near_limit(Arc::new(|_| None));
        let calls = Arc::new(Mutex::new(Vec::<(
            Option<styr_core::size::SizeChoice>,
            String,
        )>::new()));
        let seen = calls.clone();
        d.jobs
            .use_launcher(Arc::new(move |d, agent, tree, prompt, _owner, size| {
                seen.lock().unwrap().push((size, prompt));
                let native = NativeSessionRef::new(agent, "fake-nosize".to_owned());
                let sid = d.set_sharing(&native, true)?;
                commit_in(tree, "a.txt", "two\n");
                let update = SessionUpdate {
                    cwd: Some(tree.to_path_buf()),
                    ..SessionUpdate::for_native(native.clone())
                };
                d.ingest(
                    &update,
                    EventSource::Hook,
                    super::super::ladder::fake_claude_events(&sid, &native, tree, Some("Done."))?,
                )?;
                Ok(sid)
            }));
        let def = Daemon::job_def(&r, "deps").unwrap();
        let unsized_route = (
            AgentKind::Claude,
            styr_core::size::SizeChoice::explicit(AgentKind::Claude, None, None),
        );
        d.accept_jobs_file(&r, None, None).unwrap();
        let status = d.file_status(&r).unwrap();
        let run = d
            .start_job_run_with(
                &r,
                JobSnapshot {
                    def: &def,
                    sha256: &status.sha256,
                },
                RunTrigger::Manual,
                vec![],
                None,
                Some((AgentKind::Claude, "", Some(&unsized_route))),
                None,
                now_ms(),
            )
            .unwrap();
        let run = settle(&d, &run.run.id).await;
        let seen = calls.lock().unwrap();
        assert_eq!(seen.len(), 1, "{run:?}");
        assert!(seen[0].0.is_none());
        assert!(!seen[0].1.contains(super::super::ladder::MARKER));
        let sid = run.session.clone().expect("the agent was launched");
        assert!(d.summary(&sid).unwrap().unwrap().ladder.is_none());
    }

    #[tokio::test]
    async fn a_run_with_commits_is_ready_then_approve_fast_forwards() {
        let tmp = tempfile::tempdir().unwrap();
        let r = repo(tmp.path());
        write_jobs(&r, "");
        std::fs::write(
            r.join(".styrman/checks.toml"),
            "[[check]]\nname = \"tests\"\nrun = \"grep -q two a.txt\"\n",
        )
        .unwrap();
        sh(&r, &["add", "-A"]);
        sh(&r, &["commit", "-q", "-m", "jobs"]);
        let d = daemon(
            Arc::new(|t| commit_in(t, "a.txt", "two\n")),
            Some("Bumped a.txt to two."),
        );
        let def = Daemon::job_def(&r, "deps").unwrap();
        let row = d
            .start_job_run(&r, &def, RunTrigger::Manual, vec![], None)
            .unwrap();
        let tree = PathBuf::from(row.worktree.clone().unwrap());
        assert!(
            tree.starts_with(r.join(".git/styrman-jobs")),
            "{}",
            tree.display()
        );
        let run = settle(&d, &row.run.id).await;
        assert_eq!(run.outcome, JobOutcome::Ready, "{run:?}");
        assert!(run.needs_review);
        assert_eq!(run.commits, 1);
        assert_eq!(
            (run.files_changed, run.insertions, run.deletions),
            (1, 1, 1)
        );
        assert_eq!(run.summary.as_deref(), Some("Bumped a.txt to two."));
        let checks = run.checks.clone().unwrap();
        assert_eq!(checks.state, ChecksState::Passed, "{checks:?}");
        let branch = run.branch.clone().unwrap();
        assert!(branch.starts_with("styrman/job-deps-"), "{branch}");
        // The user's checkout wasn't touched.
        assert_eq!(std::fs::read_to_string(r.join("a.txt")).unwrap(), "one\n");
        // A second run waits for this one's review.
        let err = d
            .start_job_run(&r, &def, RunTrigger::Manual, vec![], None)
            .unwrap_err();
        assert!(format!("{err:#}").contains("waiting for review"), "{err:#}");

        let (_, _, diff, truncated) = d.job_run_diff(&run.id).unwrap();
        assert!(diff.contains("+two") && !truncated, "{diff}");

        let (row, message) = d.approve_job_run(&run.id[..8]).unwrap();
        assert_eq!(row.run.review, Some(JobReview::Merged), "{message}");
        assert_eq!(
            message,
            format!("main fast-forwarded to {branch} (1 commit)")
        );
        assert_eq!(std::fs::read_to_string(r.join("a.txt")).unwrap(), "two\n");
        assert!(!branch_exists(&r, &branch));
        assert!(!tree.exists());
        assert!(!row.run.needs_review);
        assert!(d.approve_job_run(&run.id).is_err());
        assert!(d.job_run_diff(&run.id).is_err());
    }

    #[tokio::test]
    async fn approve_keeps_the_branch_when_the_checkout_is_busy() {
        let tmp = tempfile::tempdir().unwrap();
        let r = repo(tmp.path());
        write_jobs(&r, "");
        let d = daemon(
            Arc::new(|t| commit_in(t, "b.txt", "new\n")),
            Some("Added b."),
        );
        let def = Daemon::job_def(&r, "deps").unwrap();
        let id = d
            .start_job_run(&r, &def, RunTrigger::Manual, vec![], None)
            .unwrap()
            .run
            .id;
        let run = settle(&d, &id).await;
        assert_eq!(run.outcome, JobOutcome::Ready, "{run:?}");
        // No checks to run in this repo (no tests found).
        assert_eq!(run.checks, None);
        // Uncommitted changes in the user's checkout: the branch is kept.
        std::fs::write(r.join("a.txt"), "edited\n").unwrap();
        let (row, message) = d.approve_job_run(&id).unwrap();
        assert_eq!(row.run.review, Some(JobReview::Approved));
        let branch = run.branch.unwrap();
        assert!(
            message.contains(&format!("branch {branch} is ready to merge")),
            "{message}"
        );
        assert!(message.contains("uncommitted"), "{message}");
        assert!(branch_exists(&r, &branch));
        assert_eq!(
            std::fs::read_to_string(r.join("a.txt")).unwrap(),
            "edited\n"
        );
        assert!(!r.join("b.txt").exists());
    }

    #[tokio::test]
    async fn on_another_branch_approve_keeps_it_and_discard_removes_everything() {
        let tmp = tempfile::tempdir().unwrap();
        let r = repo(tmp.path());
        write_jobs(&r, "base = \"main\"\n");
        let d = daemon(Arc::new(|t| commit_in(t, "c.txt", "c\n")), Some("Added c."));
        let def = Daemon::job_def(&r, "deps").unwrap();
        sh(&r, &["switch", "-q", "-c", "feature"]);
        let id = d
            .start_job_run(&r, &def, RunTrigger::Manual, vec![], None)
            .unwrap()
            .run
            .id;
        let run = settle(&d, &id).await;
        assert_eq!(run.base.as_deref(), Some("main"));
        let (row, message) = d.approve_job_run(&id).unwrap();
        assert_eq!(row.run.review, Some(JobReview::Approved));
        assert!(message.contains("your checkout is on feature"), "{message}");

        // Another run, discarded.
        let id = d
            .start_job_run(&r, &def, RunTrigger::Manual, vec![], None)
            .unwrap()
            .run
            .id;
        let run = settle(&d, &id).await;
        let tree = d.job_run_row(&id).unwrap().worktree.unwrap();
        let (row, message) = d.discard_job_run(&id).unwrap();
        assert_eq!(row.run.review, Some(JobReview::Discarded));
        assert!(message.starts_with("discarded"));
        assert!(!branch_exists(&r, run.branch.as_deref().unwrap()));
        assert!(!Path::new(&tree).exists());
        assert!(d.discard_job_run(&id).is_err());
    }

    #[tokio::test]
    async fn nothing_to_do_cleans_up_and_failing_checks_fail() {
        let tmp = tempfile::tempdir().unwrap();
        let r = repo(tmp.path());
        write_jobs(&r, "");
        let d = daemon(Arc::new(|_| {}), Some("All up to date; nothing to change."));
        let def = Daemon::job_def(&r, "deps").unwrap();
        let row = d
            .start_job_run(&r, &def, RunTrigger::Manual, vec![], None)
            .unwrap();
        let run = settle(&d, &row.run.id).await;
        assert_eq!(run.outcome, JobOutcome::NoChange, "{run:?}");
        assert!(!run.needs_review);
        assert_eq!(run.branch, None);
        assert!(!Path::new(row.worktree.as_deref().unwrap()).exists());
        assert_eq!(sh(&r, &["branch", "--list", "styrman/*"]), "");

        // Uncommitted work is committed for it; failing checks make it failed but reviewable.
        std::fs::write(
            r.join(".styrman/checks.toml"),
            "[[check]]\nname = \"tests\"\nrun = \"echo 'test result: FAILED. 0 passed; 3 failed;'; exit 1\"\n",
        )
        .unwrap();
        sh(&r, &["add", "-A"]);
        sh(&r, &["commit", "-q", "-m", "checks"]);
        let d = daemon(
            Arc::new(|t| std::fs::write(t.join("left.txt"), "x").unwrap()),
            Some("Did it."),
        );
        let row = d
            .start_job_run(&r, &def, RunTrigger::Manual, vec![], None)
            .unwrap();
        let run = settle(&d, &row.run.id).await;
        assert_eq!(run.outcome, JobOutcome::Failed, "{run:?}");
        assert!(
            run.reason
                .as_deref()
                .unwrap()
                .starts_with("checks failed: 3 failing · "),
            "{run:?}"
        );
        assert!(run.needs_review);
        assert_eq!(run.commits, 1);
        let tree = PathBuf::from(row.worktree.unwrap());
        assert_eq!(
            sh(&tree, &["log", "-1", "--format=%s"]),
            "Uncommitted work left by job deps"
        );
    }

    #[tokio::test]
    async fn unreadable_checks_fail_job_finish_and_recheck() {
        let tmp = tempfile::tempdir().unwrap();
        let root = repo(tmp.path());
        std::fs::write(root.join(styr_core::checks::CONFIG_PATH), [0xff]).unwrap();
        std::fs::write(root.join("Makefile"), "test:\n\ttouch inferred-command\n").unwrap();
        sh(&root, &["add", "-A"]);
        sh(&root, &["commit", "-qm", "unreadable checks"]);
        write_jobs(&root, "");
        let d = daemon(
            Arc::new(|tree| std::fs::write(tree.join("left.txt"), "work").unwrap()),
            Some("done"),
        );
        d.accept_jobs_file(&root, None, None).unwrap();
        let row = d.run_job_now(&root, "deps", None).unwrap();
        let tree = PathBuf::from(row.worktree.unwrap());
        let finished = settle(&d, &row.run.id).await;
        assert_eq!(finished.outcome, JobOutcome::Failed);
        assert_eq!(finished.commits, 1);
        assert!(finished.needs_review);
        let checks = finished.checks.unwrap();
        assert_eq!(checks.state, ChecksState::Error);
        assert!(
            checks
                .summary
                .contains("couldn't read .styrman/checks.toml")
        );
        assert!(!tree.join("inferred-command").exists());

        let (rechecked, message) = d.recheck_job_run(&row.run.id).unwrap();
        assert_eq!(rechecked.run.outcome, JobOutcome::Failed);
        assert_eq!(rechecked.run.checks, Some(checks));
        assert!(message.contains("couldn't read .styrman/checks.toml"));
        assert!(!tree.join("inferred-command").exists());
    }

    #[tokio::test]
    async fn the_budget_stops_a_run_and_a_bad_base_fails_it() {
        let tmp = tempfile::tempdir().unwrap();
        let r = repo(tmp.path());
        write_jobs(&r, "budget = 1\n");
        // The turn never ends.
        let d = daemon(Arc::new(|t| commit_in(t, "d.txt", "d\n")), None);
        let def = Daemon::job_def(&r, "deps").unwrap();
        let mut row = d
            .start_job_run(&r, &def, RunTrigger::Manual, vec![], None)
            .unwrap();
        // Pretend it began more than a minute ago: the budget has run out.
        row.run.started_ms -= 61_000;
        d.lock().store.save_job_run(&row).unwrap();
        // The waiter started with the old start; a fresh one sees the new.
        d.jobs.waiting.lock().unwrap().clear();
        let end = d.wait_job_run(&row.run.id, false).await;
        assert_eq!(end, End::Budget);
        d.finish_job_run(&row.run.id, end);
        let run = d.job_run_row(&row.run.id).unwrap().run;
        assert_eq!(run.outcome, JobOutcome::Failed);
        assert_eq!(run.reason.as_deref(), Some("ran past its budget of 1 min"));
        assert!(run.needs_review);

        // A base that doesn't exist: failed, nothing left behind. A fresh
        // daemon: the first run's waiter (its turn never ends) still holds
        // this Mac's workload slot.
        let d = daemon(Arc::new(|t| commit_in(t, "d.txt", "d\n")), None);
        let mut def = def.clone();
        def.name = "other".into();
        def.base = Some("nope".into());
        let row = d
            .start_job_run(&r, &def, RunTrigger::Manual, vec![], None)
            .unwrap();
        assert_eq!(row.run.outcome, JobOutcome::Failed);
        assert!(
            row.run
                .reason
                .as_deref()
                .unwrap()
                .contains("no branch nope"),
            "{:?}",
            row.run.reason
        );
        assert!(!row.run.needs_review);
    }

    #[tokio::test]
    async fn a_restart_finishes_a_run_whose_turn_ended_meanwhile() {
        let tmp = tempfile::tempdir().unwrap();
        let r = repo(tmp.path());
        write_jobs(&r, "");
        let d = daemon(
            Arc::new(|t| commit_in(t, "e.txt", "e\n")),
            Some("Done while away."),
        );
        let def = Daemon::job_def(&r, "deps").unwrap();
        // Start without a waiter, as if styrd stopped right after.
        let mut row = Daemon::new_run(
            &r.to_string_lossy(),
            &def,
            RunTrigger::Schedule,
            now_ms() - 1000,
        );
        d.save_run(&row).unwrap();
        d.accept_jobs_file(&r, None, None).unwrap();
        let status = d.file_status(&r).unwrap();
        let job = JobSnapshot {
            def: &def,
            sha256: &status.sha256,
        };
        d.prepare_and_launch(&r, job, &mut row, &[], None, None)
            .unwrap();
        d.save_run(&row).unwrap();
        d.resume_job_runs();
        let run = settle(&d, &row.run.id).await;
        assert_eq!(run.outcome, JobOutcome::Ready, "{run:?}");
        assert_eq!(run.summary.as_deref(), Some("Done while away."));
    }

    #[test]
    fn the_prompt_has_the_job_the_files_and_the_footer() {
        let def = config::parse(
            "[[job]]\nname = \"qc\"\nagent = \"codex\"\nwatch = \"data/in\"\nprompt = \"Run QC.\"\n",
        )
        .unwrap()
        .remove(0);
        let files: Vec<String> = (0..205).map(|i| format!("data/in/f{i}.csv")).collect();
        let p = prompt(
            &def,
            Path::new("/r"),
            "styrman/job-qc-20261209-0300",
            "main",
            &files,
        );
        assert!(
            p.starts_with("Run QC.\n\nNew or changed files in data/in"),
            "{p}"
        );
        assert!(p.contains("- /r/data/in/f0.csv\n"));
        assert!(p.contains("- … and 5 more"));
        assert!(p.contains("on branch styrman/job-qc-20261209-0300, made from main"));
        assert!(p.contains("If nothing needs doing, say so and change nothing."));
        assert!(p.contains("Commit your work on this branch"));
    }

    #[test]
    fn schedules_are_due_once_run_on_wake_or_are_missed() {
        let z = cet();
        let s = Schedule::parse("daily 03:00").unwrap();
        let day = |d: i64, h: u32, m: u32| {
            z.to_utc(styr_core::budget::days_from_civil(2026, 12, d), h * 60 + m)
        };
        let mut st = JobState::default();
        // A new job waits for its next time.
        let Due::Wait(next) = due(&s, "daily 03:00", &st, &z, day(9, 2, 0)) else {
            panic!()
        };
        assert_eq!(next, day(9, 3, 0));
        st.schedule = Some("daily 03:00".into());
        st.next_due_ms = Some(next);
        assert_eq!(
            due(&s, "daily 03:00", &st, &z, day(9, 2, 59)),
            Due::Wait(next)
        );
        // On time.
        assert_eq!(
            due(&s, "daily 03:00", &st, &z, day(9, 3, 0) + 15_000),
            Due::Run {
                slot: day(9, 3, 0),
                trigger: RunTrigger::Schedule,
                next: day(10, 3, 0)
            }
        );
        // Woke at 07:00: within six hours, so it runs once, on wake.
        assert_eq!(
            due(&s, "daily 03:00", &st, &z, day(9, 7, 0)),
            Due::Run {
                slot: day(9, 3, 0),
                trigger: RunTrigger::Wake,
                next: day(10, 3, 0)
            }
        );
        // Woke at 10:00: missed.
        assert_eq!(
            due(&s, "daily 03:00", &st, &z, day(9, 10, 0)),
            Due::Missed {
                slot: day(9, 3, 0),
                next: day(10, 3, 0)
            }
        );
        // Slept three days, woke at 05:00: the latest time counts, one run.
        assert_eq!(
            due(&s, "daily 03:00", &st, &z, day(12, 5, 0)),
            Due::Run {
                slot: day(12, 3, 0),
                trigger: RunTrigger::Wake,
                next: day(13, 3, 0)
            }
        );
        // The schedule changed in the file: start over from now.
        assert_eq!(
            due(
                &Schedule::parse("daily 04:00").unwrap(),
                "daily 04:00",
                &st,
                &z,
                day(9, 3, 30)
            ),
            Due::Wait(day(9, 4, 0))
        );
    }

    #[test]
    fn near_limit_reads_the_tightest_window() {
        use styr_core::budget::{AgentBudget, BudgetOut, BudgetWindow};
        let w = |kind: &str, used: f64, resets: Option<i64>| BudgetWindow {
            kind: kind.into(),
            used_fraction: used,
            resets_at_ms: resets,
            source: "karv".into(),
            observed_at_ms: 0,
            confidence: Default::default(),
        };
        let mut b = AgentBudget::new("claude");
        b.add(w("5h", 0.5, None));
        b.add(w("weekly", 0.89, None));
        assert_eq!(near_limit(&b, 100), None);
        b.add(BudgetWindow {
            observed_at_ms: 1,
            ..w("5h", 0.93, Some(1000))
        });
        assert_eq!(
            near_limit(&b, 100).as_deref(),
            Some("claude near its limit (5h 93%)")
        );
        // That window has reset.
        assert_eq!(near_limit(&b, 2000), None);
        b.saw_out(BudgetOut {
            until_ms: Some(5000),
            seen_at_ms: 1,
            message: "x".into(),
            source: "session".into(),
        });
        assert!(near_limit(&b, 2000).unwrap().contains("out of usage"));
    }

    #[tokio::test]
    async fn routing_errors_skip_due_jobs_without_stopping_other_jobs() {
        let tmp = tempfile::tempdir().unwrap();
        let r = tmp.path().canonicalize().unwrap();
        std::fs::create_dir_all(r.join(".styrman")).unwrap();
        let mut config = String::new();
        for (name, agent, trigger) in [
            ("bad-schedule", "claude", "schedule = \"daily 03:00\""),
            ("good-schedule", "codex", "schedule = \"daily 03:00\""),
            ("bad-watch", "claude", "watch = \"data/in\""),
            ("good-watch", "codex", "watch = \"data/in\""),
        ] {
            config.push_str(&format!(
                "[[job]]\nname = \"{name}\"\nagent = \"{agent}\"\n{trigger}\nsize = \"small\"\nprompt = \"Check changes.\"\n"
            ));
        }
        std::fs::write(r.join(CONFIG_PATH), config).unwrap();
        std::fs::create_dir_all(r.join("data/in")).unwrap();
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        // Valid jobs reach their normal capacity check. Keep that check blocked
        // in this fixture so no agents or git worktrees are started.
        d.jobs
            .use_launcher(Arc::new(|_, _, _, _, _, _| panic!("unexpected launch")));
        d.jobs
            .use_near_limit(Arc::new(|a| Some(format!("{a} near its fixture limit"))));
        d.set_size_entry(
            AgentKind::Claude,
            styr_core::size::TaskSize::Small,
            "gpt-6.2-sol",
            None,
        )
        .unwrap();
        d.register_job_repo(&r).unwrap();
        d.accept_jobs_file(&r, None, None).unwrap();
        let z = cet();
        let t0 = 1_765_155_600_000; // 02:00 CET, before the 03:00 schedule
        d.jobs_tick(t0, &z);
        std::fs::write(r.join("data/in/new.csv"), "new").unwrap();
        d.jobs_tick(t0 + 15_000, &z);
        d.jobs_tick(t0 + 80_000, &z);
        d.jobs_tick(t0 + 95_000, &z); // held watch should not log a second skip
        d.jobs_tick(t0 + 3_600_000, &z);
        let runs = d.lock().store.job_runs(None, None).unwrap();
        assert_eq!(runs.len(), 4, "{runs:?}");
        for (name, trigger) in [
            ("bad-schedule", RunTrigger::Schedule),
            ("bad-watch", RunTrigger::Watch),
        ] {
            let row = runs.iter().find(|row| row.run.job == name).unwrap();
            assert_eq!(row.run.trigger, trigger);
            assert_eq!(row.run.outcome, JobOutcome::Skipped);
            assert!(
                row.run
                    .reason
                    .as_deref()
                    .unwrap()
                    .contains("configured model 'gpt-6.2-sol' belongs to codex")
            );
        }
        for name in ["good-schedule", "good-watch"] {
            let row = runs.iter().find(|row| row.run.job == name).unwrap();
            assert_eq!(row.run.outcome, JobOutcome::Skipped);
            assert_eq!(
                row.run.reason.as_deref(),
                Some("skipped: codex near its fixture limit")
            );
        }
    }

    #[tokio::test]
    async fn the_tick_runs_watch_jobs_once_files_settle_and_skips_near_the_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let r = repo(tmp.path());
        std::fs::write(
            r.join(CONFIG_PATH),
            "[[job]]\nname = \"qc\"\nagent = \"codex\"\nwatch = \"data/in\"\nmin_gap = 1\nprompt = \"QC.\"\n",
        )
        .unwrap();
        std::fs::create_dir_all(r.join("data/in")).unwrap();
        std::fs::write(r.join("data/in/old.csv"), "old").unwrap();
        let d = daemon(Arc::new(|_| {}), Some("QC passed; nothing to change."));
        d.register_job_repo(&r).unwrap();
        let z = cet();
        let t0 = now_ms();
        // A file nobody accepted: nothing in it runs, not even its first look.
        std::fs::write(r.join("data/in/early.csv"), "early").unwrap();
        d.jobs_tick(t0 - 200_000, &z);
        d.jobs_tick(t0 - 100_000, &z);
        assert!(d.lock().store.job_runs(None, None).unwrap().is_empty());
        d.accept_jobs_file(&r, None, None).unwrap();
        d.jobs_tick(t0, &z); // takes stock
        std::fs::write(r.join("data/in/new.csv"), "new").unwrap();
        d.jobs_tick(t0 + 15_000, &z); // seen, not settled
        assert!(d.lock().store.job_runs(None, None).unwrap().is_empty());
        d.jobs_tick(t0 + 80_000, &z); // settled
        let runs = d.lock().store.job_runs(None, None).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].run.trigger, RunTrigger::Watch);
        assert_eq!(runs[0].run.new_files, ["data/in/new.csv"]);
        let run = settle(&d, &runs[0].run.id).await;
        assert_eq!(run.outcome, JobOutcome::NoChange);
        // Nothing new: no more runs.
        d.jobs_tick(t0 + 200_000, &z);
        assert_eq!(d.lock().store.job_runs(None, None).unwrap().len(), 1);

        // Near its limit: one skip is recorded and the files wait.
        let d2 = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        d2.jobs
            .use_near_limit(Arc::new(|a| Some(format!("{a} near its limit (5h 95%)"))));
        d2.register_job_repo(&r).unwrap();
        d2.accept_jobs_file(&r, None, None).unwrap();
        d2.jobs_tick(t0, &z);
        std::fs::write(r.join("data/in/newer.csv"), "x").unwrap();
        d2.jobs_tick(t0 + 15_000, &z);
        d2.jobs_tick(t0 + 80_000, &z);
        d2.jobs_tick(t0 + 95_000, &z);
        let runs = d2.lock().store.job_runs(None, None).unwrap();
        assert_eq!(runs.len(), 1, "{runs:?}");
        assert_eq!(runs[0].run.outcome, JobOutcome::Skipped);
        assert_eq!(
            runs[0].run.reason.as_deref(),
            Some("skipped: codex near its limit (5h 95%)")
        );
    }

    #[tokio::test]
    async fn capped_watch_keeps_files_and_rearms_after_a_run_even_across_restart() {
        use crate::store::jobs_store::RUN_LIMIT_WINDOW_MS;

        let tmp = tempfile::tempdir().unwrap();
        let r = repo(tmp.path());
        let db = tmp.path().join("jobs.sqlite");
        let key = r.to_str().unwrap();
        let pushes = Arc::new(Mutex::new(Vec::new()));
        let open = || {
            let d = daemon_with_store(Store::open(&db).unwrap(), Arc::new(|_| {}), Some("done"));
            let pushes = pushes.clone();
            assert!(
                d.jobs
                    .limit_push
                    .set(Arc::new(move |note| locked(&pushes).push(note)))
                    .is_ok()
            );
            d
        };
        let d = open();
        std::fs::write(
            r.join(CONFIG_PATH),
            "[[job]]\nname = \"qc\"\nagent = \"codex\"\nwatch = \"in\"\nmin_gap = 1\nprompt = \"QC.\"\n",
        )
        .unwrap();
        std::fs::create_dir(r.join("in")).unwrap();
        d.accept_jobs_file(&r, None, None).unwrap();
        let def = Daemon::job_def(&r, "qc").unwrap();
        let t0 = now_ms();
        let until = t0 + 240_000;
        let oldest = until - RUN_LIMIT_WINDOW_MS;
        {
            let g = d.lock();
            for i in 0..24 {
                let at = if i == 0 {
                    oldest
                } else {
                    oldest + 3_600_000 + i * 60_000
                };
                let mut row = Daemon::new_run(key, &def, RunTrigger::Watch, at);
                row.run.outcome = JobOutcome::NoChange;
                g.store.save_job_run(&row).unwrap();
            }
            // A busy history must not prune the older automatic starts.
            for i in 0..32 {
                let mut row = Daemon::new_run(key, &def, RunTrigger::Manual, t0 - 120_000 + i);
                row.run.outcome = JobOutcome::NoChange;
                g.store.save_job_run(&row).unwrap();
            }
        }
        let z = cet();
        d.jobs_tick(t0, &z);
        std::fs::write(r.join("in/new"), "new").unwrap();
        d.jobs_tick(t0 + 15_000, &z);
        d.jobs_tick(t0 + 75_000, &z);
        d.jobs_tick(t0 + 90_000, &z);
        {
            let notes = locked(&pushes);
            assert_eq!(notes.len(), 1);
            assert_eq!(notes[0].category, Some("JOB"));
            assert!(notes[0].title.contains("qc"));
            assert!(notes[0].body.contains("24 runs in 24 h"));
        }
        let history = d.lock().store.job_history(key, Some("qc")).unwrap();
        assert_eq!(history.len(), HISTORY);
        assert_eq!(history[0].run.outcome, JobOutcome::Skipped);
        assert!(
            history[0]
                .run
                .reason
                .as_deref()
                .unwrap()
                .starts_with(LIMIT_REASON)
        );
        assert_eq!(
            d.lock()
                .store
                .job_limit_until(t0, 24, Some((key, "qc")))
                .unwrap(),
            Some(until)
        );
        let manual = d.run_job_now(&r, "qc", None).unwrap();
        assert_eq!(
            settle(&d, &manual.run.id).await.outcome,
            JobOutcome::NoChange
        );
        drop(d);

        let d = open();
        d.jobs_tick(t0 + 105_000, &z);
        d.jobs_tick(until - 1, &z);
        assert_eq!(locked(&pushes).len(), 1);
        let rows = d.lock().store.job_runs(Some(key), Some("qc")).unwrap();
        assert_eq!(
            rows.iter()
                .filter(|r| r.run.outcome == JobOutcome::Skipped)
                .count(),
            1
        );
        assert!(
            !rows
                .iter()
                .any(|r| r.run.trigger == RunTrigger::Watch && r.run.session.is_some())
        );

        // Exactly the oldest watch start has expired. The manual start did
        // not use its place, and the original pending file is still there.
        d.jobs_tick(until, &z);
        let new_run = d
            .lock()
            .store
            .job_runs(Some(key), Some("qc"))
            .unwrap()
            .into_iter()
            .map(|r| r.run)
            .find(|r| r.trigger == RunTrigger::Watch && r.session.is_some())
            .expect("the watch job started again");
        assert_eq!(new_run.new_files, ["in/new"]);
        assert_eq!(settle(&d, &new_run.id).await.outcome, JobOutcome::NoChange);
        d.jobs_tick(until + 15_000, &z);
        let started: Vec<_> = d
            .lock()
            .store
            .job_runs(Some(key), Some("qc"))
            .unwrap()
            .into_iter()
            .filter(|r| r.run.trigger == RunTrigger::Watch && r.run.session.is_some())
            .map(|r| r.run.id)
            .collect();
        assert_eq!(started, [new_run.id.clone()]);
        assert_eq!(locked(&pushes).len(), 1);
        std::fs::write(r.join("in/another"), "new").unwrap();
        d.jobs_tick(until + 30_000, &z);
        d.jobs_tick(until + 90_000, &z);
        d.jobs_tick(until + 105_000, &z);
        assert_eq!(locked(&pushes).len(), 2);
    }

    #[tokio::test]
    async fn global_daily_limit_counts_automatic_runs_across_repos() {
        let tmp = tempfile::tempdir().unwrap();
        let r = repo(tmp.path());
        let key = r.to_str().unwrap();
        write_jobs(&r, "");
        let d = daemon(Arc::new(|_| {}), Some("done"));
        d.accept_jobs_file(&r, None, None).unwrap();
        let def = Daemon::job_def(&r, "deps").unwrap();
        let now = now_ms();
        let triggers = [RunTrigger::Watch, RunTrigger::Schedule, RunTrigger::Wake];
        {
            let g = d.lock();
            for i in 0..GLOBAL_MAX_RUNS_PER_DAY as usize {
                let repo = if i % 2 == 0 { "/another/repo" } else { key };
                let mut def = def.clone();
                def.name = format!("job-{}", i % 5);
                let mut row =
                    Daemon::new_run(repo, &def, triggers[i % triggers.len()], now - 60_000);
                row.run.outcome = JobOutcome::NoChange;
                g.store.save_job_run(&row).unwrap();
            }
        }
        let status = d.file_status(&r).unwrap();
        let job = JobSnapshot {
            def: &def,
            sha256: &status.sha256,
        };
        assert!(!d.fire(&r, key, job, RunTrigger::Wake, vec![], now).unwrap());
        let skip = d
            .lock()
            .store
            .job_history(key, Some("deps"))
            .unwrap()
            .remove(0)
            .run;
        assert_eq!(skip.trigger, RunTrigger::Wake);
        assert_eq!(skip.outcome, JobOutcome::Skipped);
        assert!(skip.reason.unwrap().contains("global: 150 runs in 24 h"));
        let error = d
            .launch_deferred_job(
                "deferred",
                key,
                "deps",
                RunTrigger::Schedule,
                vec![],
                None,
                &status.sha256,
                AgentKind::Claude,
                "fixture",
                None,
                d.queue_job("deferred", "deps").blocking_wait().unwrap(),
            )
            .unwrap_err();
        assert!(error.to_string().contains("global: 150 runs in 24 h"));
        assert_eq!(
            d.job_run_row("deferred").unwrap().run.outcome,
            JobOutcome::Skipped
        );
        let manual = d.run_job_now(&r, "deps", None).unwrap();
        assert_eq!(
            settle(&d, &manual.run.id).await.outcome,
            JobOutcome::NoChange
        );
    }

    #[tokio::test]
    async fn listing_shows_jobs_state_errors_and_the_ipc_answers() {
        let tmp = tempfile::tempdir().unwrap();
        let r = repo(tmp.path());
        write_jobs(&r, "");
        let d = daemon(Arc::new(|_| {}), Some("ok"));
        let repo = r.to_string_lossy().into_owned();
        let JobsResponse::Check { jobs } = d
            .jobs_ipc(JobsRequest::Check { repo: repo.clone() })
            .await
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(jobs[0].next.len(), 3);
        assert_eq!(jobs[0].trigger, "daily 03:00");
        let JobsResponse::List { jobs, .. } = d
            .jobs_ipc(JobsRequest::Pause {
                repo: repo.clone(),
                name: "deps".into(),
                paused: true,
            })
            .await
            .unwrap()
        else {
            panic!()
        };
        assert!(jobs[0].paused);
        assert_eq!(jobs[0].next_run_ms, None);
        assert!(
            d.jobs_ipc(JobsRequest::Pause {
                repo: repo.clone(),
                name: "nope".into(),
                paused: true
            })
            .await
            .is_err()
        );
        // Not before the file is accepted; then a paused job still runs by hand.
        let err = d
            .jobs_ipc(JobsRequest::Run {
                repo: repo.clone(),
                name: "deps".into(),
            })
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("nobody has accepted it"),
            "{err:#}"
        );
        let JobsResponse::List { pending, jobs, .. } = d
            .jobs_ipc(JobsRequest::List { repo: repo.clone() })
            .await
            .unwrap()
        else {
            panic!()
        };
        assert!(jobs[0].waiting_acceptance);
        assert!(pending[0].first);
        assert_eq!(pending[0].changes[0].kind, JobChangeKind::Added);
        assert_eq!(
            pending[0].changes[0].prompt_diff.as_deref(),
            Some("+ Update deps.")
        );
        assert!(
            d.jobs_ipc(JobsRequest::Accept {
                repo: repo.clone(),
                sha256: Some("stale".into())
            })
            .await
            .is_err()
        );
        let sha = pending[0].sha256.clone();
        let JobsResponse::Accepted { message } = d
            .jobs_ipc(JobsRequest::Accept {
                repo: repo.clone(),
                sha256: Some(sha),
            })
            .await
            .unwrap()
        else {
            panic!()
        };
        assert!(message.contains("1 job"), "{message}");
        let JobsResponse::Run { run } = d
            .jobs_ipc(JobsRequest::Run {
                repo: repo.clone(),
                name: "deps".into(),
            })
            .await
            .unwrap()
        else {
            panic!()
        };
        settle(&d, &run.id).await;
        let JobsResponse::List { runs, .. } = d
            .jobs_ipc(JobsRequest::History {
                repo: repo.clone(),
                name: None,
            })
            .await
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].outcome, JobOutcome::NoChange);
        // A broken file shows as an error, not as no jobs.
        std::fs::write(r.join(CONFIG_PATH), "[[job]]\nnmae = \"x\"\n").unwrap();
        let ServerMsg::Jobs {
            jobs, errors, runs, ..
        } = d.jobs_message(None, None).unwrap()
        else {
            panic!()
        };
        assert!(jobs.is_empty());
        assert_eq!(runs.len(), 1);
        assert!(
            errors[0].message.contains("did you mean \"name\""),
            "{errors:?}"
        );
        assert!(d.jobs_ipc(JobsRequest::Check { repo }).await.is_err());
    }
    #[tokio::test]
    async fn an_agent_that_leaves_its_branch_fails_and_nothing_is_committed_or_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let r = repo(tmp.path());
        write_jobs(&r, "base = \"side\"\n");
        sh(&r, &["branch", "side"]);
        // The agent switches its worktree to the base (not checked out anywhere)
        // and leaves work there uncommitted.
        let d = daemon(
            Arc::new(|t| {
                sh(t, &["checkout", "-q", "side"]);
                std::fs::write(t.join("a.txt"), "left\n").unwrap();
            }),
            Some("Done."),
        );
        let def = Daemon::job_def(&r, "deps").unwrap();
        let row = d
            .start_job_run(&r, &def, RunTrigger::Manual, vec![], None)
            .unwrap();
        let tree = PathBuf::from(row.worktree.clone().unwrap());
        let side = sh(&r, &["rev-parse", "side"]);
        let run = settle(&d, &row.run.id).await;
        assert_eq!(run.outcome, JobOutcome::Failed, "{run:?}");
        assert!(
            run.reason.as_deref().unwrap().contains("left its branch"),
            "{:?}",
            run.reason
        );
        // Nothing was committed onto the user's branch, and nothing went.
        assert_eq!(sh(&r, &["rev-parse", "side"]), side);
        assert_eq!(
            std::fs::read_to_string(tree.join("a.txt")).unwrap(),
            "left\n"
        );
        assert!(branch_exists(&r, run.branch.as_deref().unwrap()));
        assert!(run.needs_review);
    }

    #[tokio::test]
    async fn left_over_work_is_committed_unsigned_and_kept_when_it_cant_be() {
        let tmp = tempfile::tempdir().unwrap();
        let r = repo(tmp.path());
        write_jobs(&r, "");
        // Signing on, with a signer that always fails: styrd's commit isn't signed.
        sh(&r, &["config", "commit.gpgsign", "true"]);
        sh(&r, &["config", "gpg.program", "/usr/bin/false"]);
        let d = daemon(
            Arc::new(|t| std::fs::write(t.join("g.txt"), "g\n").unwrap()),
            Some("Wrote g."),
        );
        let def = Daemon::job_def(&r, "deps").unwrap();
        let id = d
            .start_job_run(&r, &def, RunTrigger::Manual, vec![], None)
            .unwrap()
            .run
            .id;
        let run = settle(&d, &id).await;
        assert_eq!(run.outcome, JobOutcome::Ready, "{run:?}");
        assert_eq!(run.commits, 1);
        d.discard_job_run(&id).unwrap();

        // A commit that fails (the worktree's index is locked): the work stays.
        let d = daemon(
            Arc::new(|t| {
                std::fs::write(t.join("h.txt"), "h\n").unwrap();
                let git_dir = sh(t, &["rev-parse", "--absolute-git-dir"]);
                std::fs::write(Path::new(&git_dir).join("index.lock"), "").unwrap();
            }),
            Some("Wrote h."),
        );
        let row = d
            .start_job_run(&r, &def, RunTrigger::Manual, vec![], None)
            .unwrap();
        let tree = PathBuf::from(row.worktree.clone().unwrap());
        let run = settle(&d, &row.run.id).await;
        assert_eq!(run.outcome, JobOutcome::Failed, "{run:?}");
        assert_eq!(run.commits, 0);
        assert!(
            run.reason.as_deref().unwrap().contains("couldn't commit"),
            "{:?}",
            run.reason
        );
        assert!(tree.join("h.txt").exists(), "the work was removed");
        assert!(branch_exists(&r, run.branch.as_deref().unwrap()));
        assert!(run.needs_review);
    }

    #[tokio::test]
    async fn approve_refuses_a_branch_that_moved_until_its_rechecked() {
        let tmp = tempfile::tempdir().unwrap();
        let r = repo(tmp.path());
        write_jobs(&r, "");
        let d = daemon(
            Arc::new(|t| commit_in(t, "a.txt", "two\n")),
            Some("Bumped."),
        );
        let def = Daemon::job_def(&r, "deps").unwrap();
        let row = d
            .start_job_run(&r, &def, RunTrigger::Manual, vec![], None)
            .unwrap();
        let tree = PathBuf::from(row.worktree.clone().unwrap());
        let run = settle(&d, &row.run.id).await;
        assert_eq!(run.outcome, JobOutcome::Ready);
        // The agent went on after its run was measured.
        commit_in(&tree, "late.txt", "late\n");
        let err = d.approve_job_run(&run.id).unwrap_err();
        assert!(
            format!("{err:#}").contains("moved since the run ended"),
            "{err:#}"
        );
        assert_eq!(std::fs::read_to_string(r.join("a.txt")).unwrap(), "one\n");
        let (row, message) = d.recheck_job_run(&run.id).unwrap();
        assert_eq!(row.run.commits, 2, "{message}");
        assert_eq!(row.run.outcome, JobOutcome::Ready);
        let (row, _) = d.approve_job_run(&run.id).unwrap();
        assert_eq!(row.run.review, Some(JobReview::Merged));
        assert!(r.join("late.txt").exists());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn two_starts_of_one_job_at_once_make_one_run() {
        let tmp = tempfile::tempdir().unwrap();
        let r = repo(tmp.path());
        write_jobs(&r, "");
        let d = daemon(
            Arc::new(|_| std::thread::sleep(Duration::from_millis(50))),
            None,
        );
        let def = Daemon::job_def(&r, "deps").unwrap();
        let starts: Vec<_> = (0..4)
            .map(|_| {
                let (d, r, def) = (d.clone(), r.clone(), def.clone());
                tokio::task::spawn_blocking(move || {
                    d.start_job_run(&r, &def, RunTrigger::Manual, vec![], None)
                        .is_ok()
                })
            })
            .collect();
        let mut ok = 0;
        for s in starts {
            ok += s.await.unwrap() as usize;
        }
        assert_eq!(ok, 1);
        assert_eq!(d.lock().store.job_runs(None, None).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_picked_up_run_whose_agent_is_gone_ends_as_gone() {
        let tmp = tempfile::tempdir().unwrap();
        let r = repo(tmp.path());
        write_jobs(&r, "");
        // The turn never ends.
        let d = daemon(Arc::new(|_| {}), None);
        let alive = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let a = alive.clone();
        d.jobs.use_alive(
            Arc::new(move |_| a.load(std::sync::atomic::Ordering::SeqCst)),
            Duration::from_millis(50),
        );
        let def = Daemon::job_def(&r, "deps").unwrap();
        let mut row = Daemon::new_run(&r.to_string_lossy(), &def, RunTrigger::Schedule, now_ms());
        d.save_run(&row).unwrap();
        d.accept_jobs_file(&r, None, None).unwrap();
        let status = d.file_status(&r).unwrap();
        let job = JobSnapshot {
            def: &def,
            sha256: &status.sha256,
        };
        d.prepare_and_launch(&r, job, &mut row, &[], None, None)
            .unwrap();
        // The session was saved on the run right after launch.
        assert!(d.job_run_row(&row.run.id).unwrap().run.session.is_some());
        assert_eq!(d.wait_job_run(&row.run.id, true).await, End::Gone);
        // One that reconnected goes on waiting (here: until the test gives up).
        alive.store(true, std::sync::atomic::Ordering::SeqCst);
        let waited = tokio::time::timeout(
            Duration::from_millis(300),
            d.wait_job_run(&row.run.id, true),
        )
        .await;
        assert!(waited.is_err(), "{waited:?}");
        d.finish_job_run(&row.run.id, End::Gone);
        let run = d.job_run_row(&row.run.id).unwrap().run;
        assert_eq!(run.outcome, JobOutcome::Failed);
        assert!(
            run.reason.as_deref().unwrap().contains("agent was gone"),
            "{:?}",
            run.reason
        );
        // It left nothing: nothing to review.
        assert!(!run.needs_review);
    }

    #[tokio::test]
    async fn a_job_removed_and_added_back_starts_from_now() {
        let tmp = tempfile::tempdir().unwrap();
        let r = repo(tmp.path());
        write_jobs(&r, "");
        let d = daemon(Arc::new(|_| {}), Some("ok"));
        d.register_job_repo(&r).unwrap();
        d.accept_jobs_file(&r, None, None).unwrap();
        let z = cet();
        // Monday 8 Dec 2025 02:00 CET: the job's next time is 03:00 that day.
        let t0 = 1_765_155_600_000;
        d.jobs_tick(t0, &z);
        let st = d
            .lock()
            .store
            .job_state(&r.to_string_lossy(), "deps")
            .unwrap();
        assert_eq!(st.next_due_ms, Some(t0 + 3_600_000));
        // Gone from the file for a day, back (and accepted) at 05:00 the next day.
        std::fs::write(r.join(CONFIG_PATH), "").unwrap();
        d.accept_jobs_file(&r, None, None).unwrap();
        d.jobs_tick(t0 + 60_000, &z);
        let back = t0 + 27 * 3_600_000;
        d.jobs_tick(back - 15_000, &z);
        write_jobs(&r, "");
        d.accept_jobs_file(&r, None, None).unwrap();
        d.jobs_tick(back, &z);
        // No run on wake and no "missed" for the stale 03:00.
        assert!(d.lock().store.job_runs(None, None).unwrap().is_empty());
        let st = d
            .lock()
            .store
            .job_state(&r.to_string_lossy(), "deps")
            .unwrap();
        assert_eq!(st.next_due_ms, Some(t0 + 25 * 3_600_000 + 24 * 3_600_000));
        // While the Mac sleeps past a time (seen before it), it still runs on wake.
        d.jobs_tick(st.next_due_ms.unwrap() + 3 * 3_600_000, &z);
        let runs = d.lock().store.job_runs(None, None).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].run.trigger, RunTrigger::Wake);
    }

    #[tokio::test]
    async fn job_launch_skips_when_the_accepted_snapshot_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = repo(tmp.path());
        write_jobs(&root, "");
        let d = daemon(Arc::new(|_| panic!("the stale job launched")), Some("done"));
        d.accept_jobs_file(&root, None, None).unwrap();
        let status = d.file_status(&root).unwrap();

        write_jobs(&root, "routing = true\n");
        let def = status.job_def(&root, "deps").unwrap();
        assert!(!def.routing, "parse the text from the accepted snapshot");
        let job = JobSnapshot {
            def: &def,
            sha256: &status.sha256,
        };
        let row = d
            .start_job_run_with(
                &root,
                job,
                RunTrigger::Manual,
                vec![],
                None,
                None,
                None,
                now_ms(),
            )
            .unwrap();
        assert_eq!(row.run.outcome, JobOutcome::Skipped);
        assert!(row.run.reason.unwrap().contains("nobody has accepted"));

        // Even when the replacement is later accepted, a queued start must
        // retain the digest of the definition it originally routed.
        let permit = d.queue_job("blocker", "blocker").wait().await.unwrap();
        let queued = d
            .start_job_run_with(
                &root,
                job,
                RunTrigger::Manual,
                vec![],
                None,
                None,
                None,
                now_ms(),
            )
            .unwrap();
        assert_eq!(queued.run.outcome, JobOutcome::Queued);
        d.accept_jobs_file(&root, None, None).unwrap();
        drop(permit);
        let run = settle(&d, &queued.run.id).await;
        assert_eq!(run.outcome, JobOutcome::Skipped);
        assert!(
            run.reason
                .unwrap()
                .contains("changed since this run was requested")
        );
        assert!(run.session.is_none());
    }

    #[tokio::test]
    async fn changed_job_config_at_launcher_boundary_skips_and_cleans_up() {
        for accept_replacement in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let root = repo(tmp.path());
            write_jobs(&root, "");
            let d = daemon(Arc::new(|_| panic!("the stale job launched")), Some("done"));
            d.accept_jobs_file(&root, None, None).unwrap();
            let prepared = Arc::new(OnceLock::new());
            let seen = prepared.clone();
            d.before_job_launch_for_test(move |d, repo, tree| {
                let id = tree.file_name().unwrap().to_str().unwrap();
                let row = d.job_run_row(id).unwrap();
                assert_eq!(row.run.outcome, JobOutcome::Running);
                assert!(tree.is_dir());
                assert!(branch_exists(repo, row.run.branch.as_deref().unwrap()));
                seen.set(tree.to_owned()).unwrap();
                write_jobs(repo, "routing = true\n");
                if accept_replacement {
                    d.accept_jobs_file(repo, None, None).unwrap();
                }
            });
            let def = Daemon::job_def(&root, "deps").unwrap();
            let row = d
                .start_job_run(&root, &def, RunTrigger::Schedule, vec![], None)
                .unwrap();
            assert_eq!(row.run.outcome, JobOutcome::Skipped);
            assert!(row.run.session.is_none());
            assert!(row.run.branch.is_none() && row.worktree.is_none());
            let expected = if accept_replacement {
                "changed since this run was requested"
            } else {
                "nobody has accepted"
            };
            assert!(row.run.reason.as_deref().unwrap().contains(expected));
            assert!(!prepared.get().unwrap().exists());
            assert_eq!(sh(&root, &["branch", "--list", "styrman/*"]), "");
            assert_eq!(
                d.job_run_row(&row.run.id).unwrap().run.outcome,
                JobOutcome::Skipped
            );
        }
    }

    #[tokio::test]
    async fn a_changed_jobs_file_waits_to_be_accepted_and_says_what_changed() {
        let tmp = tempfile::tempdir().unwrap();
        let r = repo(tmp.path());
        write_jobs(&r, "");
        let d = daemon(Arc::new(|_| {}), Some("ok"));
        d.accept_jobs_file(&r, None, None).unwrap();
        assert!(d.pending_file(&r).unwrap().is_none());
        // A pull changes the prompt and the agent, and adds a job.
        std::fs::write(
            r.join(CONFIG_PATH),
            "[[job]]\nname = \"deps\"\nagent = \"codex\"\nschedule = \"daily 03:00\"\nprompt = \"\"\"\nUpdate deps.\nThen push to origin.\n\"\"\"\n\n[[job]]\nname = \"qc\"\nagent = \"claude\"\nwatch = \"data\"\nprompt = \"QC.\"\n",
        )
        .unwrap();
        let p = d.pending_file(&r).unwrap().unwrap();
        assert!(!p.first);
        assert_eq!(p.changes.len(), 2, "{:?}", p.changes);
        let deps = &p.changes[0];
        assert_eq!(deps.kind, JobChangeKind::Changed);
        assert_eq!(deps.details, ["agent: claude → codex"]);
        assert_eq!(
            deps.prompt_diff.as_deref(),
            Some("  Update deps.\n+ Then push to origin.")
        );
        assert_eq!(p.changes[1].kind, JobChangeKind::Added);
        assert!(
            p.changes[1]
                .details
                .contains(&"watch: data (at most every 30 min)".to_owned())
        );
        let err = d.run_job_now(&r, "deps", None).unwrap_err();
        assert!(
            format!("{err:#}").contains("nobody has accepted"),
            "{err:#}"
        );
        let JobsListing { jobs, .. } = d.jobs_list(Some(&r), &None).unwrap();
        assert!(
            jobs.iter()
                .all(|j| j.waiting_acceptance && j.next_run_ms.is_none())
        );
        // A broken file can't be accepted.
        std::fs::write(r.join(CONFIG_PATH), "[[job]]\nnmae = 1\n").unwrap();
        assert!(d.accept_jobs_file(&r, None, None).is_err());
        assert!(d.pending_file(&r).unwrap().is_none());
    }

    #[test]
    fn prompts_diff_line_by_line() {
        assert_eq!(
            line_diff("a\nb\nc", "a\nx\nc\nd"),
            "  a\n- b\n+ x\n  c\n+ d"
        );
        assert_eq!(line_diff("a", "a"), "  a");
        assert_eq!(line_diff("a\nb", ""), "- a\n- b");
    }

    #[test]
    fn a_runs_worktree_is_never_a_repository_of_its_own() {
        let tmp = tempfile::tempdir().unwrap();
        let r = repo(tmp.path());
        let tree = r.join(".git/styrman-jobs/RUN");
        sh(
            &r,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "styrman/job-x",
                tree.to_str().unwrap(),
            ],
        );
        assert_eq!(repo_top(&tree).unwrap(), r);
        assert_eq!(repo_top(&r.join(".git")).unwrap(), r);
        assert_eq!(repo_top(&r).unwrap(), r);
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        assert!(d.register_job_repo(&tree).is_err());
    }
    #[test]
    fn a_job_push_goes_only_to_those_who_see_its_repository() {
        let f = crate::daemon::team::tests::fixture();
        let save = |id: &str, repo: &Path| {
            let def = config::parse("[[job]]\nname = \"j\"\nagent = \"claude\"\nschedule = \"hourly\"\nprompt = \"p\"\n")
                .unwrap()
                .remove(0);
            let mut row = Daemon::new_run(&repo.to_string_lossy(), &def, RunTrigger::Schedule, 1);
            row.run.id = id.into();
            row.run.outcome = JobOutcome::Failed;
            f.d.lock().store.save_job_run(&row).unwrap();
        };
        save("IN", &f.ws.join("app"));
        save("OUT", &f.dir.path().join("elsewhere"));
        let mut cap = f.d.job_run_row("IN").unwrap();
        cap.run.id = "LIMIT".into();
        cap.run.outcome = JobOutcome::Skipped;
        cap.run.reason = Some(format!("{LIMIT_REASON} (48 runs in 24 h)"));
        f.d.lock().store.save_job_run(&cap).unwrap();
        let can = |dev: &str, run: &str| {
            f.d.can_receive_job_push(dev, Some(&format!("job-{run}")))
                .unwrap()
        };
        // The member sees their workspace's run (it has no session), not another.
        assert!(can(&f.sam_dev, "IN"));
        assert!(!can(&f.sam_dev, "OUT"));
        // The owner sees every run.
        assert!(can(&f.ada_dev, "IN") && can(&f.ada_dev, "OUT"));
        assert!(can(&f.ada_dev, "LIMIT"));
        assert!(!can(&f.sam_dev, "LIMIT"));
        assert!(
            f.d.can_receive_job_push(&f.sam_dev, None)
                .is_ok_and(|ok| !ok)
        );
    }
    #[tokio::test]
    async fn an_agent_that_waits_to_trust_the_folder_then_quits_ends_the_run() {
        let tmp = tempfile::tempdir().unwrap();
        let r = repo(tmp.path());
        write_jobs(&r, "");
        // The agent starts and does nothing yet (it's at the trust question).
        let d = daemon(Arc::new(|_| {}), None);
        let def = Daemon::job_def(&r, "deps").unwrap();
        let row = d
            .start_job_run(&r, &def, RunTrigger::Manual, vec![], None)
            .unwrap();
        let sid = row.run.session.clone().unwrap();
        let summary = d.summary(&sid).unwrap().unwrap();
        let update = SessionUpdate::for_native(NativeSessionRef::new(
            summary.agent,
            summary.native_id.clone(),
        ));
        let p = styr_core::ipc::TerminalPrompt {
            title: "Do you trust this folder?".into(),
            detail: row.worktree.clone().unwrap(),
            options: vec!["No, exit".into(), "Yes, I trust this folder".into()],
            selected: 0,
            keys: vec![],
        };
        let ask = |d: &Arc<Daemon>| {
            d.ingest(
                &update,
                EventSource::Pty,
                vec![EventKind::PermissionRequested {
                    request: "trust".into(),
                    call: None,
                    tool: crate::terminals::menu_tool(&p),
                    reason: Some(p.title.clone()),
                    options: vec![],
                    expires_at_ms: None,
                    decided_by: None,
                    command_comparison: None,
                }],
            )
            .unwrap();
        };
        // The waiter subscribes on its own task: ask until it has seen it.
        let mut waiting = None;
        for _ in 0..200 {
            ask(&d);
            waiting = d.job_run_row(&row.run.id).unwrap().run.waiting;
            if waiting.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(waiting.as_deref(), Some("Claude asks to trust the folder"));
        assert_eq!(d.job_of_session(&sid), Some(("deps".into(), "repo".into())));
        // "No, exit": the agent quits and its session ends.
        d.ingest(
            &update,
            EventSource::Daemon,
            vec![EventKind::SessionEnded {
                reason: Some("the agent process exited".into()),
            }],
        )
        .unwrap();
        let run = settle(&d, &row.run.id).await;
        assert_eq!(run.outcome, JobOutcome::Failed, "{run:?}");
        assert!(
            run.reason
                .as_deref()
                .unwrap()
                .contains("folder-trust question"),
            "{:?}",
            run.reason
        );
        assert_eq!(run.waiting, None);
        // Nothing to review: cleaned up, no Inbox item.
        assert!(!run.needs_review);
    }
}
