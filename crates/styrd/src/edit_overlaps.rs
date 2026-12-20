//! Working-tree hunks from the latest completed editing turn of each shared session.

use super::{Daemon, IngestChange, IngestPublication, Inner};
use crate::api::Need;
use crate::checkpoints::{TurnDiff, diff_bytes, git_bytes};
use crate::policy::{Mode, Person, Role};
use crate::store::{EditOverlapNotice, PRIVATE_NOTICE, Store};
use anyhow::{Context, Result, ensure};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, atomic::AtomicBool};
use styr_core::event::{Event, EventKind, EventSource, now_ms};
use styr_core::ids::{AgentKind, SessionId};
use styr_core::ipc::SessionSummary;

const PATCH: &[&str] = &[
    "--raw",
    "-z",
    "--patch",
    "--unified=0",
    "--inter-hunk-context=0",
    "--no-abbrev",
    "--no-renames",
    "--no-relative",
    "--ignore-submodules=all",
    "--diff-filter=ADM",
];

// Zero-based boundaries in the old file. A pure insertion occupies a gap.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
struct Lines {
    start: u64,
    end: u64,
}

impl Lines {
    fn parse(token: &[u8]) -> Option<Self> {
        let token = std::str::from_utf8(token.get(1..)?).ok()?;
        let (start, count) = token.split_once(',').unwrap_or((token, "1"));
        let start = start.parse::<u64>().ok()?;
        let count = count.parse::<u64>().ok()?;
        let start = start.checked_sub(u64::from(count > 0))?;
        Some(Self {
            start,
            end: start.checked_add(count)?,
        })
    }

    fn intersection(self, other: Self) -> Option<Self> {
        let start = self.start.max(other.start);
        let end = self.end.min(other.end);
        (start < end
            || (self.start == self.end && other.start < start && start < other.end)
            || (other.start == other.end && self.start < start && start < self.end)
            || (self == other))
            .then_some(Self { start, end })
    }

    fn label(self) -> String {
        match self.end - self.start {
            0 if self.start == 0 => "at the start".into(),
            0 => format!("after line {}", self.start),
            1 => format!("line {}", self.end),
            _ => format!("lines {}–{}", self.start + 1, self.end),
        }
    }
}

struct PatchFile {
    old_blob: Vec<u8>,
    hunks: Vec<(Lines, Lines)>,
}

fn patch_files(mut output: &[u8]) -> Option<BTreeMap<Vec<u8>, PatchFile>> {
    if output.is_empty() {
        return Some(BTreeMap::new());
    }
    let mut raw = Vec::new();
    while output.starts_with(b":") {
        let (metadata, rest) = output.split_at(output.iter().position(|&b| b == 0)?);
        let (path, rest) = rest[1..].split_at(rest[1..].iter().position(|&b| b == 0)?);
        let blob = metadata.split(|&b| b == b' ').nth(2)?;
        raw.push((path.to_vec(), blob.to_vec()));
        output = &rest[1..];
    }
    // Git's NUL-delimited raw headers precede the patch in the same file order.
    // Use those paths verbatim, including whitespace and non-UTF-8 bytes.
    let mut sections: Vec<Vec<(Lines, Lines)>> = Vec::new();
    for line in output.strip_prefix(b"\0")?.split(|&b| b == b'\n') {
        if line.starts_with(b"diff --git ") {
            sections.push(Vec::new());
        } else if line.starts_with(b"@@ ") {
            let mut fields = line.split(|&b| b == b' ').skip(1);
            sections
                .last_mut()?
                .push((Lines::parse(fields.next()?)?, Lines::parse(fields.next()?)?));
        }
    }
    if raw.len() != sections.len() {
        return None;
    }
    Some(
        raw.into_iter()
            .zip(sections)
            .map(|((path, old_blob), hunks)| (path, PatchFile { old_blob, hunks }))
            .collect(),
    )
}

struct FileEdits {
    base: Vec<u8>,
    ranges: Vec<Lines>,
}

fn project(lines: Lines, upstream: &[(Lines, Lines)]) -> Lines {
    // Boundaries outside an upstream edit translate by its net line offset.
    // A boundary inside a replacement can only be placed within the whole hunk.
    let map = |point: u64, right: bool| {
        let mut offset = (0, 0);
        for &(old, new) in upstream {
            if point < old.start {
                break;
            }
            if point == old.start {
                let after_insertion = if lines.start == lines.end {
                    right
                } else {
                    !right
                };
                if old.start == old.end && after_insertion {
                    return new.end;
                }
                return new.start;
            }
            if point < old.end {
                return if right { new.end } else { new.start };
            }
            offset = (old.end, new.end);
        }
        point - offset.0 + offset.1
    };
    Lines {
        start: map(lines.start, false),
        end: map(lines.end, true),
    }
}

fn intersect(left: &[Lines], right: impl IntoIterator<Item = Lines>) -> Vec<Lines> {
    let mut shared = Vec::new();
    let mut left = left;
    for r in right {
        while left.first().is_some_and(|l| l.end < r.start) {
            left = &left[1..];
        }
        shared.extend(
            left.iter()
                .take_while(|l| l.start <= r.end)
                .filter_map(|l| l.intersection(r)),
        );
    }
    shared.sort_unstable();
    shared.dedup();
    shared
}

pub(super) struct Snapshot {
    end_seq: u64,
    root: PathBuf,
    common: PathBuf,
    branch: Option<String>,
    default_ref: String,
    default_tip: String,
    base: String,
    head: String,
    agent: AgentKind,
    files: BTreeMap<Vec<u8>, FileEdits>,
}

fn git(root: &Path, args: &[&str]) -> Result<String> {
    let output = git_bytes(root, args, None, &[], 64 * 1024)?;
    let output = String::from_utf8(output)?;
    Ok(output.strip_suffix('\n').unwrap_or(&output).to_owned())
}

fn default_branch(root: &Path) -> Result<(String, String)> {
    let origin = git(root, &["symbolic-ref", "-q", "refs/remotes/origin/HEAD"]).ok();
    let local = origin
        .as_deref()
        .and_then(|reference| reference.strip_prefix("refs/remotes/origin/"))
        .map(|name| format!("refs/heads/{name}"));
    let common = ["refs/heads/main", "refs/heads/master"];
    let tip = |reference: &str| {
        git(root, &["rev-parse", "--verify", "-q", reference])
            .ok()
            .map(|tip| (reference.to_owned(), tip))
    };
    if let Some(default) = local
        .as_deref()
        .into_iter()
        .chain(origin.as_deref())
        .chain(common)
        .find_map(tip)
    {
        return Ok(default);
    }
    // A local repository may use a custom default branch.
    let worktrees = git(root, &["worktree", "list", "--porcelain", "-z"])?;
    worktrees
        .split('\0')
        .take_while(|line| !line.is_empty())
        .find_map(|line| tip(line.strip_prefix("branch ")?))
        .context("no default branch")
}

impl Snapshot {
    pub(super) fn read(turn: &TurnDiff, agent: AgentKind, end_seq: u64) -> Result<Self> {
        let root = &turn.root;
        let head = turn.head.as_deref().context("missing HEAD")?;
        let common = PathBuf::from(git(
            root,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )?)
        .canonicalize()?;
        let branch = git(root, &["symbolic-ref", "-q", "HEAD"]).ok();
        let (default_ref, default) = default_branch(root)?;
        let base = git(root, &["merge-base", head, &default])?;
        let patch = patch_files(&turn.diff(PATCH, &[&base])?).context("invalid worktree patch")?;
        let files = patch
            .into_iter()
            .filter(|(_, file)| !file.hunks.is_empty())
            .map(|(path, file)| {
                (
                    path,
                    FileEdits {
                        base: file.old_blob,
                        ranges: file.hunks.into_iter().map(|(old, _)| old).collect(),
                    },
                )
            })
            .collect();
        ensure!(
            git(root, &["rev-parse", "--verify", "HEAD"])? == head,
            "HEAD changed during turn diff"
        );
        Ok(Self {
            end_seq,
            root: root.clone(),
            common,
            branch,
            default_ref,
            default_tip: default,
            base,
            head: head.to_owned(),
            agent,
            files,
        })
    }

    fn default_key(&self) -> (PathBuf, String) {
        (self.common.clone(), self.default_ref.clone())
    }

    fn merged(&self, default: &str) -> bool {
        let Some(branch) = &self.branch else {
            return false;
        };
        let is_remote_default = self
            .default_ref
            .strip_prefix("refs/remotes/origin/")
            .is_some_and(|name| branch.strip_prefix("refs/heads/") == Some(name));
        if branch == &self.default_ref || is_remote_default || default == self.default_tip {
            return false;
        }
        // The editing turn may have left uncommitted changes at the fork
        // point. In that case inspect the branch tip as it stands now.
        let head = if self.head == self.base {
            let Ok(head) = git(&self.root, &["rev-parse", "--verify", "-q", branch]) else {
                return false;
            };
            head
        } else {
            self.head.clone()
        };
        head != self.base
            && git(&self.root, &["merge-base", "--is-ancestor", &head, default]).is_ok()
    }

    fn who(&self) -> String {
        let agent = match self.agent {
            AgentKind::Claude => "Claude",
            AgentKind::Codex => "Codex",
            AgentKind::Antigravity => "agy",
            AgentKind::Pty => "Terminal agent",
        };
        match &self.branch {
            Some(branch) => format!(
                "{agent} in branch {}",
                branch.trim_start_matches("refs/heads/")
            ),
            None => format!("{agent} on a detached HEAD"),
        }
    }
}

type Files = BTreeMap<Vec<u8>, Vec<Lines>>;
type Snapshots = HashMap<SessionId, Arc<Snapshot>>;

fn overlaps(a: &Snapshot, b: &Snapshot) -> Files {
    let mut alignment = None;
    let mut files = Files::new();
    for (path, a_file) in &a.files {
        let Some(b_file) = b.files.get(path) else {
            continue;
        };
        let lines = if a_file.base == b_file.base {
            intersect(&a_file.ranges, b_file.ranges.iter().copied())
        } else {
            // Translate the other session's merge-base coordinates when
            // upstream inserts or deletes lines between the two bases.
            let patch = alignment.get_or_insert_with(|| {
                diff_bytes(&a.root, PATCH, &[&b.base, &a.base], None)
                    .ok()
                    .and_then(|output| patch_files(&output))
                    .unwrap_or_default()
            });
            let Some(upstream) = patch.get(path).filter(|file| !file.hunks.is_empty()) else {
                continue;
            };
            intersect(
                &a_file.ranges,
                b_file
                    .ranges
                    .iter()
                    .map(|&lines| project(lines, &upstream.hunks)),
            )
        };
        if !lines.is_empty() {
            files.insert(path.clone(), lines);
        }
    }
    files
}

#[derive(Default)]
pub(super) struct State {
    sessions: Snapshots,
    peers: HashMap<SessionId, HashMap<SessionId, Arc<Files>>>,
    checked_defaults: HashMap<(PathBuf, String), String>,
}

impl State {
    pub(super) fn active(&self, session: &SessionId) -> bool {
        self.peers
            .get(session)
            .is_some_and(|peers| !peers.is_empty())
    }

    fn remove(&mut self, session: &SessionId) -> Option<HashMap<SessionId, Arc<Files>>> {
        self.sessions.remove(session);
        let peers = self.peers.remove(session)?;
        for peer in peers.keys() {
            if let Some(others) = self.peers.get_mut(peer) {
                others.remove(session);
                if others.is_empty() {
                    self.peers.remove(peer);
                }
            }
        }
        Some(peers)
    }

    fn candidates(&self, session: &SessionId, snapshot: &Snapshot) -> Snapshots {
        self.sessions
            .iter()
            .filter(|(id, other)| {
                *id != session
                    && !snapshot.files.is_empty()
                    && other.common == snapshot.common
                    && other.root != snapshot.root
            })
            .map(|(id, other)| (id.clone(), other.clone()))
            .collect()
    }

    fn notices(
        &self,
        session: &SessionId,
        snapshot: &Snapshot,
        overlaps: &HashMap<SessionId, Files>,
        person: Option<&str>,
    ) -> Vec<(SessionId, Vec<EditOverlapNotice>)> {
        let mut notices: HashMap<SessionId, Vec<EditOverlapNotice>> = HashMap::new();
        for (peer, files) in overlaps {
            let previous = self.peers.get(session).and_then(|peers| peers.get(peer));
            let other = &self.sessions[peer];
            for (path, lines) in files {
                if previous.is_some_and(|files| files.contains_key(path)) {
                    continue;
                }
                let shown = lines.len().min(8);
                let mut label = lines[..shown]
                    .iter()
                    .map(|lines| lines.label())
                    .collect::<Vec<_>>()
                    .join(", ");
                if shown < lines.len() {
                    label.push_str(&format!(" and {} more ranges", lines.len() - shown));
                }
                let mut display_path = String::new();
                for ch in String::from_utf8_lossy(path).chars() {
                    if ch.is_control() {
                        display_path.extend(ch.escape_default());
                    } else {
                        display_path.push(ch);
                    }
                }
                for (id, peer_id, editor) in
                    [(session, peer, other.as_ref()), (peer, session, snapshot)]
                {
                    notices
                        .entry(id.clone())
                        .or_default()
                        .push(EditOverlapNotice {
                            peer: peer_id.clone(),
                            person: person.map(str::to_owned),
                            text: format!(
                                "{} is also changing {display_path} {label}",
                                editor.who()
                            ),
                        });
                }
            }
        }
        notices.into_iter().collect()
    }

    fn update(
        &mut self,
        session: &SessionId,
        snapshot: Snapshot,
        overlaps: HashMap<SessionId, Files>,
    ) -> HashSet<SessionId> {
        let previous = self.remove(session).unwrap_or_default();
        for (peer, files) in overlaps {
            let files = Arc::new(files);
            self.peers
                .entry(session.clone())
                .or_default()
                .insert(peer.clone(), files.clone());
            self.peers
                .entry(peer)
                .or_default()
                .insert(session.clone(), files);
        }
        let had_overlap = !previous.is_empty();
        let mut refresh: HashSet<_> = previous
            .into_keys()
            .filter(|peer| !self.active(peer))
            .collect();
        if had_overlap != self.active(session) {
            refresh.insert(session.clone());
        }
        if !snapshot.files.is_empty() {
            let key = snapshot.default_key();
            if self
                .checked_defaults
                .get(&key)
                .is_some_and(|tip| tip != &snapshot.default_tip)
            {
                self.checked_defaults.remove(&key);
            }
            self.sessions.insert(session.clone(), Arc::new(snapshot));
        }
        refresh
    }
}

fn may_see_checkout(store: &Store, id: &SessionId, person: &Person) -> bool {
    let member = (person.role != Role::Owner).then_some(person);
    Daemon::checkout_session_visible(store, id, member).unwrap_or(false)
}

fn owns_session(store: &Store, id: &SessionId, person: &Person) -> bool {
    store.session_started_by(id).ok().flatten().as_deref() == Some(&person.id)
}

fn team_editor(store: &Store, id: &SessionId) -> Option<Person> {
    let owner = store.session_started_by(id).ok().flatten()?;
    let person = store.person(&owner).ok().flatten()?;
    may_see_checkout(store, id, &person).then_some(person)
}

impl Daemon {
    pub(super) fn record_edit_overlaps(
        &self,
        session: &SessionId,
        seq: u64,
        checkpoint: u64,
        snapshot: Option<Snapshot>,
    ) {
        let is_latest = |g: &Inner| {
            g.shared_sessions.contains_key(session)
                && g.trackers
                    .get(session)
                    .is_some_and(|tracker| tracker.status() != styr_core::SessionStatus::Done)
                && g.store.finish_checkpoint_seq(session, seq).ok().flatten() == Some(checkpoint)
        };
        let Some(snapshot) = snapshot else {
            let mut g = self.lock();
            // A prompt may have arrived while Git was reading. Invalidate the
            // failed turn's older state, unless a newer snapshot already won.
            if g.edit_overlaps
                .sessions
                .get(session)
                .is_some_and(|old| old.end_seq <= seq)
            {
                self.clear_edit_overlaps(&mut g, session);
            }
            return;
        };
        let (mut g, mut comparisons) = loop {
            let peers = self.lock().edit_overlaps.candidates(session, &snapshot);
            let comparisons: HashMap<_, _> = peers
                .iter()
                .filter_map(|(id, other)| {
                    // Use the same session's coordinates regardless of which turn finished.
                    let files = if session < id {
                        overlaps(&snapshot, other)
                    } else {
                        overlaps(other, &snapshot)
                    };
                    (!files.is_empty()).then(|| (id.clone(), files))
                })
                .collect();
            let g = self.lock();
            if !is_latest(&g) {
                return;
            }
            let latest = g.edit_overlaps.candidates(session, &snapshot);
            if latest.len() == peers.len()
                && latest
                    .iter()
                    .all(|(id, other)| peers.get(id).is_some_and(|peer| Arc::ptr_eq(peer, other)))
            {
                break (g, comparisons);
            }
        };
        let person = match g.store.team_mode() {
            Ok(Mode::Personal) => None,
            Ok(Mode::Team) => {
                let person = team_editor(&g.store, session);
                comparisons.retain(|peer, _| {
                    person.as_ref().is_some_and(|person| {
                        owns_session(&g.store, peer, person)
                            && may_see_checkout(&g.store, peer, person)
                    })
                });
                person.map(|person| person.id)
            }
            Err(_) => {
                self.clear_edit_overlaps(&mut g, session);
                return;
            }
        };
        comparisons.retain(|peer, _| g.shared_sessions.contains_key(peer));
        let notices = g
            .edit_overlaps
            .notices(session, &snapshot, &comparisons, person.as_deref());
        let published = match g.store.append_edit_overlap_notices(notices, now_ms()) {
            Ok(events) => events,
            Err(error) => {
                tracing::warn!(%error, %session, "could not record edit overlap notices");
                return;
            }
        };
        let mut refresh = g.edit_overlaps.update(session, snapshot, comparisons);
        for (id, events) in published {
            let Some(shared) = g.shared_sessions.get(&id) else {
                continue;
            };
            refresh.insert(id.clone());
            let valid = shared.ordinary.clone();
            if let Some(queue) = g.ingest_publications.get_mut(&id) {
                queue.push_back(IngestPublication {
                    ready: Arc::new(AtomicBool::new(true)),
                    events,
                    change: IngestChange::Ordinary(valid),
                });
            } else {
                for event in events {
                    let _ = self.bus.send(super::BusMsg::Event(event));
                }
            }
        }
        for id in refresh {
            self.queue_session_change(&mut g, &id, true);
        }
    }

    pub(crate) fn scope_phone_edit_overlaps(&self, device: &str, summaries: &mut [SessionSummary]) {
        if !summaries.iter().any(|summary| summary.edit_overlap) {
            return;
        }
        let g = self.lock();
        let access = Self::check_phone_targets_in(&g, device, [(Need::Read, None)], "").ok();
        let mut visible = HashMap::new();
        let mut editors = HashMap::new();
        for summary in summaries.iter_mut().filter(|summary| summary.edit_overlap) {
            summary.edit_overlap = match &access {
                Some((_, Mode::Personal)) => g.edit_overlaps.active(&summary.id),
                Some((Some(viewer), Mode::Team)) => {
                    let mut visible = |id: &SessionId| {
                        *visible
                            .entry(id.clone())
                            .or_insert_with(|| may_see_checkout(&g.store, id, viewer))
                    };
                    visible(&summary.id)
                        && g.edit_overlaps.peers.get(&summary.id).is_some_and(|peers| {
                            let editor = editors
                                .entry(summary.id.clone())
                                .or_insert_with(|| team_editor(&g.store, &summary.id));
                            peers.keys().any(|peer| {
                                visible(peer)
                                    && editor.as_ref().is_some_and(|person| {
                                        owns_session(&g.store, peer, person)
                                            && may_see_checkout(&g.store, peer, person)
                                    })
                            })
                        })
                }
                _ => false,
            };
        }
    }

    pub(super) fn scope_edit_overlap_history(viewer: Option<(&Inner, &str)>, events: &mut [Event]) {
        let mut access = None;
        for event in events {
            let EventKind::Notice { text, .. } = &event.kind else {
                continue;
            };
            if event.source != EventSource::Daemon {
                continue;
            }
            let legacy = ["Claude ", "Codex ", "agy ", "Terminal agent "]
                .iter()
                .any(|prefix| text.starts_with(prefix))
                && text.contains(" is also changing ");
            if text != PRIVATE_NOTICE && !legacy {
                continue;
            }
            let scope = access.get_or_insert_with(|| {
                let (g, device) = viewer?;
                let (person, mode) =
                    Self::check_phone_targets_in(g, device, [(Need::Read, None)], "").ok()?;
                Some((g, person, mode))
            });
            let replacement = match (legacy, scope.as_ref()) {
                (true, Some((_, _, Mode::Personal))) => continue,
                (true, _) => None,
                (false, Some((g, person, mode))) => g
                    .store
                    .edit_overlap_notice(event)
                    .ok()
                    .flatten()
                    .filter(|notice| match (mode, person) {
                        (Mode::Personal, _) => notice.person.is_none(),
                        (Mode::Team, Some(person)) => {
                            notice.person.as_deref() == Some(&person.id)
                                && [&event.session, &notice.peer].iter().all(|id| {
                                    owns_session(&g.store, id, person)
                                        && may_see_checkout(&g.store, id, person)
                                })
                        }
                        _ => false,
                    })
                    .map(|notice| notice.text),
                (false, None) => None,
            };
            if let EventKind::Notice { text, .. } = &mut event.kind {
                *text = replacement.unwrap_or_else(|| PRIVATE_NOTICE.into());
            }
        }
    }

    pub(super) fn clear_edit_overlaps(&self, g: &mut Inner, session: &SessionId) {
        if let Some(peers) = g.edit_overlaps.remove(session) {
            self.queue_session_change(g, session, true);
            for peer in peers.keys() {
                self.queue_session_change(g, peer, true);
            }
        }
    }

    pub(super) fn reap_merged_edits(&self) {
        let (sessions, checked) = {
            let g = self.lock();
            (
                g.edit_overlaps.sessions.clone(),
                g.edit_overlaps.checked_defaults.clone(),
            )
        };
        let mut defaults = HashMap::new();
        let mut cleared = Vec::new();
        for (id, snapshot) in &sessions {
            if !snapshot.root.is_dir() {
                cleared.push(id);
                continue;
            }
            let key = snapshot.default_key();
            let tip = defaults.entry(key.clone()).or_insert_with(|| {
                git(
                    &snapshot.root,
                    &["rev-parse", "--verify", "-q", &snapshot.default_ref],
                )
                .ok()
            });
            if tip
                .as_ref()
                .is_some_and(|tip| checked.get(&key) != Some(tip) && snapshot.merged(tip))
            {
                cleared.push(id);
            }
        }
        let mut g = self.lock();
        for id in cleared {
            if g.edit_overlaps
                .sessions
                .get(id)
                .is_some_and(|current| Arc::ptr_eq(current, &sessions[id]))
            {
                self.clear_edit_overlaps(&mut g, id);
            }
        }
        // A snapshot published during the sweep may still carry an older tip.
        // Let the next sweep check that repository again.
        for (id, snapshot) in &g.edit_overlaps.sessions {
            if !sessions
                .get(id)
                .is_some_and(|old| Arc::ptr_eq(snapshot, old))
                && let Some(tip) = defaults.get_mut(&snapshot.default_key())
                && tip.as_deref() != Some(&snapshot.default_tip)
            {
                *tip = None;
            }
        }
        g.edit_overlaps.checked_defaults = defaults
            .into_iter()
            .filter_map(|(key, tip)| tip.map(|tip| (key, tip)))
            .collect();
    }
}
