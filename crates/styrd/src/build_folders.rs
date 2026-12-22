//! Build and scratch folders for sessions Styrman starts in a git worktree.
//!
//! Each gets `<root>/<session>/` and is told to build there (`CARGO_TARGET_DIR`,
//! `STYRMAN_SCRATCH_DIR`). The daemon removes the folder once the session has
//! ended, and empties it when the session has been idle for a day or the disk is
//! low. Only folders recorded here are ever touched: each is checked to be the
//! very directory Styrman made (same device and inode, never a symlink), nothing
//! is removed while its session works or a process uses it, and symlinks inside
//! are removed without being followed.

use std::{
    collections::{BTreeMap, HashSet},
    fs,
    os::unix::{
        ffi::OsStringExt,
        fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, MutexGuard},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use styr_core::{SessionStatus, event::now_ms, ids::SessionId};
use tokio::sync::watch;

use super::Daemon;

const META_KEY: &str = "build_folders";
const SWEEP: Duration = Duration::from_secs(60);
const IDLE_MS: i64 = 24 * 60 * 60 * 1000;
const MIN_FREE: u64 = 20_000_000_000;
const TARGET: &str = "target";
const SCRATCH: &str = "scratch";

/// What Styrman made for one session.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Folder {
    path: PathBuf,
    dev: u64,
    ino: u64,
    /// Terminals started with this folder in their environment. A `/clear` or
    /// fork continues in one under a new session, which then uses the folder too.
    launches: Vec<String>,
    created_ms: i64,
}

/// Session id → its folder.
type Registry = BTreeMap<String, Folder>;

/// What a sweep asks the machine.
pub(crate) trait Host {
    fn free_bytes(&self, root: &Path) -> Option<u64>;
    /// Which of `dirs` some process is using; `None` if that can't be told, and
    /// then nothing is removed.
    fn in_use(&self, dirs: &[PathBuf]) -> Option<HashSet<PathBuf>>;
}

#[derive(Default)]
struct State {
    root: Option<PathBuf>,
    /// Folders being removed right now.
    deleting: HashSet<String>,
    bytes: Option<u64>,
}

#[derive(Default)]
pub(crate) struct BuildFolders {
    state: Mutex<State>,
    removed: Condvar,
    sweeping: Mutex<()>,
}

impl BuildFolders {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Turn build folders on, under `root` (made when first needed).
    pub(crate) fn configure(&self, root: PathBuf) {
        self.lock().root = Some(root);
    }

    /// Bytes in all recorded folders, as of the last sweep.
    pub(crate) fn bytes(&self) -> Option<u64> {
        self.lock().bytes
    }
}

/// `cwd` is inside a linked git worktree (not a main checkout or a submodule).
fn in_worktree(cwd: &Path) -> bool {
    for dir in cwd.ancestors() {
        let git = dir.join(".git");
        let Ok(meta) = fs::symlink_metadata(&git) else {
            continue;
        };
        return meta.is_file()
            && fs::read_to_string(git).is_ok_and(|text| {
                text.strip_prefix("gitdir:")
                    .is_some_and(|path| path.contains("/worktrees/"))
            });
    }
    false
}

/// The root as a real directory of ours that others can't write to.
fn prepare_root(root: &Path) -> Result<PathBuf> {
    match fs::DirBuilder::new().mode(0o700).create(root) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e).context(format!("creating {}", root.display())),
    }
    let meta = fs::symlink_metadata(root)?;
    // SAFETY: geteuid has no preconditions.
    let me = unsafe { libc::geteuid() };
    ensure!(
        meta.is_dir() && meta.uid() == me,
        "{} isn't a folder of yours",
        root.display()
    );
    fs::set_permissions(root, fs::Permissions::from_mode(0o700))?;
    Ok(root.canonicalize()?)
}

/// Still the directory Styrman made, directly under `root`.
fn is_ours(root: &Path, id: &str, folder: &Folder) -> bool {
    folder.path.parent() == Some(root)
        && folder.path.file_name().is_some_and(|name| name == id)
        && fs::symlink_metadata(&folder.path)
            .is_ok_and(|m| m.is_dir() && m.dev() == folder.dev && m.ino() == folder.ino)
}

/// Disk space of the files under `dir` (symlinks not followed, hard links once).
fn size(dir: &Path) -> u64 {
    let mut seen = HashSet::new();
    let mut left = vec![dir.to_path_buf()];
    let mut total = 0_u64;
    while let Some(dir) = left.pop() {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(meta) = fs::symlink_metadata(entry.path()) else {
                continue;
            };
            if meta.is_dir() {
                left.push(entry.path());
            } else if meta.nlink() < 2 || seen.insert((meta.dev(), meta.ino())) {
                total = total.saturating_add(meta.blocks().saturating_mul(512));
            }
        }
    }
    total
}

/// Remove what is inside `dir`, keeping `dir` itself.
fn empty(dir: &Path) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if fs::symlink_metadata(&path)?.is_dir() {
            fs::remove_dir_all(&path)?;
        } else {
            fs::remove_file(&path)?;
        }
    }
    Ok(())
}

fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
}

/// What a sweep knows about one folder's sessions.
struct Use {
    working: bool,
    ended: bool,
    last_active: i64,
}

impl Daemon {
    fn registry(&self) -> Result<Registry> {
        Ok(match self.lock().store.meta(META_KEY)? {
            Some(json) => serde_json::from_str(&json).context("reading the build folder record")?,
            None => Registry::new(),
        })
    }

    fn save_registry(&self, registry: &Registry) -> Result<()> {
        let json = serde_json::to_string(registry)?;
        self.lock().store.set_meta(META_KEY, &json)
    }

    /// `command` with the session's build folder in its environment, when `cwd`
    /// is a worktree. A folder that can't be made never stops the launch.
    pub(crate) fn with_build_folder(
        &self,
        session: &SessionId,
        cwd: &Path,
        launch: &str,
        command: String,
    ) -> String {
        if !in_worktree(cwd) {
            return command;
        }
        match self.make_build_folder(session, launch) {
            Ok(Some(dir)) => format!(
                "CARGO_TARGET_DIR={} STYRMAN_SCRATCH_DIR={} {command}",
                shell_quote(&dir.join(TARGET)),
                shell_quote(&dir.join(SCRATCH)),
            ),
            Ok(None) => command,
            Err(e) => {
                tracing::warn!(%session, "no build folder: {e:#}");
                command
            }
        }
    }

    fn make_build_folder(&self, session: &SessionId, launch: &str) -> Result<Option<PathBuf>> {
        let id = session.as_str();
        ensure!(
            !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric()),
            "unexpected session id"
        );
        let mut state = self.builds.lock();
        while state.deleting.contains(id) {
            state = self
                .builds
                .removed
                .wait(state)
                .unwrap_or_else(|p| p.into_inner());
        }
        let Some(root) = state.root.clone() else {
            return Ok(None);
        };
        let root = prepare_root(&root)?;
        let path = root.join(id);
        let mut registry = self.registry()?;
        let known = registry.get(id).filter(|f| is_ours(&root, id, f)).cloned();
        let mut folder = match known {
            Some(folder) => folder,
            None => {
                // Fails if something is already there: that isn't ours to adopt.
                fs::DirBuilder::new()
                    .mode(0o700)
                    .create(&path)
                    .with_context(|| format!("creating {}", path.display()))?;
                let meta = fs::symlink_metadata(&path)?;
                Folder {
                    path: path.clone(),
                    dev: meta.dev(),
                    ino: meta.ino(),
                    launches: Vec::new(),
                    created_ms: now_ms(),
                }
            }
        };
        folder.launches.push(launch.to_owned());
        folder.created_ms = now_ms();
        registry.insert(id.to_owned(), folder);
        self.save_registry(&registry)?;
        for name in [TARGET, SCRATCH] {
            match fs::DirBuilder::new().mode(0o700).create(path.join(name)) {
                Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => return Err(e.into()),
                _ => {}
            }
        }
        Ok(Some(path))
    }

    /// Who uses the folder now: its session, and any that continued in its terminal.
    fn build_use(&self, id: &str, folder: &Folder) -> Result<Use> {
        let mut sessions = HashSet::from([SessionId::from(id)]);
        {
            let g = self.lock();
            for launch in &folder.launches {
                sessions.extend(g.store.sessions_of_launch(launch)?);
            }
        }
        for launch in &folder.launches {
            sessions.extend(self.terminals.sessions_of(launch));
        }
        let mut found = Use {
            working: false,
            ended: !folder
                .launches
                .iter()
                .any(|launch| self.terminals.launch_is_live(launch)),
            last_active: folder.created_ms,
        };
        for session in sessions {
            let Some(summary) = self.summary(&session)? else {
                continue;
            };
            found.working |= matches!(
                summary.status,
                SessionStatus::Working | SessionStatus::NeedsApproval
            );
            found.ended &= summary.status == SessionStatus::Done;
            found.last_active = found.last_active.max(summary.updated_ms);
        }
        // A working session is never over, however its terminal looks.
        found.ended &= !found.working;
        Ok(found)
    }

    /// Remove ended sessions' folders, empty those idle for a day, and while the
    /// disk is low empty the others that aren't working, oldest idle first.
    pub(crate) fn sweep_build_folders(&self, now: i64, host: &dyn Host) -> Result<()> {
        let _one = self
            .builds
            .sweeping
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (root, registry) = {
            let state = self.builds.lock();
            let Some(root) = state.root.clone() else {
                return Ok(());
            };
            (root, self.registry()?)
        };
        if registry.is_empty() {
            self.builds.lock().bytes = Some(0);
            return Ok(());
        }
        let root = prepare_root(&root)?;

        let mut gone = Vec::new();
        let mut candidates = Vec::new();
        let mut total = 0_u64;
        for (id, folder) in &registry {
            if !is_ours(&root, id, folder) {
                // Removed or replaced by someone else: forget it, touch nothing.
                gone.push(id.clone());
                continue;
            }
            let bytes = size(&folder.path);
            total = total.saturating_add(bytes);
            let found = self.build_use(id, folder)?;
            if !found.working && (found.ended || bytes > 0) {
                candidates.push((found, bytes, id.clone(), folder.clone()));
            }
        }
        if !gone.is_empty() {
            let _state = self.builds.lock();
            let mut latest = self.registry()?;
            for id in gone {
                if latest.get(&id).is_some_and(|f| !is_ours(&root, &id, f)) {
                    latest.remove(&id);
                }
            }
            self.save_registry(&latest)?;
        }

        candidates.sort_by_key(|(found, ..)| (!found.ended, found.last_active));
        let low = || host.free_bytes(&root).is_some_and(|free| free < MIN_FREE);
        let due = |found: &Use| found.ended || now.saturating_sub(found.last_active) > IDLE_MS;
        if candidates.iter().any(|(found, ..)| due(found)) || (!candidates.is_empty() && low()) {
            let dirs: Vec<_> = candidates.iter().map(|c| c.3.path.clone()).collect();
            if let Some(used) = host.in_use(&dirs) {
                for (found, bytes, id, folder) in &candidates {
                    if used.contains(&folder.path) || !(due(found) || low()) {
                        continue;
                    }
                    match self.remove_build_folder(&root, id, folder) {
                        Ok(true) => total = total.saturating_sub(*bytes),
                        Ok(false) => {}
                        Err(e) => {
                            tracing::warn!(path = %folder.path.display(), "not cleaned: {e:#}")
                        }
                    }
                }
            }
        }
        self.builds.lock().bytes = Some(total);
        Ok(())
    }

    /// Remove an ended session's folder, or empty a live one's. `false` if it
    /// started working or changed since the sweep looked.
    fn remove_build_folder(&self, root: &Path, id: &str, seen: &Folder) -> Result<bool> {
        {
            let mut state = self.builds.lock();
            let current = self.registry()?;
            if current
                .get(id)
                .is_none_or(|f| f.launches != seen.launches || !is_ours(root, id, f))
            {
                return Ok(false);
            }
            state.deleting.insert(id.to_owned());
        }
        let result = (|| {
            let found = self.build_use(id, seen)?;
            if found.working {
                return Ok(false);
            }
            if found.ended {
                fs::remove_dir_all(&seen.path)?;
                let _state = self.builds.lock();
                let mut registry = self.registry()?;
                registry.remove(id);
                self.save_registry(&registry)?;
                tracing::info!(path = %seen.path.display(), "removed an ended session's build folder");
            } else {
                empty(&seen.path)?;
                for name in [TARGET, SCRATCH] {
                    fs::DirBuilder::new()
                        .mode(0o700)
                        .create(seen.path.join(name))?;
                }
                tracing::info!(path = %seen.path.display(), "emptied an idle session's build folder");
            }
            Ok(true)
        })();
        self.builds.lock().deleting.remove(id);
        self.builds.removed.notify_all();
        result
    }
}

struct SystemHost;

impl Host for SystemHost {
    fn free_bytes(&self, root: &Path) -> Option<u64> {
        crate::workload::free_bytes(root)
    }

    fn in_use(&self, dirs: &[PathBuf]) -> Option<HashSet<PathBuf>> {
        let mut paths = open_paths()?;
        let ps = std::process::Command::new("/bin/ps")
            .args(["-axww", "-o", "command="])
            .output()
            .ok()
            .filter(|out| out.status.success())?;
        let commands = String::from_utf8_lossy(&ps.stdout);
        // The shell (or tmux server) that started a session has the folder in its
        // command line only as the environment it set: that isn't using it.
        let commands: Vec<&str> = commands
            .lines()
            .filter(|line| !line.contains("CARGO_TARGET_DIR="))
            .collect();
        paths.sort();
        Some(
            dirs.iter()
                .filter(|dir| {
                    let name = dir.to_string_lossy();
                    paths.iter().any(|path| path.starts_with(dir))
                        || commands.iter().any(|line| line.contains(name.as_ref()))
                })
                .cloned()
                .collect(),
        )
    }
}

/// Files and working directories that processes have open.
fn open_paths() -> Option<Vec<PathBuf>> {
    if cfg!(target_os = "linux") {
        let mut paths = Vec::new();
        for process in fs::read_dir("/proc").ok()?.flatten() {
            let dir = process.path();
            paths.extend(fs::read_link(dir.join("cwd")).ok());
            paths.extend(fs::read_link(dir.join("exe")).ok());
            if let Ok(fds) = fs::read_dir(dir.join("fd")) {
                paths.extend(fds.flatten().filter_map(|fd| fs::read_link(fd.path()).ok()));
            }
        }
        return Some(paths);
    }
    // lsof exits non-zero over files it may not inspect, so judge it by its output.
    let out = std::process::Command::new("/usr/sbin/lsof")
        .args(["-nP", "-Fn"])
        .output()
        .ok()
        .filter(|out| !out.stdout.is_empty())?;
    Some(
        out.stdout
            .split(|b| *b == b'\n')
            .filter_map(|line| line.strip_prefix(b"n/"))
            .map(|rest| {
                let mut path = vec![b'/'];
                path.extend_from_slice(rest);
                PathBuf::from(std::ffi::OsString::from_vec(path))
            })
            .collect(),
    )
}

pub(crate) async fn run(daemon: Arc<Daemon>, mut stop: watch::Receiver<bool>) {
    // The first sweep waits, so terminals can reattach after a restart.
    let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + SWEEP, SWEEP);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = stop.wait_for(|v| *v) => return,
            _ = tick.tick() => {}
        }
        let d = daemon.clone();
        let _ = tokio::task::spawn_blocking(move || {
            if let Err(e) = d.sweep_build_folders(now_ms(), &SystemHost) {
                tracing::warn!("cleaning build folders: {e:#}");
            }
        })
        .await;
    }
}

#[cfg(test)]
#[path = "build_folders/tests.rs"]
mod tests;
