//! Human tasks share the deck record directory, image checks, progress and answer log.
use super::{
    Daemon,
    caller::LocalCaller,
    deck::{Record, append_answer, image_path, mime},
    team::{ClaimActor, TeamError},
};
use crate::{
    policy::{Mode, Person, Role},
    store::Store,
};
use anyhow::{Context, Result, ensure};
use axum::http::StatusCode;
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use styr_core::{
    deck::{
        AnswerLine, DeckLabels, DeckMeta, DeckProgress, DeckState, MAX_ITEMS, UNSET, rfc3339_ms,
    },
    event::now_ms,
    task::*,
    team::{ClaimItemRequest, ClaimKind, HandOffRequest, InboxClaim, UnclaimItemRequest},
};

#[path = "task_posting.rs"]
pub(crate) mod posting;

const RETAIN_MS: i64 = 30 * 86400_000;
const MAX_OPEN: usize = 500;
const MAX_OPEN_PER_POSTER: usize = 100;
const MAX_OPEN_PER_TOKEN: usize = 50;
const MAX_NOTIFY_ATTEMPTS: u8 = 5;
const HOUR_MS: i64 = 3_600_000;
const PROMPT_ANSWERS_BYTES: usize = 4096;
/// How long `styr task wait` gets to pick up a return before its poster, posted
/// without `--notify`, is prompted instead.
const RETURN_READ_GRACE: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Deadline {
    DueSoon,
    Overdue,
}

struct DeadlineNotice {
    id: String,
    deadline: Deadline,
    poster: Option<styr_core::ids::SessionId>,
}

impl DeadlineNotice {
    fn notification(&self) -> crate::push::Notification {
        crate::push::Notification {
            title: "Styrman".into(),
            body: match self.deadline {
                Deadline::DueSoon => "A task is due in 1 hour",
                Deadline::Overdue => "A task is overdue",
            }
            .into(),
            session: None,
            category: Some("TASK_DUE"),
            collapse_id: Some(format!("task-due-{}", self.id)),
            request: Some(self.id.clone()),
        }
    }
}

pub(crate) struct ClosedTaskPage {
    pub limit: usize,
    pub before: Option<(i64, String)>,
}

#[derive(Default)]
pub(super) struct Tasks {
    // Serialize task writes and claim mutations without holding the daemon lock
    // during file I/O. Always acquire this before the daemon lock.
    pub(super) operation: Mutex<()>,
    post_retries: Mutex<()>,
    pending: Mutex<Option<HashSet<String>>>,
    notifying: Mutex<()>,
    counts: Mutex<HashMap<String, (std::time::SystemTime, u64, usize)>>,
    last_prune: Mutex<Option<i64>>,
    pushes: Mutex<HashMap<String, Vec<TaskSummary>>>,
    changed: Arc<Mutex<ChangeGate>>,
    deadlines_changed: tokio::sync::Notify,
    callbacks_changed: tokio::sync::Notify,
}

/// Throttle for `BusMsg::HumanTasksChanged`: the first change goes out at
/// once, changes during the gap collapse into one more send after it.
#[derive(Default)]
struct ChangeGate {
    cooling: bool,
    dirty: bool,
}

const CHANGED_GAP: std::time::Duration = std::time::Duration::from_millis(400);

/// Owns the pending route entry until its timer fires. Cancelling the future
/// must let a later post start a fresh timer instead of joining a dead batch.
struct TaskPushBatch<'a> {
    tasks: &'a Tasks,
    key: String,
    armed: bool,
}

impl TaskPushBatch<'_> {
    fn take(mut self) -> Vec<TaskSummary> {
        let batch = self.tasks.pushes.lock().unwrap().remove(&self.key);
        self.armed = false;
        batch.unwrap_or_default()
    }
}

impl Drop for TaskPushBatch<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.tasks.pushes.lock().unwrap().remove(&self.key);
        }
    }
}

impl Tasks {
    fn count(&self, r: &Record<TaskItem>) -> usize {
        let mut cache = self.counts.lock().unwrap();
        let stamp = std::fs::metadata(r.folder.join("answers.jsonl"))
            .ok()
            .and_then(|m| Some((m.modified().ok()?, m.len())));
        if let Some((modified, len)) = stamp {
            if let Some((old, bytes, count)) = cache.get(&r.id) {
                if (*old, *bytes) == (modified, len) {
                    return *count;
                }
            }
            let count = r.current().len();
            if cache.len() >= 1024 {
                cache.clear();
            }
            cache.insert(r.id.clone(), (modified, len, count));
            count
        } else {
            cache.remove(&r.id);
            r.current().len()
        }
    }
}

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
    use std::io::Read;
    const MAX_SPEC_BYTES: u64 = 16 * 1024 * 1024;
    let mut bytes = Vec::new();
    std::fs::File::open(folder.join("items.json"))?
        .take(MAX_SPEC_BYTES + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_SPEC_BYTES,
        "items.json exceeds 16 MB"
    );
    let raw: Vec<Value> = serde_json::from_slice(&bytes)?;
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
                            (1..=100).contains(&options.len())
                                && unique(options.iter().map(String::as_str)),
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

impl Record {
    pub(super) fn into_task_record(self) -> Record<TaskItem> {
        let r = self;
        Record {
            id: r.id,
            folder: r.folder,
            title: r.title,
            source: r.source,
            labels: r.labels,
            created_ms: r.created_ms,
            cancelled: r.cancelled,
            items: r.items.into_iter().map(TaskItem::from).collect(),
            task: None,
            notified: r.notified,
            notify_failed: r.notify_failed,
            notify_attempts: r.notify_attempts,
            due_soon_sent: r.due_soon_sent,
            overdue_sent: r.overdue_sent,
            human_task: r.human_task,
            poster: r.poster,
            sender: r.sender,
            poster_session: r.poster_session,
            reviewers: r.reviewers,
            closed_ms: r.closed_ms,
            closed_state: r.closed_state,
            returned: r.returned,
            posting: r.posting,
        }
    }
}

/// Whose return reasons and links a local caller may read.
pub(super) enum TaskReader {
    Owner,
    Session(styr_core::ids::SessionId),
    Other,
}

impl TaskReader {
    fn can_read(&self, r: &Record<TaskItem>) -> bool {
        match self {
            Self::Owner => true,
            Self::Session(id) => r.poster_session.as_ref() == Some(id),
            Self::Other => false,
        }
    }
}

impl Record<TaskItem> {
    fn options(&self) -> TaskOptions {
        self.task.clone().unwrap_or(TaskOptions {
            kind: TaskType::Swipe,
            route: TaskRoute::Me,
            due_ms: None,
            notify: None,
            replaces: None,
        })
    }
    /// Compare, form and review cards an agent session posted can go back to it.
    /// Tasks from a person's shell or a posting token have no agent to revise them.
    fn can_return(&self) -> bool {
        self.poster_session.is_some()
            && self.posting.is_none()
            && self.task.as_ref().is_some_and(|task| {
                matches!(
                    task.kind,
                    TaskType::Compare | TaskType::Form | TaskType::Approve
                )
            })
    }
    /// Who hears that this task closed: the `--notify` session. A returned task
    /// always goes back to the session that posted it.
    fn notify_session(&self) -> Option<styr_core::ids::SessionId> {
        self.options().notify.or_else(|| {
            self.returned
                .as_ref()
                .and_then(|_| self.poster_session.clone())
        })
    }
    /// Link a returned task and its replacement, only where the viewer can see both.
    fn add_links(
        &self,
        summary: &mut TaskSummary,
        predecessor: Option<&Self>,
        successor: Option<&Self>,
        can_see: impl Fn(&Self) -> Result<bool>,
    ) -> Result<()> {
        if let Some(old) = predecessor
            && let Some(returned) = &old.returned
            && can_see(old)?
        {
            summary.revises = Some(TaskRevision {
                id: old.id.clone(),
                reason: returned.reason.clone(),
            });
        }
        if let Some(new) = successor
            && can_see(new)?
        {
            summary.successor = Some(new.id.clone());
        }
        Ok(())
    }
    pub(super) fn claim_kind(&self) -> ClaimKind {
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

    fn answer_excerpt(&self) -> String {
        let path = self.folder.join("answers.jsonl");
        let answers = self.current();
        let mut excerpt = format!("Answers are in {}.", path.display());
        let mut remaining = PROMPT_ANSWERS_BYTES;
        for item in &self.items {
            let Some(answer) = answers.get(&item.id) else {
                continue;
            };
            let line = format!("\n{}: {answer}", Value::from(item.id.as_str()));
            if line.len() > remaining {
                excerpt.push_str(&line[..line.floor_char_boundary(remaining)]);
                excerpt.push_str(&format!("\n(more in {})", path.display()));
                break;
            }
            excerpt.push_str(&line);
            remaining -= line.len();
        }
        excerpt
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
            notice: None,
            shareable: None,
            shared: None,
            returnable: None,
            returned: self.returned.clone(),
            successor: None,
            revises: None,
        })
    }
    /// Losing workspace membership or being demoted releases a routed task back
    /// to its original queue. Legacy deck claims retain their existing behavior.
    pub(super) fn active_claim(
        &self,
        store: &Store,
    ) -> Result<Option<styr_core::team::InboxClaim>> {
        if self.returned.is_some() {
            return Ok(None); // Returning releases it, even before the row is cleared.
        }
        let mut claim = store.get_claim(self.claim_kind(), &self.id)?;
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
        if let Some(claim) = &mut claim {
            claim.coverage = self.active_coverage(store, claim)?;
        }
        Ok(claim)
    }

    pub(super) fn coverage_allowed(
        &self,
        store: &Store,
        claimer: &Person,
        cover: &Person,
    ) -> Result<bool> {
        Ok(self.eligible(store, claimer)? && self.eligible(store, cover)?)
    }

    fn active_coverage(
        &self,
        store: &Store,
        claim: &InboxClaim,
    ) -> Result<Option<styr_core::team::ClaimCoverage>> {
        if store.team_mode()? != Mode::Team {
            return Ok(None);
        }
        let Some(grant) = store.claim_coverage(&claim.claimed_by, now_ms())? else {
            return Ok(None);
        };
        let Some((claimer, cover)) = Daemon::coverage_people(store, &grant)? else {
            return Ok(None);
        };
        Ok(self
            .coverage_allowed(store, &claimer, &cover)?
            .then_some(grant))
    }

    pub(super) fn eligible(&self, store: &Store, person: &Person) -> Result<bool> {
        Ok(person.role >= Role::Member && self.route_visible(store, person)?)
    }
    fn route_visible(&self, store: &Store, person: &Person) -> Result<bool> {
        Ok(match self.options().route {
            TaskRoute::Me => self.task.is_none() || person.role == Role::Owner,
            TaskRoute::Person(_) => true, // a named task may be handed off to another member
            TaskRoute::Team(id) => store
                .workspaces()?
                .iter()
                .any(|w| w.id == id && w.people.iter().any(|p| p.id == person.id)),
        })
    }
    pub(super) fn visible(&self, store: &Store, person: Option<&Person>) -> Result<bool> {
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
        if !self.route_visible(store, &p)? {
            return Ok(false);
        }
        if let Some(c) = self.active_claim(store)? {
            return Ok(c.claimed_by == p.id
                || c.coverage
                    .is_some_and(|grant| grant.cover_id == p.id || p.role == Role::Owner));
        }
        Ok(match route {
            TaskRoute::Me => p.role == Role::Owner,
            TaskRoute::Person(id) => p.id == id,
            TaskRoute::Team(_) => true,
        })
    }
}

impl Daemon {
    /// Tell connected phones the people-task queue changed (they refetch it).
    /// Call after the change is stored. Sends no task data or ids; bursts
    /// are coalesced to at most one message per `CHANGED_GAP`.
    pub(crate) fn tasks_queue_changed(&self) {
        self.tasks.deadlines_changed.notify_one();
        self.broadcast_tasks_changed();
    }

    fn broadcast_tasks_changed(&self) {
        {
            let mut gate = self.tasks.changed.lock().unwrap();
            if gate.cooling {
                gate.dirty = true;
                return;
            }
            gate.cooling = true;
            gate.dirty = false;
        }
        let _ = self.bus.send(super::BusMsg::HumanTasksChanged);
        let gate = self.tasks.changed.clone();
        let bus = self.bus.clone();
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(CHANGED_GAP);
                let mut g = gate.lock().unwrap();
                if !g.dirty {
                    g.cooling = false;
                    return;
                }
                g.dirty = false;
                drop(g);
                let _ = bus.send(super::BusMsg::HumanTasksChanged);
            }
        });
    }

    pub(crate) async fn run_task_deadlines(
        self: Arc<Self>,
        stop: tokio::sync::watch::Receiver<bool>,
    ) {
        self.run_task_deadlines_with_push(stop, |daemon, notification| {
            tokio::spawn(async move {
                daemon.push_to_devices(&notification, true).await;
            });
        })
        .await;
    }

    async fn run_task_deadlines_with_push(
        self: Arc<Self>,
        mut stop: tokio::sync::watch::Receiver<bool>,
        push: impl Fn(Arc<Self>, crate::push::Notification),
    ) {
        while !*stop.borrow() {
            let daemon = self.clone();
            let scan =
                tokio::task::spawn_blocking(move || daemon.scan_task_deadlines(now_ms())).await;
            let delay = match scan {
                Ok(Ok((next, notices))) => {
                    for notice in notices {
                        push(self.clone(), notice.notification());
                        if let Some(session) = notice.poster {
                            let daemon = self.clone();
                            tokio::task::spawn_blocking(move || {
                                daemon.notify_task_overdue(&notice.id, &session);
                            });
                        }
                    }
                    next.map(|ms| Duration::from_millis(ms.saturating_sub(now_ms()).max(0) as u64))
                }
                Ok(Err(error)) => {
                    tracing::warn!(%error, "could not check task deadlines");
                    Some(Duration::from_secs(30))
                }
                Err(error) => {
                    tracing::warn!(%error, "task deadline scan failed");
                    Some(Duration::from_secs(30))
                }
            };
            tokio::select! {
                _ = stop.wait_for(|v| *v) => return,
                _ = self.tasks.deadlines_changed.notified() => {},
                _ = async {
                    if let Some(delay) = delay {
                        tokio::time::sleep(delay).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {},
            }
        }
    }

    fn scan_task_deadlines(&self, now: i64) -> Result<(Option<i64>, Vec<DeadlineNotice>)> {
        let _operation = self.tasks.operation.lock().unwrap();
        let mut next = None;
        let mut notices = Vec::new();
        for mut r in self.task_records()? {
            if !r.is_human_task() || r.cancelled || r.closed_state.is_some() {
                continue;
            }
            match self.observe_task_deadline(&mut r, now) {
                Ok((deadline, notice)) => {
                    next = next.into_iter().chain(deadline).min();
                    notices.extend(notice);
                }
                Err(error) => {
                    tracing::warn!(task = %r.id, %error, "could not observe task deadline");
                    next = next.into_iter().chain([now.saturating_add(30_000)]).min();
                }
            }
        }
        if notices.iter().any(|n| n.deadline == Deadline::Overdue) {
            self.broadcast_tasks_changed();
        }
        Ok((next, notices))
    }

    fn observe_task_deadline(
        &self,
        r: &mut Record<TaskItem>,
        now: i64,
    ) -> Result<(Option<i64>, Option<DeadlineNotice>)> {
        let expiry = r.expiry_ms();
        let options = r.options();
        let due = options.due_ms;
        let reminder = due
            .map(|ms| ms.saturating_sub(HOUR_MS))
            .filter(|ms| r.created_ms < *ms && !r.due_soon_sent);
        let deadline = match due {
            Some(ms) if now >= ms && !r.overdue_sent => Some(Deadline::Overdue),
            Some(ms) if now < ms && reminder.is_some_and(|at| now >= at) => Some(Deadline::DueSoon),
            _ => None,
        };
        if expiry <= now || deadline.is_some() {
            let count = self.task_count(r, false);
            self.close_observed(r, count)?;
            if r.closed_state.is_some() {
                return Ok((None, None));
            }
        }
        let notice = if let Some(deadline) = deadline {
            match deadline {
                Deadline::DueSoon => r.due_soon_sent = true,
                Deadline::Overdue => r.overdue_sent = true,
            }
            // Reserve the notice on disk before dispatch so a restart can't repeat it.
            self.save_deck(r)?;
            Some(DeadlineNotice {
                id: r.id.clone(),
                deadline,
                poster: options.notify.filter(|_| deadline == Deadline::Overdue),
            })
        } else {
            None
        };
        let next = reminder
            .into_iter()
            .chain(due)
            .chain([expiry])
            .filter(|ms| *ms > now)
            .min();
        Ok((next, notice))
    }

    // Legacy decks can also be reached through the human-task API. Keep that
    // queue off external volumes too, including metadata calls in Tasks::count.
    fn legacy_task_answers(
        &self,
        r: &Record<TaskItem>,
        wait: bool,
    ) -> (HashMap<String, Value>, Option<String>, Option<i64>, usize) {
        let (snapshot, notice) = self.deck_folders.snapshot(&r.folder, wait);
        let answers: HashMap<String, Value> = snapshot
            .labels
            .iter()
            .filter(|(id, label)| r.labels.accepts(label) && r.items.iter().any(|i| &i.id == *id))
            .map(|(id, label)| (id.clone(), Value::String(label.clone())))
            .collect();
        let count = super::deck::answered_count(
            &r.reviewers,
            &r.labels,
            r.items.iter().map(|i| i.id.as_str()),
            &snapshot,
            answers.len(),
        );
        (answers, notice, snapshot.modified_ms, count)
    }

    fn task_count_and_notice(&self, r: &Record<TaskItem>, wait: bool) -> (usize, Option<String>) {
        if r.task.is_none() {
            let (_, notice, _, count) = self.legacy_task_answers(r, wait);
            (count, notice)
        } else {
            (self.tasks.count(r), None)
        }
    }

    fn task_count(&self, r: &Record<TaskItem>, wait: bool) -> usize {
        self.task_count_and_notice(r, wait).0
    }

    pub(super) fn task_record(&self, id: &str) -> Result<Record<TaskItem>> {
        if let Ok(r) = self.deck_record(id) {
            return Ok(r.into_task_record());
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
    // Called under operation so concurrent posts cannot both pass the limits.
    fn check_task_limits(
        &self,
        route: &TaskRoute,
        poster: Option<&str>,
        token: Option<&str>,
    ) -> Result<()> {
        let mut route_open = 0;
        let mut poster_open = 0;
        let mut token_open = 0;
        for r in self.task_records()? {
            let same_route = &r.options().route == route;
            // Ordinary legacy decks never had a poster or a per-poster limit.
            // A posting token counts on its own, not as the owner's CLI tasks.
            let task_token = r.posting.as_ref().map(|p| p.token_id.as_str());
            let same_poster =
                r.is_human_task() && task_token.is_none() && r.poster.as_deref() == poster;
            let same_token = token.is_some() && task_token == token;
            if !(same_route || same_poster || same_token)
                || r.progress(self.task_count(&r, false)).state != DeckState::Open
            {
                continue;
            }
            route_open += usize::from(same_route);
            poster_open += usize::from(same_poster);
            token_open += usize::from(same_token);
        }
        ensure!(
            route_open < MAX_OPEN,
            "route already has {MAX_OPEN} open tasks"
        );
        ensure!(
            poster_open < MAX_OPEN_PER_POSTER,
            "poster already has {MAX_OPEN_PER_POSTER} open tasks"
        );
        ensure!(
            token_open < MAX_OPEN_PER_TOKEN,
            "posting token already has {MAX_OPEN_PER_TOKEN} open tasks"
        );
        Ok(())
    }

    fn task_caller(&self, launch: &str) -> Option<styr_core::ipc::SessionSummary> {
        self.terminals
            .sessions_of(launch)
            .into_iter()
            .filter_map(|id| self.summary(&id).ok().flatten())
            .filter(|s| s.status != styr_core::SessionStatus::Done)
            .max_by_key(|s| s.updated_ms)
    }

    /// Create from a local owner-shell caller (no agent session).
    pub fn create_task(
        self: &std::sync::Arc<Self>,
        folder: &Path,
        options: TaskOptions,
        labels: DeckLabels,
    ) -> Result<TaskSummary> {
        self.create_task_as(folder, options, labels, LocalCaller::Owner(None))
    }

    pub(super) fn create_task_as(
        self: &Arc<Self>,
        folder: &Path,
        options: TaskOptions,
        labels: DeckLabels,
        actor: LocalCaller<'_>,
    ) -> Result<TaskSummary> {
        let launch = actor.launch()?;
        let caller = launch.and_then(|id| self.task_caller(id));
        ensure!(
            matches!(actor, LocalCaller::Owner(None))
                || caller.is_some()
                || (options.route == TaskRoute::Me && options.notify.is_none()),
            "no active caller session; start a Styrman agent session before setting a route or notification"
        );
        if let Some(id) = &options.replaces
            && !matches!(actor, LocalCaller::Owner(None))
        {
            let old = self
                .task_record(id)
                .with_context(|| format!("no task {id} to replace"))?;
            ensure!(
                caller
                    .as_ref()
                    .is_some_and(|s| old.poster_session.as_ref() == Some(&s.id)),
                "only the agent session that posted task {id}, or the owner's own terminal, can replace it"
            );
        }
        self.create_task_with_posting(folder, options, labels, caller, None)
    }

    fn create_task_with_posting(
        self: &Arc<Self>,
        folder: &Path,
        mut options: TaskOptions,
        labels: DeckLabels,
        caller: Option<styr_core::ipc::SessionSummary>,
        posting: Option<posting::NewPosting>,
    ) -> Result<TaskSummary> {
        let _operation = self.tasks.operation.lock().unwrap();
        self.init_pending()?;
        ensure!(
            options
                .notify
                .as_ref()
                .is_none_or(|id| caller.as_ref().is_some_and(|s| &s.id == id)),
            "--notify must refer to the caller's own session"
        );
        let predecessor = options
            .replaces
            .as_deref()
            .map(|id| self.replaceable_task(id))
            .transpose()?;
        ensure!(
            predecessor.is_none() || options.kind != TaskType::Swipe,
            "--replaces doesn't apply to swipe tasks"
        );
        let explicit = options.route != TaskRoute::Me;
        let folder = std::path::absolute(folder)?;
        let kind = options.kind;
        let (folder, items, has_task_meta, has_answers) =
            self.deck_folders.run(&folder, move |path, _| {
                let folder = path.canonicalize()?;
                let items = parse_items(&folder, kind)?;
                let has_task_meta = folder.join("task.json").try_exists()?;
                let has_answers = folder
                    .join("answers.jsonl")
                    .metadata()
                    .is_ok_and(|m| m.len() > 0);
                Ok(((folder, items, has_task_meta, has_answers), None))
            })?;
        if let Some(old) = &predecessor {
            ensure!(
                old.folder != folder && !has_answers,
                "post the replacement from a new folder without an answers.jsonl, so it starts with fresh answers"
            );
        }
        if posting.is_none()
            && options.kind == TaskType::Swipe
            && options.route == TaskRoute::Me
            && options.due_ms.is_none()
            && options.notify.is_none()
            && !has_task_meta
            && items.iter().all(|i| i.prompt.is_none())
            && self.lock().store.team_mode()? == Mode::Personal
        {
            self.check_task_limits(&TaskRoute::Me, None, None)?;
            let deck = self.create_deck_record(
                &folder,
                labels,
                true,
                caller.as_ref().map(|s| s.id.clone()),
            )?;
            drop(_operation);
            self.tasks_queue_changed();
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
        let mut poster = None;
        let mut sender = None;
        if g.store.team_mode()? == Mode::Team {
            let owners: Vec<_> = g
                .store
                .people()?
                .into_iter()
                .filter(|p| p.role == Role::Owner)
                .collect();
            let started_by = caller
                .as_ref()
                .map(|s| g.store.session_started_by(&s.id))
                .transpose()?
                .flatten();
            poster = started_by
                .clone()
                .or_else(|| (owners.len() == 1).then(|| owners[0].id.clone()));
            sender = started_by.or_else(|| {
                (caller.is_none() && explicit)
                    .then(|| poster.clone())
                    .flatten()
            });
            if let Some(p) = &poster {
                ensure!(
                    g.store.person(p)?.is_some_and(|p| p.role >= Role::Member),
                    "viewers cannot post tasks"
                );
            }
            if explicit {
                ensure!(
                    g.store.meta("tasks_agents_to_people")?.as_deref() == Some("on"),
                    "routing to people requires owner opt-in: styr config tasks agents-to-people on"
                );
            }
            match &mut options.route {
                TaskRoute::Me => {
                    ensure!(owners.len() == 1, "use --to to select an owner");
                    options.route = TaskRoute::Person(owners[0].id.clone());
                }
                TaskRoute::Person(name) => {
                    let person = Self::task_person(&g.store, name)?
                        .filter(|p| p.role >= Role::Member)
                        .context("select one member by name or id")?;
                    *name = person.id;
                    {
                        let p = poster.as_deref().context("unknown poster")?;
                        ensure!(
                            g.store.workspaces()?.iter().any(|w| w
                                .people
                                .iter()
                                .any(|m| m.id == p)
                                && w.people.iter().any(|m| m.id == *name)),
                            "poster and recipient must share a workspace"
                        );
                    }
                }
                TaskRoute::Team(name) => {
                    let matches: Vec<_> = g
                        .store
                        .workspaces()?
                        .into_iter()
                        .filter(|w| w.id == *name || w.name == *name)
                        .collect();
                    ensure!(matches.len() == 1, "select one workspace by name or id");
                    {
                        let p = poster.as_deref().context("unknown poster")?;
                        ensure!(
                            matches[0].people.iter().any(|m| m.id == p),
                            "poster must be a workspace member"
                        );
                    }
                    *name = matches[0].id.clone();
                }
            }
        } else {
            ensure!(options.route == TaskRoute::Me, "routing requires team mode");
        }
        drop(g);
        let token = posting.as_ref().map(|p| p.posting.token_id.as_str());
        let check_poster = if token.is_some() {
            None
        } else {
            poster.as_deref()
        };
        self.check_task_limits(&options.route, check_poster, token)?;
        let (id, posting, keyed) = match posting {
            Some(posting::NewPosting { id, posting, keyed }) => (id, Some(posting), keyed),
            None => (
                styr_core::ids::RequestId::generate().to_string(),
                None,
                false,
            ),
        };
        let r = Record {
            id,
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
            notify_failed: false,
            notify_attempts: 0,
            due_soon_sent: false,
            overdue_sent: false,
            human_task: true,
            poster,
            sender,
            poster_session: caller.as_ref().map(|s| s.id.clone()),
            reviewers: vec![],
            closed_ms: None,
            closed_state: None,
            returned: None,
            posting,
        };
        let response = if keyed {
            let g = self.lock();
            let summary = r.summary_with_count(&g.store, 0)?;
            // Save the original response before publishing the card, so even
            // a restart immediately after publication can replay it.
            g.store.save_task_post_response(&summary)?;
            Some(summary)
        } else {
            None
        };
        self.save_deck(&r)?;
        self.tasks_queue_changed();
        if r.options().notify.is_some() {
            self.tasks
                .pending
                .lock()
                .unwrap()
                .as_mut()
                .unwrap()
                .insert(r.id.clone());
        }
        tracing::info!(task = %r.id, items = r.items.len(), "task opened");
        let count = self.task_count(&r, false);
        let mut r = r;
        self.close_observed(&mut r, count)?;
        match response {
            Some(summary) => Ok(summary),
            None => {
                let mut summary = r.summary_with_count(&self.lock().store, count)?;
                r.add_links(&mut summary, predecessor.as_ref(), None, |_| Ok(true))?;
                Ok(summary)
            }
        }
    }

    /// The returned task `id`, if nothing replaces it yet. Called under operation,
    /// so of two replacements posted at once only one gets it.
    fn replaceable_task(&self, id: &str) -> Result<Record<TaskItem>> {
        let old = self
            .task_record(id)
            .with_context(|| format!("no task {id} to replace"))?;
        ensure!(
            old.returned.is_some(),
            "task {id} wasn't returned for revision, so it can't be replaced"
        );
        ensure!(
            self.linked_tasks(&old)?.1.is_none(),
            "task {id} already has a replacement"
        );
        Ok(old)
    }

    /// The task `r` replaces and the one that replaced it. The link is stored on
    /// the replacement only. Reads files: never call it under the daemon lock.
    fn linked_tasks(
        &self,
        r: &Record<TaskItem>,
    ) -> Result<(Option<Record<TaskItem>>, Option<Record<TaskItem>>)> {
        let predecessor = r
            .options()
            .replaces
            .and_then(|id| self.task_record(&id).ok());
        let successor = if r.returned.is_some() {
            self.task_records()?
                .into_iter()
                .find(|new| new.options().replaces.as_ref() == Some(&r.id))
        } else {
            None
        };
        Ok((predecessor, successor))
    }
    /// Once completion/expiry is observed it is terminal, even if a poster
    /// subsequently edits the external answer log. Called under operation.
    fn close_observed(&self, r: &mut Record<TaskItem>, count: usize) -> Result<()> {
        let state = r.progress(count).state;
        if r.is_human_task() && state != DeckState::Open && r.closed_state.is_none() {
            let now = now_ms();
            r.closed_state = Some(state);
            r.closed_ms = Some(r.closed_ms.unwrap_or_else(|| {
                match state {
                    DeckState::Expired => r.expiry_ms(),
                    DeckState::Done if r.task.is_none() => self
                        .legacy_task_answers(r, false)
                        .2
                        .map(|ms| ms.min(now).max(r.created_ms.min(now)))
                        .unwrap_or(now),
                    DeckState::Done => std::fs::metadata(r.folder.join("answers.jsonl"))
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|t| (t.as_millis() as i64).min(now).max(r.created_ms.min(now)))
                        .unwrap_or(now),
                    _ => now,
                }
            }));
            self.save_deck(r)?;
            self.task_closed(r);
        }
        Ok(())
    }

    fn task_closed(&self, r: &Record<TaskItem>) {
        if r.posting.as_ref().is_some_and(|p| p.has_pending_callback()) {
            self.tasks.callbacks_changed.notify_one();
        }
        self.tasks_queue_changed();
    }

    pub fn task_detail(&self, id: &str, person: Option<&Person>) -> Result<TaskDetail> {
        let _operation = self.tasks.operation.lock().unwrap();
        let mut r = self.task_record(id)?;
        let (answers, notice, count) = if r.task.is_none() {
            let (mut answers, notice, _, count) = self.legacy_task_answers(&r, true);
            // On a reviewer deck, show this person their own labels only.
            let mine = self.app_deck_by(id, person);
            if let Some(by) = mine {
                answers = self
                    .deck_labels_by(&r.id, &by)?
                    .into_iter()
                    .map(|(id, label)| (id, Value::String(label)))
                    .collect();
            }
            (answers, notice, count)
        } else {
            let answers = r.current();
            let count = answers.len();
            (answers, None, count)
        };
        let (predecessor, successor) = self.linked_tasks(&r)?;
        // Authenticate before persisting an observed terminal state.
        let mut summary = {
            let g = self.lock();
            ensure!(r.visible(&g.store, person)?, "no task");
            let mut summary = r.summary_with_count(&g.store, count)?;
            r.add_links(
                &mut summary,
                predecessor.as_ref(),
                successor.as_ref(),
                |other| other.visible(&g.store, person),
            )?;
            summary
        };
        summary.returnable = returnable(&r, &summary, person);
        summary.notice = notice;
        self.close_observed(&mut r, count)?;
        Ok(TaskDetail {
            summary,
            answers,
            items: r.items,
        })
    }
    pub fn task_status(self: &std::sync::Arc<Self>, id: &str) -> Result<TaskSummary> {
        self.task_status_with_path(id, &TaskReader::Owner)
            .map(|(summary, _)| summary)
    }

    /// The local caller, from its process ancestry only.
    pub(super) fn task_reader(&self, pid: Option<u32>) -> TaskReader {
        match self.local_origin(pid) {
            Ok(super::caller::Origin::Human) => TaskReader::Owner,
            Ok(super::caller::Origin::Agent(Some(binding))) => self
                .task_caller(&binding.launch)
                .map_or(TaskReader::Other, |s| TaskReader::Session(s.id)),
            _ => TaskReader::Other,
        }
    }

    /// Any local caller may read a task's state. Why it was returned is for the
    /// owner and the session that posted it, and a link for who may read both.
    pub(super) fn task_status_with_path(
        self: &Arc<Self>,
        id: &str,
        reader: &TaskReader,
    ) -> Result<(TaskSummary, PathBuf)> {
        let operation = self.tasks.operation.lock().unwrap();
        let mut r = self.task_record(id)?;
        let (count, notice) = self.task_count_and_notice(&r, true);
        self.close_observed(&mut r, count)?;
        let (predecessor, successor) = self.linked_tasks(&r)?;
        let mut summary = r.summary_with_count(&self.lock().store, count)?;
        summary.notice = notice;
        if reader.can_read(&r) {
            r.add_links(
                &mut summary,
                predecessor.as_ref(),
                successor.as_ref(),
                |other| Ok(reader.can_read(other)),
            )?;
        } else {
            summary.returned = None;
        }
        drop(operation);
        if summary.state != DeckState::Open
            && r.options().notify.is_some()
            && !r.notified
            && !r.notify_failed
        {
            self.schedule_notify(id);
        }
        Ok((summary, r.folder.join("answers.jsonl")))
    }
    pub(super) fn task_person(store: &Store, name: &str) -> Result<Option<Person>> {
        let mut matches = store
            .people()?
            .into_iter()
            .filter(|p| p.id == name || p.name == name);
        Ok(matches.next().filter(|_| matches.next().is_none()))
    }

    pub(super) fn task_queue_owner(store: &Store) -> Result<Option<Person>> {
        Ok(store.people()?.into_iter().find(|p| p.role == Role::Owner))
    }

    pub(crate) fn task_queue(
        &self,
        person: Option<&Person>,
        local: bool,
    ) -> Result<Vec<TaskSummary>> {
        Ok(self.task_queue_page(person, local, None)?.0)
    }

    pub(crate) fn task_queue_page(
        &self,
        person: Option<&Person>,
        local: bool,
        page: Option<ClosedTaskPage>,
    ) -> Result<(Vec<TaskSummary>, Option<String>)> {
        // Record files are replaced atomically. Read the queue snapshot without
        // the operation lock; otherwise every answer/claim waits for all file I/O.
        let mut records = vec![];
        let scanned = self.task_records()?;
        self.deck_folders.warm(
            &scanned
                .iter()
                .filter(|r| r.task.is_none())
                .map(|r| r.folder.clone())
                .collect::<Vec<_>>(),
        );
        for mut r in scanned {
            let (mut count, mut notice) = self.task_count_and_notice(&r, false);
            if r.is_human_task()
                && r.closed_state.is_none()
                && r.progress(count).state != DeckState::Open
            {
                // Only an unpersisted terminal state requires a write. Re-read
                // this one record under the lock before closing it, so a stale
                // scan can't overwrite another operation or resurrect a prune.
                let _operation = self.tasks.operation.lock().unwrap();
                let Ok(fresh) = self.task_record(&r.id) else {
                    continue;
                };
                r = fresh;
                (count, notice) = self.task_count_and_notice(&r, false);
                self.close_observed(&mut r, count)?;
            }
            records.push((r, count, notice));
        }
        let by_id: HashMap<&str, &Record<TaskItem>> =
            records.iter().map(|(r, ..)| (r.id.as_str(), r)).collect();
        let replaced_by: HashMap<&str, &Record<TaskItem>> = records
            .iter()
            .filter_map(|(r, ..)| Some((r.task.as_ref()?.replaces.as_deref()?, r)))
            .collect();
        // The daemon lock protects the in-memory/SQLite claim and visibility merge.
        let g = self.lock();
        let person = if local && g.store.team_mode()? == Mode::Team {
            Self::task_queue_owner(&g.store)?
        } else {
            person.cloned()
        };
        let mut result = vec![];
        for (r, count, notice) in &records {
            if r.visible(&g.store, person.as_ref())? {
                let mut summary = r.summary_with_count(&g.store, *count)?;
                summary.notice = notice.clone();
                let predecessor = r.task.as_ref().and_then(|task| task.replaces.as_deref());
                r.add_links(
                    &mut summary,
                    predecessor.and_then(|id| by_id.get(id).copied()),
                    replaced_by.get(r.id.as_str()).copied(),
                    |other| other.visible(&g.store, person.as_ref()),
                )?;
                summary.returnable = returnable(r, &summary, person.as_ref());
                // Browser links: card decks (not posted tasks), by the owner.
                let deck = r.task.is_none() && summary.kind == TaskType::Swipe;
                let owner = person.as_ref().is_none_or(|p| p.role == Role::Owner);
                summary.shareable = Some(deck && owner);
                summary.shared = Some(deck && self.deck_is_shared(&r.id, &r.source));
                result.push((summary, r.closed_ms.unwrap_or(r.created_ms)));
            }
        }
        let (open, mut closed): (Vec<_>, Vec<_>) = result
            .into_iter()
            .partition(|(r, _)| r.state == DeckState::Open);
        let mut open: Vec<_> = open.into_iter().map(|(r, _)| r).collect();
        open.sort_by_key(|r| (r.due_ms.unwrap_or(i64::MAX), r.created_ms, r.id.clone()));
        let mut next = None;
        if let Some(ClosedTaskPage { limit, before }) = page {
            // The id breaks ties when multiple tasks closed in the same millisecond.
            closed.sort_by(|(a, a_ms), (b, b_ms)| (b_ms, &b.id).cmp(&(a_ms, &a.id)));
            if let Some((ms, id)) = before {
                closed.retain(|(task, time)| (*time, &task.id) < (ms, &id));
            }
            if limit > 0 && closed.len() > limit {
                let (task, ms) = &closed[limit - 1];
                next = Some(format!("{ms}:{}", task.id));
            }
            closed.truncate(limit);
        } else {
            closed.sort_by_key(|(r, _)| (std::cmp::Reverse(r.created_ms), r.id.clone()));
            closed.truncate(20);
        }
        open.extend(closed.into_iter().map(|(r, _)| r));
        Ok((open, next))
    }
    pub(crate) fn task_claim_kind(&self, id: &str) -> Result<ClaimKind> {
        Ok(self.task_record(id)?.claim_kind())
    }

    fn task_claim_kind_for_action(&self, id: &str) -> Result<ClaimKind, TeamError> {
        self.task_claim_kind(id)
            .map_err(|_| TeamError(StatusCode::NOT_FOUND, "task not found".into()))
    }

    pub(crate) fn claim_task(
        &self,
        actor: ClaimActor<'_>,
        id: String,
    ) -> Result<InboxClaim, TeamError> {
        let claim = self.claim_item_as(
            actor,
            ClaimItemRequest {
                item_kind: self.task_claim_kind_for_action(&id)?,
                item_id: id,
            },
        )?;
        self.tasks_queue_changed();
        Ok(claim)
    }

    pub(crate) fn unclaim_task(
        &self,
        actor: ClaimActor<'_>,
        id: String,
    ) -> Result<bool, TeamError> {
        let cleared = self.unclaim_item_as(
            actor,
            UnclaimItemRequest {
                item_kind: self.task_claim_kind_for_action(&id)?,
                item_id: id,
            },
        )?;
        if cleared {
            self.tasks_queue_changed();
        }
        Ok(cleared)
    }

    pub(crate) fn hand_off_task(
        self: &Arc<Self>,
        actor: ClaimActor<'_>,
        id: String,
        to: String,
        note: Option<String>,
    ) -> Result<InboxClaim, TeamError> {
        let (claim, target, actor, _) = self.hand_off_item_as(
            actor,
            HandOffRequest {
                item_kind: self.task_claim_kind_for_action(&id)?,
                item_id: id.clone(),
                to_person_id: to,
                note,
            },
        )?;
        self.tasks_queue_changed();
        if target != actor {
            let d = self.clone();
            let notification = task_handoff_notification(&id);
            tokio::spawn(async move {
                d.push_to_person(&target, &notification).await;
            });
        }
        Ok(claim)
    }

    // Snapshot file state before taking the daemon lock. The task operation
    // guard also serializes claims with answers/cancellation.
    pub(super) fn task_claim_snapshot(&self, id: &str) -> Result<(Record<TaskItem>, usize)> {
        let mut r = self.task_record(id)?;
        let count = self.task_count(&r, true);
        self.close_observed(&mut r, count)?;
        Ok((r, count))
    }
    pub fn task_answer(
        self: &std::sync::Arc<Self>,
        id: &str,
        a: TaskAnswer,
        device: &str,
        person: Option<&Person>,
    ) -> Result<DeckProgress> {
        let operation = self.tasks.operation.lock().unwrap();
        let mut r = self.task_record(id)?;
        let count = self.task_count(&r, true);
        let device_name = self.deck_device_name(device);
        let reviewer_by;
        let coverage_audit;
        let mut progress = {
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
            let grant = r.active_claim(&g.store)?.and_then(|claim| claim.coverage);
            let (answer_as, audit) =
                Self::covered_task_answer(&g.store, person, grant.as_ref(), id, device)?;
            coverage_audit = audit;
            let effective = answer_as.as_ref().or(person);
            reviewer_by = super::deck::app_reviewer_by(&g.store, &r.reviewers, effective);
            let by = reviewer_by
                .clone()
                .unwrap_or_else(|| person.map(|p| p.name.clone()).unwrap_or(device_name));
            ensure!(
                !r.is_human_task() || person.is_none_or(|p| p.role >= Role::Member),
                "viewers cannot answer"
            );
            drop(g);
            self.close_observed(&mut r, count)?;
            ensure!(!r.cancelled, "task cancelled");
            ensure!(
                !r.is_human_task() || r.progress(count).state == DeckState::Open,
                "task is already closed"
            );
            let item = r.items.iter().find(|i| i.id == a.id).context("no item")?;
            ensure!(valid_answer(item, &a.answer, &r.labels), "invalid answer");
            let at = rfc3339_ms(now_ms());
            if r.task.is_none() {
                let snapshot = self.append_deck_answer(
                    &r.folder,
                    AnswerLine {
                        id: a.id,
                        label: a.answer.as_str().unwrap_or(UNSET).into(),
                        at,
                        by,
                    },
                )?;
                // Reviewer-aware, like every other count of this deck: with a
                // reviewer list it's done only when all of them have answered.
                let any = snapshot
                    .labels
                    .iter()
                    .filter(|(id, label)| {
                        r.labels.accepts(label) && r.items.iter().any(|i| &i.id == *id)
                    })
                    .count();
                r.progress(super::deck::answered_count(
                    &r.reviewers,
                    &r.labels,
                    r.items.iter().map(|i| i.id.as_str()),
                    &snapshot,
                    any,
                ))
            } else {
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
            }
        };
        if let Some(audit) = coverage_audit {
            self.audit(audit);
        }
        self.tasks.counts.lock().unwrap().remove(id);
        if progress.state == DeckState::Done && r.is_human_task() {
            self.close_observed(&mut r, progress.answered)?;
        }
        // A reviewer sees their own progress (the deck's waits for everyone).
        if let Some(by) = &reviewer_by
            && let Ok(mine) = self.deck_labels_by(&r.id, by)
        {
            progress.answered = mine.len();
        }
        drop(operation);
        self.tasks_queue_changed();
        if progress.state == DeckState::Done && r.is_human_task() {
            self.schedule_notify(id);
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
                // A routed task cannot grant access to another workspace's result.
                let detail = self.result_detail(&result.id)?;
                let scope = {
                    let g = self.lock();
                    if g.store.team_mode()? == Mode::Team {
                        let p = person
                            .and_then(|p| g.store.person(&p.id).ok().flatten())
                            .context("no person")?;
                        if p.role != Role::Owner {
                            Some((p, g.store.workspaces()?))
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                };
                if let Some((p, workspaces)) = scope {
                    let path = Path::new(&detail.folder);
                    let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
                    let w = workspaces
                        .iter()
                        .filter(|w| crate::store::workspace_store::path_within(&canonical, &w.path))
                        .max_by_key(|w| w.path.components().count())
                        .context("result has no workspace")?;
                    ensure!(
                        w.people.iter().any(|m| m.id == p.id),
                        "result not in your workspace"
                    );
                    if let TaskRoute::Team(route) = r.options().route {
                        ensure!(route == w.id, "result belongs to another workspace");
                    }
                }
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
        if r.task.is_none() {
            let (bytes, mime) = self.deck_image(id, n, slot == 1)?;
            return Ok((bytes, mime.into()));
        }
        let path = task_image_path(&r.folder, name)?;
        Ok((std::fs::read(&path)?, mime(&path).unwrap().into()))
    }
    fn init_pending(&self) -> Result<()> {
        let mut pending = self.tasks.pending.lock().unwrap();
        if pending.is_none() {
            *pending = Some(
                self.task_records()?
                    .into_iter()
                    .filter(|r| r.notify_session().is_some() && !r.notified && !r.notify_failed)
                    .map(|r| r.id)
                    .collect(),
            );
        }
        Ok(())
    }

    fn schedule_notify(self: &std::sync::Arc<Self>, id: &str) {
        let daemon = self.clone();
        let id = id.to_owned();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn_blocking(move || daemon.notify_task(&id));
        } else {
            // Synchronous callers are already off the async request path.
            daemon.notify_task(&id);
        }
    }

    pub(crate) fn notify_task(&self, id: &str) {
        self.notify_task_with(id, |session, message| {
            self.send_prompt(session, message, "cli".into(), Some(format!("task-{id}")))
                .map(|_| ())
        });
    }

    fn notify_task_overdue(&self, id: &str, session: &styr_core::ids::SessionId) {
        let Ok(r) = self.task_record(id) else {
            return;
        };
        let message = format!("Human task {id} is overdue. {}", r.answer_excerpt());
        if let Err(error) = self.send_prompt(
            session,
            &message,
            "cli".into(),
            Some(format!("task-overdue-{id}")),
        ) {
            tracing::debug!(task = id, %error, "could not notify task poster");
        }
    }

    fn notify_task_with(
        &self,
        id: &str,
        send: impl FnOnce(&styr_core::ids::SessionId, &str) -> Result<()>,
    ) {
        let _notify = self.tasks.notifying.lock().unwrap();
        let operation = self.tasks.operation.lock().unwrap();
        let Ok(mut r) = self.task_record(id) else {
            self.remove_pending(id);
            return;
        };
        if !r.is_human_task() {
            return;
        }
        let count = self.task_count(&r, false);
        if self.close_observed(&mut r, count).is_err() {
            return;
        }
        let state = r.progress(count).state;
        if let Some(session) = r
            .notify_session()
            .filter(|_| !r.notified && !r.notify_failed)
        {
            if self.summary(&session).is_ok_and(|s| {
                s.is_none_or(|s| !s.shared || s.status == styr_core::SessionStatus::Done)
            }) {
                r.notify_failed = true;
                if self.save_deck(&r).is_err() {
                    return;
                }
                self.remove_pending(id);
            }
        }
        if state == DeckState::Open {
            return;
        }
        if r.returned.as_ref().is_some_and(|returned| {
            r.options().notify.is_none()
                && now_ms().saturating_sub(returned.at_ms) < RETURN_READ_GRACE.as_millis() as i64
        }) {
            return; // The poster may still be in `styr task wait`; a later pass sends it.
        }
        drop(operation);
        if let Some(session) = r
            .notify_session()
            .filter(|_| !r.notified && !r.notify_failed)
        {
            let message = match state {
                DeckState::Done => format!("Human task {id} is done. {}", r.answer_excerpt()),
                DeckState::Cancelled => match &r.returned {
                    Some(returned) => return_message(&r, returned),
                    None => format!("Human task {id} was cancelled."),
                },
                DeckState::Expired => format!("Human task {id} expired."),
                DeckState::Open => unreachable!(),
            };
            let terminal = self.summary(&session).is_ok_and(|s| {
                s.is_none_or(|s| !s.shared || s.status == styr_core::SessionStatus::Done)
            });
            let delivered = !terminal && send(&session, &message).is_ok();
            let _operation = self.tasks.operation.lock().unwrap();
            // Sending can block, and another operation may have updated the
            // record in the meantime. Merge only the notification metadata.
            let Ok(mut fresh) = self.task_record(id) else {
                self.remove_pending(id);
                return;
            };
            if !fresh.notified && !fresh.notify_failed {
                if !terminal {
                    fresh.notify_attempts = fresh.notify_attempts.saturating_add(1);
                }
                fresh.notified = delivered;
                fresh.notify_failed =
                    terminal || (!delivered && fresh.notify_attempts >= MAX_NOTIFY_ATTEMPTS);
                if self.save_deck(&fresh).is_err() {
                    return;
                }
            }
            if !fresh.notified && !fresh.notify_failed {
                return; // Retry transient failures on the next pass.
            }
        }
        self.remove_pending(id);
    }

    fn remove_pending(&self, id: &str) {
        if let Some(ids) = self.tasks.pending.lock().unwrap().as_mut() {
            ids.remove(id);
        }
    }

    pub(crate) fn notify_completed_tasks(&self) {
        if self.init_pending().is_ok() {
            let ids = self
                .tasks
                .pending
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_default();
            for id in ids {
                self.notify_task(&id);
            }
        }
        let now = now_ms();
        {
            let mut last = self.tasks.last_prune.lock().unwrap();
            if last.is_some_and(|last| now - last < 86400_000) {
                return;
            }
            *last = Some(now);
        }
        self.prune_tasks(now);
    }

    fn prune_tasks(&self, now: i64) {
        let _operation = self.tasks.operation.lock().unwrap();
        let Ok(records) = self.task_records() else {
            return;
        };
        let Ok(dir) = self.decks_dir() else {
            return;
        };
        for mut r in records.into_iter().filter(|r| r.is_human_task()) {
            let state = r.progress(self.task_count(&r, false)).state;
            if state == DeckState::Open {
                continue;
            }
            // A stop or a store error right after a return can leave its claim.
            if r.returned.is_some()
                && self
                    .lock()
                    .store
                    .clear_claim(r.claim_kind(), &r.id)
                    .is_ok_and(|cleared| cleared)
            {
                self.tasks_queue_changed();
            }
            let closed = r.closed_ms.unwrap_or_else(|| {
                if state == DeckState::Expired {
                    r.expiry_ms()
                } else if state == DeckState::Done && r.task.is_none() {
                    self.legacy_task_answers(&r, false)
                        .2
                        .unwrap_or(now)
                        .min(now)
                } else {
                    let file = if state == DeckState::Cancelled {
                        dir.join(format!("{}.json", r.id))
                    } else {
                        r.folder.join("answers.jsonl")
                    };
                    std::fs::metadata(file)
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|t| (t.as_millis() as i64).min(now))
                        .unwrap_or(now)
                }
            });
            if now.saturating_sub(closed) >= RETAIN_MS
                && (r.notify_session().is_none() || r.notified || r.notify_failed)
                && !r.posting.as_ref().is_some_and(|p| p.has_pending_callback())
            {
                // Clear the claim (and its cascading notes) before unlinking
                // the record. A store error must not leave an orphan claim.
                let Ok(cleared) = self.lock().store.clear_claim(r.claim_kind(), &r.id) else {
                    continue;
                };
                if r.posting.is_some()
                    && let Err(error) = self.remove_posted_folder(&r.id)
                {
                    tracing::warn!(task = %r.id, %error, "could not prune posted task folder");
                    continue;
                }
                let removed = std::fs::remove_file(dir.join(format!("{}.json", r.id))).is_ok();
                if removed {
                    self.remove_pending(&r.id);
                    self.tasks.counts.lock().unwrap().remove(&r.id);
                }
                if cleared || removed {
                    self.tasks_queue_changed();
                }
            } else if r.closed_ms.is_none() {
                r.closed_ms = Some(closed);
                r.closed_state = Some(state);
                if self.save_deck(&r).is_ok() {
                    self.task_closed(&r);
                }
            }
        }
    }

    pub(super) fn cancel_task(
        self: &std::sync::Arc<Self>,
        id: &str,
        actor: LocalCaller<'_>,
    ) -> Result<TaskSummary> {
        let launch = actor.launch()?;
        let operation = self.tasks.operation.lock().unwrap();
        let mut r = self.task_record(id)?;
        let count = self.task_count(&r, true);
        let mut reader = TaskReader::Owner;
        if let Some(launch) = launch {
            let caller = self.task_caller(launch).context(
                "no active caller session; run this from the posting agent session or your own terminal"
            )?;
            let g = self.lock();
            let same_session = r.poster_session.as_ref() == Some(&caller.id);
            let allowed = if g.store.team_mode()? == Mode::Team {
                if let Some(person) = g.store.session_started_by(&caller.id)? {
                    let p = g.store.person(&person)?.context("unknown poster")?;
                    p.role == Role::Owner
                        || (p.role >= Role::Member
                            && (same_session || r.poster.as_deref() == Some(&person)))
                } else {
                    same_session
                }
            } else {
                same_session
            };
            ensure!(
                allowed,
                "only the owner or poster can cancel; run this from the posting agent session or your own terminal"
            );
            reader = TaskReader::Session(caller.id.clone());
        }
        ensure!(
            r.progress(count).state == DeckState::Open,
            "task is already closed"
        );
        if r.task.is_none() {
            self.cancel_deck_record(id)?;
            self.tasks_queue_changed();
        } else {
            self.cancel_task_record(&mut r)?;
        }
        drop(operation);
        self.task_status_with_path(id, &reader)
            .map(|(summary, _)| summary)
    }

    fn cancel_task_record(&self, r: &mut Record<TaskItem>) -> Result<()> {
        r.cancelled = true;
        r.closed_state = Some(DeckState::Cancelled);
        r.closed_ms = Some(now_ms());
        self.save_deck(r)?;
        self.task_closed(r);
        Ok(())
    }

    /// Close an agent's open task as returned for revision. The reason goes back to
    /// the session that posted it: through its `styr task wait`, or as a prompt.
    /// Only the owner may: the text can end up steering that session.
    pub(crate) fn return_task(
        self: &Arc<Self>,
        id: &str,
        reason: &str,
        actor: ClaimActor<'_>,
    ) -> Result<TaskSummary> {
        let reason = return_reason(reason)?;
        let device_name = match &actor {
            ClaimActor::Device(device) => self.deck_device_name(device),
            ClaimActor::LocalOwner => "the owner".into(),
        };
        self.init_pending()?;
        let operation = self.tasks.operation.lock().unwrap();
        let mut r = self.task_record(id)?;
        let count = self.task_count(&r, true);
        let mut audit = None;
        let by = {
            let g = self.lock();
            let team = g.store.team_mode()? == Mode::Team;
            let person = match &actor {
                ClaimActor::Device(device) if team => {
                    let p = g
                        .store
                        .person_for_device(device)?
                        .context("device not linked")?;
                    ensure!(!g.store.reauth_required(device)?, "sign-in required");
                    Some(p)
                }
                ClaimActor::LocalOwner if team => Self::task_queue_owner(&g.store)?,
                _ => None,
            };
            // The owner's own terminal may close any task, as `styr task cancel` can.
            if let ClaimActor::Device(device) = &actor {
                ensure!(r.visible(&g.store, person.as_ref())?, "no task");
                ensure!(
                    person.as_ref().is_none_or(|p| p.role == Role::Owner),
                    "only the owner can return a task for revision"
                );
                let grant = r.active_claim(&g.store)?.and_then(|claim| claim.coverage);
                (_, audit) = Self::covered_task_answer(
                    &g.store,
                    person.as_ref(),
                    grant.as_ref(),
                    id,
                    device,
                )?;
            }
            person.map_or(device_name, |p| p.name)
        };
        // The last answer may already be in the log: then the task is done.
        self.close_observed(&mut r, count)?;
        ensure!(
            r.progress(count).state == DeckState::Open,
            "task is already closed"
        );
        ensure!(
            r.can_return(),
            "only a compare, form or approve task posted by an agent session can be returned for revision"
        );
        r.returned = Some(TaskReturn {
            reason,
            by,
            at_ms: now_ms(),
        });
        // One atomic save closes the task and records the reason, so a restart
        // from here on still finds the poster to notify.
        self.cancel_task_record(&mut r)?;
        // The task is closed whatever happens here; `prune_tasks` retries it.
        let cleared = self.lock().store.clear_claim(r.claim_kind(), &r.id);
        match cleared {
            Ok(true) => self.tasks_queue_changed(),
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(task = %r.id, %error, "could not clear a returned task's claim");
            }
        }
        if let Some(ids) = self.tasks.pending.lock().unwrap().as_mut() {
            ids.insert(r.id.clone());
        }
        let summary = r.summary_with_count(&self.lock().store, count)?;
        drop(operation);
        if let Some(audit) = audit {
            self.audit(audit);
        }
        if r.options().notify.is_some() {
            self.schedule_notify(id);
        } else if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let daemon = self.clone();
            let id = id.to_owned();
            runtime.spawn(async move {
                tokio::time::sleep(RETURN_READ_GRACE).await;
                let _ = tokio::task::spawn_blocking(move || daemon.notify_task(&id)).await;
            });
        }
        Ok(summary)
    }

    /// `styr task wait` in the posting session says it showed the return, so it
    /// needs no prompt about it as well (unless it asked for one with `--notify`).
    /// A status read alone doesn't count: an older CLI drops the reason.
    pub(super) fn note_return_read(&self, id: &str, pid: Option<u32>) {
        let TaskReader::Session(session) = self.task_reader(pid) else {
            return;
        };
        let _operation = self.tasks.operation.lock().unwrap();
        let Ok(mut r) = self.task_record(id) else {
            return;
        };
        if r.returned.is_none()
            || r.notified
            || r.notify_failed
            || r.options().notify.is_some()
            || r.poster_session != Some(session)
        {
            return;
        }
        r.notified = true;
        if self.save_deck(&r).is_ok() {
            self.remove_pending(id);
        }
    }

    pub(crate) async fn push_task(self: &std::sync::Arc<Self>, summary: &TaskSummary) {
        if summary.state != DeckState::Open {
            return;
        }
        let d = self.clone();
        let id = summary.id.clone();
        let deck = tokio::task::spawn_blocking(move || {
            d.task_claim_kind(&id).ok() == Some(ClaimKind::Deck)
        })
        .await
        .unwrap_or(false);
        let route = serde_json::to_string(&summary.route).unwrap_or_default();
        let key = format!(
            "{}-{}",
            if deck { "deck" } else { "task" },
            route_hash(&route)
        );
        let Some(batch) = self.enqueue_task_push(&key, summary) else {
            return;
        };
        tokio::time::sleep(std::time::Duration::from_secs(120)).await;
        self.push_task_batch(&key, batch.take(), deck).await;
    }

    // The first post starts a timer; subsequent posts join the same batch.
    fn enqueue_task_push(&self, key: &str, summary: &TaskSummary) -> Option<TaskPushBatch<'_>> {
        let mut pushes = self.tasks.pushes.lock().unwrap();
        if let Some(batch) = pushes.get_mut(key) {
            batch.push(summary.clone());
            None
        } else {
            pushes.insert(key.to_owned(), vec![summary.clone()]);
            Some(TaskPushBatch {
                tasks: &self.tasks,
                key: key.to_owned(),
                armed: true,
            })
        }
    }

    pub(crate) fn can_receive_task_push(
        &self,
        device: &str,
        id: &str,
        deadline: bool,
    ) -> Result<bool> {
        self.task_push_recipient(device, id, false, deadline)
    }

    pub(crate) fn can_receive_post_push(&self, device: &str, id: &str) -> bool {
        self.task_push_recipient(device, id, true, false)
            .unwrap_or(false)
    }

    fn task_push_recipient(
        &self,
        device: &str,
        id: &str,
        post: bool,
        deadline: bool,
    ) -> Result<bool> {
        let r = self.task_record(id)?;
        let count = self.task_count(&r, false);
        let g = self.lock();
        let Some(person) = g.store.active_phone_person(device)? else {
            return Ok(false);
        };
        if g.store.team_mode()? == Mode::Team && g.store.reauth_required(device)? {
            return Ok(false);
        }
        if (post || (deadline && r.active_claim(&g.store)?.is_none()))
            && r.sender.is_some()
            && r.sender.as_deref() == person.as_ref().map(|p| p.id.as_str())
            && !matches!(r.options().route, TaskRoute::Person(ref recipient)
                if r.sender.as_deref() == Some(recipient.as_str()))
            && r.options().route != TaskRoute::Me
        {
            return Ok(false);
        }
        if let Some(grant) = r.active_claim(&g.store)?.and_then(|claim| claim.coverage) {
            return Ok(r.progress(count).state == DeckState::Open
                && person.as_ref().is_some_and(|p| p.id == grant.cover_id));
        }
        Ok(r.progress(count).state == DeckState::Open
            && person.as_ref().is_none_or(|p| p.role >= Role::Member)
            && r.visible(&g.store, person.as_ref())?)
    }
}
/// Offered to the owner only, as `return_task` requires.
fn returnable(
    r: &Record<TaskItem>,
    summary: &TaskSummary,
    person: Option<&Person>,
) -> Option<bool> {
    (summary.state == DeckState::Open
        && r.can_return()
        && person.is_none_or(|p| p.role == Role::Owner))
    .then_some(true)
}

/// One line without control characters: it's printed in terminals and prompts.
fn return_reason(reason: &str) -> Result<String> {
    let reason = reason
        .split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    ensure!(!reason.is_empty(), "say what to revise");
    ensure!(
        reason.chars().count() <= MAX_RETURN_REASON,
        "keep the reason to {MAX_RETURN_REASON} characters"
    );
    Ok(reason)
}

fn return_message(r: &Record<TaskItem>, returned: &TaskReturn) -> String {
    format!(
        "Human task {id} ({title}) was returned for revision by {by}. Reason: {reason}\n\
         Post the revised version from a new folder with: styr task <folder> --type {kind} --replaces {id}",
        id = r.id,
        title = Value::from(r.title.as_str()),
        by = returned.by,
        reason = Value::from(returned.reason.as_str()),
        kind = r.options().kind.name(),
    )
}

fn route_hash(route: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    route.hash(&mut hash);
    format!("{:016x}", hash.finish())
}
pub(crate) fn task_notification(
    summary: &TaskSummary,
    count: usize,
    collapse_id: &str,
    deck: bool,
) -> crate::push::Notification {
    crate::push::Notification {
        title: "Styrman".into(),
        body: format!("{count} tasks"),
        session: None,
        category: Some(if deck { "DECK" } else { "TASK" }),
        collapse_id: Some(collapse_id.into()),
        request: Some(summary.id.clone()),
    }
}

pub(crate) fn task_handoff_notification(id: &str) -> crate::push::Notification {
    crate::push::Notification {
        title: "Styrman".into(),
        body: "A task was handed to you".into(),
        session: None,
        category: Some("TASK"),
        collapse_id: Some(format!("task-handoff-{id}")),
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
            replaces: None,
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
            assert!(
                d.task_answer(&task.id, answer("one", Value::Null), "phone", None)
                    .is_err()
            );
            assert_eq!(d.task_status(&task.id).unwrap().state, DeckState::Done);
            let log = std::fs::read_to_string(path.join("answers.jsonl")).unwrap();
            assert_eq!(log.lines().count(), 1);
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
        let member = {
            let mut g = d.lock();
            g.store.set_team_mode(Mode::Team).unwrap();
            g.store.set_meta("tasks_agents_to_people", "on").unwrap();
            g.store
                .add_person("owner", "Owner", Role::Owner, 0)
                .unwrap();
            let member = g
                .store
                .add_person("member", "Member", Role::Member, 0)
                .unwrap();
            g.store
                .add_workspace(
                    "private",
                    "Private",
                    &root.path().canonicalize().unwrap(),
                    0,
                )
                .unwrap();
            g.store
                .add_workspace("public", "Public", &path.canonicalize().unwrap(), 0)
                .unwrap();
            for id in ["owner", "member"] {
                g.store
                    .set_workspace_person("public", id, false, false)
                    .unwrap();
            }
            member
        };
        let routed = d
            .create_task(
                &path,
                TaskOptions {
                    route: TaskRoute::Team("public".into()),
                    ..options(TaskType::Approve)
                },
                labels(),
            )
            .unwrap();
        assert!(d.task_detail(&routed.id, Some(&member)).is_ok());
        assert!(d.task_asset(&routed.id, 0, 0, Some(&member)).is_err());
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
    fn coverage_for_a_task_matches_the_claim_list_and_keeps_owner_access() {
        let (root, d) = setup();
        let cover = {
            let mut g = d.lock();
            g.store.set_team_mode(Mode::Team).unwrap();
            g.store.set_meta("tasks_agents_to_people", "on").unwrap();
            let members = [
                g.store.add_person("a", "Anna", Role::Member, 0).unwrap(),
                g.store.add_person("b", "Bo", Role::Member, 0).unwrap(),
                g.store
                    .add_person("owner", "Owner", Role::Owner, 0)
                    .unwrap(),
            ];
            g.store
                .add_workspace("team", "Team", root.path(), 0)
                .unwrap();
            for member in &members {
                g.store
                    .insert_paired_device(&member.id, &member.name, &[], 0, Some(&member.id))
                    .unwrap();
                g.store
                    .set_workspace_person("team", &member.id, false, false)
                    .unwrap();
            }
            members[1].clone()
        };
        let path = folder(
            root.path(),
            "covered",
            json!([{"id":"x","a":{"text":"A"},"b":{"text":"B"}}]),
        );
        let task = d
            .create_task(
                &path,
                TaskOptions {
                    kind: TaskType::Compare,
                    route: TaskRoute::Team("team".into()),
                    due_ms: None,
                    notify: None,
                    replaces: None,
                },
                labels(),
            )
            .unwrap();
        d.claim_task(ClaimActor::Device("a"), task.id.clone())
            .unwrap();
        d.grant_claim_coverage(
            "a",
            styr_core::team::SetClaimCoverage {
                claimer_id: "a".into(),
                cover_id: "b".into(),
                expires_ms: now_ms() + 1_800_000,
            },
        )
        .unwrap();
        let claim = d
            .task_detail(&task.id, Some(&cover))
            .unwrap()
            .summary
            .claim
            .unwrap();
        assert_eq!(
            claim.coverage.as_ref().map(|grant| grant.cover_id.as_str()),
            Some("b")
        );
        assert_eq!(d.list_claims("b", true).unwrap().claims, [claim.clone()]);
        assert_eq!(d.list_claims("a", true).unwrap().claims, [claim.clone()]);
        assert_eq!(d.list_claims("owner", true).unwrap().claims, [claim]);
        assert!(d.list_claims("b", false).unwrap().claims.is_empty());
        let owner = d.lock().store.person("owner").unwrap().unwrap();
        assert_eq!(
            d.task_answer(&task.id, answer("x", json!("a")), "owner", Some(&owner))
                .unwrap()
                .state,
            DeckState::Done
        );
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
            g.store.set_meta("tasks_agents_to_people", "on").unwrap();
            for p in [&owner, &ann, &bo] {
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
                replaces: None,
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
        assert_eq!(
            queue(&owner).into_iter().collect::<HashSet<_>>(),
            HashSet::from([team.id.clone(), mine.id.clone(), later.id.clone()])
        );
        assert_eq!(
            queue(&ann),
            vec![named.id.clone(), team.id.clone(), later.id.clone()]
        );
        assert_eq!(queue(&bo), vec![team.id.clone(), later.id.clone()]);
        assert!(queue(&outsider).is_empty());
        assert!(!d.can_receive_post_push("owner", &team.id));
        assert!(d.can_receive_post_push("ann", &team.id));
        assert!(!d.can_receive_task_push("owner", &team.id, true).unwrap());
        assert!(d.can_receive_task_push("ann", &team.id, true).unwrap());
        assert!(!d.can_receive_task_push("other", &team.id, true).unwrap());
        let _team_batch = d.enqueue_task_push("team", &team).unwrap();
        assert!(d.enqueue_task_push("team", &later).is_none());
        let _named_batch = d.enqueue_task_push("named", &named).unwrap();
        assert_eq!(d.tasks.pushes.lock().unwrap()["team"].len(), 2);
        assert_eq!(d.tasks.pushes.lock().unwrap()["named"].len(), 1);
        assert!(d.can_receive_task_push("ann", &named.id, false).unwrap());
        assert!(!d.can_receive_task_push("bo", &named.id, false).unwrap());
        assert!(!d.can_receive_task_push("other", &team.id, false).unwrap());
        assert!(d.task_detail(&named.id, Some(&bo)).is_err());
        assert!(
            d.task_answer(&team.id, answer("x", json!("a")), "other", Some(&outsider))
                .is_err()
        );
        let barrier = std::sync::Barrier::new(2);
        let run = |p: &Person| {
            barrier.wait();
            d.claim_item(
                &p.id,
                ClaimItemRequest {
                    item_kind: ClaimKind::Task,
                    item_id: later.id.clone(),
                },
            )
        };
        let race = std::thread::scope(|scope| {
            let one = scope.spawn(|| run(&ann));
            let two = scope.spawn(|| run(&bo));
            (one.join().unwrap(), two.join().unwrap())
        });
        assert_eq!(usize::from(race.0.is_ok()) + usize::from(race.1.is_ok()), 1);
        let winner = race.0.or(race.1).unwrap().claimed_by;
        d.unclaim_item(
            &winner,
            UnclaimItemRequest {
                item_kind: ClaimKind::Task,
                item_id: later.id.clone(),
            },
        )
        .unwrap();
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
        assert!(!d.can_receive_task_push("ann", &team.id, false).unwrap());
        assert!(d.can_receive_task_push("bo", &team.id, false).unwrap());
        assert!(!d.can_receive_task_push("ann", &team.id, true).unwrap());
        assert!(d.can_receive_task_push("bo", &team.id, true).unwrap());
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
        assert!(!d.can_receive_task_push("ann", &named.id, false).unwrap());
        let log = std::fs::read_to_string(root.path().join("named/answers.jsonl")).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&log).unwrap()["by"], "Ann");
        let n = task_notification(&named, 1, "batch", false);
        assert_eq!(
            n.payload(),
            json!({"aps":{"alert":{"title":"Styrman","body":"1 tasks"},"sound":"default","category":"TASK"},"request":named.id})
        );
        assert_eq!(
            task_handoff_notification(&team.id).payload(),
            json!({"aps":{"alert":{"title":"Styrman","body":"A task was handed to you"},"sound":"default","category":"TASK"},"request":team.id})
        );
        assert!(d.can_receive_brief_push("owner").unwrap());
        assert!(d.can_receive_brief_push("ann").unwrap());
        assert!(d.direct_push_allowed("owner", Some("BRIEF")));
        assert!(d.direct_push_allowed("ann", Some("BRIEF")));
        assert!(d.direct_push_allowed("ann", Some("TASK")));
    }

    #[test]
    fn members_get_only_their_open_tasks_in_morning_pushes() {
        let (root, d) = setup();
        {
            let mut g = d.lock();
            g.store.set_team_mode(Mode::Team).unwrap();
            for (id, role) in [
                ("owner", Role::Owner),
                ("member", Role::Member),
                ("approver", Role::Approver),
                ("viewer", Role::Viewer),
                ("empty", Role::Member),
            ] {
                g.store.add_person(id, id, role, 0).unwrap();
                g.store
                    .insert_paired_device(id, id, &[], 0, Some(id))
                    .unwrap();
            }
            g.store.add_workspace("w", "Work", root.path(), 0).unwrap();
            for id in ["owner", "member", "approver", "viewer"] {
                g.store.set_workspace_person("w", id, false, false).unwrap();
            }
            g.store.set_meta("tasks_agents_to_people", "on").unwrap();
        }
        let legacy = folder(root.path(), "deck", json!([{"id":"x","image":"x.png"}]));
        d.create_deck(&legacy, labels()).unwrap();
        let path = folder(
            root.path(),
            "tasks",
            json!([{"id":"x","a":{"text":"A"},"b":{"text":"B"}}]),
        );
        let team = d
            .create_task(
                &path,
                TaskOptions {
                    route: TaskRoute::Team("w".into()),
                    ..options(TaskType::Compare)
                },
                labels(),
            )
            .unwrap();
        let owner_only = d
            .create_task(&path, options(TaskType::Compare), labels())
            .unwrap();
        let briefs: HashMap<_, _> = d
            .briefs_for_push()
            .unwrap()
            .into_iter()
            .map(|(id, brief)| (id.unwrap(), brief))
            .collect();
        assert_eq!(briefs.len(), 3);
        assert!(!briefs["owner"].waiting.is_empty());
        assert!(briefs["owner"].tasks.iter().any(|t| t.id == owner_only.id));
        for id in ["member", "approver"] {
            let brief = &briefs[id];
            assert_eq!(plain(&brief.tasks), vec![team.clone()]);
            assert!(brief.waiting.is_empty());
            assert!(brief.worked.is_empty());
            assert!(brief.broke.is_empty());
            assert!(brief.jobs.is_empty());
            assert!(brief.nights.is_empty());
            assert!(d.direct_push_allowed(id, Some("BRIEF")));
        }
        assert!(!d.direct_push_allowed("viewer", Some("BRIEF")));
        assert!(!d.direct_push_allowed("missing", Some("BRIEF")));
        d.lock().store.revoke_device("member").unwrap();
        assert!(!d.direct_push_allowed("member", Some("BRIEF")));
    }

    #[test]
    fn owner_agent_posting_to_self_still_pushes() {
        let (root, d) = setup();
        {
            let mut g = d.lock();
            g.store.set_team_mode(Mode::Team).unwrap();
            g.store
                .add_person("owner", "Owner", Role::Owner, 0)
                .unwrap();
            g.store
                .insert_paired_device("owner", "Owner", &[], 0, Some("owner"))
                .unwrap();
            g.store.add_workspace("w", "Work", root.path(), 0).unwrap();
            g.store
                .set_workspace_person("w", "owner", false, false)
                .unwrap();
            g.store.set_meta("tasks_agents_to_people", "on").unwrap();
        }
        let native = NativeSessionRef::new(AgentKind::Claude, "owner-agent");
        d.ingest(
            &SessionUpdate::for_native(native.clone()),
            EventSource::Daemon,
            vec![],
        )
        .unwrap();
        let session = d.set_sharing(&native, true).unwrap();
        d.terminals.link_pending(&session, "owner-launch");
        d.lock()
            .store
            .set_session_started_by(&session, Some("owner"))
            .unwrap();
        let path = folder(
            root.path(),
            "self",
            json!([{"id":"x","a":{"text":"A"},"b":{"text":"B"}}]),
        );
        for (route, expected) in [
            (TaskRoute::Me, true),
            (TaskRoute::Person("owner".into()), true),
            (TaskRoute::Team("w".into()), false),
        ] {
            let task = d
                .create_task_as(
                    &path,
                    TaskOptions {
                        route,
                        ..options(TaskType::Compare)
                    },
                    labels(),
                    LocalCaller::Owner(Some("owner-launch")),
                )
                .unwrap();
            assert_eq!(
                d.task_record(&task.id).unwrap().sender.as_deref(),
                Some("owner")
            );
            assert_eq!(d.can_receive_post_push("owner", &task.id), expected);
        }
    }

    #[tokio::test]
    async fn aborted_coalescing_timer_releases_route_for_next_post() {
        let (root, d) = setup();
        let path = folder(
            root.path(),
            "push",
            json!([{"id":"x","a":{"text":"A"},"b":{"text":"B"}}]),
        );
        let task = d
            .create_task(&path, options(TaskType::Compare), labels())
            .unwrap();
        let key = format!(
            "task-{}",
            route_hash(&serde_json::to_string(&task.route).unwrap())
        );
        let daemon = d.clone();
        let summary = task.clone();
        let timer = tokio::spawn(async move { daemon.push_task(&summary).await });
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !d.tasks.pushes.lock().unwrap().contains_key(&key) {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert!(d.enqueue_task_push(&key, &task).is_none());
        timer.abort();
        assert!(timer.await.unwrap_err().is_cancelled());
        assert!(!d.tasks.pushes.lock().unwrap().contains_key(&key));
        let replacement = d.enqueue_task_push(&key, &task).unwrap();
        assert_eq!(replacement.take(), vec![task]);
        assert!(!d.tasks.pushes.lock().unwrap().contains_key(&key));
    }

    /// Queue entries without the per-viewer link fields, to compare with tasks.
    fn plain(tasks: &[TaskSummary]) -> Vec<TaskSummary> {
        tasks
            .iter()
            .cloned()
            .map(|mut t| {
                t.shareable = None;
                t.shared = None;
                t.returnable = None;
                t
            })
            .collect()
    }

    #[test]
    fn open_queue_scan_does_not_wait_for_operation_mutex() {
        let (root, d) = setup();
        let path = folder(
            root.path(),
            "queue",
            json!([{"id":"x","a":{"text":"A"},"b":{"text":"B"}}]),
        );
        let task = d
            .create_task(&path, options(TaskType::Compare), labels())
            .unwrap();
        let operation = d.tasks.operation.lock().unwrap();
        let daemon = d.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || tx.send(daemon.task_queue(None, false)).unwrap());
        let result = rx.recv_timeout(std::time::Duration::from_secs(5));
        drop(operation);
        reader.join().unwrap();
        assert_eq!(
            plain(&result.expect("queue blocked on operation").unwrap()),
            vec![task]
        );
    }

    #[test]
    fn queue_persists_observed_completion_without_reopening_after_log_edit() {
        let (root, d) = setup();
        let path = folder(
            root.path(),
            "queue-closed",
            json!([{"id":"x","a":{"text":"A"},"b":{"text":"B"}}]),
        );
        let task = d
            .create_task(&path, options(TaskType::Compare), labels())
            .unwrap();
        std::fs::write(
            path.join("answers.jsonl"),
            r#"{"id":"x","answer":"b","at":"t","by":"human"}"#,
        )
        .unwrap();
        assert_eq!(d.task_queue(None, false).unwrap()[0].state, DeckState::Done);
        assert_eq!(
            d.task_record(&task.id).unwrap().closed_state,
            Some(DeckState::Done)
        );
        std::fs::write(path.join("answers.jsonl"), "").unwrap();
        assert_eq!(d.task_queue(None, false).unwrap()[0].state, DeckState::Done);
    }

    #[test]
    fn live_session_prompt_failure_is_bounded_and_task_can_be_pruned() {
        let (root, d) = setup();
        let native = NativeSessionRef::new(AgentKind::Codex, "fake-codex");
        d.ingest(
            &SessionUpdate::for_native(native.clone()),
            EventSource::Daemon,
            vec![],
        )
        .unwrap();
        let session = d.set_sharing(&native, true).unwrap();
        d.terminals.link(&session, "fake-launch");
        let path = folder(
            root.path(),
            "retry",
            json!([{"id":"x","a":{"text":"A"},"b":{"text":"B"}}]),
        );
        let task = d
            .create_task_as(
                &path,
                TaskOptions {
                    notify: Some(session.clone()),
                    ..options(TaskType::Compare)
                },
                labels(),
                LocalCaller::Owner(Some("fake-launch")),
            )
            .unwrap();
        // The session is still shared and nonterminal but lost its prompt-capable wrapper.
        d.terminals.unlink(&session);
        let summary = d.summary(&session).unwrap().unwrap();
        assert!(summary.shared && summary.status != styr_core::SessionStatus::Done);
        assert!(!summary.accepts_prompts);
        std::fs::write(
            path.join("answers.jsonl"),
            r#"{"id":"x","answer":"b","at":"t","by":"human"}"#,
        )
        .unwrap();
        for attempt in 1..=MAX_NOTIFY_ATTEMPTS {
            d.notify_task(&task.id);
            let r = d.task_record(&task.id).unwrap();
            assert_eq!(r.notify_attempts, attempt);
            assert!(!r.notified);
            assert_eq!(r.notify_failed, attempt == MAX_NOTIFY_ATTEMPTS);
            assert_eq!(
                d.tasks
                    .pending
                    .lock()
                    .unwrap()
                    .as_ref()
                    .unwrap()
                    .contains(&task.id),
                attempt < MAX_NOTIFY_ATTEMPTS
            );
        }
        d.notify_task_with(&task.id, |_, _| panic!("sixth attempt"));
        let mut r = d.task_record(&task.id).unwrap();
        r.closed_ms = Some(now_ms() - RETAIN_MS - 1);
        d.save_deck(&r).unwrap();
        d.prune_tasks(now_ms());
        assert!(d.task_record(&task.id).is_err());
    }

    #[test]
    fn notification_merges_into_fresh_record_after_send() {
        let (root, d) = setup();
        let native = NativeSessionRef::new(AgentKind::Claude, "fake-merge");
        d.ingest(
            &SessionUpdate::for_native(native.clone()),
            EventSource::Daemon,
            vec![],
        )
        .unwrap();
        let session = d.set_sharing(&native, true).unwrap();
        d.terminals.link_pending(&session, "fake-launch");
        let path = folder(
            root.path(),
            "merge",
            json!([{"id":"x","a":{"text":"A"},"b":{"text":"B"}}]),
        );
        let task = d
            .create_task_as(
                &path,
                TaskOptions {
                    notify: Some(session.clone()),
                    ..options(TaskType::Compare)
                },
                labels(),
                LocalCaller::Owner(Some("fake-launch")),
            )
            .unwrap();
        std::fs::write(
            path.join("answers.jsonl"),
            r#"{"id":"x","answer":"b","at":"t","by":"human"}"#,
        )
        .unwrap();
        // Simulate an independent record update while send_prompt is outside operation.
        d.notify_task_with(&task.id, |_, _| {
            let _operation = d.tasks.operation.try_lock().expect("send held operation");
            let mut r = d.task_record(&task.id).unwrap();
            r.closed_ms = Some(123);
            r.title = "updated during send".into();
            d.save_deck(&r)
        });
        let r = d.task_record(&task.id).unwrap();
        assert!(r.notified);
        assert!(!r.notify_failed);
        assert_eq!(r.closed_ms, Some(123));
        assert_eq!(r.title, "updated during send");
    }

    #[tokio::test]
    async fn completion_notifies_once_even_when_the_poster_edits_the_log() {
        use styr_core::ipc::{Request, Response};
        let (root, d) = setup();
        let native = NativeSessionRef::new(AgentKind::Claude, "fake");
        d.ingest(
            &SessionUpdate::for_native(native.clone()),
            EventSource::Daemon,
            vec![],
        )
        .unwrap();
        let session = d.set_sharing(&native, true).unwrap();
        d.terminals.link_pending(&session, "fake-launch");
        let path = folder(
            root.path(),
            "notify",
            json!([{"id":"x","a":{"text":"A"},"b":{"text":"B"}}]),
        );
        let create = |launch_id| Request::HumanTaskCreate {
            folder: path.clone(),
            options: TaskOptions {
                notify: Some(session.clone()),
                ..options(TaskType::Compare)
            },
            labels: labels(),
            launch_id,
        };
        assert!(!matches!(
            d.handle_as_test_owner(create(None)).await,
            Response::HumanTask { .. }
        ));
        let Response::HumanTask { task, .. } = d
            .handle_as_test_owner(create(Some("fake-launch".into())))
            .await
        else {
            panic!("expected own-session notification");
        };
        let status = || Request::HumanTaskStatus {
            id: task.id.clone(),
        };
        let Response::HumanTask { task: open, .. } = d.handle(status()).await else {
            panic!("status");
        };
        assert_eq!(open.state, DeckState::Open);
        std::fs::write(
            path.join("answers.jsonl"),
            r#"{"id":"x","answer":"b","at":"t","by":"human"}"#,
        )
        .unwrap();
        // The prompt gate can be busy with unrelated work. Status must still
        // finish, and only the background notification worker waits for it.
        let gate = d.prompt_gate.lock().unwrap();
        let response =
            tokio::time::timeout(std::time::Duration::from_secs(1), d.handle(status())).await;
        drop(gate);
        let Response::HumanTask {
            task: done,
            answers_path: Some(answers_path),
        } = response.expect("status must not wait for notify")
        else {
            panic!("status");
        };
        assert_eq!(done.state, DeckState::Done);
        assert_eq!(
            answers_path,
            path.canonicalize().unwrap().join("answers.jsonl")
        );
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while !d.task_record(&task.id).unwrap().notified {
            assert!(
                tokio::time::Instant::now() < deadline,
                "notification was not delivered"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let p = d
            .wait_for_prompt(&session, std::time::Duration::from_secs(2))
            .await
            .unwrap();
        assert!(p.text.contains(&task.id) && p.text.contains("answers.jsonl"));
        assert!(p.text.contains(r#""x": "b""#));
        std::fs::write(path.join("answers.jsonl"), "").unwrap();
        assert!(
            d.task_answer(&task.id, answer("x", json!("a")), "phone", None)
                .is_err()
        );
        assert_eq!(d.task_status(&task.id).unwrap().state, DeckState::Done);
        d.notify_completed_tasks();
        assert!(
            d.wait_for_prompt(&session, std::time::Duration::from_millis(30))
                .await
                .is_none()
        );
    }

    #[test]
    fn ended_and_missing_sessions_are_removed_from_pending() {
        let (root, d) = setup();
        for missing in [false, true] {
            let native = NativeSessionRef::new(AgentKind::Claude, format!("fake-{missing}"));
            let update = SessionUpdate::for_native(native.clone());
            d.ingest(&update, EventSource::Daemon, vec![]).unwrap();
            let session = d.set_sharing(&native, true).unwrap();
            let launch = format!("fake-launch-{missing}");
            d.terminals.link_pending(&session, &launch);
            let path = folder(
                root.path(),
                &format!("notify-{missing}"),
                json!([{"id":"x","a":{"text":"A"},"b":{"text":"B"}}]),
            );
            let task = d
                .create_task_as(
                    &path,
                    TaskOptions {
                        notify: Some(session.clone()),
                        ..options(TaskType::Compare)
                    },
                    labels(),
                    LocalCaller::Owner(Some(&launch)),
                )
                .unwrap();
            assert!(
                d.tasks
                    .pending
                    .lock()
                    .unwrap()
                    .as_ref()
                    .unwrap()
                    .contains(&task.id)
            );
            d.notify_completed_tasks();
            assert!(
                d.tasks
                    .pending
                    .lock()
                    .unwrap()
                    .as_ref()
                    .unwrap()
                    .contains(&task.id)
            );
            if missing {
                d.forget_session(&session).unwrap();
            } else {
                d.ingest(
                    &update,
                    EventSource::Daemon,
                    vec![styr_core::event::EventKind::SessionEnded { reason: None }],
                )
                .unwrap();
            }
            d.notify_completed_tasks();
            assert!(d.task_record(&task.id).unwrap().notify_failed);
            assert_eq!(d.task_status(&task.id).unwrap().state, DeckState::Open);
            d.task_answer(&task.id, answer("x", json!("a")), "phone", None)
                .unwrap();
            assert!(
                !d.tasks
                    .pending
                    .lock()
                    .unwrap()
                    .as_ref()
                    .unwrap()
                    .contains(&task.id)
            );
            d.notify_completed_tasks();
        }
    }

    #[tokio::test]
    async fn deadline_timer_persists_expiry_without_a_queue_read() {
        let (root, d) = setup();
        let path = folder(
            root.path(),
            "expiry",
            json!([{"id":"x","a":{"text":"A"},"b":{"text":"B"}}]),
        );
        let task = d
            .create_task(&path, options(TaskType::Compare), labels())
            .unwrap();
        let mut record = d.task_record(&task.id).unwrap();
        record.created_ms = now_ms() - 7 * 86400_000 + 900;
        d.save_deck(&record).unwrap();

        let mut changes = d.bus.subscribe();
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let timer = tokio::spawn(d.clone().run_task_deadlines(stopped));
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if matches!(
                    changes.recv().await.unwrap(),
                    super::super::BusMsg::HumanTasksChanged
                ) {
                    let saved = d.task_record(&task.id).unwrap();
                    if saved.closed_state == Some(DeckState::Expired) {
                        assert_eq!(saved.closed_ms, Some(record.expiry_ms()));
                        break;
                    }
                }
            }
        })
        .await
        .expect("timer should persist expiry and broadcast the change");
        stop.send(true).unwrap();
        timer.await.unwrap();
    }

    #[test]
    fn expiry_extends_from_due_only_when_later_than_creation() {
        let (root, d) = setup();
        let created = now_ms() - 10 * 86400_000;
        let week = 7 * 86400_000;
        for (i, due) in [None, Some(created - 1), Some(now_ms() + 1_000)]
            .into_iter()
            .enumerate()
        {
            let path = folder(
                root.path(),
                &format!("expiry-{i}"),
                json!([{"id":"x","a":{"text":"A"},"b":{"text":"B"}}]),
            );
            let task = d
                .create_task(
                    &path,
                    TaskOptions {
                        due_ms: due,
                        ..options(TaskType::Compare)
                    },
                    labels(),
                )
                .unwrap();
            let mut r = d.task_record(&task.id).unwrap();
            r.created_ms = created;
            d.save_deck(&r).unwrap();
            assert_eq!(r.expiry_ms(), due.unwrap_or(created).max(created) + week);
            assert_eq!(
                d.task_status(&task.id).unwrap().state,
                if i < 2 {
                    DeckState::Expired
                } else {
                    DeckState::Open
                }
            );
        }
    }

    #[test]
    fn deadline_scan_skips_due_soon_for_short_lead_times_and_closed_tasks() {
        let (root, d) = setup();
        let path = folder(
            root.path(),
            "short-lead",
            json!([{"id":"x","a":{"text":"A"},"b":{"text":"B"}}]),
        );
        let due = now_ms() + HOUR_MS;
        let task = d
            .create_task(
                &path,
                TaskOptions {
                    due_ms: Some(due),
                    ..options(TaskType::Compare)
                },
                labels(),
            )
            .unwrap();
        let (next, notices) = d.scan_task_deadlines(due - 1).unwrap();
        assert_eq!(next, Some(due));
        assert!(notices.is_empty());
        let (_, notices) = d.scan_task_deadlines(due).unwrap();
        assert_eq!(notices.len(), 1);
        assert!(notices[0].deadline == Deadline::Overdue);
        assert!(notices[0].poster.is_none());
        assert_eq!(d.task_status(&task.id).unwrap().state, DeckState::Open);

        let completed = d
            .create_task(
                &folder(
                    root.path(),
                    "answered-offline",
                    json!([{"id":"x","a":{"text":"A"},"b":{"text":"B"}}]),
                ),
                TaskOptions {
                    due_ms: Some(due),
                    ..options(TaskType::Compare)
                },
                labels(),
            )
            .unwrap();
        let r = d.task_record(&completed.id).unwrap();
        std::fs::write(
            r.folder.join("answers.jsonl"),
            r#"{"id":"x","answer":"a","at":"t","by":"human"}"#,
        )
        .unwrap();
        assert!(d.scan_task_deadlines(due).unwrap().1.is_empty());
        assert_eq!(
            d.task_record(&completed.id).unwrap().closed_state,
            Some(DeckState::Done)
        );
    }

    #[test]
    fn answer_excerpt_caps_large_utf8_answers() {
        let (root, d) = setup();
        let path = folder(
            root.path(),
            "long-answer",
            json!([{"id":"x","fields":[{"id":"note","label":"Note","type":"text"}]}]),
        );
        let task = d
            .create_task(&path, options(TaskType::Form), labels())
            .unwrap();
        let value = json!({"note": "📝".repeat(PROMPT_ANSWERS_BYTES)});
        d.task_answer(&task.id, answer("x", value), "phone", None)
            .unwrap();
        let r = d.task_record(&task.id).unwrap();
        let result = r.answer_excerpt();
        let file = r.folder.join("answers.jsonl");
        let prefix = format!("Answers are in {}.", file.display());
        let suffix = format!("\n(more in {})", file.display());
        let excerpt = result
            .strip_prefix(&prefix)
            .unwrap()
            .strip_suffix(&suffix)
            .unwrap();
        assert!(excerpt.len() <= PROMPT_ANSWERS_BYTES);
        assert!(excerpt.len() >= PROMPT_ANSWERS_BYTES - 3);
        assert!(excerpt.contains("📝"));
    }

    #[tokio::test]
    async fn deadline_pushes_and_overdue_poster_prompt_survive_restart_without_repeats() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        std::fs::create_dir(&data).unwrap();
        let (send, mut received) = tokio::sync::mpsc::unbounded_channel();
        let fake_push = move |_: Arc<Daemon>, n: crate::push::Notification| {
            send.send(crate::push::relay_request("fake", "sandbox", &n))
                .unwrap();
        };

        let open = || {
            let d = Daemon::open(Store::open(&data.join("test.db")).unwrap(), vec![]).unwrap();
            d.reload_push(Some(&data)).unwrap();
            d
        };
        let d = open();
        let native = NativeSessionRef::new(AgentKind::Claude, "fake-task-poster");
        d.ingest(
            &SessionUpdate::for_native(native.clone()),
            EventSource::Daemon,
            vec![],
        )
        .unwrap();
        let session = d.set_sharing(&native, true).unwrap();
        d.terminals.link_pending(&session, "fake-launch");
        let path = folder(
            root.path(),
            "due",
            json!([
                {"id":"x","a":{"text":"A"},"b":{"text":"B"}},
                {"id":"y","a":{"text":"A"},"b":{"text":"B"}}
            ]),
        );
        let due = now_ms() + HOUR_MS / 2;
        let task = d
            .create_task_as(
                &path,
                TaskOptions {
                    due_ms: Some(due),
                    notify: Some(session.clone()),
                    ..options(TaskType::Compare)
                },
                labels(),
                LocalCaller::Owner(Some("fake-launch")),
            )
            .unwrap();
        let mut r = d.task_record(&task.id).unwrap();
        r.created_ms -= HOUR_MS;
        d.save_deck(&r).unwrap();
        d.task_answer(&task.id, answer("x", json!("b")), "phone", None)
            .unwrap();

        let (stop, stopped) = tokio::sync::watch::channel(false);
        let timer = tokio::spawn(
            d.clone()
                .run_task_deadlines_with_push(stopped, fake_push.clone()),
        );
        let soon = tokio::time::timeout(Duration::from_secs(3), received.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(soon["category"], "TASK_DUE");
        assert_eq!(soon["request"], task.id);
        assert_eq!(soon["body"], "A task is due in 1 hour");
        assert_eq!(d.scan_task_deadlines(now_ms()).unwrap().0, Some(due));
        assert!(d.scan_task_deadlines(now_ms()).unwrap().1.is_empty());

        // Move the persisted fixture past its deadline and wake the timer.
        {
            let _operation = d.tasks.operation.lock().unwrap();
            let mut r = d.task_record(&task.id).unwrap();
            r.task.as_mut().unwrap().due_ms = Some(now_ms() - 1);
            d.save_deck(&r).unwrap();
        }
        d.tasks_queue_changed();
        let overdue = tokio::time::timeout(Duration::from_secs(3), received.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(overdue["body"], "A task is overdue");
        assert_eq!(overdue["request"], task.id);
        assert_eq!(overdue["category"], "TASK_DUE");
        assert_eq!(overdue["collapse_id"], soon["collapse_id"]);
        let prompt = d
            .wait_for_prompt(&session, Duration::from_secs(3))
            .await
            .unwrap();
        assert!(
            prompt
                .text
                .contains(&format!("Human task {} is overdue.", task.id))
        );
        assert!(
            prompt
                .text
                .contains(&r.folder.join("answers.jsonl").display().to_string())
        );
        assert!(prompt.text.contains(r#""x": "b""#));
        assert_eq!(d.task_status(&task.id).unwrap().state, DeckState::Open);
        stop.send(true).unwrap();
        timer.await.unwrap();
        drop(d);

        let restarted = open();
        let saved = restarted.task_record(&task.id).unwrap();
        assert!(saved.due_soon_sent && saved.overdue_sent);
        assert!(
            restarted
                .scan_task_deadlines(now_ms())
                .unwrap()
                .1
                .is_empty()
        );
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let timer =
            tokio::spawn(restarted.run_task_deadlines_with_push(stopped, fake_push.clone()));
        assert!(
            tokio::time::timeout(Duration::from_millis(100), received.recv())
                .await
                .is_err()
        );
        stop.send(true).unwrap();
        timer.await.unwrap();
    }

    #[test]
    fn cancel_expiry_retention_and_route_limit() {
        let (root, d) = setup();
        let path = folder(
            root.path(),
            "limits",
            json!([{"id":"x","a":{"text":"A"},"b":{"text":"B"}}]),
        );
        let task = d
            .create_task(&path, options(TaskType::Compare), labels())
            .unwrap();
        assert_eq!(
            d.cancel_task(&task.id, LocalCaller::Owner(None))
                .unwrap()
                .state,
            DeckState::Cancelled
        );
        assert!(
            d.task_answer(&task.id, answer("x", json!("a")), "phone", None)
                .is_err()
        );
        let mut r = d.task_record(&task.id).unwrap();
        r.closed_ms = Some(now_ms() - RETAIN_MS - 1);
        d.save_deck(&r).unwrap();
        {
            let g = d.lock();
            g.store
                .upsert_claim(ClaimKind::Task, &task.id, "p", "Person", 0, None)
                .unwrap();
            g.store
                .add_claim_note(
                    "note",
                    ClaimKind::Task,
                    &task.id,
                    "p",
                    "Person",
                    "review",
                    0,
                )
                .unwrap();
        }
        d.prune_tasks(now_ms());
        assert!(d.task_record(&task.id).is_err());
        assert!(
            d.lock()
                .store
                .get_claim(ClaimKind::Task, &task.id)
                .unwrap()
                .is_none()
        );
        let task = d
            .create_task(&path, options(TaskType::Compare), labels())
            .unwrap();
        let mut r = d.task_record(&task.id).unwrap();
        r.created_ms -= 7 * 86400_000 + 1;
        d.save_deck(&r).unwrap();
        assert_eq!(d.task_status(&task.id).unwrap().state, DeckState::Expired);
        assert!(
            d.task_answer(&task.id, answer("x", json!("a")), "phone", None)
                .is_err()
        );
        r.created_ms = now_ms();
        r.closed_ms = None;
        r.closed_state = None;
        for n in 0..MAX_OPEN {
            r.id = format!("fake{n}");
            d.save_deck(&r).unwrap();
        }
        let e = d
            .create_task(&path, options(TaskType::Compare), labels())
            .unwrap_err();
        assert!(e.to_string().contains("500 open tasks"));
    }

    #[test]
    fn poster_limit_is_shared_across_routes_but_not_other_people() {
        let (root, d) = setup();
        {
            let mut g = d.lock();
            g.store.set_team_mode(Mode::Team).unwrap();
            g.store
                .add_person("owner", "Owner", Role::Owner, 0)
                .unwrap();
            g.store.add_person("ann", "Ann", Role::Member, 0).unwrap();
            g.store.add_workspace("w", "Work", root.path(), 0).unwrap();
            for id in ["owner", "ann"] {
                g.store.set_workspace_person("w", id, false, false).unwrap();
            }
            g.store.set_meta("tasks_agents_to_people", "on").unwrap();
        }
        let path = folder(
            root.path(),
            "poster-limit",
            json!([{"id":"x","a":{"text":"A"},"b":{"text":"B"}}]),
        );
        let opts = TaskOptions {
            route: TaskRoute::Team("w".into()),
            ..options(TaskType::Compare)
        };
        let first = d.create_task(&path, opts.clone(), labels()).unwrap();
        let mut r = d.task_record(&first.id).unwrap();
        for n in 1..MAX_OPEN_PER_POSTER {
            r.id = format!("poster{n}");
            d.save_deck(&r).unwrap();
        }
        for route in [opts.route.clone(), TaskRoute::Me] {
            let err = d
                .create_task(
                    &path,
                    TaskOptions {
                        route,
                        ..opts.clone()
                    },
                    labels(),
                )
                .unwrap_err();
            assert!(
                err.to_string()
                    .contains("poster already has 100 open tasks")
            );
        }
        let native = NativeSessionRef::new(AgentKind::Claude, "ann-agent");
        d.ingest(
            &SessionUpdate::for_native(native.clone()),
            EventSource::Daemon,
            vec![],
        )
        .unwrap();
        let session = d.set_sharing(&native, true).unwrap();
        d.terminals.link_pending(&session, "ann-launch");
        d.lock()
            .store
            .set_session_started_by(&session, Some("ann"))
            .unwrap();
        assert!(
            d.create_task_as(
                &path,
                opts.clone(),
                labels(),
                LocalCaller::Owner(Some("ann-launch"))
            )
            .is_ok()
        );
        d.cancel_task(&first.id, LocalCaller::Owner(None)).unwrap();
        assert!(d.create_task(&path, opts, labels()).is_ok());
    }

    #[tokio::test]
    async fn routing_setting_waits_for_store_off_the_async_runtime() {
        use styr_core::ipc::{Request, Response};
        let (_root, d) = setup();
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let daemon = d.clone();
        let holder = std::thread::spawn(move || {
            let _lock = daemon.lock();
            locked_tx.send(()).unwrap();
            // Bounded so a regression fails instead of hanging the test.
            let _ = release_rx.recv_timeout(std::time::Duration::from_secs(5));
        });
        locked_rx.recv().unwrap();
        let request = d.handle_as_test_owner(Request::HumanTaskRouting {
            enabled: Some(true),
            launch_id: None,
        });
        tokio::pin!(request);
        let early = tokio::select! {
            biased;
            response = &mut request => Some(response),
            _ = std::future::ready(()) => None,
        };
        let _ = release_tx.send(());
        holder.join().unwrap();
        assert!(early.is_none(), "routing write blocked the runtime");
        assert!(matches!(
            request.await,
            Response::HumanTaskRouting { enabled: true }
        ));
        assert!(matches!(
            d.handle(Request::HumanTaskRouting {
                enabled: None,
                launch_id: None
            })
            .await,
            Response::HumanTaskRouting { enabled: true }
        ));
        assert!(matches!(
            d.handle_as_test_owner(Request::HumanTaskRouting {
                enabled: Some(false),
                launch_id: None
            })
            .await,
            Response::HumanTaskRouting { enabled: false }
        ));
    }

    #[tokio::test]
    async fn explicit_routes_require_opt_in_and_poster_membership() {
        use styr_core::ipc::{Request, Response};
        let (root, d) = setup();
        assert!(matches!(
            d.handle(Request::HumanTaskRouting {
                enabled: None,
                launch_id: None
            })
            .await,
            Response::HumanTaskRouting { enabled: false }
        ));
        assert!(matches!(
            d.handle(Request::HumanTaskRouting {
                enabled: Some(true),
                launch_id: Some("agent".into())
            })
            .await,
            Response::Error { .. }
        ));
        let path = folder(
            root.path(),
            "routing",
            json!([{"id":"x","a":{"text":"A"},"b":{"text":"B"}}]),
        );
        {
            let mut g = d.lock();
            g.store.set_team_mode(Mode::Team).unwrap();
            g.store
                .add_person("owner", "Owner", Role::Owner, 0)
                .unwrap();
            g.store.add_person("ann", "Ann", Role::Member, 0).unwrap();
            g.store.add_workspace("w", "Work", root.path(), 0).unwrap();
            g.store
                .set_workspace_person("w", "ann", false, false)
                .unwrap();
        }
        let post = |route| {
            d.create_task_as(
                &path,
                TaskOptions {
                    route,
                    ..options(TaskType::Compare)
                },
                labels(),
                LocalCaller::Owner(None),
            )
        };
        assert_eq!(
            post(TaskRoute::Me).unwrap().route,
            TaskRoute::Person("owner".into())
        );
        for route in [TaskRoute::Person("ann".into()), TaskRoute::Team("w".into())] {
            assert!(
                post(route.clone())
                    .unwrap_err()
                    .to_string()
                    .contains("opt-in")
            );
            d.lock()
                .store
                .set_meta("tasks_agents_to_people", "on")
                .unwrap();
            assert!(post(route.clone()).is_err());
            d.lock()
                .store
                .set_workspace_person("w", "owner", false, false)
                .unwrap();
            assert!(post(route).is_ok());
            d.lock()
                .store
                .set_workspace_person("w", "owner", false, true)
                .unwrap();
            d.lock()
                .store
                .set_meta("tasks_agents_to_people", "off")
                .unwrap();
        }
    }

    #[test]
    fn all_types_have_private_push_payloads_and_limits() {
        let (root, d) = setup();
        let samples = [
            (
                TaskType::Pick,
                json!({"options":[{"id":"a","text":"SECRET"},{"id":"b","text":"B"}]}),
            ),
            (
                TaskType::Compare,
                json!({"a":{"text":"SECRET"},"b":{"text":"B"}}),
            ),
            (
                TaskType::Form,
                json!({"fields":[{"id":"q","label":"SECRET","type":"text"}]}),
            ),
            (TaskType::Approve, json!({"file":"x.txt"})),
            (TaskType::Swipe, json!({"image":"x.png"})),
        ];
        for (n, (kind, spec)) in samples.into_iter().enumerate() {
            let mut item = spec.clone();
            item["id"] = json!("secret-id");
            item["prompt"] = json!("SECRET");
            let path = folder(root.path(), &format!("private{n}"), json!([item]));
            std::fs::write(
                path.join("task.json"),
                r#"{"title":"SECRET TITLE","source":"SECRET SOURCE"}"#,
            )
            .unwrap();
            let task = d.create_task(&path, options(kind), labels()).unwrap();
            let push = task_notification(&task, 3, "same-route", false);
            assert_eq!(push.collapse_id.as_deref(), Some("same-route"));
            assert_eq!(
                push.payload(),
                json!({"aps":{"alert":{"title":"Styrman","body":"3 tasks"},"sound":"default","category":"TASK"},"request":task.id})
            );
            let many = (0..=MAX_ITEMS)
                .map(|id| {
                    let mut item = spec.clone();
                    item["id"] = json!(id.to_string());
                    item
                })
                .collect::<Vec<_>>();
            std::fs::write(path.join("items.json"), serde_json::to_vec(&many).unwrap()).unwrap();
            assert!(d.create_task(&path, options(kind), labels()).is_err());
        }
    }

    #[tokio::test]
    async fn cancelling_or_expiring_notifies_own_fake_session_and_other_agents_cannot_cancel() {
        use styr_core::ipc::{Request, Response};
        let (root, d) = setup();
        let native = NativeSessionRef::new(AgentKind::Claude, "poster");
        d.ingest(
            &SessionUpdate::for_native(native.clone()),
            EventSource::Daemon,
            vec![],
        )
        .unwrap();
        let session = d.set_sharing(&native, true).unwrap();
        d.terminals.link_pending(&session, "poster-launch");
        let other = NativeSessionRef::new(AgentKind::Claude, "other");
        d.ingest(
            &SessionUpdate::for_native(other.clone()),
            EventSource::Daemon,
            vec![],
        )
        .unwrap();
        let other_session = d.set_sharing(&other, true).unwrap();
        d.terminals.link_pending(&other_session, "other-launch");
        for expires in [false, true] {
            let path = folder(
                root.path(),
                &format!("cancel-{expires}"),
                json!([{"id":"x","a":{"text":"A"},"b":{"text":"B"}}]),
            );
            let Response::HumanTask { task, .. } = d
                .handle_as_test_owner(Request::HumanTaskCreate {
                    folder: path,
                    options: TaskOptions {
                        notify: Some(session.clone()),
                        ..options(TaskType::Compare)
                    },
                    labels: labels(),
                    launch_id: Some("poster-launch".into()),
                })
                .await
            else {
                panic!("create task");
            };
            let cancel = |launch: &str| Request::HumanTaskCancel {
                id: task.id.clone(),
                launch_id: Some(launch.into()),
            };
            assert!(!matches!(
                d.handle_as_test_owner(cancel("other-launch")).await,
                Response::HumanTask { .. }
            ));
            if expires {
                let mut r = d.task_record(&task.id).unwrap();
                r.created_ms -= 7 * 86400_000 + 1;
                d.save_deck(&r).unwrap();
                let Response::HumanTask { task, .. } = d
                    .handle(Request::HumanTaskStatus {
                        id: task.id.clone(),
                    })
                    .await
                else {
                    panic!("status");
                };
                assert_eq!(task.state, DeckState::Expired);
            } else {
                let Response::HumanTask { task, .. } =
                    d.handle_as_test_owner(cancel("poster-launch")).await
                else {
                    panic!("cancel");
                };
                assert_eq!(task.state, DeckState::Cancelled);
            }
            d.notify_completed_tasks();
            let p = d
                .wait_for_prompt(&session, std::time::Duration::from_secs(1))
                .await
                .unwrap();
            assert!(
                p.text
                    .contains(if expires { "expired" } else { "cancelled" })
            );
        }
    }

    #[test]
    fn per_item_and_file_limits() {
        let (root, d) = setup();
        let opts = (0..101)
            .map(|id| json!({"id":id.to_string(),"text":"option"}))
            .collect::<Vec<_>>();
        let fields = (0..51)
            .map(|id| json!({"id":id.to_string(),"label":"field","type":"text"}))
            .collect::<Vec<_>>();
        let choices = (0..101).map(|id| id.to_string()).collect::<Vec<_>>();
        for (i, (kind, item)) in [
            (TaskType::Pick, json!({"id":"a","options":opts})),
            (TaskType::Form, json!({"id":"a","fields":fields})),
            (TaskType::Form, json!({"id":"a","fields":[{"id":"f","label":"field","type":"choice","options":choices}]})),
        ].into_iter().enumerate() {
            let path = folder(root.path(), &format!("limit{i}"), json!([item]));
            assert!(d.create_task(&path, options(kind), labels()).is_err());
        }
        let path = folder(
            root.path(),
            "large-file",
            json!([{"id":"a","file":"x.txt"}]),
        );
        std::fs::File::options()
            .write(true)
            .open(path.join("x.txt"))
            .unwrap()
            .set_len(32 * 1024 * 1024 + 1)
            .unwrap();
        assert!(
            d.create_task(&path, options(TaskType::Approve), labels())
                .is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn slow_answer_file_does_not_hold_the_daemon_lock() {
        use std::os::unix::ffi::OsStrExt;
        use std::time::Duration;
        let (root, d) = setup();
        let path = folder(
            root.path(),
            "slow-read",
            json!([{"id":"x","a":{"text":"A"},"b":{"text":"B"}}]),
        );
        let task = d
            .create_task(&path, options(TaskType::Compare), labels())
            .unwrap();
        let fifo = path.join("answers.jsonl");
        let name = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // The FIFO reader blocks until its writer closes. Use a non-blocking
        // open with a deadline so a regression cannot hang the test suite.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let reader = {
            let d = d.clone();
            let id = task.id.clone();
            std::thread::spawn(move || d.task_detail(&id, None))
        };
        use std::os::unix::fs::OpenOptionsExt;
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let writer = loop {
            match std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&fifo)
            {
                Ok(file) => break file,
                Err(e)
                    if e.raw_os_error() == Some(libc::ENXIO)
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(e) => panic!("opening test FIFO: {e}"),
            }
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let probe = {
            let d = d.clone();
            std::thread::spawn(move || {
                let _g = d.lock();
                let _ = tx.send(());
            })
        };
        let unlocked = rx.recv_timeout(Duration::from_secs(1)).is_ok();
        drop(writer);
        reader.join().unwrap().unwrap();
        probe.join().unwrap();
        assert!(unlocked, "answer-file read held daemon main lock");
    }

    #[test]
    fn task_created_swipe_expires_and_closes_without_breaking_deck_wire() {
        let (root, d) = setup();
        let path = folder(
            root.path(),
            "swipe-task",
            json!([{"id":"s","image":"x.png"}]),
        );
        let task = d
            .create_task(&path, options(TaskType::Swipe), labels())
            .unwrap();
        assert_eq!(d.deck_summary(&task.id).unwrap().state, DeckState::Open);
        let mut r = d.deck_record(&task.id).unwrap();
        r.created_ms -= 7 * 86400_000 + 1;
        d.save_deck(&r).unwrap();
        assert_eq!(d.task_status(&task.id).unwrap().state, DeckState::Expired);
        assert_eq!(
            d.deck_summary(&task.id).unwrap().state,
            DeckState::Cancelled
        );
        assert!(d.answer_deck(&task.id, "s", "yes", "phone").is_err());
        let path = folder(
            root.path(),
            "done-swipe-task",
            json!([{"id":"s","image":"x.png"}]),
        );
        let task = d
            .create_task(&path, options(TaskType::Swipe), labels())
            .unwrap();
        assert_eq!(
            d.answer_deck(&task.id, "s", "yes", "phone").unwrap().state,
            DeckState::Done
        );
        assert!(d.answer_deck(&task.id, "s", UNSET, "phone").is_err());
        assert_eq!(d.task_status(&task.id).unwrap().state, DeckState::Done);
    }

    #[test]
    fn the_owners_app_answers_count_under_their_reviewer_name() {
        let (root, d) = setup();
        let path = folder(
            root.path(),
            "reviewed",
            json!([{"id":"a","image":"x.png"},{"id":"b","image":"x.png"}]),
        );
        std::fs::write(
            path.join("deck.json"),
            r#"{"title":"Spots","reviewers":["Marco","Christoffer"]}"#,
        )
        .unwrap();
        let deck = d.create_deck(&path, labels()).unwrap();
        d.answer_deck(&deck.id, "a", "yes", "Marco (link)").unwrap();
        // Without a name the app sees everyone's labels and answers as the phone.
        assert_eq!(d.app_deck_by(&deck.id, None), None);
        assert_eq!(d.task_detail(&deck.id, None).unwrap().answers.len(), 1);

        d.set_my_name("christoffer").unwrap();
        assert_eq!(
            d.app_deck_by(&deck.id, None).as_deref(),
            Some("Christoffer (link)")
        );
        // Only the owner's own labels: Marco's "a" isn't theirs.
        assert!(d.task_detail(&deck.id, None).unwrap().answers.is_empty());
        let mine = d
            .deck_detail_for(&deck.id, Some("Christoffer (link)"))
            .unwrap();
        assert!(mine.items.iter().all(|i| i.label.is_none()));
        d.task_answer(&deck.id, answer("a", json!("no")), "phone", None)
            .unwrap();
        d.task_answer(&deck.id, answer("b", json!("yes")), "phone", None)
            .unwrap();
        let status = d.deck_status(&deck.id).unwrap();
        assert_eq!(status.pending, Some(vec!["Marco".to_string()]));
        assert_eq!(status.state, DeckState::Open);
        assert_eq!(d.task_detail(&deck.id, None).unwrap().answers.len(), 2);

        // A name that isn't on the list changes nothing.
        d.set_my_name("Someone").unwrap();
        assert_eq!(d.app_deck_by(&deck.id, None), None);
        assert!(d.set_my_name(&"x".repeat(41)).is_err());
        d.set_my_name("off").unwrap();
        assert_eq!(d.my_name().unwrap(), None);
    }

    #[test]
    fn an_app_answer_doesnt_close_a_deck_others_still_review() {
        let (root, d) = setup();
        let path = folder(root.path(), "pair", json!([{"id":"s","image":"x.png"}]));
        std::fs::write(
            path.join("deck.json"),
            r#"{"title":"Pair","reviewers":["Alex","Sam"]}"#,
        )
        .unwrap();
        let deck = d.create_deck(&path, labels()).unwrap();
        d.set_my_name("Alex").unwrap();
        let p = d
            .task_answer(&deck.id, answer("s", json!("yes")), "phone", None)
            .unwrap();
        // Alex sees their own progress; the deck waits for Sam.
        assert_eq!(p.answered, 1);
        assert_eq!(p.state, DeckState::Open);
        assert_eq!(d.deck_summary(&deck.id).unwrap().state, DeckState::Open);
        assert_eq!(
            d.answer_deck(&deck.id, "s", "yes", "Sam (link)")
                .unwrap()
                .state,
            DeckState::Done
        );
    }

    #[test]
    fn without_reviewers_one_persons_undo_keeps_anothers_answer() {
        let (root, d) = setup();
        let path = folder(root.path(), "open", json!([{"id":"s","image":"x.png"}]));
        let deck = d.create_deck(&path, labels()).unwrap();
        d.answer_deck(&deck.id, "s", "yes", "Anna (link)").unwrap();
        d.answer_deck(&deck.id, "s", "no", "Bo (link)").unwrap();
        let p = d.answer_deck(&deck.id, "s", UNSET, "Bo (link)").unwrap();
        assert_eq!((p.answered, p.state), (1, DeckState::Done));
    }

    #[test]
    fn the_same_answer_again_isnt_written_twice() {
        let (root, d) = setup();
        let path = folder(root.path(), "again", json!([{"id":"s","image":"x.png"}]));
        let deck = d.create_deck(&path, labels()).unwrap();
        for _ in 0..5 {
            d.answer_deck(&deck.id, "s", "yes", "Anna (link)").unwrap();
            d.answer_deck(&deck.id, "s", UNSET, "Cy (link)").unwrap();
        }
        let log = std::fs::read_to_string(path.join("answers.jsonl")).unwrap();
        assert_eq!(log.lines().count(), 1);
    }

    #[test]
    fn card_decks_are_shareable_by_the_owner_and_posted_tasks_are_not() {
        let (root, d) = setup();
        let path = folder(root.path(), "cards", json!([{"id":"s","image":"x.png"}]));
        let deck = d.create_deck(&path, labels()).unwrap();
        let path = folder(root.path(), "posted", json!([{"id":"s","image":"x.png"}]));
        // A due date makes it a posted task record, which links can't serve.
        let mut due = options(TaskType::Swipe);
        due.due_ms = Some(now_ms() + 86_400_000);
        let posted = d.create_task(&path, due, labels()).unwrap();
        let queue = d.task_queue(None, true).unwrap();
        let find = |id: &str| queue.iter().find(|t| t.id == id).unwrap().clone();
        assert_eq!(
            (find(&deck.id).shareable, find(&deck.id).shared),
            (Some(true), Some(false))
        );
        assert_eq!(find(&posted.id).shareable, Some(false));
    }

    #[test]
    fn deck_links_use_the_owners_share_url() {
        let (_root, d) = setup();
        assert_eq!(d.deck_share_url().unwrap(), None);
        for bad in [
            "http://decks.example.com",
            "https://decks.example.com/s/x",
            "decks.example.com",
            "https://",
        ] {
            assert!(d.set_deck_share_url(bad).is_err(), "{bad}");
        }
        d.set_deck_share_url("https://decks.example.com/").unwrap();
        assert_eq!(
            d.deck_share_url().unwrap().as_deref(),
            Some("https://decks.example.com")
        );
        assert_eq!(
            d.deck_link_base(4722),
            ("https://decks.example.com".to_string(), "on")
        );
        d.set_deck_share_url("off").unwrap();
        assert_eq!(d.deck_share_url().unwrap(), None);
        assert_eq!(d.deck_link_base(4722).0, "http://127.0.0.1:4722");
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
        // Undo from the same app (the answer was written under its name).
        d.task_answer(&deck.id, answer("s", json!(null)), "phone", None)
            .unwrap();
        assert_eq!(d.task_status(&deck.id).unwrap().state, DeckState::Open);
    }

    // MARK: returned for revision

    fn poster(d: &Daemon, name: &str) -> styr_core::ids::SessionId {
        let native = NativeSessionRef::new(AgentKind::Claude, name);
        d.ingest(
            &SessionUpdate::for_native(native.clone()),
            EventSource::Daemon,
            vec![],
        )
        .unwrap();
        let session = d.set_sharing(&native, true).unwrap();
        d.terminals.link_pending(&session, name);
        session
    }

    fn pair_folder(root: &Path, name: &str) -> PathBuf {
        folder(
            root,
            name,
            json!([{"id":"x","a":{"text":"A"},"b":{"text":"B"}}]),
        )
    }

    fn agent_post(
        d: &Arc<Daemon>,
        path: &Path,
        opts: TaskOptions,
        launch: &str,
    ) -> Result<TaskSummary> {
        d.create_task_as(path, opts, labels(), LocalCaller::Owner(Some(launch)))
    }

    fn replacing(id: &str) -> TaskOptions {
        TaskOptions {
            replaces: Some(id.into()),
            ..options(TaskType::Compare)
        }
    }

    /// Let the grace period for `styr task wait` pass without waiting for it.
    fn age_return(d: &Daemon, id: &str) {
        let mut r = d.task_record(id).unwrap();
        r.returned.as_mut().unwrap().at_ms -= RETURN_READ_GRACE.as_millis() as i64;
        d.save_deck(&r).unwrap();
    }

    #[test]
    fn only_open_compare_form_and_approve_tasks_from_an_agent_can_be_returned() {
        let (root, d) = setup();
        poster(&d, "poster");
        let give_back =
            |id: &str, reason: &str| d.return_task(id, reason, ClaimActor::Device("phone"));
        let specs = [
            (
                TaskType::Compare,
                json!({"id":"x","a":{"text":"A"},"b":{"text":"B"}}),
                true,
            ),
            (
                TaskType::Form,
                json!({"id":"x","fields":[{"id":"t","label":"T","type":"text"}]}),
                true,
            ),
            (TaskType::Approve, json!({"id":"x","file":"x.txt"}), true),
            (
                TaskType::Pick,
                json!({"id":"x","options":[{"id":"a","text":"A"},{"id":"b","text":"B"}]}),
                false,
            ),
            (TaskType::Swipe, json!({"id":"x","image":"x.png"}), false),
        ];
        for (kind, spec, allowed) in specs {
            let path = folder(root.path(), kind.name(), json!([spec]));
            let task = agent_post(&d, &path, options(kind), "poster").unwrap();
            let offered = d.task_detail(&task.id, None).unwrap().summary.returnable;
            assert_eq!(offered, allowed.then_some(true), "{kind:?}");
            let queued = d.task_queue(None, false).unwrap();
            let queued = queued.iter().find(|t| t.id == task.id).unwrap();
            assert_eq!(queued.returnable, offered);
            assert!(give_back(&task.id, " \n ").is_err(), "a reason is required");
            assert!(give_back(&task.id, &"x".repeat(MAX_RETURN_REASON + 1)).is_err());
            let result = give_back(&task.id, " Include the\n\u{1b}baseline  image ");
            assert_eq!(result.is_ok(), allowed, "{kind:?}");
            if let Ok(summary) = result {
                assert_eq!(summary.state, DeckState::Cancelled);
                let returned = summary.returned.unwrap();
                assert_eq!(returned.reason, "Include the baseline image");
                assert_eq!(returned.by, "a phone");
                assert_eq!(summary.returnable, None);
                assert!(give_back(&task.id, "again").is_err());
                assert!(
                    d.task_answer(&task.id, answer("x", json!("a")), "phone", None)
                        .is_err()
                );
            } else {
                assert_eq!(d.task_status(&task.id).unwrap().state, DeckState::Open);
            }
        }
        // A person's own task has no agent to go back to.
        let own = d
            .create_task(
                &pair_folder(root.path(), "own"),
                options(TaskType::Compare),
                labels(),
            )
            .unwrap();
        assert_eq!(
            d.task_detail(&own.id, None).unwrap().summary.returnable,
            None
        );
        assert!(give_back(&own.id, "no").is_err());
    }

    #[test]
    fn return_and_the_last_answer_race_to_one_outcome() {
        let (root, d) = setup();
        poster(&d, "poster");
        for n in 0..24 {
            let path = pair_folder(root.path(), &format!("race{n}"));
            let task = agent_post(&d, &path, options(TaskType::Compare), "poster").unwrap();
            let start = std::sync::Barrier::new(2);
            let (answered, returned) = std::thread::scope(|s| {
                let a = s.spawn(|| {
                    start.wait();
                    d.task_answer(&task.id, answer("x", json!("a")), "phone", None)
                        .is_ok()
                });
                let r = s.spawn(|| {
                    start.wait();
                    d.return_task(&task.id, "redo", ClaimActor::Device("phone"))
                        .is_ok()
                });
                (a.join().unwrap(), r.join().unwrap())
            });
            assert_ne!(answered, returned, "exactly one wins");
            let status = d.task_status(&task.id).unwrap();
            assert_eq!(status.returned.is_some(), returned);
            assert_eq!(
                status.state,
                if answered {
                    DeckState::Done
                } else {
                    DeckState::Cancelled
                }
            );
            assert_eq!(path.join("answers.jsonl").exists(), answered);
        }
        // An answer the tool wrote to the log itself also counts as the last one.
        let path = pair_folder(root.path(), "external");
        let task = agent_post(&d, &path, options(TaskType::Compare), "poster").unwrap();
        std::fs::write(
            path.join("answers.jsonl"),
            r#"{"id":"x","answer":"b","at":"t","by":"human"}"#,
        )
        .unwrap();
        assert!(
            d.return_task(&task.id, "redo", ClaimActor::Device("phone"))
                .is_err()
        );
        assert_eq!(d.task_status(&task.id).unwrap().state, DeckState::Done);
    }

    #[tokio::test]
    async fn a_return_before_a_restart_still_reaches_its_poster_once() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        std::fs::create_dir(&data).unwrap();
        let open = || {
            let d = Daemon::open(Store::open(&data.join("test.db")).unwrap(), vec![]).unwrap();
            d.reload_push(Some(&data)).unwrap();
            d
        };
        let d = open();
        let session = poster(&d, "poster");
        // Posted without --notify: the return still goes back to this session.
        let path = pair_folder(root.path(), "restart");
        let task = agent_post(&d, &path, options(TaskType::Compare), "poster").unwrap();
        d.return_task(&task.id, "Add \"baseline\"", ClaimActor::Device("phone"))
            .unwrap();
        assert!(!d.task_record(&task.id).unwrap().notified);
        drop(d);

        let d = open();
        d.terminals.link_pending(&session, "poster");
        d.notify_completed_tasks();
        assert!(
            !d.task_record(&task.id).unwrap().notified,
            "a waiting `styr task wait` gets it first"
        );
        age_return(&d, &task.id);
        d.notify_completed_tasks();
        assert!(d.task_record(&task.id).unwrap().notified);
        let p = d
            .wait_for_prompt(&session, Duration::from_secs(2))
            .await
            .unwrap();
        assert!(p.text.contains("returned for revision by a phone"));
        assert!(p.text.contains(r#""Add \"baseline\"""#));
        assert!(
            p.text
                .contains(&format!("--type compare --replaces {}", task.id))
        );
        d.notify_completed_tasks();
        assert!(
            d.wait_for_prompt(&session, Duration::from_millis(30))
                .await
                .is_none()
        );
    }

    #[test]
    fn a_return_to_a_departed_poster_gives_up_and_can_be_pruned() {
        let (root, d) = setup();
        poster(&d, "gone");
        let path = pair_folder(root.path(), "departed");
        let task = agent_post(&d, &path, options(TaskType::Compare), "gone").unwrap();
        d.return_task(&task.id, "redo", ClaimActor::LocalOwner)
            .unwrap();
        d.set_sharing(&NativeSessionRef::new(AgentKind::Claude, "gone"), false)
            .unwrap();
        d.notify_completed_tasks();
        let mut r = d.task_record(&task.id).unwrap();
        assert!(r.notify_failed && !r.notified);
        assert_eq!(r.returned.as_ref().unwrap().by, "the owner");
        r.closed_ms = Some(now_ms() - RETAIN_MS - 1);
        d.save_deck(&r).unwrap();
        d.prune_tasks(now_ms());
        assert!(d.task_record(&task.id).is_err());
        let replacement = pair_folder(root.path(), "late");
        assert!(
            d.create_task(&replacement, replacing(&task.id), labels())
                .is_err()
        );
    }

    #[test]
    fn one_linked_replacement_from_the_poster_with_fresh_answers() {
        let (root, d) = setup();
        poster(&d, "poster");
        poster(&d, "other");
        let path = pair_folder(root.path(), "first");
        let task = agent_post(&d, &path, options(TaskType::Compare), "poster").unwrap();
        let next = pair_folder(root.path(), "second");
        let refused = |path: &Path, opts: TaskOptions, launch: &str, why: &str| {
            let error = agent_post(&d, path, opts, launch).unwrap_err().to_string();
            assert!(error.contains(why), "{error}");
        };
        refused(&next, replacing(&task.id), "poster", "wasn't returned");
        d.return_task(
            &task.id,
            "Include the baseline",
            ClaimActor::Device("phone"),
        )
        .unwrap();
        refused(
            &next,
            replacing(&task.id),
            "other",
            "only the agent session",
        );
        refused(&next, replacing("missing"), "poster", "no task missing");
        refused(&path, replacing(&task.id), "poster", "new folder");
        let used = pair_folder(root.path(), "used");
        std::fs::write(used.join("answers.jsonl"), "{}\n").unwrap();
        refused(&used, replacing(&task.id), "poster", "fresh answers");
        let cards = folder(root.path(), "cards", json!([{"id":"x","image":"x.png"}]));
        refused(
            &cards,
            TaskOptions {
                kind: TaskType::Swipe,
                ..replacing(&task.id)
            },
            "poster",
            "swipe",
        );

        // Two attempts at once: one link, one refusal.
        let rival = pair_folder(root.path(), "rival");
        let start = std::sync::Barrier::new(2);
        let mut results: Vec<_> = std::thread::scope(|s| {
            [&next, &rival]
                .map(|path| {
                    s.spawn(|| {
                        start.wait();
                        agent_post(&d, path, replacing(&task.id), "poster")
                    })
                })
                .into_iter()
                .map(|t| t.join().unwrap())
                .collect()
        });
        results.sort_by_key(|r| r.is_err());
        assert!(
            results[1]
                .as_ref()
                .unwrap_err()
                .to_string()
                .contains("already has a replacement")
        );
        let new = results.remove(0).unwrap();
        let link = Some(TaskRevision {
            id: task.id.clone(),
            reason: "Include the baseline".into(),
        });
        assert_eq!(new.revises, link);
        assert_eq!((new.state, new.answered), (DeckState::Open, 0));

        // The link shows from both ends, everywhere a task is read.
        assert_eq!(d.task_status(&new.id).unwrap().revises, link);
        assert_eq!(d.task_detail(&new.id, None).unwrap().summary.revises, link);
        assert_eq!(
            d.task_status(&task.id).unwrap().successor.as_ref(),
            Some(&new.id)
        );
        let queue = d.task_queue(None, false).unwrap();
        let queued = |id: &str| queue.iter().find(|t| t.id == id).unwrap();
        assert_eq!(queued(&new.id).revises, link);
        assert_eq!(queued(&task.id).successor.as_ref(), Some(&new.id));

        // A replacement can be returned in turn; the owner's shell can replace it.
        d.return_task(&new.id, "Label the axes", ClaimActor::Device("phone"))
            .unwrap();
        let third = pair_folder(root.path(), "third");
        let third = d.create_task(&third, replacing(&new.id), labels()).unwrap();
        assert_eq!(third.revises.unwrap().reason, "Label the axes");
    }

    #[test]
    fn team_links_and_returns_follow_who_can_see_each_task() {
        let (root, d) = setup();
        let people: Vec<Person> = {
            let mut g = d.lock();
            g.store.set_team_mode(Mode::Team).unwrap();
            g.store.set_meta("tasks_agents_to_people", "on").unwrap();
            g.store
                .add_workspace("w", "Workspace", root.path(), 0)
                .unwrap();
            [
                ("owner", Role::Owner),
                ("ann", Role::Member),
                ("viewer", Role::Viewer),
            ]
            .map(|(id, role)| {
                let p = g.store.add_person(id, id, role, 0).unwrap();
                g.store
                    .insert_paired_device(id, id, &[], 0, Some(id))
                    .unwrap();
                g.store.set_workspace_person("w", id, false, false).unwrap();
                p
            })
            .into()
        };
        poster(&d, "poster");
        let post = |name: &str, route, replaces| {
            let path = pair_folder(root.path(), name);
            let opts = TaskOptions {
                route,
                replaces,
                ..options(TaskType::Compare)
            };
            agent_post(&d, &path, opts, "poster").unwrap()
        };
        let private = post("private", TaskRoute::Me, None);
        assert!(
            d.return_task(&private.id, "secret", ClaimActor::Device("ann"))
                .is_err()
        );
        let returned = d
            .return_task(&private.id, "secret", ClaimActor::Device("owner"))
            .unwrap();
        assert_eq!(returned.returned.unwrap().by, "owner");
        let team = post(
            "team",
            TaskRoute::Team("w".into()),
            Some(private.id.clone()),
        );
        let seen = |p: &Person| d.task_detail(&team.id, Some(p)).unwrap().summary;
        assert_eq!(seen(&people[0]).revises.unwrap().reason, "secret");
        assert_eq!(seen(&people[1]).revises, None, "Ann can't see the original");
        let queue = d.task_queue(Some(&people[1]), false).unwrap();
        assert!(queue.iter().any(|t| t.id == team.id && t.revises.is_none()));

        // The text can reach the agent as a prompt: members may answer, not return.
        assert_eq!(seen(&people[0]).returnable, Some(true));
        for person in &people[1..] {
            assert_eq!(seen(person).returnable, None);
            let error = d
                .return_task(&team.id, "no", ClaimActor::Device(&person.id))
                .unwrap_err();
            assert!(error.to_string().contains("only the owner"), "{error}");
        }
        assert_eq!(d.task_status(&team.id).unwrap().state, DeckState::Open);

        // Returning releases a teammate's claim, so everyone who can see the
        // replacement also sees what it revises.
        let ann = |id: &str| d.claim_task(ClaimActor::Device("ann"), id.into());
        ann(&team.id).unwrap();
        d.return_task(&team.id, "Label the axes", ClaimActor::LocalOwner)
            .unwrap();
        let claim = || d.lock().store.get_claim(ClaimKind::Task, &team.id).unwrap();
        assert_eq!(claim(), None);
        let next = post("next", TaskRoute::Team("w".into()), Some(team.id.clone()));
        let revises = |p: &Person| {
            let detail = d.task_detail(&next.id, Some(p)).unwrap();
            detail.summary.revises.map(|old| old.reason)
        };
        for person in &people {
            assert_eq!(revises(person).as_deref(), Some("Label the axes"));
        }

        // Stopped between closing the task and clearing the claim: the leftover
        // hides nothing, and the first pass after a restart removes it.
        d.lock()
            .store
            .upsert_claim(ClaimKind::Task, &team.id, "ann", "ann", 0, None)
            .unwrap();
        assert!(claim().is_some());
        assert_eq!(revises(&people[2]).as_deref(), Some("Label the axes"));
        assert_eq!(seen(&people[0]).claim, None);
        d.notify_completed_tasks();
        assert_eq!(claim(), None);
    }
}
