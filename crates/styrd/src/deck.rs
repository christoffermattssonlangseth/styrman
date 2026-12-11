//! Card decks (docs/card-deck.md): an app on the Mac puts small images in a folder
//! with `items.json`, `styr deck <folder>` opens it on the phone, and each swipe is
//! appended to `<folder>/answers.jsonl`.
//!
//! The deck's record (folder, labels, the items as they were when it opened) is
//! kept in `decks/<id>.json` in the data folder. `answers.jsonl` is the source of
//! truth for the answers: the counts are read from it, so an app may also edit it.
//! Images are read from the folder when asked for and never stored elsewhere. Logs
//! name decks by id and counts only.

use super::Daemon;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use styr_core::deck::{
    AnswerLine, DeckDetail, DeckItem, DeckLabels, DeckMeta, DeckProgress, DeckState, DeckSummary,
    ItemSpec, MAX_IMAGE_BYTES, MAX_ITEMS, caption, current_labels, rfc3339_ms,
};
use styr_core::event::now_ms;

/// Appends to answers files one at a time (two swipes arriving together).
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
    /// A plain swipe posted through `styr task` remains readable by legacy deck clients.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) human_task: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) poster: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) sender: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) poster_session: Option<styr_core::ids::SessionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) closed_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) closed_state: Option<DeckState>,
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
        Err(_) => DeckMeta::default(),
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

impl Record {
    fn answers(&self) -> std::collections::HashMap<String, String> {
        let text = std::fs::read_to_string(self.folder.join("answers.jsonl")).unwrap_or_default();
        let mut labels = current_labels(&text);
        // Only this deck's items, with its labels, count.
        labels.retain(|id, l| self.labels.accepts(l) && self.items.iter().any(|i| &i.id == id));
        labels
    }
}

impl<T> Record<T> {
    pub(super) fn is_human_task(&self) -> bool {
        self.task.is_some() || self.human_task
    }
    pub(super) fn progress(&self, answered: usize) -> DeckProgress {
        let total = self.items.len();
        let state = if let Some(state) = self.closed_state {
            state
        } else if self.cancelled {
            DeckState::Cancelled
        } else if answered >= total || self.notified {
            DeckState::Done
        } else if self.is_human_task() && now_ms() >= self.created_ms.saturating_add(7 * 86400_000)
        {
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
    fn summary(&self) -> DeckSummary {
        let p = self.progress(self.answers().len());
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
        let folder = folder
            .canonicalize()
            .with_context(|| format!("{} isn't there", folder.display()))?;
        let (items, meta) = read_folder(&folder)?;
        let name = folder
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let r = Record {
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
            notified: false,
            notify_failed: false,
            notify_attempts: 0,
            human_task,
            poster: None,
            sender: None,
            poster_session,
            closed_ms: None,
            closed_state: None,
        };
        self.save_deck(&r)?;
        tracing::info!(deck = %r.id, items = r.items.len(), "deck opened");
        Ok(r.summary())
    }

    pub(crate) fn deck_is_human_task(&self, id: &str) -> Result<bool> {
        Ok(self.deck_record(id)?.human_task)
    }

    pub fn deck_summary(&self, id: &str) -> Result<DeckSummary> {
        Ok(self.deck_record(id)?.summary())
    }

    /// Open decks first (oldest first: the one waiting longest), then the latest 20 others.
    pub fn list_decks(&self) -> Result<Vec<DeckSummary>> {
        let mut all = vec![];
        for e in std::fs::read_dir(self.decks_dir()?)?.flatten() {
            let p = e.path();
            if p.extension().is_some_and(|x| x == "json")
                && let Ok(raw) = std::fs::read(&p)
                && let Ok(r) = serde_json::from_slice::<Record>(&raw)
                && r.task.is_none()
            {
                all.push(r.summary());
            }
        }
        let (mut open, mut rest): (Vec<_>, Vec<_>) =
            all.into_iter().partition(|d| d.state == DeckState::Open);
        open.sort_by_key(|d| d.created_ms);
        rest.sort_by_key(|d| std::cmp::Reverse(d.created_ms));
        rest.truncate(20);
        open.extend(rest);
        Ok(open)
    }

    pub fn deck_detail(&self, id: &str) -> Result<DeckDetail> {
        let r = self.deck_record(id)?;
        let answers = r.answers();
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
            summary: r.summary(),
            items,
        })
    }

    /// One swipe (or `unset` to undo), appended to the folder's `answers.jsonl`.
    pub fn answer_deck(&self, id: &str, item: &str, label: &str, by: &str) -> Result<DeckProgress> {
        let _operation = self.tasks.operation.lock().unwrap();
        let mut r = self.deck_record(id)?;
        if r.cancelled {
            bail!("this deck was cancelled");
        }
        if r.human_task && r.progress(r.answers().len()).state != DeckState::Open {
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
        append_answer(&r.folder, &line)?;
        let progress = r.progress(r.answers().len());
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
        let path = image_path(&r.folder, name)?;
        let mime = mime(&path).unwrap_or("application/octet-stream");
        Ok((std::fs::read(path)?, mime))
    }

    pub fn cancel_deck(&self, id: &str) -> Result<DeckSummary> {
        let _operation = self.tasks.operation.lock().unwrap();
        self.cancel_deck_record(id)
    }

    pub(super) fn cancel_deck_record(&self, id: &str) -> Result<DeckSummary> {
        let mut r = self.deck_record(id)?;
        if r.human_task {
            anyhow::ensure!(
                r.progress(r.answers().len()).state == DeckState::Open,
                "task is already closed"
            );
            r.closed_ms = Some(now_ms());
            r.closed_state = Some(DeckState::Cancelled);
        }
        r.cancelled = true;
        self.save_deck(&r)?;
        tracing::info!(deck = %r.id, "deck cancelled");
        Ok(r.summary())
    }
}

pub(super) fn append_answer(folder: &Path, line: &impl Serialize) -> Result<()> {
    let _one = APPEND.lock().unwrap_or_else(|p| p.into_inner());
    let mut f = std::fs::OpenOptions::new()
        .create(true).read(true).append(true)
        .open(folder.join("answers.jsonl")).context("couldn't write answers.jsonl")?;
    let mut bytes = Vec::new();
    if f.metadata()?.len() > 0 {
        f.seek(SeekFrom::End(-1))?;
        let mut last = [0];
        f.read_exact(&mut last)?;
        if last[0] != b'\n' { bytes.push(b'\n'); }
    }
    serde_json::to_writer(&mut bytes, line)?;
    bytes.push(b'\n');
    f.write_all(&bytes)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
