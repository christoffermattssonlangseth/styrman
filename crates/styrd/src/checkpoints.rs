//! Per-turn working-tree checkpoints stored as shadow git refs under
//! `refs/styrman/checkpoints/<session>/<seq>`.
//!
//! Snapshots include tracked files and untracked-but-not-ignored files, built
//! with a temporary `GIT_INDEX_FILE` so the user's index, `HEAD`, branches, and
//! stash are never touched.

use crate::daemon::Daemon;
use crate::store::TurnBaselineRecord;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use styr_core::SessionStatus;
use styr_core::event::{TimestampMs, now_ms};
use styr_core::ids::SessionId;
use styr_core::phone::{CheckpointInfo, RevertPreview};

const REF_PREFIX: &str = "refs/styrman/checkpoints/";
const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
const MAX_CHECKPOINTS_PER_SESSION: usize = 50;
// Leave space above the legacy starting value for backup IDs pruned before
// the daemon began recording reservations. Both ranges fit exact JSON integers.
const BACKUP_SEQ_FLOOR: u64 = (1 << 52) + (1 << 40);
const MAX_EXACT_JSON_SEQ: u64 = (1 << 53) - 1;
const MAX_DIFF_BYTES: usize = 400 * 1024;
const GIT_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub max_file_bytes: u64,
    pub max_files: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_file_bytes: 50 * 1024 * 1024,
            max_files: 20_000,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CreateOutcome {
    Created { seq: u64 },
    TooBig { seq: u64, reason: String },
    Unchanged,
    NotAGitRepo,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevertResult {
    pub reverted_to_seq: u64,
    pub undo_seq: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum CheckpointKind {
    Turn,
    BeforeRevert,
    TooBig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CheckpointMeta {
    session: String,
    seq: u64,
    at_ms: TimestampMs,
    label: String,
    kind: CheckpointKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    too_big: Option<String>,
}

#[derive(Debug, Clone)]
struct StoredCheckpoint {
    ref_name: String,
    commit: String,
    tree: String,
    meta: CheckpointMeta,
}

struct TempIndex {
    path: PathBuf,
}

impl TempIndex {
    fn new() -> Self {
        let mut bytes = [0u8; 8];
        rand::fill(&mut bytes);
        let name = format!(
            "styrman-idx-{}-{}.idx",
            std::process::id(),
            hex::encode(bytes)
        );
        let path = std::env::temp_dir().join(name);
        let _ = std::fs::remove_file(&path);
        Self { path }
    }
}

impl Drop for TempIndex {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn git_cmd(
    dir: &Path,
    args: &[&str],
    index: Option<&Path>,
    extra_env: &[(&str, &str)],
) -> Result<String> {
    Ok(String::from_utf8_lossy(&git_bytes(dir, args, index, extra_env, usize::MAX)?).into_owned())
}

pub(crate) fn git_bytes(
    dir: &Path,
    args: &[&str],
    index: Option<&Path>,
    extra_env: &[(&str, &str)],
    limit: usize,
) -> Result<Vec<u8>> {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(dir)
        .args([
            "-c",
            "core.quotepath=off",
            "-c",
            "core.hooksPath=/dev/null",
            "--no-pager",
        ])
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(idx) = index {
        cmd.env("GIT_INDEX_FILE", idx);
    }
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().context("couldn't run git")?;
    let drain = |pipe: Option<Box<dyn Read + Send>>, limit: usize| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(p) = pipe {
                p.take((limit as u64).saturating_add(1))
                    .read_to_end(&mut buf)?;
            }
            Ok::<_, std::io::Error>(buf)
        })
    };
    let stdout = drain(
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
        limit,
    );
    let stderr = drain(
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
        64 * 1024,
    );

    let started = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break s;
        }
        if started.elapsed() > GIT_TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            bail!("git timed out");
        }
        std::thread::sleep(Duration::from_millis(15));
    };
    let stdout = stdout
        .join()
        .map_err(|_| anyhow::anyhow!("couldn't read Git output"))??;
    let stderr = stderr
        .join()
        .map_err(|_| anyhow::anyhow!("couldn't read Git error"))??;
    if stdout.len() > limit {
        return Err(ResumeLimit.into());
    }
    if !status.success() {
        bail!("{}", String::from_utf8_lossy(&stderr).trim());
    }
    Ok(stdout)
}

#[derive(Debug, thiserror::Error)]
#[error("checkpoint exceeds the transfer size limit")]
pub(crate) struct ResumeLimit;

pub(crate) fn git_root(dir: &Path) -> Option<PathBuf> {
    git_cmd(dir, &["rev-parse", "--show-toplevel"], None, &[])
        .ok()
        .map(|s| PathBuf::from(s.trim()))
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.canonicalize().unwrap_or(p))
}

fn sanitize_ref_segment(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn session_ref_prefix(session: &str) -> String {
    format!("{REF_PREFIX}{}/", sanitize_ref_segment(session))
}

fn checkpoint_ref(session: &str, seq: u64) -> String {
    format!("{}{seq}", session_ref_prefix(session))
}

/// Check file count and per-file size cap across tracked + untracked-not-ignored files.
pub(crate) fn check_limits(root: &Path, limits: Limits) -> Result<Option<String>> {
    let raw = git_cmd(
        root,
        &[
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ],
        None,
        &[],
    )?;
    let mut seen = HashSet::new();
    for path in raw.split('\0').filter(|p| !p.is_empty()) {
        if !seen.insert(path) {
            continue;
        }
        if seen.len() > limits.max_files {
            return Ok(Some(format!(
                "too many files (more than {} files)",
                limits.max_files
            )));
        }
        if let Ok(meta) = std::fs::symlink_metadata(root.join(path))
            && meta.is_file()
            && meta.len() > limits.max_file_bytes
        {
            let mb = limits.max_file_bytes / (1024 * 1024);
            let limit_label = if mb > 0 {
                format!("{mb} MB")
            } else {
                format!("{} B", limits.max_file_bytes)
            };
            return Ok(Some(format!("file exceeds {limit_label} limit ({path})")));
        }
    }
    Ok(None)
}

/// Build a git tree representing the current work tree (tracked + untracked-not-ignored)
/// using a temporary index so `.git/index`, `HEAD`, branches, and stash are untouched.
fn snapshot_tree(root: &Path) -> Result<String> {
    snapshot_tree_excluding(root, &[])
}

pub(crate) fn snapshot_tree_excluding(root: &Path, exclusions: &[&str]) -> Result<String> {
    let tmp = TempIndex::new();
    if git_cmd(root, &["rev-parse", "--verify", "-q", "HEAD"], None, &[]).is_ok() {
        git_cmd(root, &["read-tree", "HEAD"], Some(&tmp.path), &[])?;
    }
    let mut args = vec!["add", "-A", "--", "."];
    args.extend(exclusions);
    git_cmd(root, &args, Some(&tmp.path), &[])?;
    write_snapshot_tree(root, &tmp)
}

/// Reviews also include files that were force-added to the real index.
pub(crate) fn snapshot_review_tree(root: &Path, env: &[(&str, &str)]) -> Result<String> {
    let tmp = TempIndex::new();
    let index = git_cmd(
        root,
        &["rev-parse", "--path-format=absolute", "--git-path", "index"],
        None,
        env,
    )?;
    match std::fs::copy(index.trim_end_matches('\n'), &tmp.path) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).context("couldn't copy the Git index"),
    }
    git_cmd(
        root,
        &["-c", "core.splitIndex=false", "-c", "core.fsmonitor=false", "add", "-A", "--", "."],
        Some(&tmp.path),
        env,
    )?;
    let tree = git_cmd(root, &["write-tree"], Some(&tmp.path), env)?;
    Ok(tree.trim().to_owned())
}

fn write_snapshot_tree(root: &Path, tmp: &TempIndex) -> Result<String> {
    let tree = git_cmd(root, &["write-tree"], Some(&tmp.path), &[])?;
    Ok(tree.trim().to_owned())
}

fn load_checkpoints_under(root: &Path, prefix: &str) -> Result<Vec<StoredCheckpoint>> {
    // `git for-each-ref` expects a ref prefix without a trailing slash.
    let prefix = prefix.trim_end_matches('/');
    // Use ASCII record/unit separators so multi-line commit bodies parse cleanly.
    let fmt = "%(refname)%1f%(objectname)%1f%(tree)%1f%(contents)%1e";
    let out = git_cmd(
        root,
        &["for-each-ref", &format!("--format={fmt}"), prefix],
        None,
        &[],
    )?;
    let mut list = Vec::new();
    for rec in out.split('\x1e') {
        let rec = rec.trim_start_matches('\n');
        if rec.is_empty() {
            continue;
        }
        let mut parts = rec.splitn(4, '\x1f');
        let (Some(ref_name), Some(commit), Some(tree), Some(body)) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if let Ok(meta) = serde_json::from_str::<CheckpointMeta>(body.trim()) {
            list.push(StoredCheckpoint {
                ref_name: ref_name.to_owned(),
                commit: commit.to_owned(),
                tree: tree.to_owned(),
                meta,
            });
        }
    }
    list.sort_by_key(|c| c.meta.seq);
    Ok(list)
}

fn commit_and_store(
    root: &Path,
    tree: &str,
    parent: Option<&str>,
    meta: &CheckpointMeta,
) -> Result<()> {
    let msg = serde_json::to_string(meta)?;
    let mut args = vec!["commit-tree", tree];
    if let Some(p) = parent {
        args.push("-p");
        args.push(p);
    }
    args.push("-m");
    args.push(&msg);
    let env = [
        ("GIT_AUTHOR_NAME", "Styrman"),
        ("GIT_AUTHOR_EMAIL", "styrman@local"),
        ("GIT_COMMITTER_NAME", "Styrman"),
        ("GIT_COMMITTER_EMAIL", "styrman@local"),
    ];
    let commit = git_cmd(root, &args, None, &env)?.trim().to_owned();
    let r = checkpoint_ref(&meta.session, meta.seq);
    git_cmd(root, &["update-ref", &r, &commit], None, &[])?;
    Ok(())
}

fn prune_session(root: &Path, session: &str) -> Result<()> {
    let mut existing = load_checkpoints_under(root, &session_ref_prefix(session))?;
    if existing.len() <= MAX_CHECKPOINTS_PER_SESSION {
        return Ok(());
    }
    existing.sort_by_key(|c| (c.meta.at_ms, c.meta.seq));
    let drop_count = existing.len() - MAX_CHECKPOINTS_PER_SESSION;
    for old in existing.drain(..drop_count) {
        let _ = git_cmd(root, &["update-ref", "-d", &old.ref_name], None, &[]);
    }
    Ok(())
}

/// Read the working tree while the turn-start hook still holds the agent.
pub(crate) fn capture_turn_tree(root: &Path) -> Result<String> {
    if let Some(reason) = check_limits(root, Limits::default())? {
        bail!("{reason}");
    }
    snapshot_tree(root)
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TurnDiffStat {
    pub(crate) files: usize,
    pub(crate) added: u64,
    pub(crate) removed: u64,
}

impl TurnDiffStat {
    pub(crate) fn from_numstat(output: &str) -> Option<Self> {
        let mut stat = Self::default();
        let mut records = output.split_terminator('\0');
        while let Some(record) = records.next() {
            let mut fields = record.splitn(3, '\t');
            let (added, removed, path) = (fields.next()?, fields.next()?, fields.next()?);
            if path.is_empty() {
                // With -z a rename puts the old and new names in separate records.
                records.next()?;
                records.next()?;
            }
            if (added, removed) != ("-", "-") {
                stat.added += added.parse::<u64>().ok()?;
                stat.removed += removed.parse::<u64>().ok()?;
            }
            stat.files += 1;
        }
        Some(stat)
    }
}

pub(crate) struct TurnDiff {
    pub(crate) root: PathBuf,
    pub(crate) head: Option<String>,
    before: String,
    index: TempIndex,
}

impl TurnDiff {
    pub(crate) fn read(dir: &Path, session: &SessionId, seq: u64) -> Option<Self> {
        let root = git_root(dir)?;
        let reference = format!("{}^{{tree}}", checkpoint_ref(session.as_str(), seq));
        let before = git_cmd(&root, &["rev-parse", "--verify", &reference], None, &[]).ok()?;
        let head = git_cmd(&root, &["rev-parse", "--verify", "-q", "HEAD"], None, &[])
            .ok()
            .map(|head| head.trim().to_owned());
        // Mark new files intent-to-add in the temporary index so both diffs
        // see them without staging their contents.
        let index = TempIndex::new();
        let path = Some(index.path.as_path());
        git_cmd(&root, &["read-tree", head.as_deref().unwrap_or("--empty")], path, &[]).ok()?;
        git_cmd(&root, &["add", "--intent-to-add", "--", "."], path, &[]).ok()?;
        Some(Self {
            root,
            head,
            before: before.trim().to_owned(),
            index,
        })
    }

    pub(crate) fn diff(&self, options: &[&str], revisions: &[&str]) -> Result<Vec<u8>> {
        diff_bytes(&self.root, options, revisions, Some(&self.index.path))
    }

    pub(crate) fn stat(&self) -> Option<TurnDiffStat> {
        let output = self
            .diff(&["--numstat", "-z", "--find-renames"], &[&self.before])
            .ok()?;
        TurnDiffStat::from_numstat(&String::from_utf8_lossy(&output))
    }
}

pub(crate) fn diff_bytes(
    root: &Path,
    options: &[&str],
    revisions: &[&str],
    index: Option<&Path>,
) -> Result<Vec<u8>> {
    let mut args = vec!["diff", "--no-ext-diff", "--no-textconv", "--no-color"];
    args.extend_from_slice(options);
    args.extend_from_slice(revisions);
    args.push("--");
    git_bytes(root, &args, index, &[], MAX_DIFF_BYTES)
}

/// Publish an already captured tree, or return the existing ref's sequence
/// when this turn can share an identical tree.
pub(crate) fn store_turn_tree(
    root: &Path,
    session: &SessionId,
    seq: u64,
    at_ms: TimestampMs,
    label: &str,
    tree: &str,
) -> Result<Option<u64>> {
    let existing = load_checkpoints_under(root, &session_ref_prefix(session.as_str()))?;
    let parent = existing
        .iter()
        .rev()
        .find(|c| c.meta.seq < seq && c.meta.too_big.is_none());
    if let Some(parent) = parent.filter(|parent| parent.tree == tree) {
        return Ok(Some(parent.meta.seq));
    }
    let meta = CheckpointMeta {
        session: session.as_str().to_owned(),
        seq,
        at_ms,
        label: label.to_owned(),
        kind: CheckpointKind::Turn,
        too_big: None,
    };
    commit_and_store(root, tree, parent.map(|p| p.commit.as_str()), &meta)?;
    prune_session(root, session.as_str())?;
    Ok(None)
}

/// Record a checkpoint of `dir` before turn `seq` starts.
pub fn create(
    dir: &Path,
    session: &SessionId,
    seq: u64,
    at_ms: TimestampMs,
    label: &str,
) -> Result<CreateOutcome> {
    create_with_limits(
        dir,
        session,
        seq,
        at_ms,
        label,
        CheckpointKind::Turn,
        false,
        Limits::default(),
    )
}

#[allow(clippy::too_many_arguments)]
fn create_with_limits(
    dir: &Path,
    session: &SessionId,
    seq: u64,
    at_ms: TimestampMs,
    label: &str,
    kind: CheckpointKind,
    force_even_if_unchanged: bool,
    limits: Limits,
) -> Result<CreateOutcome> {
    let Some(root) = git_root(dir) else {
        return Ok(CreateOutcome::NotAGitRepo);
    };
    let existing = load_checkpoints_under(&root, &session_ref_prefix(session.as_str()))?;
    let prev = existing
        .iter()
        .rev()
        .find(|c| c.meta.kind != CheckpointKind::TooBig);

    if let Some(reason) = check_limits(&root, limits)? {
        let meta = CheckpointMeta {
            session: session.as_str().to_owned(),
            seq,
            at_ms,
            label: label.to_owned(),
            kind: CheckpointKind::TooBig,
            too_big: Some(reason.clone()),
        };
        commit_and_store(&root, EMPTY_TREE, prev.map(|p| p.commit.as_str()), &meta)?;
        prune_session(&root, session.as_str())?;
        return Ok(CreateOutcome::TooBig { seq, reason });
    }

    let tree = snapshot_tree(&root)?;
    if !force_even_if_unchanged && prev.is_some_and(|p| p.tree == tree) {
        return Ok(CreateOutcome::Unchanged);
    }

    let meta = CheckpointMeta {
        session: session.as_str().to_owned(),
        seq,
        at_ms,
        label: label.to_owned(),
        kind,
        too_big: None,
    };
    commit_and_store(&root, &tree, prev.map(|p| p.commit.as_str()), &meta)?;
    prune_session(&root, session.as_str())?;
    Ok(CreateOutcome::Created { seq })
}

fn diff_name_only(root: &Path, a_tree: &str, b_tree: &str) -> Vec<String> {
    if a_tree == b_tree {
        return Vec::new();
    }
    git_cmd(
        root,
        &["diff-tree", "-r", "--name-only", "-z", a_tree, b_tree],
        None,
        &[],
    )
    .ok()
    .map(|s| {
        s.split('\0')
            .filter(|p| !p.is_empty())
            .map(str::to_owned)
            .collect()
    })
    .unwrap_or_default()
}

struct CheckpointEntry {
    session: SessionId,
    info: CheckpointInfo,
    tree: Option<String>,
}

fn checkpoint_history(
    root: &Path,
    prefix: &str,
    baselines: Vec<TurnBaselineRecord>,
) -> Result<Vec<CheckpointEntry>> {
    let mut entries = HashMap::new();
    for cp in load_checkpoints_under(root, prefix)? {
        let session = SessionId::from(cp.meta.session.as_str());
        entries.insert(
            (session.clone(), cp.meta.seq),
            CheckpointEntry {
                session,
                tree: cp.meta.too_big.is_none().then_some(cp.tree),
                info: CheckpointInfo {
                    seq: cp.meta.seq,
                    at_ms: cp.meta.at_ms,
                    label: cp.meta.label,
                    before_revert: cp.meta.kind == CheckpointKind::BeforeRevert,
                    files: Vec::new(),
                    too_big: cp.meta.too_big,
                },
            },
        );
    }
    for row in baselines {
        let tree = match row.checkpoint_seq {
            Some(seq) => {
                let Some(tree) = entries
                    .get(&(row.session.clone(), seq))
                    .and_then(|entry| entry.tree.clone())
                else {
                    continue; // The shared Git checkpoint has aged out.
                };
                Some(tree)
            }
            None => None,
        };
        // A successful ref can be visible just before its pending row is cleared.
        entries
            .entry((row.session.clone(), row.seq))
            .or_insert(CheckpointEntry {
                session: row.session,
                tree,
                info: CheckpointInfo {
                    seq: row.seq,
                    at_ms: row.at_ms,
                    label: row.label,
                    before_revert: false,
                    files: Vec::new(),
                    // Existing clients use this field for the reason undo is disabled.
                    too_big: row.reason,
                },
            });
    }
    let mut history: Vec<_> = entries.into_values().collect();
    history.sort_by_key(|c| (c.info.at_ms, c.info.seq, c.session.clone()));
    Ok(history)
}

/// List checkpoints for `session`, newest first, with files changed during each turn.
pub fn list(dir: &Path, session: &SessionId) -> Result<Vec<CheckpointInfo>> {
    let Some(root) = git_root(dir) else {
        return Ok(Vec::new());
    };
    let history = checkpoint_history(&root, &session_ref_prefix(session.as_str()), Vec::new())?;
    Ok(list_history(&root, session, &history))
}

fn list_history(
    root: &Path,
    session: &SessionId,
    history: &[CheckpointEntry],
) -> Vec<CheckpointInfo> {
    let turns: Vec<_> = history.iter().filter(|c| &c.session == session).collect();
    let unknown_peers: Vec<_> = history
        .iter()
        .filter(|c| &c.session != session && c.tree.is_none())
        .map(|c| c.info.at_ms)
        .collect();
    let current_tree = turns
        .last()
        .filter(|c| c.tree.is_some())
        .and_then(|_| capture_turn_tree(root).ok());

    let mut out = Vec::with_capacity(turns.len());
    for (i, cp) in turns.iter().enumerate() {
        let next = turns.get(i + 1);
        let mut info = cp.info.clone();
        let crosses_unknown_peer = unknown_peers
            .iter()
            .any(|&at_ms| at_ms >= info.at_ms && next.is_none_or(|next| at_ms <= next.info.at_ms));
        if !crosses_unknown_peer
            && let Some(tree) = &cp.tree
            && let Some(next_tree) =
                next.map_or(current_tree.as_deref(), |next| next.tree.as_deref())
        {
            info.files = diff_name_only(root, tree, next_tree);
        }
        out.push(info);
    }
    out.reverse();
    out
}

fn find_checkpoint<'a>(
    history: &'a [CheckpointEntry],
    session: &SessionId,
    seq: u64,
) -> Result<(&'a CheckpointEntry, &'a str)> {
    let target = history
        .iter()
        .find(|c| &c.session == session && c.info.seq == seq)
        .context("checkpoint not found")?;
    if let Some(reason) = &target.info.too_big {
        bail!("no checkpoint for this turn: {reason}");
    }
    Ok((
        target,
        target
            .tree
            .as_deref()
            .context("checkpoint tree unavailable")?,
    ))
}

/// Preview reverting `dir` to `session`'s checkpoint `seq`: unified diff from
/// current working state -> checkpoint tree, plus later turns and other sessions
/// in the same repo that recorded checkpoints since.
pub fn preview_revert(dir: &Path, session: &SessionId, seq: u64) -> Result<RevertPreview> {
    let root = git_root(dir).context("This folder isn't a git repository.")?;
    let history = checkpoint_history(&root, REF_PREFIX, Vec::new())?;
    preview_history(&root, session, seq, &history)
}

fn preview_history(
    root: &Path,
    session: &SessionId,
    seq: u64,
    history: &[CheckpointEntry],
) -> Result<RevertPreview> {
    let (target, tree) = find_checkpoint(history, session, seq)?;

    if let Some(reason) = check_limits(root, Limits::default())? {
        bail!("cannot preview revert: {reason}");
    }
    let current_tree = snapshot_tree(root)?;
    let mut diff = git_cmd(
        root,
        &[
            "diff",
            "--no-color",
            "--no-ext-diff",
            "-U3",
            &current_tree,
            tree,
        ],
        None,
        &[],
    )?;
    let truncated = diff.len() > MAX_DIFF_BYTES;
    if truncated {
        let mut cut = MAX_DIFF_BYTES;
        while !diff.is_char_boundary(cut) {
            cut -= 1;
        }
        diff.truncate(cut);
    }

    let later_turns: Vec<String> = history
        .iter()
        .filter(|c| {
            &c.session == session
                && !c.info.before_revert
                && if target.info.before_revert {
                    c.info.at_ms > target.info.at_ms
                } else {
                    c.info.seq > target.info.seq
                }
        })
        .map(|c| {
            if c.info.label.is_empty() {
                format!("turn #{}", c.info.seq)
            } else {
                c.info.label.clone()
            }
        })
        .collect();

    let mut seen_other = HashSet::new();
    let mut other_sessions = Vec::new();
    for c in history {
        if &c.session != session
            && c.info.at_ms >= target.info.at_ms
            && seen_other.insert(c.session.clone())
        {
            other_sessions.push(c.session.to_string());
        }
    }

    Ok(RevertPreview {
        session: session.clone(),
        seq: target.info.seq,
        label: target.info.label.clone(),
        at_ms: target.info.at_ms,
        diff,
        truncated,
        later_turns,
        other_sessions,
    })
}

fn is_safe_rel_path(rel: &Path) -> bool {
    let mut comps = rel.components();
    let Some(first) = comps.next() else {
        return false;
    };
    if matches!(first, Component::Normal(s) if s == ".git") {
        return false;
    }
    std::iter::once(first)
        .chain(comps)
        .all(|c| matches!(c, Component::Normal(_)))
}

/// Restore `dir` to `session`'s checkpoint `seq`.
///
/// Takes a "before revert" checkpoint first so the revert can itself be undone.
/// Never touches ignored files, `.git`, the user's index, `HEAD`, or stash.
#[cfg(test)]
fn revert(dir: &Path, session: &SessionId, seq: u64, now_ms: TimestampMs) -> Result<RevertResult> {
    let root = git_root(dir).context("This folder isn't a git repository.")?;
    let history = checkpoint_history(&root, &session_ref_prefix(session.as_str()), Vec::new())?;
    revert_history(&root, session, seq, now_ms, &history, next_backup_seq)
}

pub(crate) fn next_backup_seq(high_water: u64) -> Result<u64> {
    high_water
        .max(BACKUP_SEQ_FLOOR)
        .checked_add(1)
        .filter(|&seq| seq <= MAX_EXACT_JSON_SEQ)
        .context("checkpoint sequence exhausted")
}

fn revert_history(
    root: &Path,
    session: &SessionId,
    seq: u64,
    now_ms: TimestampMs,
    history: &[CheckpointEntry],
    reserve_backup: impl FnOnce(u64) -> Result<u64>,
) -> Result<RevertResult> {
    let (_, tree) = find_checkpoint(history, session, seq)?;
    // Save current state as a "before revert" checkpoint so this revert can be undone.
    let highest_ref = history
        .iter()
        .filter(|c| &c.session == session)
        .map(|c| c.info.seq)
        .max()
        .unwrap_or(0);
    let next_seq = reserve_backup(highest_ref)?;
    let undo_seq = match create_with_limits(
        root,
        session,
        next_seq,
        now_ms,
        "Before revert",
        CheckpointKind::BeforeRevert,
        true,
        Limits::default(),
    )? {
        CreateOutcome::Created { seq } => Some(seq),
        CreateOutcome::TooBig { reason, .. } => {
            bail!("cannot snapshot current state before revert: {reason}")
        }
        CreateOutcome::Unchanged | CreateOutcome::NotAGitRepo => None,
    };

    // Files currently present in the work tree (tracked + untracked-not-ignored).
    // Ignored files are excluded by `--exclude-standard` and are never touched.
    let current_raw = git_cmd(
        root,
        &[
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ],
        None,
        &[],
    )?;
    let target_raw = git_cmd(
        root,
        &["ls-tree", "-r", "-z", "--name-only", tree],
        None,
        &[],
    )?;
    let target_files: HashSet<&str> = target_raw.split('\0').filter(|p| !p.is_empty()).collect();

    // Remove files that exist now (tracked or untracked-not-ignored) but not in the checkpoint.
    for rel_str in current_raw.split('\0').filter(|p| !p.is_empty()) {
        if target_files.contains(rel_str) {
            continue;
        }
        let rel = Path::new(rel_str);
        if !is_safe_rel_path(rel) {
            continue;
        }
        let full = root.join(rel);
        if full.exists() || full.symlink_metadata().is_ok() {
            let _ = std::fs::remove_file(&full);
            // Prune empty parent directories inside root.
            let mut cur = full.parent();
            while let Some(p) = cur {
                if p == root {
                    break;
                }
                if std::fs::remove_dir(p).is_err() {
                    break;
                }
                cur = p.parent();
            }
        }
    }

    // Checkout all files from the checkpoint tree using a temporary index.
    let tmp = TempIndex::new();
    git_cmd(root, &["read-tree", tree], Some(&tmp.path), &[])?;
    git_cmd(root, &["checkout-index", "-a", "-f"], Some(&tmp.path), &[])?;

    Ok(RevertResult {
        reverted_to_seq: seq,
        undo_seq,
    })
}

impl Daemon {
    pub fn checkpoints(&self, session: &SessionId) -> Result<Vec<CheckpointInfo>> {
        let cwd = self
            .summary(session)?
            .filter(|s| s.shared)
            .and_then(|s| s.cwd);
        let Some(root) = cwd.as_deref().and_then(git_root) else {
            return Ok(Vec::new());
        };
        let baselines = self.turn_baselines_for_checkout(&root)?;
        let history = checkpoint_history(&root, &session_ref_prefix(session.as_str()), baselines)?;
        Ok(list_history(&root, session, &history))
    }

    pub fn preview_revert(&self, session: &SessionId, seq: u64) -> Result<RevertPreview> {
        let cwd = self
            .summary(session)?
            .filter(|s| s.shared)
            .and_then(|s| s.cwd)
            .context("This session has no folder to look at.")?;
        let root = git_root(&cwd).context("This folder isn't a git repository.")?;
        let history =
            checkpoint_history(&root, REF_PREFIX, self.turn_baselines_for_checkout(&root)?)?;
        let mut preview = preview_history(&root, session, seq, &history)?;
        if !preview.other_sessions.is_empty()
            && let Ok(summaries) = self.summaries(true)
        {
            preview.other_sessions = preview
                .other_sessions
                .into_iter()
                .map(|id| {
                    if let Some(s) = summaries.iter().find(|s| s.id.as_str() == id) {
                        let label = s
                            .name
                            .as_deref()
                            .or(s.title.as_deref())
                            .filter(|t| !t.trim().is_empty());
                        match label {
                            Some(t) => format!("{} ({t})", s.agent),
                            None => format!("{} ({})", s.agent, &id[..id.len().min(8)]),
                        }
                    } else {
                        id
                    }
                })
                .collect();
        }
        Ok(preview)
    }

    /// Ensure neither `session` nor any other session in the same git work tree
    /// is currently working, then revert `session`'s folder to before turn `seq`.
    pub fn revert_turn(&self, session: &SessionId, seq: u64) -> Result<RevertResult> {
        let _guard = self
            .checkpoint_revert
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let summary = self
            .summary(session)?
            .filter(|s| s.shared)
            .context("unknown shared session")?;
        if summary.status == SessionStatus::Working {
            bail!("Wait for this session to finish working before reverting.");
        }
        let cwd = summary
            .cwd
            .context("This session has no folder to look at.")?;
        let target_root = git_root(&cwd).context("This folder isn't a git repository.")?;

        for other in self.summaries(true)? {
            if other.status != SessionStatus::Working {
                continue;
            }
            let Some(other_cwd) = other.cwd.as_deref() else {
                continue;
            };
            if other_cwd == cwd || git_root(other_cwd).as_deref() == Some(target_root.as_path()) {
                let name = other
                    .name
                    .as_deref()
                    .or(other.title.as_deref())
                    .unwrap_or("another session");
                bail!(
                    "Wait for {} ({name}) in this folder to finish working before reverting.",
                    other.agent
                );
            }
        }

        let baselines = self.turn_baselines_for_checkout(&target_root)?;
        let history = checkpoint_history(
            &target_root,
            &session_ref_prefix(session.as_str()),
            baselines,
        )?;
        revert_history(
            &target_root,
            session,
            seq,
            now_ms(),
            &history,
            |highest_ref| self.reserve_checkpoint_backup(session, highest_ref),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        let env = [
            ("GIT_AUTHOR_NAME", "Test"),
            ("GIT_AUTHOR_EMAIL", "test@local"),
            ("GIT_COMMITTER_NAME", "Test"),
            ("GIT_COMMITTER_EMAIL", "test@local"),
        ];
        git_cmd(p, &["init"], None, &env).unwrap();
        std::fs::write(p.join(".gitignore"), "ignored.log\n").unwrap();
        std::fs::write(p.join("a.txt"), "v1\n").unwrap();
        git_cmd(p, &["add", ".gitignore", "a.txt"], None, &env).unwrap();
        git_cmd(p, &["commit", "-m", "initial"], None, &env).unwrap();
        dir
    }

    #[test]
    fn checkpoint_captures_tracked_and_untracked_without_touching_git_state() {
        let dir = init_repo();
        let p = dir.path();
        std::fs::write(p.join("a.txt"), "v2-dirty\n").unwrap();
        std::fs::write(p.join("untracked.txt"), "hello\n").unwrap();
        std::fs::write(p.join("ignored.log"), "secret-ignored\n").unwrap();

        let head_before = git_cmd(p, &["rev-parse", "HEAD"], None, &[]).unwrap();
        let status_before = git_cmd(p, &["status", "--porcelain"], None, &[]).unwrap();
        let stash_before = git_cmd(p, &["stash", "list"], None, &[]).unwrap();

        let s = SessionId::from("sess-1");
        assert_eq!(
            create(p, &s, 10, 1_000, "first turn").unwrap(),
            CreateOutcome::Created { seq: 10 }
        );
        // Duplicate tree is skipped.
        assert_eq!(
            create(p, &s, 11, 2_000, "second turn").unwrap(),
            CreateOutcome::Unchanged
        );

        assert_eq!(
            git_cmd(p, &["rev-parse", "HEAD"], None, &[]).unwrap(),
            head_before
        );
        assert_eq!(
            git_cmd(p, &["status", "--porcelain"], None, &[]).unwrap(),
            status_before
        );
        assert_eq!(
            git_cmd(p, &["stash", "list"], None, &[]).unwrap(),
            stash_before
        );

        // Now modify files, create a new file, and modify ignored.log.
        std::fs::write(p.join("a.txt"), "v3-agent\n").unwrap();
        std::fs::write(p.join("created_by_agent.txt"), "new\n").unwrap();
        std::fs::write(p.join("ignored.log"), "still-ignored\n").unwrap();

        let list = list(p, &s).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].seq, 10);
        assert!(list[0].files.contains(&"a.txt".to_owned()));
        assert!(list[0].files.contains(&"created_by_agent.txt".to_owned()));
        assert!(!list[0].files.contains(&"ignored.log".to_owned()));

        // Revert restores content, removes created_by_agent.txt, keeps ignored.log untouched.
        let res = revert(p, &s, 10, 3_000).unwrap();
        assert_eq!(res.reverted_to_seq, 10);
        let undo_seq = res.undo_seq.expect("before-revert checkpoint");
        assert_eq!(
            std::fs::read_to_string(p.join("a.txt")).unwrap(),
            "v2-dirty\n"
        );
        assert_eq!(
            std::fs::read_to_string(p.join("untracked.txt")).unwrap(),
            "hello\n"
        );
        assert!(!p.join("created_by_agent.txt").exists());
        assert_eq!(
            std::fs::read_to_string(p.join("ignored.log")).unwrap(),
            "still-ignored\n",
            "ignored files must never be touched"
        );

        // Undo the revert using the before-revert checkpoint!
        revert(p, &s, undo_seq, 4_000).unwrap();
        assert_eq!(
            std::fs::read_to_string(p.join("a.txt")).unwrap(),
            "v3-agent\n"
        );
        assert_eq!(
            std::fs::read_to_string(p.join("created_by_agent.txt")).unwrap(),
            "new\n"
        );
    }

    #[test]
    fn preview_lists_later_turns_and_other_sessions() {
        let dir = init_repo();
        let p = dir.path();
        let s1 = SessionId::from("sess-1");
        let s2 = SessionId::from("sess-2");

        create(p, &s1, 10, 1_000, "turn one").unwrap();
        std::fs::write(p.join("a.txt"), "after turn one\n").unwrap();
        create(p, &s1, 20, 2_000, "turn two").unwrap();
        std::fs::write(p.join("b.txt"), "from other session\n").unwrap();
        create(p, &s2, 5, 2_500, "other agent").unwrap();
        std::fs::write(p.join("a.txt"), "after turn two\n").unwrap();

        let prev = preview_revert(p, &s1, 10).unwrap();
        assert_eq!(prev.seq, 10);
        assert_eq!(prev.later_turns, vec!["turn two".to_owned()]);
        assert_eq!(prev.other_sessions, vec!["sess-2".to_owned()]);
        assert!(prev.diff.contains("-after turn two"));
        assert!(prev.diff.contains("+v1"));
    }

    #[test]
    fn size_and_file_count_caps_record_too_big_marker() {
        let dir = init_repo();
        let p = dir.path();
        std::fs::write(p.join("big.bin"), vec![0u8; 256]).unwrap();
        let s = SessionId::from("sess-big");

        let outcome = create_with_limits(
            p,
            &s,
            1,
            1_000,
            "big turn",
            CheckpointKind::Turn,
            false,
            Limits {
                max_file_bytes: 100,
                max_files: 100,
            },
        )
        .unwrap();
        assert!(matches!(outcome, CreateOutcome::TooBig { seq: 1, .. }));

        let cps = list(p, &s).unwrap();
        assert_eq!(cps.len(), 1);
        assert!(
            cps[0]
                .too_big
                .as_deref()
                .is_some_and(|r| r.contains("big.bin"))
        );
        assert!(preview_revert(p, &s, 1).is_err());
    }

    #[test]
    fn revert_turn_refuses_while_session_or_peer_in_same_folder_is_working() {
        let dir = init_repo();
        let p = dir.path();
        let d = Daemon::open(crate::store::Store::open_in_memory().unwrap(), vec![]).unwrap();

        let make_session = |native: &str, working: bool| {
            let mut u = styr_core::ipc::SessionUpdate::for_native(
                styr_core::ids::NativeSessionRef::new(styr_core::ids::AgentKind::Claude, native),
            );
            u.cwd = Some(p.to_path_buf());
            let mut events = vec![styr_core::event::EventKind::SharingChanged { shared: true }];
            if working {
                events.push(styr_core::event::EventKind::UserMessage {
                    text: "working".into(),
                    origin: styr_core::event::Origin::Terminal,
                    prompt_id: None,
                });
            }
            d.ingest(&u, styr_core::event::EventSource::Hook, events)
                .unwrap()
                .0
        };

        let s1 = make_session("s1", false);
        create(p, &s1, 10, 1_000, "first").unwrap();
        std::fs::write(p.join("a.txt"), "edited\n").unwrap();

        // Another session working in the same folder blocks revert.
        let _s2_working = make_session("s2", true);
        let err = d.revert_turn(&s1, 10).unwrap_err();
        assert!(
            err.to_string().contains("finish working"),
            "unexpected error: {err}"
        );
        assert_eq!(
            std::fs::read_to_string(p.join("a.txt")).unwrap(),
            "edited\n"
        );
    }

    #[test]
    fn revert_turn_never_reuses_a_pruned_backup_id_after_restart() {
        let repo = init_repo();
        let home = tempfile::tempdir().unwrap();
        let db = home.path().join("store.sqlite");
        let open = || Daemon::open(crate::store::Store::open(&db).unwrap(), vec![]).unwrap();
        let d = open();
        let mut u = styr_core::ipc::SessionUpdate::for_native(
            styr_core::ids::NativeSessionRef::new(styr_core::ids::AgentKind::Claude, "backup"),
        );
        u.cwd = Some(repo.path().to_path_buf());
        let (session, _) = d
            .ingest(
                &u,
                styr_core::event::EventSource::Hook,
                vec![styr_core::event::EventKind::SharingChanged { shared: true }],
            )
            .unwrap();
        create(repo.path(), &session, 10, 1_000, "first").unwrap();
        let old = d.revert_turn(&session, 10).unwrap().undo_seq.unwrap();
        assert!(old > (1 << 52) + 1, "leave earlier backup IDs unused on upgrade");
        drop(d);
        // Simulate retention removing the backup while the original is still usable.
        let name = format!("{}{old}", session_ref_prefix(session.as_str()));
        git_cmd(repo.path(), &["update-ref", "-d", &name], None, &[]).unwrap();

        let d = open();
        let new = d.revert_turn(&session, 10).unwrap().undo_seq.unwrap();
        assert!(new > old);
        assert!(d.preview_revert(&session, old).is_err());
        assert_eq!(d.preview_revert(&session, new).unwrap().seq, new);
    }
}
