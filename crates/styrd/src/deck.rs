//! Card decks (docs/card-deck.md): an app on the Mac puts small images in a folder
//! with `items.json`, `styr deck <folder>` opens it on the phone, and each swipe is
//! appended to `<folder>/answers.jsonl`.
//!
//! The deck's record (folder, labels, the items as they were when it opened) is
//! kept in `decks/<id>.json` in the data folder. `answers.jsonl` is the source of
//! truth for the answers: a per-folder cache is refreshed off the request path,
//! so an app may also edit it.
//! Images are read from the folder when asked for and never stored elsewhere. Logs
//! name decks by id and counts, except a one-time unreadable-folder warning.

use super::Daemon;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use styr_core::deck::{
    AnswerLine, DeckDetail, DeckItem, DeckLabels, DeckMeta, DeckProgress, DeckState, DeckSummary,
    ItemSpec, MAX_IMAGE_BYTES, MAX_ITEMS, caption, current_labels, rfc3339_ms,
};
use styr_core::event::now_ms;

/// Serializes non-deck task appends. Deck appends use the per-folder I/O slot.
static APPEND: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Record<T = ItemSpec> {
    pub(super) id: String,
    pub(super) folder: PathBuf,
    pub(super) title: String,
    pub(super) source: String,
    pub(super) labels: DeckLabels,
    pub(super) created_ms: i64,
    #[serde(default)]
    pub(super) cancelled: bool,
    pub(super) items: Vec<T>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) task: Option<styr_core::task::TaskOptions>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) notified: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) notify_failed: bool,
    #[serde(default, skip_serializing_if = "zero_attempts")]
    pub(super) notify_attempts: u8,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) due_soon_sent: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) overdue_sent: bool,
    /// A plain swipe posted through `styr task` remains readable by legacy deck clients.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) human_task: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) poster: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) sender: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) poster_session: Option<styr_core::ids::SessionId>,
    /// From `deck.json`: names expected to label it through a link.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) reviewers: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) closed_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) closed_state: Option<DeckState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) posting: Option<super::task::posting::Posting>,
}

fn zero_attempts(n: &u8) -> bool {
    *n == 0
}

/// A folder's deck, checked: the items, title and source.
pub(crate) fn read_folder(folder: &Path) -> Result<(Vec<ItemSpec>, DeckMeta)> {
    let raw = std::fs::read(folder.join("items.json"))
        .with_context(|| format!("no items.json in {}", folder.display()))?;
    let items: Vec<ItemSpec> =
        serde_json::from_slice(&raw).context("items.json isn't a list of items")?;
    if items.is_empty() {
        bail!("items.json has no items");
    }
    if items.len() > MAX_ITEMS {
        bail!(
            "items.json has {} items; a deck takes at most {MAX_ITEMS}",
            items.len()
        );
    }
    let mut seen = std::collections::HashSet::new();
    for it in &items {
        if it.id.trim().is_empty() || !seen.insert(it.id.as_str()) {
            bail!("every item needs its own id (\"{}\")", it.id);
        }
        image_path(folder, &it.image).with_context(|| format!("item {}", it.id))?;
        if let Some(c) = &it.context {
            image_path(folder, c).with_context(|| format!("item {}'s context", it.id))?;
        }
    }
    let meta = match std::fs::read(folder.join("deck.json")) {
        Ok(b) => serde_json::from_slice(&b).context("deck.json")?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => DeckMeta::default(),
        Err(e) => return Err(e.into()),
    };
    Ok((items, meta))
}

/// An image of the deck: inside its folder, a PNG or JPEG, not too big.
pub(super) fn image_path(folder: &Path, name: &str) -> Result<PathBuf> {
    let path = folder
        .join(name)
        .canonicalize()
        .with_context(|| format!("{name} isn't there"))?;
    if !path.starts_with(folder) {
        bail!("{name} is outside the deck's folder");
    }
    if mime(&path).is_none() {
        bail!("{name}: images must be PNG or JPEG");
    }
    let metadata = std::fs::metadata(&path)?;
    anyhow::ensure!(metadata.is_file(), "image must be a file");
    let len = metadata.len();
    if len > MAX_IMAGE_BYTES {
        bail!("{name} is {len} bytes; images may be at most 2 MB");
    }
    Ok(path)
}

pub(super) fn mime(path: &Path) -> Option<&'static str> {
    match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        _ => None,
    }
}

// No filesystem call under these locks. A timed-out open cannot be cancelled,
// so keep its slot occupied until the OS actually returns. Other folders and
// the Tokio blocking pool remain independent of it.
const READ_TIMEOUT: Duration = Duration::from_secs(2);
const WARM_TIMEOUT: Duration = Duration::from_secs(1);
const REFRESH_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Clone, Default)]
pub(super) struct AnswerSnapshot {
    pub(super) labels: HashMap<String, String>,
    /// Each annotator's current labels (`by` → item id → label), so a deck with
    /// reviewers can wait for every one of them.
    pub(super) by: std::collections::BTreeMap<String, HashMap<String, String>>,
    pub(super) modified_ms: Option<i64>,
    /// False until a read of the folder has succeeded this daemon run.
    pub(super) known: bool,
}

#[derive(Default)]
pub(super) struct DeckFolders(Mutex<HashMap<PathBuf, Arc<Folder>>>);

#[derive(Default)]
struct Folder {
    state: Mutex<FolderState>,
    changed: Condvar,
}

#[derive(Default)]
struct FolderState {
    pending: Option<Instant>,
    refreshed: Option<Instant>,
    answers: AnswerSnapshot,
    notice: Option<String>,
    warned: bool,
}

impl FolderState {
    fn unreadable(&mut self, path: &Path, kind: ErrorKind) -> String {
        let reason = match kind {
            ErrorKind::NotFound => "folder not available: disk not connected?",
            _ => "macOS privacy: allow styrd Removable Volumes / Full Disk Access",
        };
        let notice = format!("Styrman can't read {} ({reason})", path.display());
        if !self.warned {
            tracing::warn!("{notice}");
            self.warned = true;
        }
        self.notice = Some(notice.clone());
        notice
    }
}

fn is_missing(path: &Path) -> bool {
    std::fs::metadata(path).is_err_and(|e| e.kind() == ErrorKind::NotFound)
}

fn volume_is_missing(path: &Path) -> bool {
    path.strip_prefix("/Volumes")
        .ok()
        .and_then(|relative| relative.components().next())
        .is_some_and(|volume| is_missing(&Path::new("/Volumes").join(volume.as_os_str())))
}

fn read_answers(path: &Path) -> Result<AnswerSnapshot> {
    let file = path.join("answers.jsonl");
    let text = match std::fs::read_to_string(&file) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            // A missing log in an existing folder is normal; a missing volume
            // is not an empty deck.
            std::fs::metadata(path)?;
            return Ok(AnswerSnapshot {
                known: true,
                ..Default::default()
            });
        }
        Err(e) => return Err(e.into()),
    };
    let modified_ms = std::fs::metadata(file)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|t| t.as_millis() as i64);
    Ok(AnswerSnapshot {
        labels: current_labels(&text),
        by: styr_core::deck::labels_per_annotator(&text),
        modified_ms,
        known: true,
    })
}

impl Folder {
    fn start<T: Send + 'static>(
        self: &Arc<Self>,
        state: &mut FolderState,
        path: &Path,
        refresh: bool,
        work: impl FnOnce(&Path, Instant) -> Result<(T, Option<AnswerSnapshot>)> + Send + 'static,
    ) -> Result<std::sync::mpsc::Receiver<Result<T>>> {
        let (tx, rx) = std::sync::mpsc::channel();
        let folder = self.clone();
        let path = path.to_owned();
        let began = Instant::now();
        let deadline = began + READ_TIMEOUT;
        state.pending = Some(began);
        let timeout_path = path.clone();
        let started = std::thread::Builder::new()
            .name("deck-io".into())
            .spawn(move || {
                let result = work(&path, deadline);
                // Probe only on the I/O thread, before taking the state lock.
                let notice_kind = result.as_ref().err().and_then(|error| {
                    let kind = error
                        .chain()
                        .find_map(|cause| cause.downcast_ref::<std::io::Error>())
                        .map_or(ErrorKind::Other, std::io::Error::kind);
                    if (kind == ErrorKind::NotFound && (refresh || is_missing(&path)))
                        || volume_is_missing(&path)
                    {
                        Some(ErrorKind::NotFound)
                    } else if refresh || kind == ErrorKind::PermissionDenied {
                        Some(kind)
                    } else {
                        None
                    }
                });
                let mut state = folder.state.lock().unwrap();
                if notice_kind.is_none()
                    && state.pending.is_some_and(|t| t.elapsed() >= READ_TIMEOUT)
                {
                    state.unreadable(&path, ErrorKind::TimedOut);
                }
                let result = match result {
                    Ok((value, snapshot)) => {
                        if let Some(snapshot) = snapshot {
                            state.answers = snapshot;
                            state.notice = None;
                            state.refreshed = Some(Instant::now());
                        }
                        Ok(value)
                    }
                    Err(e) => {
                        if let Some(kind) = notice_kind {
                            let notice = state.unreadable(&path, kind);
                            Err(e.context(notice))
                        } else {
                            Err(e)
                        }
                    }
                };
                if refresh {
                    state.refreshed = Some(Instant::now());
                }
                state.pending = None;
                let _ = tx.send(result);
                folder.changed.notify_all();
            });
        if let Err(e) = started {
            state.pending = None;
            return Err(e.into());
        }
        // Background refresh has no caller waiting on its deadline. Mark the
        // cache stale at the deadline without adding another blocking thread.
        if refresh && let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let folder = self.clone();
            runtime.spawn(async move {
                tokio::time::sleep_until(deadline.into()).await;
                let mut state = folder.state.lock().unwrap();
                if state.pending == Some(began) {
                    state.unreadable(&timeout_path, ErrorKind::TimedOut);
                }
            });
        }
        Ok(rx)
    }

    fn wait<'a>(
        &self,
        mut state: std::sync::MutexGuard<'a, FolderState>,
        path: &Path,
        deadline: Instant,
    ) -> std::sync::MutexGuard<'a, FolderState> {
        while let Some(started) = state.pending {
            let until = deadline.min(started + READ_TIMEOUT);
            let remaining = until.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                if started.elapsed() >= READ_TIMEOUT {
                    state.unreadable(path, ErrorKind::TimedOut);
                }
                break;
            }
            state = self.changed.wait_timeout(state, remaining).unwrap().0;
        }
        state
    }

    fn snapshot(self: &Arc<Self>, path: &Path, wait: bool) -> (AnswerSnapshot, Option<String>) {
        let mut state = self.state.lock().unwrap();
        if state.pending.is_none()
            && (wait
                || state
                    .refreshed
                    .is_none_or(|t| t.elapsed() >= REFRESH_INTERVAL))
        {
            if let Err(e) = self.start(&mut state, path, true, |path, _| {
                Ok(((), Some(read_answers(path)?)))
            }) {
                state.unreadable(path, ErrorKind::Other);
                tracing::debug!("could not start deck refresh: {e}");
            }
        }
        if wait {
            state = self.wait(state, path, Instant::now() + READ_TIMEOUT);
            if state.pending.is_some() {
                state.unreadable(path, ErrorKind::TimedOut);
            }
        } else if state.pending.is_some_and(|t| t.elapsed() >= READ_TIMEOUT) {
            state.unreadable(path, ErrorKind::TimedOut);
        }
        let notice = match &state.notice {
            None if !state.answers.known => Some("Counting answers…".to_owned()),
            n => n.clone(),
        };
        (state.answers.clone(), notice)
    }

    fn run<T: Send + 'static>(
        self: &Arc<Self>,
        path: &Path,
        work: impl FnOnce(&Path, Instant) -> Result<(T, Option<AnswerSnapshot>)> + Send + 'static,
    ) -> Result<T> {
        let deadline = Instant::now() + READ_TIMEOUT;
        let mut state = self.wait(self.state.lock().unwrap(), path, deadline);
        if state.pending.is_some() {
            bail!("{}", state.unreadable(path, ErrorKind::TimedOut));
        }
        anyhow::ensure!(Instant::now() < deadline, "deck folder is busy");
        let rx = self.start(&mut state, path, false, move |path, _| work(path, deadline))?;
        drop(state);
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(result) => result,
            Err(_) => bail!(
                "{}",
                self.state
                    .lock()
                    .unwrap()
                    .unreadable(path, ErrorKind::TimedOut)
            ),
        }
    }
}

impl DeckFolders {
    fn folder(&self, path: &Path) -> Arc<Folder> {
        self.0
            .lock()
            .unwrap()
            .entry(path.to_owned())
            .or_default()
            .clone()
    }

    pub(super) fn snapshot(&self, path: &Path, wait: bool) -> (AnswerSnapshot, Option<String>) {
        self.folder(path).snapshot(path, wait)
    }

    /// Start the first read of every never-refreshed folder, then wait for them
    /// together under one shared deadline (never per folder).
    pub(super) fn warm(&self, paths: &[PathBuf]) {
        let folders: Vec<_> = paths.iter().map(|p| (p, self.folder(p))).collect();
        let fresh = |f: &Folder| f.state.lock().unwrap().refreshed.is_none();
        for (p, f) in &folders {
            if fresh(f) {
                f.snapshot(p, false);
            }
        }
        let deadline = Instant::now() + WARM_TIMEOUT;
        for (p, f) in &folders {
            let state = f.state.lock().unwrap();
            if state.refreshed.is_none() {
                drop(f.wait(state, p, deadline));
            }
        }
    }

    pub(super) fn run<T: Send + 'static>(
        &self,
        path: &Path,
        work: impl FnOnce(&Path, Instant) -> Result<(T, Option<AnswerSnapshot>)> + Send + 'static,
    ) -> Result<T> {
        self.folder(path).run(path, work)
    }
}

impl Record {
    fn answers(&self, mut snapshot: AnswerSnapshot) -> HashMap<String, String> {
        // Only this deck's items, with its labels, count.
        snapshot
            .labels
            .retain(|id, l| self.labels.accepts(l) && self.items.iter().any(|i| &i.id == id));
        snapshot.labels
    }
}

/// An answer log stops growing here (a leaked link answering in a loop).
const MAX_ANSWERS_BYTES: u64 = 64 * 1024 * 1024;

/// `styr config my-name`: the owner's own name, for decks with reviewers.
const MY_NAME_KEY: &str = "my_name";

/// Whose answers the app gives on a deck with reviewers: the linked person (team
/// mode) or the owner's name (`styr config my-name`, personal mode), when that name
/// is on the deck's reviewer list. Their app answers then go under the same `by`
/// as their link answers ("Christoffer (link)"), so both count as one reviewer and
/// the app shows only their own labels. `None`: the app's usual name.
pub(super) fn app_reviewer_by(
    store: &crate::store::Store,
    reviewers: &[String],
    person: Option<&crate::policy::Person>,
) -> Option<String> {
    if reviewers.is_empty() {
        return None;
    }
    let name = match person {
        Some(p) => p.name.clone(),
        None => store.meta(MY_NAME_KEY).ok().flatten()?,
    };
    reviewers
        .iter()
        .find(|r| r.to_lowercase() == name.trim().to_lowercase())
        .map(|r| styr_core::deck::link_by(r))
}

impl Daemon {
    pub fn my_name(&self) -> Result<Option<String>> {
        self.lock().store.meta(MY_NAME_KEY)
    }

    /// A name (1–40 characters), or `"off"` to clear it.
    pub fn set_my_name(&self, name: &str) -> Result<()> {
        let mut g = self.lock();
        if matches!(name.trim(), "off" | "") {
            return g.store.delete_meta(MY_NAME_KEY);
        }
        let name = styr_core::deck::annotator_name(name)
            .ok_or_else(|| anyhow::anyhow!("a name is 1–40 characters"))?;
        g.store.set_meta(MY_NAME_KEY, &name)
    }

    /// The app's `by` for deck `id`: see [`app_reviewer_by`].
    pub(crate) fn app_deck_by(
        &self,
        id: &str,
        person: Option<&crate::policy::Person>,
    ) -> Option<String> {
        let r = self.deck_record(id).ok()?;
        let g = self.lock();
        let claimer = person.and_then(|actor| {
            let grant = Self::deck_coverage(&g, id).ok()??;
            if grant.cover_id != actor.id {
                return None;
            }
            g.store.person(&grant.claimer_id).ok().flatten()
        });
        app_reviewer_by(&g.store, &r.reviewers, claimer.as_ref().or(person))
    }

    pub(crate) fn answer_phone_deck(
        &self,
        id: &str,
        answer: &styr_core::deck::DeckAnswer,
        device: &str,
    ) -> Result<DeckProgress, super::team::TeamError> {
        use super::team::{TeamError, denied};
        use axum::http::StatusCode;
        let _operation = self.tasks.operation.lock().unwrap();
        let r = self
            .deck_record(id)
            .map_err(|error| TeamError(StatusCode::BAD_REQUEST, format!("{error:#}")))?;
        let (reviewer, name, audit) = {
            let g = self.lock();
            let (actor, _) =
                Self::check_phone_targets_in(&g, device, [(crate::api::Need::Read, None)], "")
                    .map_err(|(_, _, error)| denied(&error.to_string()))?;
            if r.human_task
                && actor
                    .as_ref()
                    .is_some_and(|p| p.role < crate::policy::Role::Member)
            {
                return Err(denied("viewers cannot answer"));
            }
            let grant = Self::deck_coverage(&g, id)?;
            let (claimer, audit) =
                Self::covered_task_answer(&g.store, actor.as_ref(), grant.as_ref(), id, device)
                    .map_err(|error| denied(&error.to_string()))?;
            let reviewer =
                app_reviewer_by(&g.store, &r.reviewers, claimer.as_ref().or(actor.as_ref()));
            (reviewer, actor.map(|person| person.name), audit)
        };
        let by = reviewer
            .clone()
            .or(name)
            .unwrap_or_else(|| self.deck_device_name(device));
        let mut progress = self
            .answer_deck_locked(id, &answer.id, &answer.label, &by)
            .map_err(|error| TeamError(StatusCode::BAD_REQUEST, format!("{error:#}")))?;
        if let Some(audit) = audit {
            self.audit(audit);
        }
        if reviewer.is_some()
            && let Ok(mine) = self.deck_labels_by(id, &by)
        {
            progress.answered = mine.len();
        }
        self.tasks_queue_changed();
        Ok(progress)
    }

    fn deck_coverage(g: &super::Inner, id: &str) -> Result<Option<styr_core::team::ClaimCoverage>> {
        use styr_core::team::ClaimKind;
        if g.store.team_mode()? != crate::policy::Mode::Team {
            return Ok(None);
        }
        let Some(claim) = g.store.get_claim(ClaimKind::Deck, id)? else {
            return Ok(None);
        };
        let Some(grant) = g.store.claim_coverage(&claim.claimed_by, now_ms())? else {
            return Ok(None);
        };
        Ok(Self::coverage_people(&g.store, &grant)?.map(|_| grant))
    }

    /// [`Daemon::deck_detail`], with only `by`'s own labels when given.
    pub fn deck_detail_for(&self, id: &str, by: Option<&str>) -> Result<DeckDetail> {
        let mut d = self.deck_detail(id)?;
        if let Some(by) = by {
            let mine = self.deck_labels_by(id, by)?;
            for item in &mut d.items {
                item.label = mine.get(&item.id).cloned();
            }
        }
        Ok(d)
    }
}

/// The answered count a deck's state and progress go by. Without reviewers: cards
/// with anyone's answer (`any`). With reviewers: the listed reviewers' answered
/// cards on average, rounded down, so it reaches the total, and the deck counts as
/// done, only once every listed reviewer has labelled every card. Others who add
/// their own name don't move it.
pub(super) fn answered_count<'a>(
    reviewers: &[String],
    labels: &DeckLabels,
    ids: impl Iterator<Item = &'a str>,
    snapshot: &AnswerSnapshot,
    any: usize,
) -> usize {
    let ids: std::collections::HashSet<&str> = ids.collect();
    if reviewers.is_empty() {
        // A card counts while anyone still has a label on it: one person's
        // undo doesn't reopen a card someone else answered.
        if snapshot.by.is_empty() {
            return any;
        }
        let answered: std::collections::HashSet<&str> = snapshot
            .by
            .values()
            .flat_map(|mine| mine.iter())
            .filter(|(id, l)| ids.contains(id.as_str()) && labels.accepts(l))
            .map(|(id, _)| id.as_str())
            .collect();
        return answered.len().max(any);
    }
    let sum: usize = reviewers
        .iter()
        .map(|name| {
            snapshot
                .by
                .get(&styr_core::deck::link_by(name))
                .map(|mine| {
                    mine.iter()
                        .filter(|(id, l)| ids.contains(id.as_str()) && labels.accepts(l))
                        .count()
                })
                .unwrap_or(0)
        })
        .sum();
    sum / reviewers.len()
}

impl Record {
    /// See [`answered_count`].
    pub(super) fn count(&self, snapshot: &AnswerSnapshot) -> usize {
        let any = snapshot
            .labels
            .iter()
            .filter(|(id, l)| self.labels.accepts(l) && self.items.iter().any(|i| &i.id == *id))
            .count();
        answered_count(
            &self.reviewers,
            &self.labels,
            self.items.iter().map(|i| i.id.as_str()),
            snapshot,
            any,
        )
    }
}

impl<T> Record<T> {
    pub(super) fn is_human_task(&self) -> bool {
        self.task.is_some() || self.human_task
    }
    pub(super) fn expiry_ms(&self) -> i64 {
        self.task
            .as_ref()
            .and_then(|task| task.due_ms)
            .unwrap_or(self.created_ms)
            .max(self.created_ms)
            .saturating_add(7 * 86400_000)
    }

    pub(super) fn progress(&self, answered: usize) -> DeckProgress {
        let total = self.items.len();
        let state = if let Some(state) = self.closed_state {
            state
        } else if self.cancelled {
            DeckState::Cancelled
        } else if answered >= total || self.notified {
            DeckState::Done
        } else if self.is_human_task() && now_ms() >= self.expiry_ms() {
            DeckState::Expired
        } else {
            DeckState::Open
        };
        DeckProgress {
            answered,
            total,
            state,
        }
    }
}

impl Record {
    fn summary(&self, answered: usize, notice: Option<String>) -> DeckSummary {
        let p = self.progress(answered);
        DeckSummary {
            id: self.id.clone(),
            title: self.title.clone(),
            source: self.source.clone(),
            folder: self.folder.display().to_string(),
            state: if p.state == DeckState::Expired {
                DeckState::Cancelled
            } else {
                p.state
            },
            answered: p.answered,
            total: p.total,
            created_ms: self.created_ms,
            labels: self.labels.clone(),
            notice,
            reviewers: self.reviewers.clone(),
            annotators: vec![],
            pending: None,
        }
    }
}

impl Daemon {
    /// The paired device's name, for `by` in answers.
    pub fn deck_device_name(&self, device: &str) -> String {
        self.lock()
            .store
            .device(device)
            .ok()
            .flatten()
            .map(|d| d.name)
            .unwrap_or_else(|| "a phone".into())
    }

    pub(super) fn decks_dir(&self) -> Result<PathBuf> {
        let dir = self
            .data_dir_path()
            .context("the daemon has no data folder yet")?
            .join("decks");
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    pub(super) fn record<T: serde::de::DeserializeOwned>(&self, id: &str) -> Result<Record<T>> {
        if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric()) {
            bail!("no deck {id}");
        }
        let raw = std::fs::read(self.decks_dir()?.join(format!("{id}.json")))
            .with_context(|| format!("no deck {id}"))?;
        Ok(serde_json::from_slice(&raw)?)
    }

    pub(super) fn deck_record(&self, id: &str) -> Result<Record> {
        let r: Record = self.record(id)?;
        anyhow::ensure!(r.task.is_none(), "no legacy deck");
        Ok(r)
    }

    pub(super) fn save_deck<T: Serialize>(&self, r: &Record<T>) -> Result<()> {
        let dir = self.decks_dir()?;
        let tmp = dir.join(format!("{}.json.tmp", r.id));
        std::fs::write(&tmp, serde_json::to_vec_pretty(r)?)?;
        std::fs::rename(tmp, dir.join(format!("{}.json", r.id)))?;
        Ok(())
    }

    /// Open a deck for `folder` (`styr deck`).
    pub fn create_deck(&self, folder: &Path, labels: DeckLabels) -> Result<DeckSummary> {
        self.create_deck_record(folder, labels, false, None)
    }

    pub(super) fn create_deck_record(
        &self,
        folder: &Path,
        labels: DeckLabels,
        human_task: bool,
        poster_session: Option<styr_core::ids::SessionId>,
    ) -> Result<DeckSummary> {
        let folder = std::path::absolute(folder)?;
        let (folder, items, meta) = self.deck_folders.run(&folder, |path, _| {
            let folder = path
                .canonicalize()
                .with_context(|| format!("{} isn't there", path.display()))?;
            let (items, meta) = read_folder(&folder)?;
            Ok(((folder, items, meta), None))
        })?;
        let name = folder
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let reviewers =
            styr_core::deck::clean_reviewers(&meta.reviewers).map_err(|e| anyhow::anyhow!(e))?;
        let r = Record {
            reviewers,
            id: styr_core::ids::RequestId::generate().to_string(),
            title: meta.title.filter(|t| !t.trim().is_empty()).unwrap_or(name),
            source: meta
                .source
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "Styrman".into()),
            folder,
            labels,
            created_ms: now_ms(),
            cancelled: false,
            items,
            task: None,
            posting: None,
            notified: false,
            notify_failed: false,
            notify_attempts: 0,
            due_soon_sent: false,
            overdue_sent: false,
            human_task,
            poster: None,
            sender: None,
            poster_session,
            closed_ms: None,
            closed_state: None,
        };
        self.save_deck(&r)?;
        tracing::info!(deck = %r.id, items = r.items.len(), "deck opened");
        Ok(self.cached_deck_summary(&r, true))
    }

    pub(crate) fn deck_is_human_task(&self, id: &str) -> Result<bool> {
        Ok(self.deck_record(id)?.human_task)
    }

    /// The summary plus each annotator's progress and, with reviewers, who
    /// hasn't finished (`styr deck status`). Reads the whole answer log.
    pub fn deck_status(&self, id: &str) -> Result<DeckSummary> {
        let r = self.deck_record(id)?;
        let mut summary = self.cached_deck_summary(&r, true);
        let per = self.deck_folders.run(&r.folder, |path, _deadline| {
            let text = match std::fs::read_to_string(path.join("answers.jsonl")) {
                Ok(text) => text,
                Err(e) if e.kind() == ErrorKind::NotFound => String::new(),
                Err(e) => return Err(e.into()),
            };
            Ok((styr_core::deck::labels_per_annotator(&text), None))
        })?;
        let total = r.items.len();
        summary.annotators = per
            .into_iter()
            .map(|(by, labels)| {
                let answered = labels
                    .iter()
                    .filter(|(id, l)| r.labels.accepts(l) && r.items.iter().any(|i| &i.id == *id))
                    .count();
                styr_core::deck::DeckAnnotator {
                    by,
                    answered,
                    total,
                    done: answered >= total,
                }
            })
            .filter(|a| a.answered > 0)
            .collect();
        if !r.reviewers.is_empty() {
            summary.pending = Some(
                r.reviewers
                    .iter()
                    .filter(|name| {
                        let by = styr_core::deck::link_by(name);
                        !summary.annotators.iter().any(|a| a.by == by && a.done)
                    })
                    .cloned()
                    .collect(),
            );
        }
        Ok(summary)
    }

    pub fn deck_summary(&self, id: &str) -> Result<DeckSummary> {
        Ok(self.cached_deck_summary(&self.deck_record(id)?, true))
    }

    fn cached_deck_summary(&self, r: &Record, wait: bool) -> DeckSummary {
        let (snapshot, notice) = self.deck_folders.snapshot(&r.folder, wait);
        r.summary(r.count(&snapshot), notice)
    }

    /// A deck's source, from its record only (no folder read).
    pub(super) fn deck_source(&self, id: &str) -> Result<String> {
        Ok(self.deck_record(id)?.source)
    }

    /// The decks from `sources` (not tasks), for team pages: each summary, and
    /// `name`'s own answered count (a listed reviewer's spelling on that deck),
    /// or `None` while its folder can't be read. Records are picked by source
    /// before any folder is touched, and answers come from the folder cache
    /// (refreshed in the background), so a slow disk never stalls the page.
    pub(crate) fn source_decks(
        &self,
        sources: &[&str],
        name: Option<&str>,
    ) -> Result<Vec<(DeckSummary, Option<usize>)>> {
        let mut records = vec![];
        for e in std::fs::read_dir(self.decks_dir()?)?.flatten() {
            let p = e.path();
            if p.extension().is_some_and(|x| x == "json")
                && let Ok(raw) = std::fs::read(&p)
                && let Ok(r) = serde_json::from_slice::<Record>(&raw)
                && r.task.is_none()
                && sources.contains(&r.source.as_str())
            {
                records.push(r);
            }
        }
        self.deck_folders
            .warm(&records.iter().map(|r| r.folder.clone()).collect::<Vec<_>>());
        Ok(records
            .iter()
            .map(|r| {
                let (snapshot, notice) = self.deck_folders.snapshot(&r.folder, false);
                let mine = name.map(|n| {
                    let n = r
                        .reviewers
                        .iter()
                        .find(|x| x.to_lowercase() == n.to_lowercase())
                        .map_or(n, String::as_str);
                    snapshot
                        .by
                        .get(&styr_core::deck::link_by(n))
                        .map_or(0, |m| {
                            m.iter()
                                .filter(|(id, l)| {
                                    r.labels.accepts(l) && r.items.iter().any(|i| &i.id == *id)
                                })
                                .count()
                        })
                });
                let unreadable = !snapshot.known;
                let summary = r.summary(r.count(&snapshot), notice);
                (summary, if unreadable { None } else { mine.or(Some(0)) })
            })
            .collect())
    }

    /// Open decks first (oldest first: the one waiting longest), then the latest 20 others.
    pub fn list_decks(&self) -> Result<Vec<DeckSummary>> {
        let mut records = vec![];
        for e in std::fs::read_dir(self.decks_dir()?)?.flatten() {
            let p = e.path();
            if p.extension().is_some_and(|x| x == "json")
                && let Ok(raw) = std::fs::read(&p)
                && let Ok(r) = serde_json::from_slice::<Record>(&raw)
                && r.task.is_none()
            {
                records.push(r);
            }
        }
        self.deck_folders
            .warm(&records.iter().map(|r| r.folder.clone()).collect::<Vec<_>>());
        let all: Vec<_> = records
            .iter()
            .map(|r| self.cached_deck_summary(r, false))
            .collect();
        let (mut open, mut rest): (Vec<_>, Vec<_>) =
            all.into_iter().partition(|d| d.state == DeckState::Open);
        open.sort_by_key(|d| d.created_ms);
        rest.sort_by_key(|d| std::cmp::Reverse(d.created_ms));
        rest.truncate(20);
        open.extend(rest);
        Ok(open)
    }

    /// Start every known deck folder's first read in the background (no waiting).
    pub fn prime_deck_folders(&self) {
        let Ok(dir) = self.decks_dir() else { return };
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let p = e.path();
            if p.extension().is_some_and(|x| x == "json")
                && let Ok(raw) = std::fs::read(&p)
                && let Ok(r) = serde_json::from_slice::<Record>(&raw)
                && r.task.is_none()
            {
                self.deck_folders.snapshot(&r.folder, false);
            }
        }
    }

    pub fn deck_detail(&self, id: &str) -> Result<DeckDetail> {
        let r = self.deck_record(id)?;
        let (snapshot, notice) = self.deck_folders.snapshot(&r.folder, true);
        let count = r.count(&snapshot);
        let answers = r.answers(snapshot);
        let items = r
            .items
            .iter()
            .enumerate()
            .map(|(n, it)| DeckItem {
                n,
                id: it.id.clone(),
                caption: caption(it),
                has_context: it.context.is_some(),
                label: answers.get(&it.id).cloned(),
            })
            .collect();
        Ok(DeckDetail {
            summary: r.summary(count, notice),
            items,
        })
    }

    /// One annotator's current labels (lines whose `by` matches), for this
    /// deck's items and labels only. Read through the folder's worker, so a
    /// slow or unplugged disk times out instead of blocking.
    pub(crate) fn deck_labels_by(&self, id: &str, by: &str) -> Result<HashMap<String, String>> {
        let r = self.deck_record(id)?;
        let by = by.to_owned();
        let labels = self.deck_folders.run(&r.folder, move |path, _deadline| {
            let text = match std::fs::read_to_string(path.join("answers.jsonl")) {
                Ok(text) => text,
                Err(e) if e.kind() == ErrorKind::NotFound => String::new(),
                Err(e) => return Err(e.into()),
            };
            Ok((styr_core::deck::labels_by(&text, &by), None))
        })?;
        Ok(labels
            .into_iter()
            .filter(|(id, l)| r.labels.accepts(l) && r.items.iter().any(|i| &i.id == id))
            .collect())
    }

    /// One swipe (or `unset` to undo), appended to the folder's `answers.jsonl`.
    pub fn answer_deck(&self, id: &str, item: &str, label: &str, by: &str) -> Result<DeckProgress> {
        let _operation = self.tasks.operation.lock().unwrap();
        self.answer_deck_locked(id, item, label, by)
    }

    /// Caller holds the task operation lock.
    pub(super) fn answer_deck_locked(
        &self,
        id: &str,
        item: &str,
        label: &str,
        by: &str,
    ) -> Result<DeckProgress> {
        let mut r = self.deck_record(id)?;
        if r.cancelled {
            bail!("this deck was cancelled");
        }
        if r.human_task && self.cached_deck_summary(&r, true).state != DeckState::Open {
            bail!("task is already closed");
        }
        if !r.items.iter().any(|i| i.id == item) {
            bail!("no item {item} in this deck");
        }
        if !r.labels.accepts(label) {
            bail!("\"{label}\" isn't one of this deck's labels");
        }
        let line = AnswerLine {
            id: item.to_string(),
            label: label.to_string(),
            at: rfc3339_ms(now_ms()),
            by: by.to_string(),
        };
        let snapshot = self.append_deck_answer(&r.folder, line)?;
        let progress = r.progress(r.count(&snapshot));
        if r.human_task && progress.state == DeckState::Done {
            r.closed_state = Some(DeckState::Done);
            r.closed_ms = Some(now_ms());
            self.save_deck(&r)?;
        }
        Ok(progress)
    }

    /// The `n`th item's image (or its context image), with its type.
    pub fn deck_image(&self, id: &str, n: usize, context: bool) -> Result<(Vec<u8>, &'static str)> {
        let r = self.deck_record(id)?;
        let it = r.items.get(n).context("no such item")?;
        let name = if context {
            it.context
                .as_deref()
                .context("this item has no context image")?
        } else {
            &it.image
        };
        let name = name.to_owned();
        self.deck_folders.run(&r.folder, move |folder, _| {
            let path = image_path(folder, &name)?;
            let mime = mime(&path).unwrap_or("application/octet-stream");
            Ok(((std::fs::read(path)?, mime), None))
        })
    }

    pub(super) fn append_deck_answer(
        &self,
        folder: &Path,
        line: AnswerLine,
    ) -> Result<AnswerSnapshot> {
        self.deck_folders.run(folder, move |folder, deadline| {
            // Read before writing, so an inaccessible log does not overwrite a
            // cached answer. The same folder slot serializes refresh and append.
            let mut snapshot = read_answers(folder)?;
            // The same answer again (or undoing nothing) changes nothing: don't
            // let a repeated request grow the log.
            let current = snapshot.by.get(&line.by).and_then(|m| m.get(&line.id));
            let unchanged = if line.label == styr_core::deck::UNSET {
                current.is_none()
            } else {
                current == Some(&line.label)
            };
            if unchanged {
                return Ok((snapshot.clone(), Some(snapshot)));
            }
            let size = std::fs::metadata(folder.join("answers.jsonl")).map_or(0, |m| m.len());
            anyhow::ensure!(size < MAX_ANSWERS_BYTES, "this deck's answer log is full");
            append_answer_file(folder, &line, Some(deadline))?;
            let mine = snapshot.by.entry(line.by.clone()).or_default();
            if line.label == styr_core::deck::UNSET {
                mine.remove(&line.id);
                snapshot.labels.remove(&line.id);
            } else {
                mine.insert(line.id.clone(), line.label.clone());
                snapshot.labels.insert(line.id, line.label);
            }
            snapshot.modified_ms = Some(now_ms());
            Ok((snapshot.clone(), Some(snapshot)))
        })
    }

    pub fn cancel_deck(&self, id: &str) -> Result<DeckSummary> {
        let _operation = self.tasks.operation.lock().unwrap();
        self.cancel_deck_record(id)
    }

    pub(super) fn cancel_deck_record(&self, id: &str) -> Result<DeckSummary> {
        let mut r = self.deck_record(id)?;
        if r.human_task {
            anyhow::ensure!(
                self.cached_deck_summary(&r, true).state == DeckState::Open,
                "task is already closed"
            );
            r.closed_ms = Some(now_ms());
            r.closed_state = Some(DeckState::Cancelled);
        }
        r.cancelled = true;
        self.save_deck(&r)?;
        tracing::info!(deck = %r.id, "deck cancelled");
        Ok(self.cached_deck_summary(&r, false))
    }
}

pub(super) fn append_answer(folder: &Path, line: &impl Serialize) -> Result<()> {
    let _one = APPEND.lock().unwrap_or_else(|p| p.into_inner());
    append_answer_file(folder, line, None)
}

fn append_answer_file(
    folder: &Path,
    line: &impl Serialize,
    deadline: Option<Instant>,
) -> Result<()> {
    let check_deadline = || -> Result<()> {
        anyhow::ensure!(
            deadline.is_none_or(|t| Instant::now() < t),
            "deck write timed out"
        );
        Ok(())
    };
    check_deadline()?;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(folder.join("answers.jsonl"))
        .context("couldn't write answers.jsonl")?;
    let mut bytes = Vec::new();
    if f.metadata()?.len() > 0 {
        f.seek(SeekFrom::End(-1))?;
        let mut last = [0];
        f.read_exact(&mut last)?;
        if last[0] != b'\n' {
            bytes.push(b'\n');
        }
    }
    serde_json::to_writer(&mut bytes, line)?;
    bytes.push(b'\n');
    check_deadline()?;
    f.write_all(&bytes)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_deck_folder_reports_disk_not_connected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing");
        let (answers, notice) = DeckFolders::default().snapshot(&path, true);

        assert!(!answers.known);
        assert_eq!(
            notice.unwrap(),
            format!(
                "Styrman can't read {} (folder not available: disk not connected?)",
                path.display()
            )
        );
    }

    #[test]
    fn permission_denied_reports_privacy_settings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let mut state = FolderState::default();

        assert_eq!(
            state.unreadable(path, ErrorKind::PermissionDenied),
            format!(
                "Styrman can't read {} (macOS privacy: allow styrd Removable Volumes / Full Disk Access)",
                path.display()
            )
        );
    }

    fn png() -> Vec<u8> {
        // The 8-byte PNG signature is enough: the daemon serves bytes, it doesn't decode.
        b"\x89PNG\r\n\x1a\n0000".to_vec()
    }

    fn setup() -> (tempfile::TempDir, std::sync::Arc<Daemon>, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let d = Daemon::open(crate::store::Store::open_in_memory().unwrap(), vec![]).unwrap();
        let data = dir.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        d.reload_push(Some(&data)).unwrap();
        let folder = dir.path().join("batch-12");
        std::fs::create_dir_all(&folder).unwrap();
        for f in ["0001.png", "0001_ctx.png", "0002.png", "0003.png"] {
            std::fs::write(folder.join(f), png()).unwrap();
        }
        std::fs::write(
            folder.join("items.json"),
            r#"[{"id":"s1","image":"0001.png","context":"0001_ctx.png","channel":"At488","sample":"Biochain D"},
                {"id":"s2","image":"0002.png"},{"id":"s3","image":"0003.png"}]"#,
        )
        .unwrap();
        std::fs::write(folder.join("deck.json"), r#"{"source":"Pictor"}"#).unwrap();
        (dir, d, folder)
    }

    #[test]
    fn a_deck_opens_counts_answers_and_finishes() {
        let (_dir, d, folder) = setup();
        let labels = DeckLabels::parse("right=real,left=false,up=skip").unwrap();
        let s = d.create_deck(&folder, labels).unwrap();
        assert_eq!(
            (s.title.as_str(), s.source.as_str(), s.total, s.state),
            ("batch-12", "Pictor", 3, DeckState::Open)
        );

        let detail = d.deck_detail(&s.id).unwrap();
        assert_eq!(detail.items[0].caption, "At488 · Biochain D");
        assert!(detail.items[0].has_context && !detail.items[1].has_context);

        assert_eq!(
            d.answer_deck(&s.id, "s1", "real", "phone")
                .unwrap()
                .answered,
            1
        );
        assert_eq!(
            d.answer_deck(&s.id, "s1", "unset", "phone")
                .unwrap()
                .answered,
            0,
            "undo"
        );
        assert!(d.answer_deck(&s.id, "s1", "maybe", "phone").is_err());
        assert!(d.answer_deck(&s.id, "nope", "real", "phone").is_err());
        d.answer_deck(&s.id, "s1", "false", "phone").unwrap();
        d.answer_deck(&s.id, "s2", "skip", "phone").unwrap();
        let p = d.answer_deck(&s.id, "s3", "real", "phone").unwrap();
        assert_eq!((p.answered, p.state), (3, DeckState::Done));

        let log = std::fs::read_to_string(folder.join("answers.jsonl")).unwrap();
        let first: AnswerLine = serde_json::from_str(log.lines().next().unwrap()).unwrap();
        assert_eq!(
            (first.id.as_str(), first.label.as_str(), first.by.as_str()),
            ("s1", "real", "phone")
        );
        assert!(first.at.ends_with('Z'));
        assert_eq!(log.lines().count(), 5);

        assert_eq!(
            d.deck_detail(&s.id).unwrap().items[0].label.as_deref(),
            Some("false")
        );
        assert_eq!(d.deck_image(&s.id, 0, true).unwrap().1, "image/png");
        assert!(d.deck_image(&s.id, 1, true).is_err());
        assert!(d.deck_image(&s.id, 9, false).is_err());
    }

    #[test]
    fn only_open_decks_can_be_claimed() {
        use crate::policy::{Mode, Role};
        use axum::http::StatusCode;
        use styr_core::team::{ClaimItemRequest, ClaimKind};

        let (_dir, d, folder) = setup();
        {
            let mut inner = d.lock();
            inner.store.set_team_mode(Mode::Team).unwrap();
            inner
                .store
                .add_person("p1", "Pat", Role::Member, 0)
                .unwrap();
            inner
                .store
                .insert_paired_device("phone", "Pat's phone", &[], 0, Some("p1"))
                .unwrap();
        }
        let claim = |id: &str| {
            d.claim_item(
                "phone",
                ClaimItemRequest {
                    item_kind: ClaimKind::Deck,
                    item_id: id.into(),
                },
            )
        };
        let labels = DeckLabels::parse("right=real,left=false").unwrap();
        let deck = d.create_deck(&folder, labels).unwrap();

        assert_eq!(claim("missing").unwrap_err().0, StatusCode::NOT_FOUND);
        assert_eq!(claim(&deck.id).unwrap().claimed_by, "p1");

        for item in ["s1", "s2", "s3"] {
            d.answer_deck(&deck.id, item, "real", "Pat").unwrap();
        }
        assert_eq!(claim(&deck.id).unwrap_err().0, StatusCode::NOT_FOUND);

        d.answer_deck(&deck.id, "s3", "unset", "Pat").unwrap();
        assert!(claim(&deck.id).is_ok());

        d.cancel_deck(&deck.id).unwrap();
        assert_eq!(claim(&deck.id).unwrap_err().0, StatusCode::NOT_FOUND);
    }

    #[test]
    fn decks_list_open_first_and_cancel() {
        let (_dir, d, folder) = setup();
        let labels = DeckLabels::parse("right=real,left=false").unwrap();
        let a = d.create_deck(&folder, labels.clone()).unwrap();
        let b = d.create_deck(&folder, labels).unwrap();
        d.cancel_deck(&a.id).unwrap();
        let list = d.list_decks().unwrap();
        assert_eq!(list[0].id, b.id);
        assert_eq!(list[1].state, DeckState::Cancelled);
        assert!(d.answer_deck(&a.id, "s1", "real", "x").is_err());
        assert!(d.deck_summary("../etc").is_err());
    }

    #[test]
    fn blocked_folder_reads_keep_cached_answers_and_one_pending_worker() {
        use std::sync::mpsc;
        let (_dir, d, folder) = setup();
        let labels = DeckLabels::parse("right=real,left=false").unwrap();
        let deck = d.create_deck(&folder, labels.clone()).unwrap();
        let second = d.create_deck(&folder, labels).unwrap();
        d.answer_deck(&deck.id, "s1", "real", "phone").unwrap();

        // Simulate an OS read that cannot be cancelled. Both decks share the
        // same folder slot; the test releases it even if an assertion fails.
        let folder = folder.canonicalize().unwrap();
        let slot = d.deck_folders.folder(&folder);
        let (release, blocked) = mpsc::channel();
        let rx = slot
            .start(
                &mut slot.state.lock().unwrap(),
                &folder,
                true,
                move |_, _| {
                    let _ = blocked.recv();
                    Err::<((), Option<AnswerSnapshot>), _>(
                        std::io::Error::from(std::io::ErrorKind::PermissionDenied).into(),
                    )
                },
            )
            .unwrap();
        let pending = slot.state.lock().unwrap().pending;
        let started = Instant::now();
        for _ in 0..10 {
            let list = d.list_decks().unwrap();
            assert_eq!(list.len(), 2);
            assert!(list.iter().all(|d| d.answered == 1));
        }
        assert!(started.elapsed() < Duration::from_secs(1));
        let detail = d.deck_detail(&deck.id).unwrap();
        assert!(started.elapsed() < Duration::from_secs(3));
        assert_eq!(detail.summary.answered, 1);
        assert_eq!(detail.items[0].label.as_deref(), Some("real"));
        assert!(
            detail
                .summary
                .notice
                .as_deref()
                .unwrap()
                .contains("Removable Volumes")
        );
        let again = Instant::now();
        assert_eq!(
            d.deck_detail(&second.id).unwrap().summary.notice,
            detail.summary.notice
        );
        assert!(again.elapsed() < Duration::from_secs(1));
        assert_eq!(slot.state.lock().unwrap().pending, pending);
        assert!(d.list_decks().unwrap().iter().all(|d| d.notice.is_some()));

        release.send(()).unwrap();
        assert!(rx.recv_timeout(Duration::from_secs(1)).unwrap().is_err());
        assert!(slot.state.lock().unwrap().warned);
        // The source file remains authoritative, and access recovery clears
        // the notice (including when the app changes answers outside styrd).
        std::fs::write(folder.join("answers.jsonl"), "").unwrap();
        let recovered = d.deck_detail(&second.id).unwrap();
        assert_eq!(recovered.summary.answered, 0);
        assert!(recovered.summary.notice.is_none());
    }

    #[test]
    fn first_list_after_restart_counts_real_answers() {
        let (_dir, d, folder) = setup();
        let labels = DeckLabels::parse("right=real,left=false").unwrap();
        let deck = d.create_deck(&folder, labels).unwrap();
        d.answer_deck(&deck.id, "s1", "real", "phone").unwrap();
        d.deck_folders.0.lock().unwrap().clear(); // restart
        let list = d.list_decks().unwrap();
        assert_eq!(list[0].answered, 1);
        assert!(list[0].notice.is_none());
    }

    #[test]
    fn first_list_after_restart_with_blocked_read_has_notice_and_same_state() {
        use std::sync::mpsc;
        let (_dir, d, folder) = setup();
        let labels = DeckLabels::parse("right=real,left=false").unwrap();
        let deck = d.create_deck(&folder, labels).unwrap();
        d.deck_folders.0.lock().unwrap().clear(); // restart
        let folder = folder.canonicalize().unwrap();
        let slot = d.deck_folders.folder(&folder);
        let (release, blocked) = mpsc::channel();
        let rx = slot
            .start(
                &mut slot.state.lock().unwrap(),
                &folder,
                true,
                move |_, _| {
                    let _ = blocked.recv();
                    Ok(((), Some(AnswerSnapshot::default())))
                },
            )
            .unwrap();
        let began = Instant::now();
        let list = d.list_decks().unwrap();
        assert!(began.elapsed() < Duration::from_millis(1500));
        assert_eq!(list[0].state, deck.state);
        assert_eq!(list[0].notice.as_deref(), Some("Counting answers…"));
        release.send(()).unwrap();
        let _ = rx.recv_timeout(Duration::from_secs(1));
    }

    #[test]
    fn permission_denied_preserves_cached_labels() {
        let (_dir, d, folder) = setup();
        let deck = d
            .create_deck(&folder, DeckLabels::parse("right=real,left=false").unwrap())
            .unwrap();
        d.answer_deck(&deck.id, "s1", "real", "phone").unwrap();
        let folder = folder.canonicalize().unwrap();
        let slot = d.deck_folders.folder(&folder);
        let rx = slot
            .start(&mut slot.state.lock().unwrap(), &folder, true, |_, _| {
                Err::<((), Option<AnswerSnapshot>), _>(
                    std::io::Error::from(std::io::ErrorKind::PermissionDenied).into(),
                )
            })
            .unwrap();
        assert!(rx.recv_timeout(Duration::from_secs(1)).unwrap().is_err());
        let list = d.list_decks().unwrap();
        assert_eq!(list[0].answered, 1);
        let notice = list[0].notice.as_deref().unwrap();
        assert!(notice.contains(folder.to_str().unwrap()));
        assert!(notice.contains("Full Disk Access"));
    }

    #[test]
    fn lists_refresh_external_changes_in_background() {
        let (_dir, d, folder) = setup();
        let deck = d
            .create_deck(&folder, DeckLabels::parse("right=real,left=false").unwrap())
            .unwrap();
        std::fs::write(
            folder.join("answers.jsonl"),
            r#"{"id":"s1","label":"real","at":"t","by":"app"}"#,
        )
        .unwrap();
        let folder = folder.canonicalize().unwrap();
        let slot = d.deck_folders.folder(&folder);
        // Make the cached snapshot stale without sleeping for the refresh interval.
        slot.state.lock().unwrap().refreshed = None;
        d.list_decks().unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        while d.list_decks().unwrap()[0].answered != 1 {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(d.list_decks().unwrap()[0].id, deck.id);
    }

    #[test]
    fn a_bad_folder_is_refused() {
        let (dir, d, folder) = setup();
        let labels = DeckLabels::parse("right=real,left=false").unwrap();
        std::fs::write(
            folder.join("items.json"),
            r#"[{"id":"a","image":"../escape.png"}]"#,
        )
        .unwrap();
        std::fs::write(dir.path().join("escape.png"), png()).unwrap();
        assert!(
            d.create_deck(&folder, labels.clone()).is_err(),
            "outside the folder"
        );
        std::fs::write(
            folder.join("items.json"),
            r#"[{"id":"a","image":"0001.png"},{"id":"a","image":"0002.png"}]"#,
        )
        .unwrap();
        assert!(
            d.create_deck(&folder, labels.clone()).is_err(),
            "same id twice"
        );
        std::fs::write(folder.join("notes.txt"), "x").unwrap();
        std::fs::write(
            folder.join("items.json"),
            r#"[{"id":"a","image":"notes.txt"}]"#,
        )
        .unwrap();
        assert!(d.create_deck(&folder, labels).is_err(), "not an image");
    }
}
