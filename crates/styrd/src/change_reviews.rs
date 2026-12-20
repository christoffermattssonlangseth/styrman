//! Per-device, per-session bookmarks for the Changes sheet.

use super::{Daemon, checks};
use crate::changes::{Changes, git, read, truncate_diff};
use crate::store::review_store::ReviewBookmark;
use anyhow::{Result, bail};
use std::path::Path;
use styr_core::checks::ChecksFreshness;
use styr_core::event::{TimestampMs, now_ms};
use styr_core::ids::SessionId;
use styr_core::phone::{ChangesReview, ChangesSinceReview};

#[derive(PartialEq, Eq)]
struct ReviewTree {
    commit: Option<String>,
    tree: String,
}

impl ReviewTree {
    fn capture(root: &Path) -> Result<Self> {
        let commit = git(root, &["rev-parse", "--verify", "-q", "HEAD"])
            .ok()
            .map(|sha| sha.trim().to_owned());
        let tree = crate::checkpoints::snapshot_review_tree(root)?;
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
        let at_ms = now_ms();
        let Some(root) = checks::repo_root(cwd) else {
            return Ok((read(cwd)?, None));
        };
        let (bookmark, baseline) = {
            let inner = self.lock();
            (
                inner.store.changes_review(device, session)?,
                inner.store.latest_finished_checks_baseline(&root)?,
            )
        };
        let mut review = ChangesReview {
            snapshot: None,
            since: None,
            checks_stale: false,
            error: None,
        };
        let capture = (|| {
            if let Some(reason) = crate::checkpoints::check_limits(&root, Default::default())? {
                bail!("{reason}");
            }
            ReviewTree::capture(&root)
        })();
        let changes = read(cwd)?;
        let checks_stale =
            checks::checkout_freshness(&root, baseline.as_deref()) == ChecksFreshness::Changed;
        // The ordinary diff is read directly from the checkout. Only offer its
        // bookmark if the tree stayed the same across that read.
        let current = capture.and_then(|before| {
            let after = ReviewTree::capture(&root)?;
            anyhow::ensure!(before == after, "the folder changed while reading");
            Ok(after)
        });
        let current = match current {
            Ok(current) => current,
            Err(error) => {
                if mark_reviewed.is_some() || bookmark.is_some() {
                    review.error = Some(format!("Couldn't read the review snapshot: {error:#}"));
                }
                return Ok((changes, Some(review)));
            }
        };
        review.checks_stale = checks_stale;
        let stamp = current.stamp();
        let mut bookmark = bookmark.filter(|b| b.root == root);
        if let Some(requested) = mark_reviewed {
            if requested != stamp {
                review.error = Some("The folder changed. Review the refreshed changes before marking them reviewed.".into());
            } else {
                match self.save_review_bookmark(device, session, &root, &current, at_ms) {
                    Ok(saved) => bookmark = Some(saved),
                    Err(error) => {
                        review.error = Some(format!("Couldn't mark reviewed: {error:#}"));
                    }
                }
            }
        }
        review.snapshot = Some(stamp);
        if let Some(bookmark) = bookmark {
            match git(
                &root,
                &[
                    "diff",
                    "--no-color",
                    "--no-ext-diff",
                    "--no-textconv",
                    "-U3",
                    &bookmark.tree,
                    &current.tree,
                    "--",
                ],
            ) {
                Ok(mut diff) => {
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
        update_review_ref(root, &[&review.ref_name, &review.tree])?;
        let replace = || {
            let mut inner = self.lock();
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
                if let Some(previous) = previous {
                    // The original path may now resolve to a different checkout.
                    if checks::repo_root(&previous.root).as_ref() == Some(&previous.root) {
                        let _ = update_review_ref(
                            &previous.root,
                            &["-d", &previous.ref_name, &previous.tree],
                        );
                    }
                }
                Ok(review)
            }
            Err(error) => {
                let _ = update_review_ref(root, &["-d", &review.ref_name, &review.tree]);
                Err(error)
            }
        }
    }
}

fn update_review_ref(root: &Path, args: &[&str]) -> Result<()> {
    let mut command = vec!["-c", "core.hooksPath=/dev/null", "update-ref"];
    command.extend(args);
    git(root, &command)?;
    Ok(())
}
