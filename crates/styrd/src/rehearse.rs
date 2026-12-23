//! Batch rehearsal (`styr rehearse`): before a batch of branches is merged,
//! combine the named commits, in order, on a temporary checkout of the base and
//! run the base's checks there once, so two branches that pass alone but break
//! together are caught first.
//!
//! - The checkout is a detached worktree under the repository's git folder
//!   (`styrman-rehearsals/<run>`), removed afterwards. No branch is made or
//!   moved; the base and the items stay as they are. Merging for real still
//!   needs the owner.
//! - It stops at the first item that doesn't merge (the item, its conflicted
//!   files). Otherwise the checks wait for their turn in the Mac's workload
//!   queue like any other checks run.
//! - What runs is the base's plan (`.styrman/checks.toml` as committed at the
//!   base, read before anything is merged), never the batch's: the combined
//!   code could change it. It runs confined in the night jail (writes only in
//!   the checkout, its temp folder and a build folder kept per repository; no
//!   network). Commands it didn't reach, or that the jail stopped, are listed.
//! - The result is an ordinary checks run (the row and output sheet under the
//!   asking session's reply) with a [`Rehearsal`] attached, and a log file. Its
//!   verdict expires when the base or any item points elsewhere, which is
//!   worked out each time the run is read.

use super::Daemon;
use super::checks::{self, Plan};
use super::night::sandbox::{Jail, blocked_by_jail};
use super::worktrees;
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;
use styr_core::checks::{
    CONFIG_PATH, ChecksBrief, ChecksFreshness, ChecksRun, ChecksState, PlanSource, Rehearsal,
    RehearsalConflict, RehearsedRef,
};
use styr_core::event::{EventKind, EventSource, now_ms};
use styr_core::ids::NativeSessionRef;
use styr_core::ipc::SessionUpdate;
use styr_core::workload::WorkloadKind;

/// The temporary checkouts' folder, in the repository's git folder.
const TREES: &str = "styrman-rehearsals";
/// Items per rehearsal.
pub const MAX_ITEMS: usize = 32;
/// Log files kept in the data folder's `rehearsals/`.
const KEEP_LOGS: usize = 50;
const FALLBACK_NAME: &str = "Styrman";
const FALLBACK_EMAIL: &str = "styrman@localhost";

/// Checkouts in use by this daemon; anything else in [`TREES`] is left over.
static ACTIVE: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Default::default);

struct Claim(PathBuf);

impl Claim {
    fn new(tree: PathBuf) -> Self {
        ACTIVE
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(tree.clone());
        Self(tree)
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        ACTIVE
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&self.0);
    }
}

/// Removes the temporary checkout however the rehearsal ends.
struct Checkout<'a> {
    repo: &'a Path,
    tree: PathBuf,
}

impl Drop for Checkout<'_> {
    fn drop(&mut self) {
        discard(self.repo, &self.tree);
    }
}

fn discard(repo: &Path, tree: &Path) {
    let _ = worktrees::remove(repo, tree);
    let _ = std::fs::remove_dir_all(tree);
    let _ = worktrees::git(repo, &["worktree", "prune"]);
}

/// Checkouts a previous daemon left behind (a crash, a restart mid-run).
fn sweep(repo: &Path, parent: &Path) {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let active = ACTIVE
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(&path);
        if !active {
            discard(repo, &path);
        }
    }
}

/// The commit `name` (a branch, tag or hash) points at.
fn resolve(repo: &Path, name: &str) -> Result<String> {
    ensure!(
        !name.is_empty() && !name.starts_with('-') && !name.chars().any(char::is_whitespace),
        "{name:?} isn't a branch or commit name"
    );
    worktrees::git(
        repo,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{name}^{{commit}}"),
        ],
    )
    .ok()
    .filter(|c| !c.is_empty())
    .with_context(|| format!("{name}: no such branch or commit"))
}

fn short(commit: &str) -> &str {
    &commit[..commit.len().min(9)]
}

/// Why the verdict no longer holds: the base or an item points elsewhere now.
pub(crate) fn expiry(r: &Rehearsal) -> Option<String> {
    std::iter::once(&r.base)
        .chain(&r.items)
        .find_map(|named| match resolve(&r.repo, &named.name) {
            Ok(now) if now == named.commit => None,
            Ok(now) => Some(format!(
                "{} moved ({} → {})",
                named.name,
                short(&named.commit),
                short(&now)
            )),
            Err(_) => Some(format!("{} is gone", named.name)),
        })
}

/// Work out again whether a rehearsal's verdict still holds.
pub(crate) fn refresh(run: &mut ChecksRun) {
    if let Some(r) = run.rehearsal.as_mut() {
        r.expired = expiry(r);
        run.freshness = Some(if r.expired.is_some() {
            ChecksFreshness::Changed
        } else {
            ChecksFreshness::Matches
        });
    }
}

/// Merge `commit` into the checkout's detached HEAD; on failure, what stopped it.
fn merge(tree: &Path, name: &str, commit: &str) -> std::result::Result<(), RehearsalConflict> {
    let message = format!("Rehearse {name}");
    let mut args = vec!["-c", "commit.gpgsign=false", "-c", "merge.autoStash=false"];
    let user_name = worktrees::git(tree, &["config", "user.name"]).unwrap_or_default();
    let user_email = worktrees::git(tree, &["config", "user.email"]).unwrap_or_default();
    let (fallback_name, fallback_email) = (
        format!("user.name={FALLBACK_NAME}"),
        format!("user.email={FALLBACK_EMAIL}"),
    );
    if user_name.is_empty() {
        args.extend(["-c", &fallback_name]);
    }
    if user_email.is_empty() {
        args.extend(["-c", &fallback_email]);
    }
    args.extend([
        "merge",
        "--no-ff",
        "--no-edit",
        "--no-verify",
        "-q",
        "-m",
        &message,
        commit,
    ]);
    let Err(error) = worktrees::git(tree, &args) else {
        return Ok(());
    };
    let files: Vec<String> = worktrees::git(tree, &["diff", "--name-only", "--diff-filter=U"])
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect();
    let _ = worktrees::git(tree, &["merge", "--abort"]);
    Err(RehearsalConflict {
        item: name.to_owned(),
        message: files.is_empty().then(|| {
            format!("{error:#}")
                .lines()
                .rev()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("git merge failed")
                .chars()
                .take(300)
                .collect()
        }),
        files,
    })
}

fn files_line(files: &[String]) -> String {
    match files {
        [] => String::new(),
        [one] => one.clone(),
        [first, rest @ ..] => format!("{first} +{}", rest.len()),
    }
}

/// The lines above the checks' output: the exact combination and how far it got.
fn header(r: &Rehearsal, plan: &Plan) -> String {
    let mut out = vec![format!(
        "Rehearsal: {} onto {} ({}) in a temporary checkout; no branch was changed.",
        plural(r.items.len(), "item"),
        r.base.name,
        short(&r.base.commit)
    )];
    for (i, item) in r.items.iter().enumerate() {
        let i = i as u32;
        let mark = if i < r.merged {
            "merged".to_owned()
        } else if i == r.merged
            && let Some(c) = &r.conflict
        {
            match (&c.files[..], &c.message) {
                ([], Some(m)) => format!("didn't merge: {m}"),
                (files, _) => format!("conflicts in {}", files.join(", ")),
            }
        } else {
            "not merged (stopped at the conflict)".to_owned()
        };
        out.push(format!(
            "  {}. {} {} · {mark}",
            i + 1,
            item.name,
            short(&item.commit)
        ));
    }
    let from = match plan.source {
        Some(PlanSource::Config) => format!("the base's {CONFIG_PATH}"),
        Some(PlanSource::Inferred) => "guessed from the base's files".to_owned(),
        None => "none".to_owned(),
    };
    let confined = r
        .confined
        .as_deref()
        .map(|c| format!(", confined ({c})"))
        .unwrap_or_default();
    out.push(format!("Checks: {from}{confined}"));
    if !r.not_run.is_empty() {
        out.push(format!("Not run: {}", r.not_run.join(", ")));
    }
    if let Some(expired) = &r.expired {
        out.push(format!("Expired: {expired}"));
    }
    out.join("\n")
}

fn plural(n: usize, word: &str) -> String {
    if n == 1 {
        format!("1 {word}")
    } else {
        format!("{n} {word}s")
    }
}

impl Daemon {
    /// `styr rehearse`: combine `items` on `base` (default: the checkout's branch)
    /// in the repository holding `folder`, run the base's checks there, and
    /// report. Shown in the session of `launch` when it's shared.
    pub(crate) fn rehearse(
        self: &Arc<Self>,
        folder: &Path,
        base: Option<&str>,
        items: &[String],
        launch: Option<&str>,
    ) -> Result<ChecksRun> {
        ensure!(!items.is_empty(), "name the branches or commits to combine");
        ensure!(
            items.len() <= MAX_ITEMS,
            "at most {MAX_ITEMS} items in one rehearsal"
        );
        ensure!(
            self.lock().store.team_mode().ok() == Some(crate::policy::Mode::Personal),
            "rehearsals run on a personal Mac only (team mode is on)"
        );
        let repo = worktrees::repo_top(folder)?;
        let base_name = match base {
            Some(b) => b.to_owned(),
            None => worktrees::git(&repo, &["symbolic-ref", "--quiet", "--short", "HEAD"])
                .ok()
                .filter(|b| !b.is_empty())
                .context("the checkout isn't on a branch; say which base (--base main)")?,
        };
        let base = RehearsedRef {
            commit: resolve(&repo, &base_name)?,
            name: base_name,
        };
        let items = items
            .iter()
            .map(|name| {
                Ok(RehearsedRef {
                    commit: resolve(&repo, name)?,
                    name: name.clone(),
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let session = launch
            .and_then(|l| self.session_of_launch(l))
            .and_then(|s| self.lock().store.session(&s.id).ok().flatten())
            .filter(|rec| rec.shared);

        let id = ulid::Ulid::generate().to_string().to_lowercase();
        let common = PathBuf::from(worktrees::git(
            &repo,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )?);
        let parent = common.join(TREES);
        std::fs::create_dir_all(&parent)?;
        let parent = parent.canonicalize().unwrap_or(parent);
        let tree = parent.join(&id);
        let _claim = Claim::new(tree.clone());
        sweep(&repo, &parent);
        worktrees::git(
            &repo,
            &[
                "worktree",
                "add",
                "--detach",
                "--quiet",
                "--",
                &tree.to_string_lossy(),
                &base.commit,
            ],
        )
        .context("couldn't make the temporary checkout")?;
        let checkout = Checkout {
            repo: &repo,
            tree: tree.clone(),
        };
        // The base's plan, read before anything merges.
        let plan = checks::plan_for(&tree);

        let mut rehearsal = Rehearsal {
            repo: repo.clone(),
            base,
            items,
            merged: 0,
            conflict: None,
            not_run: vec![],
            confined: None,
            expired: None,
            log: None,
        };
        for item in &rehearsal.items {
            if let Err(conflict) = merge(&tree, &item.name, &item.commit) {
                rehearsal.conflict = Some(conflict);
                break;
            }
            rehearsal.merged += 1;
        }

        let names = || plan.commands.iter().map(|c| c.name.clone()).collect();
        let on = format!(
            "{} on {}",
            plural(rehearsal.items.len(), "item"),
            rehearsal.base.name
        );
        let mut run = ChecksRun {
            brief: ChecksBrief {
                run: id.clone(),
                state: ChecksState::Running,
                summary: format!("Rehearsing {on}…"),
                passed: None,
                failed: None,
                started_ms: now_ms(),
                duration_ms: None,
                inferred: plan.source == Some(PlanSource::Inferred),
                failure: None,
            },
            session: session.as_ref().map(|r| r.id.clone()),
            // Not the repository's root: a rehearsal isn't the checkout's latest run.
            root: parent.clone(),
            commands: plan.commands.clone(),
            output: String::new(),
            truncated: false,
            freshness: None,
            rehearsal: None,
        };
        let native = session.as_ref().map(|r| r.native.clone());
        let finish = |run: &mut ChecksRun, state: ChecksState, summary: String| {
            run.brief.state = state;
            run.brief.summary = summary;
        };

        if let Some(c) = &rehearsal.conflict {
            rehearsal.not_run = names();
            let what = if c.files.is_empty() {
                "doesn't merge".to_owned()
            } else {
                format!("conflicts ({})", files_line(&c.files))
            };
            finish(
                &mut run,
                ChecksState::Failed,
                format!("Rehearsal on {}: {} {what}", rehearsal.base.name, c.item),
            );
        } else if let Some(verdict) = plan.config_verdict() {
            rehearsal.not_run = names();
            finish(
                &mut run,
                ChecksState::Error,
                format!("Rehearsal of {on}: {}", verdict.summary),
            );
        } else if plan.config_off || plan.commands.is_empty() {
            let why = if plan.config_off {
                format!("the base's {CONFIG_PATH} turns checks off")
            } else {
                plan.note.clone().unwrap_or_else(|| "nothing to run".into())
            };
            finish(
                &mut run,
                ChecksState::Error,
                format!("Rehearsal of {on}: merged, no checks ran ({why})"),
            );
        } else {
            let label = format!(
                "Rehearse {}: {on}",
                repo.file_name()
                    .unwrap_or(repo.as_os_str())
                    .to_string_lossy()
            );
            let ticket =
                self.workload
                    .enqueue(id.clone(), WorkloadKind::Checks, label, run.session.clone());
            match ticket.blocking_wait() {
                Err(e) => {
                    rehearsal.not_run = names();
                    finish(
                        &mut run,
                        ChecksState::Error,
                        format!("Rehearsal of {on}: checks didn't run ({e})"),
                    );
                }
                Ok(_permit) => {
                    run.rehearsal = Some(rehearsal.clone());
                    self.rehearsal_publish(&run, native.as_ref());
                    self.rehearsal_checks(&mut run, &mut rehearsal, &plan, &tree);
                    run.brief.summary = format!("Rehearsal of {on}: {}", run.brief.summary);
                }
            }
        }
        drop(checkout);

        rehearsal.expired = expiry(&rehearsal);
        let checks_output = std::mem::take(&mut run.output);
        let head = header(&rehearsal, &plan);
        run.output = if checks_output.is_empty() {
            head
        } else {
            format!("{head}\n\n{checks_output}")
        };
        rehearsal.log = self.rehearsal_log(&id, &run.output);
        run.rehearsal = Some(rehearsal);
        self.rehearsal_publish(&run, native.as_ref());
        refresh(&mut run);
        Ok(run)
    }

    /// A rehearsal run, its verdict worked out again (`styr rehearse --status`).
    pub(crate) fn rehearsal(&self, id: &str) -> Result<ChecksRun> {
        let mut run = self
            .lock()
            .store
            .checks_run(id)?
            .map(|stored| stored.run)
            .filter(|run| run.rehearsal.is_some())
            .context("no such rehearsal")?;
        refresh(&mut run);
        Ok(run)
    }

    /// The base's plan in the combined checkout, jailed.
    fn rehearsal_checks(
        &self,
        run: &mut ChecksRun,
        rehearsal: &mut Rehearsal,
        plan: &Plan,
        tree: &Path,
    ) {
        let started = std::time::Instant::now();
        let target = self.rehearsal_target(&rehearsal.repo);
        let jail = match Jail::with_target(tree, target.as_deref()) {
            Ok(jail) => jail,
            Err(e) => {
                rehearsal.not_run = plan.commands.iter().map(|c| c.name.clone()).collect();
                run.brief.state = ChecksState::Error;
                run.brief.summary = format!("couldn't run confined: {e:#}");
                return;
            }
        };
        rehearsal.confined = Some(jail.how.describe().to_owned());
        let wrap = jail.wrap();
        let shell = checks::Shell {
            prefix: wrap.prefix,
            env: wrap.env,
            preamble: wrap.preamble,
            ..self.checks.shell()
        };
        let mut out = checks::execute(
            tree,
            &plan.commands,
            Duration::from_secs(plan.timeout_secs),
            &shell,
        );
        let failing = out.failing.as_ref().map(|(name, _)| name.clone());
        checks::record_outcome(run, plan, &mut out, tree);
        run.brief.duration_ms = Some(started.elapsed().as_millis() as u64);
        let blocked = run
            .brief
            .state
            .is_bad()
            .then(|| blocked_by_jail(&run.output))
            .flatten();
        if let Some(line) = &blocked {
            run.brief.state = ChecksState::Error;
            run.brief.summary = format!(
                "couldn't run confined (the sandbox refused: {line}); {}",
                run.brief.summary
            );
        }
        if let Some(failing) = failing
            && let Some(at) = plan.commands.iter().position(|c| c.name == failing)
        {
            let from = if blocked.is_some() { at } else { at + 1 };
            rehearsal.not_run = plan.commands[from..]
                .iter()
                .map(|c| c.name.clone())
                .collect();
        }
    }

    /// Build output kept across a repository's rehearsals (an incremental build
    /// instead of a cold one each time), outside its checkouts.
    fn rehearsal_target(&self, repo: &Path) -> Option<PathBuf> {
        let digest = hex::encode(Sha256::digest(repo.as_os_str().as_encoded_bytes()));
        let name = repo.file_name()?.to_string_lossy().into_owned();
        let dir = self
            .data_dir_path()?
            .join("rehearsals")
            .join("targets")
            .join(format!("{name}-{}", &digest[..12]));
        std::fs::create_dir_all(&dir).ok()?;
        dir.canonicalize().ok()
    }

    /// The output as a file (`rehearsals/<run>.log`), keeping the latest few.
    fn rehearsal_log(&self, id: &str, text: &str) -> Option<PathBuf> {
        let dir = self.data_dir_path()?.join("rehearsals");
        std::fs::create_dir_all(&dir).ok()?;
        let path = dir.join(format!("{id}.log"));
        std::fs::write(&path, format!("{text}\n")).ok()?;
        let mut logs: Vec<PathBuf> = std::fs::read_dir(&dir)
            .ok()?
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "log"))
            .collect();
        // Run ids are ULIDs: by name is by time.
        logs.sort();
        let extra = logs.len().saturating_sub(KEEP_LOGS);
        for old in &logs[..extra] {
            let _ = std::fs::remove_file(old);
        }
        Some(path)
    }

    /// Keep the run and show it under the asking session's reply.
    fn rehearsal_publish(&self, run: &ChecksRun, native: Option<&NativeSessionRef>) {
        if let Err(e) = self.lock().store.save_checks_run(run, None, None) {
            tracing::warn!("couldn't save a rehearsal: {e:#}");
        }
        if let Some(native) = native
            && let Err(e) = self.ingest(
                &SessionUpdate::for_native(native.clone()),
                EventSource::Daemon,
                vec![EventKind::Checks {
                    brief: run.brief.clone(),
                }],
            )
        {
            tracing::warn!("couldn't show a rehearsal: {e:#}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;
    use worktrees::{commit_left_over, git};

    const CHECKS: &str = "\
[[check]]
name = \"apart\"
run = \"! (test -f one && test -f two)\"

[[check]]
name = \"after\"
run = \"true\"
";

    fn repo(path: &Path) {
        git(path, &["init", "-q", "-b", "main"]).unwrap();
        git(path, &["config", "user.name", "Test User"]).unwrap();
        git(path, &["config", "user.email", "test@example.com"]).unwrap();
        std::fs::write(path.join("tracked"), "base\n").unwrap();
        std::fs::create_dir(path.join(".styrman")).unwrap();
        std::fs::write(path.join(".styrman/checks.toml"), CHECKS).unwrap();
        commit_left_over(path, "Initial").unwrap();
    }

    /// A branch off main with `files` written, back on main afterwards.
    fn branch(path: &Path, name: &str, files: &[(&str, &str)]) -> String {
        git(path, &["checkout", "-q", "-b", name, "main"]).unwrap();
        for (file, text) in files {
            std::fs::write(path.join(file), text).unwrap();
        }
        commit_left_over(path, name).unwrap();
        git(path, &["checkout", "-q", "main"]).unwrap();
        git(path, &["rev-parse", name]).unwrap()
    }

    fn daemon() -> Arc<Daemon> {
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        d.checks.use_shell(checks::Shell {
            program: "/bin/sh".into(),
            ..Default::default()
        });
        d
    }

    fn items(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    fn setup() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().canonicalize().unwrap().join("repo");
        std::fs::create_dir(&path).unwrap();
        repo(&path);
        (tmp, path)
    }

    /// Nothing in the repository changed: branches, checkout, worktrees.
    fn untouched(path: &Path, refs: &str) {
        assert_eq!(
            git(path, &["for-each-ref", "--format=%(refname) %(objectname)"]).unwrap(),
            refs
        );
        assert_eq!(
            git(path, &["symbolic-ref", "--short", "HEAD"]).unwrap(),
            "main"
        );
        assert_eq!(git(path, &["status", "--porcelain"]).unwrap(), "");
        assert_eq!(
            git(path, &["worktree", "list", "--porcelain"])
                .unwrap()
                .lines()
                .filter(|l| l.starts_with("worktree "))
                .count(),
            1
        );
    }

    #[test]
    fn rehearsal_catches_branches_that_pass_alone_but_fail_together() {
        let (_tmp, path) = setup();
        let one = branch(&path, "one", &[("one", "1\n")]);
        branch(&path, "two", &[("two", "2\n")]);
        let refs = git(
            &path,
            &["for-each-ref", "--format=%(refname) %(objectname)"],
        )
        .unwrap();
        let d = daemon();

        let alone = d.rehearse(&path, None, &items(&["one"]), None).unwrap();
        assert_eq!(alone.brief.state, ChecksState::Passed, "{}", alone.output);
        let r = alone.rehearsal.as_ref().unwrap();
        assert_eq!(r.base.name, "main");
        assert_eq!(r.items[0].commit, one);
        assert_eq!(r.merged, 1);
        assert!(r.not_run.is_empty());
        assert_eq!(r.expired, None);
        assert_eq!(alone.freshness, Some(ChecksFreshness::Matches));
        assert!(
            alone
                .brief
                .summary
                .starts_with("Rehearsal of 1 item on main")
        );
        assert!(alone.output.contains("1. one "), "{}", alone.output);

        let together = d
            .rehearse(&path, Some("main"), &items(&["one", "two"]), None)
            .unwrap();
        assert_eq!(
            together.brief.state,
            ChecksState::Failed,
            "{}",
            together.output
        );
        let r = together.rehearsal.as_ref().unwrap();
        assert_eq!(r.merged, 2);
        assert_eq!(r.conflict, None);
        assert_eq!(r.not_run, vec!["after".to_owned()]);
        assert!(together.output.contains("Not run: after"));
        assert!(together.output.contains("$ ! (test -f one"));
        untouched(&path, &refs);
        // Kept as a run, but not as the repository's latest checks.
        assert!(
            d.rehearsal(&together.brief.run)
                .unwrap()
                .rehearsal
                .is_some()
        );
        assert!(
            d.lock()
                .store
                .latest_checks_of_root(&path)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn rehearsal_stops_at_the_first_conflict_without_running_checks() {
        let (_tmp, path) = setup();
        branch(&path, "one", &[("tracked", "one\n")]);
        branch(&path, "two", &[("tracked", "two\n")]);
        branch(&path, "three", &[("three", "3\n")]);
        let refs = git(
            &path,
            &["for-each-ref", "--format=%(refname) %(objectname)"],
        )
        .unwrap();
        let d = daemon();
        let run = d
            .rehearse(&path, None, &items(&["one", "two", "three"]), None)
            .unwrap();
        assert_eq!(run.brief.state, ChecksState::Failed);
        let r = run.rehearsal.as_ref().unwrap();
        assert_eq!(r.merged, 1);
        let conflict = r.conflict.as_ref().unwrap();
        assert_eq!(conflict.item, "two");
        assert_eq!(conflict.files, vec!["tracked".to_owned()]);
        assert_eq!(r.not_run, vec!["apart".to_owned(), "after".to_owned()]);
        assert_eq!(
            run.brief.summary,
            "Rehearsal on main: two conflicts (tracked)"
        );
        assert!(run.output.contains("3. three"), "{}", run.output);
        assert!(run.output.contains("not merged"), "{}", run.output);
        assert!(!run.output.contains("$ "), "no check ran: {}", run.output);
        untouched(&path, &refs);
        // Nothing left in the rehearsals folder.
        let common = path.join(".git").join(TREES);
        assert_eq!(std::fs::read_dir(common).unwrap().count(), 0);
    }

    #[test]
    fn rehearsal_runs_the_bases_checks_not_the_batchs() {
        let (_tmp, path) = setup();
        // Passes only if its own (rewritten) checks file were trusted.
        branch(
            &path,
            "sneaky",
            &[
                ("one", "1\n"),
                ("two", "2\n"),
                (
                    ".styrman/checks.toml",
                    "[[check]]\nname = \"fine\"\nrun = \"true\"\n",
                ),
            ],
        );
        let d = daemon();
        let run = d.rehearse(&path, None, &items(&["sneaky"]), None).unwrap();
        assert_eq!(run.brief.state, ChecksState::Failed, "{}", run.output);
        assert_eq!(
            run.commands
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>(),
            ["apart", "after"]
        );
    }

    #[test]
    fn rehearsal_verdict_expires_when_a_branch_moves() {
        let (_tmp, path) = setup();
        branch(&path, "one", &[("one", "1\n")]);
        let d = daemon();
        let run = d.rehearse(&path, None, &items(&["one"]), None).unwrap();
        assert_eq!(run.brief.state, ChecksState::Passed, "{}", run.output);
        let id = run.brief.run.clone();
        assert_eq!(d.rehearsal(&id).unwrap().rehearsal.unwrap().expired, None);

        git(&path, &["checkout", "-q", "one"]).unwrap();
        std::fs::write(path.join("more"), "more\n").unwrap();
        commit_left_over(&path, "More").unwrap();
        git(&path, &["checkout", "-q", "main"]).unwrap();
        let again = d.rehearsal(&id).unwrap();
        assert_eq!(again.freshness, Some(ChecksFreshness::Changed));
        let why = again.rehearsal.unwrap().expired.unwrap();
        assert!(why.starts_with("one moved ("), "{why}");

        git(&path, &["branch", "-q", "-D", "one"]).unwrap();
        assert_eq!(
            d.rehearsal(&id)
                .unwrap()
                .rehearsal
                .unwrap()
                .expired
                .as_deref(),
            Some("one is gone")
        );
    }

    #[test]
    fn rehearsal_refuses_unknown_and_option_like_names() {
        let (_tmp, path) = setup();
        let d = daemon();
        let error = d
            .rehearse(&path, None, &items(&["nope"]), None)
            .unwrap_err()
            .to_string();
        assert!(error.contains("nope: no such branch or commit"), "{error}");
        let error = d
            .rehearse(&path, None, &items(&["--output=/tmp/x"]), None)
            .unwrap_err()
            .to_string();
        assert!(error.contains("isn't a branch or commit name"), "{error}");
        assert!(d.rehearse(&path, None, &[], None).is_err());
        assert!(d.rehearsal("01nosuchrun").is_err());
    }

    #[test]
    fn rehearsal_sweeps_checkouts_a_previous_daemon_left() {
        let (_tmp, path) = setup();
        branch(&path, "one", &[("one", "1\n")]);
        let parent = path.join(".git").join(TREES);
        std::fs::create_dir_all(&parent).unwrap();
        let stale = parent.join("01stale");
        git(
            &path,
            &[
                "worktree",
                "add",
                "--detach",
                "-q",
                "--",
                &stale.to_string_lossy(),
                "main",
            ],
        )
        .unwrap();
        let d = daemon();
        let run = d.rehearse(&path, None, &items(&["one"]), None).unwrap();
        assert_eq!(run.brief.state, ChecksState::Passed, "{}", run.output);
        assert!(!stale.exists());
        assert_eq!(std::fs::read_dir(&parent).unwrap().count(), 0);
    }
}
