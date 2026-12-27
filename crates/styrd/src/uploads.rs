//! Images and files sent from the phone with a message.
//!
//! `POST /v1/upload/{session}?name=<file name>` (device token, raw bytes) saves the
//! file under Styrman's data folder, `uploads/<session>/`, never in your repository,
//! and returns its path; the phone then mentions the path in the message so the
//! agent can open it. Shared sessions only; uploads older than a week are removed.

use crate::daemon::Daemon;
use anyhow::{Context, Result, bail};
use std::fs::OpenOptions;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use styr_core::ids::SessionId;

/// Largest file accepted for photos and other non-video attachments.
pub const MAX_BYTES: usize = 25 * 1024 * 1024;
pub const MAX_VIDEO_BYTES: usize = 100 * 1024 * 1024;
const KEEP: Duration = Duration::from_secs(7 * 24 * 3600);
/// What one app token (docs/apps.md) may keep here at a time.
pub const MAX_APP_BYTES: u64 = 1024 * 1024 * 1024;
pub const MAX_APP_FILES: usize = 500;

/// An app's upload folder is full (`MAX_APP_BYTES`, `MAX_APP_FILES`).
#[derive(Debug, thiserror::Error)]
#[error("this app's uploads are full (at most 500 files, 1 GB); files are removed after a week")]
pub(crate) struct AppUploadsFull;

pub fn max_bytes(name: &str) -> usize {
    let name = safe_name(name);
    match Path::new(&name).extension().and_then(|ext| ext.to_str()) {
        Some(ext) if ext.eq_ignore_ascii_case("mp4") || ext.eq_ignore_ascii_case("mov") => {
            MAX_VIDEO_BYTES
        }
        _ => MAX_BYTES,
    }
}

/// A file name that's safe to use: no directories, no hidden files, plain characters.
pub fn safe_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("");
    let cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, '.' | '-' | '_' | ' ') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let cleaned = cleaned.trim().trim_start_matches('.').to_owned();
    let cleaned: String = cleaned
        .chars()
        .rev()
        .take(80)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    if cleaned.is_empty() {
        "file".into()
    } else {
        cleaned
    }
}

impl Daemon {
    /// Save an upload for shared session `session`; returns its path.
    pub fn save_upload(&self, session: &SessionId, name: &str, bytes: &[u8]) -> Result<PathBuf> {
        if !self.summary(session)?.is_some_and(|s| s.shared) {
            bail!("unknown session {session}");
        }
        self.write_upload(&safe_name(session.as_str()), name, bytes)
    }

    /// Save a file another app sent (docs/apps.md) under `uploads/app-<token>/`;
    /// returns its path. Fails with `AppUploadsFull` past the app's quota.
    pub(crate) fn save_app_upload(&self, token: &str, name: &str, bytes: &[u8]) -> Result<PathBuf> {
        let dir = self
            .data_dir_path()
            .context("no data folder")?
            .join("uploads")
            .join(app_folder(token));
        // One at a time, so two uploads can't both take the last of the quota.
        let _one = self.app_limits.saving();
        prune_folder(&dir);
        if !fits(&dir, bytes.len() as u64, MAX_APP_BYTES, MAX_APP_FILES) {
            return Err(AppUploadsFull.into());
        }
        self.write_upload(&app_folder(token), name, bytes)
    }

    /// The path of a file app `token` uploaded before, by the name it was given.
    pub(crate) fn app_upload(&self, token: &str, upload: &str) -> Result<PathBuf> {
        if upload.is_empty() || safe_name(upload) != upload {
            bail!("no such upload");
        }
        let path = self
            .data_dir_path()
            .context("no data folder")?
            .join("uploads")
            .join(app_folder(token))
            .join(upload);
        if !path.is_file() {
            bail!("no such upload");
        }
        Ok(path)
    }

    fn write_upload(&self, folder: &str, name: &str, bytes: &[u8]) -> Result<PathBuf> {
        if bytes.is_empty() {
            bail!("the file is empty");
        }
        let dir = self
            .data_dir_path()
            .context("no data folder")?
            .join("uploads")
            .join(folder);
        std::fs::create_dir_all(&dir)?;
        let stamp = chrono_stamp();
        let name = safe_name(name);
        // Two prompts can upload the same name in the same second. Keep both paths valid.
        let mut n = 1;
        loop {
            let path = if n == 1 {
                dir.join(format!("{stamp}-{name}"))
            } else {
                dir.join(format!("{stamp}-{n}-{name}"))
            };
            let mut file = match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(file) => file,
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                    n += 1;
                    continue;
                }
                Err(e) => return Err(e).with_context(|| format!("creating {}", path.display())),
            };
            if let Err(e) = file.write_all(bytes) {
                let _ = std::fs::remove_file(&path);
                return Err(e).with_context(|| format!("writing {}", path.display()));
            }
            return Ok(path);
        }
    }
}

fn app_folder(token: &str) -> String {
    format!("app-{}", safe_name(token))
}

/// Whether `more` bytes still fit in `dir` under the two limits.
fn fits(dir: &Path, more: u64, max_bytes: u64, max_files: usize) -> bool {
    let sizes: Vec<u64> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|f| f.metadata().ok())
        .map(|m| m.len())
        .collect();
    sizes.len() < max_files && sizes.iter().sum::<u64>().saturating_add(more) <= max_bytes
}

/// "20261125-223812" in local-ish time (UTC is fine: it's only for ordering).
fn chrono_stamp() -> String {
    let secs = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let (days, rem) = (secs / 86400, secs % 86400);
    // Civil date from days since 1970 (Howard Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}{m:02}{d:02}-{:02}{:02}{:02}",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// Remove uploads older than a week (run at startup).
pub fn prune(data_dir: &Path) {
    let root = data_dir.join("uploads");
    let Ok(sessions) = std::fs::read_dir(&root) else {
        return;
    };
    for s in sessions.flatten() {
        prune_folder(&s.path());
        let _ = std::fs::remove_dir(s.path()); // only if now empty
    }
}

/// Remove the files in one upload folder that are older than a week.
fn prune_folder(dir: &Path) {
    let Ok(files) = std::fs::read_dir(dir) else {
        return;
    };
    for f in files.flatten() {
        let old = f
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > KEEP);
        if old {
            let _ = std::fs::remove_file(f.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_made_safe() {
        assert_eq!(safe_name("../../etc/passwd"), "passwd");
        assert_eq!(safe_name(".ssh"), "ssh");
        assert_eq!(safe_name("Skärmbild 2026.png"), "Skärmbild 2026.png");
        assert_eq!(safe_name("a;rm -rf $HOME.txt"), "a_rm -rf _HOME.txt");
        assert_eq!(safe_name(""), "file");
        assert_eq!(chrono_stamp().len(), 15);
    }

    #[test]
    fn an_apps_folder_has_a_size_and_a_file_limit() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("app-1");
        assert!(fits(&dir, 10, 10, 1), "a missing folder is empty");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("a"), [0; 6]).unwrap();
        assert!(fits(&dir, 4, 10, 2));
        assert!(!fits(&dir, 5, 10, 2), "too many bytes");
        assert!(!fits(&dir, 1, 10, 1), "too many files");
        // A file past its week makes room again.
        let old = std::fs::File::options().write(true).open(dir.join("a")).unwrap();
        old.set_modified(SystemTime::now() - KEEP - Duration::from_secs(60)).unwrap();
        prune_folder(&dir);
        assert!(fits(&dir, 10, 10, 1));
    }

    #[test]
    fn only_mp4_and_mov_get_the_video_limit() {
        for name in ["recording.mp4", "../Camera Roll.MOV"] {
            assert_eq!(max_bytes(name), 100 * 1024 * 1024);
        }
        for name in [
            "photo.jpg",
            "recording.webm",
            "recording.mp4.txt",
            "mp4/file",
        ] {
            assert_eq!(max_bytes(name), 25 * 1024 * 1024);
        }
    }
}
