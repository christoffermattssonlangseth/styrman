//! A health score for every build of the app: a build that drops the phone's
//! connection more often than the one before is caught the same day.
//!
//! - What is counted, per build, device and day (14 days are kept, in
//!   `builds/health.json`): connects, connections that ended while the app was in
//!   the foreground (drops), time connected in the foreground, how long
//!   reconnecting took, pings that got no answer in time, starts, and starts that
//!   ended before the app had settled. Crashes come from the crash reports
//!   (`crashes.rs`) and the watchdog's rollbacks from the install notes; both are
//!   read when the scores are, not stored again.
//! - Which build: the app says in `app_health` (after hello, to a Mac whose hello
//!   said `build_health_supported`). A build is known by its commit when the app
//!   has one, else by its binaries' UUIDs, whose commit the kept symbols
//!   (`styr crashes keep-symbols`) name; else by what the install notes said was
//!   on the phone when it was first seen. An app that never reports is not counted.
//! - A drop: a connection that ends while its app last said it was in the
//!   foreground, unless the same device has another connection by then or the
//!   daemon itself is stopping. And a reconnect the app reports (`reconnect_ms`:
//!   it lost the Mac in the foreground and is back), which is how a drop is seen
//!   when the app is back on a new connection before the Mac has noticed that
//!   the old one is dead. The same drop seen both ways is counted once.
//! - The score is drops per foreground hour, next to the build before it on the
//!   same kind of device (the nearest earlier one with half an hour of use). A
//!   build is **worse** with at least 3 drops at twice the earlier build's rate
//!   and 1 more per hour (4 per hour when there is none to compare with), with
//!   more failed launches than before, or with 2 or more crashes at twice the
//!   rate. Under half an hour in the foreground and not worse: not enough data.
//! - `styr builds` lists them; `styr builds verdict <commit>` exits 0 healthy,
//!   1 worse, 2 not enough data (for the install script, before a build becomes
//!   the known-good one). The owner gets one push when the newest build, first
//!   seen in the last 3 days, is worse.

use super::{Daemon, crashes};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;
use styr_core::builds::AppBuild;
use styr_core::event::now_ms;

/// Days kept.
pub const KEEP_DAYS: i64 = 14;
const DAY_MS: i64 = 86_400_000;
/// How often an open connection's foreground time is written down.
pub const TICK: Duration = Duration::from_secs(60);
/// The most one step adds: a Mac that slept doesn't count the night.
const MAX_STEP_MS: i64 = 3 * 60_000;
/// Foreground time before a build can be called healthy, or be compared with.
pub const MIN_FOREGROUND_MS: i64 = 30 * 60_000;
/// Rates are per at least this long, so two drops in a first minute aren't 120 an hour.
const RATE_FLOOR_MS: i64 = 15 * 60_000;
/// Drops before a build can be called worse for them.
const MIN_DROPS: u32 = 3;
/// Worse: this many times the earlier build's rate ...
const WORSE_RATIO: f64 = 2.0;
/// ... and this many more drops per foreground hour.
const WORSE_MARGIN: f64 = 1.0;
/// With no earlier build to compare with: this many drops per foreground hour.
const WORSE_ALONE: f64 = 4.0;
/// Crashes before a build can be called worse for them.
const MIN_CRASHES: u32 = 2;
/// A build first seen longer ago than this is not news any more: no push.
const FRESH_MS: i64 = 3 * DAY_MS;
/// A push that reached no phone is tried again after this long.
const PUSH_RETRY_MS: i64 = 30 * 60_000;
const CATEGORY: &str = "BUILD_HEALTH";

pub fn folder(data_dir: &Path) -> PathBuf {
    data_dir.join("builds")
}

fn file(data_dir: &Path) -> PathBuf {
    folder(data_dir).join("health.json")
}

// ---- what is kept ----

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Counts {
    #[serde(default)]
    connects: u32,
    #[serde(default)]
    drops: u32,
    #[serde(default)]
    foreground_ms: i64,
    #[serde(default)]
    reconnects: u32,
    #[serde(default)]
    reconnect_ms: u64,
    #[serde(default)]
    reconnect_max_ms: u64,
    #[serde(default)]
    heartbeat_misses: u32,
    #[serde(default)]
    launches: u32,
    #[serde(default)]
    launch_failures: u32,
    #[serde(default)]
    last_ms: i64,
}

impl Counts {
    fn add(&mut self, o: &Counts) {
        self.connects += o.connects;
        self.drops += o.drops;
        self.foreground_ms += o.foreground_ms;
        self.reconnects += o.reconnects;
        self.reconnect_ms += o.reconnect_ms;
        self.reconnect_max_ms = self.reconnect_max_ms.max(o.reconnect_max_ms);
        self.heartbeat_misses += o.heartbeat_misses;
        self.launches += o.launches;
        self.launch_failures += o.launch_failures;
        self.last_ms = self.last_ms.max(o.last_ms);
    }
}

/// One build on one device on one day.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Row {
    build: String,
    device: String,
    /// "iPhone", "iPad" or "Mac".
    app: String,
    /// Days since 1970 (UTC).
    day: i64,
    #[serde(default)]
    n: Counts,
}

/// A build, as the app first described it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Known {
    #[serde(default)]
    version: String,
    #[serde(default)]
    number: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    commit: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    uuids: Vec<String>,
    #[serde(default)]
    built: String,
    #[serde(default)]
    first_seen_ms: i64,
    /// What the install notes said was on the phone when it was first seen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    installed: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct State {
    #[serde(default)]
    builds: BTreeMap<String, Known>,
    #[serde(default)]
    rows: Vec<Row>,
    /// "build/app" the owner was pushed about.
    #[serde(default)]
    alerted: Vec<String>,
}

/// One writer of `health.json` at a time (the daemon; `styr builds` only reads).
static FILE: Mutex<()> = Mutex::new(());

fn read(data_dir: &Path) -> State {
    std::fs::read(file(data_dir))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn change(data_dir: &Path, now: i64, f: impl FnOnce(&mut State)) -> Result<()> {
    let _one = FILE.lock().unwrap_or_else(|p| p.into_inner());
    let before = read(data_dir);
    let mut state = before.clone();
    f(&mut state);
    let oldest = now.div_euclid(DAY_MS) - KEEP_DAYS;
    state.rows.retain(|r| r.day >= oldest);
    let rows = &state.rows;
    state
        .builds
        .retain(|id, _| rows.iter().any(|r| r.build == *id));
    let builds = &state.builds;
    state.alerted.retain(|key| {
        key.rsplit_once('/')
            .is_some_and(|(id, _)| builds.contains_key(id))
    });
    if state == before {
        return Ok(());
    }
    let dir = folder(data_dir);
    std::fs::create_dir_all(&dir)?;
    let tmp = dir.join("health.json.tmp");
    std::fs::write(&tmp, serde_json::to_vec(&state)?)?;
    std::fs::rename(tmp, file(data_dir))?;
    Ok(())
}

fn saved(what: &str, result: Result<()>) {
    if let Err(error) = result {
        tracing::warn!(%error, "build health: {what}");
    }
}

fn counts<'a>(
    state: &'a mut State,
    build: &str,
    device: &str,
    app: &str,
    now: i64,
) -> &'a mut Counts {
    let day = now.div_euclid(DAY_MS);
    let found = state
        .rows
        .iter()
        .position(|r| r.day == day && r.build == build && r.device == device && r.app == app);
    let at = found.unwrap_or_else(|| {
        state.rows.push(Row {
            build: build.to_owned(),
            device: device.to_owned(),
            app: app.to_owned(),
            day,
            n: Counts::default(),
        });
        state.rows.len() - 1
    });
    let n = &mut state.rows[at].n;
    n.last_ms = n.last_ms.max(now);
    n
}

// ---- which build ----

fn is_commit(text: &str) -> bool {
    (4..=40).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_hexdigit())
}

fn clean(text: &str, max: usize) -> String {
    text.chars()
        .filter(|c| !c.is_control())
        .take(max)
        .collect::<String>()
        .trim()
        .to_owned()
}

fn clean_uuids(build: &AppBuild) -> Vec<String> {
    let mut uuids: Vec<String> = build
        .uuids
        .iter()
        .filter(|u| {
            (8..=40).contains(&u.len()) && u.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
        })
        .map(|u| u.to_uppercase())
        .take(8)
        .collect();
    uuids.sort();
    uuids.dedup();
    uuids
}

fn commit_said(build: &AppBuild) -> Option<String> {
    build
        .commit
        .as_deref()
        .map(str::trim)
        .filter(|c| is_commit(c))
        .map(str::to_lowercase)
}

/// What this build's counts are kept under: its commit, its binaries, or its
/// version and build time. None: the app said nothing to tell builds apart by.
fn identity(build: &AppBuild) -> Option<String> {
    if let Some(commit) = commit_said(build) {
        return Some(commit);
    }
    if let Some(uuid) = clean_uuids(build).into_iter().next() {
        return Some(format!("uuid-{uuid}"));
    }
    let built = clean(&build.built, 40);
    (!built.is_empty()).then(|| {
        format!(
            "v{}({}) {built}",
            clean(&build.version, 20),
            clean(&build.number, 20)
        )
        .replace('/', "-")
    })
}

fn app_kind(platform: &str) -> &'static str {
    if platform.contains("Mac") {
        "Mac"
    } else if platform.starts_with("iPad") {
        "iPad"
    } else {
        "iPhone"
    }
}

// ---- open connections (in memory) ----

struct Open {
    data_dir: PathBuf,
    device: String,
    /// The build and the kind of app, once it has said.
    build: Option<(String, &'static str)>,
    foreground: bool,
    /// Foreground time is counted up to here.
    since_ms: i64,
    /// The app is back on a newer connection and has told of losing this one.
    superseded: bool,
}

impl Open {
    fn step(&mut self, now: i64) -> i64 {
        let step = if self.build.is_some() && self.foreground {
            (now - self.since_ms).clamp(0, MAX_STEP_MS)
        } else {
            0
        };
        self.since_ms = now;
        step
    }
}

static OPEN: LazyLock<Mutex<HashMap<u64, Open>>> = LazyLock::new(Default::default);
/// Drops the Mac counted when a connection ended, which the app hasn't told
/// of yet: (data folder, device) → when each was counted.
static DROPPED: LazyLock<Mutex<HashMap<(PathBuf, String), Vec<i64>>>> =
    LazyLock::new(Default::default);
/// The Mac's and the app's view of one drop are at most this far apart (the app
/// finds a dead connection by its next ping, up to half a minute later).
const SAME_DROP_MS: i64 = 45_000;
/// The longest reconnect taken at its word.
const MAX_RECONNECT_MS: u64 = 3_600_000;
/// When this daemon first had a connection, per data folder: a connection the
/// app lost before then was to the daemon before this one (a restart), which
/// is not the build's doing.
static STARTED: LazyLock<Mutex<HashMap<PathBuf, i64>>> = LazyLock::new(Default::default);

/// Count a drop the app reported? Not one the Mac counted when it happened
/// (each of those answers for one report), and not one from before this
/// daemon had connections.
fn fresh_drop(data_dir: &Path, device: &str, now: i64, reconnect_ms: u64) -> bool {
    let lost = now - reconnect_ms.min(MAX_RECONNECT_MS) as i64;
    let started = STARTED
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(data_dir)
        .copied();
    if started.is_none_or(|started| lost < started) {
        return false;
    }
    let mut dropped = DROPPED.lock().unwrap_or_else(|p| p.into_inner());
    let Some(marks) = dropped.get_mut(&(data_dir.to_owned(), device.to_owned())) else {
        return true;
    };
    marks.retain(|&at| now - at <= MAX_RECONNECT_MS as i64 + SAME_DROP_MS);
    match marks.iter().position(|&at| at >= lost - SAME_DROP_MS) {
        Some(same) => {
            marks.remove(same);
            false
        }
        None => true,
    }
}

fn note_drop(data_dir: &Path, device: &str, now: i64) {
    let mut dropped = DROPPED.lock().unwrap_or_else(|p| p.into_inner());
    let marks = dropped
        .entry((data_dir.to_owned(), device.to_owned()))
        .or_default();
    marks.retain(|&at| now - at <= MAX_RECONNECT_MS as i64 + SAME_DROP_MS);
    marks.push(now);
}
static NEXT: AtomicU64 = AtomicU64::new(1);

fn open() -> std::sync::MutexGuard<'static, HashMap<u64, Open>> {
    OPEN.lock().unwrap_or_else(|p| p.into_inner())
}

/// What the app said in `app_health`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    pub build: Option<AppBuild>,
    pub foreground: Option<bool>,
    pub launch: bool,
    pub reconnect_ms: Option<u64>,
    pub heartbeat_misses: Option<u32>,
    pub launch_failures: Option<u32>,
}

/// A device's connection began. Nothing is counted until its app reports.
pub fn connected(data_dir: &Path, device: &str, now: i64) -> u64 {
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    open().insert(
        id,
        Open {
            data_dir: data_dir.to_owned(),
            device: device.to_owned(),
            build: None,
            foreground: false,
            since_ms: now,
            superseded: false,
        },
    );
    STARTED
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .entry(data_dir.to_owned())
        .or_insert(now);
    id
}

/// A binary is built at most this long before the install script notes it ...
const BUILT_BEFORE_INSTALL_MS: i64 = 6 * 3_600_000;
/// ... and its file is at most this much newer than the note (written at install).
const BUILT_AFTER_INSTALL_MS: i64 = 3_600_000;

/// The commit the install notes name for a build first seen now: only the
/// iPhone's (the install script's device), and only when the binary was built
/// for that install. An older binary on another phone is not the commit
/// installed last.
fn installed(data_dir: &Path, app: &str, built: &str, now: i64) -> Option<String> {
    if app != "iPhone" {
        return None;
    }
    let (commit, noted_ms) = crashes::installed_note_at(data_dir, now)?;
    let built =
        time::OffsetDateTime::parse(built.trim(), &time::format_description::well_known::Rfc3339)
            .ok()?;
    let built_ms = (built.unix_timestamp_nanos() / 1_000_000) as i64;
    (noted_ms - BUILT_BEFORE_INSTALL_MS..=noted_ms + BUILT_AFTER_INSTALL_MS)
        .contains(&built_ms)
        .then_some(commit)
}

/// The app's report on a connection. True when it told of a drop not yet counted.
pub fn report(conn: u64, report: &Report, now: i64) -> bool {
    let mut all = open();
    let Some(o) = all.get_mut(&conn) else {
        return false;
    };
    let step = o.step(now);
    let mut first = None;
    if let Some(build) = &report.build
        && let Some(id) = identity(build)
        && o.build.as_ref().is_none_or(|(known, _)| *known != id)
    {
        o.build = Some((id, app_kind(&build.platform)));
        first = Some(build.clone());
    }
    let Some((id, app)) = o.build.clone() else {
        return false;
    };
    if let Some(foreground) = report.foreground {
        o.foreground = foreground;
    }
    let (data_dir, device) = (o.data_dir.clone(), o.device.clone());
    if report.reconnect_ms.is_some() {
        // The app has told of losing what it had before: when the Mac notices
        // that an older connection is dead, that is this same loss.
        for (other, o) in all.iter_mut() {
            if *other < conn && o.data_dir == data_dir && o.device == device {
                o.superseded = true;
            }
        }
    }
    drop(all);
    let dropped = report
        .reconnect_ms
        .is_some_and(|ms| fresh_drop(&data_dir, &device, now, ms));
    let result = change(&data_dir, now, |state| {
        if let Some(build) = &first {
            state.builds.entry(id.clone()).or_insert_with(|| Known {
                version: clean(&build.version, 20),
                number: clean(&build.number, 20),
                commit: commit_said(build),
                uuids: clean_uuids(build),
                built: clean(&build.built, 40),
                first_seen_ms: now,
                installed: installed(&data_dir, app, &build.built, now),
            });
        }
        let n = counts(state, &id, &device, app, now);
        n.foreground_ms += step;
        n.drops += u32::from(dropped);
        if first.is_some() {
            n.connects += 1;
        }
        if report.launch {
            n.launches += 1;
        }
        if let Some(ms) = report.reconnect_ms {
            let ms = ms.min(MAX_RECONNECT_MS);
            n.reconnects += 1;
            n.reconnect_ms += ms;
            n.reconnect_max_ms = n.reconnect_max_ms.max(ms);
        }
        n.heartbeat_misses += report.heartbeat_misses.unwrap_or(0).min(1000);
        n.launch_failures += report.launch_failures.unwrap_or(0).min(20);
    });
    saved("keeping a report", result);
    dropped
}

/// Write an open connection's foreground time down.
pub fn tick(conn: u64, now: i64) {
    let mut all = open();
    let Some(o) = all.get_mut(&conn) else { return };
    let step = o.step(now);
    let (Some((id, app)), true) = (o.build.clone(), step > 0) else {
        return;
    };
    let (data_dir, device) = (o.data_dir.clone(), o.device.clone());
    drop(all);
    let result = change(&data_dir, now, |state| {
        counts(state, &id, &device, app, now).foreground_ms += step;
    });
    saved("keeping foreground time", result);
}

/// A connection ended. `counts_as_drop`: it wasn't the daemon stopping. True when it was
/// a drop (the app was in the foreground and has no other connection).
pub fn disconnected(conn: u64, now: i64, counts_as_drop: bool) -> bool {
    let mut all = open();
    let Some(mut o) = all.remove(&conn) else {
        return false;
    };
    let another = all
        .values()
        .any(|other| other.data_dir == o.data_dir && other.device == o.device);
    drop(all);
    let step = o.step(now);
    let Some((id, app)) = o.build.clone() else {
        return false;
    };
    let dropped = o.foreground && counts_as_drop && !another && !o.superseded;
    if step == 0 && !dropped {
        return false;
    }
    if dropped {
        note_drop(&o.data_dir, &o.device, now);
    }
    let result = change(&o.data_dir, now, |state| {
        let n = counts(state, &id, &o.device, app, now);
        n.foreground_ms += step;
        n.drops += u32::from(dropped);
    });
    saved("keeping a disconnect", result);
    dropped
}

// ---- the scores ----

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Healthy,
    Worse,
    NotEnoughData,
}

impl Verdict {
    /// `styr builds verdict`'s exit code.
    pub fn exit_code(self) -> i32 {
        match self {
            Verdict::Healthy => 0,
            Verdict::Worse => 1,
            Verdict::NotEnoughData => 2,
        }
    }

    pub fn word(self) -> &'static str {
        match self {
            Verdict::Healthy => "healthy",
            Verdict::Worse => "worse",
            Verdict::NotEnoughData => "not enough data",
        }
    }
}

/// One build on one kind of device, over the days kept.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BuildScore {
    /// The commit (8 digits) when known, else a short name for the binary.
    pub build: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// "iPhone", "iPad" or "Mac".
    pub app: String,
    pub version: String,
    pub first_seen_ms: i64,
    pub last_seen_ms: i64,
    /// Devices that ran it.
    pub devices: u32,
    pub connects: u32,
    /// Connections that ended while the app was in the foreground.
    pub drops: u32,
    pub foreground_ms: i64,
    /// None until it has been in the foreground at all.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub drops_per_hour: Option<f64>,
    pub reconnects: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reconnect_avg_ms: Option<u64>,
    pub reconnect_max_ms: u64,
    pub heartbeat_misses: u32,
    pub crashes: u32,
    pub launches: u32,
    /// Starts that ended early, and the watchdog's rollbacks.
    pub launch_failures: u32,
    pub verdict: Verdict,
    /// The verdict in a sentence.
    pub why: String,
    /// The build it was compared with.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous: Option<String>,
    #[serde(skip)]
    id: String,
    #[serde(skip)]
    uuids: Vec<String>,
}

fn short(commit: &str) -> &str {
    &commit[..commit.len().min(8)]
}

fn hours(ms: i64) -> f64 {
    ms.max(RATE_FLOOR_MS) as f64 / 3_600_000.0
}

fn length(ms: i64) -> String {
    let minutes = ms / 60_000;
    if minutes < 90 {
        format!("{minutes} min")
    } else {
        format!("{:.1} h", ms as f64 / 3_600_000.0)
    }
}

/// The verdict on `cur` next to `base` (the build before it with enough use).
fn judge(cur: &BuildScore, base: Option<&BuildScore>) -> (Verdict, String) {
    let rate = cur.drops as f64 / hours(cur.foreground_ms);
    let before = |text: String| match base {
        Some(b) => format!("build {}: {text}", b.build),
        None => "no earlier build to compare with".to_owned(),
    };
    let base_failures = base.map_or(0, |b| b.launch_failures);
    if cur.launch_failures > base_failures {
        let n = cur.launch_failures;
        return (
            Verdict::Worse,
            format!(
                "{n} failed launch{} ({})",
                if n == 1 { "" } else { "es" },
                before(base_failures.to_string())
            ),
        );
    }
    let crash_rate = cur.crashes as f64 / hours(cur.foreground_ms);
    let base_crash_rate = base.map_or(0.0, |b| b.crashes as f64 / hours(b.foreground_ms));
    if cur.crashes >= MIN_CRASHES && crash_rate >= WORSE_RATIO * base_crash_rate {
        return (
            Verdict::Worse,
            format!(
                "{} crashes in {} in the foreground ({})",
                cur.crashes,
                length(cur.foreground_ms),
                before(match base {
                    Some(b) => format!("{} in {}", b.crashes, length(b.foreground_ms)),
                    None => String::new(),
                })
            ),
        );
    }
    let base_rate = base.map(|b| b.drops as f64 / hours(b.foreground_ms));
    let drops = format!(
        "{rate:.1} drops per foreground hour ({})",
        before(format!("{:.1}", base_rate.unwrap_or(0.0)))
    );
    let worse = cur.drops >= MIN_DROPS
        && match base_rate {
            Some(base) => rate >= WORSE_RATIO * base && rate - base >= WORSE_MARGIN,
            None => rate >= WORSE_ALONE,
        };
    if worse {
        (Verdict::Worse, drops)
    } else if cur.foreground_ms < MIN_FOREGROUND_MS {
        (
            Verdict::NotEnoughData,
            format!(
                "{} in the foreground so far ({} needed)",
                length(cur.foreground_ms),
                length(MIN_FOREGROUND_MS)
            ),
        )
    } else {
        (Verdict::Healthy, drops)
    }
}

/// Every build seen in the last 14 days, newest first, each with its verdict.
pub fn scores(data_dir: &Path, mac_dir: Option<&Path>, now: i64) -> Vec<BuildScore> {
    let state = read(data_dir);
    let oldest_day = now.div_euclid(DAY_MS) - KEEP_DAYS;
    let oldest_ms = now - KEEP_DAYS * DAY_MS;
    let mut out: Vec<BuildScore> = vec![];
    let mut totals: Vec<(Counts, Vec<&str>)> = vec![];
    for row in state.rows.iter().filter(|r| r.day >= oldest_day) {
        let at = match out
            .iter()
            .position(|s| s.id == row.build && s.app == row.app)
        {
            Some(at) => at,
            None => {
                let known = state.builds.get(&row.build).cloned().unwrap_or_default();
                let commit = known
                    .commit
                    .clone()
                    .or_else(|| crashes::commit_of(data_dir, &known.uuids))
                    .or_else(|| known.installed.clone());
                let name = match &commit {
                    Some(commit) => short(commit).to_owned(),
                    // "uuid-1A2B3C4D".
                    None => row.build.chars().take(13).collect(),
                };
                out.push(blank(name, commit, &row.app, known.first_seen_ms));
                let s = out.last_mut().expect("just pushed");
                s.version = if known.number.is_empty() {
                    known.version.clone()
                } else {
                    format!("{} ({})", known.version, known.number)
                };
                s.id = row.build.clone();
                s.uuids = known.uuids;
                totals.push((Counts::default(), vec![]));
                out.len() - 1
            }
        };
        let (n, devices) = &mut totals[at];
        n.add(&row.n);
        if !devices.contains(&row.device.as_str()) {
            devices.push(&row.device);
        }
    }
    for (s, (n, devices)) in out.iter_mut().zip(&totals) {
        s.devices = devices.len() as u32;
        s.connects = n.connects;
        s.drops = n.drops;
        s.foreground_ms = n.foreground_ms;
        s.reconnects = n.reconnects;
        s.reconnect_avg_ms = (n.reconnects > 0).then(|| n.reconnect_ms / n.reconnects as u64);
        s.reconnect_max_ms = n.reconnect_max_ms;
        s.heartbeat_misses = n.heartbeat_misses;
        s.launches = n.launches;
        s.launch_failures = n.launch_failures;
        s.last_seen_ms = n.last_ms;
    }
    for crash in crashes::build_crashes(data_dir, mac_dir) {
        if crash.crashed_ms < oldest_ms {
            continue;
        }
        let hit = out.iter_mut().find(|s| {
            s.app == crash.app
                && (crash.uuids.iter().any(|u| s.uuids.iter().any(|own| own.eq_ignore_ascii_case(u)))
                    || matches!((&s.commit, &crash.commit), (Some(a), Some(b)) if crashes::same_build(a, b)))
        });
        if let Some(s) = hit {
            s.crashes += 1;
        }
    }
    // A build the watchdog took off the phone again: a failed launch, also when
    // it never got as far as connecting.
    for note in crashes::installs(data_dir) {
        if note.event != "rolled_back" || note.at_ms < oldest_ms {
            continue;
        }
        let hit = out.iter_mut().find(|s| {
            s.app != "Mac"
                && s.commit
                    .as_deref()
                    .is_some_and(|c| crashes::same_build(c, &note.commit))
        });
        match hit {
            Some(s) => s.launch_failures += 1,
            None => {
                let name = short(&note.commit).to_owned();
                let mut s = blank(name, Some(note.commit.clone()), "iPhone", note.at_ms);
                s.last_seen_ms = note.at_ms;
                s.launch_failures = 1;
                s.id = note.commit.clone();
                out.push(s);
            }
        }
    }
    out.sort_by_key(|s| s.first_seen_ms);
    for at in 0..out.len() {
        let (earlier, rest) = out.split_at_mut(at);
        let cur = &mut rest[0];
        let base = earlier
            .iter()
            .rev()
            .find(|b| b.app == cur.app && b.foreground_ms >= MIN_FOREGROUND_MS);
        let (verdict, why) = judge(cur, base);
        cur.verdict = verdict;
        cur.why = why;
        cur.previous = base.map(|b| b.build.clone());
        cur.drops_per_hour =
            (cur.foreground_ms > 0).then(|| cur.drops as f64 / hours(cur.foreground_ms));
    }
    out.reverse();
    out
}

fn blank(build: String, commit: Option<String>, app: &str, first_seen_ms: i64) -> BuildScore {
    BuildScore {
        build,
        commit,
        app: app.to_owned(),
        version: String::new(),
        first_seen_ms,
        last_seen_ms: first_seen_ms,
        devices: 0,
        connects: 0,
        drops: 0,
        foreground_ms: 0,
        drops_per_hour: None,
        reconnects: 0,
        reconnect_avg_ms: None,
        reconnect_max_ms: 0,
        heartbeat_misses: 0,
        crashes: 0,
        launches: 0,
        launch_failures: 0,
        verdict: Verdict::NotEnoughData,
        why: String::new(),
        previous: None,
        id: String::new(),
        uuids: vec![],
    }
}

/// The verdict on one build, by its commit (or the name `styr builds` shows),
/// on every kind of device or only on `app`: worse if it is worse anywhere,
/// healthy if it is healthy somewhere, else not enough data.
pub fn verdict(
    data_dir: &Path,
    mac_dir: Option<&Path>,
    build: &str,
    app: Option<&str>,
    now: i64,
) -> (Verdict, String) {
    let all = scores(data_dir, mac_dir, now);
    let found: Vec<&BuildScore> = all
        .iter()
        .filter(|s| app.is_none_or(|a| s.app.eq_ignore_ascii_case(a)))
        .filter(|s| {
            s.build.eq_ignore_ascii_case(build)
                || s.commit
                    .as_deref()
                    .is_some_and(|c| crashes::same_build(c, build))
        })
        .collect();
    let said = |s: &BuildScore| format!("{}: {}", s.app, s.why);
    for wanted in [Verdict::Worse, Verdict::Healthy, Verdict::NotEnoughData] {
        if let Some(&s) = found.iter().find(|s| s.verdict == wanted) {
            return (wanted, said(s));
        }
    }
    let whose = app.map(|a| format!(" on {a}")).unwrap_or_default();
    (
        Verdict::NotEnoughData,
        format!("No app has connected with build {build}{whose} in the last {KEEP_DAYS} days."),
    )
}

// ---- the push ----

fn alert_key(s: &BuildScore) -> String {
    format!("{}/{}", s.id, s.app)
}

/// The newest build of each kind of device, if it is worse, fresh, was really
/// used, and the owner hasn't been told.
fn news(data_dir: &Path, mac_dir: Option<&Path>, now: i64) -> Vec<BuildScore> {
    let alerted = read(data_dir).alerted;
    let mut newest: Vec<BuildScore> = vec![];
    // Newest first: the first of each kind is its newest build.
    for s in scores(data_dir, mac_dir, now) {
        if s.devices > 0 && !newest.iter().any(|n| n.app == s.app) {
            newest.push(s);
        }
    }
    newest.retain(|s| {
        s.verdict == Verdict::Worse
            && now - s.first_seen_ms <= FRESH_MS
            && !alerted.contains(&alert_key(s))
    });
    newest
}

fn alert(s: &BuildScore) -> crate::push::Notification {
    crate::push::Notification {
        title: format!("{} build {} is worse", s.app, s.build),
        body: format!("{}. Run styr builds on the Mac for the numbers.", s.why),
        session: None,
        category: Some(CATEGORY),
        collapse_id: Some(format!("build-health-{}", s.build)),
        request: None,
    }
}

/// Pushes tried that reached no phone: (data folder, build/app) → when.
static TRIED: LazyLock<Mutex<HashMap<(PathBuf, String), i64>>> = LazyLock::new(Default::default);

/// When each data folder's builds were last looked at for a push.
static LOOKED: LazyLock<Mutex<HashMap<PathBuf, i64>>> = LazyLock::new(Default::default);
/// A connection that stays open has its builds looked at this often: for a
/// crash report that came in since, or a push that reached no phone.
const LOOK_EVERY_MS: i64 = 10 * 60_000;

impl Daemon {
    /// The app's `app_health` on a connection.
    pub(crate) async fn app_health(self: &Arc<Self>, conn: u64, said: Report) {
        let worth_a_look = said.build.is_some() || said.launch_failures.is_some_and(|n| n > 0);
        let dropped = tokio::task::spawn_blocking(move || report(conn, &said, now_ms()))
            .await
            .unwrap_or(false);
        if worth_a_look || dropped {
            self.build_health_look();
        }
    }

    /// A connection's minute passed.
    pub(crate) async fn build_health_tick(self: &Arc<Self>, conn: u64) {
        let _ = tokio::task::spawn_blocking(move || tick(conn, now_ms())).await;
        let Some(dir) = self.data_dir() else { return };
        let now = now_ms();
        let due = LOOKED
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&dir)
            .is_none_or(|&at| now - at >= LOOK_EVERY_MS);
        if due {
            self.build_health_look();
        }
    }

    /// A connection ended (`stopping`: because the daemon is).
    pub(crate) async fn build_health_disconnected(self: &Arc<Self>, conn: u64, stopping: bool) {
        let dropped = tokio::task::spawn_blocking(move || disconnected(conn, now_ms(), !stopping))
            .await
            .unwrap_or(false);
        if dropped {
            self.build_health_look();
        }
    }

    /// Look for a build to tell the owner about, off the connection's own loop:
    /// reading the crash reports and reaching the push services can take a while,
    /// and the phone's approvals don't wait for it.
    fn build_health_look(self: &Arc<Self>) {
        if let Some(dir) = self.data_dir() {
            LOOKED
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(dir, now_ms());
        }
        let daemon = self.clone();
        tokio::spawn(async move { daemon.build_health_alert().await });
    }

    /// Tell the owner, once, about a fresh build that is clearly worse.
    pub(crate) async fn build_health_alert(self: &Arc<Self>) {
        let Some(dir) = self.data_dir() else { return };
        let now = now_ms();
        let found = {
            let dir = dir.clone();
            tokio::task::spawn_blocking(move || {
                news(&dir, crashes::mac_reports_dir(&dir).as_deref(), now)
            })
            .await
            .unwrap_or_default()
        };
        for s in found {
            let key = (dir.clone(), alert_key(&s));
            {
                let mut tried = TRIED.lock().unwrap_or_else(|p| p.into_inner());
                if tried.get(&key).is_some_and(|&at| now - at < PUSH_RETRY_MS) {
                    continue;
                }
                tried.insert(key.clone(), now);
            }
            let sent = self
                .push_to_devices_filtered(&alert(&s), None, true, |_| true)
                .await
                .iter()
                .any(|(_, r)| *r == crate::push::SendResult::Sent);
            if !sent {
                continue;
            }
            tracing::info!(build = %s.build, app = %s.app, why = %s.why, "told the owner about a worse build");
            let result = change(&dir, now, |state| state.alerted.push(key.1.clone()));
            saved("noting a push", result);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build(uuid: &str) -> AppBuild {
        AppBuild {
            version: "0.1.0".into(),
            number: "1".into(),
            commit: None,
            uuids: vec![uuid.into()],
            built: "2026-12-27T10:00:00Z".into(),
            platform: "iPhone".into(),
        }
    }

    fn hello(uuid: &str) -> Report {
        Report {
            build: Some(build(uuid)),
            foreground: Some(true),
            launch: true,
            ..Default::default()
        }
    }

    const MIN: i64 = 60_000;
    /// A recent start, so nothing is pruned for age.
    const T0: i64 = 20_000 * DAY_MS;

    /// One connection of `minutes` in the foreground, ticked every minute, then
    /// dropped or closed from the background. Returns when it ended.
    fn session(
        dir: &Path,
        device: &str,
        uuid: &str,
        from: i64,
        minutes: i64,
        dropped: bool,
    ) -> i64 {
        let conn = connected(dir, device, from);
        report(conn, &hello(uuid), from);
        for m in 1..=minutes {
            tick(conn, from + m * MIN);
        }
        let end = from + minutes * MIN;
        if !dropped {
            report(
                conn,
                &Report {
                    foreground: Some(false),
                    ..Default::default()
                },
                end,
            );
        }
        assert_eq!(disconnected(conn, end, true), dropped);
        end
    }

    const OLD: &str = "AAAAAAAA-0000-0000-0000-000000000001";
    const NEW: &str = "BBBBBBBB-0000-0000-0000-000000000002";

    #[test]
    fn a_build_is_known_by_commit_then_binaries_then_build_time() {
        let mut b = build("aaaaaaaa-0000-0000-0000-000000000001");
        assert_eq!(identity(&b).unwrap(), format!("uuid-{OLD}"));
        b.commit = Some("1A2B3C4D".into());
        assert_eq!(identity(&b).unwrap(), "1a2b3c4d");
        b.commit = Some("not a commit".into());
        b.uuids = vec!["../../etc".into()];
        assert_eq!(identity(&b).unwrap(), "v0.1.0(1) 2026-12-27T10:00:00Z");
        b.built.clear();
        assert_eq!(identity(&b), None);
        assert_eq!(app_kind("Mac"), "Mac");
        assert_eq!(app_kind("iPad"), "iPad");
        assert_eq!(app_kind("iPhone"), "iPhone");
    }

    #[test]
    fn a_build_that_drops_more_is_worse_than_the_one_before() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        // The old build: two hours, one drop.
        let mut t = session(d, "phone", OLD, T0, 60, false);
        t = session(d, "phone", OLD, t + MIN, 60, true);
        // The new one: 40 minutes, four drops.
        for _ in 0..4 {
            t = session(d, "phone", NEW, t + MIN, 10, true);
        }
        let list = scores(d, None, t);
        assert_eq!(list.len(), 2);
        let (new, old) = (&list[0], &list[1]);
        assert_eq!(
            (old.connects, old.drops, old.foreground_ms),
            (2, 1, 120 * MIN)
        );
        assert_eq!(old.verdict, Verdict::Healthy, "{}", old.why);
        assert_eq!(old.launches, 2);
        assert_eq!(
            (new.drops, new.foreground_ms, new.devices),
            (4, 40 * MIN, 1)
        );
        assert!((new.drops_per_hour.unwrap() - 6.0).abs() < 1e-9);
        assert_eq!(new.verdict, Verdict::Worse);
        assert_eq!(new.previous.as_deref(), Some(old.build.as_str()));
        assert_eq!(
            new.why,
            "6.0 drops per foreground hour (build uuid-AAAAAAAA: 0.5)"
        );
        assert_eq!(verdict(d, None, "uuid-BBBBBBBB", None, t).0.exit_code(), 1);
        assert_eq!(
            verdict(d, None, "uuid-AAAAAAAA", Some("iphone"), t)
                .0
                .exit_code(),
            0
        );
        assert_eq!(
            verdict(d, None, "uuid-AAAAAAAA", Some("Mac"), t)
                .0
                .exit_code(),
            2
        );
        assert_eq!(verdict(d, None, "0123abcd", None, t).0.exit_code(), 2);
        // The owner is told about the new one only.
        let told = news(d, None, t);
        assert_eq!(told.len(), 1);
        assert_eq!(told[0].build, "uuid-BBBBBBBB");
        change(d, t, |s| s.alerted.push(alert_key(&told[0]))).unwrap();
        assert!(news(d, None, t).is_empty(), "once");
    }

    #[test]
    fn a_few_minutes_are_not_enough_and_the_same_rate_is_healthy() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let mut t = session(d, "phone", OLD, T0, 60, true);
        t = session(d, "phone", NEW, t + MIN, 10, true);
        let new = scores(d, None, t).remove(0);
        assert_eq!(new.verdict, Verdict::NotEnoughData, "{}", new.why);
        assert_eq!(new.why, "10 min in the foreground so far (30 min needed)");
        t = session(d, "phone", NEW, t + MIN, 50, false);
        let new = scores(d, None, t).remove(0);
        assert_eq!((new.drops, new.foreground_ms), (1, 60 * MIN));
        assert_eq!(new.verdict, Verdict::Healthy, "{}", new.why);
        assert!(news(d, None, t).is_empty());
    }

    #[test]
    fn only_a_foreground_end_with_no_other_connection_is_a_drop() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        // In the background: not a drop, and no foreground time.
        let conn = connected(d, "phone", T0);
        report(
            conn,
            &Report {
                foreground: Some(false),
                ..hello(OLD)
            },
            T0,
        );
        tick(conn, T0 + MIN);
        assert!(!disconnected(conn, T0 + MIN, true));
        // Replaced by another route: the new connection is there first.
        let first = connected(d, "phone", T0 + 2 * MIN);
        report(first, &hello(OLD), T0 + 2 * MIN);
        let second = connected(d, "phone", T0 + 3 * MIN);
        assert!(!disconnected(first, T0 + 3 * MIN, true));
        report(second, &hello(OLD), T0 + 3 * MIN);
        // The daemon stopping is not the app's doing.
        assert!(!disconnected(second, T0 + 4 * MIN, false));
        // Another device's connection doesn't cover for this one.
        let other = connected(d, "mac", T0 + 5 * MIN);
        let mine = connected(d, "phone", T0 + 5 * MIN);
        report(mine, &hello(OLD), T0 + 5 * MIN);
        assert!(disconnected(mine, T0 + 6 * MIN, true));
        // An app that never reports is not counted at all.
        assert!(!disconnected(other, T0 + 6 * MIN, true));
        let list = scores(d, None, T0 + 6 * MIN);
        assert_eq!(list.len(), 1);
        assert_eq!((list[0].connects, list[0].drops), (4, 1));
        assert_eq!(list[0].foreground_ms, 3 * MIN);
    }

    #[test]
    fn reports_add_up_and_a_sleeping_mac_is_not_foreground_time() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        // The connection it had before, which the Mac hasn't seen end.
        let before = connected(d, "phone", T0 - MIN);
        let conn = connected(d, "phone", T0);
        report(
            conn,
            &Report {
                reconnect_ms: Some(4_000),
                heartbeat_misses: Some(2),
                launch_failures: Some(1),
                ..hello(NEW)
            },
            T0,
        );
        report(
            conn,
            &Report {
                reconnect_ms: Some(2_000),
                heartbeat_misses: Some(1),
                ..Default::default()
            },
            T0 + MIN,
        );
        // Eight hours with no tick.
        tick(conn, T0 + 480 * MIN);
        let s = scores(d, None, T0 + 480 * MIN).remove(0);
        assert_eq!(
            (s.reconnects, s.reconnect_avg_ms, s.reconnect_max_ms),
            (2, Some(3_000), 4_000)
        );
        assert_eq!(
            (s.heartbeat_misses, s.launches, s.launch_failures),
            (3, 1, 1)
        );
        assert_eq!(s.foreground_ms, MIN + MAX_STEP_MS);
        assert_eq!(s.drops, 2, "each reported reconnect was a drop");
        assert_eq!(s.verdict, Verdict::Worse);
        assert_eq!(s.why, "1 failed launch (no earlier build to compare with)");
        disconnected(conn, T0 + 480 * MIN, false);
        disconnected(before, T0 + 480 * MIN, false);
    }

    #[test]
    fn two_losses_close_together_are_two_drops() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let back = |ms| Report {
            reconnect_ms: Some(ms),
            ..hello(OLD)
        };
        // Each time the app is back on a new route before the Mac has seen the
        // old connection end: only the app's word counts them.
        let first = connected(d, "phone", T0);
        report(first, &hello(OLD), T0);
        let second = connected(d, "phone", T0 + 10_000);
        assert!(report(second, &back(2_000), T0 + 10_000));
        let third = connected(d, "phone", T0 + 20_000);
        assert!(report(third, &back(1_000), T0 + 20_000), "another loss");
        // The Mac notices the dead ones later, the last of them with nothing
        // else open: they were counted when the app told of them.
        assert!(!disconnected(first, T0 + 30_000, true));
        let fourth = connected(d, "phone", T0 + 40_000);
        assert!(report(fourth, &back(3_000), T0 + 40_000));
        assert!(!disconnected(third, T0 + 50_000, true));
        assert!(!disconnected(second, T0 + 50_000, true));
        assert!(!disconnected(fourth, T0 + 60_000, false));
        assert!(!disconnected(fourth, T0 + 60_000, true), "gone already");
        let s = scores(d, None, T0 + MIN).remove(0);
        assert_eq!((s.connects, s.drops, s.reconnects), (4, 3, 3));
    }

    #[test]
    fn a_daemon_restart_is_not_the_apps_drop() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        // The daemon is new (no connection yet); the app lost the one before
        // it 8 seconds ago, in the foreground, and says so.
        let conn = connected(d, "phone", T0);
        let said = Report {
            reconnect_ms: Some(8_000),
            ..hello(NEW)
        };
        assert!(!report(conn, &said, T0 + 100));
        let s = scores(d, None, T0 + MIN).remove(0);
        assert_eq!((s.drops, s.reconnects, s.reconnect_max_ms), (0, 1, 8_000));
        // A loss after that is the app's.
        assert!(disconnected(conn, T0 + MIN, true));
        let again = connected(d, "phone", T0 + MIN + 5_000);
        assert!(
            !report(again, &said, T0 + MIN + 5_000),
            "the Mac counted it"
        );
        let last = connected(d, "phone", T0 + 2 * MIN);
        let said = Report {
            reconnect_ms: Some(1_000),
            ..hello(NEW)
        };
        assert!(report(last, &said, T0 + 2 * MIN));
        assert_eq!(scores(d, None, T0 + 2 * MIN).remove(0).drops, 2);
        disconnected(again, T0 + 3 * MIN, false);
        disconnected(last, T0 + 3 * MIN, false);
    }

    #[test]
    fn the_installed_commit_is_for_the_iphone_binary_built_for_it() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        crashes::note_install(d, "installed", "cccc3333", None).unwrap();
        let now = now_ms();
        let at = |ms: i64| {
            time::OffsetDateTime::from_unix_timestamp_nanos(ms as i128 * 1_000_000)
                .unwrap()
                .format(&time::format_description::well_known::Rfc3339)
                .unwrap()
        };
        let fresh = at(now - 10 * MIN);
        assert_eq!(
            installed(d, "iPhone", &fresh, now + 1).as_deref(),
            Some("cccc3333")
        );
        // An iPad, or a phone still on a binary from last week: not that commit.
        assert_eq!(installed(d, "iPad", &fresh, now + 1), None);
        assert_eq!(installed(d, "Mac", &fresh, now + 1), None);
        assert_eq!(installed(d, "iPhone", &at(now - 7 * DAY_MS), now + 1), None);
        assert_eq!(installed(d, "iPhone", "", now + 1), None);
        // A pasted name that is no commit finds nothing, and doesn't panic.
        assert_eq!(verdict(d, None, "1234567é", None, now).0.exit_code(), 2);
        assert!(!crashes::same_build("1234567é", "12345678"));
    }

    #[test]
    fn a_drop_seen_by_the_mac_and_told_by_the_app_is_counted_once() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let back = |ms| Report {
            reconnect_ms: Some(ms),
            ..hello(OLD)
        };
        // The phone's network went: the app is back on a new connection before
        // the Mac has noticed that the old one is dead.
        let first = connected(d, "phone", T0);
        assert!(!report(first, &hello(OLD), T0));
        let second = connected(d, "phone", T0 + MIN);
        assert!(report(second, &back(5_000), T0 + MIN));
        assert!(!disconnected(first, T0 + 2 * MIN, true), "the same drop");
        // The Mac saw this one end: the app's word on it adds nothing.
        assert!(disconnected(second, T0 + 3 * MIN, true));
        let third = connected(d, "phone", T0 + 3 * MIN + 10_000);
        assert!(!report(third, &back(9_000), T0 + 3 * MIN + 10_000));
        let s = scores(d, None, T0 + 4 * MIN).remove(0);
        assert_eq!((s.connects, s.drops, s.reconnects), (3, 2, 2));
        disconnected(third, T0 + 4 * MIN, false);
    }

    #[test]
    fn fourteen_days_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        session(d, "phone", OLD, T0, 40, false);
        let later = T0 + 10 * DAY_MS;
        session(d, "phone", NEW, later, 40, false);
        assert_eq!(scores(d, None, later + 40 * MIN).len(), 2);
        // Writing on day 16 drops the first build's rows, and the build with them.
        let last = T0 + 16 * DAY_MS;
        session(d, "phone", NEW, last, 1, false);
        let state = read(d);
        assert_eq!(state.builds.len(), 1);
        assert!(state.rows.iter().all(|r| r.build == format!("uuid-{NEW}")));
        assert_eq!(scores(d, None, last + MIN).len(), 1);
    }

    #[test]
    fn crashes_and_rollbacks_count_for_their_build() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        // The phone ran the old build fine; the install notes name both.
        crashes::note_install(d, "installed", "aaaa1111", None).unwrap();
        // Built for that install, a few minutes before it.
        let from = now_ms();
        let built =
            time::OffsetDateTime::from_unix_timestamp_nanos((from - 5 * MIN) as i128 * 1_000_000)
                .unwrap()
                .format(&time::format_description::well_known::Rfc3339)
                .unwrap();
        let conn = connected(d, "phone", from);
        let mut said = hello(OLD);
        said.build.as_mut().unwrap().built = built;
        report(conn, &said, from);
        for m in 1..=40 {
            tick(conn, from + m * MIN);
        }
        let t = from + 40 * MIN;
        let away = Report {
            foreground: Some(false),
            ..Default::default()
        };
        report(conn, &away, t);
        assert!(!disconnected(conn, t, true));
        crashes::note_install(d, "installed", "bbbb2222", None).unwrap();
        crashes::note_install(d, "rolled_back", "bbbb2222", Some("aaaa1111")).unwrap();
        let list = scores(d, None, t.max(now_ms()));
        assert_eq!(list.len(), 2);
        let (new, old) = (&list[0], &list[1]);
        assert_eq!(
            (old.build.as_str(), old.verdict),
            ("aaaa1111", Verdict::Healthy)
        );
        assert_eq!(
            (new.build.as_str(), new.launch_failures, new.devices),
            ("bbbb2222", 1, 0)
        );
        assert_eq!(new.verdict, Verdict::Worse);
        assert_eq!(new.why, "1 failed launch (build aaaa1111: 0)");
        assert_eq!(
            verdict(d, None, "bbbb2222", None, now_ms()).0.exit_code(),
            1
        );
        assert_eq!(
            verdict(d, None, "aaaa1111", None, now_ms()).0.exit_code(),
            0
        );
        // It never connected: the install script said so already, no push.
        assert!(news(d, None, now_ms()).is_empty());
    }

    #[test]
    fn two_crashes_in_a_new_build_are_worse() {
        let old = BuildScore {
            foreground_ms: 600 * MIN,
            crashes: 1,
            ..blank("old".into(), None, "iPhone", 0)
        };
        let mut new = BuildScore {
            foreground_ms: 60 * MIN,
            crashes: 1,
            ..blank("new".into(), None, "iPhone", 1)
        };
        assert_eq!(
            judge(&new, Some(&old)).0,
            Verdict::Healthy,
            "one crash decides nothing"
        );
        new.crashes = 2;
        let (verdict, why) = judge(&new, Some(&old));
        assert_eq!(verdict, Verdict::Worse);
        assert_eq!(
            why,
            "2 crashes in 60 min in the foreground (build old: 1 in 10.0 h)"
        );
    }
}
