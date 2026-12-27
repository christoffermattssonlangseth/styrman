//! Isolated worktrees for ordinary shared sessions.

use super::{Daemon, reviews::ApplyReview, worktrees::*};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::{Arc, MutexGuard};
use std::time::{Duration, Instant};
use styr_core::branches::{BranchAction, BranchResult, SessionBranch};
use styr_core::event::now_ms;
use styr_core::ids::{AgentKind, DeviceId, SessionId};
use styr_core::jobs::JobReview;
use styr_core::{SessionStatus, ipc::SessionUpdate};

#[derive(PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct BranchRecord {
    pub info: SessionBranch,
    pub tree: PathBuf,
    pub base_commit: String,
    pub checked_tip: Option<String>,
    /// Tip and digest of the blocking report already shown to the user.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) blocked_review: Option<String>,
}

pub(super) type BranchReviewer<'a> = dyn Fn(&Path, &str, &str) -> Result<ApplyReview> + 'a;

/// A night attempt's branch (`night/<name>/<n>-<agent>`).
pub(crate) fn is_night_branch(branch: &str) -> bool {
    branch.starts_with("night/")
}

impl Daemon {
    pub(crate) fn start_worktree_session(
        self: &Arc<Self>,
        agent: AgentKind,
        cwd: &str,
        base: Option<&str>,
        prompt: Option<String>,
        device: DeviceId,
        workspace: Option<&str>,
        owner: Option<&str>,
        size: Option<styr_core::size::SizeChoice>,
        include_handoffs: bool,
        permit: Option<&super::goal_permit::PermitStart>,
    ) -> Result<SessionId> {
        ensure!(
            crate::launcher::launchable_agents().contains(&agent),
            "{agent} isn't set up on the machine (run `styr setup`)"
        );
        self.start_worktree_session_with(
            agent,
            cwd,
            base,
            prompt,
            device,
            workspace,
            owner,
            size,
            None,
            include_handoffs,
            |title: &str, cwd: &Path, command: &str, launch: &str, workspace: Option<&str>| {
                let open = self.worktree_opener();
                match permit {
                    Some(permit) => {
                        self.open_permitted(permit, title, cwd, command, launch, workspace, open)
                    }
                    None => open(title, cwd, command, launch, workspace),
                }
            },
        )
    }

    pub(super) fn worktree_opener(&self) -> crate::launcher::TerminalOpener {
        #[cfg(feature = "testkit")]
        if let Some(open) = self.lead_test_terminal.get() {
            return *open;
        }
        crate::launcher::open_terminal
    }

    pub(crate) fn start_worktree_session_with<F>(
        self: &Arc<Self>,
        agent: AgentKind,
        cwd: &str,
        base: Option<&str>,
        prompt: Option<String>,
        device: DeviceId,
        workspace: Option<&str>,
        owner: Option<&str>,
        size: Option<styr_core::size::SizeChoice>,
        form: Option<styr_core::forms::FormSubmission>,
        include_handoffs: bool,
        open: F,
    ) -> Result<SessionId>
    where
        F: FnOnce(&str, &Path, &str, &str, Option<&str>) -> Result<&'static str>,
    {
        let cwd = crate::launcher::inside_home(Path::new(cwd))?;
        let repo = crate::launcher::inside_home(&repo_top(&cwd)?)?;
        let common = git(
            &repo,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )?;
        crate::launcher::inside_home(Path::new(&common))?;
        self.launch_worktree(
            agent,
            &repo,
            base,
            None,
            prompt,
            device,
            workspace,
            owner,
            size,
            None,
            form,
            include_handoffs,
            open,
        )
    }

    /// `stem`: the branch name to use (made unique); `styrman/<agent>-<time>` if None.
    /// `base_commit`: start from this commit (on `base`) instead of `base`'s tip.
    pub(crate) fn launch_worktree<F>(
        self: &Arc<Self>,
        agent: AgentKind,
        repo: &Path,
        base: Option<&str>,
        base_commit: Option<&str>,
        prompt: Option<String>,
        device: DeviceId,
        workspace: Option<&str>,
        owner: Option<&str>,
        size: Option<styr_core::size::SizeChoice>,
        stem: Option<String>,
        form: Option<styr_core::forms::FormSubmission>,
        include_handoffs: bool,
        open: F,
    ) -> Result<SessionId>
    where
        F: FnOnce(&str, &Path, &str, &str, Option<&str>) -> Result<&'static str>,
    {
        // Reviews can spend minutes checking an existing branch. Creating a new
        // branch only needs to serialize name allocation against other creations.
        let _operation = self
            .branch_creation
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let base = match base {
            Some(base) => base.to_owned(),
            None => git(repo, &["symbolic-ref", "--quiet", "--short", "HEAD"])
                .context("the checkout is detached; specify a base branch")?,
        };
        git(repo, &["check-ref-format", &format!("refs/heads/{base}")])
            .with_context(|| format!("invalid local branch name {base}"))?;
        let tip = branch_tip(repo, &base).with_context(|| format!("no local branch {base}"))?;
        let base_commit = match base_commit {
            None => tip,
            Some(c) => {
                let c = git(
                    repo,
                    &[
                        "rev-parse",
                        "--verify",
                        "--quiet",
                        &format!("{c}^{{commit}}"),
                    ],
                )
                .with_context(|| format!("no commit {c}"))?;
                ensure!(
                    c == tip || git(repo, &["merge-base", "--is-ancestor", &c, &tip]).is_ok(),
                    "{c} isn't on {base}"
                );
                c
            }
        };
        let launch = crate::launcher::random_hex();
        let native = super::placeholder_native(agent, &launch);
        let (record, _) = self
            .lock()
            .store
            .upsert_session(&SessionUpdate::for_native(native), now_ms())?;
        let session = record.id;
        let mut created = None;
        let result = (|| {
            self.record_launch_owner(&session, owner)?;
            let stem = stem.clone().unwrap_or_else(|| {
                let stamp = super::jobs::stamp(&super::jobs::config::LocalZone, now_ms());
                format!("styrman/{agent}-{stamp}")
            });
            let (branch, tree) = create(
                repo,
                "styrman-worktrees",
                session.as_str(),
                &stem,
                &base_commit,
            )?;
            let record = BranchRecord {
                info: SessionBranch {
                    session: session.clone(),
                    agent,
                    repo: repo.to_string_lossy().into(),
                    branch,
                    base,
                    commits: 0,
                    ready: false,
                    checked: false,
                    checks: None,
                    review: None,
                },
                tree,
                base_commit,
                checked_tip: None,
                blocked_review: None,
            };
            created = Some(record);
            let record = created.as_ref().unwrap();
            self.lock().store.save_session_branch(record)?;
            self.launch_at_with_id(
                agent,
                record.tree.clone(),
                prompt,
                device,
                workspace,
                owner,
                launch,
                size,
                form,
                None,
                include_handoffs,
                open,
            )
        })();
        if result.is_err() {
            if let Some(record) = created {
                let _ = remove_clean(repo, &record.tree);
                let _ = delete_branch(repo, &record.info.branch);
                if !record.tree.exists() {
                    let _ = self.lock().store.delete_session_branch(&session);
                }
            }
            if self.session_branch_record(&session)?.is_none() {
                let _ = self.forget_session(&session);
            }
        }
        result
    }

    pub(crate) fn session_branch_record(
        &self,
        session: &SessionId,
    ) -> Result<Option<BranchRecord>> {
        self.lock().store.session_branch(session)
    }

    fn refresh_branch(&self, row: &mut BranchRecord) -> Result<()> {
        if row.info.review.is_some() {
            return Ok(());
        }
        let repo = Path::new(&row.info.repo);
        row.info.commits = commit_count(
            repo,
            &row.base_commit,
            &format!("refs/heads/{}", row.info.branch),
        )?;
        row.info.ready = row.info.commits > 0
            && self.summary(&row.info.session)?.is_none_or(|s| {
                matches!(
                    s.status,
                    SessionStatus::Waiting | SessionStatus::Done | SessionStatus::Error
                )
            });
        Ok(())
    }

    pub(crate) fn session_branches(
        &self,
        person: Option<&crate::policy::Person>,
    ) -> Result<Vec<SessionBranch>> {
        let scope = self.jobs_scope(person)?;
        let rows = self.lock().store.pending_session_branches()?;
        Ok(rows.into_iter().filter_map(|mut row| {
            if !super::jobs::in_scope(&scope, &row.info.repo) {
                return None;
            }
            if let Err(error) = self.refresh_branch(&mut row) {
                tracing::debug!(session = %row.info.session, %error, "couldn't refresh session branch");
            }
            Some(row.info)
        }).collect())
    }

    pub(crate) fn stop_branch_session(&self, session: &SessionId) -> Result<()> {
        let status = self.summary(session)?.map(|s| s.status);
        if status != Some(SessionStatus::Done) && self.terminals.is_live(session) {
            let launch = self
                .terminals
                .launch_of(session)
                .context("session terminal disappeared")?;
            self.terminals.end(&launch);
        }
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let record = self.lock().store.session(session)?;
            let Some(record) = record else { break };
            let process_alive = record.agent_pid.is_some_and(|pid| {
                // Signal zero checks whether the process exists.
                (unsafe { libc::kill(pid as libc::pid_t, 0) }) == 0
                    || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
            });
            let done = self
                .summary(session)?
                .is_none_or(|s| s.status == SessionStatus::Done);
            let gone = if record.agent_pid.is_some() {
                !self.terminals.is_live(session)
            } else {
                self.terminals
                    .wrapper_gone_for(session, crate::launcher::START_GRACE)
            };
            if !process_alive && (done || gone) {
                if !done {
                    self.ingest(
                        &SessionUpdate::for_native(record.native),
                        styr_core::event::EventSource::Daemon,
                        vec![styr_core::event::EventKind::SessionEnded {
                            reason: Some("the agent stopped for branch review".into()),
                        }],
                    )?;
                }
                break;
            }
            ensure!(
                Instant::now() < deadline,
                "the agent is still running; quit its terminal and try again"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        Ok(())
    }

    pub(crate) fn review_session_branch(
        &self,
        session: &SessionId,
        action: BranchAction,
        phone: Option<Option<&crate::policy::Person>>,
    ) -> Result<BranchResult> {
        self.review_session_branch_ignoring(session, action, phone, &[])
    }

    /// As `review_session_branch`; `ignore_untracked`: untracked files of the
    /// checkout (repo-relative) that don't make it dirty for an apply (a night's
    /// own plan and its Confirm drafts).
    pub(crate) fn review_session_branch_ignoring(
        &self,
        session: &SessionId,
        action: BranchAction,
        phone: Option<Option<&crate::policy::Person>>,
        ignore_untracked: &[String],
    ) -> Result<BranchResult> {
        self.review_session_branch_with(session, action, phone, ignore_untracked, None)
    }

    /// Production Apply uses the shared review pipeline. The callback is run
    /// after stopping the writer and checking its committed tip.
    pub(crate) async fn review_session_branch_tiered(
        self: &Arc<Self>,
        session: &SessionId,
        action: BranchAction,
        phone: Option<Option<&crate::policy::Person>>,
        ignore_untracked: &[String],
    ) -> Result<BranchResult> {
        let session = session.clone();
        let phone = phone.map(|person| person.cloned());
        let actor = phone
            .as_ref()
            .and_then(|p| p.as_ref())
            .map(|p| p.id.clone());
        let ignore_untracked = ignore_untracked.to_vec();
        let daemon = self.clone();
        self.apply_with_review(actor, Some(session.clone()), move |review, resume| {
            daemon.review_session_branch_step(
                &session,
                action,
                phone.as_ref().map(|p| p.as_ref()),
                &ignore_untracked,
                Some(review),
                resume,
            )
        })
        .await
    }

    pub(super) fn review_session_branch_with(
        &self,
        session: &SessionId,
        action: BranchAction,
        phone: Option<Option<&crate::policy::Person>>,
        ignore_untracked: &[String],
        review: Option<&BranchReviewer<'_>>,
    ) -> Result<BranchResult> {
        self.review_session_branch_step(session, action, phone, ignore_untracked, review, false)
    }

    pub(super) fn review_session_branch_step(
        &self,
        session: &SessionId,
        action: BranchAction,
        phone: Option<Option<&crate::policy::Person>>,
        ignore_untracked: &[String],
        review: Option<&BranchReviewer<'_>>,
        resume_review: bool,
    ) -> Result<BranchResult> {
        let operation = self
            .branch_operation
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut row = self
            .session_branch_record(session)?
            .context("no own branch for that session")?;
        if let Some(person) = phone {
            ensure!(
                super::jobs::in_scope(&self.jobs_scope(person)?, &row.info.repo),
                "no own branch for that session"
            );
            if action != BranchAction::Show {
                self.may_act_on_jobs(person, &row.info.repo)?;
            }
        }
        let message = self.act_on_branch(
            &mut row,
            action,
            ignore_untracked,
            review,
            operation,
            resume_review,
        )?;
        if action != BranchAction::Show {
            self.notify_session_changed(session);
        }
        Ok(BranchResult {
            branch: row.info,
            message,
        })
    }

    fn act_on_branch<'a>(
        &'a self,
        row: &mut BranchRecord,
        action: BranchAction,
        ignore_untracked: &[String],
        review: Option<&BranchReviewer<'_>>,
        mut operation: MutexGuard<'a, ()>,
        resume_review: bool,
    ) -> Result<String> {
        if action == BranchAction::Show {
            self.refresh_branch(row)?;
            return Ok(format!(
                "Own branch {} → {} ({} commits)",
                row.info.branch, row.info.base, row.info.commits
            ));
        }
        ensure!(
            row.info.review.is_none(),
            "this session's branch has already been reviewed"
        );
        let repo = Path::new(&row.info.repo);
        let branch = &row.info.branch;
        if action == BranchAction::Discard {
            self.stop_branch_session(&row.info.session)?;
            if row.tree.exists() {
                remove(repo, &row.tree)?;
            }
            if branch_exists(repo, branch) {
                delete_branch(repo, branch)?;
            }
            // A Codex helper under a goal permit had a store of its own.
            self.drop_permit_store(repo, &row.tree)?;
            row.info.review = Some(JobReview::Discarded);
            row.info.ready = false;
            self.lock().store.save_session_branch(row)?;
            return Ok("discarded: worktree and branch removed".into());
        }

        if resume_review && let Some(review) = review {
            let tip = branch_tip(repo, branch)?;
            ensure!(
                self.branch_review_current(row, &tip, row.tree.exists())?,
                "branch or worktree moved during review; recheck first"
            );
            review(repo, &row.base_commit, &tip)?;
        }
        self.stop_branch_session(&row.info.session)?;
        let mut tip = branch_tip(repo, branch)?;
        if action == BranchAction::Apply
            && let Some(checked) = &row.checked_tip
        {
            ensure!(
                *checked == tip,
                "branch {branch} moved since it was checked; recheck it first"
            );
        }
        let mut checked_now = false;
        let had_tree = row.tree.exists();
        if had_tree {
            ensure!(
                on_branch(&row.tree, branch),
                "the worktree is no longer on {branch}"
            );
            if is_night_branch(branch) {
                if let Some(why) = self.import_attempt(repo, &row.tree, branch) {
                    anyhow::bail!("{why}");
                }
                super::night::explore::verify_night_tree(repo, &row.tree)?;
            } else if self.has_permit_store(&row.tree) {
                // A Codex helper's own object store and worktree links.
                self.import_permit_store(repo, &row.tree, branch)?;
            }
            let dirty = !git(&row.tree, &["status", "--porcelain"])?.is_empty();
            let checking = dirty || row.checked_tip.is_none() || action == BranchAction::Recheck;
            checked_now = checking;
            if checking {
                if dirty {
                    commit_left_over(&row.tree, "Uncommitted work left by the session")?;
                    tip = branch_tip(repo, branch)?;
                }
                let commits = commit_count(repo, &row.base_commit, &tip)?;
                ensure!(
                    commits > 0,
                    "the branch has no commits; discard it to clean up"
                );
                // A night's attempt: jailed, with the checks as your folder has
                // them (never the attempt's own), as at the night's finish.
                let from_night = is_night_branch(branch);
                let config_from = if from_night { repo } else { &row.tree };
                let plan = super::checks::plan_for(config_from);
                row.info.checks = if let Some(verdict) = plan.config_verdict() {
                    Some(verdict)
                } else if plan.config_off || plan.commands.is_empty() {
                    None
                } else {
                    let ticket = self.queue_checks(repo, Some(row.info.session.clone()));
                    drop(operation);
                    let _permit = ticket.blocking_wait()?;
                    operation = self
                        .branch_operation
                        .lock()
                        .unwrap_or_else(|p| p.into_inner());
                    ensure!(
                        self.branch_review_current(row, &tip, true)?,
                        "branch or worktree moved while waiting for checks; recheck first"
                    );
                    if from_night {
                        super::night::explore::verify_night_tree(repo, &row.tree)?;
                        self.night_checks(repo, &row.tree)
                    } else {
                        self.worktree_checks(&row.tree)
                    }
                };
                row.info.commits = commits;
                row.checked_tip = Some(tip.clone());
                row.blocked_review = None;
                row.info.checked = true;
                self.lock().store.save_session_branch(row)?;
            }
            ensure!(
                on_branch(&row.tree, branch),
                "the worktree is no longer on {branch}"
            );
            ensure!(
                git(&row.tree, &["status", "--porcelain"])?.is_empty(),
                "the worktree changed during checks"
            );
        } else {
            ensure!(
                action == BranchAction::Apply && row.checked_tip.as_ref() == Some(&tip),
                "the worktree is missing; cannot check it"
            );
        }
        ensure!(
            branch_tip(repo, branch)? == tip,
            "branch {branch} moved since it was checked; recheck it first"
        );
        let verdict = row
            .info
            .checks
            .as_ref()
            .map_or("no checks to run", |c| c.summary.as_str());
        if action == BranchAction::Recheck {
            row.info.ready = true;
            return Ok(format!("Checked {branch}: {verdict}"));
        }
        // Checks that ran just now and failed: show them before anything lands
        // (an Apply that was also the first check used to merge regardless).
        // Applying again goes ahead, the verdict having been seen.
        if checked_now
            && row.info.checks.as_ref().is_some_and(|c| {
                matches!(
                    c.state,
                    styr_core::checks::ChecksState::Failed
                        | styr_core::checks::ChecksState::TimedOut
                        | styr_core::checks::ChecksState::Error
                )
            })
        {
            row.info.ready = true;
            self.lock().store.save_session_branch(row)?;
            return Ok(format!(
                "Not applied: the checks fail ({verdict}). Look at them, then apply again to apply anyway."
            ));
        }
        // A repeat Apply accepts the report we already showed for this tip.
        // Rerunning the reviewer could produce different findings for the same diff.
        let override_review = row
            .blocked_review
            .as_deref()
            .and_then(|report_id| report_id.split_once(':'))
            .is_some_and(|(reviewed_tip, _)| reviewed_tip == tip);
        let (operation, report) = if let Some(review) = review
            && (resume_review || (self.review_on_apply(None)? && !override_review))
        {
            drop(operation);
            let report = review(repo, &row.base_commit, &tip);
            let operation = self
                .branch_operation
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            ensure!(
                self.branch_review_current(row, &tip, had_tree)?,
                "branch moved during review; recheck first"
            );
            let report = report?;
            if report.blocks_apply {
                let digest = hex::encode(Sha256::digest(report.text.as_bytes()));
                row.blocked_review = Some(format!("{tip}:{digest}"));
                row.info.ready = true;
                self.lock().store.save_session_branch(row)?;
                return Ok(format!(
                    "Not applied: the review found a sure high or critical issue. Fix it and recheck, or apply again to apply anyway.\n{}",
                    report.text
                ));
            }
            (operation, format!("\n{}", report.text))
        } else {
            (operation, String::new())
        };
        let _operation = operation;
        let (review, message) = fast_forward(
            repo,
            &row.info.base,
            branch,
            &tip,
            row.info.commits,
            true,
            ignore_untracked,
        )?;
        if row.tree.exists() {
            remove_clean(repo, &row.tree)?;
        }
        row.info.review = Some(review);
        row.info.ready = false;
        self.lock().store.save_session_branch(row)?;
        if review == JobReview::Merged
            && branch_tip(repo, branch).is_ok_and(|current| current == tip)
        {
            if let Err(error) = delete_branch(repo, branch) {
                tracing::warn!(%branch, %error, "couldn't delete the applied session branch");
                return Ok(format!("{verdict}\n{message}; branch kept{report}"));
            }
        }
        Ok(format!("{verdict}\n{message}{report}"))
    }

    fn branch_review_current(&self, row: &BranchRecord, tip: &str, had_tree: bool) -> Result<bool> {
        let branch = &row.info.branch;
        Ok(
            self.session_branch_record(&row.info.session)?.as_ref() == Some(row)
                && branch_tip(Path::new(&row.info.repo), branch)
                    .is_ok_and(|current| current == tip)
                && row.tree.exists() == had_tree
                && (!had_tree
                    || (on_branch(&row.tree, branch)
                        && git(&row.tree, &["rev-parse", "HEAD"]).is_ok_and(|head| head == tip)
                        && git(&row.tree, &["status", "--porcelain"])
                            .is_ok_and(|status| status.is_empty()))),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;
    use styr_core::event::{EventKind, EventSource};
    use styr_core::ids::NativeSessionRef;

    fn repo(path: &Path) {
        git(path, &["init", "-q", "-b", "main"]).unwrap();
        git(path, &["config", "user.name", "Test User"]).unwrap();
        git(path, &["config", "user.email", "test@example.com"]).unwrap();
        std::fs::write(path.join("tracked"), "base\n").unwrap();
        std::fs::create_dir(path.join(".styrman")).unwrap();
        std::fs::write(
            path.join(".styrman/checks.toml"),
            "[[check]]\nname = \"verify\"\nrun = \"grep -q agent tracked\"\n",
        )
        .unwrap();
        commit_left_over(path, "Initial").unwrap();
    }

    fn start(d: &Arc<Daemon>, repo: &Path) -> BranchRecord {
        let session = d
            .launch_worktree(
                AgentKind::Claude,
                repo,
                None,
                None,
                None,
                "test".into(),
                None,
                None,
                None,
                None,
                None,
                false,
                |_, tree, _, _, _| {
                    assert!(tree.join("tracked").is_file());
                    Ok("fake")
                },
            )
            .unwrap();
        let summary = d.summary(&session).unwrap().unwrap();
        let row = d.session_branch_record(&session).unwrap().unwrap();
        assert_eq!(summary.cwd.as_ref(), Some(&row.tree));
        assert_eq!(
            summary.own_branch.as_deref(),
            Some(row.info.branch.as_str())
        );
        assert!(summary.shared);
        assert!(row.tree.ends_with(format!("styrman-worktrees/{session}")));
        d.ingest(
            &SessionUpdate::for_native(NativeSessionRef::new(summary.agent, summary.native_id)),
            EventSource::Daemon,
            vec![EventKind::SessionEnded { reason: None }],
        )
        .unwrap();
        row
    }

    #[tokio::test]
    async fn workload_branch_recheck_releases_review_lock_and_revalidates() {
        use styr_core::workload::WorkloadKind;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().canonicalize().unwrap();
        repo(&path);
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let row = start(&d, &path);
        std::fs::write(
            row.tree.join("tracked"),
            "agent
",
        )
        .unwrap();
        let permit = d
            .workload
            .enqueue("night".into(), WorkloadKind::Night, "Night".into(), None)
            .wait()
            .await
            .unwrap();
        let recheck = {
            let d = d.clone();
            let id = row.info.session.clone();
            tokio::task::spawn_blocking(move || {
                d.review_session_branch(&id, BranchAction::Recheck, None)
            })
        };
        d.workload.wait_for_waiting(WorkloadKind::Checks).await;
        let discard = {
            let d = d.clone();
            tokio::task::spawn_blocking(move || {
                d.review_session_branch(&row.info.session, BranchAction::Discard, None)
            })
        };
        let discarded = tokio::time::timeout(Duration::from_secs(6), discard).await;
        drop(permit);
        assert_eq!(
            discarded
                .expect("discard blocked by queued recheck")
                .unwrap()
                .unwrap()
                .branch
                .review,
            Some(JobReview::Discarded)
        );
        let error = recheck.await.unwrap().unwrap_err().to_string();
        assert!(error.contains("moved while waiting"), "{error}");
    }

    #[tokio::test]
    async fn new_worktree_does_not_wait_for_or_run_checks() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().canonicalize().unwrap();
        let project = path.join("repo");
        std::fs::create_dir(&project).unwrap();
        repo(&project);
        let started = path.join("check-started");
        let release = path.join("release-check");
        std::fs::write(
            project.join(".styrman/checks.toml"),
            format!(
                "timeout = 30\n[[check]]\nrun = \"touch '{}'; while test ! -f '{}'; do sleep 0.05; done\"\n",
                started.display(), release.display()
            ),
        ).unwrap();
        commit_left_over(&project, "Blocking check").unwrap();
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        d.checks.use_shell(super::super::checks::Shell {
            program: "/bin/sh".into(),
            ..Default::default()
        });
        let first = start(&d, &project);
        assert!(!started.exists(), "launch ran checks");
        std::fs::write(first.tree.join("tracked"), "changed").unwrap();
        let review = {
            let d = d.clone();
            tokio::task::spawn_blocking(move || {
                d.review_session_branch(&first.info.session, BranchAction::Recheck, None)
            })
        };
        tokio::time::timeout(Duration::from_secs(10), async {
            while !started.exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("review never started checks");

        let launch = {
            let d = d.clone();
            let project = project.clone();
            tokio::task::spawn_blocking(move || start(&d, &project))
        };
        let second = tokio::time::timeout(Duration::from_secs(10), launch).await;
        // Always let the review finish, even when the regression is present.
        std::fs::write(release, "").unwrap();
        review.await.unwrap().unwrap();
        let second = second
            .expect("new worktree waited for unrelated checks")
            .unwrap();
        assert!(second.tree.exists());
    }

    #[tokio::test]
    async fn applies_checked_commits_to_a_clean_base_and_discards_other_work() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().canonicalize().unwrap();
        repo(&path);
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let row = start(&d, &path);
        let other = start(&d, &path);
        assert_ne!(other.info.branch, row.info.branch);
        std::fs::write(row.tree.join("tracked"), "agent\n").unwrap();
        commit_left_over(&row.tree, "Agent commit").unwrap();
        assert!(
            d.session_branches(None)
                .unwrap()
                .iter()
                .any(|b| b.session == row.info.session && b.ready)
        );
        std::fs::write(row.tree.join("leftover"), "remaining\n").unwrap();
        let result = d
            .review_session_branch_with(
                &row.info.session,
                BranchAction::Apply,
                None,
                &[],
                Some(&|_, _, _| panic!("Apply must skip the reviewer by default")),
            )
            .unwrap();
        assert_eq!(result.branch.review, Some(JobReview::Merged));
        assert_eq!(result.branch.commits, 2);
        assert_eq!(
            result.branch.checks.unwrap().state,
            styr_core::checks::ChecksState::Passed
        );
        assert!(!row.tree.exists());
        assert!(!branch_exists(&path, &row.info.branch));
        assert_eq!(
            std::fs::read_to_string(path.join("tracked")).unwrap(),
            "agent\n"
        );
        assert!(path.join("leftover").exists());

        std::fs::write(other.tree.join("discarded"), "discard me").unwrap();
        let result = d
            .review_session_branch(&other.info.session, BranchAction::Discard, None)
            .unwrap();
        assert_eq!(result.branch.review, Some(JobReview::Discarded));
        assert!(!other.tree.exists());
        assert!(!branch_exists(&path, &other.info.branch));
        assert!(!path.join("discarded").exists());
    }

    /// An Apply that is also the first check, with failing checks, shows the
    /// failure instead of merging; applying again goes ahead.
    #[tokio::test]
    async fn failing_checks_stop_the_first_apply() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().canonicalize().unwrap();
        repo(&path);
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        d.checks.use_shell(super::super::checks::Shell {
            program: "/bin/sh".into(),
            ..Default::default()
        });
        let row = start(&d, &path);
        std::fs::write(row.tree.join("tracked"), "no marker\n").unwrap();
        commit_left_over(&row.tree, "Agent commit").unwrap();
        let first = d
            .review_session_branch(&row.info.session, BranchAction::Apply, None)
            .unwrap();
        assert!(
            first.message.starts_with("Not applied"),
            "{}",
            first.message
        );
        assert_eq!(first.branch.review, None);
        assert_eq!(
            std::fs::read_to_string(path.join("tracked")).unwrap(),
            "base\n"
        );
        let second = d
            .review_session_branch(&row.info.session, BranchAction::Apply, None)
            .unwrap();
        assert_eq!(second.branch.review, Some(JobReview::Merged));
        assert_eq!(
            std::fs::read_to_string(path.join("tracked")).unwrap(),
            "no marker\n"
        );
    }

    #[tokio::test]
    async fn unreadable_checks_stop_the_first_apply() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().canonicalize().unwrap();
        repo(&path);
        let initial = branch_tip(&path, "main").unwrap();
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        d.checks.use_shell(super::super::checks::Shell {
            program: "/bin/sh".into(),
            ..Default::default()
        });
        let row = start(&d, &path);
        std::fs::write(row.tree.join(styr_core::checks::CONFIG_PATH), [0xff]).unwrap();
        std::fs::write(
            row.tree.join("Makefile"),
            "test:\n\ttouch inferred-command\n",
        )
        .unwrap();
        commit_left_over(&row.tree, "Agent commit").unwrap();

        let result = d
            .review_session_branch(&row.info.session, BranchAction::Apply, None)
            .unwrap();
        assert!(
            result.message.starts_with("Not applied"),
            "{}",
            result.message
        );
        let checks = result.branch.checks.unwrap();
        assert_eq!(checks.state, styr_core::checks::ChecksState::Error);
        assert!(
            checks
                .summary
                .contains("couldn't read .styrman/checks.toml")
        );
        assert_eq!(result.branch.review, None);
        assert_eq!(branch_tip(&path, "main").unwrap(), initial);
        assert!(!row.tree.join("inferred-command").exists());
    }

    #[tokio::test]
    async fn clean_review_applies_in_the_same_request() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().canonicalize().unwrap();
        repo(&path);
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        d.review_on_apply(Some(true)).unwrap();
        let row = start(&d, &path);
        std::fs::write(row.tree.join("tracked"), "agent\n").unwrap();
        commit_left_over(&row.tree, "Agent commit").unwrap();
        let tip = branch_tip(&path, &row.info.branch).unwrap();

        let failed = d.review_session_branch_with(
            &row.info.session,
            BranchAction::Apply,
            None,
            &[],
            Some(&|_, _, _| anyhow::bail!("fake review failed")),
        );
        assert!(
            failed
                .unwrap_err()
                .to_string()
                .contains("fake review failed")
        );
        assert_eq!(
            std::fs::read_to_string(path.join("tracked")).unwrap(),
            "base\n"
        );

        let applied = d
            .review_session_branch_with(
                &row.info.session,
                BranchAction::Apply,
                None,
                &[],
                Some(&|repo, base, reviewed_tip| {
                    assert_eq!(repo, path);
                    assert_eq!(base, row.base_commit);
                    assert_eq!(reviewed_tip, tip);
                    Ok(ApplyReview {
                        text: "fake clean report".into(),
                        blocks_apply: false,
                    })
                }),
            )
            .unwrap();
        assert!(applied.message.contains("fake clean report"));
        assert_eq!(applied.branch.review, Some(JobReview::Merged));
        assert_eq!(
            std::fs::read_to_string(path.join("tracked")).unwrap(),
            "agent\n"
        );
    }

    #[tokio::test]
    async fn blocking_review_requires_a_repeat_apply() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().canonicalize().unwrap();
        repo(&path);
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        d.review_on_apply(Some(true)).unwrap();
        let row = start(&d, &path);
        std::fs::write(row.tree.join("tracked"), "agent\n").unwrap();
        let calls = std::cell::Cell::new(0);
        let apply = || {
            d.review_session_branch_with(
                &row.info.session,
                BranchAction::Apply,
                None,
                &[],
                Some(&|_, _, _| {
                    let call = calls.get();
                    calls.set(call + 1);
                    Ok(ApplyReview {
                        text: format!("fake sure high finding {call}"),
                        blocks_apply: true,
                    })
                }),
            )
            .unwrap()
        };
        let blocked = apply();
        assert!(blocked.message.contains("apply again to apply anyway"));
        assert!(blocked.message.contains("fake sure high finding 0"));
        assert_eq!(blocked.branch.review, None);
        assert!(row.tree.exists());
        assert_eq!(
            std::fs::read_to_string(path.join("tracked")).unwrap(),
            "base\n"
        );

        let applied = apply();
        assert_eq!(applied.branch.review, Some(JobReview::Merged));
        assert_eq!(calls.get(), 1);
        assert_eq!(
            std::fs::read_to_string(path.join("tracked")).unwrap(),
            "agent\n"
        );
    }

    #[tokio::test]
    async fn recheck_invalidates_review_override() {
        for move_tip in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().canonicalize().unwrap();
            repo(&path);
            let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
            d.review_on_apply(Some(true)).unwrap();
            let row = start(&d, &path);
            let id = &row.info.session;
            std::fs::write(row.tree.join("tracked"), "agent\n").unwrap();
            let apply = || {
                d.review_session_branch_with(
                    id,
                    BranchAction::Apply,
                    None,
                    &[],
                    Some(&|_, _, _| {
                        Ok(ApplyReview {
                            text: "same sure high finding".into(),
                            blocks_apply: true,
                        })
                    }),
                )
            };
            let blocked = apply().unwrap();
            assert!(blocked.message.contains("apply again to apply anyway"));
            if move_tip {
                std::fs::write(row.tree.join("tracked"), "later\n").unwrap();
                commit_left_over(&row.tree, "Later").unwrap();
                assert!(apply().unwrap_err().to_string().contains("recheck"));
            }
            d.review_session_branch(id, BranchAction::Recheck, None)
                .unwrap();
            let blocked = apply().unwrap();
            assert!(blocked.message.contains("apply again to apply anyway"));
            assert_eq!(blocked.branch.review, None);
            assert_eq!(apply().unwrap().branch.review, Some(JobReview::Merged));
        }
    }

    #[tokio::test]
    async fn slow_review_allows_other_branch_operations_and_rejects_stale_worktree() {
        use std::{sync::mpsc, thread};

        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().canonicalize().unwrap();
        repo(&path);
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        d.review_on_apply(Some(true)).unwrap();
        let row = start(&d, &path);
        let other = start(&d, &path);
        std::fs::write(row.tree.join("tracked"), "agent\n").unwrap();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        let (other_tx, other_rx) = mpsc::channel();
        let timeout = Duration::from_secs(10);

        thread::scope(|scope| {
            let daemon = &*d;
            let session = &row.info.session;
            let applying = scope.spawn(move || {
                daemon.review_session_branch_with(
                    session,
                    BranchAction::Apply,
                    None,
                    &[],
                    Some(&|_, _, _| {
                        entered_tx.send(()).unwrap();
                        resume_rx.recv_timeout(timeout * 3).unwrap();
                        Ok(ApplyReview {
                            text: "fake clean report".into(),
                            blocks_apply: false,
                        })
                    }),
                )
            });
            entered_rx.recv_timeout(timeout).unwrap();

            scope.spawn(move || {
                let result =
                    daemon.review_session_branch(&other.info.session, BranchAction::Discard, None);
                let _ = other_tx.send(result);
            });
            let discarded = other_rx.recv_timeout(timeout);
            std::fs::write(row.tree.join("tracked"), "edited during review\n").unwrap();
            resume_tx.send(()).unwrap();

            assert_eq!(
                discarded
                    .expect("another branch operation waited for the reviewer")
                    .unwrap()
                    .branch
                    .review,
                Some(JobReview::Discarded)
            );
            let error = applying.join().unwrap().unwrap_err();
            assert_eq!(
                error.to_string(),
                "branch moved during review; recheck first"
            );
            assert!(row.tree.exists());
            assert_eq!(
                std::fs::read_to_string(path.join("tracked")).unwrap(),
                "base\n"
            );
        });
    }

    #[tokio::test]
    async fn moved_tip_requires_recheck_and_dirty_base_keeps_branch() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().canonicalize().unwrap();
        repo(&path);
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let row = start(&d, &path);
        let id = &row.info.session;
        std::fs::write(row.tree.join("tracked"), "agent\n").unwrap();
        d.review_session_branch(id, BranchAction::Recheck, None)
            .unwrap();
        std::fs::write(row.tree.join("more"), "later\n").unwrap();
        commit_left_over(&row.tree, "Later").unwrap();
        assert!(
            d.review_session_branch(id, BranchAction::Apply, None)
                .unwrap_err()
                .to_string()
                .contains("recheck")
        );
        d.review_session_branch(id, BranchAction::Recheck, None)
            .unwrap();
        std::fs::write(path.join("untracked"), "user work\n").unwrap();
        let result = d
            .review_session_branch(id, BranchAction::Apply, None)
            .unwrap();
        assert_eq!(result.branch.review, Some(JobReview::Approved));
        assert!(branch_exists(&path, &row.info.branch));
        assert!(!row.tree.exists());
        assert_eq!(
            std::fs::read_to_string(path.join("tracked")).unwrap(),
            "base\n"
        );
    }
}
