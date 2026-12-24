//! Git operations shared by recurring jobs and isolated sessions.

use super::Daemon;
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::time::Duration;
use styr_core::jobs::{JobChecks, JobReview};

pub(super) const GIT_TIMEOUT: Duration = Duration::from_secs(120);
const FALLBACK_NAME: &str = "Styrman";
const FALLBACK_EMAIL: &str = "styrman@localhost";

pub(super) fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let out = crate::changes::git_for(
        dir,
        &[&["-c", "core.hooksPath=/dev/null"][..], args].concat(),
        GIT_TIMEOUT,
    )
    .with_context(|| format!("git {}", args.join(" ")))?;
    Ok(out.trim().to_owned())
}

/// The repository's top folder holding `dir` (canonical). Inside the git
/// folder (a job run's worktree is there), the repository's main checkout: a
/// run's worktree is never a repository with jobs of its own.
pub(crate) fn repo_top(dir: &Path) -> Result<PathBuf> {
    let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    let not_git = || format!("{} isn't in a git repository", dir.display());
    let common = git(
        &dir,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .with_context(not_git)?;
    let common = PathBuf::from(common);
    let common = common.canonicalize().unwrap_or(common);
    if dir.starts_with(&common) {
        // The first worktree git lists is the main one (none for a bare repo).
        let main = git(&dir, &["worktree", "list", "--porcelain"])?
            .lines()
            .next()
            .and_then(|l| l.strip_prefix("worktree "))
            .map(PathBuf::from)
            .filter(|m| !m.starts_with(&common) && m.join(".git").exists())
            .with_context(|| format!("{} is inside a git folder, not a checkout", dir.display()))?;
        return Ok(main.canonicalize().unwrap_or(main));
    }
    let top = git(&dir, &["rev-parse", "--show-toplevel"]).with_context(not_git)?;
    let top = PathBuf::from(top);
    Ok(top.canonicalize().unwrap_or(top))
}

pub(super) fn branch_exists(repo: &Path, branch: &str) -> bool {
    git(
        repo,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ],
    )
    .is_ok()
}

pub(super) fn create(
    repo: &Path,
    directory: &str,
    id: &str,
    stem: &str,
    base_commit: &str,
) -> Result<(String, PathBuf)> {
    let mut branch = stem.to_owned();
    let mut k = 2;
    while branch_exists(repo, &branch) {
        branch = format!("{stem}-{k}");
        k += 1;
    }
    let common = PathBuf::from(git(
        repo,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?);
    let parent = common.join(directory);
    std::fs::create_dir_all(&parent)?;
    let tree = parent.join(id);
    git(
        repo,
        &[
            "worktree",
            "add",
            "-b",
            &branch,
            "--",
            &tree.to_string_lossy(),
            base_commit,
        ],
    )
    .context("couldn't make the run's worktree")?;
    Ok((branch, tree))
}

pub(super) fn branch_tip(repo: &Path, branch: &str) -> Result<String> {
    git(
        repo,
        &["rev-parse", "--verify", &format!("refs/heads/{branch}")],
    )
}

pub(super) fn commit_count(repo: &Path, base: &str, tip: &str) -> Result<u32> {
    Ok(
        git(repo, &["rev-list", "--count", &format!("{base}..{tip}")])?
            .parse()
            .unwrap_or(0),
    )
}

pub(super) fn on_branch(tree: &Path, branch: &str) -> bool {
    git(tree, &["symbolic-ref", "--quiet", "HEAD"])
        .is_ok_and(|head| head == format!("refs/heads/{branch}"))
}

pub(super) fn remove(repo: &Path, tree: &Path) -> Result<()> {
    git(
        repo,
        &["worktree", "remove", "--force", &tree.to_string_lossy()],
    )?;
    Ok(())
}

pub(super) fn remove_clean(repo: &Path, tree: &Path) -> Result<()> {
    git(repo, &["worktree", "remove", &tree.to_string_lossy()])?;
    Ok(())
}

pub(super) fn delete_branch(repo: &Path, branch: &str) -> Result<()> {
    git(repo, &["branch", "-D", branch])?;
    Ok(())
}

pub(super) fn fast_forward(
    repo: &Path,
    base: &str,
    branch: &str,
    tip: &str,
    n: u32,
    include_untracked: bool,
    ignore_untracked: &[String],
) -> Result<(JobReview, String)> {
    let current = git(repo, &["symbolic-ref", "--quiet", "--short", "HEAD"]).ok();
    let untracked = if !include_untracked {
        "--untracked-files=no"
    } else if ignore_untracked.is_empty() {
        "--untracked-files=normal"
    } else {
        // File by file, so the ones to ignore can be told apart.
        "--untracked-files=all"
    };
    let dirty = git(repo, &["status", "--porcelain", untracked])?
        .lines()
        .any(|l| {
            !l.strip_prefix("?? ")
                .is_some_and(|p| ignore_untracked.iter().any(|i| i == p.trim_matches('"')))
        });
    let commits = if n == 1 {
        "1 commit".to_owned()
    } else {
        format!("{n} commits")
    };
    Ok(if current.as_deref() != Some(base) {
        (
            JobReview::Approved,
            format!(
                "branch {branch} is ready to merge into {base} (your checkout is on {})",
                current.as_deref().unwrap_or("no branch")
            ),
        )
    } else if dirty {
        (
            JobReview::Approved,
            format!("branch {branch} is ready to merge (your checkout has uncommitted changes)"),
        )
    } else {
        match git(repo, &["merge", "--ff-only", "--quiet", tip]) {
            Ok(_) => (
                JobReview::Merged,
                format!("{base} fast-forwarded to {branch} ({commits})"),
            ),
            Err(_) => (
                JobReview::Approved,
                format!(
                    "branch {branch} is ready to merge ({base} has moved on, so it can't fast-forward)"
                ),
            ),
        }
    })
}

pub(super) fn commit_left_over(tree: &Path, msg: &str) -> Result<()> {
    git(tree, &["add", "-A"])?;
    git_as_committer(tree, &["commit", "-q", "--no-verify", "-m", msg])?;
    Ok(())
}

/// Run a git command that may commit: unsigned, and as Styrman where the user
/// has no name or email set.
pub(super) fn git_as_committer(tree: &Path, command: &[&str]) -> Result<String> {
    let mut args = vec!["-c", "commit.gpgsign=false"];
    let name = git(tree, &["config", "user.name"]).unwrap_or_default();
    let email = git(tree, &["config", "user.email"]).unwrap_or_default();
    let (fallback_name, fallback_email) = (
        format!("user.name={FALLBACK_NAME}"),
        format!("user.email={FALLBACK_EMAIL}"),
    );
    if name.is_empty() {
        args.extend(["-c", &fallback_name]);
    }
    if email.is_empty() {
        args.extend(["-c", &fallback_email]);
    }
    args.extend(command);
    git(tree, &args)
}

impl Daemon {
    /// The project's checks in the run's worktree, or None with nothing to run.
    pub(super) fn worktree_checks(&self, tree: &Path) -> Option<JobChecks> {
        self.checks_in(tree, tree, &self.checks.shell())
    }

    /// The checks configured in `config_from`, run in `tree` with `shell`.
    pub(super) fn checks_in(
        &self,
        tree: &Path,
        config_from: &Path,
        shell: &super::checks::Shell,
    ) -> Option<JobChecks> {
        self.checks_in_with_tail(tree, config_from, shell)
            .map(|(c, _)| c)
    }

    /// As `checks_in`, with the output's tail.
    pub(super) fn checks_in_with_tail(
        &self,
        tree: &Path,
        config_from: &Path,
        shell: &super::checks::Shell,
    ) -> Option<(JobChecks, String)> {
        let plan = super::checks::plan_for(config_from);
        if let Some(verdict) = plan.config_verdict() {
            let output = verdict.summary.clone();
            return Some((verdict, output));
        }
        if plan.config_off || plan.commands.is_empty() {
            return None;
        }
        let out = super::checks::execute(
            tree,
            &plan.commands,
            Duration::from_secs(plan.timeout_secs),
            shell,
        );
        let (passed, failed) = out.tally.counts();
        let mut summary = super::checks::summarize(
            out.state,
            passed,
            failed,
            out.failing.as_ref(),
            plan.timeout_secs,
        );
        summary.push_str(&format!(" · {} s", out.duration.as_secs()));
        Some((
            JobChecks {
                state: out.state,
                summary,
            },
            out.tail.text(),
        ))
    }
}
