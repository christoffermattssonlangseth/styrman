//! Crash, hang and memory reports from the phone app (iOS MetricKit).
//!
//! A closed or crashed app often leaves nothing you can read; iOS hands the app
//! its reports on the next launch, and the app sends them here
//! (`POST /v1/diagnostics`). They're kept in `diagnostics/` in Styrman's data
//! folder for 30 days; `styr diagnostics` lists them.

use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// A report is a few KB to a few hundred; this is plenty.
pub const MAX_BYTES: usize = 4 * 1024 * 1024;
const KEEP: Duration = Duration::from_secs(30 * 24 * 3600);

pub fn folder(data_dir: &Path) -> PathBuf {
    data_dir.join("diagnostics")
}

/// Save a report from `device`; returns its path.
pub fn save(data_dir: &Path, device: &str, body: &[u8]) -> Result<PathBuf> {
    let v: serde_json::Value = serde_json::from_slice(body).context("not a JSON report")?;
    if !v.is_object() {
        bail!("not a JSON report");
    }
    let dir = folder(data_dir);
    std::fs::create_dir_all(&dir)?;
    let secs = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let device: String = device
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(12)
        .collect();
    let path = dir.join(format!("{secs}-{device}.json"));
    std::fs::write(&path, body)?;
    Ok(path)
}

pub use styr_core::diagnostics::summary;

/// Remove reports older than 30 days (run at startup).
pub fn prune(data_dir: &Path) {
    let Ok(files) = std::fs::read_dir(folder(data_dir)) else {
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
    fn only_json_reports_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        assert!(save(dir.path(), "01ABC", b"not json").is_err());
        let p = save(dir.path(), "01ABC/../x", br#"{"crashDiagnostics": []}"#).unwrap();
        assert!(p.starts_with(folder(dir.path())));
        assert!(
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .ends_with("-01ABCx.json")
        );
    }
}
