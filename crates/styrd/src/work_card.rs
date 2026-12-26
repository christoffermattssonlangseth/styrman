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

/// A checkout's git directories, read from its `.git` file or folder.
pub(super) struct Tree {
    gitdir: PathBuf,
    /// The repository's own `.git` (shared by its worktrees).
    common: PathBuf,
}

struct Entry {
    new: String,
    at_ms: i64,
    msg: String,
}

impl Tree {
    pub(super) fn of(cwd: &Path) -> Option<Tree> {
        let dot = cwd.join(".git");
        if dot.is_dir() {
            return Some(Tree {
                gitdir: dot.clone(),
                common: dot,
            });
        }
        let text = std::fs::read_to_string(&dot).ok()?;
        let dir = text.trim().strip_prefix("gitdir:")?.trim();
        let gitdir = cwd.join(dir);
        let common = std::fs::read_to_string(gitdir.join("commondir"))
            .map(|c| gitdir.join(c.trim()))
            .unwrap_or_else(|_| gitdir.clone());
        Some(Tree { gitdir, common })
    }

    /// The branch checked out; `None` when detached.
    pub(super) fn branch(&self) -> Option<String> {
        let head = std::fs::read_to_string(self.gitdir.join("HEAD")).ok()?;
        let name = head.trim().strip_prefix("ref: refs/heads/")?;
        (!name.is_empty()).then(|| name.to_owned())
    }

    fn reflog(&self, branch: &str) -> Vec<Entry> {
        let Ok(text) = std::fs::read_to_string(self.common.join("logs/refs/heads").join(branch))
        else {
            return vec![];
        };
        text.lines()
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

    fn tip(&self, branch: &str) -> Option<String> {
        self.reflog(branch)
            .pop()
            .map(|e| e.new)
            .or_else(|| {
                std::fs::read_to_string(self.common.join("refs/heads").join(branch))
                    .ok()
                    .map(|t| t.trim().to_owned())
            })
            .filter(|t| !t.is_empty())
    }

    /// A commit was made on `branch` after `since_ms`.
    pub(super) fn committed_since(&self, branch: &str, since_ms: i64) -> bool {
        let log = self.reflog(branch);
        if log.is_empty() {
            let modified = std::fs::metadata(self.common.join("refs/heads").join(branch))
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as i64);
            return modified.is_some_and(|at| at > since_ms);
        }
        log.iter()
            .any(|e| e.msg.starts_with("commit") && e.at_ms > since_ms)
    }

    /// `main` (or `master`) moved onto `branch`'s tip, or merged it, after
    /// `since_ms`.
    pub(super) fn merged_since(&self, branch: &str, since_ms: i64) -> bool {
        if matches!(branch, "main" | "master") {
            return false;
        }
        let tip = self.tip(branch);
        let merge = format!("merge {branch}");
        ["main", "master"].iter().any(|main| {
            self.reflog(main).iter().any(|e| {
                e.at_ms > since_ms && (e.msg.contains(&merge) || tip.as_deref() == Some(e.new.as_str()))
            })
        })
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
pub(super) fn lifted(stage: WorkStage, evidence: Evidence) -> WorkStage {
    let target = if evidence.merged {
        WorkStage::Ready
    } else if evidence.checks_passed {
        WorkStage::Checks
    } else if evidence.committed {
        WorkStage::Fixing
    } else {
        return stage;
    };
    match (rank(stage), rank(target)) {
        (Some(0), Some(_)) => target,
        // A commit alone never sends a reviewed item back to fixing.
        (Some(now), Some(then)) if then > now && target != WorkStage::Fixing => target,
        _ => stage,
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
        std::fs::create_dir_all(&tree).unwrap();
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
        std::fs::write(
            repo.join("logs/refs/heads/main"),
            line(&"b".repeat(40), &tip, 300, "merge styrman/p2-edge-turn-pace: Fast-forward"),
        )
        .unwrap();

        let found = Tree::of(&tree).unwrap();
        let branch = found.branch().unwrap();
        assert_eq!(branch, "styrman/p2-edge-turn-pace");
        assert!(found.committed_since(&branch, 150_000));
        assert!(!found.committed_since(&branch, 250_000));
        assert!(found.merged_since(&branch, 250_000));
        assert!(!found.merged_since(&branch, 350_000));
    }
}
