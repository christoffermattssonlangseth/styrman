//! What a Work card says about itself, worked out from files and clocks alone
//! (no git process, so it is safe under the daemon lock): a short feature name
//! from a helper's branch or folder, the stage the evidence supports, and how
//! long an item has been idle.

use regex::Regex;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use styr_core::work::WorkStage;

const HOUR_MS: i64 = 60 * 60 * 1000;
/// An item nobody touched for this long, with no helper working, is idle.
pub(super) const IDLE_AFTER_MS: i64 = 24 * HOUR_MS;

/// A checkout's git directories, read from its `.git` file or folder (also
/// from a subfolder of it).
struct Tree {
    gitdir: PathBuf,
    /// The repository's own `.git` (shared by its worktrees).
    common: PathBuf,
}

struct Entry {
    new: String,
    at_ms: i64,
    msg: String,
}

/// How much of a reflog's end is read: a large repository's log stays cheap.
const LOG_TAIL: u64 = 64 * 1024;

impl Tree {
    fn of(cwd: &Path) -> Option<Tree> {
        for dir in cwd.ancestors().take(6) {
            let dot = dir.join(".git");
            if dot.is_dir() {
                return Some(Tree {
                    gitdir: dot.clone(),
                    common: dot,
                });
            }
            if let Ok(text) = std::fs::read_to_string(&dot) {
                let git = text.trim().strip_prefix("gitdir:")?.trim();
                let gitdir = dir.join(git);
                let common = std::fs::read_to_string(gitdir.join("commondir"))
                    .map(|c| gitdir.join(c.trim()))
                    .unwrap_or_else(|_| gitdir.clone());
                return Some(Tree { gitdir, common });
            }
        }
        None
    }

    /// The branch checked out; `None` when detached.
    fn branch(&self) -> Option<String> {
        let head = std::fs::read_to_string(self.gitdir.join("HEAD")).ok()?;
        let name = head.trim().strip_prefix("ref: refs/heads/")?;
        (!name.is_empty()).then(|| name.to_owned())
    }

    fn reflog(&self, branch: &str) -> Vec<Entry> {
        use std::io::{Read, Seek, SeekFrom};
        let Ok(mut file) = std::fs::File::open(self.common.join("logs/refs/heads").join(branch))
        else {
            return vec![];
        };
        let len = file.metadata().map_or(0, |m| m.len());
        let cut = len > LOG_TAIL;
        if cut && file.seek(SeekFrom::Start(len - LOG_TAIL)).is_err() {
            return vec![];
        }
        let mut bytes = vec![];
        if file.read_to_end(&mut bytes).is_err() {
            return vec![];
        }
        let text = String::from_utf8_lossy(&bytes);
        let mut lines = text.lines();
        if cut {
            lines.next(); // a line cut in two
        }
        lines
            .filter_map(|line| {
                // "<old> <new> <name> <email> <seconds> <zone>\t<message>"
                let (head, msg) = line.split_once('\t')?;
                let parts: Vec<&str> = head.split(' ').collect();
                if parts.len() < 5 {
                    return None;
                }
                let seconds: i64 = parts[parts.len() - 2].parse().ok()?;
                Some(Entry {
                    new: parts[1].to_owned(),
                    at_ms: seconds * 1000,
                    msg: msg.to_owned(),
                })
            })
            .collect()
    }

    fn tip(&self, branch: &str, log: &[Entry]) -> Option<String> {
        let loose = || {
            std::fs::read_to_string(self.common.join("refs/heads").join(branch))
                .ok()
                .map(|t| t.trim().to_owned())
        };
        let packed = || {
            let text = std::fs::read_to_string(self.common.join("packed-refs")).ok()?;
            let name = format!("refs/heads/{branch}");
            text.lines().find_map(|l| {
                let (sha, r) = l.split_once(' ')?;
                (r == name).then(|| sha.to_owned())
            })
        };
        log.last()
            .map(|e| e.new.clone())
            .or_else(loose)
            .or_else(packed)
            .filter(|t| !t.is_empty())
    }
}

/// What git's files say about a helper's checkout.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Facts {
    pub branch: Option<String>,
    /// When the newest commit on the branch was made.
    pub commit_ms: Option<i64>,
    /// When main last merged the branch (or moved onto its tip).
    pub merged_ms: Option<i64>,
}

/// Read git's files for `cwd` (file I/O: never under the daemon lock).
pub(super) fn read(cwd: &Path) -> Facts {
    let Some(tree) = Tree::of(cwd) else {
        return Facts::default();
    };
    let Some(branch) = tree.branch() else {
        return Facts::default();
    };
    let log = tree.reflog(&branch);
    let commit_ms = log
        .iter()
        .filter(|e| e.msg.starts_with("commit") || e.msg.starts_with("cherry-pick"))
        .map(|e| e.at_ms)
        .max();
    let mut merged_ms = None;
    if !matches!(branch.as_str(), "main" | "master") {
        let tip = tree.tip(&branch, &log);
        let exact = format!("merge {branch}");
        for main in ["main", "master"] {
            for e in tree.reflog(main) {
                let named = e.msg == exact || e.msg.starts_with(&format!("{exact}:"));
                if named || tip.as_deref() == Some(e.new.as_str()) {
                    merged_ms = merged_ms.max(Some(e.at_ms));
                }
            }
        }
    }
    Facts {
        branch: Some(branch),
        commit_ms,
        merged_ms,
    }
}

const FRESH: std::time::Duration = std::time::Duration::from_secs(5);
const CACHE_MAX: usize = 256;
type Cache = std::collections::HashMap<PathBuf, (std::time::Instant, Facts)>;
static CACHE: LazyLock<std::sync::Mutex<Cache>> = LazyLock::new(Default::default);

/// The last facts read for `cwd`: memory only, so it may run under the lock.
pub(super) fn cached(cwd: &Path) -> Option<Facts> {
    CACHE.lock().ok()?.get(cwd).map(|(_, f)| f.clone())
}

/// Read (outside the lock) what isn't fresh in the cache yet.
pub(super) fn refresh(cwds: &[PathBuf]) {
    for cwd in cwds {
        let fresh = CACHE
            .lock()
            .ok()
            .and_then(|c| c.get(cwd).map(|(at, _)| at.elapsed() < FRESH))
            .unwrap_or(false);
        if fresh {
            continue;
        }
        let facts = read(cwd);
        if let Ok(mut cache) = CACHE.lock() {
            if cache.len() >= CACHE_MAX && !cache.contains_key(cwd) {
                let oldest = cache.iter().min_by_key(|(_, (at, _))| *at).map(|(k, _)| k.clone());
                if let Some(oldest) = oldest {
                    cache.remove(&oldest);
                }
            }
            cache.insert(cwd.clone(), (std::time::Instant::now(), facts));
        }
    }
}

/// "styrman/p2-edge-turn-pace" -> "Edge turn pace"; the folder "workcard" ->
/// "Workcard". `None` for a branch or folder that names no feature.
pub(super) fn feature_name(slug: &str) -> Option<String> {
    if slug.starts_with("night/") {
        return None;
    }
    let mut name = slug.rsplit('/').next()?;
    if let Some(rest) = name.strip_prefix('p')
        && let Some((digits, after)) = rest.split_once('-')
        && !digits.is_empty()
        && digits.chars().all(|c| c.is_ascii_digit())
    {
        name = after;
    }
    let words = name.replace(['-', '_'], " ");
    let words = words.split_whitespace().collect::<Vec<_>>().join(" ");
    if words.chars().count() < 3 || matches!(words.as_str(), "main" | "master" | "HEAD" | "develop")
    {
        return None;
    }
    let mut chars = words.chars();
    let first = chars.next()?;
    Some(first.to_uppercase().chain(chars).collect())
}

static LABEL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?i:context|goal|task|objective|brief|prompt)[ \t]*:[ \t]*").unwrap()
});

pub(super) fn has_label(title: &str) -> bool {
    LABEL.is_match(title.trim_start())
}

/// The title without a leading "Context:", "GOAL:" or "Task:" label.
pub(super) fn strip_label(title: &str) -> String {
    let rest = LABEL.replace(title.trim_start(), "");
    if rest.trim().is_empty() {
        return title.to_owned();
    }
    let mut chars = rest.chars();
    match chars.next() {
        Some(first) if first.is_lowercase() => first.to_uppercase().chain(chars).collect(),
        _ => rest.into_owned(),
    }
}

/// The brief has a `GOAL:` line: its title is the lead's own wording, kept.
pub(super) fn has_goal(brief: &str) -> bool {
    brief.lines().any(|line| {
        let line = line.trim_start_matches(|c: char| c.is_whitespace() || "*#>_`-".contains(c));
        line.get(..5).is_some_and(|l| l.eq_ignore_ascii_case("goal:"))
    })
}

/// A title that looks like a brief's first line, for items that were filed
/// before styrd noted where their title came from: a label, or a line cut short.
pub(super) fn looks_like_brief(title: &str) -> bool {
    has_label(title) || (title.ends_with('…') && title.chars().count() <= 60)
}

fn rank(stage: WorkStage) -> Option<u8> {
    Some(match stage {
        WorkStage::Writing => 0,
        WorkStage::Review => 1,
        WorkStage::Fixing => 2,
        WorkStage::Checks => 3,
        WorkStage::Ready => 4,
        _ => return None,
    })
}

/// What was seen of the helpers' work, after the item started.
#[derive(Default, Clone, Copy)]
pub(super) struct Evidence {
    pub committed: bool,
    pub checks_passed: bool,
    pub merged: bool,
}

/// The stage `evidence` supports, never behind `stage`: a commit moves a
/// writing item to fixing, passing checks to checks, a merge into main to
/// ready. Review, needs-you and closed items only move on to a later stage.
#[cfg(test)]
pub(super) fn lifted(stage: WorkStage, evidence: Evidence) -> WorkStage {
    match target_of(evidence) {
        Some(target) => apply(stage, target),
        None => stage,
    }
}

fn target_of(evidence: Evidence) -> Option<WorkStage> {
    if evidence.merged {
        Some(WorkStage::Ready)
    } else if evidence.checks_passed {
        Some(WorkStage::Checks)
    } else if evidence.committed {
        Some(WorkStage::Fixing)
    } else {
        None
    }
}

fn apply(stage: WorkStage, target: WorkStage) -> WorkStage {
    match (rank(stage), rank(target)) {
        (Some(0), Some(_)) => target,
        // A commit alone never sends a reviewed item back to fixing.
        (Some(now), Some(then)) if then > now && target != WorkStage::Fixing => target,
        _ => stage,
    }
}

/// The stage to show, and the furthest evidence stage reached so far (to keep:
/// a later failing run or a reset doesn't take a card back).
pub(super) fn settled(
    stage: WorkStage,
    reached: Option<WorkStage>,
    evidence: Evidence,
) -> (WorkStage, Option<WorkStage>) {
    let best = [reached, target_of(evidence)]
        .into_iter()
        .flatten()
        .max_by_key(|s| rank(*s));
    match best {
        Some(best) => (apply(stage, best), Some(best)),
        None => (stage, None),
    }
}

/// "Idle 3 days · helper waiting". `None` while anything changed within a day.
pub(super) fn idle_text(now_ms: i64, touched_ms: i64, helper: Option<&str>) -> Option<String> {
    let idle = now_ms - touched_ms;
    if idle <= IDLE_AFTER_MS {
        return None;
    }
    let hours = idle / HOUR_MS;
    let span = if hours < 48 {
        format!("{hours} hours")
    } else {
        format!("{} days", hours / 24)
    };
    Some(match helper {
        Some(state) => format!("Idle {span} · helper {state}"),
        None => format!("Idle {span}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_come_from_the_branch_or_folder() {
        assert_eq!(
            feature_name("styrman/p2-edge-turn-pace").as_deref(),
            Some("Edge turn pace")
        );
        assert_eq!(feature_name("workcard").as_deref(), Some("Workcard"));
        assert_eq!(feature_name("fix_menu_bar").as_deref(), Some("Fix menu bar"));
        assert_eq!(feature_name("main"), None);
        assert_eq!(feature_name("night/x/1-codex"), None);
        assert_eq!(feature_name("p2"), None);
    }

    #[test]
    fn labels_come_off_titles() {
        assert_eq!(
            strip_label("Context: Lunta is a reference manager…"),
            "Lunta is a reference manager…"
        );
        assert_eq!(strip_label("GOAL: make it fast"), "Make it fast");
        assert_eq!(strip_label("Context:"), "Context:");
        assert_eq!(strip_label("Menu fixes"), "Menu fixes");
        assert!(has_goal("Context: x\n**GOAL:** y"));
        assert!(!has_goal("Fix the goal: now"));
        assert!(looks_like_brief("Task: do it"));
        assert!(looks_like_brief("Lunta is a reference manager for…"));
        assert!(!looks_like_brief("Menu fixes"));
    }

    #[test]
    fn evidence_only_moves_a_stage_forward() {
        let commit = Evidence {
            committed: true,
            ..Default::default()
        };
        let checks = Evidence {
            checks_passed: true,
            committed: true,
            ..Default::default()
        };
        let merged = Evidence {
            merged: true,
            ..checks
        };
        assert_eq!(lifted(WorkStage::Writing, commit), WorkStage::Fixing);
        assert_eq!(lifted(WorkStage::Writing, checks), WorkStage::Checks);
        assert_eq!(lifted(WorkStage::Fixing, checks), WorkStage::Checks);
        assert_eq!(lifted(WorkStage::Writing, merged), WorkStage::Ready);
        // Later stages the lead set stay.
        assert_eq!(lifted(WorkStage::Review, commit), WorkStage::Review);
        assert_eq!(lifted(WorkStage::Ready, checks), WorkStage::Ready);
        assert_eq!(lifted(WorkStage::Checks, commit), WorkStage::Checks);
        for closed in [WorkStage::NeedsYou, WorkStage::Installed, WorkStage::Dropped] {
            assert_eq!(lifted(closed, merged), closed);
        }
        assert_eq!(lifted(WorkStage::Writing, Evidence::default()), WorkStage::Writing);
    }

    #[test]
    fn idle_needs_over_a_day() {
        let now = 10 * 24 * HOUR_MS;
        assert_eq!(idle_text(now, now - 23 * HOUR_MS, Some("waiting")), None);
        assert_eq!(
            idle_text(now, now - 30 * HOUR_MS, None).as_deref(),
            Some("Idle 30 hours")
        );
        assert_eq!(
            idle_text(now, now - 75 * HOUR_MS, Some("waiting")).as_deref(),
            Some("Idle 3 days · helper waiting")
        );
    }

    #[test]
    fn a_worktree_gives_its_branch_and_commits() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo/.git");
        let git = repo.join("worktrees/wt");
        std::fs::create_dir_all(&git).unwrap();
        std::fs::create_dir_all(repo.join("logs/refs/heads/styrman")).unwrap();
        std::fs::write(git.join("HEAD"), "ref: refs/heads/styrman/p2-edge-turn-pace\n").unwrap();
        std::fs::write(git.join("commondir"), "../..\n").unwrap();
        let tree = dir.path().join("wt");
        std::fs::create_dir_all(tree.join("sub")).unwrap();
        std::fs::write(tree.join(".git"), format!("gitdir: {}\n", git.display())).unwrap();
        let line = |old: &str, new: &str, at: i64, msg: &str| {
            format!("{old} {new} A B <a@b> {at} +0100\t{msg}\n")
        };
        let zero = "0".repeat(40);
        let tip = "a".repeat(40);
        std::fs::write(
            repo.join("logs/refs/heads/styrman/p2-edge-turn-pace"),
            line(&zero, &"b".repeat(40), 100, "branch: Created from HEAD")
                + &line(&"b".repeat(40), &tip, 200, "commit: Fix it"),
        )
        .unwrap();
        // A merge of a branch with a longer name is not this branch's merge.
        std::fs::write(
            repo.join("logs/refs/heads/main"),
            line(&"b".repeat(40), &"c".repeat(40), 250, "merge styrman/p2-edge-turn-pace-extra: Fast-forward")
                + &line(&"c".repeat(40), &"d".repeat(40), 300, "merge styrman/p2-edge-turn-pace: Merge made"),
        )
        .unwrap();

        // From a subfolder too.
        let facts = read(&tree.join("sub"));
        assert_eq!(facts.branch.as_deref(), Some("styrman/p2-edge-turn-pace"));
        assert_eq!(facts.commit_ms, Some(200_000));
        assert_eq!(facts.merged_ms, Some(300_000));
        std::fs::write(
            repo.join("logs/refs/heads/main"),
            line(&"b".repeat(40), &"c".repeat(40), 250, "merge styrman/p2-edge-turn-pace-extra: Fast-forward"),
        )
        .unwrap();
        assert_eq!(read(&tree).merged_ms, None);
        // A pull that moved main onto the tip counts, with the tip in packed-refs.
        std::fs::remove_file(repo.join("logs/refs/heads/styrman/p2-edge-turn-pace")).unwrap();
        std::fs::write(
            repo.join("packed-refs"),
            format!("# pack-refs\n{tip} refs/heads/styrman/p2-edge-turn-pace\n"),
        )
        .unwrap();
        std::fs::write(repo.join("logs/refs/heads/main"), line(&"b".repeat(40), &tip, 400, "pull: Fast-forward")).unwrap();
        assert_eq!(read(&tree).merged_ms, Some(400_000));
    }

    #[test]
    fn a_reached_stage_is_kept() {
        let checks = Evidence {
            checks_passed: true,
            ..Default::default()
        };
        let (shown, reached) = settled(WorkStage::Writing, None, checks);
        assert_eq!((shown, reached), (WorkStage::Checks, Some(WorkStage::Checks)));
        // The next run fails: the evidence is gone, the stage stays.
        let (shown, reached) = settled(WorkStage::Writing, reached, Evidence::default());
        assert_eq!(shown, WorkStage::Checks);
        assert_eq!(reached, Some(WorkStage::Checks));
    }
}
