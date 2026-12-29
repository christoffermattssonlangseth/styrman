//! The machine watchdog: keeps an eye on the Mac's load, memory, swap and disk and
//! acts before the phone connection suffers.
//!
//! **Strained**: the workload queue starts nothing new, and agents are told in
//! their next hook to start nothing heavy. **Critical**: the owner also gets one
//! push with the top causes, and the app offers to end idle helpers and shut down
//! idle simulators. By itself it never ends a session, stops a build, shuts down a
//! simulator or deletes a file.
//!
//! Both actions need proof that their target is idle: what isn't recognized as
//! harmless counts as work, and everything is looked up again right before.
//!
//! Samples are system calls and take no lock. What costs more (sessions, `ps`,
//! `simctl`, git, folder sizes) runs apart from them, so it can't delay the hold.
//! Sessions are read over a database connection of the watchdog's own, so a slow
//! query never holds the daemon's lock, and phones only ever read the last result.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use styr_core::{
    SessionStatus,
    adapter::{AgentAdapter, HookDecision, RawHook},
    event::now_ms,
    ids::SessionId,
    machine::{
        BootedSimulator, BuildFolderSize, IdleHelper, MachineEvent, MachineHealth, MachineLevel,
    },
};
use tokio::sync::watch;

use super::Daemon;
use crate::{
    push::Notification,
    store::{SessionRecord, Store},
    workload::{Pressure, Probe, SystemProbe},
};

const SAMPLE: Duration = Duration::from_secs(15);
/// A value that can't be read any more counts as it last was for this long (ms), so
/// a hold neither ends because its cause went unreadable, nor lasts forever for it.
const READING_KEPT: i64 = 10 * 60_000;
/// A simulator is idle once it was seen running nothing for this long (ms) ...
const SIMULATOR_QUIET: i64 = 10 * 60_000;
/// ... without a gap longer than this between two looks.
const LOOK_GAP: i64 = 60_000;
/// Build folders are measured this often, and only while strained (ms).
const FOLDERS_EVERY: i64 = 10 * 60_000;
/// A folder found clean (or not) is asked about again after this (ms).
const CLEAN_KEPT: i64 = 10 * 60_000;
/// Folders asked about in one look: git on a strained Mac is slow.
const CLEAN_PER_LOOK: usize = 10;
/// ... and none any more once a look has taken this long.
const LOOK_BUDGET: Duration = Duration::from_secs(20);
/// Critical this many samples in a row before it counts: a spike is not a state.
const CRITICAL_SAMPLES: u32 = 2;
/// Better this many samples in a row before the level goes down.
const CALM_SAMPLES: u32 = 4;
/// To go down, a value must be this much better than its limit.
const EASE: f64 = 0.85;
/// Swap counts while it grew more than this (bytes) within this time (ms), or while
/// memory pressure is above normal.
const SWAP_GREW: u64 = 1_000_000_000;
const SWAP_WINDOW: i64 = 10 * 60_000;
/// At most one push in this time, however often it gets critical (ms).
const PUSH_EVERY: i64 = 30 * 60_000;
/// How long the push waits for the causes.
const CAUSES_WAIT: Duration = Duration::from_secs(20);
const LOG_KEPT: usize = 10;
const GB: f64 = 1_000_000_000.0;

/// `machine.toml` in the data folder; what it leaves out keeps its default.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Settings {
    enabled: bool,
    strained_swap_gb: f64,
    strained_free_gb: f64,
    strained_load_per_core: f64,
    critical_swap_gb: f64,
    critical_free_gb: f64,
    critical_load_per_core: f64,
    critical_memory_pressure: u32,
    idle_hours: f64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: true,
            strained_swap_gb: 8.0,
            strained_free_gb: 20.0,
            strained_load_per_core: 3.0,
            critical_swap_gb: 16.0,
            critical_free_gb: 10.0,
            critical_load_per_core: 6.0,
            critical_memory_pressure: 4,
            idle_hours: 1.0,
        }
    }
}

impl Settings {
    fn read(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::parse(&text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }

    fn parse(text: &str) -> Result<Self> {
        let s: Self = toml::from_str(text)?;
        let positive = [
            s.strained_swap_gb,
            s.strained_load_per_core,
            s.critical_swap_gb,
            s.critical_load_per_core,
            s.idle_hours,
        ];
        ensure!(
            positive.iter().all(|v| v.is_finite() && *v > 0.0)
                && [s.strained_free_gb, s.critical_free_gb]
                    .iter()
                    .all(|v| v.is_finite() && *v >= 0.0)
                && s.critical_memory_pressure > 0,
            "machine limits must be finite and positive (free disk may be zero)"
        );
        ensure!(
            s.critical_swap_gb >= s.strained_swap_gb
                && s.critical_load_per_core >= s.strained_load_per_core
                && s.critical_free_gb <= s.strained_free_gb,
            "a critical machine limit is milder than its strained one"
        );
        Ok(s)
    }

    fn idle_ms(self) -> i64 {
        (self.idle_hours * 3_600_000.0) as i64
    }

    /// The level these values mean, and which are over a limit. `ease` < 1 asks
    /// for values that much better than the limits.
    fn judge(self, v: &Vitals, ease: f64) -> (MachineLevel, Vec<String>) {
        let mut level = MachineLevel::Ok;
        let mut over = Vec::new();
        let mut note = |strained: bool, critical: bool, text: String| {
            if strained || critical {
                over.push(text);
                level = level.max(if critical {
                    MachineLevel::Critical
                } else {
                    MachineLevel::Strained
                });
            }
        };
        if let Some(swap) = v.swap_bytes {
            let gb = swap as f64 / GB;
            note(
                gb > self.strained_swap_gb * ease,
                gb > self.critical_swap_gb * ease,
                format!("swap {}", gigabytes(swap)),
            );
        }
        if let Some(free) = v.pressure.free_bytes {
            let gb = free as f64 / GB;
            note(
                gb < self.strained_free_gb / ease,
                gb < self.critical_free_gb / ease,
                format!("disk {} free", gigabytes(free)),
            );
        }
        if let Some(memory) = v.pressure.memory {
            let critical = memory >= self.critical_memory_pressure;
            note(critical, critical, "memory pressure critical".into());
        }
        if let Some(load) = v.pressure.load {
            let per_core = load / f64::from(v.pressure.cores.max(1));
            note(
                per_core > self.strained_load_per_core * ease,
                per_core > self.critical_load_per_core * ease,
                format!("load {load:.0}"),
            );
        }
        (level, over)
    }
}

/// "22 GB", "6 GB", "9.4 GB": tenths only where they matter.
fn gigabytes(bytes: u64) -> String {
    let tenths = (bytes as f64 / GB * 10.0).floor() / 10.0;
    if tenths < 10.0 && tenths.fract() != 0.0 {
        format!("{tenths:.1} GB")
    } else {
        format!("{tenths:.0} GB")
    }
}

/// One cheap sample. A value that couldn't be read is `None` and counts for nothing.
#[derive(Debug, Default, Clone, Copy)]
pub struct Vitals {
    pub pressure: Pressure,
    pub swap_bytes: Option<u64>,
    pub processes: Option<u32>,
}

/// A process, as `ps` lists it.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Process {
    pub pid: u32,
    pub parent: u32,
    /// How long it has run, in whole seconds.
    pub age_secs: Option<u64>,
    /// The program, usually with its full path.
    pub path: String,
    /// Its command line.
    pub args: String,
}

impl Process {
    /// The program's file name.
    fn program(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or_default()
    }

    /// `styr <command> ...`
    fn is_styr(&self, command: &str) -> bool {
        self.program() == "styr" && self.args.split_whitespace().nth(1) == Some(command)
    }
}

/// What the watchdog asks of the machine. Tests answer it themselves.
pub trait Sampler: Send + Sync {
    /// Called every 15 seconds: system calls only.
    fn vitals(&self) -> Vitals;
    /// `None` if they can't be listed, and then nothing counts as unused.
    fn processes(&self) -> Option<Vec<Process>>;
    /// The processes `pid` started, right now: system calls only.
    fn children(&self, pid: u32) -> Option<Vec<u32>>;
    /// Every booted simulator: (UDID, name).
    fn booted_simulators(&self) -> Option<Vec<(String, String)>>;
    fn shut_down_simulator(&self, udid: &str) -> Result<()>;
    /// `dir` is in a git checkout with nothing uncommitted or untracked.
    fn is_clean(&self, dir: &Path) -> bool;
    /// The largest build folders in the temporary folder.
    fn build_folders(&self) -> Vec<BuildFolderSize>;
}

struct SystemSampler {
    probe: SystemProbe,
}

impl Sampler for SystemSampler {
    fn vitals(&self) -> Vitals {
        Vitals {
            pressure: self.probe.pressure(),
            swap_bytes: swap_used(),
            processes: process_count(),
        }
    }

    fn processes(&self) -> Option<Vec<Process>> {
        let limit = Duration::from_secs(10);
        let programs = run_for(
            &["/bin/ps", "-axww", "-o", "pid=,ppid=,etime=,comm="],
            limit,
        )?;
        let args = run_for(&["/bin/ps", "-axww", "-o", "pid=,args="], limit)?;
        Some(parse_processes(&programs, &args))
    }

    fn children(&self, pid: u32) -> Option<Vec<u32>> {
        children_of(pid)
    }

    fn booted_simulators(&self) -> Option<Vec<(String, String)>> {
        let json = run_for(
            &[
                "/usr/bin/xcrun",
                "simctl",
                "list",
                "devices",
                "booted",
                "--json",
            ],
            Duration::from_secs(15),
        )?;
        parse_simulators(&json)
    }

    fn shut_down_simulator(&self, udid: &str) -> Result<()> {
        run_for(
            &["/usr/bin/xcrun", "simctl", "shutdown", udid],
            Duration::from_secs(60),
        )
        .map(drop)
        .context("simctl couldn't shut the simulator down")
    }

    fn is_clean(&self, dir: &Path) -> bool {
        // No optional locks: the check must not get in the way of an agent's git.
        crate::changes::git(
            dir,
            &[
                "--no-optional-locks",
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.fsmonitor=false",
                "status",
                "--porcelain",
                "--untracked-files=normal",
            ],
        )
        .is_ok_and(|status| status.trim().is_empty())
    }

    fn build_folders(&self) -> Vec<BuildFolderSize> {
        let tmp = Path::new("/private/tmp");
        let tmp = if tmp.is_dir() { tmp } else { Path::new("/tmp") };
        largest_build_folders(tmp, Instant::now() + Duration::from_secs(60))
    }
}

#[cfg(target_os = "macos")]
fn swap_used() -> Option<u64> {
    // SAFETY: the structure is plain numbers, for which zero is valid.
    let mut usage: libc::xsw_usage = unsafe { std::mem::zeroed() };
    let mut size = std::mem::size_of_val(&usage);
    // SAFETY: the name is NUL terminated and the output has size bytes.
    let result = unsafe {
        libc::sysctlbyname(
            c"vm.swapusage".as_ptr(),
            (&raw mut usage).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    (result == 0 && size == std::mem::size_of_val(&usage)).then_some(usage.xsu_used)
}

#[cfg(target_os = "macos")]
fn process_count() -> Option<u32> {
    let mut pids = vec![0_i32; 32_768];
    let bytes = std::mem::size_of_val(pids.as_slice()) as libc::c_int;
    // SAFETY: the buffer is writable for the given number of bytes.
    let count = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
    u32::try_from(count).ok().filter(|count| *count > 0)
}

#[cfg(target_os = "macos")]
fn children_of(pid: u32) -> Option<Vec<u32>> {
    const PROC_PPID_ONLY: u32 = 6;
    let mut pids = vec![0_i32; 4096];
    let size = std::mem::size_of_val(pids.as_slice());
    // SAFETY: the buffer is writable for the given number of bytes.
    let bytes = unsafe {
        libc::proc_listpids(
            PROC_PPID_ONLY,
            pid,
            pids.as_mut_ptr().cast(),
            size as libc::c_int,
        )
    };
    let bytes = usize::try_from(bytes).ok()?;
    // Full: there may be more.
    if bytes >= size {
        return None;
    }
    pids.truncate(bytes / std::mem::size_of::<i32>());
    Some(
        pids.into_iter()
            .filter_map(|pid| u32::try_from(pid).ok())
            .filter(|pid| *pid > 0)
            .collect(),
    )
}

#[cfg(not(target_os = "macos"))]
fn children_of(pid: u32) -> Option<Vec<u32>> {
    let mut all = Vec::new();
    for task in std::fs::read_dir(format!("/proc/{pid}/task")).ok()? {
        let children = std::fs::read_to_string(task.ok()?.path().join("children")).ok()?;
        all.extend(
            children
                .split_whitespace()
                .filter_map(|p| p.parse::<u32>().ok()),
        );
    }
    Some(all)
}

#[cfg(not(target_os = "macos"))]
fn swap_used() -> Option<u64> {
    None
}

#[cfg(not(target_os = "macos"))]
fn process_count() -> Option<u32> {
    None
}

/// A command's output, or `None` if it failed or took longer than `limit`,
/// including the time until everything it started has closed the output.
fn run_for(command: &[&str], limit: Duration) -> Option<String> {
    use std::{io::Read, os::unix::process::CommandExt};
    let mut child = Command::new(command[0])
        .args(&command[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        // A group of its own, to stop all of it when it takes too long.
        .process_group(0)
        .spawn()
        .ok()?;
    let deadline = Instant::now() + limit;
    let mut stdout = child.stdout.take()?;
    let (done, output) = mpsc::channel();
    std::thread::spawn(move || {
        let mut text = Vec::new();
        let read = stdout.read_to_end(&mut text);
        let _ = done.send(read.is_ok().then_some(text));
    });
    let text = output.recv_timeout(limit).ok().flatten();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) if text.is_some() => break Some(status),
            Ok(None) if text.is_some() && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            _ => break None,
        }
    };
    if status.is_none() {
        // SAFETY: signals only the group this probe was started in.
        unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
        let _ = child.wait();
    }
    status?
        .success()
        .then(|| String::from_utf8_lossy(&text.unwrap_or_default()).into_owned())
}

/// `ps` listings of "pid ppid age program" and "pid command line".
fn parse_processes(programs: &str, args: &str) -> Vec<Process> {
    let word = |text: &str| -> Option<(String, String)> {
        let (word, rest) = text.trim_start().split_once(char::is_whitespace)?;
        Some((word.to_owned(), rest.trim().to_owned()))
    };
    let number = |text: &str| -> Option<(u32, String)> {
        let (n, rest) = word(text)?;
        Some((n.parse().ok()?, rest))
    };
    let mut lines: HashMap<u32, String> = args.lines().filter_map(number).collect();
    programs
        .lines()
        .filter_map(|line| {
            let (pid, rest) = number(line)?;
            let (parent, rest) = number(&rest)?;
            let (age, path) = word(&rest)?;
            Some(Process {
                pid,
                parent,
                age_secs: parse_age(&age),
                path,
                args: lines.remove(&pid).unwrap_or_default(),
            })
        })
        .collect()
}

/// `ps`'s "[[dd-]hh:]mm:ss" in seconds.
fn parse_age(text: &str) -> Option<u64> {
    let (days, clock) = match text.split_once('-') {
        Some((days, clock)) => (days.parse::<u64>().ok()?, clock),
        None => (0, text),
    };
    let mut secs = 0;
    for part in clock.split(':') {
        secs = secs * 60 + part.parse::<u64>().ok()?;
    }
    Some(days * 86_400 + secs)
}

/// The booted devices in `simctl list devices booted --json`.
fn parse_simulators(json: &str) -> Option<Vec<(String, String)>> {
    let list: serde_json::Value = serde_json::from_str(json).ok()?;
    Some(
        list["devices"]
            .as_object()?
            .values()
            .filter_map(|devices| devices.as_array())
            .flatten()
            .filter(|device| device["state"] == "Booted")
            .filter_map(|device| {
                Some((
                    device["udid"].as_str()?.to_owned(),
                    device["name"].as_str()?.to_owned(),
                ))
            })
            .collect(),
    )
}

/// What an xcodebuild (or a queued one) may be using.
#[derive(Debug, PartialEq, Eq)]
enum Uses {
    Nothing,
    /// Simulators whose UDID or name one of these starts with (`names`).
    These(Vec<String>),
    /// It doesn't say, so it may be any.
    Any,
}

fn uses(args: &str) -> Uses {
    let mut these = Vec::new();
    let mut destinations = 0;
    // `ps` drops the quotes: a destination ends where the next option starts.
    for part in args.split(" -destination ").skip(1) {
        destinations += 1;
        let spec = part.split(" -").next().unwrap_or(part).trim();
        let field = |key: &str| {
            spec.split(',')
                .filter_map(|pair| pair.split_once('='))
                .find(|(k, _)| k.trim() == key)
                .map(|(_, value)| value.trim())
        };
        if spec.starts_with("generic/")
            || field("platform").is_some_and(|platform| !platform.contains("Simulator"))
        {
            continue;
        }
        match field("id").or_else(|| field("name")) {
            // `$SIMULATOR` in a queued shell command says nothing.
            Some(which) if !which.contains('$') => these.push(which.to_owned()),
            _ => return Uses::Any,
        }
    }
    const ASKS_ONLY: &[&str] = &["-version", "-list", "-showsdks", "-showdestinations"];
    if !these.is_empty() {
        Uses::These(these)
    } else if destinations > 0 || args.split_whitespace().any(|a| ASKS_ONLY.contains(&a)) {
        Uses::Nothing
    } else {
        Uses::Any
    }
}

/// `text`, read from a command line, is `simulator` (a UDID or name) with maybe
/// something behind it: "iPhone 17 test" is "iPhone 17", "iPhone 17e" isn't. It also
/// takes "iPhone 17 Pro" for "iPhone 17"; better one too many in use than one too few.
fn names(text: &str, simulator: &str) -> bool {
    text.strip_prefix(simulator)
        .is_some_and(|rest| !rest.starts_with(char::is_alphanumeric))
}

/// What the builds on this Mac may be using.
#[derive(Debug, Default)]
struct Builds {
    /// One of them doesn't say.
    any: bool,
    /// One uses some simulator, so clones of it may be its own.
    building: bool,
    /// UDIDs and names, as read from command lines.
    wanted: HashSet<String>,
}

impl Builds {
    /// `running` is what the queue has running (see `Gate::running_commands`).
    fn find(processes: &[Process], running: &[Option<String>]) -> Self {
        // A script or a job may start a build any moment, for any simulator. An
        // xcodebuild shows among the processes, with what it uses.
        const NO_SIMULATOR: &[&str] = &["cargo", "rustc", "swift", "go", "xcodebuild"];
        let mut found = Self {
            any: running.iter().any(|command| {
                let program = command.as_deref().unwrap_or_default();
                let program = program.split_whitespace().next().unwrap_or_default();
                let program = program.rsplit('/').next().unwrap_or_default();
                !NO_SIMULATOR.contains(&program)
            }),
            ..Self::default()
        };
        for p in processes {
            // `styr turn -- xcodebuild ...`, still waiting for its place.
            let queued = p.is_styr("turn") && p.args.contains("xcodebuild");
            if p.program() == "xcodebuild" || queued {
                match uses(&p.args) {
                    Uses::Nothing => {}
                    Uses::Any => found.any = true,
                    Uses::These(these) => {
                        found.building = true;
                        found.wanted.extend(these);
                    }
                }
            } else if matches!(p.program(), "simctl" | "xctest") {
                found.any |=
                    p.args.split_whitespace().any(|a| a == "booted") && !p.args.contains(" list ");
            }
        }
        found
    }
}

/// `program` is something iOS runs by itself in a simulator, not an app someone
/// opened or a tool someone started there.
fn is_background_of_ios(program: &str) -> bool {
    // System apps that iOS launches on its own.
    const APPS: &[&str] = &[
        "InputUI",
        "MobileCal",
        "PosterBoard",
        "Spotlight",
        "WidgetRenderer_Default",
    ];
    if let Some((_, path)) = program.split_once("/RuntimeRoot/") {
        return match path.strip_prefix("Applications/") {
            Some(app) => match app.split_once(".app/") {
                // Widgets and other extensions inside it are the system's doing.
                Some((name, inside)) => inside.contains('/') || APPS.contains(&name),
                None => false,
            },
            None => !path.contains("xctest"),
        };
    }
    ["/usr/libexec/", "/usr/sbin/", "/System/Library/"]
        .iter()
        .any(|system| program.starts_with(system))
        || program == "assetsd"
}

/// The simulators that have processes: (UDID, the pid of its launchd).
fn simulator_roots(processes: &[Process]) -> Vec<(String, u32)> {
    processes
        .iter()
        .filter(|p| p.program() == "launchd_sim")
        .filter_map(|p| {
            let (_, device) = p.args.split_once("/Devices/")?;
            Some((device.split('/').next()?.to_owned(), p.pid))
        })
        .collect()
}

/// Whether anything may be using this simulator now: an app or tool runs in it, a
/// build wants it, or some process names it. In doubt it is in use.
fn simulator_busy(
    (udid, root): &(String, u32),
    name: &str,
    processes: &[Process],
    builds: &Builds,
) -> bool {
    let inside = below(processes, *root);
    builds.any
        // Parallel testing boots clones ("Clone 1 of iPhone 17") of its device.
        || (builds.building && name.starts_with("Clone "))
        || builds
            .wanted
            .iter()
            .any(|text| names(text, udid) || names(text, name))
        || inside.iter().any(|p| !is_background_of_ios(&p.path))
        || processes.iter().any(|p| {
            p.pid != *root
                && p.args.contains(udid.as_str())
                && !inside.iter().any(|inside| inside.pid == p.pid)
        })
}

/// Every process below `root`.
fn below(processes: &[Process], root: u32) -> Vec<&Process> {
    let mut children: HashMap<u32, Vec<&Process>> = HashMap::new();
    for p in processes {
        children.entry(p.parent).or_default().push(p);
    }
    let mut seen = HashSet::from([root]);
    let mut found = Vec::new();
    let mut left = vec![root];
    while let Some(pid) = left.pop() {
        for p in children.get(&pid).into_iter().flatten() {
            if seen.insert(p.pid) {
                found.push(*p);
                left.push(p.pid);
            }
        }
    }
    found
}

/// The processes below an agent, if each is known not to be work: Styrman's own
/// hook that waits for a prompt, Codex's tool host, and servers that started before
/// the agent first got to work (`first_work`). `None` if the agent is gone or
/// anything else runs: a build, a dev server, a script, whatever it is.
/// `now` is when `processes` had been read.
fn harmless_below(
    processes: &[Process],
    agent: u32,
    first_work: Option<i64>,
    now: i64,
) -> Option<HashSet<u32>> {
    if !processes.iter().any(|p| p.pid == agent) {
        return None;
    }
    let harmless = |p: &Process| {
        p.is_styr("hook")
            || p.program() == "codex-code-mode-host"
            || p.age_secs.is_some_and(|age| {
                // The latest it can have started.
                let started = now - age as i64 * 1000;
                first_work.is_none_or(|first| started <= first)
            })
    };
    let all = below(processes, agent);
    all.iter()
        .all(|p| harmless(p))
        .then(|| all.iter().map(|p| p.pid).collect())
}

/// A cargo target folder or an Xcode derived data folder.
fn is_build_folder(dir: &Path) -> bool {
    let has = |name: &str| dir.join(name).exists();
    has("CACHEDIR.TAG")
        || has(".rustc_info.json")
        || (has("Build") && (has("ModuleCache.noindex") || has("info.plist")))
}

/// The largest build folders below `root`. What isn't measured by `deadline`
/// counts with what was seen of it.
fn largest_build_folders(root: &Path, deadline: Instant) -> Vec<BuildFolderSize> {
    const DEPTH: usize = 6;
    const LISTED: usize = 5;
    const SMALLEST: u64 = 500_000_000;
    let folders = |dir: &Path| -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            // Doesn't follow links.
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
            .map(|entry| entry.path())
            .collect()
    };
    let mut found = Vec::new();
    let mut left = vec![(root.to_path_buf(), 0)];
    while let Some((dir, depth)) = left.pop() {
        if Instant::now() > deadline {
            break;
        }
        if depth > 0 && is_build_folder(&dir) {
            found.push(dir);
        } else if depth < DEPTH {
            left.extend(folders(&dir).into_iter().map(|dir| (dir, depth + 1)));
        }
    }
    let mut sizes: Vec<BuildFolderSize> = found
        .into_iter()
        .map(|path| BuildFolderSize {
            bytes: size_until(&path, deadline),
            path,
        })
        .filter(|folder| folder.bytes >= SMALLEST)
        .collect();
    sizes.sort_by_key(|folder| std::cmp::Reverse(folder.bytes));
    sizes.truncate(LISTED);
    sizes
}

fn size_until(dir: &Path, deadline: Instant) -> u64 {
    use std::os::unix::fs::MetadataExt;
    let mut linked = HashSet::new();
    let mut total = 0_u64;
    let mut left = vec![dir.to_path_buf()];
    while let Some(dir) = left.pop() {
        if Instant::now() > deadline {
            break;
        }
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            // Not followed when it is a link.
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_dir() {
                left.push(entry.path());
            } else if meta.nlink() < 2 || linked.insert((meta.dev(), meta.ino())) {
                total = total.saturating_add(meta.blocks().saturating_mul(512));
            }
        }
    }
    total
}

/// Turns samples into a level: up at once (critical after two samples), down only
/// after a minute of clearly better ones.
#[derive(Debug, Default)]
struct Gauge {
    level: MachineLevel,
    since_ms: Option<i64>,
    critical: u32,
    calm: u32,
    /// The worst level seen in this run of better samples.
    calm_level: MachineLevel,
}

impl Gauge {
    /// `seen` is the level by the limits, `eased` by limits that ask for more.
    fn observe(&mut self, now: i64, seen: MachineLevel, eased: MachineLevel) {
        let mut target = seen;
        if seen == MachineLevel::Critical {
            self.critical += 1;
            if self.critical < CRITICAL_SAMPLES {
                target = MachineLevel::Strained;
            }
        } else {
            self.critical = 0;
        }
        if target > self.level {
            self.set(now, target);
        } else if eased.max(seen) < self.level {
            self.calm += 1;
            self.calm_level = self.calm_level.max(eased.max(seen));
            if self.calm >= CALM_SAMPLES {
                self.set(now, self.calm_level);
            }
        } else {
            (self.calm, self.calm_level) = (0, MachineLevel::Ok);
        }
    }

    fn set(&mut self, now: i64, level: MachineLevel) {
        self.level = level;
        self.since_ms = Some(now);
        (self.calm, self.calm_level) = (0, MachineLevel::Ok);
    }
}

#[derive(Default)]
struct State {
    settings: Settings,
    sampler: Option<Arc<dyn Sampler>>,
    gauge: Gauge,
    vitals: Vitals,
    /// When each of `vitals` was last read.
    read_ms: ReadTimes,
    /// Swap used lately: (when, bytes).
    swap: VecDeque<(i64, u64)>,
    /// What is over its limit now.
    over: Vec<String>,
    sessions: u32,
    idle_sessions: u32,
    idle_helpers: Vec<IdleHelper>,
    simulators: Vec<BootedSimulator>,
    build_folders: Vec<BuildFolderSize>,
    /// UDID → name of the booted simulators.
    names: HashMap<String, String>,
    /// UDID → since when it has been seen idle.
    quiet: HashMap<String, Quiet>,
    folders_ms: Option<i64>,
    /// Folder → (clean, when asked).
    clean: HashMap<PathBuf, (bool, i64)>,
    /// What `Store::work_since` found, for as long as nothing new was recorded:
    /// session → (last event, agent pid, result).
    work: HashMap<SessionId, (u64, u32, Work)>,
    /// The level each session's agent was last told of; gone once told it is over.
    told: HashMap<SessionId, MachineLevel>,
    /// The owner was told of this strain.
    announced: bool,
    pushed_ms: Option<i64>,
    /// Keeps the two above across restarts of the daemon.
    push_file: Option<PathBuf>,
    log: VecDeque<MachineEvent>,
}

/// When a session got to work first, and whether something of it still runs.
type Work = (Option<i64>, bool);

#[derive(Debug, Default, Clone, Copy)]
struct ReadTimes {
    load: i64,
    free: i64,
    memory: i64,
    swap: i64,
}

/// A simulator seen idle.
struct Quiet {
    /// Its launchd: another one means that it was booted again.
    root: u32,
    since: i64,
    seen: i64,
}

/// Time that goes on from `now` (tests have their own).
#[derive(Clone, Copy)]
struct Clock {
    from: i64,
    started: Instant,
}

impl Clock {
    fn starting(now: i64) -> Self {
        Self {
            from: now,
            started: Instant::now(),
        }
    }

    fn now(self) -> i64 {
        self.from + self.started.elapsed().as_millis() as i64
    }
}

impl State {
    fn note(&mut self, now: i64, text: String) {
        tracing::info!("machine watchdog: {text}");
        self.log.push_front(MachineEvent { at_ms: now, text });
        self.log.truncate(LOG_KEPT);
    }

    /// `v`, with the last known value for `READING_KEPT` where one is missing.
    fn filled(&mut self, now: i64, mut v: Vitals) -> Vitals {
        fn keep<T: Copy>(new: &mut Option<T>, last: Option<T>, at: &mut i64, now: i64) {
            if new.is_some() {
                *at = now;
            } else if now - *at < READING_KEPT {
                *new = last;
            }
        }
        let (last, at) = (self.vitals, &mut self.read_ms);
        let (p, before) = (&mut v.pressure, last.pressure);
        keep(&mut p.load, before.load, &mut at.load, now);
        keep(&mut p.free_bytes, before.free_bytes, &mut at.free, now);
        keep(&mut p.memory, before.memory, &mut at.memory, now);
        if p.cores == 0 {
            p.cores = before.cores;
        }
        keep(&mut v.swap_bytes, last.swap_bytes, &mut at.swap, now);
        v
    }

    /// Whether the swap in use says that memory is short now. macOS leaves swap in
    /// place long after a shortage, often until a restart: by itself it would keep
    /// the builds held for days. Unknown memory pressure is no sign of a shortage.
    fn swap_counts(&mut self, now: i64, v: &Vitals) -> bool {
        let Some(used) = v.swap_bytes else {
            return false;
        };
        self.swap.retain(|(at, _)| now - at < SWAP_WINDOW);
        self.swap.push_back((now, used));
        let least = self.swap.iter().map(|(_, bytes)| *bytes).min();
        v.pressure.memory.is_some_and(|level| level > 1) || used - least.unwrap_or(used) > SWAP_GREW
    }

    /// "swap 22 GB, disk 6 GB free"; empty when OK.
    fn summary(&self) -> String {
        if self.gauge.level == MachineLevel::Ok {
            String::new()
        } else if self.over.is_empty() {
            "recovering".into()
        } else {
            self.over.join(", ")
        }
    }

    fn health(&self) -> MachineHealth {
        let tenth = |bytes: u64| bytes / 100_000_000 * 100_000_000;
        MachineHealth {
            level: self.gauge.level,
            summary: self.summary(),
            since_ms: self.gauge.since_ms,
            holding: self.gauge.level > MachineLevel::Ok,
            load: self.vitals.pressure.load.map(|l| (l * 10.0).round() / 10.0),
            cores: self.vitals.pressure.cores,
            memory_pressure: self.vitals.pressure.memory,
            swap_bytes: self.vitals.swap_bytes.map(tenth),
            free_bytes: self.vitals.pressure.free_bytes.map(tenth),
            processes: self.vitals.processes,
            sessions: self.sessions,
            idle_sessions: self.idle_sessions,
            // Only offered while critical.
            idle_helpers: if self.gauge.level == MachineLevel::Critical {
                self.idle_helpers.clone()
            } else {
                Vec::new()
            },
            simulators: self.simulators.clone(),
            build_folders: self.build_folders.clone(),
            log: self.log.iter().cloned().collect(),
        }
    }
}

#[derive(Default)]
pub(crate) struct Machine {
    state: Mutex<State>,
    /// What phones read: never computed for them.
    health: watch::Sender<Arc<MachineHealth>>,
    /// One look at the causes at a time.
    looking: tokio::sync::Mutex<()>,
    /// Another was asked for meanwhile.
    look_again: AtomicBool,
    /// The database connection that sessions are read over.
    reader: Mutex<Option<Store>>,
    /// One owner action at a time.
    acting: Mutex<()>,
}

/// What a sample asks its caller to do.
#[derive(Debug, Default, PartialEq, Eq)]
struct Due {
    folders: bool,
    push: bool,
}

impl Machine {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Watch this Mac, with the limits in `dir`'s `machine.toml`.
    pub(crate) fn configure(&self, dir: &Path) {
        let file = dir.join("machine.toml");
        let settings = Settings::read(&file).unwrap_or_else(|error| {
            tracing::warn!(path = %file.display(), %error, "using default machine limits");
            Settings::default()
        });
        let push_file = dir.join("machine-push.txt");
        let mut state = self.lock();
        state.settings = settings;
        (state.pushed_ms, state.announced) = saved_push(&push_file);
        state.push_file = Some(push_file);
        state.sampler = settings.enabled.then(|| {
            Arc::new(SystemSampler {
                probe: SystemProbe(dir.to_owned()),
            }) as Arc<dyn Sampler>
        });
    }

    fn sampler(&self) -> Option<Arc<dyn Sampler>> {
        self.lock().sampler.clone()
    }

    /// The last result, or `None` when the watchdog is off.
    pub(crate) fn health(&self) -> Option<Arc<MachineHealth>> {
        self.sampler()?;
        Some(self.health.borrow().clone())
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<Arc<MachineHealth>> {
        self.health.subscribe()
    }

    fn publish(&self) {
        // Under the lock, so an older state never replaces a newer one.
        let state = self.lock();
        let health = state.health();
        self.health.send_if_modified(|last| {
            let changed = **last != health;
            if changed {
                *last = Arc::new(health);
            }
            changed
        });
    }
}

/// "pushed_ms announced": when the owner was last told, and whether that strain was
/// still on.
fn saved_push(file: &Path) -> (Option<i64>, bool) {
    let text = std::fs::read_to_string(file).unwrap_or_default();
    let mut parts = text.split_whitespace();
    let at = parts.next().and_then(|at| at.parse().ok());
    // From the future: the clock was changed.
    let at = at.filter(|at| *at <= now_ms());
    (at, at.is_some() && parts.next() == Some("1"))
}

fn save_push(file: &Path, pushed: Option<i64>, announced: bool) -> std::io::Result<()> {
    let part = file.with_extension("part");
    let text = format!("{} {}\n", pushed.unwrap_or(0), u8::from(announced));
    std::fs::write(&part, text)?;
    std::fs::rename(part, file)
}

/// What the watchdog needs of a session.
struct Rest {
    record: SessionRecord,
    name: Option<String>,
    /// The session that started it.
    started_by: Option<SessionId>,
    status: SessionStatus,
    /// It waits for other sessions.
    waits: bool,
}

impl Rest {
    fn idle_since(&self) -> i64 {
        let r = &self.record;
        r.updated_ms.max(r.spoke_ms.unwrap_or(r.created_ms))
    }

    /// Nothing for it to do, for at least `idle_ms`.
    fn is_resting(&self, now: i64, idle_ms: i64) -> bool {
        is_waiting(self.status) && now - self.idle_since() >= idle_ms
    }

    /// Whose helper it is.
    fn lead(&self, parents: &HashMap<SessionId, SessionId>) -> Option<SessionId> {
        parents
            .get(&self.record.id)
            .or(self.started_by.as_ref())
            .cloned()
    }

    fn shown_name(&self) -> String {
        let folder = || {
            let folder = self.record.cwd.as_ref()?.file_name()?;
            folder.to_str().map(str::to_owned)
        };
        self.name
            .clone()
            .or_else(|| self.record.title.clone())
            .or_else(folder)
            .unwrap_or_else(|| self.record.native.agent.to_string())
            .chars()
            .take(60)
            .collect()
    }
}

fn is_waiting(status: SessionStatus) -> bool {
    matches!(status, SessionStatus::Waiting | SessionStatus::Error)
}

fn counted(n: usize, one: &str) -> String {
    format!("{n} {one}{}", if n == 1 { "" } else { "s" })
}

impl Daemon {
    /// One sample: the level, the hold and the log follow from it.
    fn machine_sample(&self, now: i64) -> Due {
        let Some(sampler) = self.machine.sampler() else {
            return Due::default();
        };
        let vitals = sampler.vitals();
        let mut due = Due::default();
        let mut save = None;
        let hold = {
            let mut state = self.machine.lock();
            let before = state.gauge.level;
            let known = (state.pushed_ms, state.announced);
            let vitals = state.filled(now, vitals);
            {
                let mut judged = vitals;
                if !state.swap_counts(now, &vitals) {
                    judged.swap_bytes = None;
                }
                let (seen, over) = state.settings.judge(&judged, 1.0);
                let (eased, nearly) = state.settings.judge(&judged, EASE);
                state.gauge.observe(now, seen, eased);
                state.vitals = vitals;
                state.over = if over.is_empty() { nearly } else { over };
            }
            let level = state.gauge.level;
            let summary = state.summary();
            if level != before {
                match level {
                    MachineLevel::Ok => {
                        state.note(now, "Recovered. Builds may start again.".into());
                    }
                    MachineLevel::Strained if before == MachineLevel::Ok => {
                        state.note(now, format!("Mac strained: {summary}. Holding new builds."));
                    }
                    MachineLevel::Strained => {
                        state.note(
                            now,
                            format!("No longer critical: {summary}. Still holding builds."),
                        );
                    }
                    MachineLevel::Critical => {
                        state.note(now, format!("Mac critical: {summary}. Holding new builds."));
                    }
                }
            }
            if level == MachineLevel::Ok {
                state.announced = false;
            }
            if level == MachineLevel::Critical && !state.announced {
                state.announced = true;
                if state.pushed_ms.is_none_or(|at| now - at >= PUSH_EVERY) {
                    state.pushed_ms = Some(now);
                    due.push = true;
                }
            }
            let push = (state.pushed_ms, state.announced);
            if push != known {
                save = state.push_file.clone().map(|file| (file, push));
            }
            // Walking folders costs disk reads: once critical, only if never done.
            let stale = match level {
                MachineLevel::Ok => false,
                MachineLevel::Strained => {
                    state.folders_ms.is_none_or(|at| now - at >= FOLDERS_EVERY)
                }
                MachineLevel::Critical => state.folders_ms.is_none(),
            };
            if stale {
                state.folders_ms = Some(now);
                due.folders = true;
            }
            (level > MachineLevel::Ok).then(|| format!("Mac strained: {summary}"))
        };
        self.workload.set_machine_hold(hold);
        self.machine.publish();
        if let Some((file, (pushed, announced))) = save
            && let Err(error) = save_push(&file, pushed, announced)
        {
            tracing::warn!(%error, "couldn't remember the machine push");
        }
        due
    }

    /// The causes: sessions, idle helpers, simulators. Slow; never on the way of a
    /// sample or a phone, and without the daemon's lock for anything on disk.
    fn machine_look(&self, now: i64) -> Result<()> {
        let Some(sampler) = self.machine.sampler() else {
            return Ok(());
        };
        let clock = Clock::starting(now);
        let (idle_ms, level) = {
            let state = self.machine.lock();
            (state.settings.idle_ms(), state.gauge.level)
        };
        let sessions = self.resting_sessions()?;
        let idle = sessions
            .iter()
            .filter(|s| s.is_resting(now, idle_ms))
            .count();
        let processes = sampler.processes();
        let read = clock.now();
        let simulators = self.look_at_simulators(&*sampler, processes.as_deref(), read);
        // Only offered while critical: no git for it otherwise.
        let helpers = match processes {
            Some(processes) if level == MachineLevel::Critical => {
                self.idle_helpers(&*sampler, &sessions, &processes, read, idle_ms, clock)
            }
            _ => Vec::new(),
        };
        {
            let mut state = self.machine.lock();
            state.sessions = sessions.len() as u32;
            state.idle_sessions = idle as u32;
            state.simulators = simulators;
            state.idle_helpers = helpers;
        }
        self.machine.publish();
        Ok(())
    }

    /// Read over the watchdog's own connection, without the daemon's lock (except in
    /// tests, whose store is in memory).
    fn read_store<T>(&self, read: impl FnOnce(&Store) -> Result<T>) -> Result<T> {
        let mut reader = self
            .machine
            .reader
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if reader.is_none() {
            let file = self.lock().store.file();
            *reader = file.map(|file| Store::reader(&file)).transpose()?;
        }
        match &*reader {
            Some(store) => {
                let result = read(store);
                if result.is_err() {
                    *reader = None;
                }
                result
            }
            None => read(&self.lock().store),
        }
    }

    /// Every session that hasn't ended.
    fn resting_sessions(&self) -> Result<Vec<Rest>> {
        let rows = self.read_store(|store| store.summary_rows(false))?;
        let known: HashSet<SessionId> = rows.iter().map(|r| r.record.id.clone()).collect();
        // In memory only, so this lock is short.
        let g = self.lock();
        Ok(rows
            .into_iter()
            .filter_map(|r| {
                let id = &r.record.id;
                let tracker = g.trackers.get(id);
                let status = tracker.map_or(SessionStatus::Waiting, |t| t.status());
                if status == SessionStatus::Done || g.deferred_ended.contains(id) {
                    return None;
                }
                Some(Rest {
                    waits: !g.waiting_on(id, status).is_empty(),
                    started_by: r
                        .started_by
                        .filter(|lead| lead != id && known.contains(lead)),
                    name: r.name,
                    record: r.record,
                    status,
                })
            })
            .collect())
    }

    /// The booted simulators. One is idle only after it was seen running nothing for
    /// `SIMULATOR_QUIET`; `now` is when `processes` had been read.
    fn look_at_simulators(
        &self,
        sampler: &dyn Sampler,
        processes: Option<&[Process]>,
        now: i64,
    ) -> Vec<BootedSimulator> {
        let Some(processes) = processes else {
            // Not known what runs: nothing is idle.
            let mut state = self.machine.lock();
            state.quiet.clear();
            let known = state.simulators.iter().cloned();
            return known
                .map(|s| BootedSimulator { in_use: true, ..s })
                .collect();
        };
        let roots = simulator_roots(processes);
        let unnamed = {
            let mut state = self.machine.lock();
            let booted = |udid: &String| roots.iter().any(|(root, _)| root == udid);
            state.names.retain(|udid, _| booted(udid));
            state.quiet.retain(|udid, _| booted(udid));
            roots
                .iter()
                .any(|(udid, _)| !state.names.contains_key(udid))
        };
        // Only for a new one: `simctl` is slow.
        if unnamed && let Some(booted) = sampler.booted_simulators() {
            self.machine.lock().names.extend(booted);
        }
        let builds = Builds::find(processes, &self.workload.running_commands());
        let mut state = self.machine.lock();
        let mut found = Vec::new();
        for root in &roots {
            let udid = &root.0;
            // Still booting, or shutting down.
            let Some(name) = state.names.get(udid).cloned() else {
                continue;
            };
            let in_use = if simulator_busy(root, &name, processes, &builds) {
                state.quiet.remove(udid);
                true
            } else {
                let quiet = state.quiet.entry(udid.clone()).or_insert(Quiet {
                    root: root.1,
                    since: now,
                    seen: now,
                });
                if quiet.root != root.1 || now - quiet.seen > LOOK_GAP {
                    (quiet.root, quiet.since) = (root.1, now);
                }
                quiet.seen = now;
                now - quiet.since < SIMULATOR_QUIET
            };
            found.push(BootedSimulator {
                udid: udid.clone(),
                name,
                in_use,
            });
        }
        found
    }

    fn machine_folders(&self) {
        let Some(sampler) = self.machine.sampler() else {
            return;
        };
        let folders = sampler.build_folders();
        self.machine.lock().build_folders = folders;
        self.machine.publish();
    }

    /// The idle helpers in `sessions` whose folders are known to be clean, longest
    /// idle first. A few folders are asked about per look; the rest follow. `read` is
    /// when `processes` had been read.
    fn idle_helpers(
        &self,
        sampler: &dyn Sampler,
        sessions: &[Rest],
        processes: &[Process],
        read: i64,
        idle_ms: i64,
        clock: Clock,
    ) -> Vec<IdleHelper> {
        let busy_leads = self.leads_of_busy(sessions);
        let mut candidates: Vec<&Rest> = sessions
            .iter()
            .filter(|s| self.is_idle_helper(s, read, idle_ms) && !busy_leads.contains(&s.record.id))
            .collect();
        candidates.sort_by_key(|s| s.idle_since());
        let mut asked = 0;
        let mut found = Vec::new();
        for s in &candidates {
            if self.nothing_runs(s, sessions, processes, read).is_none() {
                continue;
            }
            let folders = folders_of(&s.record);
            let clean = !folders.is_empty()
                && folders.iter().all(|dir| {
                    let known = self.machine.lock().clean.get(dir).copied();
                    if let Some((clean, at)) = known
                        && read - at < CLEAN_KEPT
                    {
                        return clean;
                    }
                    if asked >= CLEAN_PER_LOOK || clock.started.elapsed() > LOOK_BUDGET {
                        return false;
                    }
                    asked += 1;
                    let clean = sampler.is_clean(dir);
                    self.machine.lock().clean.insert(dir.clone(), (clean, read));
                    clean
                });
            if clean {
                found.push(IdleHelper {
                    session: s.record.id.clone(),
                    name: s.shown_name(),
                    idle_since_ms: s.idle_since(),
                });
            }
        }
        let mut state = self.machine.lock();
        state.clean.retain(|_, (_, at)| read - *at < CLEAN_KEPT);
        state
            .work
            .retain(|id, _| candidates.iter().any(|s| s.record.id == *id));
        found
    }

    /// A helper an agent started, that Styrman can end and nobody is waiting for.
    fn is_idle_helper(&self, s: &Rest, now: i64, idle_ms: i64) -> bool {
        let id = &s.record.id;
        s.is_resting(now, idle_ms)
            && s.started_by.is_some()
            && s.record.shared
            && s.record.role.is_none()
            && !s.record.worker
            && !s.waits
            && self.terminals.is_live(id)
            && !self.terminals.menu_blocks(id)
            // Stopped by a usage limit: it carries on when that resets.
            && self.session_out(id).is_none()
    }

    /// Sessions with a helper that is at work (or asks something).
    fn leads_of_busy(&self, sessions: &[Rest]) -> HashSet<SessionId> {
        let parents = self.helper_parents();
        sessions
            .iter()
            .filter(|s| !is_waiting(s.status))
            .filter_map(|s| s.lead(&parents))
            .collect()
    }

    /// Nothing waits in a queue for this helper, and no open task, build or other
    /// process of it is left: then the processes below its agent, which are all known
    /// not to be work. `None` if there is something, or if that can't be told.
    fn nothing_runs(
        &self,
        s: &Rest,
        sessions: &[Rest],
        processes: &[Process],
        read: i64,
    ) -> Option<HashSet<u32>> {
        let id = &s.record.id;
        let agent = s.record.agent_pid?;
        let prompted = self.read_store(|store| store.has_queued_prompts(id));
        if prompted.unwrap_or(true) || self.has_work_queued(s) {
            return None;
        }
        // Another conversation in the same terminal would end with it.
        let launch = self.terminals.launch_of(id)?;
        let shared = self.terminals.sessions_of(&launch);
        if sessions
            .iter()
            .any(|other| shared.contains(&other.record.id) && !is_waiting(other.status))
        {
            return None;
        }
        let age = processes.iter().find(|p| p.pid == agent)?.age_secs?;
        // Only this process's work: what an earlier one left open ended with it.
        let since = read - (age as i64 + 1) * 1000;
        let key = (s.record.last_seq, agent);
        let known = self.machine.lock().work.get(id).copied();
        let (first_work, open) = match known {
            Some((seq, pid, work)) if (seq, pid) == key => work,
            _ => {
                let work = self.read_store(|store| store.work_since(id, since)).ok()?;
                let entry = (key.0, key.1, work);
                self.machine.lock().work.insert(id.clone(), entry);
                work
            }
        };
        if open {
            return None;
        }
        harmless_below(processes, agent, first_work, read)
    }

    /// Something waits for this session, or the queue runs something for it (apart
    /// from prompts in the store).
    fn has_work_queued(&self, s: &Rest) -> bool {
        let id = &s.record.id;
        self.prompts.queued(id) > 0
            || self.peer_is_busy(id)
            || self.workload.manages_agent(id, s.record.cwd.as_deref())
            || self
                .workload
                .snapshot()
                .items
                .iter()
                .any(|item| item.session.as_ref() == Some(id))
    }

    /// An action goes on: the owner may still do it, and the Mac still needs it.
    fn may_act(&self, authorize: &dyn Fn() -> Result<()>) -> Result<()> {
        authorize()?;
        ensure!(
            self.machine.lock().gauge.level == MachineLevel::Critical,
            "the Mac is no longer critically strained"
        );
        Ok(())
    }

    /// **End idle helpers**, after the owner confirmed `wanted`. Each is checked
    /// again, and ended only if it is still idle, unused and clean. It stays in the
    /// list as a finished session: ending it here doesn't unshare it. `authorize`
    /// says whether whoever asked may still do this.
    pub(crate) fn end_idle_helpers(
        &self,
        wanted: &[SessionId],
        now: i64,
        authorize: &dyn Fn() -> Result<()>,
    ) -> Result<String> {
        let clock = Clock::starting(now);
        let sampler = self
            .machine
            .sampler()
            .context("The machine watchdog is off.")?;
        let _one = self
            .machine
            .acting
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let wanted: HashSet<&SessionId> = wanted.iter().collect();
        let mut ended = HashSet::new();
        let mut stopped = None;
        for id in &wanted {
            match self.end_if_idle(&*sampler, id, clock, authorize) {
                Ok(true) => {
                    ended.insert((*id).clone());
                }
                Ok(false) => {}
                Err(error) => {
                    stopped = Some(error);
                    break;
                }
            }
        }
        let mut text = format!("Ended {}.", counted(ended.len(), "idle helper"));
        let kept = wanted.len() - ended.len();
        if let Some(error) = stopped {
            if ended.is_empty() {
                return Err(error.context("Nothing was ended"));
            }
            text += &format!(" Kept {kept}: {error:#}.");
        } else if kept > 0 {
            text += &format!(" Kept {kept} that are in use or have uncommitted changes.");
        }
        {
            let mut state = self.machine.lock();
            state.idle_helpers.retain(|h| !ended.contains(&h.session));
            state.note(clock.now(), text.clone());
        }
        self.machine.publish();
        Ok(text)
    }

    /// An error means that no other may be ended either.
    fn end_if_idle(
        &self,
        sampler: &dyn Sampler,
        id: &SessionId,
        clock: Clock,
        authorize: &dyn Fn() -> Result<()>,
    ) -> Result<bool> {
        self.may_act(authorize)?;
        let idle_ms = self.machine.lock().settings.idle_ms();
        let sessions = self.resting_sessions()?;
        let Some(s) = sessions.iter().find(|s| s.record.id == *id) else {
            return Ok(false);
        };
        if !self.is_idle_helper(s, clock.now(), idle_ms)
            || self.leads_of_busy(&sessions).contains(id)
        {
            return Ok(false);
        }
        let folders = folders_of(&s.record);
        if folders.is_empty() || !folders.iter().all(|dir| sampler.is_clean(dir)) {
            return Ok(false);
        }
        // Listed after git, which can take long.
        let Some(processes) = sampler.processes() else {
            return Ok(false);
        };
        let Some(harmless) = self.nothing_runs(s, &sessions, &processes, clock.now()) else {
            return Ok(false);
        };
        let Some(launch) = self.terminals.launch_of(id) else {
            return Ok(false);
        };
        self.may_act(authorize)?;
        // The wrapper takes it at once or not at all: it asks again within moments.
        for _ in 0..10 {
            {
                // Prompts wait for this gate, so none can come between the last look
                // and the end. Only quick lookups in here.
                let _gate = self.prompt_gate.lock().unwrap_or_else(|p| p.into_inner());
                if !self.still_at_rest(sampler, s, &harmless) {
                    return Ok(false);
                }
                if self.terminals.end_if_attached(&launch) {
                    tracing::info!(session = %id, "ended an idle helper for the owner");
                    return Ok(true);
                }
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        Ok(false)
    }

    /// Nothing has happened to `s` since it was read, and its agent has started
    /// nothing but the `harmless` processes.
    fn still_at_rest(&self, sampler: &dyn Sampler, s: &Rest, harmless: &HashSet<u32>) -> bool {
        let id = &s.record.id;
        if self.has_work_queued(s) || self.terminals.menu_blocks(id) {
            return false;
        }
        let mut left: Vec<u32> = s.record.agent_pid.into_iter().collect();
        while let Some(pid) = left.pop() {
            let Some(children) = sampler.children(pid) else {
                return false;
            };
            if !children.iter().all(|child| harmless.contains(child)) {
                return false;
            }
            left.extend(children);
        }
        let g = self.lock();
        let unchanged = g.store.session(id).ok().flatten().is_some_and(|record| {
            record.last_seq == s.record.last_seq && record.agent_pid == s.record.agent_pid
        });
        unchanged
            && !g.store.has_queued_prompts(id).unwrap_or(true)
            && g.trackers.get(id).is_none_or(|t| is_waiting(t.status()))
    }

    /// **Shut down idle simulators**, after the owner confirmed `wanted` (UDIDs).
    /// Each must have been seen idle until now, and is looked at again right before,
    /// while the queue starts nothing.
    pub(crate) fn shut_down_simulators(
        &self,
        wanted: &[String],
        now: i64,
        authorize: &dyn Fn() -> Result<()>,
    ) -> Result<String> {
        let clock = Clock::starting(now);
        let sampler = self
            .machine
            .sampler()
            .context("The machine watchdog is off.")?;
        let _one = self
            .machine
            .acting
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let wanted: HashSet<&String> = wanted.iter().collect();
        let (mut down, mut used, mut failed) = (Vec::new(), 0, 0);
        let mut stopped = None;
        for udid in wanted {
            // What runs already shows in this look; nothing else can start until the
            // simulator is down.
            let _held = self.workload.hold_starts();
            let processes = sampler.processes();
            let seen = self.look_at_simulators(&*sampler, processes.as_deref(), clock.now());
            // Already gone.
            let Some(s) = seen.iter().find(|s| s.udid == *udid) else {
                continue;
            };
            if s.in_use {
                used += 1;
                continue;
            }
            if let Err(error) = self.may_act(authorize) {
                stopped = Some(error);
                break;
            }
            match sampler.shut_down_simulator(udid) {
                Ok(()) => down.push(udid.clone()),
                Err(error) => {
                    tracing::warn!(%error, simulator = %udid, "couldn't shut a simulator down");
                    failed += 1;
                }
            }
        }
        let mut text = format!("Shut down {}.", counted(down.len(), "simulator"));
        if let Some(error) = stopped {
            if down.is_empty() {
                return Err(error.context("Nothing was shut down"));
            }
            text += &format!(" Stopped there: {error:#}.");
        }
        if used > 0 {
            text += &format!(" Left {used} that may be in use.");
        }
        if failed > 0 {
            text += &format!(" {failed} didn't shut down.");
        }
        {
            let mut state = self.machine.lock();
            state.simulators.retain(|s| !down.contains(&s.udid));
            state.note(clock.now(), text.clone());
        }
        self.machine.publish();
        Ok(text)
    }

    fn machine_notification(&self) -> Notification {
        let state = self.machine.lock();
        let summary = match state.summary() {
            s if s.is_empty() => "recovering".into(),
            s => s,
        };
        let causes = state.health().causes(state.settings.idle_hours);
        let mut body = format!("Mac strained: {summary}. Holding builds.");
        if !causes.is_empty() {
            body += &format!(" Top causes: {}.", causes.join(", "));
        }
        Notification {
            title: "Styrman · Mac strained".into(),
            body,
            session: None,
            category: Some("MACHINE"),
            collapse_id: Some("machine".into()),
            request: None,
        }
    }

    /// Tell the agent behind a hook, once, that the Mac is strained, and once that
    /// it is over. Agents that can't be told in this hook are told in a later one.
    pub(super) fn with_machine_notice(
        &self,
        adapter: &dyn AgentAdapter,
        hook: &RawHook,
        decision: HookDecision,
    ) -> HookDecision {
        let starting = hook.event == "SessionStart";
        if !starting && !matches!(hook.event.as_str(), "PreToolUse" | "UserPromptSubmit") {
            return decision;
        }
        let (level, summary) = {
            let state = self.machine.lock();
            if state.gauge.level == MachineLevel::Ok && state.told.is_empty() {
                return decision;
            }
            (state.gauge.level, state.summary())
        };
        let Some(record) = adapter
            .native_session(hook)
            .and_then(|native| self.lock().store.session_by_native(&native).ok().flatten())
        else {
            return decision;
        };
        // Queued work that already runs has its place: its builds must go on.
        if self
            .workload
            .manages_agent(&record.id, record.cwd.as_deref())
        {
            return decision;
        }
        let told = self.machine.lock().told.get(&record.id).copied();
        let about_a_build = matches!(decision, HookDecision::ToolHint(_));
        let text = if level == MachineLevel::Ok {
            if told.is_none() {
                return decision;
            }
            "Styrman: this Mac has recovered. Builds and other heavy work may start again."
                .to_owned()
        } else if starting || about_a_build || told.is_none_or(|told| told < level) {
            format!(
                "Styrman: this Mac is {} ({summary}). Start nothing heavy now: no builds, test \
                 suites, simulators or new helper sessions. Builds in the queue (`styr turn`) wait \
                 until it recovers; let what already runs finish. Light work is fine. Styrman \
                 tells you when it is over.",
                if level == MachineLevel::Critical {
                    "critically strained"
                } else {
                    "strained"
                }
            )
        } else {
            return decision;
        };
        let told_now = match &decision {
            HookDecision::PassThrough if starting => HookDecision::SessionContext(text),
            HookDecision::PassThrough => HookDecision::ToolHint(text),
            HookDecision::SessionContext(context) => {
                HookDecision::SessionContext(format!("{context}\n\n{text}"))
            }
            HookDecision::ToolHint(hint) => HookDecision::ToolHint(format!("{text}\n\n{hint}")),
            _ => return decision,
        };
        if adapter.render_reply(hook, &told_now).is_none() {
            return decision;
        }
        let mut state = self.machine.lock();
        if level == MachineLevel::Ok {
            state.told.remove(&record.id);
        } else {
            state.told.insert(record.id, level);
        }
        told_now
    }
}

fn folders_of(record: &SessionRecord) -> Vec<PathBuf> {
    let mut folders: Vec<PathBuf> = [&record.cwd, &record.current_cwd]
        .into_iter()
        .flatten()
        .cloned()
        .collect();
    folders.dedup();
    folders
}

/// Look at the causes. While a look is on, another only makes it look once more.
async fn look(daemon: Arc<Daemon>) {
    let Ok(_one) = daemon.machine.looking.try_lock() else {
        daemon.machine.look_again.store(true, Ordering::Relaxed);
        return;
    };
    loop {
        daemon.machine.look_again.store(false, Ordering::Relaxed);
        let d = daemon.clone();
        match tokio::task::spawn_blocking(move || d.machine_look(now_ms())).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!("machine watchdog: {error:#}"),
            Err(error) => tracing::warn!(%error, "machine watchdog stopped looking"),
        }
        if !daemon.machine.look_again.load(Ordering::Relaxed) {
            return;
        }
    }
}

/// Measure folders in a thread of its own that yields the disk and the
/// processor to everything else.
fn measure_folders(daemon: Arc<Daemon>) {
    let measure = move || {
        #[cfg(target_os = "macos")]
        // SAFETY: lowers this thread's own priority, nothing else.
        unsafe {
            libc::setpriority(libc::PRIO_DARWIN_THREAD, 0, libc::PRIO_DARWIN_BG);
        }
        daemon.machine_folders();
    };
    if let Err(error) = std::thread::Builder::new()
        .name("machine-folders".into())
        .spawn(measure)
    {
        tracing::warn!(%error, "couldn't measure the build folders");
    }
}

pub(crate) async fn run(daemon: Arc<Daemon>, mut stop: watch::Receiver<bool>) {
    if daemon.machine.sampler().is_none() {
        return;
    }
    let mut tick = tokio::time::interval(SAMPLE);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = stop.wait_for(|v| *v) => return,
            _ = tick.tick() => {}
        }
        let d = daemon.clone();
        let due = tokio::task::spawn_blocking(move || d.machine_sample(now_ms()))
            .await
            .unwrap_or_default();
        if due.folders {
            measure_folders(daemon.clone());
        }
        // Every time: over its own connection, and with `ps` twice, a look costs about
        // a tenth of a second. `simctl` runs only for a simulator that is new.
        let looking = tokio::spawn(look(daemon.clone()));
        if due.push {
            let d = daemon.clone();
            tokio::spawn(async move {
                // The look goes on by itself if this gives up on it.
                let causes = async {
                    let _ = looking.await;
                    // If one was on already, it looks once more.
                    drop(d.machine.looking.lock().await);
                };
                let _ = tokio::time::timeout(CAUSES_WAIT, causes).await;
                let n = d.machine_notification();
                d.push_to_devices(&n, true).await;
            });
        }
    }
}

#[cfg(any(test, feature = "testkit"))]
impl Daemon {
    /// Watch the machine `sampler` describes instead of the real one.
    #[doc(hidden)]
    pub fn set_machine_sampler(&self, sampler: Arc<dyn Sampler>) {
        self.machine.lock().sampler = Some(sampler);
    }

    /// One sample, as if it were `now`.
    #[doc(hidden)]
    pub fn sample_machine_at(&self, now: i64) {
        self.machine_sample(now);
    }

    /// Hold the daemon's lock until `until` says so or is dropped, like a query on a
    /// stalled disk.
    #[doc(hidden)]
    pub fn stall_until(&self, stalled: &mpsc::Sender<()>, until: &mpsc::Receiver<()>) {
        let _g = self.lock();
        let _ = stalled.send(());
        let _ = until.recv();
    }

    /// One sample and one look, as if it were `now`.
    #[doc(hidden)]
    pub fn watch_machine_at(&self, now: i64) -> Result<()> {
        self.machine_sample(now);
        self.machine_look(now)
    }
}

#[cfg(test)]
#[path = "machine_watch_tests.rs"]
mod tests;
