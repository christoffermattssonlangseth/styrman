use super::*;
use std::{cell::Cell, os::unix::fs::symlink};
use styr_core::{
    event::{EventKind, EventSource},
    ids::{AgentKind, DeviceId, NativeSessionRef},
    ipc::SessionUpdate,
};

struct FakeHost {
    /// How many more times the disk reads as low.
    low: Cell<usize>,
    used: Vec<PathBuf>,
}

impl Default for FakeHost {
    fn default() -> Self {
        Self {
            low: Cell::new(0),
            used: Vec::new(),
        }
    }
}

impl Host for FakeHost {
    fn free_bytes(&self, _: &Path) -> Option<u64> {
        let low = self.low.get();
        self.low.set(low.saturating_sub(1));
        Some(if low > 0 { 1 } else { MIN_FREE * 2 })
    }

    fn in_use(&self, _: &[PathBuf]) -> Option<HashSet<PathBuf>> {
        Some(self.used.iter().cloned().collect())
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
    assert_eq!(f.daemon.registry().unwrap().len(), 1);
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
    assert!(f.daemon.registry().unwrap().is_empty());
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
