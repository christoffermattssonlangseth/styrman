//! Watch folders for recurring jobs: a look at a folder ([`snapshot`]) and the
//! debounce that turns looks into runs ([`Watch::observe`]). No file-system
//! events: styrd looks every few seconds, which works the same on macOS and
//! Linux and survives sleep.

use std::collections::BTreeMap;
use std::path::Path;

/// Nothing may change for this long before new files fire a run.
pub const SETTLE_MS: i64 = 60_000;
/// Files looked at per folder, at most (deeper or later ones are left out).
const MAX_FILES: usize = 5_000;
const MAX_DEPTH: usize = 8;
/// Files named in a prompt, at most.
pub const MAX_LISTED: usize = 200;

/// Each file's size and modification time (ms), by path relative to the repo.
pub type Snapshot = BTreeMap<String, (u64, i64)>;

/// The files under `repo/folder` (hidden ones and `.git` left out). A missing
/// folder has no files.
pub fn snapshot(repo: &Path, folder: &str) -> Snapshot {
    let mut out = Snapshot::new();
    walk(&repo.join(folder), folder, 0, &mut out);
    out
}

fn walk(dir: &Path, rel: &str, depth: usize, out: &mut Snapshot) {
    if depth > MAX_DEPTH || out.len() >= MAX_FILES {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let path = format!("{rel}/{name}");
        // Symlinks aren't followed (they could lead out of the repo).
        let Ok(meta) = std::fs::symlink_metadata(e.path()) else {
            continue;
        };
        if meta.is_dir() {
            walk(&e.path(), &path, depth + 1, out);
        } else if meta.is_file() {
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            out.insert(path, (meta.len(), mtime));
            if out.len() >= MAX_FILES {
                return;
            }
        }
    }
}

/// Files in `now` that are new or changed since `before`.
pub fn changed(before: &Snapshot, now: &Snapshot) -> Vec<String> {
    now.iter()
        .filter(|(p, v)| before.get(*p) != Some(v))
        .map(|(p, _)| p.clone())
        .collect()
}

/// A watch job's debounce.
#[derive(Debug, Default, Clone)]
pub struct Watch {
    /// The folder as of the last run (or the first look).
    pub seen: Option<Snapshot>,
    /// The previous look, and when it last differed from the one before.
    last: Option<Snapshot>,
    changed_ms: i64,
}

impl Watch {
    pub fn new(seen: Option<Snapshot>) -> Self {
        Self {
            last: seen.clone(),
            seen,
            changed_ms: 0,
        }
    }

    /// A look at the folder at `now`: the new or changed files when they have
    /// settled ([`SETTLE_MS`] without a change) and the last run was at least
    /// `min_gap_ms` ago. The first look only takes stock. The caller calls
    /// [`Watch::consumed`] once it acted on them.
    pub fn observe(
        &mut self,
        look: Snapshot,
        now: i64,
        last_fire: Option<i64>,
        min_gap_ms: i64,
    ) -> Option<Vec<String>> {
        let Some(seen) = &self.seen else {
            self.seen = Some(look.clone());
            self.last = Some(look);
            return None;
        };
        if self.last.as_ref() != Some(&look) {
            self.changed_ms = now;
            self.last = Some(look.clone());
        }
        let files = changed(seen, &look);
        if files.is_empty()
            || now - self.changed_ms < SETTLE_MS
            || last_fire.is_some_and(|f| now - f < min_gap_ms)
        {
            return None;
        }
        Some(files)
    }

    /// `paths` (a run's own changes, merged into the watched checkout) count
    /// as seen as they are in `look`; other new files still fire.
    pub fn seen_as(&mut self, look: &Snapshot, paths: &[String]) {
        let Some(seen) = &mut self.seen else {
            self.seen = Some(look.clone());
            return;
        };
        for p in paths {
            match look.get(p) {
                Some(v) => {
                    seen.insert(p.clone(), *v);
                }
                None => {
                    seen.remove(p);
                }
            }
        }
    }

    /// A capped queued run leaves its inputs pending. Older daemons took them
    /// as seen when the run entered the usage queue.
    pub fn keep_pending(&mut self, paths: &[String]) {
        if let Some(seen) = &mut self.seen {
            for path in paths {
                seen.remove(path);
            }
        }
    }

    /// The files [`Watch::observe`] gave were acted on: they count as seen.
    pub fn consumed(&mut self) {
        if let Some(last) = &self.last {
            self.seen = Some(last.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(files: &[(&str, u64, i64)]) -> Snapshot {
        files
            .iter()
            .map(|(p, s, t)| (p.to_string(), (*s, *t)))
            .collect()
    }

    const GAP: i64 = 30 * 60_000;

    #[test]
    fn first_look_takes_stock_then_new_files_fire_once_settled() {
        let mut w = Watch::default();
        let old = snap(&[("in/a.csv", 10, 1)]);
        assert_eq!(w.observe(old.clone(), 0, None, GAP), None);
        assert_eq!(w.observe(old.clone(), 15_000, None, GAP), None);
        // A new file arrives and is still being written.
        let s1 = snap(&[("in/a.csv", 10, 1), ("in/b.csv", 5, 100)]);
        assert_eq!(w.observe(s1, 30_000, None, GAP), None);
        let s2 = snap(&[("in/a.csv", 10, 1), ("in/b.csv", 50, 200)]);
        assert_eq!(w.observe(s2.clone(), 45_000, None, GAP), None);
        // Not settled yet: 59 s after the last change.
        assert_eq!(w.observe(s2.clone(), 104_000, None, GAP), None);
        // Settled.
        assert_eq!(
            w.observe(s2.clone(), 105_000, None, GAP),
            Some(vec!["in/b.csv".to_string()])
        );
        w.consumed();
        assert_eq!(w.observe(s2, 200_000, Some(105_000), GAP), None);
    }

    #[test]
    fn at_most_once_per_gap_and_changes_pile_up_meanwhile() {
        let mut w = Watch::new(Some(snap(&[])));
        let s1 = snap(&[("in/a", 1, 1)]);
        assert_eq!(w.observe(s1.clone(), 0, None, GAP), None);
        assert_eq!(
            w.observe(s1.clone(), 60_000, None, GAP),
            Some(vec!["in/a".into()])
        );
        w.consumed();
        let fired = 60_000;
        // Two more files land within the gap: settled, but the gap holds them.
        let s2 = snap(&[("in/a", 1, 1), ("in/b", 1, 2)]);
        assert_eq!(w.observe(s2, 120_000, Some(fired), GAP), None);
        let s3 = snap(&[("in/a", 1, 1), ("in/b", 1, 2), ("in/c", 1, 3)]);
        assert_eq!(w.observe(s3.clone(), 300_000, Some(fired), GAP), None);
        assert_eq!(
            w.observe(s3.clone(), fired + GAP - 1, Some(fired), GAP),
            None
        );
        // After the gap: both, in one run.
        assert_eq!(
            w.observe(s3, fired + GAP, Some(fired), GAP),
            Some(vec!["in/b".into(), "in/c".into()])
        );
    }

    #[test]
    fn a_runs_own_merged_files_dont_fire_but_others_do() {
        let mut w = Watch::new(Some(snap(&[("in/a", 1, 1)])));
        let look = snap(&[("in/a", 2, 5), ("in/b", 1, 5), ("in/c", 1, 5)]);
        w.seen_as(&look, &["in/a".into(), "in/b".into(), "other/x".into()]);
        assert_eq!(w.observe(look.clone(), 0, None, 0), None);
        assert_eq!(
            w.observe(look, 100_000, None, 0),
            Some(vec!["in/c".to_owned()])
        );
    }

    #[test]
    fn a_capped_queue_entry_can_restore_its_inputs_without_reopening_other_files() {
        let look = snap(&[("in/a", 1, 1), ("in/b", 1, 1)]);
        let mut w = Watch::new(Some(look.clone()));
        w.keep_pending(&["in/a".into()]);
        assert_eq!(
            w.observe(look, SETTLE_MS, None, GAP),
            Some(vec!["in/a".into()])
        );
    }

    #[test]
    fn changed_files_fire_and_deleted_ones_dont() {
        let mut w = Watch::new(Some(snap(&[("in/a", 1, 1), ("in/b", 1, 1)])));
        // b deleted only: nothing to do.
        let s = snap(&[("in/a", 1, 1)]);
        assert_eq!(w.observe(s.clone(), 0, None, GAP), None);
        assert_eq!(w.observe(s, 100_000, None, GAP), None);
        // a rewritten: fires.
        let s = snap(&[("in/a", 2, 5)]);
        assert_eq!(w.observe(s.clone(), 200_000, None, GAP), None);
        assert_eq!(w.observe(s, 260_000, None, GAP), Some(vec!["in/a".into()]));
    }

    #[test]
    fn a_snapshot_skips_hidden_files_and_takes_subfolders() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("data/in/sub")).unwrap();
        std::fs::create_dir_all(root.join("data/in/.cache")).unwrap();
        std::fs::write(root.join("data/in/a.csv"), "123").unwrap();
        std::fs::write(root.join("data/in/sub/b.csv"), "1").unwrap();
        std::fs::write(root.join("data/in/.DS_Store"), "x").unwrap();
        std::fs::write(root.join("data/in/.cache/c"), "x").unwrap();
        let s = snapshot(root, "data/in");
        let names: Vec<&str> = s.keys().map(|k| k.as_str()).collect();
        assert_eq!(names, ["data/in/a.csv", "data/in/sub/b.csv"]);
        assert_eq!(s["data/in/a.csv"].0, 3);
        assert!(snapshot(root, "missing").is_empty());
    }
}
