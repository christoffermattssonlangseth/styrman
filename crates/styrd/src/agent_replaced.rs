//! Notice when a running agent's program was replaced or moved after it started.
//!
//! A package manager that upgrades an agent (Homebrew: Codex 0.173.0 → 0.175.0)
//! renames the old install folder. Processes started before keep running, but they
//! spawn helpers from their original path, which is gone, so every tool call
//! fails. Restarting the session on the new program (it resumes the same
//! conversation) fixes it; this module tells the app to offer that.
//!
//! Cheap by design: per live session, one `proc_pidpath` and one `sysctl` plus two
//! `stat`s every 30 s; no child processes. macOS only; elsewhere nothing is flagged.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use styr_core::ids::SessionId;

/// A file's identity: device and inode.
pub type FileId = (u64, u64);

/// What is known about one process's program.
#[derive(Debug, Clone, Default)]
pub struct Facts {
    /// Where the running image is now (`proc_pidpath`, which follows renames);
    /// `None` when the process is alive but the lookup failed.
    pub running_path: Option<PathBuf>,
    /// The file the running image is, by that path; `None` when it can't be read.
    pub running_id: Option<FileId>,
    /// The path the process was executed from (what `ps` shows); `None` if unknown.
    pub exec_path: Option<PathBuf>,
    /// The file at the exec-time path today; `None` when it's gone.
    pub exec_id: Option<FileId>,
}

/// Whether the program was replaced or moved since the process started.
pub fn replaced(f: &Facts) -> bool {
    // Alive, but the kernel can't say where its image is.
    if f.running_path.is_none() {
        return true;
    }
    // Without the exec-time path there is nothing to compare with.
    if f.exec_path.is_none() {
        return false;
    }
    match (f.exec_id, f.running_id) {
        // The path it was started from no longer exists, or the image is unreadable.
        (None, _) | (_, None) => true,
        // Something else is at the old path now, or the image sits elsewhere.
        (Some(exec), Some(running)) => exec != running,
    }
}

/// The sessions flagged right now.
#[derive(Default)]
pub struct Replaced {
    flagged: Mutex<HashSet<SessionId>>,
}

impl Replaced {
    pub fn is_flagged(&self, id: &SessionId) -> bool {
        self.flagged.lock().unwrap_or_else(|e| e.into_inner()).contains(id)
    }

    /// Re-decide for the given live sessions (`probe` takes the agent's pid).
    /// Sessions not listed are forgotten. Returns the sessions whose flag changed.
    pub fn update(
        &self,
        live: &[(SessionId, u32)],
        probe: impl Fn(u32) -> bool,
    ) -> Vec<SessionId> {
        let now: HashSet<SessionId> = live
            .iter()
            .filter(|(_, pid)| probe(*pid))
            .map(|(id, _)| id.clone())
            .collect();
        let mut flagged = self.flagged.lock().unwrap_or_else(|e| e.into_inner());
        let changed = flagged.symmetric_difference(&now).cloned().collect();
        *flagged = now;
        changed
    }
}

/// Whether the process `pid` runs a program that was replaced or moved since it
/// started. Not alive, or not macOS: false.
pub fn pid_replaced(pid: u32) -> bool {
    #[cfg(target_os = "macos")]
    {
        // SAFETY: kill with signal 0 only checks that the process exists.
        let alive = (unsafe { libc::kill(pid as libc::pid_t, 0) }) == 0
            || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
        alive && replaced(&facts_of(pid))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = pid;
        false
    }
}

#[cfg(target_os = "macos")]
fn file_id(path: &Path) -> Option<FileId> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::metadata(path).ok()?;
    Some((m.dev(), m.ino()))
}

#[cfg(target_os = "macos")]
pub fn facts_of(pid: u32) -> Facts {
    let running_path = running_image_path(pid);
    let exec_path = exec_time_path(pid);
    Facts {
        running_id: running_path.as_deref().and_then(file_id),
        exec_id: exec_path.as_deref().and_then(file_id),
        running_path,
        exec_path,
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

/// KERN_PROCARGS2: the path the process was executed from.
#[cfg(target_os = "macos")]
fn exec_time_path(pid: u32) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid as libc::c_int];
    let mut size: libc::size_t = 0;
    // SAFETY: a size query with a null buffer.
    let rc = unsafe {
        libc::sysctl(mib.as_mut_ptr(), 3, std::ptr::null_mut(), &mut size, std::ptr::null_mut(), 0)
    };
    if rc != 0 || size < 5 {
        return None;
    }
    let mut buf = vec![0u8; size];
    // SAFETY: the buffer is `size` bytes long.
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buf.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        return None;
    }
    buf.truncate(size);
    // An int argc, then the exec path, NUL-terminated.
    let rest = buf.get(4..)?;
    let end = rest.iter().position(|b| *b == 0)?;
    if end == 0 {
        return None;
    }
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(&rest[..end])))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(running: Option<&str>, exec: Option<&str>, run_id: Option<FileId>, exec_id: Option<FileId>) -> Facts {
        Facts {
            running_path: running.map(PathBuf::from),
            exec_path: exec.map(PathBuf::from),
            running_id: run_id,
            exec_id,
        }
    }

    #[test]
    fn untouched_is_not_replaced() {
        let f = facts(Some("/a/codex"), Some("/a/codex"), Some((1, 7)), Some((1, 7)));
        assert!(!replaced(&f));
    }

    #[test]
    fn a_symlinked_start_path_to_the_same_file_is_not_replaced() {
        let f = facts(Some("/Caskroom/codex"), Some("/bin/codex"), Some((1, 7)), Some((1, 7)));
        assert!(!replaced(&f));
    }

    #[test]
    fn the_start_path_gone_means_replaced() {
        // Homebrew renamed the install folder: the image lives at `.upgrading`.
        let f = facts(Some("/c/0.173.0.upgrading/codex"), Some("/c/0.173.0/codex"), Some((1, 7)), None);
        assert!(replaced(&f));
    }

    #[test]
    fn another_file_at_the_start_path_means_replaced() {
        let f = facts(Some("/c/old/codex"), Some("/c/codex"), Some((1, 7)), Some((1, 9)));
        assert!(replaced(&f));
        let other_device = facts(Some("/x"), Some("/x"), Some((1, 7)), Some((2, 7)));
        assert!(replaced(&other_device));
    }

    #[test]
    fn an_unreadable_image_means_replaced() {
        assert!(replaced(&facts(None, Some("/a"), None, Some((1, 7)))));
        assert!(replaced(&facts(Some("/a"), Some("/a"), None, Some((1, 7)))));
    }

    #[test]
    fn an_unknown_start_path_is_not_enough() {
        assert!(!replaced(&facts(Some("/a"), None, Some((1, 7)), None)));
    }

    #[test]
    fn flags_flip_and_report_only_changes() {
        let r = Replaced::default();
        let (a, b) = (SessionId::new("a"), SessionId::new("b"));
        let live = [(a.clone(), 1), (b.clone(), 2)];
        assert!(r.update(&live, |_| false).is_empty());
        assert_eq!(r.update(&live, |pid| pid == 2), vec![b.clone()]);
        assert!(r.is_flagged(&b) && !r.is_flagged(&a));
        // Unchanged: nothing to report.
        assert!(r.update(&live, |pid| pid == 2).is_empty());
        // Restarted on the new program: cleared.
        assert_eq!(r.update(&live, |_| false), vec![b.clone()]);
        // A flagged session that ends is forgotten, and reported once.
        r.update(&live, |pid| pid == 2);
        assert_eq!(r.update(&[(a.clone(), 1)], |_| false), vec![b.clone()]);
        assert!(!r.is_flagged(&b));
    }

    #[cfg(target_os = "macos")]
    mod real {
        use super::*;
        use std::process::Command;

        fn spawn_copy(dir: &Path) -> (std::process::Child, PathBuf) {
            std::fs::create_dir_all(dir).unwrap();
            let exe = dir.join("sleep");
            std::fs::copy("/bin/sleep", &exe).unwrap();
            let child = Command::new(&exe).arg("30").spawn().unwrap();
            (child, exe)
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
            assert!(!pid_replaced(moved.id()), "before the rename");
            assert!(!pid_replaced(kept.id()));
            std::fs::rename(root.path().join("0.173.0"), root.path().join("0.173.0.upgrading")).unwrap();
            assert!(pid_replaced(moved.id()), "after the rename");
            assert!(!pid_replaced(kept.id()), "untouched copy");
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
            assert!(!pid_replaced(pid));
        }
    }
}
