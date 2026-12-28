//! Admission for the daemon's heavy work. A ticket occupies a queue position,
//! and a permit owns that position until the entire run (including checks) ends.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, MutexGuard},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use styr_core::{
    event::now_ms,
    ids::SessionId,
    workload::{
        TurnState, TurnStatus, Workload, WorkloadAction, WorkloadItem, WorkloadKind,
        WorkloadState,
    },
};
use tokio::{sync::watch, time::Instant};

use crate::Daemon;

pub(crate) mod stuck;

const REFRESH: Duration = Duration::from_secs(15);
const GB: f64 = 1_000_000_000.0;

#[derive(Clone, Copy, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Settings {
    load_per_core: f64,
    min_free_gb: f64,
    critical_memory_pressure: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            load_per_core: 1.5,
            min_free_gb: 10.0,
            critical_memory_pressure: 4,
        }
    }
}

impl Settings {
    fn read(path: &Path) -> Result<Self> {
        let contents = match std::fs::read_to_string(path) {
            Ok(contents) => contents,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => return Err(error.into()),
        };
        let settings: Self = toml::from_str(&contents)?;
        ensure!(
            settings.load_per_core.is_finite()
                && settings.load_per_core > 0.0
                && settings.min_free_gb.is_finite()
                && settings.min_free_gb >= 0.0
                && settings.critical_memory_pressure > 0,
            "workload thresholds must be finite and positive (min_free_gb may be zero)"
        );
        Ok(settings)
    }

    fn reason(self, sample: Pressure) -> Option<String> {
        if let Some(load) = sample.load
            && load > self.load_per_core * f64::from(sample.cores.max(1))
        {
            return Some(format!("Mac busy: load {load:.0}"));
        }
        if let Some(free) = sample.free_bytes
            && (free as f64) < self.min_free_gb * GB
        {
            return Some(format!("Disk low: {:.1} GB free", free as f64 / GB));
        }
        if sample
            .memory
            .is_some_and(|level| level >= self.critical_memory_pressure)
        {
            return Some("Memory pressure critical".into());
        }
        None
    }
}

#[derive(Default, Debug, Clone, Copy)]
pub struct Pressure {
    pub load: Option<f64>,
    pub cores: u32,
    pub free_bytes: Option<u64>,
    pub memory: Option<u32>,
}

pub trait Probe: Send + Sync {
    fn pressure(&self) -> Pressure;

    /// CPU seconds used by each root's processes (see the stuck-run watchdog).
    fn group_cpus(&self, roots: &[u32]) -> HashMap<u32, stuck::Usage> {
        stuck::system_group_cpus(roots)
    }
}

pub(crate) struct SystemProbe(pub(crate) PathBuf);

impl Probe for SystemProbe {
    fn pressure(&self) -> Pressure {
        let mut load = 0.0;
        // SAFETY: load points to one writable double.
        let has_load = unsafe { libc::getloadavg(&mut load, 1) } == 1;
        Pressure {
            load: has_load.then_some(load),
            cores: std::thread::available_parallelism().map_or(1, |n| n.get() as u32),
            free_bytes: free_bytes(&self.0),
            memory: memory_pressure(),
        }
    }
}

pub(crate) fn free_bytes(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: path is NUL terminated and stat is writable.
    if unsafe { libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: a successful statvfs initialized the structure.
    let stat = unsafe { stat.assume_init() };
    Some((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
}

#[cfg(target_os = "macos")]
fn memory_pressure() -> Option<u32> {
    let mut level = 0_u32;
    let mut size = std::mem::size_of_val(&level);
    // SAFETY: the name is NUL terminated and the output has size bytes.
    let result = unsafe {
        libc::sysctlbyname(
            c"kern.memorystatus_vm_pressure_level".as_ptr(),
            (&mut level as *mut u32).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    (result == 0 && size == std::mem::size_of_val(&level)).then_some(level)
}

#[cfg(not(target_os = "macos"))]
fn memory_pressure() -> Option<u32> {
    None
}

impl Daemon {
    /// The queue, plus the size of the sessions' build folders.
    pub(crate) fn workload_snapshot(&self) -> Workload {
        Workload {
            build_bytes: self.builds.bytes(),
            ..self.workload.snapshot()
        }
    }
}

struct Waiting {
    item: WorkloadItem,
    /// Another run of the same repository's checks still owns its slot.
    after: Option<String>,
}

struct Running {
    item: WorkloadItem,
    agents: HashSet<SessionId>,
    job_tree: Option<PathBuf>,
    /// The stuck-run watchdog's view of its processes.
    watch: Option<stuck::Watch>,
}

#[derive(Default)]
struct State {
    waiting: VecDeque<Waiting>,
    running: Vec<Running>,
    paused: bool,
    stopped: bool,
    sampling: bool,
    hold: Option<(String, Instant)>,
    /// Set by the machine watchdog while the Mac is strained: nothing new starts.
    machine_hold: Option<String>,
    /// `StartsHeld` guards alive: nothing new starts while there is one.
    starts_held: u32,
    other_heavy: u32,
    settings: Settings,
    probe: Option<Arc<dyn Probe>>,
    /// Finished waits of sessions' work (queued, ended), for Work time estimates.
    waited: VecDeque<(SessionId, i64, i64)>,
    /// Where `waited` is kept across restarts.
    waits_file: Option<PathBuf>,
    /// Quiet hours on this Mac (off unless the owner sets them).
    quiet: Option<QuietWindow>,
    /// Where the quiet hours are kept.
    quiet_file: Option<PathBuf>,
    /// Waiting items the owner told to run now, whatever the hour.
    released: HashSet<String>,
    /// The minute of the day, for tests (none: the Mac's local clock).
    minute_clock: Option<Arc<dyn Fn() -> u32 + Send + Sync>>,
    /// When the stuck-run watchdog last sampled (ms).
    last_watch: Option<i64>,
    /// Runs the owner chose **Keep waiting** for, and the file they are kept in
    /// (a command that outlives a daemon restart stays silenced).
    silenced: HashSet<String>,
    silenced_file: Option<PathBuf>,
}

/// Recheck while an item waits out quiet hours (the window can be edited meanwhile).
const QUIET_RECHECK: Duration = Duration::from_secs(30);

/// A daily window in local time, as minutes since midnight; it may cross midnight.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct QuietWindow {
    start: u32,
    end: u32,
}

impl QuietWindow {
    /// `22:00-08:00`.
    pub(crate) fn parse(text: &str) -> Result<Self> {
        let clock = |part: &str| -> Result<u32> {
            let (h, m) = part.trim().split_once(':').context("times look like 22:00")?;
            let (h, m): (u32, u32) = (h.trim().parse()?, m.trim().parse()?);
            ensure!(h < 24 && m < 60, "{part} is not a time of day");
            Ok(h * 60 + m)
        };
        let (from, to) = text
            .split_once('-')
            .context("quiet hours look like 22:00-08:00 (or `off`)")?;
        let (start, end) = (clock(from)?, clock(to)?);
        ensure!(start != end, "quiet hours need a start and an end that differ");
        Ok(Self { start, end })
    }

    pub(crate) fn contains(self, minute: u32) -> bool {
        if self.start < self.end {
            (self.start..self.end).contains(&minute)
        } else {
            minute >= self.start || minute < self.end
        }
    }

    fn end_label(self) -> String {
        format!("{:02}:{:02}", self.end / 60, self.end % 60)
    }

    fn label(self) -> String {
        format!(
            "{:02}:{:02}-{}",
            self.start / 60,
            self.start % 60,
            self.end_label()
        )
    }
}

/// Minutes since local midnight at `ms`.
fn local_minute(ms: i64) -> u32 {
    let secs = (ms / 1000) as libc::time_t;
    // SAFETY: tm is plain data that localtime_r fills in.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers are valid for the call.
    if unsafe { libc::localtime_r(&secs, &mut tm) }.is_null() {
        return 0;
    }
    (tm.tm_hour as u32) * 60 + tm.tm_min as u32
}

impl State {
    fn minute(&self, ms: i64) -> u32 {
        self.minute_clock
            .as_ref()
            .map_or_else(|| local_minute(ms), |clock| clock())
    }

    /// The window, when quiet hours are on at `ms`.
    fn quiet_at(&self, ms: i64) -> Option<QuietWindow> {
        self.quiet.filter(|window| window.contains(self.minute(ms)))
    }

    /// Whether this waiting item is held by quiet hours right now.
    fn quiet_holds(&self, id: &str) -> bool {
        self.quiet_at(now_ms()).is_some() && !self.released.contains(id)
    }

    fn quiet_reason(&self, id: &str) -> Option<String> {
        let window = self.quiet_at(now_ms()).filter(|_| self.quiet_holds(id))?;
        Some(format!("Quiet hours until {}", window.end_label()))
    }
}

/// Waits remembered.
const WAITED_KEPT: usize = 500;

fn waited(state: &mut State, item: &WorkloadItem, now: i64) {
    let Some(session) = &item.session else { return };
    state
        .waited
        .push_back((session.clone(), item.queued_at, now));
    if state.waited.len() > WAITED_KEPT {
        state.waited.pop_front();
    }
    if let Some(file) = &state.waits_file {
        let line = format!("{}\t{}\t{now}\n", session.as_str(), item.queued_at);
        let appended = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(file)
            .and_then(|mut f| std::io::Write::write_all(&mut f, line.as_bytes()));
        if let Err(error) = appended {
            tracing::warn!(%error, "couldn't keep a build queue wait");
        }
    }
}

/// The newest saved waits, with the file cut down to them.
fn saved_waits(file: &Path) -> VecDeque<(SessionId, i64, i64)> {
    let text = std::fs::read_to_string(file).unwrap_or_default();
    let lines: Vec<_> = text.lines().collect();
    let kept = &lines[lines.len().saturating_sub(WAITED_KEPT)..];
    if kept.len() < lines.len() {
        let _ = std::fs::write(file, format!("{}\n", kept.join("\n")));
    }
    kept.iter()
        .filter_map(|line| {
            let mut parts = line.split('\t');
            let session = SessionId::from(parts.next()?);
            let from = parts.next()?.parse().ok()?;
            Some((session, from, parts.next()?.parse().ok()?))
        })
        .collect()
}

#[derive(Default)]
pub(crate) struct Gate {
    state: Mutex<State>,
    changed: Condvar,
    revision: watch::Sender<()>,
    /// Places held for `styr turn` callers. Lock order: never take `state` first.
    turns: Mutex<HashMap<String, Lease>>,
    /// Serializes changes to the quiet hours file (never held with `state`).
    quiet_io: Mutex<()>,
}

/// A `styr turn` caller's place: waiting in the queue, or running with its permit.
struct Lease {
    permit: Option<Permit>,
    task: Option<tokio::task::JoinHandle<()>>,
    /// The `styr turn` process that joined. Only it may poll or leave this place.
    pid: Option<u32>,
    /// The command it runs: the place outlives a killed wrapper while this lives.
    child: Option<u32>,
    token: Option<String>,
    /// The owner canceled it while it waited; reported once, then dropped.
    canceled: bool,
    seen: std::time::Instant,
}

/// The answer to a `styr turn` in quiet hours. `Canceled` so that an older CLI, which
/// doesn't know `quiet_until`, stops at once instead of polling a place that isn't there.
fn quiet_turn(id: String, until: String) -> TurnStatus {
    TurnStatus {
        id,
        state: TurnState::Canceled,
        ahead: 0,
        waiting_on: None,
        held: Some(format!("held until {until} (quiet hours), run it again then")),
        queued_ms: 0,
        quiet_until: Some(until),
    }
}

/// A waiting caller that stopped asking this long ago is gone.
const TURN_IDLE: Duration = Duration::from_secs(90);
/// Longest one `Poll` waits before answering.
const TURN_POLL: Duration = Duration::from_secs(8);

fn process_alive(pid: u32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    let found = unsafe { libc::kill(pid as i32, 0) } == 0;
    found || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

impl Gate {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn wake(&self) {
        self.changed.notify_all();
        self.revision.send_replace(());
    }

    /// Woken on every change of the queue (the recovery file follows it).
    pub(crate) fn changes(&self) -> watch::Receiver<()> {
        self.revision.subscribe()
    }

    pub(crate) fn configure(&self, dir: &Path) {
        let file = dir.join("workload.toml");
        let settings = Settings::read(&file).unwrap_or_else(|error| {
            tracing::warn!(path = %file.display(), %error, "using default workload thresholds");
            Settings::default()
        });
        let waits = dir.join("workload-waits.tsv");
        let waited = saved_waits(&waits);
        let quiet_file = dir.join("quiet-hours");
        let quiet = std::fs::read_to_string(&quiet_file)
            .ok()
            .and_then(|text| QuietWindow::parse(text.trim()).ok());
        let mut state = self.lock();
        state.settings = settings;
        state.waited = waited;
        state.waits_file = Some(waits);
        let silenced = dir.join("workload-silenced.txt");
        state.silenced = stuck::saved_silenced(&silenced);
        state.silenced_file = Some(silenced);
        state.probe = Some(Arc::new(SystemProbe(dir.to_owned())));
        state.quiet = quiet;
        state.quiet_file = Some(quiet_file);
    }

    /// When quiet hours end, if they are on now ("08:00").
    pub(crate) fn quiet_until(&self) -> Option<String> {
        self.quiet_until_at(now_ms())
    }

    /// The same for the moment `ms` (a night planned for later).
    pub(crate) fn quiet_until_at(&self, ms: i64) -> Option<String> {
        self.lock().quiet_at(ms).map(QuietWindow::end_label)
    }

    /// `styr config quiet-hours [22:00-08:00|off]`: set (or just read) this Mac's
    /// quiet hours. Returns what to tell the owner.
    pub(crate) fn quiet_config(&self, set: Option<&str>) -> Result<String> {
        // One change at a time; the disk is touched without holding the queue's lock.
        let _change = self.quiet_io.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(text) = set {
            let text = text.trim();
            let window = if matches!(text.to_ascii_lowercase().as_str(), "off" | "none" | "") {
                None
            } else {
                Some(QuietWindow::parse(text)?)
            };
            let file = self.lock().quiet_file.clone();
            if let Some(file) = file {
                match window {
                    Some(window) => {
                        let tmp = file.with_extension("tmp");
                        std::fs::write(&tmp, format!("{}\n", window.label()))?;
                        std::fs::rename(&tmp, &file)?;
                    }
                    None => match std::fs::remove_file(&file) {
                        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                        _ => {}
                    },
                }
            }
            let mut state = self.lock();
            state.quiet = window;
            state.released.clear();
            drop(state);
            self.wake();
        }
        let state = self.lock();
        Ok(match state.quiet {
            None => "Quiet hours: off".to_owned(),
            Some(window) => match state.quiet_at(now_ms()) {
                Some(_) => format!(
                    "Quiet hours: {} (on now, until {})",
                    window.label(),
                    window.end_label()
                ),
                None => format!("Quiet hours: {}", window.label()),
            },
        })
    }

    pub(crate) fn snapshot(&self) -> Workload {
        let state = self.lock();
        let held = state.paused || state.machine_hold.is_some() || state.hold.is_some();
        let quiet = state.quiet_at(now_ms());
        let quiet_held = state
            .waiting
            .iter()
            .filter(|entry| quiet.is_some() && state.quiet_holds(&entry.item.id))
            .count() as u32;
        let running = state.running.iter().map(|run| run.item.clone());
        let waiting = state.waiting.iter().map(|entry| {
            let mut item = entry.item.clone();
            if held || (quiet.is_some() && state.quiet_holds(&item.id)) {
                item.state = WorkloadState::Held;
            }
            item
        });
        Workload {
            items: running.chain(waiting).collect(),
            paused: state.paused,
            auto_hold: hold_reason(&state).or_else(|| {
                quiet
                    .filter(|_| quiet_held > 0)
                    .map(|w| format!("Quiet hours until {}", w.end_label()))
            }),
            other_heavy: state.other_heavy,
            build_bytes: None,
            quiet_until: quiet.map(QuietWindow::end_label),
            quiet_held,
        }
    }

    pub(crate) fn apply(&self, action: WorkloadAction) -> Result<()> {
        let mut state = self.lock();
        match action {
            WorkloadAction::Show => return Ok(()),
            WorkloadAction::Stop { id } => {
                drop(state);
                self.stop_run(&id)?;
                return Ok(());
            }
            WorkloadAction::KeepWaiting { id } => {
                drop(state);
                self.keep_waiting(&id)?;
                self.wake();
                return Ok(());
            }
            WorkloadAction::Pause { paused } => state.paused = paused,
            WorkloadAction::MoveFirst { id } => {
                let entry = take_waiting(&mut state, &id)?;
                let predecessor = entry
                    .after
                    .as_ref()
                    .and_then(|id| take_waiting(&mut state, id).ok());
                state.waiting.push_front(entry);
                if let Some(predecessor) = predecessor {
                    state.waiting.push_front(predecessor);
                }
            }
            WorkloadAction::RunNow { id } => {
                let entry = take_waiting(&mut state, &id)?;
                let predecessor = entry
                    .after
                    .as_ref()
                    .and_then(|id| take_waiting(&mut state, id).ok());
                state.released.insert(id);
                if let Some(predecessor) = &predecessor {
                    state.released.insert(predecessor.item.id.clone());
                }
                state.waiting.push_front(entry);
                if let Some(predecessor) = predecessor {
                    state.waiting.push_front(predecessor);
                }
            }
            WorkloadAction::Cancel { id } => {
                state.released.remove(&id);
                let entry = take_waiting(&mut state, &id)?;
                waited(&mut state, &entry.item, now_ms());
                if state.waiting.is_empty() {
                    state.hold = None;
                }
            }
        }
        self.wake();
        Ok(())
    }

    /// Hold every new start while the Mac is strained (`None` lets them go again).
    /// Running work is never touched.
    pub(crate) fn set_machine_hold(&self, reason: Option<String>) {
        let mut state = self.lock();
        let changed = state.machine_hold.is_some() != reason.is_some();
        state.machine_hold = reason;
        drop(state);
        if changed {
            self.wake();
        }
    }

    /// Nothing new starts until the guard is dropped.
    pub(crate) fn hold_starts(self: &Arc<Self>) -> StartsHeld {
        self.lock().starts_held += 1;
        StartsHeld(self.clone())
    }

    /// What runs now: the program and its subcommand, or `None` where the queue
    /// doesn't know the command (jobs, nights, checks).
    pub(crate) fn running_commands(&self) -> Vec<Option<String>> {
        let state = self.lock();
        let running = state.running.iter();
        running.map(|run| run.item.command.clone()).collect()
    }

    pub(crate) fn is_stopped(&self) -> bool {
        self.lock().stopped
    }

    pub(crate) fn stop(&self) {
        let mut state = self.lock();
        state.stopped = true;
        for entry in std::mem::take(&mut state.waiting) {
            waited(&mut state, &entry.item, now_ms());
        }
        state.hold = None;
        self.wake();
    }

    pub(crate) fn enqueue(
        self: &Arc<Self>,
        id: String,
        kind: WorkloadKind,
        label: String,
        session: Option<SessionId>,
    ) -> Ticket {
        self.enqueue_after(id, kind, label, session, None)
    }

    /// When `session`'s work waited in the queue, including a wait going on now.
    pub(crate) fn waits_of(&self, session: &SessionId, now: i64) -> Vec<(i64, i64)> {
        let state = self.lock();
        let done = state
            .waited
            .iter()
            .filter(|(s, ..)| s == session)
            .map(|(_, from, to)| (*from, *to));
        let going = state
            .waiting
            .iter()
            .filter(|w| w.item.session.as_ref() == Some(session))
            .map(|w| (w.item.queued_at, now));
        done.chain(going).collect()
    }

    pub(crate) fn enqueue_after(
        self: &Arc<Self>,
        id: String,
        kind: WorkloadKind,
        label: String,
        session: Option<SessionId>,
        after: Option<String>,
    ) -> Ticket {
        self.enqueue_item(id, kind, label, session, after, None)
    }

    fn enqueue_item(
        self: &Arc<Self>,
        id: String,
        kind: WorkloadKind,
        label: String,
        session: Option<SessionId>,
        after: Option<String>,
        command: Option<String>,
    ) -> Ticket {
        let mut state = self.lock();
        if !state.stopped {
            state.waiting.push_back(Waiting {
                item: WorkloadItem {
                    id: id.clone(),
                    kind,
                    label,
                    session,
                    queued_at: now_ms(),
                    started_at: None,
                    state: WorkloadState::Waiting,
                    command,
                    stuck_ms: None,
                },
                after,
            });
            self.wake();
        }
        Ticket {
            gate: self.clone(),
            id,
        }
    }

    /// Work picked up after a daemon restart may already have live processes.
    pub(crate) fn restore(
        self: &Arc<Self>,
        id: String,
        kind: WorkloadKind,
        label: String,
        session: Option<SessionId>,
        started_at: i64,
    ) -> Permit {
        let agents = if kind == WorkloadKind::Job {
            session.iter().cloned().collect()
        } else {
            HashSet::new()
        };
        let item = WorkloadItem {
            id: id.clone(),
            kind,
            label,
            session,
            queued_at: started_at,
            started_at: Some(started_at),
            state: WorkloadState::Running,
            command: None,
            stuck_ms: None,
        };
        self.lock().running.push(Running {
            item,
            agents,
            job_tree: None,
            watch: None,
        });
        self.wake();
        Permit {
            gate: self.clone(),
            id,
        }
    }

    pub(crate) fn track_agent(&self, id: &str, session: &SessionId) {
        if let Some(run) = self.lock().running.iter_mut().find(|run| run.item.id == id) {
            run.agents.insert(session.clone());
            if run.item.kind == WorkloadKind::Job || run.item.session.is_none() {
                run.item.session = Some(session.clone());
            }
        }
    }

    pub(crate) fn track_job_tree(&self, id: &str, tree: &Path) {
        if let Some(run) = self.lock().running.iter_mut().find(|run| run.item.id == id) {
            run.job_tree = Some(tree.to_owned());
        }
    }

    pub(crate) fn manages_agent(&self, session: &SessionId, cwd: Option<&Path>) -> bool {
        self.lock().running.iter().any(|run| {
            run.agents.contains(session)
                || run
                    .job_tree
                    .as_ref()
                    .is_some_and(|tree| cwd.is_some_and(|cwd| cwd.starts_with(tree)))
        })
    }

    /// Whether `cwd` is inside a running job's tree: its builds already own a slot.
    fn covers(&self, cwd: &Path) -> bool {
        self.lock()
            .running
            .iter()
            .any(|run| run.job_tree.as_ref().is_some_and(|tree| cwd.starts_with(tree)))
    }

    /// Join the queue for a `styr turn` caller. Needs a tokio runtime.
    pub(crate) fn turn_enter(
        self: &Arc<Self>,
        label: String,
        command: String,
        cwd: Option<&Path>,
        pid: Option<u32>,
        token: Option<String>,
    ) -> TurnStatus {
        // Check and insert under the same lock: a retry can reach IPC while the
        // original join is still running.
        let mut turns = self.turns.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(token) = &token
            && let Some(id) = turns.iter_mut().find_map(|(id, lease)| {
                (lease.token.as_ref() == Some(token) && lease.pid == pid).then(|| {
                    lease.seen = std::time::Instant::now();
                    id.clone()
                })
            })
        {
            drop(turns);
            return self.turn_status(&id).unwrap_or(TurnStatus {
                id,
                state: TurnState::Canceled,
                ahead: 0,
                waiting_on: None,
                held: None,
                queued_ms: 0,
                quiet_until: None,
            });
        }
        let label: String = label.chars().take(80).collect();
        let command = styr_core::workload::safe_command_label(&command);
        let id = ulid::Ulid::generate().to_string().to_lowercase();
        if cwd.is_some_and(|cwd| self.covers(cwd)) {
            return TurnStatus {
                id,
                state: TurnState::Passthrough,
                ahead: 0,
                waiting_on: None,
                held: None,
                queued_ms: 0,
                quiet_until: None,
            };
        }
        // Quiet hours: don't queue, and don't make the caller wait for hours (its own
        // command time limit would kill a silent wait). It runs again in the morning.
        if let Some(until) = self.quiet_until() {
            return quiet_turn(id, until);
        }
        let ticket = self.enqueue_item(
            id.clone(),
            WorkloadKind::Checks,
            label,
            None,
            None,
            Some(command),
        );
        turns.insert(
            id.clone(),
            Lease {
                permit: None,
                task: None,
                pid,
                child: None,
                token,
                canceled: false,
                seen: std::time::Instant::now(),
            },
        );
        let gate = self.clone();
        let task_id = id.clone();
        let task = tokio::spawn(async move {
            let permit = ticket.wait().await;
            let mut turns = gate.turns.lock().unwrap_or_else(|p| p.into_inner());
            let unused = match (permit, turns.get_mut(&task_id)) {
                (Ok(permit), Some(lease)) => {
                    lease.permit = Some(permit);
                    None
                }
                (Ok(permit), None) => Some(permit),
                (Err(_), lease) => {
                    // Remember a cancel until the caller leaves or its lease
                    // expires, so a lost poll reply cannot start canceled work.
                    if let Some(lease) = lease {
                        lease.canceled = true;
                    }
                    None
                }
            };
            drop(turns);
            drop(unused);
            gate.wake();
        });
        if let Some(lease) = turns.get_mut(&id) {
            lease.task = Some(task);
        }
        drop(turns);
        self.turn_status(&id).unwrap_or(TurnStatus {
            id,
            state: TurnState::Queued,
            ahead: 0,
            waiting_on: None,
            held: None,
            queued_ms: 0,
            quiet_until: None,
        })
    }

    /// Where a caller's place stands; `None` when it is gone (left, canceled, reaped).
    pub(crate) fn turn_status(&self, id: &str) -> Option<TurnStatus> {
        let running = {
            let turns = self.turns.lock().unwrap_or_else(|p| p.into_inner());
            let lease = turns.get(id)?;
            if lease.canceled {
                return Some(TurnStatus {
                    id: id.to_owned(),
                    state: TurnState::Canceled,
                    ahead: 0,
                    waiting_on: None,
                    held: None,
                    queued_ms: 0,
                    quiet_until: None,
                });
            }
            lease.permit.is_some()
        };
        let state = self.lock();
        let status = |state_of, ahead, waiting_on, held, since: Option<i64>| TurnStatus {
            id: id.to_owned(),
            state: state_of,
            ahead,
            waiting_on,
            held,
            queued_ms: since.map_or(0, |at| now_ms().saturating_sub(at)),
            quiet_until: None,
        };
        if running {
            let since = state
                .running
                .iter()
                .find(|run| run.item.id == id)
                .map(|run| run.item.queued_at);
            return Some(status(TurnState::Running, 0, None, None, since));
        }
        let index = state.waiting.iter().position(|w| w.item.id == id);
        let since = index.map(|i| state.waiting[i].item.queued_at);
        let waiting_on = state.running.first().map(|run| {
            run.item
                .command
                .clone()
                .unwrap_or_else(|| format!("{} {}", run.item.kind.as_str(), run.item.label))
        });
        let held = if state.paused {
            Some("Workload paused".to_owned())
        } else if let Some(reason) = hold_reason(&state) {
            // The machine watchdog's hold, else the load sampler's.
            Some(reason)
        } else {
            state.quiet_reason(id)
        };
        // Between admission and the lease taking its permit the item is already running.
        if index.is_none() && state.running.iter().any(|run| run.item.id == id) {
            return Some(status(TurnState::Queued, 0, None, None, None));
        }
        Some(status(
            TurnState::Queued,
            (state.running.len() + index?) as u32,
            waiting_on,
            held,
            since,
        ))
    }

    /// Wait up to a few seconds for the caller's place, then report it.
    pub(crate) async fn turn_poll(&self, id: &str, pid: Option<u32>) -> Option<TurnStatus> {
        let mut changed = self.revision.subscribe();
        let deadline = Instant::now() + TURN_POLL;
        loop {
            {
                let mut turns = self.turns.lock().unwrap_or_else(|p| p.into_inner());
                let lease = turns.get_mut(id).filter(|l| l.pid == pid)?;
                lease.seen = std::time::Instant::now();
            }
            // The hours began while it waited: tell it now, don't let it poll all night.
            let quiet = {
                let state = self.lock();
                let waiting = state.waiting.iter().any(|w| w.item.id == id);
                let window = state.quiet_at(now_ms());
                window
                    .filter(|_| waiting && state.quiet_holds(id))
                    .map(QuietWindow::end_label)
            };
            if let Some(until) = quiet {
                self.turn_release(id);
                return Some(quiet_turn(id.to_owned(), until));
            }
            let status = self.turn_status(id)?;
            if status.state != TurnState::Queued || Instant::now() >= deadline {
                return Some(status);
            }
            tokio::select! {
                _ = changed.changed() => {},
                _ = tokio::time::sleep_until(deadline) => {},
            }
        }
    }

    /// Free a caller's place (its command ended, or it gave up). Only the process
    /// that joined may; anyone else sees the same answer as for an unknown place.
    pub(crate) fn turn_leave(&self, id: &str, pid: Option<u32>) -> bool {
        let owned = self
            .turns
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(id)
            .is_some_and(|lease| lease.pid == pid);
        owned && self.turn_release(id)
    }

    /// The command runs as `child`: keep the place while it lives, and take the
    /// place back if the daemon restarted meanwhile. Heartbeat: sent repeatedly.
    pub(crate) fn turn_started(
        self: &Arc<Self>,
        id: &str,
        pid: Option<u32>,
        child: u32,
        label: String,
        command: String,
    ) -> bool {
        {
            let mut turns = self.turns.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(lease) = turns.get_mut(id) {
                if lease.pid != pid || lease.permit.is_none() {
                    return false;
                }
                lease.child = Some(child);
                lease.seen = std::time::Instant::now();
                drop(turns);
                self.track_turn_child(id, pid, child, &command);
                return true;
            }
        }
        // Unknown place: the daemon restarted while the command kept running.
        let label: String = label.chars().take(80).collect();
        let command = styr_core::workload::safe_command_label(&command);
        let permit = self.restore(id.to_owned(), WorkloadKind::Checks, label, None, now_ms());
        if let Some(run) = self.lock().running.iter_mut().find(|r| r.item.id == id) {
            run.item.command = Some(command.clone());
        }
        self.track_turn_child(id, pid, child, &command);
        self.turns.lock().unwrap_or_else(|p| p.into_inner()).insert(
            id.to_owned(),
            Lease {
                permit: Some(permit),
                task: None,
                pid,
                child: Some(child),
                token: None,
                canceled: false,
                seen: std::time::Instant::now(),
            },
        );
        true
    }

    fn turn_release(&self, id: &str) -> bool {
        let lease = self
            .turns
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(id);
        let found = lease.is_some();
        if let Some(task) = lease.as_ref().and_then(|l| l.task.as_ref()) {
            task.abort();
        }
        // Dropping the lease frees the permit or, if it still waits, cancels the ticket.
        drop(lease);
        self.wake();
        found
    }

    /// Free places whose caller died, or stopped asking while still queued.
    fn reap_turns(&self) {
        let gone: Vec<String> = {
            let turns = self.turns.lock().unwrap_or_else(|p| p.into_inner());
            turns
                .iter()
                .filter(|(_, lease)| {
                    (lease.pid.is_some_and(|pid| !process_alive(pid))
                        && !lease.child.is_some_and(process_alive))
                        || (lease.permit.is_none() && lease.seen.elapsed() > TURN_IDLE)
                })
                .map(|(id, _)| id.clone())
                .collect()
        };
        for id in gone {
            tracing::info!(turn = %id, "freeing the place of a styr turn caller that is gone");
            self.turn_release(&id);
        }
    }

    fn refresh_processes(&self, daemon: &Daemon) {
        self.reap_turns();
        let sessions: HashSet<_> = self
            .lock()
            .running
            .iter()
            .flat_map(|run| run.agents.clone())
            .collect();
        let mut roots = HashSet::from([std::process::id()]);
        for session in sessions {
            if let Some(pid) = daemon.workload_agent_pid(&session) {
                roots.insert(pid);
            }
        }
        if let Some(count) = other_processes(&roots) {
            self.lock().other_heavy = count;
        }
    }
}

fn take_waiting(state: &mut State, id: &str) -> Result<Waiting> {
    let index = state.waiting.iter().position(|entry| entry.item.id == id);
    index
        .and_then(|i| state.waiting.remove(i))
        .context("That workload item is no longer waiting.")
}

fn other_processes(roots: &HashSet<u32>) -> Option<u32> {
    let output = std::process::Command::new("/bin/ps")
        .args(["-ax", "-o", "pid=,ppid=,comm="])
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| count_other(&String::from_utf8_lossy(&output.stdout), roots))
}

fn count_other(listing: &str, roots: &HashSet<u32>) -> u32 {
    let mut parents = HashMap::new();
    let mut heavy = Vec::new();
    for line in listing.lines() {
        let mut parts = line.trim_start().splitn(2, char::is_whitespace);
        let Some(pid) = parts.next().and_then(|p| p.parse::<u32>().ok()) else {
            continue;
        };
        let Some(rest) = parts.next() else { continue };
        let mut parts = rest.trim_start().splitn(2, char::is_whitespace);
        let Some(parent) = parts.next().and_then(|p| p.parse::<u32>().ok()) else {
            continue;
        };
        let command = parts.next().unwrap_or_default().trim();
        parents.insert(pid, parent);
        if matches!(
            command.rsplit('/').next(),
            Some("cargo" | "rustc" | "xcodebuild" | "swift-frontend")
        ) {
            heavy.push(pid);
        }
    }
    heavy
        .into_iter()
        .filter(|pid| {
            let mut current = *pid;
            for _ in 0..parents.len() {
                if roots.contains(&current) {
                    return false;
                }
                let Some(&parent) = parents.get(&current) else {
                    break;
                };
                if parent == current || parent == 0 {
                    break;
                }
                current = parent;
            }
            true
        })
        .count() as u32
}

pub(crate) async fn refresh(daemon: Arc<Daemon>, mut stop: watch::Receiver<bool>) {
    let mut tick = tokio::time::interval(REFRESH);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = stop.wait_for(|v| *v) => return,
            _ = tick.tick() => {}
        }
        let d = daemon.clone();
        let _ = tokio::task::spawn_blocking(move || d.workload.refresh_processes(&d)).await;
        stuck::watch(daemon.clone()).await;
    }
}

pub(crate) struct Ticket {
    gate: Arc<Gate>,
    id: String,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub(crate) enum WaitError {
    #[error("Workload item canceled before it started.")]
    Canceled,
    #[error("Daemon shut down before the workload item started.")]
    Shutdown,
}

enum Admission {
    Waiting(Option<Instant>),
    Sample(Sample),
    Running(Permit),
}

/// Owns the sole in-flight probe, even if its async waiter goes away.
struct Sample {
    gate: Arc<Gate>,
    id: String,
    probe: Arc<dyn Probe>,
}

impl Sample {
    fn run(self) -> Result<Option<Permit>> {
        let pressure = self.probe.pressure();
        let mut state = self.gate.lock();
        check_waiting(&state, &self.id)?;
        if !is_next(&state, &self.id) {
            return Ok(None);
        }
        state.hold = state
            .settings
            .reason(pressure)
            .map(|reason| (reason, Instant::now() + REFRESH));
        if state.hold.is_some() {
            return Ok(None);
        }
        // The probe took a moment: the hours may have begun meanwhile.
        if state.quiet_holds(&self.id) {
            return Ok(None);
        }
        Ok(Some(start(&self.gate, &mut state, &self.id)))
    }
}

impl Drop for Sample {
    fn drop(&mut self) {
        self.gate.lock().sampling = false;
        self.gate.wake();
    }
}

fn check_waiting(state: &State, id: &str) -> Result<()> {
    if state.stopped {
        return Err(WaitError::Shutdown.into());
    }
    if !state.waiting.iter().any(|entry| entry.item.id == id) {
        return Err(WaitError::Canceled.into());
    }
    Ok(())
}

/// The item that may start next: the first one quiet hours don't hold (so a Run now
/// item isn't stuck behind a held one), else the front (which then waits, timed).
fn head(state: &State) -> Option<&Waiting> {
    state
        .waiting
        .iter()
        .find(|entry| !state.quiet_holds(&entry.item.id))
        .or_else(|| state.waiting.front())
}

/// See `Gate::hold_starts`.
pub(crate) struct StartsHeld(Arc<Gate>);

impl Drop for StartsHeld {
    fn drop(&mut self) {
        self.0.lock().starts_held -= 1;
        self.0.wake();
    }
}

/// Why nothing new starts, apart from a pause.
fn hold_reason(state: &State) -> Option<String> {
    state
        .machine_hold
        .clone()
        .or_else(|| state.hold.as_ref().map(|(reason, _)| reason.clone()))
}

fn is_next(state: &State, id: &str) -> bool {
    !state.paused
        && state.machine_hold.is_none()
        && state.starts_held == 0
        && state.running.is_empty()
        && head(state).is_some_and(|entry| entry.item.id == id)
}

fn start(gate: &Arc<Gate>, state: &mut State, id: &str) -> Permit {
    let index = state
        .waiting
        .iter()
        .position(|entry| entry.item.id == id)
        .expect("checked queue head");
    let mut item = state.waiting.remove(index).expect("found above").item;
    let id = item.id.clone();
    state.released.remove(&id);
    let now = now_ms();
    item.started_at = Some(now);
    waited(state, &item, now);
    item.state = WorkloadState::Running;
    state.running.push(Running {
        item,
        agents: HashSet::new(),
        job_tree: None,
        watch: None,
    });
    gate.wake();
    Permit {
        gate: gate.clone(),
        id,
    }
}

impl Ticket {
    fn step(&self, state: &mut State) -> Result<Admission> {
        check_waiting(state, &self.id)?;
        if !is_next(state, &self.id) || state.sampling {
            return Ok(Admission::Waiting(None));
        }
        if state.quiet_holds(&self.id) {
            return Ok(Admission::Waiting(Some(Instant::now() + QUIET_RECHECK)));
        }
        if let Some((_, until)) = state.hold
            && until > Instant::now()
        {
            return Ok(Admission::Waiting(Some(until)));
        }
        if let Some(probe) = state.probe.clone() {
            state.sampling = true;
            return Ok(Admission::Sample(Sample {
                gate: self.gate.clone(),
                id: self.id.clone(),
                probe,
            }));
        }
        state.hold = None;
        Ok(Admission::Running(start(&self.gate, state, &self.id)))
    }

    /// Keep a coalesced check's place while updating the turn it will report to.
    pub(crate) fn update_session(&self, session: Option<SessionId>) -> bool {
        let mut state = self.gate.lock();
        let Some(entry) = state
            .waiting
            .iter_mut()
            .find(|entry| entry.item.id == self.id)
        else {
            return false;
        };
        entry.item.session = session;
        true
    }

    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    pub(crate) fn try_start(&self) -> Result<Option<Permit>> {
        let admission = self.step(&mut self.gate.lock())?;
        match admission {
            Admission::Running(permit) => Ok(Some(permit)),
            Admission::Sample(sample) => sample.run(),
            Admission::Waiting(_) => Ok(None),
        }
    }

    pub(crate) fn blocking_wait(self) -> Result<Permit> {
        loop {
            let mut state = self.gate.lock();
            match self.step(&mut state)? {
                Admission::Running(permit) => return Ok(permit),
                Admission::Sample(sample) => {
                    drop(state);
                    if let Some(permit) = sample.run()? {
                        return Ok(permit);
                    }
                }
                Admission::Waiting(Some(until)) => {
                    let duration = until.saturating_duration_since(Instant::now());
                    drop(self.gate.changed.wait_timeout(state, duration));
                }
                Admission::Waiting(None) => drop(self.gate.changed.wait(state)),
            }
        }
    }

    pub(crate) async fn wait(self) -> Result<Permit> {
        let mut changed = self.gate.revision.subscribe();
        loop {
            let admission = self.step(&mut self.gate.lock())?;
            match admission {
                Admission::Running(permit) => return Ok(permit),
                Admission::Sample(sample) => {
                    if let Some(permit) =
                        tokio::task::spawn_blocking(move || sample.run()).await??
                    {
                        return Ok(permit);
                    }
                }
                Admission::Waiting(Some(until)) => {
                    tokio::select! {
                        _ = changed.changed() => {},
                        _ = tokio::time::sleep_until(until) => {},
                    }
                }
                Admission::Waiting(None) => {
                    let _ = changed.changed().await;
                }
            }
        }
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        // Also removes a queued item if its caller stops waiting (e.g. a night deadline).
        let _ = self.gate.apply(WorkloadAction::Cancel {
            id: self.id.clone(),
        });
    }
}

pub(crate) struct Permit {
    gate: Arc<Gate>,
    id: String,
}

impl Drop for Permit {
    fn drop(&mut self) {
        self.gate
            .lock()
            .running
            .retain(|run| run.item.id != self.id);
        self.gate.wake();
    }
}

#[cfg(any(test, feature = "testkit"))]
impl Daemon {
    /// Pin the minute of the day (local) that quiet hours are checked against.
    pub fn set_quiet_clock(&self, minute: u32) {
        self.workload.lock().minute_clock = Some(Arc::new(move || minute));
        self.workload.wake();
    }

    /// Override pressure without reading the host from a test.
    pub fn set_workload_probe(&self, probe: Arc<dyn Probe>) {
        let mut state = self.workload.lock();
        state.probe = Some(probe);
        state.hold = None;
        self.workload.wake();
    }
}

#[cfg(test)]
impl Gate {
    pub(crate) async fn wait_for_waiting(&self, kind: WorkloadKind) -> String {
        tokio::time::timeout(Duration::from_secs(8), async {
            let mut changed = self.revision.subscribe();
            loop {
                if let Some(item) = self
                    .snapshot()
                    .items
                    .into_iter()
                    .find(|item| item.kind == kind && item.state != WorkloadState::Running)
                {
                    return item.id;
                }
                let _ = changed.changed().await;
            }
        })
        .await
        .expect("workload item did not queue")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU8, Ordering};
    use styr_core::workload::WorkloadState;

    #[derive(Default)]
    struct ChangingPressure {
        level: AtomicU8,
        samples: AtomicU8,
    }

    impl Probe for ChangingPressure {
        fn pressure(&self) -> Pressure {
            self.samples.fetch_add(1, Ordering::SeqCst);
            match self.level.load(Ordering::SeqCst) {
                1 => Pressure {
                    load: Some(96.0),
                    cores: 12,
                    ..Default::default()
                },
                2 => Pressure {
                    free_bytes: Some(8_000_000_000),
                    ..Default::default()
                },
                3 => Pressure {
                    memory: Some(4),
                    ..Default::default()
                },
                _ => Pressure::default(),
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn workload_rechecks_load_disk_and_memory_without_stopping_a_run() {
        let daemon = Daemon::open(crate::store::Store::open_in_memory().unwrap(), vec![]).unwrap();
        let probe = Arc::new(ChangingPressure::default());
        daemon.set_workload_probe(probe.clone());
        let gate = &daemon.workload;
        let running = gate
            .enqueue("checks".into(), WorkloadKind::Checks, "Repo".into(), None)
            .wait()
            .await
            .unwrap();

        probe.level.store(1, Ordering::SeqCst);
        let waiting = gate.enqueue("night".into(), WorkloadKind::Night, "Compare".into(), None);
        assert!(waiting.try_start().unwrap().is_none());
        assert_eq!(probe.samples.load(Ordering::SeqCst), 1);
        assert_eq!(gate.snapshot().items[0].state, WorkloadState::Running);
        assert!(
            gate.apply(WorkloadAction::Cancel {
                id: "checks".into()
            })
            .is_err()
        );

        drop(running);
        assert!(waiting.try_start().unwrap().is_none());
        assert_eq!(
            gate.snapshot().auto_hold.as_deref(),
            Some("Mac busy: load 96")
        );
        assert_eq!(gate.snapshot().items[0].state, WorkloadState::Held);
        let waiter = tokio::spawn(waiting.wait());
        tokio::task::yield_now().await;

        probe.level.store(2, Ordering::SeqCst);
        tokio::time::advance(Duration::from_secs(14)).await;
        assert_eq!(probe.samples.load(Ordering::SeqCst), 2);
        tokio::time::advance(Duration::from_secs(1)).await;
        wait_for_hold(gate, "Disk low: 8.0 GB free").await;
        assert!(!waiter.is_finished());

        probe.level.store(3, Ordering::SeqCst);
        tokio::time::advance(REFRESH).await;
        wait_for_hold(gate, "Memory pressure critical").await;

        probe.level.store(0, Ordering::SeqCst);
        tokio::time::advance(REFRESH).await;
        let permit = waiter.await.unwrap().unwrap();
        assert_eq!(gate.snapshot().items[0].state, WorkloadState::Running);
        assert_eq!(gate.snapshot().auto_hold, None);
        drop(permit);
        assert!(gate.snapshot().items.is_empty());
    }

    async fn wait_for_hold(gate: &Gate, reason: &str) {
        let mut changed = gate.revision.subscribe();
        tokio::time::timeout(Duration::from_secs(3), async {
            while gate.snapshot().auto_hold.as_deref() != Some(reason) {
                changed.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn workload_slow_probe_allows_pause_and_reorder() {
        struct SlowProbe {
            enter: Mutex<Option<tokio::sync::oneshot::Sender<std::thread::ThreadId>>>,
            resume: Mutex<std::sync::mpsc::Receiver<()>>,
        }

        impl Probe for SlowProbe {
            fn pressure(&self) -> Pressure {
                if let Some(enter) = self.enter.lock().unwrap().take() {
                    let _ = enter.send(std::thread::current().id());
                    self.resume
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(5))
                        .unwrap();
                }
                Pressure::default()
            }
        }

        let (entered_tx, entered) = tokio::sync::oneshot::channel();
        let (resume, resume_rx) = std::sync::mpsc::channel();
        let daemon = Daemon::open(crate::store::Store::open_in_memory().unwrap(), vec![]).unwrap();
        daemon.set_workload_probe(Arc::new(SlowProbe {
            enter: Mutex::new(Some(entered_tx)),
            resume: Mutex::new(resume_rx),
        }));
        let gate = &daemon.workload;
        let first = tokio::spawn(
            gate.enqueue("first".into(), WorkloadKind::Checks, "First".into(), None)
                .wait(),
        );
        let probe_thread = tokio::time::timeout(Duration::from_secs(5), entered)
            .await
            .unwrap()
            .unwrap();
        assert_ne!(probe_thread, std::thread::current().id());
        gate.apply(WorkloadAction::Pause { paused: true }).unwrap();
        let second = tokio::spawn(
            gate.enqueue("second".into(), WorkloadKind::Job, "Second".into(), None)
                .wait(),
        );
        gate.apply(WorkloadAction::MoveFirst {
            id: "second".into(),
        })
        .unwrap();
        assert_eq!(gate.snapshot().items[0].id, "second");
        assert!(
            gate.snapshot()
                .items
                .iter()
                .all(|item| item.state == WorkloadState::Held)
        );

        let mut changed = gate.revision.subscribe();
        resume.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while gate.lock().sampling {
                changed.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        assert!(!first.is_finished() && !second.is_finished());
        gate.apply(WorkloadAction::Pause { paused: false }).unwrap();
        let permit = tokio::time::timeout(Duration::from_secs(5), second)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(gate.snapshot().items[0].id, "second");
        assert!(!first.is_finished());
        drop(permit);
        tokio::time::timeout(Duration::from_secs(5), first)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    #[test]
    fn workload_process_count_excludes_daemon_and_managed_agent_descendants() {
        let ps = "\
10 1 /tmp/styrd\n\
  11  10 /bin/sh\n\
  12  11 /bin/cargo\n\
  13  12 /bin/rustc\n\
  17  1 /path with spaces/claude\n\
  18  17 /Developer Tools/xcodebuild\n\
  22  1 /bin/sh\n\
  23  22 /bin/cargo\n\
  24  23 /bin/rustc\n\
  25  22 /Developer Tools/swift-frontend\n\
  26  22 /tmp/cargo-watch\n";
        assert_eq!(count_other(ps, &HashSet::from([10, 17])), 3);
    }

    fn gate() -> Arc<Gate> {
        Arc::new(Gate::default())
    }

    async fn running(gate: &Arc<Gate>, id: &str) -> bool {
        gate.turn_poll(id, owner(gate, id)).await.unwrap().state == TurnState::Running
    }

    fn owner(gate: &Gate, id: &str) -> Option<u32> {
        gate.turns.lock().unwrap().get(id).and_then(|l| l.pid)
    }

    #[tokio::test(start_paused = true)]
    async fn turns_take_their_places_in_order_and_free_them() {
        let gate = gate();
        let a = gate.turn_enter("a".into(), "cargo test".into(), None, None, None);
        let b = gate.turn_enter("b".into(), "xcodebuild".into(), None, None, None);
        assert!(running(&gate, &a.id).await);
        let waiting = gate.turn_poll(&b.id, owner(&gate, &b.id)).await.unwrap();
        assert_eq!(waiting.state, TurnState::Queued);
        assert_eq!(waiting.ahead, 1);
        assert_eq!(waiting.waiting_on.as_deref(), Some("cargo test"));
        let items = gate.snapshot().items;
        assert_eq!(items[1].command.as_deref(), Some("xcodebuild"));
        assert_eq!(items[1].kind, WorkloadKind::Checks);
        assert!(gate.turn_leave(&a.id, owner(&gate, &a.id)));
        assert!(running(&gate, &b.id).await);
        assert!(gate.turn_leave(&b.id, owner(&gate, &b.id)));
        assert!(gate.snapshot().items.is_empty());
        assert!(gate.turn_poll(&b.id, owner(&gate, &b.id)).await.is_none(), "a freed place is gone");
    }

    #[tokio::test(start_paused = true)]
    async fn a_waiting_turn_that_leaves_or_is_canceled_frees_the_queue() {
        let gate = gate();
        let a = gate.turn_enter("a".into(), "a".into(), None, None, None);
        let b = gate.turn_enter("b".into(), "b".into(), None, None, None);
        let c = gate.turn_enter("c".into(), "c".into(), None, None, None);
        assert!(running(&gate, &a.id).await);
        gate.turn_leave(&b.id, owner(&gate, &b.id));
        gate.turn_leave(&a.id, owner(&gate, &a.id));
        assert!(running(&gate, &c.id).await);
        // A caller whose cancel reply was lost must still see it on retry.
        let d = gate.turn_enter("d".into(), "d".into(), None, None, None);
        gate.apply(WorkloadAction::Cancel { id: d.id.clone() }).unwrap();
        tokio::task::yield_now().await;
        let status = gate.turn_poll(&d.id, owner(&gate, &d.id)).await.unwrap();
        assert_eq!(status.state, TurnState::Canceled, "a cancel is terminal, not a lost place");
        assert_eq!(
            status.state,
            TurnState::Canceled,
            "a cancel is terminal, not a lost place"
        );
        assert_eq!(
            gate.turn_poll(&d.id, owner(&gate, &d.id))
                .await
                .unwrap()
                .state,
            TurnState::Canceled
        );
        assert!(gate.turn_leave(&d.id, owner(&gate, &d.id)));
    }

    #[tokio::test(start_paused = true)]
    async fn a_held_place_is_freed_when_its_process_dies() {
        let gate = gate();
        let mut child = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        let a = gate.turn_enter("a".into(), "a".into(), None, Some(pid), None);
        let b = gate.turn_enter("b".into(), "b".into(), None, Some(std::process::id()), None);
        assert!(running(&gate, &a.id).await);
        gate.reap_turns();
        assert!(running(&gate, &b.id).await, "the dead holder's place was freed");
        assert!(gate.turn_status(&a.id).is_none());
        // A live holder keeps its place.
        gate.reap_turns();
        assert!(gate.turn_status(&b.id).is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn a_queued_caller_that_stops_asking_is_dropped() {
        let gate = gate();
        let a = gate.turn_enter("a".into(), "a".into(), None, None, None);
        let b = gate.turn_enter("b".into(), "b".into(), None, None, None);
        assert!(running(&gate, &a.id).await);
        std::thread::sleep(Duration::from_millis(1));
        for lease in gate.turns.lock().unwrap().values_mut() {
            if lease.permit.is_none() {
                lease.seen = std::time::Instant::now() - TURN_IDLE - Duration::from_secs(1);
            }
        }
        gate.reap_turns();
        assert!(gate.turn_status(&b.id).is_none());
        assert!(gate.turn_status(&a.id).is_some(), "a running holder is not idle-reaped");
    }

    #[tokio::test(start_paused = true)]
    async fn work_inside_a_running_job_passes_straight_through() {
        let gate = gate();
        let job = gate.enqueue("job".into(), WorkloadKind::Job, "Index".into(), None);
        let _permit = job.wait().await.unwrap();
        gate.track_job_tree("job", Path::new("/trees/job1"));
        let inside = gate.turn_enter("x".into(), "cargo test".into(), Some(Path::new("/trees/job1/crates")), None, None);
        assert_eq!(inside.state, TurnState::Passthrough);
        assert_eq!(gate.snapshot().items.len(), 1);
        let outside = gate.turn_enter("x".into(), "cargo test".into(), Some(Path::new("/elsewhere")), None, None);
        assert_eq!(outside.state, TurnState::Queued);
    }

    #[tokio::test(start_paused = true)]
    async fn a_paused_queue_says_why_a_turn_waits() {
        let gate = gate();
        gate.apply(WorkloadAction::Pause { paused: true }).unwrap();
        let a = gate.turn_enter("a".into(), "a".into(), None, None, None);
        let status = gate.turn_poll(&a.id, owner(&gate, &a.id)).await.unwrap();
        assert_eq!(status.held.as_deref(), Some("Workload paused"));
        gate.apply(WorkloadAction::Pause { paused: false }).unwrap();
        assert!(running(&gate, &a.id).await);
    }

    #[tokio::test(start_paused = true)]
    async fn only_the_process_that_joined_can_poll_or_leave() {
        let gate = gate();
        let me = std::process::id();
        let a = gate.turn_enter("a".into(), "a".into(), None, Some(me), None);
        assert!(running(&gate, &a.id).await);
        let other = Some(me + 1);
        assert!(gate.turn_poll(&a.id, other).await.is_none());
        assert!(!gate.turn_leave(&a.id, other), "another caller cannot free the slot");
        assert!(!gate.turn_leave(&a.id, None));
        assert!(gate.turn_status(&a.id).is_some());
        assert_eq!(owner(&gate, &a.id), Some(me), "a poll never rebinds the owner");
        assert!(gate.turn_leave(&a.id, Some(me)));
    }

    #[tokio::test(start_paused = true)]
    async fn joining_again_with_the_same_token_returns_the_same_place() {
        let gate = gate();
        let me = Some(std::process::id());
        let a = gate.turn_enter("a".into(), "a".into(), None, me, Some("t1".into()));
        assert!(running(&gate, &a.id).await);
        // The reply that said "running" was lost: the retry must not queue behind itself.
        let again = gate.turn_enter("a".into(), "a".into(), None, me, Some("t1".into()));
        assert_eq!((again.id.as_str(), again.state), (a.id.as_str(), TurnState::Running));
        assert_eq!(gate.snapshot().items.len(), 1);
        let other = gate.turn_enter("b".into(), "b".into(), None, me, Some("t2".into()));
        assert_ne!(other.id, a.id);
    }

    #[tokio::test(start_paused = true)]
    async fn the_place_lasts_while_the_command_runs_and_returns_after_a_restart() {
        let gate = gate();
        let mut wrapper = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        let dead = wrapper.id();
        wrapper.wait().unwrap();
        let a = gate.turn_enter("a".into(), "a".into(), None, Some(dead), None);
        assert!(running(&gate, &a.id).await);
        // The command still runs (this process stands in for it) though the wrapper is gone.
        assert!(gate.turn_started(&a.id, Some(dead), std::process::id(), "a".into(), "a".into()));
        gate.reap_turns();
        assert!(gate.turn_status(&a.id).is_some(), "freed while the build still ran");
        // A fresh daemon (restart) learns of it from the next heartbeat.
        let fresh = Arc::new(Gate::default());
        assert!(fresh.snapshot().items.is_empty());
        let me = Some(std::process::id());
        assert!(fresh.turn_started("old", me, std::process::id(), "app tests".into(), "xcodebuild -scheme X --token abc".into()));
        let items = fresh.snapshot().items;
        assert_eq!((items[0].id.as_str(), items[0].state), ("old", WorkloadState::Running));
        assert_eq!(items[0].command.as_deref(), Some("xcodebuild"));
        let next = fresh.turn_enter("b".into(), "b".into(), None, me, None);
        assert_eq!(next.state, TurnState::Queued, "the restored build still holds the slot");
    }

    #[tokio::test(start_paused = true)]
    async fn raw_arguments_never_reach_the_snapshot() {
        let gate = gate();
        let a = gate.turn_enter("run".into(), "npm publish --token=hunter2 https://u:p@h".into(), None, None, None);
        let snapshot = serde_json::to_string(&gate.snapshot()).unwrap();
        assert!(!snapshot.contains("hunter2") && !snapshot.contains("u:p@h"), "{snapshot}");
        assert!(snapshot.contains("npm publish"));
        gate.turn_leave(&a.id, None);
    }

    fn at(gate: &Gate, hour: u32, minute: u32) {
        let m = hour * 60 + minute;
        gate.lock().minute_clock = Some(Arc::new(move || m));
        gate.wake();
    }

    #[test]
    fn quiet_windows_parse_and_wrap_midnight() {
        let night = QuietWindow::parse("22:00-08:00").unwrap();
        for (h, m, inside) in [(22, 0, true), (23, 59, true), (0, 0, true), (7, 59, true), (8, 0, false), (12, 0, false), (21, 59, false)] {
            assert_eq!(night.contains(h * 60 + m), inside, "{h}:{m}");
        }
        assert_eq!(night.end_label(), "08:00");
        let day = QuietWindow::parse(" 9:30 - 17:00 ").unwrap();
        assert!(day.contains(10 * 60) && !day.contains(17 * 60) && !day.contains(3 * 60));
        for bad in ["", "22:00", "22:00-22:00", "24:00-08:00", "22:60-08:00", "a-b", "22-08"] {
            assert!(QuietWindow::parse(bad).is_err(), "{bad:?} should not parse");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn quiet_hours_are_off_until_the_owner_sets_them() {
        let gate = gate();
        assert_eq!(gate.quiet_config(None).unwrap(), "Quiet hours: off");
        at(&gate, 3, 0);
        let ticket = gate.enqueue("a".into(), WorkloadKind::Checks, "A".into(), None);
        assert!(ticket.try_start().unwrap().is_some(), "nothing held at 03:00 without a setting");
        let snapshot = gate.snapshot();
        assert_eq!((snapshot.quiet_until, snapshot.quiet_held), (None, 0));
    }

    #[tokio::test(start_paused = true)]
    async fn quiet_hours_hold_waiting_work_until_the_window_ends() {
        let gate = gate();
        gate.quiet_config(Some("22:00-08:00")).unwrap();
        at(&gate, 23, 0);
        let first = gate.enqueue("a".into(), WorkloadKind::Checks, "A".into(), None);
        let _second = gate.enqueue("b".into(), WorkloadKind::Job, "B".into(), None);
        assert!(first.try_start().unwrap().is_none());
        let snapshot = gate.snapshot();
        assert_eq!(snapshot.quiet_until.as_deref(), Some("08:00"));
        assert_eq!(snapshot.quiet_held, 2);
        assert_eq!(snapshot.auto_hold.as_deref(), Some("Quiet hours until 08:00"));
        assert!(snapshot.items.iter().all(|i| i.state == WorkloadState::Held));
        assert!(gate.quiet_config(None).unwrap().contains("on now, until 08:00"));

        // Morning: held work starts, in queue order.
        at(&gate, 8, 0);
        let permit = first.try_start().unwrap().expect("starts after the window");
        assert_eq!(gate.snapshot().quiet_held, 0);
        assert_eq!(gate.snapshot().quiet_until, None);
        drop(permit);
        assert!(gate.snapshot().items.iter().all(|i| i.id == "b"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_waiting_ticket_starts_by_itself_when_the_morning_comes() {
        let gate = gate();
        gate.quiet_config(Some("22:00-08:00")).unwrap();
        at(&gate, 23, 0);
        let waiter = tokio::spawn(
            gate.enqueue("a".into(), WorkloadKind::Checks, "A".into(), None).wait(),
        );
        tokio::time::sleep(Duration::from_secs(120)).await;
        assert!(!waiter.is_finished(), "still held at night");
        // The clock moves without a wake-up: only the timed recheck can notice.
        gate.lock().minute_clock = Some(Arc::new(|| 8 * 60 + 1));
        tokio::time::sleep(QUIET_RECHECK * 2).await;
        assert!(waiter.await.unwrap().is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn run_now_overrides_quiet_hours_for_that_item_only() {
        let gate = gate();
        gate.quiet_config(Some("22:00-08:00")).unwrap();
        at(&gate, 1, 0);
        let first = gate.enqueue("a".into(), WorkloadKind::Checks, "A".into(), None);
        let second = gate.enqueue("b".into(), WorkloadKind::Checks, "B".into(), None);
        gate.apply(WorkloadAction::RunNow { id: "b".into() }).unwrap();
        assert!(gate.apply(WorkloadAction::RunNow { id: "nope".into() }).is_err());
        let held: Vec<_> = gate
            .snapshot()
            .items
            .iter()
            .map(|i| (i.id.clone(), i.state))
            .collect();
        assert_eq!(held[0].0, "b", "moved to the front");
        assert_eq!(held[1], ("a".into(), WorkloadState::Held));
        assert_eq!(gate.snapshot().quiet_held, 1);
        let permit = second.try_start().unwrap().expect("owner said run now");
        assert!(first.try_start().unwrap().is_none(), "the rest stays held");
        drop(permit);
        assert!(first.try_start().unwrap().is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_turn_in_quiet_hours_is_told_at_once_and_queues_nothing() {
        let gate = gate();
        gate.quiet_config(Some("22:00-08:00")).unwrap();
        at(&gate, 23, 30);
        let status = gate.turn_enter("tests".into(), "cargo test".into(), None, None, None);
        assert_eq!(status.quiet_until.as_deref(), Some("08:00"));
        assert_eq!(status.state, TurnState::Canceled, "an older CLI stops at once");
        assert!(status.held.as_deref().unwrap().contains("held until 08:00 (quiet hours), run it again then"));
        assert!(gate.snapshot().items.is_empty(), "nothing queued");
        assert!(gate.turn_status(&status.id).is_none());
        // Inside a running job's tree (already has a slot) it still goes through.
        let tree = std::env::temp_dir().join("quiet-job-tree");
        let permit = gate.restore("job".into(), WorkloadKind::Job, "J".into(), None, now_ms());
        gate.track_job_tree("job", &tree);
        let inside = gate.turn_enter("t".into(), "cargo test".into(), Some(&tree.join("x")), None, None);
        assert_eq!(inside.state, TurnState::Passthrough);
        // Morning: it queues as usual.
        at(&gate, 8, 0);
        drop(permit);
        let morning = gate.turn_enter("tests".into(), "cargo test".into(), None, None, None);
        assert_eq!(morning.quiet_until, None);
        gate.turn_leave(&morning.id, None);
    }

    #[test]
    fn quiet_hours_are_kept_per_mac_across_restarts_and_bad_input_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let first = gate();
        first.configure(dir.path());
        assert_eq!(first.quiet_config(None).unwrap(), "Quiet hours: off");
        first.quiet_config(Some("22:00-08:00")).unwrap();
        assert!(first.quiet_config(Some("late")).is_err());
        assert!(first.quiet_config(None).unwrap().starts_with("Quiet hours: 22:00-08:00"));

        let second = gate();
        second.configure(dir.path());
        assert!(second.quiet_config(None).unwrap().starts_with("Quiet hours: 22:00-08:00"));
        second.quiet_config(Some("off")).unwrap();
        let third = gate();
        third.configure(dir.path());
        assert_eq!(third.quiet_config(None).unwrap(), "Quiet hours: off");
    }

    struct BeginsQuiet(Arc<Gate>);

    impl Probe for BeginsQuiet {
        fn pressure(&self) -> Pressure {
            // The hours begin while the pressure is being measured.
            self.0.lock().minute_clock = Some(Arc::new(|| 22 * 60 + 1));
            Pressure::default()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn hours_that_begin_during_the_pressure_probe_still_hold_the_item() {
        let gate = gate();
        gate.quiet_config(Some("22:00-08:00")).unwrap();
        at(&gate, 21, 59);
        gate.lock().probe = Some(Arc::new(BeginsQuiet(gate.clone())));
        let ticket = gate.enqueue("a".into(), WorkloadKind::Checks, "A".into(), None);
        assert!(ticket.try_start().unwrap().is_none(), "no permit after 22:00");
        assert_eq!(gate.snapshot().quiet_held, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_queued_turn_is_told_when_the_hours_begin() {
        let gate = gate();
        gate.quiet_config(Some("22:00-08:00")).unwrap();
        at(&gate, 21, 59);
        let _busy = gate.restore("busy".into(), WorkloadKind::Job, "J".into(), None, now_ms());
        let status = gate.turn_enter("t".into(), "cargo test".into(), None, Some(1), None);
        assert_eq!(status.state, TurnState::Queued);
        at(&gate, 22, 0);
        let told = gate.turn_poll(&status.id, Some(1)).await.unwrap();
        assert_eq!(told.state, TurnState::Canceled);
        assert_eq!(told.quiet_until.as_deref(), Some("08:00"));
        // The aborted waiter drops its ticket once it is next polled.
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        assert!(gate.snapshot().items.iter().all(|i| i.id == "busy"), "its place is gone");
    }

    #[tokio::test(start_paused = true)]
    async fn run_now_is_not_stuck_behind_a_held_item_moved_ahead_of_it() {
        let gate = gate();
        gate.quiet_config(Some("22:00-08:00")).unwrap();
        at(&gate, 1, 0);
        let first = gate.enqueue("a".into(), WorkloadKind::Checks, "A".into(), None);
        let second = gate.enqueue("b".into(), WorkloadKind::Checks, "B".into(), None);
        gate.apply(WorkloadAction::RunNow { id: "b".into() }).unwrap();
        gate.apply(WorkloadAction::MoveFirst { id: "a".into() }).unwrap();
        assert!(first.try_start().unwrap().is_none());
        assert!(second.try_start().unwrap().is_some());
    }
}
