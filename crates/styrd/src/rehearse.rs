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
use super::night::sandbox::{Confinement, Jail, blocked_by_jail};
use super::worktrees;
use crate::store::SessionRecord;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;
use styr_core::checks::{
    CONFIG_PATH, ChecksBrief, ChecksFreshness, ChecksRun, ChecksState, PlanSource, Rehearsal,
    RehearsalConflict, RehearsedRef,
};
use styr_core::event::{
    EventKind, EventSource, OptionKind, PermissionOption, PermissionOutcome, Resolver, ToolInfo,
    ToolKind, now_ms,
};
use styr_core::ids::{NativeSessionRef, RequestId};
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

/// Beside each checkout, `<run>.owner`: written before the checkout is made and
/// removed after it, so only folders a rehearsal made are ever cleaned up.
const OWNER_EXT: &str = "owner";

#[derive(Serialize, Deserialize)]
struct Owner {
    /// The daemon that made it.
    pid: u32,
    tree: PathBuf,
}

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
    common: &'a Path,
    tree: PathBuf,
    inert: &'a [String],
}

impl Drop for Checkout<'_> {
    fn drop(&mut self) {
        discard(self.repo, self.common, &self.tree, self.inert);
    }
}

/// `git <inert…> <args…>` in `dir`.
fn git_inert(dir: &Path, inert: &[String], args: &[&str]) -> Result<String> {
    let all: Vec<&str> = inert
        .iter()
        .map(String::as_str)
        .chain(args.iter().copied())
        .collect();
    worktrees::git(dir, &all)
}

/// A run id as [`Daemon::rehearse_batch`] makes them (a lowercase ULID).
fn is_run_id(name: &str) -> bool {
    name.len() == 26
        && name
            .bytes()
            .all(|b| b.is_ascii_digit() || b.is_ascii_lowercase())
}

/// The rehearsals' folder in the git folder `common`, made if missing. Never a
/// link or anything that resolves elsewhere: cleanup deletes inside it.
fn trees_folder(common: &Path) -> Result<PathBuf> {
    let common = common.canonicalize()?;
    let parent = common.join(TREES);
    match std::fs::symlink_metadata(&parent) {
        Ok(meta) => ensure!(
            meta.file_type().is_dir(),
            "{} isn't a plain folder; move it away to rehearse",
            parent.display()
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => std::fs::create_dir(&parent)?,
        Err(e) => return Err(e.into()),
    }
    ensure!(
        parent.canonicalize()? == parent,
        "{} doesn't resolve to itself; move it away to rehearse",
        parent.display()
    );
    Ok(parent)
}

/// Remove one rehearsal checkout: its folder (only if it's a real folder in
/// the rehearsals' folder), git's record of it (that one only, no repository-wide
/// prune) and its owner file.
fn discard(repo: &Path, common: &Path, tree: &Path, inert: &[String]) {
    let Some(parent) = tree.parent() else { return };
    if !parent.ends_with(TREES)
        || !tree
            .file_name()
            .is_some_and(|n| is_run_id(&n.to_string_lossy()))
    {
        return;
    }
    let _ = git_inert(
        repo,
        inert,
        &["worktree", "remove", "--force", &tree.to_string_lossy()],
    );
    if std::fs::symlink_metadata(tree).is_ok_and(|m| m.file_type().is_dir()) {
        let _ = std::fs::remove_dir_all(tree);
    } else if std::fs::symlink_metadata(tree).is_ok() {
        let _ = std::fs::remove_file(tree);
    }
    forget(common, tree);
    let _ = std::fs::remove_file(tree.with_extension(OWNER_EXT));
}

/// Git's record of the worktree at `tree` (`<common>/worktrees/<name>`), when
/// its folder was already gone so `git worktree remove` couldn't.
fn forget(common: &Path, tree: &Path) {
    let Ok(entries) = std::fs::read_dir(common.join("worktrees")) else {
        return;
    };
    let link = tree.join(".git");
    for entry in entries.flatten() {
        let gitdir = std::fs::read_to_string(entry.path().join("gitdir")).unwrap_or_default();
        if Path::new(gitdir.trim()) == link
            && std::fs::symlink_metadata(entry.path()).is_ok_and(|m| m.file_type().is_dir())
        {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// Whether the process `pid` is still there (another daemon's checks can be).
fn alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return true;
    };
    if pid <= 0 {
        return true;
    }
    // SAFETY: signal zero only checks that the process exists.
    let exists = unsafe { libc::kill(pid, 0) == 0 };
    exists || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

/// Whether any process works in `tree` (its current folder there): checks a
/// crashed daemon started can outlive it. Not knowing counts as busy.
fn busy(tree: &Path) -> bool {
    #[cfg(target_os = "linux")]
    {
        let Ok(procs) = std::fs::read_dir("/proc") else {
            return true;
        };
        procs.flatten().any(|p| {
            std::fs::read_link(p.path().join("cwd")).is_ok_and(|cwd| cwd.starts_with(tree))
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        let lsof = ["/usr/sbin/lsof", "/usr/bin/lsof"]
            .into_iter()
            .find(|p| Path::new(p).is_file())
            .unwrap_or("lsof");
        let Ok(out) = std::process::Command::new(lsof)
            .args(["-w", "-b", "-d", "cwd", "-Fn"])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
        else {
            return true;
        };
        out.stdout.is_empty()
            || String::from_utf8_lossy(&out.stdout)
                .lines()
                .filter_map(|l| l.strip_prefix('n'))
                .any(|cwd| Path::new(cwd).starts_with(tree))
    }
}

/// Checkouts a rehearsal made and nobody uses any more (a daemon crashed or
/// restarted mid-run): only those with an owner file, whose daemon is gone
/// (or is this one, not running it) and with no process working in them.
fn sweep(repo: &Path, common: &Path, parent: &Path) {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    let me = std::process::id();
    let mut inert = None;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|x| x != OWNER_EXT) {
            continue;
        }
        let tree = path.with_extension("");
        let Some(owner) = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Owner>(&b).ok())
        else {
            continue;
        };
        if owner.tree != tree
            || !tree
                .file_name()
                .is_some_and(|n| is_run_id(&n.to_string_lossy()))
            || ACTIVE
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .contains(&tree)
            || (owner.pid != me && alive(owner.pid))
            || busy(&tree)
        {
            continue;
        }
        let inert = inert.get_or_insert_with(|| inert_git(repo).0);
        discard(repo, common, &tree, inert);
    }
}

/// Git settings for making and merging the checkout: nothing configured to run
/// a program on the host does (filters, merge drivers, fsmonitor, signature
/// checks, submodules). Returns them and the filters and drivers turned off.
fn inert_git(repo: &Path) -> (Vec<String>, Vec<String>) {
    let mut args: Vec<String> = [
        "core.fsmonitor=false",
        "submodule.recurse=false",
        "merge.verifySignatures=false",
        "commit.gpgsign=false",
        "merge.autoStash=false",
        "gc.auto=0",
        "maintenance.auto=false",
        "protocol.allow=never",
    ]
    .into_iter()
    .flat_map(|kv| ["-c".to_owned(), kv.to_owned()])
    .collect();
    let mut off = Vec::new();
    let configured = worktrees::git(
        repo,
        &[
            "config",
            "--name-only",
            "--get-regexp",
            r"^(filter|merge)\..+\.(clean|smudge|process|driver)$",
        ],
    )
    .unwrap_or_default();
    for key in configured.lines() {
        let Some((section, rest)) = key.split_once('.') else {
            continue;
        };
        let Some((name, _)) = rest.rsplit_once('.') else {
            continue;
        };
        args.extend(["-c".to_owned(), format!("{key}=")]);
        if section == "filter" {
            args.extend(["-c".to_owned(), format!("filter.{name}.required=false")]);
        }
        let what = format!("{section} {name}");
        if !off.contains(&what) {
            off.push(what);
        }
    }
    (args, off)
}

#[cfg(test)]
thread_local! {
    /// Tests: act as if this machine had no sandbox.
    static UNCONFINED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// How checks would be confined here.
fn confinement(how: Confinement) -> Confinement {
    #[cfg(test)]
    if UNCONFINED.get() {
        return Confinement::None;
    }
    how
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
fn merge(
    tree: &Path,
    name: &str,
    commit: &str,
    inert: &[String],
) -> std::result::Result<(), RehearsalConflict> {
    let message = format!("Rehearse {name}");
    let mut args: Vec<&str> = inert.iter().map(String::as_str).collect();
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
    let files: Vec<String> = git_inert(tree, inert, &["diff", "--name-only", "--diff-filter=U"])
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect();
    let _ = git_inert(tree, inert, &["merge", "--abort"]);
    Err(RehearsalConflict {
        item: name.to_owned(),
        message: files.is_empty().then(|| {
            error
                .root_cause()
                .to_string()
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
fn header(r: &Rehearsal, plan: &Plan, git_off: &[String]) -> String {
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
    if !git_off.is_empty() {
        out.push(format!(
            "Git programs not run while merging: {}",
            git_off.join(", ")
        ));
    }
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

/// What a rehearsal combines, resolved before the owner is asked and before
/// anything runs: the commits approved are the commits merged.
pub(crate) struct Batch {
    repo: PathBuf,
    base: RehearsedRef,
    items: Vec<RehearsedRef>,
}

impl Batch {
    /// "main@1a2b3c4d5 + one@… + two@…".
    fn combination(&self) -> String {
        std::iter::once(&self.base)
            .chain(&self.items)
            .map(|r| format!("{}@{}", r.name, short(&r.commit)))
            .collect::<Vec<_>>()
            .join(" + ")
    }

    fn repo_name(&self) -> String {
        self.repo
            .file_name()
            .unwrap_or(self.repo.as_os_str())
            .to_string_lossy()
            .into_owned()
    }
}

/// The approval card an agent's rehearsal waits on.
pub(crate) const APPROVAL_TOOL: &str = "Styrman rehearsal";
const APPROVAL_WAIT: Duration = Duration::from_secs(120);

impl Daemon {
    /// `styr rehearse` over IPC. From the owner's own terminal it runs; an
    /// agent's (its launch already verified) first waits for the owner's OK on
    /// the phone, in the agent's shared session, for exactly these commits.
    pub(crate) async fn rehearse_request(
        self: &Arc<Self>,
        folder: PathBuf,
        base: Option<String>,
        items: Vec<String>,
        launch: Option<String>,
        owner: bool,
    ) -> Result<ChecksRun> {
        let d = self.clone();
        let (batch, session) = tokio::task::spawn_blocking(move || {
            let batch = d.rehearsal_batch(&folder, base.as_deref(), &items)?;
            anyhow::Ok((batch, d.rehearsal_session(launch.as_deref())))
        })
        .await??;
        if !owner {
            let session = session.as_ref().context(
                "an agent's rehearsal needs the owner's OK on the phone; share this session first (/styr)",
            )?;
            ensure!(
                self.rehearsal_approve(session, &batch).await?,
                "the owner declined this rehearsal"
            );
        }
        let d = self.clone();
        tokio::task::spawn_blocking(move || d.rehearse_batch(batch, session)).await?
    }

    fn rehearsal_session(&self, launch: Option<&str>) -> Option<SessionRecord> {
        launch
            .and_then(|l| self.session_of_launch(l))
            .and_then(|s| self.lock().store.session(&s.id).ok().flatten())
            .filter(|rec| rec.shared)
    }

    /// Ask the owner, on the phone, to rehearse `batch`; true when they allow it.
    /// Only a person's answer counts, not an automatic one.
    async fn rehearsal_approve(
        self: &Arc<Self>,
        session: &SessionRecord,
        batch: &Batch,
    ) -> Result<bool> {
        let request = RequestId::generate();
        let options = vec![
            PermissionOption {
                id: "allow".into(),
                kind: OptionKind::AllowOnce,
                label: "Rehearse".into(),
            },
            PermissionOption {
                id: "deny".into(),
                kind: OptionKind::RejectOnce,
                label: "Don't".into(),
            },
        ];
        let wait = self.wait_for_permission(
            session.id.clone(),
            request.clone(),
            options.clone(),
            APPROVAL_WAIT,
        );
        tokio::pin!(wait);
        // Registered with the broker before the phone can see and answer the card.
        assert!(futures_util::poll!(&mut wait).is_pending());
        let repo = batch.repo_name();
        let (_, seqs) = self.ingest(
            &SessionUpdate::for_native(session.native.clone()),
            EventSource::Daemon,
            vec![EventKind::PermissionRequested {
                request: request.clone(),
                call: None,
                tool: ToolInfo {
                    name: APPROVAL_TOOL.into(),
                    kind: ToolKind::Execute,
                    title: format!(
                        "Rehearse {} on {} in {repo}",
                        plural(batch.items.len(), "item"),
                        batch.base.name
                    ),
                    input: serde_json::json!({
                        "repository": batch.repo,
                        "combination": batch.combination(),
                    }),
                    locations: vec![],
                },
                reason: Some(format!(
                    "Merges {} in a temporary checkout and runs the base's checks there, sandboxed. No branch changes.",
                    batch.combination()
                )),
                options,
                expires_at_ms: Some(now_ms() + APPROVAL_WAIT.as_millis() as i64),
                decided_by: None,
                command_comparison: None,
            }],
        )?;
        match wait.await {
            PermissionOutcome::Selected {
                kind: OptionKind::AllowOnce,
                ..
            } => {}
            PermissionOutcome::Selected { .. } => return Ok(false),
            _ => bail!("an agent's rehearsal needs the owner's OK on the phone (no answer)"),
        }
        let mut cursor = *seqs
            .last()
            .context("the rehearsal's approval wasn't recorded")?;
        loop {
            let events = self.events_without_permission_details(&session.id, cursor, 128)?;
            for event in &events {
                if let EventKind::PermissionResolved {
                    request: resolved,
                    by,
                    decided_by,
                    ..
                } = &event.kind
                    && *resolved == request
                {
                    ensure!(
                        matches!(by, Resolver::Phone(_)) && decided_by.is_none(),
                        "an agent's rehearsal needs the owner's own OK"
                    );
                    return Ok(true);
                }
            }
            let Some(event) = events.last() else { break };
            cursor = event.seq;
        }
        bail!("an agent's rehearsal needs the owner's own OK")
    }

    /// The commits to combine: `items` on `base` (default: the branch of the
    /// checkout holding `folder`, a helper's worktree included) in its repository.
    pub(crate) fn rehearsal_batch(
        &self,
        folder: &Path,
        base: Option<&str>,
        items: &[String],
    ) -> Result<Batch> {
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
            // The asking checkout's branch: `repo` is the main checkout even
            // when `folder` is a worktree inside the git folder.
            None => worktrees::git(folder, &["symbolic-ref", "--quiet", "--short", "HEAD"])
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
        Ok(Batch { repo, base, items })
    }

    /// The owner's path without IPC (tests): resolve, then rehearse.
    #[cfg(test)]
    pub(crate) fn rehearse(
        self: &Arc<Self>,
        folder: &Path,
        base: Option<&str>,
        items: &[String],
        launch: Option<&str>,
    ) -> Result<ChecksRun> {
        let batch = self.rehearsal_batch(folder, base, items)?;
        let session = self.rehearsal_session(launch);
        self.rehearse_batch(batch, session)
    }

    /// Combine `batch` in a temporary checkout, run the base's checks there and
    /// report. Shown in `session` when there is one.
    pub(crate) fn rehearse_batch(
        self: &Arc<Self>,
        batch: Batch,
        session: Option<SessionRecord>,
    ) -> Result<ChecksRun> {
        let Batch { repo, base, items } = batch;
        // The checkout and merges are heavy disk work that happens before the queue.
        if let Some(until) = self.workload.quiet_until() {
            bail!("quiet hours on this Mac until {until}: rehearsals are held; run it again then");
        }
        let id = ulid::Ulid::generate().to_string().to_lowercase();
        let common = PathBuf::from(worktrees::git(
            &repo,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )?)
        .canonicalize()?;
        let parent = trees_folder(&common)?;
        let tree = parent.join(&id);
        let _claim = Claim::new(tree.clone());
        sweep(&repo, &common, &parent);
        std::fs::write(
            tree.with_extension(OWNER_EXT),
            serde_json::to_vec(&Owner {
                pid: std::process::id(),
                tree: tree.clone(),
            })?,
        )?;
        let (inert, git_off) = inert_git(&repo);
        let checkout = Checkout {
            repo: &repo,
            common: &common,
            tree: tree.clone(),
            inert: &inert,
        };
        git_inert(
            &repo,
            &inert,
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
            if let Err(conflict) = merge(&tree, &item.name, &item.commit, &inert) {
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
                rehearsed: true,
                by_command: None,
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
        let head = header(&rehearsal, &plan, &git_off);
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
        if confinement(jail.how) == Confinement::None {
            rehearsal.not_run = plan.commands.iter().map(|c| c.name.clone()).collect();
            run.brief.state = ChecksState::Error;
            run.brief.summary =
                "nothing ran: rehearsals run checks only sandboxed, and this machine has no sandbox-exec or bwrap".into();
            return;
        }
        rehearsal.confined = Some(jail.how.describe().to_owned());
        let wrap = jail.wrap();
        let shell = self.watched_shell(
            checks::Shell {
                prefix: wrap.prefix,
                env: wrap.env,
                preamble: wrap.preamble,
                ..self.checks.shell()
            },
            &run.brief.run,
        );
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
    use styr_core::ids::{AgentKind, SessionId};
    use styr_core::ipc::{Request, Response};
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

    /// A process id that's gone: a child that already ended.
    fn dead_pid() -> u32 {
        let mut child = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        pid
    }

    /// A checkout as a crashed daemon `pid` would have left it.
    fn leftover(path: &Path, id: &str, pid: u32) -> PathBuf {
        let parent = trees_folder(&path.join(".git")).unwrap();
        let tree = parent.join(id);
        git(
            path,
            &[
                "worktree",
                "add",
                "--detach",
                "-q",
                "--",
                &tree.to_string_lossy(),
                "main",
            ],
        )
        .unwrap();
        std::fs::write(
            tree.with_extension(OWNER_EXT),
            serde_json::to_vec(&Owner {
                pid,
                tree: tree.clone(),
            })
            .unwrap(),
        )
        .unwrap();
        tree
    }

    #[test]
    fn rehearsal_sweeps_only_abandoned_checkouts_it_made() {
        let (_tmp, path) = setup();
        branch(&path, "one", &[("one", "1\n")]);
        let abandoned = leftover(&path, "01aaaaaaaaaaaaaaaaaaaaaaaa", dead_pid());
        let in_use = leftover(&path, "01bbbbbbbbbbbbbbbbbbbbbbbb", dead_pid());
        // Checks its daemon started, still running after the daemon crashed.
        let mut check = std::process::Command::new("/bin/sleep")
            .arg("30")
            .current_dir(&in_use)
            .spawn()
            .unwrap();
        let parent = in_use.parent().unwrap().to_owned();
        // Not made by a rehearsal (no owner file): never touched.
        let unmarked = parent.join("01cccccccccccccccccccccccc");
        std::fs::create_dir(&unmarked).unwrap();
        std::fs::write(unmarked.join("keep"), "keep\n").unwrap();
        let other = parent.join("notes");
        std::fs::create_dir(&other).unwrap();

        let d = daemon();
        let run = d.rehearse(&path, None, &items(&["one"]), None).unwrap();
        let _ = check.kill();
        let _ = check.wait();
        assert_eq!(run.brief.state, ChecksState::Passed, "{}", run.output);
        assert!(!abandoned.exists());
        assert!(!abandoned.with_extension(OWNER_EXT).exists());
        assert!(in_use.is_dir(), "a checkout still in use was removed");
        assert!(in_use.with_extension(OWNER_EXT).exists());
        assert!(unmarked.join("keep").exists());
        assert!(other.is_dir());
    }

    #[test]
    fn rehearsal_cleanup_never_follows_a_link_or_prunes_other_worktrees() {
        let (tmp, path) = setup();
        branch(&path, "one", &[("one", "1\n")]);
        // Someone else's worktree whose folder is gone: git's record of it stays.
        let side = tmp.path().canonicalize().unwrap().join("side");
        git(
            &path,
            &[
                "worktree",
                "add",
                "--detach",
                "-q",
                "--",
                &side.to_string_lossy(),
                "main",
            ],
        )
        .unwrap();
        std::fs::remove_dir_all(&side).unwrap();
        let listed = |path: &Path| {
            git(path, &["worktree", "list", "--porcelain"])
                .unwrap()
                .contains(&format!("worktree {}", side.display()))
        };
        assert!(listed(&path));
        let d = daemon();
        let run = d.rehearse(&path, None, &items(&["one"]), None).unwrap();
        assert_eq!(run.brief.state, ChecksState::Passed, "{}", run.output);
        assert!(listed(&path), "the rehearsal pruned another worktree");

        // The rehearsals' folder made a link to elsewhere: refused, nothing deleted.
        let elsewhere = tmp.path().join("elsewhere");
        let precious = elsewhere.join("01dddddddddddddddddddddddd");
        std::fs::create_dir_all(&precious).unwrap();
        std::fs::write(precious.join("data"), "data\n").unwrap();
        std::fs::write(
            precious.with_extension(OWNER_EXT),
            serde_json::to_vec(&Owner {
                pid: dead_pid(),
                tree: path
                    .join(".git")
                    .join(TREES)
                    .join("01dddddddddddddddddddddddd"),
            })
            .unwrap(),
        )
        .unwrap();
        let link = path.join(".git").join(TREES);
        std::fs::remove_dir_all(&link).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &link).unwrap();
        let error = d
            .rehearse(&path, None, &items(&["one"]), None)
            .unwrap_err()
            .to_string();
        assert!(error.contains("isn't a plain folder"), "{error}");
        assert!(precious.join("data").exists());
        assert!(precious.with_extension(OWNER_EXT).exists());
    }

    #[test]
    fn rehearsal_runs_nothing_without_a_sandbox() {
        let (_tmp, path) = setup();
        branch(&path, "one", &[("one", "1\n")]);
        let d = daemon();
        UNCONFINED.set(true);
        let run = d.rehearse(&path, None, &items(&["one"]), None);
        UNCONFINED.set(false);
        let run = run.unwrap();
        assert_eq!(run.brief.state, ChecksState::Error, "{}", run.output);
        assert!(
            run.brief.summary.contains("only sandboxed"),
            "{}",
            run.brief.summary
        );
        let r = run.rehearsal.as_ref().unwrap();
        assert_eq!(r.not_run, vec!["apart".to_owned(), "after".to_owned()]);
        assert_eq!(r.confined, None);
        assert!(!run.output.contains("$ "), "a check ran: {}", run.output);
    }

    #[test]
    fn rehearsal_runs_no_git_filters_or_merge_drivers() {
        let (tmp, path) = setup();
        std::fs::write(
            path.join(".gitattributes"),
            "tracked filter=boom\nmerged merge=boom\n",
        )
        .unwrap();
        std::fs::write(path.join("merged"), "base\n").unwrap();
        commit_left_over(&path, "Attributes").unwrap();
        branch(&path, "two", &[("merged", "two\n")]);
        std::fs::write(path.join("merged"), "main\n").unwrap();
        commit_left_over(&path, "Main").unwrap();
        let ran = tmp.path().canonicalize().unwrap().join("ran");
        let program = |what: &str| format!("touch {}/{what}; cat", ran.display());
        std::fs::create_dir(&ran).unwrap();
        git(&path, &["config", "filter.boom.smudge", &program("smudge")]).unwrap();
        git(
            &path,
            &["config", "filter.boom.process", &program("process")],
        )
        .unwrap();
        git(&path, &["config", "filter.boom.required", "true"]).unwrap();
        git(&path, &["config", "merge.boom.driver", &program("driver")]).unwrap();
        git(&path, &["config", "core.fsmonitor", &program("fsmonitor")]).unwrap();

        let d = daemon();
        let run = d.rehearse(&path, None, &items(&["two"]), None).unwrap();
        let names: Vec<String> = std::fs::read_dir(&ran)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            names.is_empty(),
            "{names:?} ran on the host: {}",
            run.output
        );
        let r = run.rehearsal.as_ref().unwrap();
        let conflict = r.conflict.as_ref().unwrap();
        assert_eq!(conflict.item, "two", "{}", run.output);
        assert_eq!(conflict.files, vec!["merged".to_owned()], "{}", run.output);
        assert!(
            run.output
                .contains("Git programs not run while merging: filter boom, merge boom"),
            "{}",
            run.output
        );
    }

    #[test]
    fn rehearsal_base_defaults_to_the_asking_worktrees_branch() {
        let (_tmp, path) = setup();
        branch(&path, "helper", &[("helper", "h\n")]);
        branch(&path, "one", &[("one", "1\n")]);
        let wt = path.join(".git").join("claude-wt").join("helper");
        git(
            &path,
            &[
                "worktree",
                "add",
                "-q",
                "--",
                &wt.to_string_lossy(),
                "helper",
            ],
        )
        .unwrap();
        let d = daemon();
        let run = d.rehearse(&wt, None, &items(&["one"]), None).unwrap();
        let r = run.rehearsal.as_ref().unwrap();
        assert_eq!(r.base.name, "helper", "{}", run.output);
        assert_eq!(r.repo, path);
        assert!(run.brief.rehearsed);
    }

    const OWNER: u32 = 4_300_001;
    const SHELL: u32 = 4_300_002;
    const LOGIN: u32 = 4_300_003;
    const WRAPPER: u32 = 4_300_004;
    const AGENT: u32 = 4_300_005;
    const OTHER_WRAPPER: u32 = 4_300_006;
    const OTHER_AGENT: u32 = 4_300_007;

    fn agents(d: &Daemon) -> (SessionId, SessionId) {
        d.set_test_processes(&[
            (OWNER, SHELL, "styr", false),
            (SHELL, LOGIN, "zsh", false),
            (LOGIN, 1, "login", false),
            (WRAPPER, 1, "styr", true),
            (AGENT, WRAPPER, "styr", false),
            (OTHER_WRAPPER, 1, "styr", true),
            (OTHER_AGENT, OTHER_WRAPPER, "styr", false),
        ]);
        d.callers.note_wrapper("own", Some(WRAPPER));
        d.callers.note_wrapper("other", Some(OTHER_WRAPPER));
        let session = |launch: &str| {
            let native = NativeSessionRef::new(AgentKind::Claude, launch);
            d.ingest(
                &SessionUpdate::for_native(native.clone()),
                EventSource::Daemon,
                vec![],
            )
            .unwrap();
            let id = d.set_sharing(&native, true).unwrap();
            d.terminals.link_pending(&id, launch);
            id
        };
        {
            let g = d.lock();
            g.store
                .insert_paired_device("phone", "Test phone", b"fixture", 0, None)
                .unwrap();
            g.store.mark_device_verified("phone").unwrap();
        }
        (session("own"), session("other"))
    }

    async fn card(d: &Daemon, session: &SessionId, previous: Option<&RequestId>) -> RequestId {
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let found = d
                    .events(session, 0, 200)
                    .unwrap()
                    .into_iter()
                    .filter_map(|e| match e.kind {
                        EventKind::PermissionRequested { request, tool, .. }
                            if tool.name == APPROVAL_TOOL =>
                        {
                            Some(request)
                        }
                        _ => None,
                    })
                    .find(|r| Some(r) != previous);
                if let Some(found) = found {
                    return found;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("no approval card")
    }

    fn request(path: &Path, launch: Option<&str>) -> Request {
        Request::Rehearse {
            folder: path.to_owned(),
            base: None,
            items: items(&["one"]),
            launch_id: launch.map(str::to_owned),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_agents_rehearsal_waits_for_the_owners_ok_and_reads_only_its_own() {
        let (_tmp, path) = setup();
        branch(&path, "one", &[("one", "1\n")]);
        let d = daemon();
        let (own, other) = agents(&d);
        let spawn = || {
            let d = d.clone();
            let request = request(&path, Some("own"));
            tokio::spawn(async move { d.handle_from_test_peer(request, AGENT).await })
        };

        // Declined: no checkout was made.
        let first = spawn();
        let asked = card(&d, &own, None).await;
        assert!(!first.is_finished(), "rehearsed before the owner's OK");
        let parent = path.join(".git").join(TREES);
        assert!(!parent.exists() || std::fs::read_dir(&parent).unwrap().count() == 0);
        // The agent can't answer its own card.
        assert!(matches!(
            d.handle_from_test_peer(
                Request::AnswerPermission {
                    session: own.clone(),
                    request: asked.clone(),
                    option: "allow".into(),
                },
                AGENT,
            )
            .await,
            Response::Error { .. }
        ));
        d.answer_permission(&own, &asked, "deny", "phone".into())
            .await
            .unwrap();
        let declined = first.await.unwrap();
        assert!(
            matches!(&declined, Response::Error { message } if message.contains("declined")),
            "{declined:?}"
        );

        // Allowed: it runs, in the agent's session.
        let second = spawn();
        let asked = card(&d, &own, Some(&asked)).await;
        d.answer_permission(&own, &asked, "allow", "phone".into())
            .await
            .unwrap();
        let Response::Rehearsal { run } = second.await.unwrap() else {
            panic!("no rehearsal")
        };
        assert_eq!(run.brief.state, ChecksState::Passed, "{}", run.output);
        assert_eq!(run.session.as_ref(), Some(&own));
        let id = run.brief.run.clone();

        // The owner's own terminal: no card.
        let before = d.events(&own, 0, 500).unwrap().len();
        let Response::Rehearsal { run } =
            d.handle_from_test_peer(request(&path, None), OWNER).await
        else {
            panic!("the owner's rehearsal didn't run")
        };
        assert_eq!(run.brief.state, ChecksState::Passed, "{}", run.output);
        assert_eq!(d.events(&own, 0, 500).unwrap().len(), before);

        // Status: the asking agent and the owner, not another agent.
        let status = |launch: Option<&str>| Request::RehearsalStatus {
            run: id.clone(),
            launch_id: launch.map(str::to_owned),
        };
        assert!(matches!(
            d.handle_from_test_peer(status(Some("own")), AGENT).await,
            Response::Rehearsal { .. }
        ));
        assert!(matches!(
            d.handle_from_test_peer(status(None), OWNER).await,
            Response::Rehearsal { .. }
        ));
        let refused = d
            .handle_from_test_peer(status(Some("other")), OTHER_AGENT)
            .await;
        assert!(
            matches!(&refused, Response::Error { message } if message.contains("no such rehearsal")),
            "{refused:?}"
        );
        assert_ne!(other, own);
        // An agent outside a shared session can't rehearse at all.
        let unshared = d.handle_from_test_peer(request(&path, None), AGENT).await;
        assert!(matches!(unshared, Response::Error { .. }), "{unshared:?}");
    }
}
