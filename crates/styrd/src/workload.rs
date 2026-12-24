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
    workload::{Workload, WorkloadAction, WorkloadItem, WorkloadKind, WorkloadState},
};
use tokio::{sync::watch, time::Instant};

use crate::Daemon;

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

#[derive(Default)]
pub struct Pressure {
    pub load: Option<f64>,
    pub cores: u32,
    pub free_bytes: Option<u64>,
    pub memory: Option<u32>,
}

pub trait Probe: Send + Sync {
    fn pressure(&self) -> Pressure;
}

struct SystemProbe(PathBuf);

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
}

#[derive(Default)]
struct State {
    waiting: VecDeque<Waiting>,
    running: Vec<Running>,
    paused: bool,
    stopped: bool,
    sampling: bool,
    hold: Option<(String, Instant)>,
    other_heavy: u32,
    settings: Settings,
    probe: Option<Arc<dyn Probe>>,
    /// Finished waits of sessions' work (queued, ended), for Work time estimates.
    waited: VecDeque<(SessionId, i64, i64)>,
    /// Where `waited` is kept across restarts.
    waits_file: Option<PathBuf>,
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
}

impl Gate {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn wake(&self) {
        self.changed.notify_all();
        self.revision.send_replace(());
    }

    pub(crate) fn configure(&self, dir: &Path) {
        let file = dir.join("workload.toml");
        let settings = Settings::read(&file).unwrap_or_else(|error| {
            tracing::warn!(path = %file.display(), %error, "using default workload thresholds");
            Settings::default()
        });
        let mut state = self.lock();
        state.settings = settings;
        let waits = dir.join("workload-waits.tsv");
        state.waited = saved_waits(&waits);
        state.waits_file = Some(waits);
        state.probe = Some(Arc::new(SystemProbe(dir.to_owned())));
    }

    pub(crate) fn snapshot(&self) -> Workload {
        let state = self.lock();
        let held = state.paused || state.hold.is_some();
        let running = state.running.iter().map(|run| run.item.clone());
        let waiting = state.waiting.iter().map(|entry| {
            let mut item = entry.item.clone();
            if held {
                item.state = WorkloadState::Held;
            }
            item
        });
        Workload {
            items: running.chain(waiting).collect(),
            paused: state.paused,
            auto_hold: state.hold.as_ref().map(|(reason, _)| reason.clone()),
            other_heavy: state.other_heavy,
            build_bytes: None,
        }
    }

    pub(crate) fn apply(&self, action: WorkloadAction) -> Result<()> {
        let mut state = self.lock();
        match action {
            WorkloadAction::Show => return Ok(()),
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
            WorkloadAction::Cancel { id } => {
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
        };
        self.lock().running.push(Running {
            item,
            agents,
            job_tree: None,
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

    fn refresh_processes(&self, daemon: &Daemon) {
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
        Ok(Some(start(&self.gate, &mut state)))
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

fn is_next(state: &State, id: &str) -> bool {
    !state.paused
        && state.running.is_empty()
        && state
            .waiting
            .front()
            .is_some_and(|entry| entry.item.id == id)
}

fn start(gate: &Arc<Gate>, state: &mut State) -> Permit {
    let mut item = state.waiting.pop_front().expect("checked queue head").item;
    let id = item.id.clone();
    let now = now_ms();
    item.started_at = Some(now);
    waited(state, &item, now);
    item.state = WorkloadState::Running;
    state.running.push(Running {
        item,
        agents: HashSet::new(),
        job_tree: None,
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
        Ok(Admission::Running(start(&self.gate, state)))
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
}
