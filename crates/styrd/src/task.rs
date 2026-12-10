//! Human tasks share the deck record directory, image checks, progress and answer log.
use super::{
    Daemon,
    deck::{Record, append_answer, image_path, mime},
};
use crate::{
    policy::{Mode, Person, Role},
    store::Store,
};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Mutex,
};
use styr_core::{
    deck::{
        AnswerLine, DeckLabels, DeckMeta, DeckProgress, DeckState, MAX_ITEMS, UNSET, rfc3339_ms,
    },
    event::now_ms,
    task::*,
    team::ClaimKind,
};

static NOTIFY: Mutex<()> = Mutex::new(());

fn unique<'a>(ids: impl Iterator<Item = &'a str>) -> bool {
    let mut seen = HashSet::new();
    ids.into_iter()
        .all(|id| !id.trim().is_empty() && seen.insert(id))
}
fn file_path(folder: &Path, name: &str) -> Result<PathBuf> {
    ensure!(!Path::new(name).is_absolute(), "use a relative file path");
    let path = folder.join(name).canonicalize()?;
    ensure!(
        path.starts_with(folder) && path.is_file(),
        "file must be inside the folder"
    );
    ensure!(
        path.metadata()?.len() <= 32 * 1024 * 1024,
        "file exceeds 32 MB"
    );
    Ok(path)
}
fn valid_option(folder: &Path, o: &OptionSpec) -> Result<()> {
    ensure!(
        o.text.as_ref().is_some_and(|t| !t.trim().is_empty()) || o.image.is_some(),
        "option needs text or image"
    );
    if let Some(i) = &o.image {
        task_image_path(folder, i)?;
    }
    Ok(())
}
fn task_image_path(folder: &Path, name: &str) -> Result<PathBuf> {
    ensure!(!Path::new(name).is_absolute(), "use a relative image path");
    image_path(folder, name)
}
impl TaskTypeExt for TaskType {
    fn name(self) -> &'static str {
        match self {
            Self::Swipe => "swipe",
            Self::Pick => "pick",
            Self::Compare => "compare",
            Self::Form => "form",
            Self::Approve => "approve",
        }
    }
}
trait TaskTypeExt {
    fn name(self) -> &'static str;
}

fn parse_items(folder: &Path, kind: TaskType) -> Result<Vec<TaskItem>> {
    let raw: Vec<Value> = serde_json::from_slice(&std::fs::read(folder.join("items.json"))?)?;
    ensure!(
        !raw.is_empty() && raw.len() <= MAX_ITEMS,
        "expected 1 to {MAX_ITEMS} items"
    );
    let mut items = Vec::new();
    for mut item in raw {
        let object = item.as_object_mut().context("item must be an object")?;
        ensure!(
            object.get("type").is_none_or(|t| t == kind.name()),
            "item type does not match task"
        );
        object.insert("type".into(), kind.name().into());
        let item: TaskItem = serde_json::from_value(item)?;
        match &item.content {
            TaskContent::Swipe { image, context, .. } => {
                task_image_path(folder, image)?;
                if let Some(c) = context {
                    task_image_path(folder, c)?;
                }
            }
            TaskContent::Pick { options, .. } => {
                ensure!(
                    (2..=100).contains(&options.len())
                        && unique(options.iter().map(|o| o.id.as_str())),
                    "pick needs 2–100 distinct options"
                );
                for o in options {
                    valid_option(folder, o)?;
                }
            }
            TaskContent::Compare { a, b } => {
                valid_option(folder, a)?;
                valid_option(folder, b)?;
            }
            TaskContent::Form { fields } => {
                ensure!(
                    (1..=50).contains(&fields.len())
                        && unique(fields.iter().map(|f| f.id.as_str())),
                    "form needs 1–50 distinct fields"
                );
                for f in fields {
                    ensure!(!f.label.trim().is_empty(), "field needs a label");
                    if let FieldKind::Choice { options } = &f.kind {
                        ensure!(
                            !options.is_empty() && unique(options.iter().map(String::as_str)),
                            "choice needs distinct options"
                        );
                    }
                }
            }
            TaskContent::Approve { file, result } => {
                ensure!(
                    file.is_some() != result.is_some(),
                    "approve needs exactly one file or result"
                );
                if let Some(file) = file {
                    file_path(folder, file)?;
                }
                if let Some(result) = result {
                    ensure!(
                        !result.id.is_empty() && result.version > 0,
                        "result needs id and version"
                    );
                }
            }
        }
        items.push(item);
    }
    ensure!(
        unique(items.iter().map(|i| i.id.as_str())),
        "every item needs its own id"
    );
    Ok(items)
}

fn valid_answer(item: &TaskItem, v: &Value, labels: &DeckLabels) -> bool {
    if v.is_null() {
        return true;
    }
    match &item.content {
        TaskContent::Swipe { .. } => v.as_str().is_some_and(|s| labels.accepts(s)),
        TaskContent::Pick { options, multiple } => {
            let valid = |v: &Value| {
                v.as_str()
                    .is_some_and(|s| options.iter().any(|o| o.id == s))
            };
            if *multiple {
                v.as_array().is_some_and(|a| {
                    !a.is_empty()
                        && a.iter().all(valid)
                        && unique(a.iter().filter_map(Value::as_str))
                })
            } else {
                valid(v)
            }
        }
        TaskContent::Compare { .. } => matches!(v.as_str(), Some("a" | "b" | "same")),
        TaskContent::Form { fields } => v.as_object().is_some_and(|o| {
            o.keys().all(|k| fields.iter().any(|f| &f.id == k))
                && fields.iter().all(|f| match o.get(&f.id) {
                    None | Some(Value::Null) => !f.required,
                    Some(v) => match &f.kind {
                        FieldKind::Text => v
                            .as_str()
                            .is_some_and(|s| !f.required || !s.trim().is_empty()),
                        FieldKind::Number => v.is_number(),
                        FieldKind::YesNo => v.is_boolean(),
                        FieldKind::Choice { options } => {
                            v.as_str().is_some_and(|s| options.iter().any(|o| o == s))
                        }
                    },
                })
        }),
        TaskContent::Approve { .. } => v.as_object().is_some_and(|o| {
            let comment = o.get("comment").and_then(Value::as_str);
            o.keys().all(|k| k == "decision" || k == "comment")
                && (!o.contains_key("comment") || comment.is_some())
                && match o.get("decision").and_then(Value::as_str) {
                    Some("approve") => true,
                    Some("request_changes") => comment.is_some_and(|s| !s.trim().is_empty()),
                    _ => false,
                }
        }),
    }
}

impl Record<TaskItem> {
    fn options(&self) -> TaskOptions {
        self.task.clone().unwrap_or(TaskOptions {
            kind: TaskType::Swipe,
            route: TaskRoute::Me,
            due_ms: None,
            notify: None,
        })
    }
    fn claim_kind(&self) -> ClaimKind {
        if self.task.is_none() {
            ClaimKind::Deck
        } else {
            ClaimKind::Task
        }
    }
    fn current(&self) -> HashMap<String, Value> {
        let text = std::fs::read_to_string(self.folder.join("answers.jsonl")).unwrap_or_default();
        let mut answers = HashMap::new();
        let kind = self.options().kind;
        for line in text.lines() {
            let a = if kind == TaskType::Swipe {
                serde_json::from_str::<AnswerLine>(line)
                    .ok()
                    .map(|a| TaskAnswer {
                        id: a.id,
                        answer: if a.label == UNSET {
                            Value::Null
                        } else {
                            a.label.into()
                        },
                    })
            } else {
                serde_json::from_str::<TaskAnswerLine>(line)
                    .ok()
                    .map(|a| a.answer)
            };
            if let Some(a) = a {
                answers.remove(&a.id);
                if !a.answer.is_null()
                    && self
                        .items
                        .iter()
                        .any(|i| i.id == a.id && valid_answer(i, &a.answer, &self.labels))
                {
                    answers.insert(a.id, a.answer);
                }
            }
        }
        answers
    }
    fn task_summary(&self, store: &Store) -> Result<TaskSummary> {
        self.summary_with_count(store, self.current().len())
    }
    fn summary_with_count(&self, store: &Store, count: usize) -> Result<TaskSummary> {
        let progress = self.progress(count);
        let opt = self.options();
        Ok(TaskSummary {
            id: self.id.clone(),
            title: self.title.clone(),
            source: self.source.clone(),
            state: progress.state,
            answered: progress.answered,
            total: progress.total,
            created_ms: self.created_ms,
            kind: opt.kind,
            route: opt.route,
            due_ms: opt.due_ms,
            claim: self.active_claim(store)?,
            labels: (opt.kind == TaskType::Swipe).then(|| self.labels.clone()),
        })
    }
    /// Losing workspace membership or being demoted releases a routed task back
    /// to its original queue. Legacy deck claims retain their existing behavior.
    fn active_claim(&self, store: &Store) -> Result<Option<styr_core::team::InboxClaim>> {
        let claim = store.get_claim(self.claim_kind(), &self.id)?;
        if self.task.is_some()
            && let Some(c) = &claim
        {
            let Some(p) = store.person(&c.claimed_by)? else {
                return Ok(None);
            };
            if !self.eligible(store, &p)? {
                return Ok(None);
            }
        }
        Ok(claim)
    }
    fn eligible(&self, store: &Store, person: &Person) -> Result<bool> {
        Ok(person.role >= Role::Member
            && match self.options().route {
                TaskRoute::Me => self.task.is_none() || person.role == Role::Owner,
                TaskRoute::Person(_) => true, // a named task may be handed off to another member
                TaskRoute::Team(id) => store
                    .workspaces()?
                    .iter()
                    .any(|w| w.id == id && w.people.iter().any(|p| p.id == person.id)),
            })
    }
    fn visible(&self, store: &Store, person: Option<&Person>) -> Result<bool> {
        if self.task.is_none() {
            return Ok(true);
        } // unchanged legacy deck visibility
        let route = self.options().route;
        if store.team_mode()? == Mode::Personal {
            return Ok(matches!(route, TaskRoute::Me));
        }
        let Some(p) = person.map(|p| store.person(&p.id)).transpose()?.flatten() else {
            return Ok(false);
        };
        if !self.eligible(store, &p)? {
            return Ok(false);
        }
        if let Some(c) = self.active_claim(store)? {
            return Ok(c.claimed_by == p.id);
        }
        Ok(match route {
            TaskRoute::Me => p.role == Role::Owner,
            TaskRoute::Person(id) => p.id == id,
            TaskRoute::Team(_) => true,
        })
    }
}

impl Daemon {
    fn task_record(&self, id: &str) -> Result<Record<TaskItem>> {
        if let Ok(r) = self.deck_record(id) {
            return Ok(Record {
                id: r.id,
                folder: r.folder,
                title: r.title,
                source: r.source,
                labels: r.labels,
                created_ms: r.created_ms,
                cancelled: r.cancelled,
                items: r.items.into_iter().map(TaskItem::from).collect(),
                task: None,
                notified: false,
            });
        }
        let r: Record<TaskItem> = self.record(id)?;
        ensure!(r.task.is_some(), "no task");
        Ok(r)
    }
    fn task_records(&self) -> Result<Vec<Record<TaskItem>>> {
        Ok(std::fs::read_dir(self.decks_dir()?)?
            .flatten()
            .filter_map(|e| {
                let p = e.path();
                if p.extension()?.to_str()? != "json" {
                    return None;
                }
                self.task_record(p.file_stem()?.to_str()?).ok()
            })
            .collect())
    }
    pub fn create_task(
        &self,
        folder: &Path,
        mut options: TaskOptions,
        labels: DeckLabels,
    ) -> Result<TaskSummary> {
        let folder = folder.canonicalize()?;
        let items = parse_items(&folder, options.kind)?;
        if options.kind == TaskType::Swipe
            && options.route == TaskRoute::Me
            && options.due_ms.is_none()
            && options.notify.is_none()
            && !folder.join("task.json").exists()
            && items.iter().all(|i| i.prompt.is_none())
            && self.lock().store.team_mode()? == Mode::Personal
        {
            let deck = self.create_deck(&folder, labels)?;
            return self.task_status(&deck.id);
        }
        let meta: DeckMeta = match std::fs::read(folder.join("task.json"))
            .or_else(|_| std::fs::read(folder.join("deck.json")))
        {
            Ok(raw) => serde_json::from_slice(&raw)?,
            Err(_) => DeckMeta::default(),
        };
        if let Some(session) = &options.notify {
            let summary = self
                .summary(session)?
                .filter(|s| s.shared)
                .context("unknown notification session")?;
            ensure!(
                summary.accepts_prompts && summary.status != styr_core::SessionStatus::Done,
                "notification session cannot receive prompts"
            );
        }
        let g = self.lock();
        for item in &items {
            if let TaskContent::Approve {
                result: Some(r), ..
            } = &item.content
            {
                let v = g
                    .store
                    .result_version(&r.id, Some(r.version))?
                    .context("no such result version")?;
                ensure!(v.bytes <= 32 * 1024 * 1024, "result exceeds 32 MB");
            }
        }
        if g.store.team_mode()? == Mode::Team {
            match &mut options.route {
                TaskRoute::Me => {
                    let owners: Vec<_> = g
                        .store
                        .people()?
                        .into_iter()
                        .filter(|p| p.role == Role::Owner)
                        .collect();
                    ensure!(owners.len() == 1, "use --to to select an owner");
                    options.route = TaskRoute::Person(owners[0].id.clone());
                }
                TaskRoute::Person(name) => {
                    let matches: Vec<_> = g
                        .store
                        .people()?
                        .into_iter()
                        .filter(|p| p.id == *name || p.name == *name)
                        .collect();
                    ensure!(
                        matches.len() == 1 && matches[0].role >= Role::Member,
                        "select one member by name or id"
                    );
                    *name = matches[0].id.clone();
                }
                TaskRoute::Team(name) => {
                    let matches: Vec<_> = g
                        .store
                        .workspaces()?
                        .into_iter()
                        .filter(|w| w.id == *name || w.name == *name)
                        .collect();
                    ensure!(matches.len() == 1, "select one workspace by name or id");
                    *name = matches[0].id.clone();
                }
            }
        } else {
            ensure!(options.route == TaskRoute::Me, "routing requires team mode");
        }
        let r = Record {
            id: styr_core::ids::RequestId::generate().to_string(),
            title: meta.title.unwrap_or_else(|| {
                folder
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned()
            }),
            source: meta.source.unwrap_or_else(|| "Styrman".into()),
            folder,
            labels,
            created_ms: now_ms(),
            cancelled: false,
            items,
            task: Some(options),
            notified: false,
        };
        self.save_deck(&r)?;
        tracing::info!(task = %r.id, items = r.items.len(), "task opened");
        r.task_summary(&g.store)
    }
    pub fn task_detail(&self, id: &str, person: Option<&Person>) -> Result<TaskDetail> {
        let r = self.task_record(id)?;
        let g = self.lock();
        ensure!(r.visible(&g.store, person)?, "no task");
        let answers = r.current();
        Ok(TaskDetail {
            summary: r.summary_with_count(&g.store, answers.len())?,
            answers,
            items: r.items,
        })
    }
    pub fn task_status(&self, id: &str) -> Result<TaskSummary> {
        let summary = self.task_record(id)?.task_summary(&self.lock().store)?;
        if summary.state == DeckState::Done {
            self.notify_task(id);
        }
        Ok(summary)
    }
    pub(crate) fn task_queue(
        &self,
        person: Option<&Person>,
        local: bool,
    ) -> Result<Vec<TaskSummary>> {
        let records = self.task_records()?;
        let g = self.lock();
        let person = if local && g.store.team_mode()? == Mode::Team {
            g.store
                .people()?
                .into_iter()
                .find(|p| p.role == Role::Owner)
        } else {
            person.cloned()
        };
        let mut result = vec![];
        for r in records {
            if r.visible(&g.store, person.as_ref())? {
                result.push(r.task_summary(&g.store)?);
            }
        }
        let (mut open, mut closed): (Vec<_>, Vec<_>) =
            result.into_iter().partition(|r| r.state == DeckState::Open);
        open.sort_by_key(|r| (r.due_ms.unwrap_or(i64::MAX), r.created_ms, r.id.clone()));
        closed.sort_by_key(|r| (std::cmp::Reverse(r.created_ms), r.id.clone()));
        closed.truncate(20);
        open.extend(closed);
        Ok(open)
    }
    pub(crate) fn task_claim_kind(&self, id: &str) -> Result<ClaimKind> {
        Ok(self.task_record(id)?.claim_kind())
    }
    pub(crate) fn task_claim_allowed(
        &self,
        store: &Store,
        id: &str,
        actor: &Person,
        target: Option<&Person>,
    ) -> Result<bool> {
        let r = self.task_record(id)?;
        Ok(r.task.is_some()
            && r.progress(r.current().len()).state == DeckState::Open
            && r.visible(store, Some(actor))?
            && match target {
                Some(p) => r.eligible(store, p)?,
                None => true,
            })
    }
    pub(crate) fn task_claim_visible(&self, store: &Store, id: &str, actor: &Person) -> bool {
        self.task_record(id)
            .and_then(|r| r.visible(store, Some(actor)))
            .unwrap_or(false)
    }
    pub(crate) fn clear_stale_task_claim(&self, store: &Store, id: &str) -> Result<()> {
        let r = self.task_record(id)?;
        if r.active_claim(store)?.is_none() {
            store.clear_claim(ClaimKind::Task, id)?;
        }
        Ok(())
    }
    pub fn task_answer(
        &self,
        id: &str,
        a: TaskAnswer,
        device: &str,
        person: Option<&Person>,
    ) -> Result<DeckProgress> {
        let r = self.task_record(id)?;
        let device_name = self.deck_device_name(device);
        let progress = {
            let g = self.lock();
            let fresh_person = if g.store.team_mode()? == Mode::Team {
                let p = g
                    .store
                    .person_for_device(device)?
                    .context("device not linked")?;
                ensure!(
                    person.is_some_and(|actor| actor.id == p.id),
                    "device person changed"
                );
                ensure!(!g.store.reauth_required(device)?, "sign-in required");
                Some(p)
            } else {
                None
            };
            let person = fresh_person.as_ref();
            ensure!(r.visible(&g.store, person)?, "no task");
            let by = person.map(|p| p.name.clone()).unwrap_or(device_name);
            ensure!(
                person.is_none_or(|p| p.role >= Role::Member),
                "viewers cannot answer"
            );
            ensure!(!r.cancelled, "task cancelled");
            let item = r.items.iter().find(|i| i.id == a.id).context("no item")?;
            ensure!(valid_answer(item, &a.answer, &r.labels), "invalid answer");
            let at = rfc3339_ms(now_ms());
            if r.options().kind == TaskType::Swipe {
                append_answer(
                    &r.folder,
                    &AnswerLine {
                        id: a.id,
                        label: a.answer.as_str().unwrap_or(UNSET).into(),
                        at,
                        by,
                    },
                )?;
            } else {
                append_answer(&r.folder, &TaskAnswerLine { answer: a, at, by })?;
            }
            r.progress(r.current().len())
        };
        if progress.state == DeckState::Done {
            self.notify_task(id);
        }
        Ok(progress)
    }
    pub fn task_asset(
        &self,
        id: &str,
        n: usize,
        slot: usize,
        person: Option<&Person>,
    ) -> Result<(Vec<u8>, String)> {
        let r = self.task_record(id)?;
        ensure!(r.visible(&self.lock().store, person)?, "no task");
        let i = r.items.get(n).context("no item")?;
        if let TaskContent::Approve { file, result } = &i.content {
            ensure!(slot == 0, "no file");
            if let Some(result) = result {
                let (bytes, mime, _) = self.result_file(&result.id, Some(result.version))?;
                ensure!(bytes.len() <= 32 * 1024 * 1024, "result exceeds 32 MB");
                return Ok((bytes, mime));
            }
            let path = file_path(&r.folder, file.as_deref().context("no file")?)?;
            return Ok((
                std::fs::read(&path)?,
                crate::shown::mime_of(&path)
                    .unwrap_or("application/octet-stream")
                    .into(),
            ));
        }
        let name = match &i.content {
            TaskContent::Swipe { image, context, .. } => match slot {
                0 => Some(image),
                1 => context.as_ref(),
                _ => None,
            },
            TaskContent::Pick { options, .. } => options.get(slot).and_then(|o| o.image.as_ref()),
            TaskContent::Compare { a, b } => match slot {
                0 => a.image.as_ref(),
                1 => b.image.as_ref(),
                _ => None,
            },
            _ => None,
        }
        .context("no image")?;
        let path = if r.task.is_some() {
            task_image_path(&r.folder, name)?
        } else {
            image_path(&r.folder, name)?
        };
        Ok((std::fs::read(&path)?, mime(&path).unwrap().into()))
    }
    pub(crate) fn notify_task(&self, id: &str) {
        let _one = NOTIFY.lock().unwrap_or_else(|p| p.into_inner());
        let Ok(mut r) = self.task_record(id) else {
            return;
        };
        let Some(session) = r.options().notify else {
            return;
        };
        if r.notified || r.progress(r.current().len()).state != DeckState::Done {
            return;
        }
        let message = format!(
            "Human task {id} is done. Answers are in {}.",
            r.folder.join("answers.jsonl").display()
        );
        if self
            .send_prompt(&session, &message, "cli".into(), Some(format!("task-{id}")))
            .is_ok()
        {
            r.notified = true;
            if self.save_deck(&r).is_err() {
                tracing::warn!(task = %id, "could not record task notification");
            }
        }
    }
    pub(crate) fn notify_completed_tasks(&self) {
        if let Ok(records) = self.task_records() {
            for r in records {
                if r.options().notify.is_some() && !r.notified {
                    self.notify_task(&r.id);
                }
            }
        }
    }
    pub(crate) async fn push_task(self: &std::sync::Arc<Self>, summary: &TaskSummary) {
        if summary.state != DeckState::Open {
            return;
        }
        let mut n = task_notification(summary);
        if self.task_claim_kind(&summary.id).ok() == Some(ClaimKind::Deck) {
            n.category = Some("DECK");
        }
        self.push_to_devices(&n, true).await;
    }
    pub(crate) fn can_receive_task_push(&self, device: &str, id: &str) -> Result<bool> {
        let r = self.task_record(id)?;
        let g = self.lock();
        let Some(person) = g.store.active_phone_person(device)? else {
            return Ok(false);
        };
        if g.store.team_mode()? == Mode::Team && g.store.reauth_required(device)? {
            return Ok(false);
        }
        Ok(r.progress(r.current().len()).state == DeckState::Open
            && r.visible(&g.store, person.as_ref())?)
    }
}
pub(crate) fn task_notification(summary: &TaskSummary) -> crate::push::Notification {
    crate::push::Notification {
        title: "Styrman".into(),
        body: format!("{} to review", summary.total),
        session: None,
        category: Some("TASK"),
        collapse_id: Some(format!("task-{}", summary.id)),
        request: Some(summary.id.clone()),
    }
}

pub(crate) fn task_handoff_notification(id: &str) -> crate::push::Notification {
    crate::push::Notification {
        title: "Styrman".into(),
        body: "A task was handed to you".into(),
        session: None,
        category: Some("TASK"),
        collapse_id: None,
        request: Some(id.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Arc;
    use styr_core::team::{ClaimItemRequest, HandOffRequest, UnclaimItemRequest};
    use styr_core::{
        event::EventSource,
        ids::{AgentKind, NativeSessionRef},
        ipc::SessionUpdate,
    };

    fn setup() -> (tempfile::TempDir, Arc<Daemon>) {
        let temp = tempfile::tempdir().unwrap();
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let data = temp.path().join("data");
        std::fs::create_dir(&data).unwrap();
        d.reload_push(Some(&data)).unwrap();
        (temp, d)
    }
    fn folder(root: &Path, name: &str, items: Value) -> PathBuf {
        let p = root.join(name);
        std::fs::create_dir(&p).unwrap();
        std::fs::write(p.join("items.json"), serde_json::to_vec(&items).unwrap()).unwrap();
        std::fs::write(p.join("x.png"), b"\x89PNG\r\n\x1a\n").unwrap();
        std::fs::write(p.join("x.txt"), "review me").unwrap();
        p
    }
    fn options(kind: TaskType) -> TaskOptions {
        TaskOptions {
            kind,
            route: TaskRoute::Me,
            due_ms: None,
            notify: None,
        }
    }
    fn labels() -> DeckLabels {
        DeckLabels::parse("right=yes,left=no,up=skip").unwrap()
    }
    fn answer(id: &str, v: Value) -> TaskAnswer {
        TaskAnswer {
            id: id.into(),
            answer: v,
        }
    }

    #[test]
    fn every_shape_validates_appends_recounts_and_undoes() {
        let (root, d) = setup();
        let samples = [
            (
                TaskType::Swipe,
                json!({"image":"x.png","context":"x.png"}),
                json!("yes"),
                json!("bogus"),
            ),
            (
                TaskType::Pick,
                json!({"options":[{"id":"a","image":"x.png"},{"id":"b","text":"B"}]}),
                json!("a"),
                json!(["a"]),
            ),
            (
                TaskType::Pick,
                json!({"multiple":true,"options":[{"id":"a","text":"A"},{"id":"b","text":"B"}]}),
                json!(["a", "b"]),
                json!(["a", "a"]),
            ),
            (
                TaskType::Compare,
                json!({"a":{"image":"x.png"},"b":{"text":"B"}}),
                json!("same"),
                json!("tie"),
            ),
            (
                TaskType::Form,
                json!({"fields":[{"id":"n","label":"N","type":"number","required":true},{"id":"t","label":"Text","type":"text"},{"id":"c","label":"Choice","type":"choice","options":["X","Y"]},{"id":"y","label":"Yes?","type":"yes_no"}]}),
                json!({"n":3,"t":"hello","c":"X","y":true}),
                json!({"n":"three"}),
            ),
            (
                TaskType::Approve,
                json!({"file":"x.txt"}),
                json!({"decision":"request_changes","comment":"check wording"}),
                json!({"decision":"request_changes"}),
            ),
        ];
        for (n, (kind, mut spec, good, bad)) in samples.into_iter().enumerate() {
            spec["id"] = json!("one");
            let path = folder(root.path(), &format!("sample{n}"), json!([spec]));
            let task = d.create_task(&path, options(kind), labels()).unwrap();
            assert_eq!(task.kind, kind);
            assert!(
                d.task_answer(&task.id, answer("one", bad), "phone", None)
                    .is_err()
            );
            assert!(
                d.task_answer(&task.id, answer("unknown", good.clone()), "phone", None)
                    .is_err()
            );
            assert_eq!(
                d.task_answer(&task.id, answer("one", good.clone()), "phone", None)
                    .unwrap()
                    .state,
                DeckState::Done
            );
            assert_eq!(d.task_detail(&task.id, None).unwrap().answers["one"], good);
            assert_eq!(
                d.task_answer(&task.id, answer("one", Value::Null), "phone", None)
                    .unwrap()
                    .answered,
                0
            );
            assert_eq!(d.task_status(&task.id).unwrap().state, DeckState::Open);
            let log = std::fs::read_to_string(path.join("answers.jsonl")).unwrap();
            assert_eq!(log.lines().count(), 2);
            for line in log.lines() {
                let a: Value = serde_json::from_str(line).unwrap();
                assert_eq!(a["id"], "one");
                assert_eq!(a["by"], "a phone");
                assert!(a["at"].as_str().unwrap().ends_with('Z'));
                assert!(
                    a.get(if kind == TaskType::Swipe {
                        "label"
                    } else {
                        "answer"
                    })
                    .is_some()
                );
            }
        }
    }

    #[test]
    fn invalid_item_specs_and_assets_are_refused() {
        let (root, d) = setup();
        let cases = [
            (TaskType::Swipe, json!([{"id":"x","image":"../secret.png"}])),
            (
                TaskType::Pick,
                json!([{"id":"x","options":[{"id":"a","text":"A"},{"id":"a","text":"B"}]}]),
            ),
            (
                TaskType::Compare,
                json!([{"id":"x","a":{"text":"A"},"b":{}}]),
            ),
            (
                TaskType::Form,
                json!([{"id":"x","fields":[{"id":"x","label":"x","type":"choice","options":[]}]}]),
            ),
            (
                TaskType::Approve,
                json!([{"id":"x","file":"../secret.png"}]),
            ),
            (
                TaskType::Approve,
                json!([{"id":"x","result":{"id":"missing","version":1}}]),
            ),
            (
                TaskType::Swipe,
                json!([{"id":"x","image":"x.png"},{"id":"x","image":"x.png"}]),
            ),
            (
                TaskType::Swipe,
                Value::Array(
                    (0..501)
                        .map(|i| json!({"id":i.to_string(),"image":"x.png"}))
                        .collect(),
                ),
            ),
        ];
        std::fs::write(root.path().join("secret.png"), b"x").unwrap();
        for (n, (kind, spec)) in cases.into_iter().enumerate() {
            let path = folder(root.path(), &format!("invalid{n}"), spec);
            assert!(
                d.create_task(&path, options(kind), labels()).is_err(),
                "case {n}"
            );
        }
        let path = folder(
            root.path(),
            "large",
            json!([{"id":"x","a":{"image":"x.png"},"b":{"text":"b"}}]),
        );
        std::fs::write(path.join("x.png"), vec![0; 2 * 1024 * 1024 + 1]).unwrap();
        assert!(
            d.create_task(&path, options(TaskType::Compare), labels())
                .is_err()
        );
        let path = folder(
            root.path(),
            "absolute",
            json!([{"id":"x","image":root.path().join("absolute/x.png")} ]),
        );
        assert!(
            d.create_task(&path, options(TaskType::Swipe), labels())
                .is_err()
        );
        let path = folder(
            root.path(),
            "wrong-type",
            json!([{"id":"x","type":"pick","image":"x.png"}]),
        );
        assert!(
            d.create_task(&path, options(TaskType::Swipe), labels())
                .is_err()
        );
    }

    #[test]
    fn approval_pins_the_result_version_and_does_not_approve_the_result_history() {
        use styr_core::results::ResultVersion;
        let (root, d) = setup();
        let result = |bytes: &[u8]| {
            d.record_made_result(
                root.path(),
                "report.txt",
                bytes,
                ResultVersion {
                    version: 0,
                    sha256: String::new(),
                    bytes: 0,
                    mime: "text/plain".into(),
                    session: "fake".into(),
                    agent: "codex".into(),
                    session_title: None,
                    machine: "test".into(),
                    created_ms: now_ms(),
                    caption: None,
                    command: None,
                    guessed: false,
                    inputs: vec![],
                    code: None,
                },
            )
            .unwrap()
        };
        let first = result(b"first version");
        let path = folder(
            root.path(),
            "approve",
            json!([{"id":"report","result":{"id":first.id,"version":first.version}}]),
        );
        let task = d
            .create_task(&path, options(TaskType::Approve), labels())
            .unwrap();
        assert_eq!(result(b"newer version").version, 2);
        assert_eq!(
            d.task_asset(&task.id, 0, 0, None).unwrap(),
            (b"first version".to_vec(), "text/plain".into())
        );
        assert_eq!(
            d.task_answer(
                &task.id,
                answer("report", json!({"decision":"approve"})),
                "phone",
                None
            )
            .unwrap()
            .state,
            DeckState::Done
        );
        assert!(d.result_detail(&first.id).unwrap().approvals.is_empty());
    }

    #[test]
    fn external_edits_and_appends_recount_the_last_line_per_item() {
        let (root, d) = setup();
        let path = folder(
            root.path(),
            "recount",
            json!([
                {"id":"a","a":{"text":"A"},"b":{"text":"B"}},
                {"id":"b","a":{"text":"A"},"b":{"text":"B"}}
            ]),
        );
        let task = d
            .create_task(&path, options(TaskType::Compare), labels())
            .unwrap();
        let log = path.join("answers.jsonl");
        std::fs::write(
            &log,
            concat!(
                "{\"id\":\"a\",\"answer\":\"a\",\"at\":\"t\",\"by\":\"poster\"}\n",
                "{\"id\":\"a\",\"answer\":\"invalid\",\"at\":\"t\",\"by\":\"poster\"}\n",
                "not json\n",
                "{\"id\":\"b\",\"answer\":\"b\",\"at\":\"t\",\"by\":\"poster\"}"
            ),
        )
        .unwrap();
        let detail = d.task_detail(&task.id, None).unwrap();
        assert_eq!(detail.summary.answered, 1);
        assert_eq!(detail.answers, HashMap::from([("b".into(), json!("b"))]));
        assert_eq!(
            d.task_answer(&task.id, answer("a", json!("same")), "phone", None)
                .unwrap()
                .state,
            DeckState::Done
        );
        assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 5);
        assert_eq!(d.task_detail(&task.id, None).unwrap().answers["a"], "same");
    }

    #[test]
    fn queues_claim_handoff_due_and_digest_are_scoped() {
        let (root, d) = setup();
        let (owner, ann, bo, outsider) = {
            let mut g = d.lock();
            g.store.set_team_mode(Mode::Team).unwrap();
            let owner = g
                .store
                .add_person("owner", "Owner", Role::Owner, 0)
                .unwrap();
            let ann = g.store.add_person("ann", "Ann", Role::Member, 0).unwrap();
            let bo = g.store.add_person("bo", "Bo", Role::Member, 0).unwrap();
            let outsider = g
                .store
                .add_person("other", "Other", Role::Member, 0)
                .unwrap();
            for p in [&owner, &ann, &bo, &outsider] {
                g.store
                    .insert_paired_device(&p.id, &p.name, &[], 0, Some(&p.id))
                    .unwrap();
            }
            g.store
                .add_workspace("w", "Workspace", root.path(), 0)
                .unwrap();
            for p in [&ann, &bo] {
                g.store
                    .set_workspace_person("w", &p.id, false, false)
                    .unwrap();
            }
            (owner, ann, bo, outsider)
        };
        let make = |name: &str, route, due_ms| {
            let path = folder(
                root.path(),
                name,
                json!([{"id":"x","a":{"text":"A"},"b":{"text":"B"}}]),
            );
            let opts = TaskOptions {
                kind: TaskType::Compare,
                route,
                due_ms,
                notify: None,
            };
            d.create_task(&path, opts, labels()).unwrap()
        };
        let mine = make("mine", TaskRoute::Me, None);
        let named = make("named", TaskRoute::Person("Ann".into()), Some(1));
        let team = make("team", TaskRoute::Team("Workspace".into()), Some(2));
        let later = make("later", TaskRoute::Team("w".into()), None);
        let queue = |p: &Person| {
            d.task_queue(Some(p), false)
                .unwrap()
                .into_iter()
                .map(|t| t.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(queue(&owner), vec![mine.id.clone()]);
        assert_eq!(
            queue(&ann),
            vec![named.id.clone(), team.id.clone(), later.id.clone()]
        );
        assert_eq!(queue(&bo), vec![team.id.clone(), later.id.clone()]);
        assert!(queue(&outsider).is_empty());
        assert!(d.can_receive_task_push("ann", &named.id).unwrap());
        assert!(!d.can_receive_task_push("bo", &named.id).unwrap());
        assert!(!d.can_receive_task_push("other", &team.id).unwrap());
        assert!(d.task_detail(&named.id, Some(&bo)).is_err());
        assert!(
            d.task_answer(&team.id, answer("x", json!("a")), "other", Some(&outsider))
                .is_err()
        );
        let claim = |p: &Person, id: &str| {
            d.claim_item(
                &p.id,
                ClaimItemRequest {
                    item_kind: ClaimKind::Task,
                    item_id: id.into(),
                },
            )
        };
        assert!(claim(&outsider, &team.id).is_err());
        assert_eq!(claim(&ann, &team.id).unwrap().claimed_by, "ann");
        assert!(claim(&bo, &team.id).is_err());
        let handoff = |p: &Person| {
            d.hand_off_item(
                "ann",
                HandOffRequest {
                    item_kind: ClaimKind::Task,
                    item_id: team.id.clone(),
                    to_person_id: p.id.clone(),
                    note: Some("take it".into()),
                },
            )
        };
        assert!(handoff(&outsider).is_err());
        assert_eq!(handoff(&bo).unwrap().0.claimed_by, "bo");
        assert!(!queue(&ann).contains(&team.id));
        assert!(!d.can_receive_task_push("ann", &team.id).unwrap());
        assert!(d.can_receive_task_push("bo", &team.id).unwrap());
        assert!(
            d.task_answer(&team.id, answer("x", json!("a")), "ann", Some(&ann))
                .is_err()
        );
        let brief = d.morning_brief(None, Some("bo")).unwrap();
        assert_eq!(
            brief.tasks.iter().map(|t| t.id.clone()).collect::<Vec<_>>(),
            vec![team.id.clone(), later.id.clone()]
        );
        assert_eq!(brief.headline(), "2 waiting for you");
        let styr_core::phone::ServerMsg::Digest { tasks, .. } = d.digest_message(0, "bo").unwrap()
        else {
            panic!("expected digest")
        };
        assert_eq!(
            tasks.iter().map(|t| &t.id).collect::<Vec<_>>(),
            vec![&team.id, &later.id]
        );
        assert!(
            d.unclaim_item(
                "bo",
                UnclaimItemRequest {
                    item_kind: ClaimKind::Task,
                    item_id: team.id.clone()
                }
            )
            .unwrap()
        );
        assert!(queue(&ann).contains(&team.id));
        assert_eq!(claim(&bo, &team.id).unwrap().claimed_by, "bo");
        d.lock()
            .store
            .set_workspace_person("w", "bo", false, true)
            .unwrap();
        assert!(queue(&bo).is_empty());
        assert!(queue(&ann).contains(&team.id));
        assert!(
            d.task_detail(&team.id, Some(&ann))
                .unwrap()
                .summary
                .claim
                .is_none()
        );
        assert_eq!(claim(&ann, &team.id).unwrap().claimed_by, "ann");
        d.task_answer(&named.id, answer("x", json!("same")), "ann", Some(&ann))
            .unwrap();
        assert!(!d.can_receive_task_push("ann", &named.id).unwrap());
        let log = std::fs::read_to_string(root.path().join("named/answers.jsonl")).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&log).unwrap()["by"], "Ann");
        let n = task_notification(&named);
        assert_eq!(
            n.payload(),
            json!({"aps":{"alert":{"title":"Styrman","body":"1 to review"},"sound":"default","category":"TASK"},"request":named.id})
        );
        assert_eq!(
            task_handoff_notification(&team.id).payload(),
            json!({"aps":{"alert":{"title":"Styrman","body":"A task was handed to you"},"sound":"default","category":"TASK"},"request":team.id})
        );
        assert!(d.can_receive_brief_push("owner").unwrap());
        assert!(!d.can_receive_brief_push("ann").unwrap());
    }

    #[tokio::test]
    async fn completion_notifies_once_even_when_the_poster_edits_the_log() {
        let (root, d) = setup();
        let native = NativeSessionRef::new(AgentKind::Claude, "fake");
        d.ingest(
            &SessionUpdate::for_native(native.clone()),
            EventSource::Daemon,
            vec![],
        )
        .unwrap();
        let session = d.set_sharing(&native, true).unwrap();
        let path = folder(
            root.path(),
            "notify",
            json!([{"id":"x","a":{"text":"A"},"b":{"text":"B"}}]),
        );
        let task = d
            .create_task(
                &path,
                TaskOptions {
                    notify: Some(session.clone()),
                    ..options(TaskType::Compare)
                },
                labels(),
            )
            .unwrap();
        assert_eq!(d.task_status(&task.id).unwrap().state, DeckState::Open);
        std::fs::write(
            path.join("answers.jsonl"),
            r#"{"id":"x","answer":"b","at":"t","by":"human"}"#,
        )
        .unwrap();
        assert_eq!(d.task_status(&task.id).unwrap().state, DeckState::Done);
        let p = d
            .wait_for_prompt(&session, std::time::Duration::from_millis(50))
            .await
            .unwrap();
        assert!(p.text.contains(&task.id) && p.text.contains("answers.jsonl"));
        d.notify_completed_tasks();
        assert!(
            d.wait_for_prompt(&session, std::time::Duration::from_millis(10))
                .await
                .is_none()
        );
    }
    #[test]
    fn older_deck_is_the_same_task_and_same_answer_file() {
        let (root, d) = setup();
        let path = folder(root.path(), "deck", json!([{"id":"s","image":"x.png"}]));
        let deck = d.create_deck(&path, labels()).unwrap();
        assert_eq!(
            d.task_detail(&deck.id, None).unwrap().summary.kind,
            TaskType::Swipe
        );
        d.task_answer(&deck.id, answer("s", json!("yes")), "phone", None)
            .unwrap();
        assert_eq!(d.deck_summary(&deck.id).unwrap().state, DeckState::Done);
        d.answer_deck(&deck.id, "s", "unset", "phone").unwrap();
        assert_eq!(d.task_status(&deck.id).unwrap().state, DeckState::Open);
    }
}
