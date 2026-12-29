//! Build and scratch folders for sessions Styrman starts in a git worktree.
//!
//! Each gets `<root>/<session>/` and is told to build there (`CARGO_TARGET_DIR`,
//! `STYRMAN_SCRATCH_DIR`). The daemon removes the folder once the session has
//! ended, and empties it when the session has been idle for a day or the disk is
//! low. Only folders recorded here are ever touched. To remove one, it is opened
//! without following symlinks and checked on that handle to be the directory
//! Styrman made (same device and inode, its marker file inside), moved aside so
//! nothing new can reach it, checked again for processes using it, and emptied
//! through the same handle. Whenever that can't be told for sure, it stays.

use std::{
    collections::{BTreeMap, HashSet},
    ffi::{CStr, CString},
    fs::{self, File},
    io::{Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{
            ffi::{OsStrExt, OsStringExt},
            fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
        },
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
/// In each folder, naming the session it was made for.
const MARKER: &str = ".styrman-folder";
/// In the root, so only a folder Styrman made (or found empty) is used as one.
const ROOT_MARKER: &str = ".styrman-build-root";

/// What Styrman made for one session.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Folder {
    session: String,
    path: PathBuf,
    dev: u64,
    ino: u64,
    /// Terminals started with this folder in their environment. A `/clear` or
    /// fork continues in one under a new session, which then uses the folder too.
    launches: Vec<String>,
    created_ms: i64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Registry {
    /// Session id → its folder.
    folders: BTreeMap<String, Folder>,
    /// Folder name → a folder moved aside to be removed once nothing uses it.
    trash: BTreeMap<String, Folder>,
}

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

/// The root as a real directory of ours that others can't write to. An existing
/// folder is used only if Styrman made it or it is empty; its mode is left alone.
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
        meta.is_dir() && meta.uid() == me && meta.mode() & 0o022 == 0,
        "{} isn't a folder only you can write to",
        root.display()
    );
    let marker = root.join(ROOT_MARKER);
    if !fs::symlink_metadata(&marker).is_ok_and(|m| m.is_file() && m.uid() == me) {
        let lost = fs::read_dir(root)?.next().is_some();
        ensure!(
            !lost || only_our_folders(root, me)?,
            "{} already holds files Styrman didn't put there",
            root.display()
        );
        if lost {
            // Only the root's marker went missing; without this, cleaning would stop
            // for good. Everything there is still one of ours.
            tracing::info!(root = %root.display(), "build folders' root marker was missing; restored");
        }
        write_new(&marker, "")?;
    }
    Ok(root.canonicalize()?)
}

/// Every entry is one of our session folders (holds our marker), or an empty
/// folder of ours: nothing someone else put there.
fn only_our_folders(root: &Path, me: u32) -> Result<bool> {
    for entry in fs::read_dir(root)? {
        let path = entry?.path();
        let meta = fs::symlink_metadata(&path)?;
        let ours = meta.is_dir()
            && meta.uid() == me
            && (fs::symlink_metadata(path.join(MARKER)).is_ok_and(|m| m.is_file() && m.uid() == me)
                || fs::read_dir(&path)?.next().is_none());
        if !ours {
            return Ok(false);
        }
    }
    Ok(true)
}

fn write_new(path: &Path, text: &str) -> Result<()> {
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?
        .write_all(text.as_bytes())?;
    Ok(())
}

/// Make a session's folder; fails if anything is already at `path`.
fn create_folder(path: &Path, session: &str) -> Result<(u64, u64)> {
    fs::DirBuilder::new()
        .mode(0o700)
        .create(path)
        .with_context(|| format!("creating {}", path.display()))?;
    let meta = fs::symlink_metadata(path)?;
    write_new(&path.join(MARKER), session)?;
    Ok((meta.dev(), meta.ino()))
}

/// A handle on `folder`, if what is at its path is still what Styrman made:
/// checked on the handle itself, which is what gets emptied.
fn open_ours(root: &Path, name: &str, folder: &Folder) -> Option<File> {
    if folder.path.parent() != Some(root) || folder.path.file_name()? != name {
        return None;
    }
    let dir = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(&folder.path)
        .ok()?;
    let meta = dir.metadata().ok()?;
    if meta.dev() != folder.dev || meta.ino() != folder.ino {
        return None;
    }
    let marker = open_at(&dir, &CString::new(MARKER).ok()?, libc::O_NONBLOCK).ok()?;
    let mut owner = String::new();
    marker.take(128).read_to_string(&mut owner).ok()?;
    (owner == folder.session).then_some(dir)
}

fn open_at(dir: &File, name: &CStr, flags: i32) -> std::io::Result<File> {
    let flags = flags | libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: dir is an open descriptor and name is NUL terminated.
    let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: openat returned a new descriptor that nothing else owns.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn unlink_at(dir: &File, name: &CStr, flags: i32) -> std::io::Result<()> {
    // SAFETY: dir is an open descriptor and name is NUL terminated.
    if unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), flags) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// The names in an open directory.
fn names(dir: &File) -> std::io::Result<Vec<CString>> {
    // fdopendir takes over its descriptor, so give it a fresh one of its own.
    let own = open_at(dir, c".", libc::O_DIRECTORY)?;
    // SAFETY: own is an open directory.
    let stream = unsafe { libc::fdopendir(own.as_raw_fd()) };
    if stream.is_null() {
        return Err(std::io::Error::last_os_error());
    }
    std::mem::forget(own);
    let mut names = Vec::new();
    loop {
        // SAFETY: stream is open; the entry is copied before the next call.
        let entry = unsafe { libc::readdir(stream) };
        if entry.is_null() {
            break;
        }
        // SAFETY: d_name is NUL terminated.
        let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
        if name != c"." && name != c".." {
            names.push(name.to_owned());
        }
    }
    // SAFETY: stream is open and not used again.
    unsafe { libc::closedir(stream) };
    Ok(names)
}

/// Remove what is inside the open directory, never leaving it: symlinks are
/// removed as links, and other file systems are not entered.
fn remove_contents(dir: &File, dev: u64, keep: Option<&CStr>) -> Result<()> {
    for name in names(dir)? {
        if keep == Some(name.as_c_str()) {
            continue;
        }
        // Unlinking only fails like this for a directory, which is then opened
        // without following whatever may have taken its place.
        if unlink_at(dir, &name, 0).is_ok() {
            continue;
        }
        let child = open_at(dir, &name, libc::O_DIRECTORY)?;
        ensure!(
            child.metadata()?.dev() == dev,
            "something is mounted inside"
        );
        remove_contents(&child, dev, None)?;
        unlink_at(dir, &name, libc::AT_REMOVEDIR)?;
    }
    Ok(())
}

/// Delete a folder moved aside, through the handle it was checked on.
fn destroy(root: &Path, dir: &File, folder: &Folder) -> Result<()> {
    let marker = CString::new(MARKER)?;
    remove_contents(dir, folder.dev, Some(&marker))?;
    // The marker goes last, so a removal cut short can be picked up again.
    unlink_at(dir, &marker, 0)?;
    // Only an empty directory can go this way, whatever is at the path by now.
    if folder.path.parent() == Some(root) {
        fs::remove_dir(&folder.path)?;
    }
    Ok(())
}

/// Take away a just-made folder that nothing has been put in; `false` if it has.
fn remove_pristine(path: &Path) -> bool {
    let Ok(entries) = fs::read_dir(path) else {
        return false;
    };
    let pristine = entries.flatten().all(|entry| {
        let name = entry.file_name();
        name == MARKER
            || ((name == TARGET || name == SCRATCH)
                && fs::read_dir(entry.path()).is_ok_and(|mut d| d.next().is_none()))
    });
    if pristine {
        let _ = fs::remove_dir(path.join(TARGET));
        let _ = fs::remove_dir(path.join(SCRATCH));
        let _ = fs::remove_file(path.join(MARKER));
        let _ = fs::remove_dir(path);
    }
    pristine
}

fn make_subfolders(path: &Path) -> Result<()> {
    for name in [TARGET, SCRATCH] {
        match fs::DirBuilder::new().mode(0o700).create(path.join(name)) {
            Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => return Err(e.into()),
            _ => {}
        }
    }
    Ok(())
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
            } else if entry.file_name() != MARKER
                && (meta.nlink() < 2 || seen.insert((meta.dev(), meta.ino())))
            {
                total = total.saturating_add(meta.blocks().saturating_mul(512));
            }
        }
    }
    total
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
            None => Registry::default(),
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
        let known = registry
            .folders
            .get(id)
            .filter(|f| open_ours(&root, id, f).is_some())
            .cloned();
        let mut folder = match known {
            Some(folder) => folder,
            None => {
                // Fails if something is already there: that isn't ours to adopt.
                let (dev, ino) = create_folder(&path, id)?;
                Folder {
                    session: id.to_owned(),
                    path: path.clone(),
                    dev,
                    ino,
                    launches: Vec::new(),
                    created_ms: now_ms(),
                }
            }
        };
        folder.launches.push(launch.to_owned());
        folder.created_ms = now_ms();
        registry.folders.insert(id.to_owned(), folder);
        self.save_registry(&registry)?;
        make_subfolders(&path)?;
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
        if registry.folders.is_empty() && registry.trash.is_empty() {
            self.builds.lock().bytes = Some(0);
            return Ok(());
        }
        let root = prepare_root(&root)?;
        self.forget_replaced(&root)?;

        // Folders moved aside earlier that something was still using.
        for (name, folder) in &registry.trash {
            if let Err(e) = self.remove_trash(&root, name, folder, host) {
                tracing::warn!(path = %folder.path.display(), "not cleaned: {e:#}");
            }
        }

        let mut candidates = Vec::new();
        for (id, folder) in &registry.folders {
            if open_ours(&root, id, folder).is_none() {
                continue;
            }
            let bytes = size(&folder.path);
            let found = self.build_use(id, folder)?;
            if !found.working && (found.ended || bytes > 0) {
                candidates.push((found, id.clone(), folder.clone()));
            }
        }

        candidates.sort_by_key(|(found, ..)| (!found.ended, found.last_active));
        let low = || host.free_bytes(&root).is_some_and(|free| free < MIN_FREE);
        let due = |found: &Use| found.ended || now.saturating_sub(found.last_active) > IDLE_MS;
        if candidates.iter().any(|(found, ..)| due(found)) || (!candidates.is_empty() && low()) {
            let dirs: Vec<_> = candidates.iter().map(|c| c.2.path.clone()).collect();
            if let Some(used) = host.in_use(&dirs) {
                for (found, id, folder) in &candidates {
                    if used.contains(&folder.path) || !(due(found) || low()) {
                        continue;
                    }
                    if let Err(e) = self.remove_build_folder(&root, id, folder, host) {
                        tracing::warn!(path = %folder.path.display(), "not cleaned: {e:#}");
                    }
                }
            }
        }
        let left = self.registry()?;
        let total = left
            .folders
            .values()
            .chain(left.trash.values())
            .map(|folder| size(&folder.path))
            .fold(0, u64::saturating_add);
        self.builds.lock().bytes = Some(total);
        Ok(())
    }

    /// Stop tracking what someone else removed or replaced; touch nothing.
    fn forget_replaced(&self, root: &Path) -> Result<()> {
        let _state = self.builds.lock();
        let mut registry = self.registry()?;
        registry
            .folders
            .retain(|name, folder| open_ours(root, name, folder).is_some());
        registry
            .trash
            .retain(|name, folder| open_ours(root, name, folder).is_some());
        self.save_registry(&registry)
    }

    fn remove_trash(
        &self,
        root: &Path,
        name: &str,
        folder: &Folder,
        host: &dyn Host,
    ) -> Result<()> {
        let Some(dir) = open_ours(root, name, folder) else {
            return Ok(());
        };
        if host
            .in_use(std::slice::from_ref(&folder.path))
            .is_none_or(|used| !used.is_empty())
        {
            return Ok(());
        }
        destroy(root, &dir, folder)?;
        let _state = self.builds.lock();
        let mut registry = self.registry()?;
        registry.trash.remove(name);
        self.save_registry(&registry)
    }

    /// Remove an ended session's folder, or replace a live one's with an empty one.
    fn remove_build_folder(
        &self,
        root: &Path,
        id: &str,
        seen: &Folder,
        host: &dyn Host,
    ) -> Result<()> {
        {
            let mut state = self.builds.lock();
            let current = self.registry()?;
            if current
                .folders
                .get(id)
                .is_none_or(|f| f.launches != seen.launches || f.ino != seen.ino)
            {
                return Ok(());
            }
            state.deleting.insert(id.to_owned());
        }
        let result = self.move_aside_and_remove(root, id, seen, host);
        self.builds.lock().deleting.remove(id);
        self.builds.removed.notify_all();
        result
    }

    fn move_aside_and_remove(
        &self,
        root: &Path,
        id: &str,
        seen: &Folder,
        host: &dyn Host,
    ) -> Result<()> {
        let found = self.build_use(id, seen)?;
        if found.working {
            return Ok(());
        }
        let Some(dir) = open_ours(root, id, seen) else {
            return Ok(());
        };
        let name = format!(".trash-{id}-{}", crate::launcher::random_hex());
        let aside = Folder {
            path: root.join(&name),
            ..seen.clone()
        };
        {
            let _state = self.builds.lock();
            // Recorded first, so a daemon stopped halfway still knows it.
            let mut registry = self.registry()?;
            registry.trash.insert(name.clone(), aside.clone());
            self.save_registry(&registry)?;
            fs::rename(&seen.path, &aside.path)?;
            registry.folders.remove(id);
            // A live session gets an empty folder in the old one's place.
            if !found.ended {
                match create_folder(&seen.path, id) {
                    Ok((dev, ino)) => {
                        let fresh = Folder {
                            dev,
                            ino,
                            ..seen.clone()
                        };
                        registry.folders.insert(id.to_owned(), fresh);
                        make_subfolders(&seen.path)?;
                    }
                    Err(e) => tracing::warn!("no new build folder: {e:#}"),
                }
            }
            self.save_registry(&registry)?;
        }
        // Nothing can reach it by its old name now; whoever got in before the
        // move shows up here.
        let used = host.in_use(&[aside.path.clone(), seen.path.clone()]);
        let busy = self.build_use(id, seen)?.working;
        if !busy && used.as_ref().is_some_and(HashSet::is_empty) {
            // What was moved must be what was checked.
            ensure!(
                open_ours(root, &name, &aside).is_some(),
                "it changed while being moved"
            );
            destroy(root, &dir, &aside)?;
            let _state = self.builds.lock();
            let mut registry = self.registry()?;
            registry.trash.remove(&name);
            self.save_registry(&registry)?;
            tracing::info!(path = %seen.path.display(), "cleaned a session's build folder");
        } else if busy || used.is_none_or(|used| used.contains(&aside.path)) {
            self.put_back(root, id, seen, &name, &aside)?;
        }
        Ok(())
    }

    /// Return a folder to its place, unless something new is there already; then
    /// it stays aside until a later sweep finds it unused.
    fn put_back(
        &self,
        root: &Path,
        id: &str,
        seen: &Folder,
        name: &str,
        aside: &Folder,
    ) -> Result<()> {
        let _state = self.builds.lock();
        let mut registry = self.registry()?;
        if open_ours(root, name, aside).is_none() {
            return Ok(());
        }
        if fs::symlink_metadata(&seen.path).is_ok() {
            let fresh = registry.folders.get(id);
            if fresh.is_none_or(|f| open_ours(root, id, f).is_none())
                || !remove_pristine(&seen.path)
            {
                return Ok(());
            }
        }
        fs::rename(&aside.path, &seen.path)?;
        registry.trash.remove(name);
        registry.folders.insert(id.to_owned(), seen.clone());
        self.save_registry(&registry)
    }
}

struct SystemHost;

impl Host for SystemHost {
    fn free_bytes(&self, root: &Path) -> Option<u64> {
        crate::workload::free_bytes(root)
    }

    fn in_use(&self, dirs: &[PathBuf]) -> Option<HashSet<PathBuf>> {
        // lsof escapes other characters, so such a path couldn't be matched.
        if dirs.iter().any(|d| {
            !d.as_os_str()
                .as_bytes()
                .iter()
                .all(|b| (b' '..=b'~').contains(b) && *b != b'\\')
        }) {
            return None;
        }
        let paths = open_paths()?;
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

/// Files and working directories that this user's processes have open (others
/// can't enter the folders), or `None` if the list may be missing some.
fn open_paths() -> Option<Vec<PathBuf>> {
    // SAFETY: geteuid has no preconditions.
    let me = unsafe { libc::geteuid() };
    if cfg!(target_os = "linux") {
        return proc_paths(Path::new("/proc"), me);
    }
    let out = std::process::Command::new("/usr/sbin/lsof")
        .args(["-nP", "-u", &me.to_string(), "-Fn"])
        .output()
        .ok()?;
    lsof_paths(
        out.status.success(),
        &out.stdout,
        &out.stderr,
        std::process::id(),
    )
}

/// lsof's `-Fn` output, if it is all there: it succeeded, warned of nothing and
/// lists this very process.
fn lsof_paths(success: bool, stdout: &[u8], stderr: &[u8], me: u32) -> Option<Vec<PathBuf>> {
    let own = format!("p{me}");
    if !success || !stderr.is_empty() || !stdout.split(|b| *b == b'\n').any(|l| l == own.as_bytes())
    {
        return None;
    }
    Some(
        stdout
            .split(|b| *b == b'\n')
            .filter_map(|line| line.strip_prefix(b"n"))
            .filter(|name| name.starts_with(b"/"))
            .map(|name| PathBuf::from(std::ffi::OsString::from_vec(name.to_vec())))
            .collect(),
    )
}

/// The same from `/proc`; `None` if one of this user's processes can't be read.
fn proc_paths(proc: &Path, me: u32) -> Option<Vec<PathBuf>> {
    // Hardened helpers that nobody can inspect and that never build anything.
    const SEALED: &[&str] = &["ssh-agent", "gpg-agent", "(sd-pam)", "fusermount3"];
    let mut paths = Vec::new();
    for process in fs::read_dir(proc).ok()? {
        let process = process.ok()?;
        if !process
            .file_name()
            .as_bytes()
            .iter()
            .all(u8::is_ascii_digit)
        {
            continue;
        }
        let dir = process.path();
        let read = (|| -> std::io::Result<()> {
            if fs::metadata(&dir)?.uid() != me {
                return Ok(());
            }
            paths.push(fs::read_link(dir.join("cwd"))?);
            paths.push(fs::read_link(dir.join("exe"))?);
            for fd in fs::read_dir(dir.join("fd"))? {
                match fs::read_link(fd?.path()) {
                    Ok(path) => paths.push(path),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
            }
            let maps = fs::read(dir.join("maps"))?;
            paths.extend(maps.split(|b| *b == b'\n').filter_map(|line| {
                let start = line.iter().position(|b| *b == b'/')?;
                Some(PathBuf::from(std::ffi::OsString::from_vec(
                    line[start..].to_vec(),
                )))
            }));
            Ok(())
        })();
        if let Err(e) = read {
            // A process that has exited holds nothing.
            let exited =
                e.kind() == std::io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::ESRCH);
            let sealed = fs::read_to_string(dir.join("comm"))
                .is_ok_and(|name| SEALED.contains(&name.trim()));
            if !exited && !sealed {
                return None;
            }
        }
    }
    Some(paths)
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
