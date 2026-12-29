use super::*;
use std::{
    cell::{Cell, RefCell},
    os::unix::fs::{PermissionsExt, symlink},
};
use styr_core::{
    event::{EventKind, EventSource},
    ids::{AgentKind, DeviceId, NativeSessionRef},
    ipc::SessionUpdate,
};

type Probe = Box<dyn FnMut(usize, &[PathBuf]) -> Option<HashSet<PathBuf>>>;

#[derive(Default)]
struct FakeHost {
    /// How many more times the disk reads as low.
    low: Cell<usize>,
    used: Vec<PathBuf>,
    probes: Cell<usize>,
    /// Stands in for the process check; gets the call's number, from 0.
    probe: RefCell<Option<Probe>>,
}

impl FakeHost {
    fn probing(probe: impl FnMut(usize, &[PathBuf]) -> Option<HashSet<PathBuf>> + 'static) -> Self {
        Self {
            probe: RefCell::new(Some(Box::new(probe))),
            ..Default::default()
        }
    }
}

impl Host for FakeHost {
    fn free_bytes(&self, _: &Path) -> Option<u64> {
        let low = self.low.get();
        self.low.set(low.saturating_sub(1));
        Some(if low > 0 { 1 } else { MIN_FREE * 2 })
    }

    fn in_use(&self, dirs: &[PathBuf]) -> Option<HashSet<PathBuf>> {
        let call = self.probes.replace(self.probes.get() + 1);
        if let Some(probe) = self.probe.borrow_mut().as_mut() {
            return probe(call, dirs);
        }
        Some(
            dirs.iter()
                .filter(|d| self.used.contains(d))
                .cloned()
                .collect(),
        )
    }
}

struct Fixture {
    daemon: Arc<Daemon>,
    dir: tempfile::TempDir,
    worktree: PathBuf,
}

struct Launched {
    session: SessionId,
    launch: String,
    command: String,
    folder: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let worktree = dir.path().join("tree");
        fs::create_dir(&worktree).unwrap();
        fs::write(worktree.join(".git"), "gitdir: /repo/.git/worktrees/tree\n").unwrap();
        let daemon = Daemon::open(crate::store::Store::open_in_memory().unwrap(), vec![]).unwrap();
        daemon.builds.configure(dir.path().join("build"));
        Self {
            daemon,
            dir,
            worktree,
        }
    }

    fn launch_in(&self, cwd: &Path) -> Launched {
        self.launch_as("test", cwd)
    }

    fn launch_as(&self, device: &str, cwd: &Path) -> Launched {
        let mut seen = (String::new(), String::new());
        let session = self
            .daemon
            .launch_at(
                AgentKind::Claude,
                cwd.to_path_buf(),
                None,
                DeviceId::from(device),
                None,
                None,
                None,
                |_, _, command, launch, _| {
                    seen = (command.to_owned(), launch.to_owned());
                    Ok("fake terminal")
                },
            )
            .unwrap();
        let folder = self
            .dir
            .path()
            .canonicalize()
            .unwrap()
            .join("build")
            .join(session.as_str());
        Launched {
            session,
            command: seen.0,
            launch: seen.1,
            folder,
        }
    }

    fn launch(&self) -> Launched {
        let launched = self.launch_in(&self.worktree);
        fs::write(launched.folder.join("target/out"), vec![7; 8192]).unwrap();
        launched
    }

    fn event(&self, session: &SessionId, kind: EventKind) {
        let summary = self.daemon.summary(session).unwrap().unwrap();
        let native = NativeSessionRef::new(summary.agent, summary.native_id);
        self.daemon
            .ingest(
                &SessionUpdate::for_native(native),
                EventSource::Daemon,
                vec![kind],
            )
            .unwrap();
    }

    fn end(&self, launched: &Launched) {
        self.event(&launched.session, EventKind::SessionEnded { reason: None });
        self.daemon.terminals.expire_launch(&launched.launch);
    }

    fn sweep(&self, later_ms: i64, host: &FakeHost) {
        self.daemon
            .sweep_build_folders(now_ms() + later_ms, host)
            .unwrap();
    }
}

const NEXT_DAY: i64 = IDLE_MS + 60_000;

#[tokio::test]
async fn only_worktree_sessions_get_build_folders() {
    let f = Fixture::new();
    let inside = f.launch();
    assert!(inside.command.starts_with(&format!(
        "CARGO_TARGET_DIR='{0}/target' STYRMAN_SCRATCH_DIR='{0}/scratch' STYR_PRESET_LAUNCH_ID=",
        inside.folder.display()
    )));
    assert!(inside.folder.join("scratch").is_dir());

    let plain = f.dir.path().join("plain");
    fs::create_dir_all(plain.join(".git")).unwrap();
    let outside = f.launch_in(&plain);
    assert!(outside.command.starts_with("STYR_PRESET_LAUNCH_ID="));
    assert!(!outside.folder.exists());

    let night = f.launch_as(crate::daemon::night::explore::DEVICE, &f.worktree);
    assert!(night.command.starts_with("STYR_PRESET_LAUNCH_ID="));

    f.sweep(0, &FakeHost::default());
    assert!(f.daemon.workload_snapshot().build_bytes.unwrap() >= 8192);
}

#[tokio::test]
async fn an_ended_sessions_folder_goes_and_nothing_else_does() {
    let f = Fixture::new();
    let ended = f.launch();
    let alive = f.launch();
    let outside = f.dir.path().join("keep");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("file"), "mine").unwrap();
    symlink(&outside, ended.folder.join("target/link")).unwrap();
    let foreign = ended.folder.parent().unwrap().join("foreign");
    fs::create_dir(&foreign).unwrap();

    f.end(&ended);
    let in_use = FakeHost {
        used: vec![ended.folder.clone()],
        ..Default::default()
    };
    f.sweep(0, &in_use);
    assert!(ended.folder.exists(), "a process still uses it");

    f.sweep(0, &FakeHost::default());
    assert!(!ended.folder.exists());
    assert!(alive.folder.join("target/out").exists());
    assert!(foreign.exists());
    assert_eq!(fs::read_to_string(outside.join("file")).unwrap(), "mine");
    assert_eq!(f.daemon.registry().unwrap().folders.len(), 1);
}

#[tokio::test]
async fn an_idle_session_is_emptied_but_a_working_one_never() {
    let f = Fixture::new();
    let idle = f.launch();
    let working = f.launch();
    f.event(&working.session, EventKind::TurnStarted { turn: None });

    f.sweep(0, &FakeHost::default());
    assert!(idle.folder.join("target/out").exists(), "not a day yet");

    let low = FakeHost {
        low: Cell::new(100),
        ..Default::default()
    };
    f.sweep(NEXT_DAY, &low);
    assert!(!idle.folder.join("target/out").exists());
    assert!(idle.folder.join("target").is_dir());
    assert!(working.folder.join("target/out").exists());

    // Emptied in place: it is still ours, so it goes when the session ends.
    f.end(&idle);
    f.sweep(0, &FakeHost::default());
    assert!(!idle.folder.exists());
}

#[tokio::test]
async fn a_low_disk_cleans_the_oldest_idle_first_until_there_is_room() {
    let f = Fixture::new();
    let older = f.launch();
    tokio::time::sleep(Duration::from_millis(20)).await;
    let newer = f.launch();
    // Low when the sweep checks and for the first folder, then fine.
    let host = FakeHost {
        low: Cell::new(2),
        ..Default::default()
    };
    f.sweep(0, &host);
    assert!(!older.folder.join("target/out").exists());
    assert!(newer.folder.join("target/out").exists());
}

#[tokio::test]
async fn a_folder_someone_else_replaced_is_left_alone() {
    let f = Fixture::new();
    let launched = f.launch();
    let moved = f.dir.path().join("moved");
    fs::rename(&launched.folder, &moved).unwrap();
    symlink(&moved, &launched.folder).unwrap();
    f.end(&launched);
    f.sweep(NEXT_DAY, &FakeHost::default());
    assert!(moved.join("target/out").exists());
    assert!(fs::symlink_metadata(&launched.folder).is_ok());
    assert!(f.daemon.registry().unwrap().folders.is_empty());
}

#[tokio::test]
async fn a_session_continued_in_the_same_terminal_keeps_the_folder() {
    let f = Fixture::new();
    let first = f.launch();
    let next = f.launch_in(&f.dir.path().join("tree"));
    // `/clear`: the first session ends and another carries on in its terminal.
    f.daemon.terminals.link(&next.session, &first.launch);
    f.event(&next.session, EventKind::TurnStarted { turn: None });
    f.event(&first.session, EventKind::SessionEnded { reason: None });
    f.sweep(NEXT_DAY, &FakeHost::default());
    assert!(first.folder.join("target/out").exists());
}

/// Another directory takes the folder's place between the check and the removal.
#[tokio::test]
async fn a_folder_swapped_in_during_the_sweep_is_not_deleted() {
    for symlinked in [false, true] {
        let f = Fixture::new();
        let launched = f.launch();
        f.end(&launched);
        let (path, moved, other) = (
            launched.folder.clone(),
            f.dir.path().join("moved"),
            f.dir.path().join("other"),
        );
        fs::create_dir(&other).unwrap();
        fs::write(other.join("file"), "mine").unwrap();
        let (from, aside, theirs) = (path.clone(), moved.clone(), other.clone());
        let host = FakeHost::probing(move |call, _| {
            if call == 0 {
                fs::rename(&from, &aside).unwrap();
                if symlinked {
                    symlink(&theirs, &from).unwrap();
                } else {
                    fs::rename(&theirs, &from).unwrap();
                }
            }
            Some(HashSet::new())
        });
        f.sweep(0, &host);
        assert_eq!(fs::read_to_string(path.join("file")).unwrap(), "mine");
        assert!(moved.join("target/out").exists());
    }
}

#[tokio::test]
async fn a_folder_without_its_marker_is_left_alone() {
    let f = Fixture::new();
    let launched = f.launch();
    fs::write(launched.folder.join(MARKER), "someone else").unwrap();
    f.end(&launched);
    f.sweep(0, &FakeHost::default());
    assert!(launched.folder.join("target/out").exists());
}

/// A build that starts after the first process check, seen by the one made after
/// the folder was moved aside; or that check can't tell.
#[tokio::test]
async fn a_folder_used_after_the_first_check_is_put_back() {
    for unsure in [false, true] {
        for ended in [false, true] {
            let f = Fixture::new();
            let launched = f.launch();
            if ended {
                f.end(&launched);
            }
            let host = FakeHost::probing(move |call, dirs| match call {
                0 => Some(HashSet::new()),
                _ if unsure => None,
                _ => Some(HashSet::from([dirs[0].clone()])),
            });
            f.sweep(NEXT_DAY, &host);
            assert!(launched.folder.join("target/out").exists());
            let registry = f.daemon.registry().unwrap();
            assert!(registry.trash.is_empty());
            assert_eq!(registry.folders.len(), 1);
        }
    }
}

#[tokio::test]
async fn a_busy_folder_that_cannot_go_back_waits_until_it_is_unused() {
    let f = Fixture::new();
    let launched = f.launch();
    let new_build = launched.folder.join("target/new");
    let written = new_build.clone();
    let host = FakeHost::probing(move |call, dirs| {
        if call == 0 {
            return Some(HashSet::new());
        }
        fs::write(&written, "new").unwrap();
        Some(dirs.iter().cloned().collect())
    });
    f.sweep(NEXT_DAY, &host);
    let aside = f.daemon.registry().unwrap().trash;
    let aside = &aside.values().next().unwrap().path;
    assert!(aside.join("target/out").exists());

    f.sweep(0, &FakeHost::probing(|_, _| None));
    assert!(aside.exists(), "unsure whether it is used");

    f.sweep(0, &FakeHost::default());
    assert!(!aside.exists());
    assert!(new_build.exists());
    assert!(f.daemon.registry().unwrap().trash.is_empty());
}

#[test]
fn an_existing_folder_is_not_taken_over_as_the_root() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("build");
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
    let mode = || fs::metadata(&root).unwrap().permissions().mode() & 0o777;
    fs::write(root.join("theirs"), "").unwrap();
    assert!(prepare_root(&root).is_err());
    assert!(!root.join(ROOT_MARKER).exists());
    assert_eq!(mode(), 0o755);

    fs::remove_file(root.join("theirs")).unwrap();
    prepare_root(&root).unwrap();
    assert_eq!(mode(), 0o755);
    fs::write(root.join("later"), "").unwrap();
    prepare_root(&root).unwrap();
}

#[test]
fn a_lost_root_marker_is_restored_only_over_our_own_folders() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("build");
    prepare_root(&root).unwrap();
    let a = root.join("01A");
    create_folder(&a, "01A").unwrap();
    fs::create_dir(a.join(TARGET)).unwrap();
    fs::write(a.join(TARGET).join("big"), "x").unwrap();
    fs::create_dir(root.join("01B")).unwrap(); // made, marker never written
    fs::remove_file(root.join(ROOT_MARKER)).unwrap();

    prepare_root(&root).unwrap();
    assert!(root.join(ROOT_MARKER).is_file());

    // A folder without our marker that holds something: not ours to clean.
    fs::remove_file(root.join(ROOT_MARKER)).unwrap();
    fs::create_dir(root.join("theirs")).unwrap();
    fs::write(root.join("theirs").join("file"), "").unwrap();
    assert!(prepare_root(&root).is_err());
    assert!(!root.join(ROOT_MARKER).exists());
    fs::remove_dir_all(root.join("theirs")).unwrap();

    // A stray file at the top: also refused.
    fs::write(root.join("stray"), "").unwrap();
    assert!(prepare_root(&root).is_err());
    assert!(!root.join(ROOT_MARKER).exists());
}

#[test]
fn a_partial_process_list_is_not_trusted() {
    let out = b"p7\nfcwd\nn/tmp/x\n";
    assert_eq!(
        lsof_paths(true, out, b"", 7),
        Some(vec![PathBuf::from("/tmp/x")])
    );
    assert_eq!(lsof_paths(false, out, b"", 7), None);
    assert_eq!(
        lsof_paths(true, out, b"Output information may be incomplete.", 7),
        None
    );
    assert_eq!(lsof_paths(true, out, b"", 8), None);

    // One of this user's processes whose working folder can't be read.
    let proc = tempfile::tempdir().unwrap();
    let process = proc.path().join("12");
    fs::create_dir(&process).unwrap();
    fs::write(process.join("cwd"), "not a link").unwrap();
    // SAFETY: geteuid has no preconditions.
    let me = unsafe { libc::geteuid() };
    assert_eq!(proc_paths(proc.path(), me), None);
}

#[test]
fn a_folder_a_process_works_in_is_in_use() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let (used, free) = (root.join("used"), root.join("free"));
    fs::create_dir(&used).unwrap();
    fs::create_dir(&free).unwrap();
    let mut child = std::process::Command::new("/bin/sleep")
        .arg("30")
        .current_dir(&used)
        .spawn()
        .unwrap();
    let found = SystemHost.in_use(&[used.clone(), free]);
    let _ = child.kill();
    let _ = child.wait();
    assert_eq!(found, Some(HashSet::from([used])));
}

#[test]
fn an_open_file_is_found_after_its_folder_is_moved() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let (before, after) = (root.join("before"), root.join("after"));
    fs::create_dir(&before).unwrap();
    let held = fs::File::create(before.join("lock")).unwrap();
    fs::rename(&before, &after).unwrap();
    let found = SystemHost.in_use(std::slice::from_ref(&after));
    drop(held);
    assert_eq!(found, Some(HashSet::from([after])));
}
