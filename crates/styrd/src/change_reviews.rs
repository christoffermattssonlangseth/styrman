//! Per-device, per-session bookmarks for the Changes sheet.

use super::{Daemon, checks};
use crate::changes::{Changes, git, read, truncate_diff};
use crate::checkpoints;
use crate::store::review_store::ReviewBookmark;
use anyhow::{Context, Result, bail};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use styr_core::checks::ChecksFreshness;
use styr_core::event::{TimestampMs, now_ms};
use styr_core::ids::SessionId;
use styr_core::phone::{ChangesReview, ChangesSinceReview};

struct ReviewTree {
    commit: Option<String>,
    tree: String,
}

impl ReviewTree {
    fn capture(root: &Path, env: &[(&str, &str)]) -> Result<Self> {
        if let Some(reason) = checkpoints::check_limits(root, Default::default())? {
            bail!("{reason}");
        }
        let commit = git(root, &["rev-parse", "--verify", "-q", "HEAD"])
            .ok()
            .map(|sha| sha.trim().to_owned());
        let tree = checkpoints::snapshot_review_tree(root, env)?;
        Ok(Self { commit, tree })
    }

    fn stamp(&self) -> String {
        format!("{}:{}", self.commit.as_deref().unwrap_or(""), self.tree)
    }
}

impl Daemon {
    pub(crate) fn changes_with_review(
        &self,
        cwd: &Path,
        session: &SessionId,
        device: &str,
        mark_reviewed: Option<&str>,
    ) -> Result<(Changes, Option<ChangesReview>)> {
        let mut review = ChangesReview {
            snapshot: None,
            since: None,
            checks_stale: false,
            error: None,
        };
        let bookmark = self.lock().store.changes_review(device, session)?;
        if bookmark.is_none() && mark_reviewed.is_none() {
            return Ok((read(cwd)?, Some(review)));
        }
        let Some(root) = checks::repo_root(cwd) else {
            return Ok((read(cwd)?, None));
        };
        let mut bookmark = bookmark.filter(|b| b.root == root);
        if bookmark.is_none() && mark_reviewed.is_none() {
            return Ok((read(cwd)?, Some(review)));
        }
        let at_ms = now_ms();
        let requested = mark_reviewed.filter(|mark| !mark.is_empty());
        let current = (|| {
            let git_dir = common_git_dir(&root)?;
            // Only a confirmed bookmark needs objects in the repository.
            let objects = requested
                .is_none()
                .then(|| temporary_objects(&git_dir))
                .transpose()?;
            let current = ReviewTree::capture(&root, &object_env(objects.as_ref())?)?;
            Ok::<_, anyhow::Error>((git_dir, objects, current))
        })();
        // Capture before the live diff. If edits arrive while reading it, a
        // later confirmation must match the captured version before it saves.
        let changes = read(cwd)?;
        let (git_dir, objects, current) = match current {
            Ok(capture) => capture,
            Err(error) => {
                review.error = Some(format!("Couldn't read the review snapshot: {error:#}"));
                return Ok((changes, Some(review)));
            }
        };
        let stamp = current.stamp();
        if let Some(requested) = requested {
            if requested != stamp {
                review.error = Some("The folder changed. Review the refreshed changes before marking them reviewed.".into());
            } else {
                match self.save_review_bookmark(device, session, &root, &git_dir, &current, at_ms) {
                    Ok(saved) => bookmark = Some(saved),
                    Err(error) => {
                        review.error = Some(format!("Couldn't mark reviewed: {error:#}"));
                    }
                }
            }
        }
        review.snapshot = Some(stamp);
        if let Some(bookmark) = bookmark {
            let baseline = self
                .lock()
                .store
                .latest_review_checks_baseline(session, &root)?;
            review.checks_stale =
                checks::checkout_freshness(&root, baseline.as_deref()) == ChecksFreshness::Changed;
            match checkpoints::git_bytes(
                &root,
                &[
                    "diff",
                    "--no-color",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--find-renames",
                    "-U3",
                    &bookmark.tree,
                    &current.tree,
                    "--",
                ],
                None,
                &object_env(objects.as_ref())?,
                usize::MAX,
            ) {
                Ok(bytes) => {
                    let mut diff = String::from_utf8_lossy(&bytes).into_owned();
                    let truncated = truncate_diff(&mut diff);
                    review.since = Some(ChangesSinceReview {
                        at_ms: bookmark.at_ms,
                        commit: bookmark.commit,
                        diff,
                        truncated,
                    });
                }
                Err(error) => {
                    review.error.get_or_insert_with(|| {
                        format!("Couldn't read changes since the last review: {error:#}")
                    });
                }
            }
        }
        Ok((changes, Some(review)))
    }

    fn save_review_bookmark(
        &self,
        device: &str,
        session: &SessionId,
        root: &Path,
        git_dir: &Path,
        current: &ReviewTree,
        at_ms: TimestampMs,
    ) -> Result<ReviewBookmark> {
        let review = ReviewBookmark {
            root: root.to_owned(),
            ref_name: format!("refs/styrman/reviews/{}", ulid::Ulid::generate()),
            commit: current.commit.clone(),
            tree: current.tree.clone(),
            at_ms,
        };
        let _refs = self.review_refs.lock().unwrap_or_else(|p| p.into_inner());
        self.lock().store.remember_review_git_dir(root, git_dir)?;
        update_review_ref(git_dir, &[&review.ref_name, &review.tree, ""])?;
        let replace = || {
            let mut inner = self.lock();
            let person = inner
                .store
                .active_phone_person(device)?
                .context("this device is no longer active")?;
            anyhow::ensure!(
                inner.store.team_mode()? == crate::policy::Mode::Personal
                    || person.is_some_and(|p| p.role == crate::policy::Role::Owner),
                "Only the owner can mark changes reviewed."
            );
            let previous = inner.store.changes_review(device, session)?;
            anyhow::ensure!(
                previous.as_ref().is_none_or(|b| b.at_ms <= at_ms),
                "a newer review was already saved"
            );
            inner.store.save_changes_review(device, session, &review)?;
            Ok(previous)
        };
        match replace() {
            Ok(previous) => {
                let roots =
                    std::iter::once(root.to_owned()).chain(previous.into_iter().map(|b| b.root));
                self.sweep_review_refs_locked(roots);
                Ok(review)
            }
            Err(error) => {
                let _ = update_review_ref(git_dir, &["-d", &review.ref_name, &review.tree]);
                Err(error)
            }
        }
    }

    pub(crate) fn recover_review_refs(&self) {
        let _refs = self.review_refs.lock().unwrap_or_else(|p| p.into_inner());
        let roots = (|| {
            let mut inner = self.lock();
            let roots = inner.store.review_startup_folders()?;
            inner.store.delete_revoked_reviews()?;
            Ok::<_, anyhow::Error>(roots)
        })();
        match roots {
            Ok(roots) => self.sweep_review_refs_locked(roots),
            Err(error) => tracing::warn!(%error, "could not recover review refs"),
        }
    }

    pub(super) fn sweep_review_refs(&self, roots: Vec<PathBuf>) {
        let _refs = self.review_refs.lock().unwrap_or_else(|p| p.into_inner());
        self.sweep_review_refs_locked(roots);
    }

    fn sweep_review_refs_locked(&self, roots: impl IntoIterator<Item = PathBuf>) {
        if let Err(error) = self.try_sweep_review_refs(roots) {
            tracing::warn!(%error, "could not sweep review refs");
        }
    }

    fn try_sweep_review_refs(&self, roots: impl IntoIterator<Item = PathBuf>) -> Result<()> {
        let roots: HashSet<_> = roots.into_iter().collect();
        let (known, live) = {
            let inner = self.lock();
            (
                inner.store.review_git_dirs()?,
                inner.store.live_review_refs()?,
            )
        };
        let mut dirs: HashSet<_> = known
            .iter()
            .filter(|(root, _)| roots.contains(root))
            .map(|(_, dir)| dir.clone())
            .collect();
        for root in roots {
            if let Ok(dir) = common_git_dir(&root) {
                if !known.contains(&(root.clone(), dir.clone())) {
                    self.lock().store.remember_review_git_dir(&root, &dir)?;
                }
                dirs.insert(dir);
            }
        }
        for dir in dirs {
            if let Err(error) = sweep_git_dir(&dir, &live) {
                tracing::debug!(%error, dir = %dir.display(), "could not sweep checkout's review refs");
            }
        }
        Ok(())
    }
}

fn common_git_dir(root: &Path) -> Result<PathBuf> {
    let dir = git(
        root,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    Ok(PathBuf::from(dir.trim_end_matches('\n')).canonicalize()?)
}

fn temporary_objects(git_dir: &Path) -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    let info = dir.path().join("info");
    std::fs::create_dir(&info)?;
    let alternate = git_dir.join("objects");
    let path = alternate
        .to_str()
        .context("Git object directory is not UTF-8")?;
    std::fs::write(info.join("alternates"), format!("{path}\n"))?;
    Ok(dir)
}

fn object_env(objects: Option<&tempfile::TempDir>) -> Result<Vec<(&str, &str)>> {
    objects.map_or(Ok(vec![]), |dir| {
        let path = dir
            .path()
            .to_str()
            .context("temporary object directory is not UTF-8")?;
        Ok(vec![("GIT_OBJECT_DIRECTORY", path)])
    })
}

fn sweep_git_dir(git_dir: &Path, live: &HashSet<String>) -> Result<()> {
    let refs = git(
        git_dir,
        &[
            "--git-dir=.",
            "for-each-ref",
            "--format=%(refname) %(objectname)",
            "refs/styrman/reviews/",
        ],
    )?;
    for (name, tree) in refs.lines().filter_map(|line| line.split_once(' ')) {
        if !live.contains(name) {
            update_review_ref(git_dir, &["-d", name, tree])?;
        }
    }
    Ok(())
}

fn update_review_ref(git_dir: &Path, args: &[&str]) -> Result<()> {
    let mut command = vec![
        "--git-dir=.",
        "-c",
        "core.hooksPath=/dev/null",
        "update-ref",
        "--no-deref",
    ];
    command.extend(args);
    git(git_dir, &command)?;
    Ok(())
}
