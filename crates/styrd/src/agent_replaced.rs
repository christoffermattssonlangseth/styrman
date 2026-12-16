//! Notice when a running agent's own program was moved or replaced under it.
//!
//! A package manager that upgrades an agent (Homebrew: Codex 0.173.0 → 0.175.0)
//! renames the old install folder. Processes started before keep running, but they
//! spawn helpers from their original path, which is gone, so every tool call
//! fails. Restarting the session on the new program (it resumes the same
//! conversation) fixes it; this module tells the app to offer that.
//!
//! The rule is about the running *image* (`proc_pidpath`), not the path the agent
//! was started as: Claude's installer moves a symlink to a new version while old
//! sessions keep running the old, still present, file, and that is fine. On first
//! sight of a (session, pid) the image path and its (device, inode) are recorded.
//! Later the session is flagged when the image path differs from that baseline
//! (renamed or moved), or when the baseline path is gone or holds another file.
//! Once flagged it stays flagged for that pid (Homebrew may delete the folder
//! afterwards); a new pid (restart) starts over. A failed lookup changes nothing.
//!
//! Limitation: the baseline lives in memory. After a daemon restart there is none,
//! so a session already moved is only caught when the image path has a component
//! ending in `.upgrading` (Homebrew's marker); otherwise the current state is
//! taken as the baseline.
//!
//! Cheap by design: per live session, one `proc_pidpath` and one `stat` every
//! 30 s; no child processes. macOS only; elsewhere nothing is flagged.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use styr_core::ids::SessionId;

/// A file's identity: device and inode.
pub type FileId = (u64, u64);

/// The result of looking at a path on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lookup {
    Id(FileId),
    /// Definitely not there.
    Gone,
    /// Could not tell (permissions, I/O error).
    Unknown,
}

/// Where a process's image is now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Image {
    /// The process no longer exists.
    Dead,
    /// Alive, but the kernel would not say.
    Unknown,
    At(PathBuf),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Baseline {
    pub path: PathBuf,
    pub id: FileId,
}

/// What is remembered about one session's agent process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub pid: u32,
    pub baseline: Option<Baseline>,
    pub flagged: bool,
}

fn marked_upgrading(path: &Path) -> bool {
    path.components()
        .any(|c| c.as_os_str().to_string_lossy().ends_with(".upgrading"))
}

/// The new state of one process given what is known about it now. `prev` is the
/// earlier entry for the session (ignored when its pid differs). Pure apart from
/// `stat`.
pub fn decide(
    prev: Option<&Entry>,
    pid: u32,
    now: Option<&Path>,
    stat: impl Fn(&Path) -> Lookup,
) -> Entry {
    let mut e = match prev {
        Some(p) if p.pid == pid => p.clone(),
        _ => Entry {
            pid,
            baseline: None,
            flagged: false,
        },
    };
    if e.flagged {
        return e;
    }
    let Some(now) = now else { return e };
    match &e.baseline {
        None => {
            if marked_upgrading(now) {
                e.flagged = true;
            } else if let Lookup::Id(id) = stat(now) {
                e.baseline = Some(Baseline {
                    path: now.to_path_buf(),
                    id,
                });
            }
        }
        Some(b) => {
            if now != b.path {
                e.flagged = true;
            } else {
                match stat(&b.path) {
                    Lookup::Gone => e.flagged = true,
                    Lookup::Id(id) if id != b.id => e.flagged = true,
                    _ => {}
                }
            }
        }
    }
    e
}

/// The sessions flagged right now.
#[derive(Default)]
pub struct Replaced {
    entries: Mutex<HashMap<SessionId, Entry>>,
}

impl Replaced {
    pub fn is_flagged(&self, id: &SessionId) -> bool {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .is_some_and(|e| e.flagged)
    }

    /// Re-decide for the given live sessions (agent pids). Sessions not listed, or
    /// whose process is gone, are forgotten. Returns the sessions whose flag changed.
    pub fn update(
        &self,
        live: &[(SessionId, u32)],
        image_of: impl Fn(u32) -> Image,
        stat: impl Fn(&Path) -> Lookup,
    ) -> Vec<SessionId> {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let mut next: HashMap<SessionId, Entry> = HashMap::new();
        let mut changed = Vec::new();
        for (id, pid) in live {
            let prev = entries.get(id);
            let was = prev.is_some_and(|e| e.flagged);
            let entry = match image_of(*pid) {
                Image::Dead => None,
                Image::Unknown => Some(decide(prev, *pid, None, &stat)),
                Image::At(p) => Some(decide(prev, *pid, Some(&p), &stat)),
            };
            if entry.as_ref().is_some_and(|e| e.flagged) != was {
                changed.push(id.clone());
            }
            if let Some(e) = entry {
                next.insert(id.clone(), e);
            }
        }
        // Flagged sessions that are no longer live: report once.
        for (id, e) in entries.iter() {
            if e.flagged && !live.iter().any(|(l, _)| l == id) {
                changed.push(id.clone());
            }
        }
        *entries = next;
        changed
    }
}

/// Where the process `pid`'s image is, as the kernel knows it now.
pub fn image_of(pid: u32) -> Image {
    #[cfg(target_os = "macos")]
    {
        // SAFETY: kill with signal 0 only checks that the process exists.
        let alive = (unsafe { libc::kill(pid as libc::pid_t, 0) }) == 0
            || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
        if !alive {
            return Image::Dead;
        }
        running_image_path(pid).map_or(Image::Unknown, Image::At)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = pid;
        Image::Dead
    }
}

/// `stat` a path (following symlinks).
pub fn stat(path: &Path) -> Lookup {
    use std::os::unix::fs::MetadataExt;
    match std::fs::metadata(path) {
        Ok(m) => Lookup::Id((m.dev(), m.ino())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Lookup::Gone,
        Err(_) => Lookup::Unknown,
    }
}

/// `proc_pidpath`: the path of the process's image as the kernel knows it now.
#[cfg(target_os = "macos")]
fn running_image_path(pid: u32) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    // PROC_PIDPATHINFO_MAXSIZE is 4 * MAXPATHLEN.
    let mut buf = vec![0u8; 4096];
    // SAFETY: the buffer is valid for the length given.
    let n = unsafe { libc::proc_pidpath(pid as i32, buf.as_mut_ptr().cast(), buf.len() as u32) };
    if n <= 0 {
        return None;
    }
    buf.truncate(n as usize);
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(&buf)))
}

/// Set in a stand-in agent's environment so its ignored test body idles.
#[cfg(all(test, target_os = "macos"))]
const STAND_IN_ENV: &str = "STYR_TEST_STAND_IN_AGENT";

/// Start a stand-in agent program at `dir/sleep` that idles for 30 s: a copy of
/// this test binary running only its ignored `stand_in_agent` test. Not a copy of
/// `/bin/sleep`: macOS forbids running moved copies of its own programs, and
/// checking them (while a test renames or deletes the folder) crashed syspolicyd,
/// which stalled every program start on the Mac until it came back.
#[cfg(all(test, target_os = "macos"))]
pub(crate) fn spawn_stand_in(dir: &Path) -> std::process::Child {
    std::fs::create_dir_all(dir).unwrap();
    let exe = dir.join("sleep");
    std::fs::copy(std::env::current_exe().unwrap(), &exe).unwrap();
    std::process::Command::new(&exe)
        .args([
            "--exact",
            "daemon::agent_replaced::tests::real::stand_in_agent",
            "--ignored",
            "--test-threads=1",
            "-q",
        ])
        .env(STAND_IN_ENV, "1")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// A fake disk: path -> lookup; missing paths are Gone.
    fn disk(files: &[(&str, Lookup)]) -> impl Fn(&Path) -> Lookup {
        let m: HashMap<PathBuf, Lookup> =
            files.iter().map(|(p, l)| (PathBuf::from(p), *l)).collect();
        move |p| m.get(p).copied().unwrap_or(Lookup::Gone)
    }

    const A: Lookup = Lookup::Id((1, 7));
    const B: Lookup = Lookup::Id((1, 9));

    fn first(pid: u32, path: &str, d: &impl Fn(&Path) -> Lookup) -> Entry {
        decide(None, pid, Some(Path::new(path)), d)
    }

    #[test]
    fn first_sight_takes_a_baseline_and_does_not_flag() {
        let d = disk(&[("/v/OLD/claude", A)]);
        let e = first(1, "/v/OLD/claude", &d);
        assert!(!e.flagged);
        assert_eq!(
            e.baseline,
            Some(Baseline {
                path: "/v/OLD/claude".into(),
                id: (1, 7)
            })
        );
    }

    #[test]
    fn a_symlink_moving_to_a_new_version_is_not_flagged() {
        // Claude's installer: ~/.local/bin/claude now points at versions/NEW, but
        // this session runs versions/OLD, which is still in place.
        let before = disk(&[("/v/OLD/claude", A)]);
        let e = first(1, "/v/OLD/claude", &before);
        let after = disk(&[("/v/OLD/claude", A), ("/v/NEW/claude", B)]);
        let e = decide(Some(&e), 1, Some(Path::new("/v/OLD/claude")), &after);
        assert!(!e.flagged);
    }

    #[test]
    fn a_renamed_folder_is_flagged_and_stays_flagged() {
        let d = disk(&[("/c/0.173.0/codex", A)]);
        let e = first(1, "/c/0.173.0/codex", &d);
        let renamed = disk(&[("/c/0.173.0.upgrading/codex", A)]);
        let e = decide(
            Some(&e),
            1,
            Some(Path::new("/c/0.173.0.upgrading/codex")),
            &renamed,
        );
        assert!(e.flagged);
        // Even if the image path went back, or things vanish, it stays.
        let e = decide(Some(&e), 1, Some(Path::new("/c/0.173.0/codex")), &disk(&[]));
        assert!(e.flagged);
    }

    #[test]
    fn the_old_path_gone_or_another_file_is_flagged() {
        let d = disk(&[("/c/codex", A)]);
        let e = first(1, "/c/codex", &d);
        let gone = decide(Some(&e), 1, Some(Path::new("/c/codex")), &disk(&[]));
        assert!(gone.flagged);
        let other = decide(
            Some(&e),
            1,
            Some(Path::new("/c/codex")),
            &disk(&[("/c/codex", B)]),
        );
        assert!(other.flagged);
        let other_dev = decide(
            Some(&e),
            1,
            Some(Path::new("/c/codex")),
            &disk(&[("/c/codex", Lookup::Id((2, 7)))]),
        );
        assert!(other_dev.flagged);
    }

    #[test]
    fn unknown_lookups_keep_the_previous_state() {
        let d = disk(&[("/c/codex", A)]);
        let e = first(1, "/c/codex", &d);
        // No image path.
        assert_eq!(decide(Some(&e), 1, None, &d), e);
        // stat fails on the baseline.
        let unk = disk(&[("/c/codex", Lookup::Unknown)]);
        assert_eq!(decide(Some(&e), 1, Some(Path::new("/c/codex")), &unk), e);
        // No baseline yet and stat fails: still none, not flagged.
        let n = decide(None, 1, Some(Path::new("/c/codex")), &unk);
        assert!(!n.flagged && n.baseline.is_none());
        // A flagged entry is not cleared by an unknown.
        let f = Entry { flagged: true, ..e };
        assert!(decide(Some(&f), 1, None, &unk).flagged);
    }

    #[test]
    fn a_new_pid_resets_the_baseline_and_the_flag() {
        let d = disk(&[("/c/codex", A)]);
        let e = first(1, "/c/codex", &d);
        let flagged = decide(Some(&e), 1, Some(Path::new("/c/codex")), &disk(&[]));
        assert!(flagged.flagged);
        let fresh = decide(Some(&flagged), 2, Some(Path::new("/c/codex")), &d);
        assert!(!fresh.flagged);
        assert_eq!(fresh.pid, 2);
        assert_eq!(fresh.baseline.unwrap().id, (1, 7));
    }

    #[test]
    fn upgrading_on_first_sight_flags_but_only_with_that_marker() {
        let d = disk(&[("/c/0.173.0.upgrading/codex", A), ("/c/0.173.0/codex", A)]);
        assert!(first(1, "/c/0.173.0.upgrading/codex", &d).flagged);
        assert!(!first(1, "/c/0.173.0/codex", &d).flagged);
        // A path that merely looks different (relative exec path) is not a reason.
        assert!(!first(1, "/c/upgrading-notes/codex", &d).flagged);
    }

    #[test]
    fn flags_flip_and_report_only_changes() {
        let r = Replaced::default();
        let (a, b) = (SessionId::new("a"), SessionId::new("b"));
        let live = [(a.clone(), 1), (b.clone(), 2)];
        let img = |pid: u32| Image::At(PathBuf::from(format!("/p/{pid}/x")));
        let ok = |_: &Path| A;
        assert!(r.update(&live, img, ok).is_empty());
        // Session b's file vanishes.
        let b_gone = |p: &Path| {
            if p.starts_with("/p/2") {
                Lookup::Gone
            } else {
                A
            }
        };
        assert_eq!(r.update(&live, img, b_gone), vec![b.clone()]);
        assert!(r.is_flagged(&b) && !r.is_flagged(&a));
        // Unchanged: nothing to report.
        assert!(r.update(&live, img, b_gone).is_empty());
        // Restarted (new pid): cleared.
        let live2 = [(a.clone(), 1), (b.clone(), 3)];
        assert_eq!(r.update(&live2, img, ok), vec![b.clone()]);
        // A flagged session that ends is forgotten, and reported once.
        r.update(&live2, img, |p: &Path| {
            if p.starts_with("/p/3") {
                Lookup::Gone
            } else {
                A
            }
        });
        assert!(r.is_flagged(&b));
        assert_eq!(r.update(&[(a.clone(), 1)], img, ok), vec![b.clone()]);
        assert!(!r.is_flagged(&b));
        // A dead process is forgotten too.
        r.update(&live2, img, ok);
        let dead = |pid: u32| if pid == 3 { Image::Dead } else { img(pid) };
        assert!(r.update(&live2, dead, ok).is_empty());
    }

    #[cfg(target_os = "macos")]
    mod real {
        use super::*;

        fn spawn_copy(dir: &Path) -> (std::process::Child, PathBuf) {
            let child = super::super::spawn_stand_in(dir);
            (child, dir.join("sleep"))
        }

        /// Not a check: the body a copied test binary runs as a stand-in agent
        /// (see `spawn_stand_in`).
        #[test]
        #[ignore]
        fn stand_in_agent() {
            if std::env::var_os(STAND_IN_ENV).is_some() {
                std::thread::sleep(std::time::Duration::from_secs(30));
            }
        }

        /// The process needs a moment to finish exec before its image is visible.
        fn wait_for_image(pid: u32) {
            for _ in 0..100 {
                if running_image_path(pid).is_some_and(|p| p.ends_with("sleep")) {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            panic!("process never showed its image");
        }

        #[test]
        fn a_renamed_install_folder_is_replaced_and_an_untouched_one_is_not() {
            let root = tempfile::tempdir().unwrap();
            let (mut moved, _) = spawn_copy(&root.path().join("0.173.0"));
            let (mut kept, _) = spawn_copy(&root.path().join("kept"));
            wait_for_image(moved.id());
            wait_for_image(kept.id());
            let (m, k) = (SessionId::new("moved"), SessionId::new("kept"));
            let live = [(m.clone(), moved.id()), (k.clone(), kept.id())];
            let r = Replaced::default();
            assert!(r.update(&live, image_of, stat).is_empty(), "baseline taken");
            std::fs::rename(
                root.path().join("0.173.0"),
                root.path().join("0.173.0.upgrading"),
            )
            .unwrap();
            assert_eq!(r.update(&live, image_of, stat), vec![m.clone()]);
            assert!(r.is_flagged(&m), "after the rename");
            assert!(!r.is_flagged(&k), "untouched copy");
            let _ = moved.kill();
            let _ = kept.kill();
            let _ = moved.wait();
            let _ = kept.wait();
        }

        #[test]
        fn a_process_that_is_gone_is_not_flagged() {
            let root = tempfile::tempdir().unwrap();
            let (mut child, _) = spawn_copy(&root.path().join("x"));
            let pid = child.id();
            child.kill().unwrap();
            child.wait().unwrap();
            assert_eq!(image_of(pid), Image::Dead);
        }
    }
}
